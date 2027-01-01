//! Native builds often retain both a static library and its loose objects.
//! The library is already required. Its members can supply exact bytes for
//! other required hashes without changing the provider or local format.

pub(super) mod headers;

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use super::{ContentHash, ManifestFiles, Tier, regular_file};
use crate::CargoResult;
use crate::shared_storage::archive::member_size;

const MAX_ARCHIVE: u64 = 8 << 20;
const MAX_MEMBERS: usize = 1024;
const MAX_MEMBER: usize = 256 << 10;

/// Restrict scanning to substantial sets of loose objects and a single
/// required archive. File extensions are hints only. No name from either
/// the manifest or the archive is ever used as a destination.
pub(super) fn plan(files: &ManifestFiles) -> Option<(ContentHash, BTreeSet<ContentHash>)> {
    const MIN_OBJECTS: usize = 8;
    if files.files.len() <= MIN_OBJECTS {
        return None;
    }
    let mut archives = files
        .files
        .iter()
        .filter(|(path, _)| path.extension().is_some_and(|ext| ext == "a"));
    let archive = archives.next()?.1.hash;
    if archives.next().is_some() {
        return None;
    }
    let wanted: BTreeSet<_> = files
        .files
        .iter()
        .filter(|(path, file)| {
            file.hash != archive && path.extension().is_some_and(|ext| ext == "o")
        })
        .map(|(_, file)| file.hash)
        .collect();
    (wanted.len() >= MIN_OBJECTS).then_some((archive, wanted))
}

/// The caller has installed the archive. Failure to scan this optional
/// source leaves unmatched objects for ordinary transfer. Cancellation
/// and errors installing an exact match still stop the transfer.
pub(super) fn recover(
    tier: &dyn Tier,
    path: &Path,
    wanted: &mut BTreeSet<ContentHash>,
    accept: impl FnMut(ContentHash, &[u8]) -> CargoResult<()>,
) -> CargoResult<()> {
    tier.check_read()?;
    let Ok(file) = regular_file(path, MAX_ARCHIVE) else {
        return Ok(());
    };
    scan(file.take(MAX_ARCHIVE), wanted, || tier.check_read(), accept)
}

fn scan(
    mut file: impl Read,
    wanted: &mut BTreeSet<ContentHash>,
    mut check: impl FnMut() -> CargoResult<()>,
    mut accept: impl FnMut(ContentHash, &[u8]) -> CargoResult<()>,
) -> CargoResult<()> {
    let mut magic = [0; 8];
    if file.read_exact(&mut magic).is_err() || &magic != b"!<arch>\n" {
        return Ok(());
    }
    let mut bytes = Vec::new();
    for _ in 0..MAX_MEMBERS {
        if wanted.is_empty() {
            break;
        }
        check()?;
        let mut header = [0; 60];
        if file.read_exact(&mut header).is_err() || !header.is_ascii() || header.starts_with(b"#1/")
        {
            break;
        }
        let Some(size) = member_size(&header).filter(|&size| size <= MAX_MEMBER) else {
            break;
        };
        bytes.resize(size + size % 2, 0);
        if file.read_exact(&mut bytes).is_err() || (size % 2 == 1 && bytes[size] != b'\n') {
            break;
        }
        // Never resolve names or offsets, including GNU long names. Each
        // unpadded body is only a possible source for an independent digest.
        let body = &bytes[..size];
        let hash = ContentHash::of_bytes(body);
        if wanted.contains(&hash) {
            accept(hash, body)?;
            wanted.remove(&hash);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn member(archive: &mut Vec<u8>, data: &[u8]) {
        writeln!(archive, "{:<48}{:<10}`", "/42", data.len()).unwrap();
        archive.extend_from_slice(data);
        if data.len() % 2 == 1 {
            archive.push(b'\n');
        }
    }

    #[test]
    fn only_requested_unpadded_bytes_once() -> CargoResult<()> {
        let mut archive = b"!<arch>\n".to_vec();
        for body in [b"other".as_slice(), b"odd", b"odd", b"even"] {
            member(&mut archive, body);
        }
        let padded = ContentHash::of_bytes(b"odd\n");
        let mut wanted = BTreeSet::from([
            padded,
            ContentHash::of_bytes(b"odd"),
            ContentHash::of_bytes(b"even"),
        ]);
        let mut hits = Vec::new();
        scan(
            &archive[..],
            &mut wanted,
            || Ok(()),
            |hash, data| {
                assert_eq!(hash, ContentHash::of_bytes(data));
                hits.push(data.to_vec());
                Ok(())
            },
        )?;
        assert_eq!(hits, [b"odd".to_vec(), b"even".to_vec()]);
        assert_eq!(wanted, BTreeSet::from([padded]));
        Ok(())
    }

    #[test]
    fn unsupported_or_excessive_archives_leave_loose_objects() -> CargoResult<()> {
        let mut archive = b"!<arch>\n".to_vec();
        member(&mut archive, b"odd");
        let mut many = b"!<arch>\n".to_vec();
        for _ in 0..MAX_MEMBERS {
            member(&mut many, b"x");
        }
        member(&mut many, b"odd");
        let mut large = b"!<arch>\n".to_vec();
        member(&mut large, &vec![0; MAX_MEMBER + 1]);
        member(&mut large, b"odd");
        let hash = ContentHash::of_bytes(b"odd");
        let mut wanted = BTreeSet::from([hash]);
        let mut miss = |data: &[u8]| scan(data, &mut wanted, || Ok(()), |_, _| unreachable!());
        miss(&many)?;
        miss(&large)?;
        miss(&archive[..archive.len() - 1])?;
        for (offset, replacement) in [
            (0, b"!<thin>\n".as_slice()),
            (8, b"#1/"),
            (56, b"x"),
            (66, b"x"),
            (71, b"x"),
        ] {
            let mut bad = archive.clone();
            bad[offset..offset + replacement.len()].copy_from_slice(replacement);
            miss(&bad)?;
        }
        assert_eq!(wanted, BTreeSet::from([hash]));
        Ok(())
    }

    #[test]
    fn oversized_archive_is_not_scanned() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("native.a");
        let tier = super::super::directory::Directory::new(tmp.path());
        let mut archive = b"!<arch>\n".to_vec();
        member(&mut archive, b"odd");
        let mut file = std::fs::File::create(&path)?;
        file.write_all(&archive)?;
        file.set_len(MAX_ARCHIVE + 1)?;
        drop(file);
        let mut wanted = BTreeSet::from([ContentHash::of_bytes(b"odd")]);
        recover(&tier, &path, &mut wanted, |_, _| unreachable!())?;
        std::fs::write(&path, archive)?;
        recover(&tier, &path, &mut wanted, |_, _| Ok(()))?;
        assert!(wanted.is_empty());
        Ok(())
    }

    #[test]
    fn interruption_and_install_errors_propagate() {
        let mut archive = b"!<arch>\n".to_vec();
        member(&mut archive, b"odd");
        let hash = ContentHash::of_bytes(b"odd");
        let mut wanted = BTreeSet::from([hash]);
        let cancelled = scan(
            &archive[..],
            &mut wanted,
            || anyhow::bail!("stop"),
            |_, _| unreachable!(),
        );
        assert_eq!(cancelled.unwrap_err().to_string(), "stop");
        let failed = scan(
            &archive[..],
            &mut wanted,
            || Ok(()),
            |_, _| anyhow::bail!("write"),
        );
        assert_eq!(failed.unwrap_err().to_string(), "write");
        assert_eq!(wanted, BTreeSet::from([hash]));
    }
}
