//! Verify a permanent script directory against the manifest of the run.
//!
//! A completed claim excludes other writers, but does not prove that a
//! pre-existing folder is intact. Never repair one in place. Other builds
//! can have live references to it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use walkdir::WalkDir;

use super::{ContentHash, KeyHasher, StoredFile, Tree};
use crate::CargoResult;
use crate::shared_storage::open_regular_with_metadata;

const RECEIPT: &str = "shared-output-v1";

/// Keep the usual root-output and pin formats. Only one receipt is current
/// per build record, even if a later run installs a different tree at the
/// same path. Bind the directives as well as the sealed output.
fn receipt(stdout: &[u8], tree: ContentHash) -> ContentHash {
    let mut hash = KeyHasher::new("cargo-script-output-receipt-v1");
    hash.hash_field("stdout", stdout, tree);
    hash.finish_hash()
}

pub(super) fn record(path: &Path, stdout: &[u8], tree: ContentHash) -> CargoResult<()> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(receipt(stdout, tree).to_hex().as_str().as_bytes())?;
    // Replace the receipt itself, never a symlink's destination.
    file.persist(path.with_file_name(RECEIPT))?;
    Ok(())
}

/// A shared OUT_DIR is an input even on subsequent builds without
/// -Zbuild-cache. Missing evidence forces the ordinary dirty script path.
pub(crate) fn check_previous(
    folders: &super::Folders,
    name: &super::FolderName,
    out: &Path,
    record: &Path,
    stdout: &[u8],
) -> CargoResult<()> {
    use crate::shared_storage::folders::FolderUse;
    use crate::shared_storage::read_limited;

    ensure!(
        folders.path(name).as_os_str() == out.as_os_str(),
        "noncanonical shared script folder"
    );
    if folders.check_user(name, record)? == FolderUse::Private {
        return Ok(());
    }
    let expected = read_limited(&record.with_file_name(RECEIPT), 64)?;
    ensure!(
        expected.len() == 64
            && expected == receipt(stdout, inspect(out)?).to_hex().as_str().as_bytes(),
        "shared script output changed since the previous run"
    );
    Ok(())
}

/// Use literal names and link targets. Path equality treats e.g. x and ./x
/// as equal. Sealing removes the write bits of the original regular files.
pub(super) fn fingerprint(
    out: &Path,
    tree: &Tree,
    files: &BTreeMap<PathBuf, StoredFile>,
) -> ContentHash {
    let mut hash = KeyHasher::new("cargo-script-sealed-output-v1");
    hash.field("path", out.as_os_str().as_encoded_bytes());
    for name in &tree.directories {
        hash.field("dir", name.as_os_str().as_encoded_bytes());
    }
    for (name, target) in &tree.links {
        hash.field("link", name.as_os_str().as_encoded_bytes());
        hash.field("target", target.as_os_str().as_encoded_bytes());
    }
    for (name, file) in files {
        hash.hash_field("file", name.as_os_str().as_encoded_bytes(), file.hash);
        if let Some(mode) = file.mode {
            hash.field("mode", &(mode & !0o222).to_le_bytes());
        } else {
            hash.field("no-mode", &[]);
        }
    }
    hash.finish_hash()
}

/// Sealing changes permissions and times. Every link must belong to this
/// run. New links to already sealed files are fine.
pub(super) fn may_seal(out: &Path, temporary: Option<&Path>) -> CargoResult<bool> {
    if !out.symlink_metadata()?.is_dir() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::collections::BTreeSet;
        use std::os::unix::fs::MetadataExt;

        let mut links = BTreeMap::new();
        for (root, scratch) in [(Some(out), false), (temporary, true)] {
            let Some(root) = root else { break };
            // A trial keeps its temporary directory until the decision.
            // Only walk that private tree if an alias is still missing.
            if scratch && links.is_empty() {
                break;
            }
            for entry in WalkDir::new(root).follow_root_links(false).min_depth(1) {
                let entry = entry?;
                if entry.file_type().is_dir() {
                    continue;
                }
                let meta = entry.metadata()?;
                // StoredFile records only the nine permission bits.
                if !scratch && meta.is_file() && meta.mode() & 0o7000 != 0 {
                    return Ok(false);
                }
                if meta.nlink() == 1 {
                    continue;
                }
                let id = (meta.dev(), meta.ino());
                if scratch && !links.contains_key(&id) {
                    continue;
                }
                let (expected, names) = links
                    .entry(id)
                    .or_insert_with(|| (meta.nlink(), BTreeSet::new()));
                if *expected != meta.nlink() {
                    return Ok(false);
                }
                // Overlapping roots and aliases of the same directory must
                // never make a single name count twice.
                let parent = entry.path().parent().unwrap().metadata()?;
                names.insert((parent.dev(), parent.ino(), entry.file_name().to_owned()));
            }
            links.retain(|_, (count, names)| *count != names.len() as u64);
        }
        if !links.is_empty() {
            tracing::debug!("script output has external hard links");
            return Ok(false);
        }
    }
    #[cfg(not(unix))]
    let _ = temporary;
    Ok(true)
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.mode() == b.mode()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
}

