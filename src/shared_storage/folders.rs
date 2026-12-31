//! Permanent folders for the output of build scripts.
//!
//! The path of `OUT_DIR` reaches generated files, native libraries and debug
//! information. A result with such a path is only valid in one place. Give the
//! output of a shareable script a folder of its own that every worktree uses.
//! Its name identifies the inputs of the script, so its contents never change.
//!
//! A folder becomes read-only once it is complete. A writable folder belongs to a
//! private run or was left over from an interrupted build.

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

    /// First runs own a parent as well as an output directory. This keeps
    /// sibling files private and makes their lifetime follow the same pin.
    pub(crate) fn with_parent(mut self) -> Self {
        // Old v2 collectors must still decode manifest names. A package
        // label cannot start with '+'.
        self.0.insert(DIGITS + 1, '+');
        self
    }

    pub(crate) fn has_parent(&self) -> bool {
        self.0.as_bytes().get(DIGITS + 1) == Some(&b'+')
    }

    fn relative(&self) -> PathBuf {
        let mut path = PathBuf::from(&self.0);
        if self.has_parent() {
            path.push("out");
        }
        path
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

/// A private folder belongs to one build. A public one needs independent
/// evidence that its sealed files still match the selected script run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderUse {
    Private,
    Public,
}

#[derive(Clone, Debug)]
pub(crate) struct Folders {
    root: PathBuf,
    // Older v2 collectors delete writable folders and do not understand
    // private pins. Keep both trees outside their collection walks.
    native_root: PathBuf,
    native_users: PathBuf,
    paths: Option<std::sync::Arc<crate::context::VirtualPaths>>,
    /// For each folder, the build directories that use it.
    users: PathBuf,
    locks: PathBuf,
    gc_lock: PathBuf,
}

