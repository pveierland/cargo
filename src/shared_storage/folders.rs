//! Permanent folders for the output of build scripts.
//!
//! The path of `OUT_DIR` reaches generated files, native libraries and debug
//! information. A result with such a path is only valid in one place. Give the
//! output of a shareable script a folder of its own that every worktree uses.
//! Its name identifies the inputs of the script, so its contents never change.
//!
//! A folder becomes read-only once it is complete. A folder without this
//! protection is left over from an interrupted build.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cargo_util::paths;
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use super::keys::ContentHash;
use super::layout::SharedStorageLayout;
use super::{locking, read_limited};
use crate::util::flock;
use crate::{CargoResult, GlobalContext};

/// The digits of the digest at the beginning of a name. The length is the same
/// for every folder, so that a path in a file can be recognized.
const DIGITS: usize = 32;

/// The length of a path that names a user of a folder.
const MAX_PATH: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct FolderName(String);

impl FolderName {
    pub(crate) fn new(inputs: ContentHash, package: &str, version: &str) -> Self {
        let digest = inputs.to_string();
        let label: String = format!("{package}-{version}")
            .chars()
            .map(|c| if is_plain(c) { c } else { '_' })
            .collect();
        Self(format!("{}-{label}", &digest[..DIGITS]))
    }
}

impl TryFrom<String> for FolderName {
    type Error = anyhow::Error;

    /// A name from another host selects a path to create.
    fn try_from(name: String) -> CargoResult<Self> {
        let is_valid = name.len() <= 255
            && name.chars().all(is_plain)
            && (name.split_once('-')).is_some_and(|(digest, _)| {
                digest.len() == DIGITS && digest.bytes().all(|b| b.is_ascii_hexdigit())
            });
        anyhow::ensure!(is_valid, "invalid folder name");
        Ok(Self(name))
    }
}

impl From<FolderName> for String {
    fn from(name: FolderName) -> Self {
        name.0
    }
}

fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+')
}

#[derive(Clone, Debug)]
pub(crate) struct Folders {
    root: PathBuf,
    paths: Option<std::sync::Arc<crate::context::VirtualPaths>>,
    /// For each folder, the build directories that use it.
    users: PathBuf,
    locks: PathBuf,
}

impl Folders {
    pub(crate) fn new(layout: &SharedStorageLayout) -> Self {
        Self {
            root: layout.root.join("out"),
            paths: None,
            users: layout.root.join("out-users"),
            locks: layout.root.join(".locks/out"),
        }
    }