#[cfg(unix)]
fn unchanged(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    same_file(a, b)
        && a.nlink() == b.nlink()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

/// Adding or removing a hard link can change ctime while we read. Require
/// one stable read even then, without paying for another walk of the tree.
fn read_stable<T>(
    path: &Path,
    before: &fs::Metadata,
    mut read: impl FnMut(&Path, &fs::Metadata) -> CargoResult<T>,
) -> CargoResult<T> {
    let result = read(path, before)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let after = path.symlink_metadata()?;
        if !unchanged(before, &after) {
            ensure!(
                same_file(before, &after) && before.nlink() != after.nlink(),
                "changed script output"
            );
            let retry = read(path, &after)?;
            ensure!(
                unchanged(&after, &path.symlink_metadata()?),
                "changed script output"
            );
            return Ok(retry);
        }
    }
    Ok(result)
}

// A pathname can resolve to a different file for the duration of open,
// with the original entry back in place by the time we finish reading.
fn open_observed(path: &Path, observed: &fs::Metadata) -> CargoResult<fs::File> {
    let (file, opened) = open_regular_with_metadata(path)?;
    #[cfg(unix)]
    ensure!(same_file(observed, &opened), "changed script output");
    #[cfg(not(unix))]
    ensure!(
        opened.len() == observed.len(),
        "changed script output length"
    );
    Ok(file)
}