impl Folders {
    pub(crate) fn new(layout: &SharedStorageLayout) -> Self {
        Self {
            root: layout.root.join("out"),
            gc_lock: layout.gc_lock.clone(),
            native_root: layout.root.join("native-out"),
            native_users: layout.root.join("native-out-users"),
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
            if let Some(native) = layout.native() {
                folders.native_root = native.to_owned();
            }
            folders.paths = Some(layout.clone());
        }
        folders
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn native_root(&self) -> &Path {
        &self.native_root
    }

    fn root_for(&self, name: &FolderName) -> &Path {
        if name.has_parent() {
            &self.native_root
        } else {
            &self.root
        }
    }

    fn users_for(&self, name: &FolderName) -> PathBuf {
        let root = if name.has_parent() {
            &self.native_users
        } else {
            &self.users
        };
        root.join(&name.0)
    }

    fn relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.root).ok().or_else(|| {
            if self.paths.as_ref().is_none_or(|p| p.native().is_some()) {
                path.strip_prefix(&self.native_root).ok()
            } else {
                None
            }
        })
    }

    pub(crate) fn path(&self, name: &FolderName) -> PathBuf {
        self.root_for(name).join(name.relative())
    }

    fn container(&self, name: &FolderName) -> PathBuf {
        self.root_for(name).join(&name.0)
    }

    /// A sibling belongs to the current build but is outside the tree
    /// covered by the manifest. Keep that run private.
    pub(crate) fn only_output(&self, name: &FolderName) -> bool {
        let parent = self.container(name);
        parent.symlink_metadata().is_ok_and(|m| m.is_dir())
            && children(&parent).is_ok_and(|entries| entries == [self.path(name)])
            && self.path(name).symlink_metadata().is_ok_and(|m| m.is_dir())
    }

    /// Return the name if `path` is a folder of this storage.
    pub(crate) fn name(&self, path: &Path) -> Option<FolderName> {
        let relative = self.relative(path)?;
        let first = relative.components().next()?.as_os_str().to_str()?;
        let name = FolderName::try_from(first.to_owned()).ok()?;
        (path == self.path(&name)).then_some(name)
    }

    /// The random hexadecimal prefix survives common forms of escaping
    /// that change the separator or the package label.
    pub(crate) fn parent_digest<'a>(&self, path: &'a Path) -> Option<&'a str> {
        let name = self.name(path)?;
        if !name.has_parent() {
            return None;
        }
        path.parent()?.file_name()?.to_str()?.get(..DIGITS)
    }

    /// Only the originating build can use a private script output. Treat
    /// uncertain ownership as mutable, including failures to inspect the pin.
    pub(crate) fn is_private(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.native_root) else {
            return false;
        };
        let Some(std::path::Component::Normal(name)) = relative.components().next() else {
            return false;
        };
        self.native_users
            .join(name)
            .join("private")
            .try_exists()
            .unwrap_or(true)
    }

    /// Cargo home may itself be a symlink. Only allow literal components
    /// below the actual folder root when taking a directory snapshot.
    pub(crate) fn private_directory(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.native_root) else {
            return false;
        };
        self.is_private(path)
            && relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            && self.native_root.canonicalize().is_ok_and(|root| {
                path.canonicalize()
                    .is_ok_and(|dir| root.join(relative) == dir)
            })
    }

    // A symlinked target directory still names the same physical record.
    // A symlink substituted for root-output itself is not an owner.
    fn record_path(&self, record: &Path) -> CargoResult<PathBuf> {
        anyhow::ensure!(
            record.symlink_metadata()?.is_file(),
            "expected a regular build record"
        );
        if let Some(layout) = &self.paths {
            return layout
                .durable_build_path(record)
                .ok_or_else(|| anyhow::anyhow!("no durable host record for native output"));
        }
        Ok(record.canonicalize()?)
    }

    /// Native outputs have a dedicated parent. An extra sibling is outside
    /// the shared manifest, and a private owner may still change the files.
    pub(crate) fn check_public(&self, name: &FolderName) -> CargoResult<()> {
        if name.has_parent() {
            anyhow::ensure!(
                is_sealed(&self.container(name))
                    && self.only_output(name)
                    && !self.is_private(&self.path(name)),
                "expected a complete public script folder"
            );
        }
        Ok(())
    }

    /// A copy of a build directory does not own its source's writable
    /// output. That output can disappear as soon as the source reruns.
    pub(crate) fn check_user(&self, name: &FolderName, record: &Path) -> CargoResult<FolderUse> {
        let pin = self.users_for(name).join("private");
        match read_limited(&pin, MAX_PATH) {
            Ok(owner) => {
                anyhow::ensure!(
                    paths::bytes2path(&owner)? == self.record_path(record)?,
                    "private output belongs to a different build"
                );
                Ok(FolderUse::Private)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.check_public(name)?;
                let (pin, host) = self.public_pin(name, record)?;
                anyhow::ensure!(
                    read_limited(&pin, MAX_PATH)? == paths::path2bytes(&host)?,
                    "missing script folder pin for this build"
                );
                Ok(FolderUse::Public)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn previous_private(&self, record: &Path) -> Option<FolderName> {
        let record = self.record_path(record).ok()?;
        let path = paths::bytes2path(&read_limited(&record, MAX_PATH).ok()?).ok()?;
        self.name(&path).filter(|_| self.is_private(&path))
    }

    /// Release a previous private run only after a successful replacement
    /// and only when the exact record still owns the pin.
    pub(crate) fn release_private(&self, name: &FolderName, record: &Path) -> CargoResult<()> {
        let directory = self.users_for(name);
        let pin = directory.join("private");
        // A rerun without -Zbuild-cache can replace a private owner too.
        let _pin = locking::lock(&self.gc_lock, flock::lock_shared)?;
        let _lock = self.lock(name)?;
        let record = self.record_path(record)?;
        if paths::bytes2path(&read_limited(&pin, MAX_PATH)?)? == record
            && children(&directory)? == [pin.clone()]
            && paths::bytes2path(&read_limited(&record, MAX_PATH)?)? != self.path(name)
        {
            self.discard(name)?;
            fs::remove_file(pin)?;
            fs::remove_dir(directory)?;
        }
        Ok(())
    }

    /// Describe a path in a folder without the inputs that the name identifies.
    pub(crate) fn without_digest(&self, path: &Path) -> Option<PathBuf> {
        let relative = self.relative(path)?;
        let mut components = relative.components();
        let name = components.next()?.as_os_str().to_str()?.to_owned();
        let name = FolderName::try_from(name).ok()?;
        let label = &name.0[DIGITS + 1 + usize::from(name.has_parent())..];
        Some(Path::new(label).join(components))
    }

    fn lock_path(&self, name: &FolderName) -> CargoResult<PathBuf> {
        paths::create_dir_all(&self.locks)?;
        Ok(self.locks.join(format!("{}.lock", name.0)))
    }

    /// Wait until no other build creates this folder.
    pub(crate) fn lock(&self, name: &FolderName) -> CargoResult<locking::StorageLock> {
        Ok(locking::lock(
            &self.lock_path(name)?,
            flock::lock_exclusive,
        )?)
    }

    /// A recursive invocation must not wait on its own ancestor.
    pub(crate) fn try_lock(&self, name: &FolderName) -> CargoResult<Option<locking::StorageLock>> {
        Ok(locking::try_lock_exclusive(&self.lock_path(name)?)?)
    }

    /// Finished folders are immutable until exclusive storage collection.
    /// An active script can mark its directory read-only before it finishes,
    /// so check permissions only after excluding writers. Other readers can
    /// install the same folder concurrently.
    pub(crate) fn installed(&self, name: &FolderName) -> CargoResult<bool> {
        let path = self.path(name);
        if !path.try_exists()? {
            return Ok(false);
        }
        let Some(_reader) = locking::try_lock_shared(&self.lock_path(name)?)? else {
            return Ok(false);
        };
        Ok(is_sealed(&path) && (!name.has_parent() || is_sealed(&self.container(name))))
    }

    /// Create an empty folder at its final location. Return `None` if there is
    /// a complete one. Requires the lock.
    pub(crate) fn create(&self, name: &FolderName) -> CargoResult<Option<PathBuf>> {
        let path = self.path(name);
        if self.users_for(name).join("private").try_exists()? {
            anyhow::bail!("private folder is in use");
        }
        if is_sealed(&self.container(name)) && is_sealed(&path) {
            return Ok(None);
        }
        self.discard(name)?;
        paths::create_dir_all(&path)?;
        Ok(Some(path))
    }

    /// Reserve a new output location without ever replacing an existing
    /// entry. The caller holds the exclusive folder lock.
    pub(crate) fn create_private(&self, name: &FolderName) -> CargoResult<PathBuf> {
        paths::create_dir_all(&self.native_root)?;
        let path = self.path(name);
        let parent = self.container(name);
        fs::create_dir(&parent)?;
        if let Err(error) = fs::create_dir(&path) {
            let _ = fs::remove_dir(parent);
            return Err(error.into());
        }
        Ok(path)
    }

    /// Protect a complete folder.
    pub(crate) fn seal(&self, name: &FolderName) -> CargoResult<()> {
        // The time must not depend on when or where a folder was created. A
        // build compares it with the time of its own outputs.
        let time = FileTime::from_unix_time(1, 0);
        // The folder itself comes last.
        for entry in WalkDir::new(self.container(name)).contents_first(true) {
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
        remove(&self.container(name))
    }

    /// Use the host spelling on both paths. A collector in another process
    /// must be able to follow the pin outside the virtual layout.
    fn public_pin(&self, name: &FolderName, record: &Path) -> CargoResult<(PathBuf, PathBuf)> {
        anyhow::ensure!(
            record.symlink_metadata()?.is_file(),
            "expected a regular build record"
        );
        // A target can be reached through more than one symlink. Prefer
        // its physical record, retaining the existing host translation for
        // a public layout where the host path is hidden in the namespace.
        let host = match &self.paths {
            Some(layout) => layout
                .durable_build_path(record)
                .unwrap_or_else(|| layout.host(record).into_owned()),
            None => record.canonicalize()?,
        };
        let user = self
            .users_for(name)
            .join(ContentHash::of_bytes(paths::path2bytes(&host)?).to_string());
        Ok((user, host))
    }

    /// Keep the folder as long as `record`, a file in a build directory,
    /// contains its path.
    pub(crate) fn retain(&self, name: &FolderName, record: &Path) -> CargoResult<()> {
        let (user, host) = self.public_pin(name, record)?;
        paths::create_dir_all(user.parent().unwrap())?;
        paths::write_atomic(user, paths::path2bytes(&host)?)
    }

    /// This run was not verified for sharing. Only its originating build
    /// can refer to the folder. Never treat it as a completed installation.
    pub(crate) fn retain_private(&self, name: &FolderName, record: &Path) -> CargoResult<()> {
        let directory = self.users_for(name);
        paths::create_dir_all(&directory)?;
        paths::write_atomic(
            directory.join("private"),
            paths::path2bytes(&self.record_path(record)?)?,
        )
    }

    /// Return everything that neither a stored result nor a build directory
    /// needs. Requires exclusive access to the storage.
    pub(crate) fn garbage(&self, live: &BTreeSet<FolderName>) -> CargoResult<Vec<PathBuf>> {
        let mut garbage = Vec::new();
        let mut used = BTreeSet::new();
        let mut private = BTreeSet::new();
        for directory in children(&self.users)?
            .into_iter()
            .chain(children(&self.native_users)?)
        {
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
                if current.iter().any(|path| path.ends_with("private")) {
                    private.extend(name);
                } else {
                    used.extend(name);
                }
            }
        }
        for path in children(&self.root)?
            .into_iter()
            .chain(children(&self.native_root)?)
        {
            // An unshared native run can own a private, writable folder.
            // Its local pin is sufficient, and only sealed outputs are
            // eligible for reuse from cache manifests.
            let is_needed = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|name| FolderName::try_from(name.to_owned()).ok())
                .is_some_and(|name| {
                    private.contains(&name)
                        || (is_sealed(&path) && (used.contains(&name) || live.contains(&name)))
                });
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
                    // The collector and the publisher can use different
                    // spellings of Cargo home.
                    || (folder.is_absolute() && folder.ends_with(name.relative())
                        && folder.canonicalize().is_ok_and(|path| self.path(name).canonicalize().is_ok_and(|expected| path == expected)))
                    || (name.has_parent() && folder.is_absolute()
                        && folder.components().count() == 3 + name.relative().components().count()
                        && folder.ends_with(Path::new("native-out").join(name.relative())))
                    || folder == Path::new("/generated").join(name.relative())
                    || (folder.is_absolute()
                        && folder.components().count() == 3 + name.relative().components().count()
                        && folder.ends_with(Path::new("generated").join(name.relative())))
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

    #[cfg(target_os = "linux")]
    #[test]
    fn nested_claim_cannot_take_a_busy_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folders = Folders::new(&SharedStorageLayout::new(dir.path()));
        let output = name("busy");
        let lock = folders.lock(&output).unwrap();
        assert!(folders.try_lock(&output).unwrap().is_none());
        folders.create(&output).unwrap().unwrap();
        folders.seal(&output).unwrap();
        assert!(!folders.installed(&output).unwrap());
        drop(lock);
        assert!(folders.installed(&output).unwrap());
        assert!(folders.try_lock(&output).unwrap().is_some());
    }

    #[test]
    fn only_complete_public_native_folders_can_be_reused() -> CargoResult<()> {
        let storage = tempfile::tempdir()?;
        let folders = Folders::new(&SharedStorageLayout::new(storage.path()));
        let name = name("native").with_parent();
        let parent = folders.container(&name);
        let out = folders.create_private(&name)?;
        assert!(!folders.installed(&name)?);
        // A crash between sealing out and sealing its parent must allow a
        // new claim to recreate the folder.
        let mut mode = out.metadata()?.permissions();
        mode.set_readonly(true);
        fs::set_permissions(&out, mode)?;
        assert!(folders.check_public(&name).is_err());
        assert!(!folders.installed(&name)?);
        {
            let _lock = folders.lock(&name)?;
            assert_eq!(folders.create(&name)?, Some(out.clone()));
            fs::write(parent.join("extra"), b"outside")?;
            folders.seal(&name)?;
            assert!(folders.check_public(&name).is_err());
            unseal(&parent)?;
            fs::remove_file(parent.join("extra"))?;
            folders.seal(&name)?;
        }
        assert!(folders.installed(&name)?);
        let _lock = folders.lock(&name)?;
        // Another writer won the claim. Its result still needs checking.
        assert!(folders.create(&name)?.is_none());
        folders.check_public(&name)?;
        let record = storage.path().join("record");
        fs::write(&record, paths::path2bytes(&out)?)?;
        folders.retain_private(&name, &record)?;
        assert!(folders.check_public(&name).is_err());
        assert!(folders.create(&name).is_err());
        unseal(&parent)?;
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn public_pin_follows_the_build_directory_but_not_a_linked_record() -> CargoResult<()> {
        use std::os::unix::fs::symlink;
        let storage = tempfile::tempdir()?;
        let build = tempfile::tempdir()?;
        let folders = Folders::new(&SharedStorageLayout::new(storage.path()));
        let name = name("shared");
        let out = folders.create(&name)?.unwrap();
        folders.seal(&name)?;
        let record = build.path().join("root-output");
        fs::write(&record, paths::path2bytes(&out)?)?;
        let alias = build.path().join("linked");
        symlink(build.path(), &alias)?;
        let through_alias = alias.join("root-output");
        folders.retain(&name, &through_alias)?;
        assert_eq!(folders.check_user(&name, &record)?, FolderUse::Public);
        folders.retain(&name, &record)?;
        assert_eq!(
            folders.check_user(&name, &through_alias)?,
            FolderUse::Public
        );
        assert_eq!(children(&folders.users_for(&name))?.len(), 1);
        let other = build.path().join("other");
        fs::copy(&record, &other)?;
        assert!(folders.check_user(&name, &other).is_err());
        let link = build.path().join("symlink");
        symlink(&record, &link)?;
        assert!(folders.check_user(&name, &link).is_err());
        unseal(&out)?;
        Ok(())
    }

    #[test]
    fn copied_record_cannot_use_or_release_private_output() -> CargoResult<()> {
        let storage = tempfile::tempdir()?;
        let build = tempfile::tempdir()?;
        let folders = Folders::new(&SharedStorageLayout::new(storage.path()));
        let name = name("native").with_parent();
        let folder = folders.create_private(&name)?;
        let owner = build.path().join("original");
        let other = build.path().join("copy");
        fs::write(&owner, paths::path2bytes(&folder)?)?;
        folders.retain_private(&name, &owner)?;
        fs::copy(&owner, &other)?;
        folders.check_user(&name, &owner)?;
        assert!(folders.check_user(&name, &other).is_err());
        fs::write(&other, "/elsewhere")?;
        folders.release_private(&name, &other)?;
        assert!(folder.exists());
        assert!(
            !folders
                .garbage(&BTreeSet::new())?
                .contains(&folders.container(&name))
        );
        #[cfg(unix)]
        let aliases = tempfile::tempdir()?;
        #[cfg(unix)]
        let owner = {
            let alias = aliases.path().join("linked-build");
            std::os::unix::fs::symlink(build.path(), &alias)?;
            let through_alias = alias.join("original");
            folders.check_user(&name, &through_alias)?;
            assert_eq!(
                folders.previous_private(&through_alias).as_ref(),
                Some(&name)
            );
            let forged = alias.join("forged");
            std::os::unix::fs::symlink(&owner, &forged)?;
            assert!(folders.check_user(&name, &forged).is_err());
            through_alias
        };
        fs::write(&owner, "/elsewhere")?;
        folders.release_private(&name, &owner)?;
        assert!(!folder.exists());
        Ok(())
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