    /// The folders of the user, even if the build cache is not enabled.
    pub(crate) fn of_user(gctx: &GlobalContext) -> Self {
        let mut folders = Self::new(&SharedStorageLayout::new(&super::user_root(gctx)));
        if let Some(layout) = &gctx.virtual_paths {
            folders.root = layout.generated().into();
            folders.paths = Some(layout.clone());
        }
        folders
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn path(&self, name: &FolderName) -> PathBuf {
        self.root.join(&name.0)
    }

    /// Return the name if `path` is a folder of this storage.
    pub(crate) fn name(&self, path: &Path) -> Option<FolderName> {
        let relative = path.strip_prefix(&self.root).ok()?;
        FolderName::try_from(relative.to_str()?.to_owned()).ok()
    }

    /// Describe a path in a folder without the inputs that the name identifies.
    pub(crate) fn without_digest(&self, path: &Path) -> Option<PathBuf> {
        let relative = path.strip_prefix(&self.root).ok()?;
        let mut components = relative.components();
        let name = components.next()?.as_os_str().to_str()?.to_owned();
        let name = FolderName::try_from(name).ok()?;
        let (_, label) = name.0.split_once('-')?;
        Some(Path::new(label).join(components))
    }

    /// Wait until no other build creates this folder.
    pub(crate) fn lock(&self, name: &FolderName) -> CargoResult<locking::StorageLock> {
        paths::create_dir_all(&self.locks)?;
        let path = self.locks.join(format!("{}.lock", name.0));
        Ok(locking::lock(&path, flock::lock_exclusive)?)
    }

    /// Create an empty folder at its final location. Return `None` if there is
    /// a complete one. Requires the lock.
    pub(crate) fn create(&self, name: &FolderName) -> CargoResult<Option<PathBuf>> {
        let path = self.path(name);
        if is_sealed(&path) {
            return Ok(None);
        }
        remove(&path)?;
        paths::create_dir_all(&path)?;
        Ok(Some(path))
    }

    /// Protect a complete folder.
    pub(crate) fn seal(&self, name: &FolderName) -> CargoResult<()> {
        // The time must not depend on when or where a folder was created. A
        // build compares it with the time of its own outputs.
        let time = FileTime::from_unix_time(1, 0);
        // The folder itself comes last.
        for entry in WalkDir::new(self.path(name)).contents_first(true) {
            let entry = entry?;
            filetime::set_symlink_file_times(entry.path(), time, time)?;
            if !entry.path_is_symlink() {
                let mut permissions = entry.metadata()?.permissions();
                if !permissions.readonly() {
                    permissions.set_readonly(true);
                    fs::set_permissions(entry.path(), permissions)?;
                }
            }
        }
        Ok(())
    }

    /// Discard a folder that did not become complete. Requires the lock.
    pub(crate) fn discard(&self, name: &FolderName) -> CargoResult<()> {
        remove(&self.path(name))
    }

    /// Keep the folder as long as `record`, a file in a build directory,
    /// contains its path.
    pub(crate) fn retain(&self, name: &FolderName, record: &Path) -> CargoResult<()> {
        // A collector in another process must be able to follow the pin.
        let host = self.paths.as_ref().map(|p| p.host(record));
        let bytes = paths::path2bytes(host.as_deref().unwrap_or(record))?;
        let directory = self.users.join(&name.0);
        paths::create_dir_all(&directory)?;
        let user = directory.join(ContentHash::of_bytes(bytes).to_string());
        paths::write_atomic(user, bytes)
    }

    /// Return everything that neither a stored result nor a build directory
    /// needs. Requires exclusive access to the storage.
    pub(crate) fn garbage(&self, live: &BTreeSet<FolderName>) -> CargoResult<Vec<PathBuf>> {
        let mut garbage = Vec::new();
        let mut used = BTreeSet::new();
        for directory in children(&self.users)? {
            let name = directory.file_name().and_then(|name| name.to_str());
            let name = name.and_then(|name| FolderName::try_from(name.to_owned()).ok());
            let users = children(&directory)?;
            let (current, stale): (Vec<_>, Vec<_>) =
                (users.into_iter()).partition(|user| match &name {
                    Some(name) => self.is_current(name, user),
                    None => false,
                });
            if current.is_empty() {
                garbage.push(directory);
            } else {
                garbage.extend(stale);
                used.extend(name);
            }
        }
        for path in children(&self.root)? {
            let is_needed = is_sealed(&path)
                && (self.name(&path))
                    .is_some_and(|name| live.contains(&name) || used.contains(&name));
            if !is_needed {
                garbage.push(path);
            }
        }
        garbage.extend(children(&self.locks)?);
        Ok(garbage)
    }

    /// Whether the build directory still uses the folder.
    fn is_current(&self, name: &FolderName, user: &Path) -> bool {
        let read = |path: &Path| paths::bytes2path(&read_limited(path, MAX_PATH).ok()?).ok();
        read(user)
            .and_then(|record| read(&record))
            .is_some_and(|folder| {
                folder == self.path(name)
                    || folder == Path::new("/generated").join(&name.0)
                    || (folder.is_absolute()
                        && folder.components().count() == 4
                        && folder.ends_with(Path::new("generated").join(&name.0)))
            })
    }
}

fn is_sealed(path: &Path) -> bool {
    (path.symlink_metadata())
        .is_ok_and(|metadata| metadata.is_dir() && metadata.permissions().readonly())
}

/// Allow the contents of a folder to be removed. An interrupted removal leaves
/// a folder that counts as incomplete.
pub(crate) fn unseal(path: &Path) -> CargoResult<()> {
    if !path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return Ok(());
    }
    for entry in WalkDir::new(path) {
        let entry = entry?;
        let is_directory = entry.file_type().is_dir();
        if is_directory || (cfg!(windows) && entry.file_type().is_file()) {
            make_writable(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn make_writable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = path.symlink_metadata()?.permissions().mode();
    if mode & 0o700 == 0o700 {
        return Ok(());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))
}

#[cfg(not(unix))]
#[expect(
    clippy::permissions_set_readonly_false,
    reason = "no other access bits"
)]
fn make_writable(path: &Path) -> io::Result<()> {
    let mut permissions = path.symlink_metadata()?.permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)
}

/// Discard a private tree or a folder under its exclusive lock. Never
/// follow a link in place of the root, or chmod files with other links.
pub(crate) fn remove(path: &Path) -> CargoResult<()> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(meta) if meta.is_symlink() => return Ok(fs::remove_file(path)?),
        Ok(_) => {}
    }
    #[cfg(target_os = "linux")]
    if Path::new("/proc/self/fd").is_dir() {
        return Ok(remove_private_tree(path)?);
    }
    unseal(path)?;
    paths::remove_dir_all(path)
}

