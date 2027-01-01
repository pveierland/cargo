//! An extracted header may already exist in the resolved package's tarball.
//! A provider can suggest content hashes but never names a local source file.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::PathBuf;

use cargo_util::Sha256;
use flate2::bufread::GzDecoder;

use super::{ContentHash, MAX_MEMBER, ManifestFiles, Tier};
use crate::shared_storage::{SharedStorageLayout, read_limited};
use crate::util::cache_lock::CacheLockMode;
use crate::workspace::Package;
use crate::{CargoResult, GlobalContext};

/// Limit one speculative scan per key, even for a long candidate history.
const MAX_COMPRESSED: u64 = 4 << 20;
const MAX_EXPANDED: u64 = 24 << 20;
const MAX_ENTRIES: usize = 8192;
const MAX_HEADERS: usize = 1024;

pub(in crate::shared_storage) struct RegistryArchive {
    path: PathBuf,
    checksum: String,
}

impl RegistryArchive {
    pub(in crate::shared_storage) fn new(gctx: &GlobalContext, pkg: &Package) -> Option<Self> {
        let id = pkg.package_id();
        if !id.source_id().is_remote_registry() {
            return None;
        }
        // Use the actual resolved registry, including source replacements.
        // Vendored trees and local registries need not have a cached archive.
        let registry = pkg.root().parent()?;
        if registry.parent()? != gctx.registry_source_path().as_path_unlocked() {
            return None;
        }
        let path = gctx
            .registry_cache_path()
            .join(registry.file_name()?)
            .join(id.tarball_name());
        Some(Self {
            path: gctx
                .assert_package_cache_locked(CacheLockMode::Shared, &path)
                .to_owned(),
            checksum: pkg.summary().checksum()?.to_owned(),
        })
    }

    pub(in crate::shared_storage::tier) fn recover(
        &self,
        tier: &dyn Tier,
        wanted: BTreeSet<ContentHash>,
        start: impl FnOnce(),
        accept: impl FnMut(ContentHash, &[u8]) -> CargoResult<()>,
    ) -> CargoResult<()> {
        tier.check_read()?;
        // Planning confirmed missing objects. Keep the native script's
        // payload window active during local recovery as well as downloads.
        start();
        // Verify the same bounded buffer that we decode. The cache may have
        // been cleaned or changed since Cargo extracted this package.
        let Ok(bytes) = read_limited(&self.path, MAX_COMPRESSED) else {
            return Ok(());
        };
        if Sha256::new().update(&bytes).finish_hex() != self.checksum {
            return Ok(());
        }
        scan(&bytes, wanted, || tier.check_read(), accept)
    }
}

/// A single generated or platform-specific header can force a full pass.
/// Only consider substantial sets of missing objects. Existing objects
/// still go through the usual local integrity check.
pub(in crate::shared_storage::tier) fn plan(
    local: &SharedStorageLayout,
    manifest: &ManifestFiles,
) -> Option<BTreeSet<ContentHash>> {
    const MIN_MISSING: usize = 32;
    if manifest.files.len() < MIN_MISSING || manifest.folder.is_none() {
        return None;
    }
    let mut wanted: BTreeSet<_> = manifest
        .files
        .iter()
        .filter(|(name, _)| name.extension().is_some_and(|ext| ext == "h"))
        .take(MAX_HEADERS + 1)
        .map(|(_, file)| file.hash)
        .collect();
    if !(MIN_MISSING..=MAX_HEADERS).contains(&wanted.len()) {
        return None;
    }
    wanted.retain(|hash| matches!(local.object_path(*hash).try_exists(), Ok(false)));
    (wanted.len() >= MIN_MISSING).then_some(wanted)
}