pub(super) fn inspect(out: &Path) -> CargoResult<ContentHash> {
    let root = out.symlink_metadata()?;
    ensure!(
        root.is_dir() && root.permissions().readonly(),
        "unsealed script folder"
    );
    let mut tree = Tree::default();
    let mut files = BTreeMap::new();
    let mut buffer = None;
    for entry in WalkDir::new(out).follow_root_links(false).min_depth(1) {
        let entry = entry?;
        let path = entry.path();
        let name = path.strip_prefix(out)?.to_owned();
        let meta = entry.metadata()?;
        if !meta.is_symlink() {
            ensure!(meta.permissions().readonly(), "writable script output");
        }
        if meta.is_dir() {
            tree.directories.insert(name);
            continue;
        }
        if meta.is_symlink() {
            tree.links.insert(
                name,
                read_stable(path, &meta, |p, _| Ok(fs::read_link(p)?))?,
            );
        } else {
            ensure!(meta.is_file(), "unexpected script output type");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(meta.mode() & 0o7000 == 0, "unexpected script output mode");
            }
            let buffer = buffer.get_or_insert_with(|| vec![0; 64 * 1024]);
            let stored = read_stable(path, &meta, |path, meta| {
                let file = open_observed(path, meta)?;
                let hash =
                    super::super::hash_input(file, buffer).context("unreadable script output")?;
                ensure!(hash.count() == meta.len(), "changed script output length");
                Ok(StoredFile::new(hash.finalize().into(), meta))
            })?;
            files.insert(name, stored);
        }
    }
    #[cfg(unix)]
    {
        ensure!(
            unchanged(&root, &out.symlink_metadata()?),
            "changed script folder"
        );
    }
    Ok(fingerprint(out, &tree, &files))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;
    use crate::shared_storage::build_cache::runs::Request;
    use crate::shared_storage::folders::{FolderName, Folders, unseal};
    use crate::shared_storage::layout::SharedStorageLayout;

    #[test]
    fn opened_file_must_match_the_observed_entry() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let current = dir.path().join("current");
        let other = dir.path().join("other");
        let saved = dir.path().join("saved");
        for (parent, bytes) in [(&current, b"41"), (&other, b"42")] {
            fs::create_dir(parent)?;
            let path = parent.join("leaf");
            fs::write(&path, bytes)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
            filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1, 0))?;
        }
        let path = current.join("leaf");
        let observed = path.symlink_metadata()?;
        drop(open_observed(&path, &observed)?);

        // Model a different directory at open time. Both pathname samples
        // still see the original leaf, with unchanged inode and timestamps.
        let result = read_stable(&path, &observed, |path, meta| {
            fs::rename(&current, &saved)?;
            fs::rename(&other, &current)?;
            let opened = open_observed(path, meta);
            fs::rename(&current, &other)?;
            fs::rename(&saved, &current)?;
            opened
        });
        assert!(unchanged(&observed, &path.symlink_metadata()?));
        assert_eq!(result.unwrap_err().to_string(), "changed script output");
        Ok(())
    }

    #[test]
    fn link_count_changes_require_another_stable_read() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("leaf");
        fs::write(&path, b"payload")?;
        let alias = dir.path().join("alias");
        let mut reads = 0;
        let selected = read_stable(&path, &path.metadata()?, |path, _| {
            reads += 1;
            if reads == 1 {
                fs::hard_link(path, &alias)?;
            }
            Ok(reads)
        })?;
        assert_eq!(selected, 2);
        let busy = read_stable(&path, &path.metadata()?, |path, _| {
            if alias.exists() {
                fs::remove_file(&alias)?;
            } else {
                fs::hard_link(path, &alias)?;
            }
            Ok(())
        });
        assert!(busy.is_err());
        Ok(())
    }

    #[test]
    fn checks_the_complete_sealed_tree() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let folders = Folders::new(&SharedStorageLayout::new(dir.path()));
        let folder = FolderName::new(ContentHash::of_bytes(b"input"), "script", "1.0.0");
        let out = folders.create(&folder)?.unwrap();
        let leaf = out.join("generated");
        fs::write(&leaf, b"42")?;
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o755))?;
        fs::hard_link(&leaf, out.join("alias"))?;
        fs::create_dir(out.join("empty"))?;
        let link = out.join("link");
        symlink("generated", &link)?;
        let (tree, files) = Request::collect_files(&out, |path, hash| {
            Ok(StoredFile::new(hash, &path.metadata()?))
        })?;
        let expected = fingerprint(&out, &tree, &files);
        assert!(may_seal(&out, None)?);
        assert!(inspect(&out).is_err());
        folders.seal(&folder)?;
        assert_eq!(inspect(&out)?, expected);
        assert_ne!(fingerprint(dir.path(), &tree, &files), expected);

        fs::hard_link(&leaf, dir.path().join("outside"))?;
        assert!(!may_seal(&out, None)?);
        assert!(!may_seal(&out, Some(&out))?);
        assert_eq!(inspect(&out)?, expected);
        fs::remove_file(dir.path().join("outside"))?;
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o1555))?;
        assert!(!may_seal(&out, None)?);
        assert!(inspect(&out).is_err());
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o755))?;
        assert!(inspect(&out).is_err());
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o444))?;
        assert_ne!(inspect(&out)?, expected);
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o555))?;
        assert_eq!(inspect(&out)?, expected);

        unseal(&out)?;
        fs::remove_file(&link)?;
        symlink("./generated", &link)?;
        folders.seal(&folder)?;
        assert_ne!(inspect(&out)?, expected);
        unseal(&out)?;
        fs::remove_file(&link)?;
        symlink("generated", &link)?;
        fs::remove_dir(out.join("empty"))?;
        folders.seal(&folder)?;
        assert_ne!(inspect(&out)?, expected);
        unseal(&out)?;
        fs::create_dir(out.join("empty"))?;
        fs::write(out.join("extra"), b"42")?;
        folders.seal(&folder)?;
        assert_ne!(inspect(&out)?, expected);
        unseal(&out)?;
        Ok(())
    }
}