/// Unseal and delete in one pass. Pin each parent until its children have
/// gone. O_PATH works even for a directory created without read permission.
/// Use a stack so that deeply nested build output cannot exhaust the stack
/// of the compiler thread.
#[cfg(target_os = "linux")]
fn remove_private_tree(root: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let open = |path: PathBuf| -> io::Result<_> {
        let dir = fs::File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)?;
        let pinned = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let mode = dir.metadata()?.permissions().mode();
        if mode & 0o700 != 0o700 {
            fs::set_permissions(&pinned, fs::Permissions::from_mode(mode | 0o700))?;
        }
        Ok((dir, fs::read_dir(pinned)?, path))
    };
    let mut parents = vec![open(root.to_owned())?];
    while let Some((dir, children, path)) = parents.last_mut() {
        let Some(child) = children.next() else {
            fs::remove_dir(path)?;
            parents.pop();
            continue;
        };
        let child = child?;
        if child.file_type()?.is_dir() {
            parents.push(open(child.path())?);
        } else {
            let name = std::ffi::CString::new(child.file_name().as_encoded_bytes())?;
            // SAFETY: the directory stays open, name is NUL terminated
            // and unlinkat without flags cannot follow the final link.
            if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn children(directory: &Path) -> CargoResult<Vec<PathBuf>> {
    let mut children = Vec::new();
    match fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                children.push(entry?.path());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    children.sort_unstable();
    Ok(children)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> FolderName {
        FolderName::new(ContentHash::of_bytes(text.as_bytes()), text, "1.0.0+a")
    }

    #[test]
    fn names() {
        let name = String::from(name("a"));
        assert!(name.ends_with("-a-1.0.0+a"), "{name}");
        assert!(FolderName::try_from(name.clone()).is_ok());
        for invalid in [
            "",
            "a",
            "..",
            &name[1..],
            &format!("{name}/b"),
            &format!("{name}/../b"),
        ] {
            assert!(
                FolderName::try_from(invalid.to_owned()).is_err(),
                "{invalid}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn discard_unseals_only_directories_in_the_private_tree() -> CargoResult<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir()?;
        let outside = temp.path().join("outside");
        let keep = outside.join("keep");
        fs::create_dir(&outside)?;
        fs::write(&keep, b"keep")?;
        fs::set_permissions(&keep, fs::Permissions::from_mode(0o400))?;
        let root = temp.path().join("staging");
        let inner = root.join("inner");
        fs::create_dir_all(&inner)?;
        symlink(&outside, inner.join("alias"))?;
        fs::hard_link(&keep, inner.join("hard"))?;
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o000))?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555))?;
        remove(&root)?;
        assert!(!root.try_exists()?);
        symlink(&outside, &root)?;
        remove(&root)?;
        assert!(!root.try_exists()?);
        remove(&root)?;
        assert_eq!(fs::read(&keep)?, b"keep");
        assert_eq!(keep.metadata()?.permissions().mode() & 0o777, 0o400);
        Ok(())
    }

    #[test]
    fn folders_live_as_long_as_their_users() {
        let storage = tempfile::tempdir().unwrap();
        let build = tempfile::tempdir().unwrap();
        let folders = Folders::new(&SharedStorageLayout::new(storage.path()));
        for text in ["indexed", "used", "abandoned", "incomplete"] {
            let name = name(text);
            let path = folders.create(&name).unwrap().unwrap();
            fs::create_dir(path.join("dir")).unwrap();
            fs::write(path.join("dir/file"), text).unwrap();
            assert!(!is_sealed(&folders.path(&name)));
            if text != "incomplete" {
                folders.seal(&name).unwrap();
                assert!(is_sealed(&folders.path(&name)));
                assert!(folders.create(&name).unwrap().is_none());
            }
            if text == "used" || text == "abandoned" {
                let record = build.path().join(text);
                fs::write(&record, paths::path2bytes(&path).unwrap()).unwrap();
                folders.retain(&name, &record).unwrap();
            }
        }
        // The build directory now uses another folder.
        fs::write(build.path().join("abandoned"), "/elsewhere").unwrap();

        let live = BTreeSet::from([name("indexed")]);
        for path in folders.garbage(&live).unwrap() {
            unseal(&path).unwrap();
            paths::remove_dir_all(&path).unwrap();
        }
        let left = children(folders.root()).unwrap();
        let mut expected = vec![folders.path(&name("indexed")), folders.path(&name("used"))];
        expected.sort_unstable();
        assert_eq!(left, expected);
    }
}