// No extraction, path resolution or parsing of extended attributes. Each
// regular body is just a possible source for an independently required hash.
// A malformed or unsupported archive leaves the rest for ordinary download.
fn scan(
    bytes: &[u8],
    mut wanted: BTreeSet<ContentHash>,
    mut check: impl FnMut() -> CargoResult<()>,
    mut accept: impl FnMut(ContentHash, &[u8]) -> CargoResult<()>,
) -> CargoResult<()> {
    let mut archive = tar::Archive::new(GzDecoder::new(bytes).take(MAX_EXPANDED));
    let Ok(entries) = archive.entries() else {
        return Ok(());
    };
    let mut entries = entries.raw(true);
    let mut body = Vec::new();
    // A generated header may never match. Spend at most one unrelated
    // header per missing object, and shrink the allowance as we recover
    // more of the set. Ordinary downloads pick up any later matches.
    let mut misses_left = wanted.len();
    for _ in 0..MAX_ENTRIES {
        if misses_left == 0 {
            break;
        }
        check()?;
        let Some(Ok(mut entry)) = entries.next() else {
            break;
        };
        let size = entry.size();
        let header = entry.header();
        if !header.entry_type().is_file()
            || size > MAX_MEMBER as u64
            || !header.path_bytes().ends_with(b".h")
        {
            continue;
        }
        body.resize(size as usize, 0);
        if entry.read_exact(&mut body).is_err() {
            break;
        }
        let hash = ContentHash::of_bytes(&body);
        if wanted.remove(&hash) {
            accept(hash, &body)?;
            misses_left = misses_left.min(wanted.len());
        } else {
            misses_left -= 1;
        }
    }
    check()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn fixture() -> CargoResult<Vec<u8>> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, bytes) in [
            ("pkg/no.h", vec![42; MAX_MEMBER + 1]),
            ("pkg/other.txt", b"foreign".to_vec()),
            ("pkg/a.h", b"body".to_vec()),
            ("pkg/b.h", b"body".to_vec()),
            ("pkg/c.h", b"other".to_vec()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(bytes.len() as u64);
            header.set_cksum();
            builder.append_data(&mut header, name, &bytes[..])?;
        }
        Ok(builder.into_inner()?.finish()?)
    }

    #[test]
    fn payload_starts_before_local_recovery() -> CargoResult<()> {
        use crate::shared_storage::tier::directory::Directory;

        let dir = tempfile::tempdir()?;
        let provider = Directory::new(&dir.path().join("remote"));
        let bytes = fixture()?;
        let package = RegistryArchive {
            path: dir.path().join("source.crate"),
            checksum: Sha256::new().update(&bytes).finish_hex(),
        };
        let hash = ContentHash::of_bytes(b"body");
        let mut recovered = false;
        package.recover(
            &provider,
            [hash].into(),
            // Only make the source available when the scheduler is told
            // that the payload is arriving. An early read will miss it.
            || std::fs::write(&package.path, &bytes).unwrap(),
            |actual, body| {
                assert_eq!(actual, hash);
                assert_eq!(body, b"body");
                recovered = true;
                Ok(())
            },
        )?;
        assert!(recovered);
        Ok(())
    }

    #[test]
    fn headers_are_only_a_source_of_exact_bytes() -> CargoResult<()> {
        let archive = fixture()?;
        let body = ContentHash::of_bytes(b"body");
        let wanted = BTreeSet::from([
            body,
            ContentHash::of_bytes(&vec![42; MAX_MEMBER + 1]),
            ContentHash::of_bytes(b"foreign"),
            ContentHash::of_bytes(b"stale"),
        ]);
        let mut found = Vec::new();
        for input in [b"bad data".as_slice(), &archive[..8], &archive] {
            scan(
                input,
                wanted.clone(),
                || Ok(()),
                |hash, bytes| {
                    assert_eq!(bytes, b"body");
                    found.push(hash);
                    Ok(())
                },
            )?;
        }
        assert_eq!(found, [body]);
        Ok(())
    }

    #[test]
    fn unrelated_headers_spend_the_remaining_budget() -> CargoResult<()> {
        let archive = fixture()?;
        let last = ContentHash::of_bytes(b"other");
        let first = ContentHash::of_bytes(b"body");
        let collect = |wanted| -> CargoResult<Vec<_>> {
            let mut found = Vec::new();
            scan(
                &archive,
                wanted,
                || Ok(()),
                |hash, _| {
                    found.push(hash);
                    Ok(())
                },
            )?;
            Ok(found)
        };
        // Two unrelated headers precede the final match. Oversized and
        // non-header files do not count against this allowance.
        let a = ContentHash::of_bytes(b"missing");
        let b = ContentHash::of_bytes(b"also missing");
        assert!(collect([last, a].into())?.is_empty());
        assert_eq!(collect([last, a, b].into())?, [last]);
        // After the first hit only one miss remains. The duplicate uses it.
        assert_eq!(collect([first, last].into())?, [first]);
        Ok(())
    }

    #[test]
    fn cancellation_and_install_errors_stop_recovery() -> CargoResult<()> {
        let archive = fixture()?;
        let wanted = BTreeSet::from([ContentHash::of_bytes(b"body")]);
        assert!(
            scan(
                &archive,
                wanted.clone(),
                || anyhow::bail!("cancel"),
                |_, _| panic!()
            )
            .is_err()
        );
        assert!(scan(&archive, wanted, || Ok(()), |_, _| anyhow::bail!("install")).is_err());
        Ok(())
    }
}
