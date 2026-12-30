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

use super::{ContentHash, KeyHasher, ScriptOutput, StoredFile, Tree};
use crate::CargoResult;
use crate::shared_storage::open_regular_with_len;

impl ScriptOutput {
    pub(super) fn verify_existing(&self) -> CargoResult<()> {
        ensure!(
            inspect(&self.out)? == fingerprint(&self.out, &self.tree, &self.files),
            "shared script folder does not match its manifest"
        );
        Ok(())
    }
}

/// Use literal names and link targets. Path equality treats e.g. x and ./x
/// as equal. Sealing removes the write bits of the original regular files.
fn fingerprint(out: &Path, tree: &Tree, files: &BTreeMap<PathBuf, StoredFile>) -> ContentHash {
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

fn inspect(out: &Path) -> CargoResult<ContentHash> {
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
                let (file, len) = open_regular_with_len(path)?;
                let hash =
                    super::super::hash_input(file, buffer).context("unreadable script output")?;
                ensure!(
                    hash.count() == len && len == meta.len(),
                    "changed script output length"
                );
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
