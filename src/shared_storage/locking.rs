//! Reclaimable file locks for shared object storage.
//!
//! A waiter may open a lock file just before garbage collection unlinks it, so
//! acquisition revalidates that the locked descriptor still matches the path on
//! disk. Collectors perform the same check before unlinking.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::util::flock;

/// A held storage lock.
///
/// A child process that another thread starts has a copy of the descriptor until
/// it executes its program. Closing our descriptor would keep the lock until then,
/// so release it explicitly.
#[derive(Debug)]
#[must_use]
pub(crate) struct StorageLock(File);

impl StorageLock {
    pub(crate) fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for StorageLock {
    fn drop(&mut self) {
        let _ = flock::unlock(&self.0);
    }
}

/// Opens and locks `path`, retrying if a concurrent collector unlinked the file
/// between `open` and lock acquisition.
pub(crate) fn lock(
    path: &Path,
    mut acquire: impl FnMut(&File) -> io::Result<()>,
) -> io::Result<StorageLock> {
    match try_lock(path, |file| acquire(file).map(|()| true))? {
        Some(file) => Ok(file),
        None => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "lock acquisition returned false",
        )),
    }
}

/// Opens `path` and attempts a lock operation that returns `Ok(true)` if
/// acquired or `Ok(false)` if contended.
///
/// Revalidates [`is_current`] after acquiring so an unlinked lock file is
/// transparently retried.
pub(super) fn try_lock(
    path: &Path,
    mut acquire: impl FnMut(&File) -> io::Result<bool>,
) -> io::Result<Option<StorageLock>> {
    loop {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid storage lock",
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        if !acquire(&file)? {
            return Ok(None);
        }
        if is_current(&file, path)? {
            return Ok(Some(StorageLock(file)));
        }
        let _ = flock::unlock(&file);
    }
}

/// Try to lock the current file without waiting for another owner.
fn nonblocking(
    path: &Path,
    acquire: fn(&File) -> Result<(), std::fs::TryLockError>,
) -> io::Result<Option<StorageLock>> {
    try_lock(path, |file| match acquire(file) {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    })
}

/// Return `None` if a reader or writer already holds the lock.
pub(crate) fn try_lock_exclusive(path: &Path) -> io::Result<Option<StorageLock>> {
    nonblocking(path, flock::try_lock_exclusive)
}

/// Return `None` if a writer already holds the lock.
pub(crate) fn try_lock_shared(path: &Path) -> io::Result<Option<StorageLock>> {
    nonblocking(path, flock::try_lock_shared)
}

/// Returns whether `file` is still the inode currently linked at `path`.
///
/// Must be called while holding a shared or exclusive lock on `file`.
pub(crate) fn is_current(file: &File, path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::MetadataExt as _;
        let held = file.metadata()?;
        std::fs::metadata(path)
            .map(|current| (held.dev(), held.ino()) == (current.dev(), current.ino()))
    };
    #[cfg(not(unix))]
    let result = {
        let held = same_file::Handle::from_file(file.try_clone()?)?;
        same_file::Handle::from_path(path).map(|current| held == current)
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        result => result,
    }
}

/// Check that nothing can still write to a file.
///
/// Linux does not execute a file that is open for writing. A child process that
/// another thread starts has a copy of our write descriptor until it executes its
/// program, so retry for up to 32 ms.
#[cfg(target_os = "linux")]
pub(crate) fn ensure_no_writers(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let mut delay = 125;
    loop {
        // The kernel grants a read lease only without writers.
        // SAFETY: the descriptor remains live for the entire call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) } != -1 {
            // Such a child also has a copy of this descriptor. The lease would outlive
            // ours, and a writer would then end Cargo with SIGIO.
            // SAFETY: as above.
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) } == -1 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::WouldBlock || delay > 16_000 {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_micros(delay));
        delay *= 2;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn lock_rejects_dangling_links() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let foreign = temp.path().join("foreign");
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        assert!(try_lock_exclusive(&path).is_err());
        assert!(!foreign.exists());
    }

    /// A child that another thread starts has such a copy until it runs its
    /// program.
    #[test]
    fn a_copy_of_the_descriptor_does_not_extend_a_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let held = try_lock_exclusive(&path).unwrap().unwrap();
        let _copy = held.file().try_clone().unwrap();
        drop(held);
        assert!(try_lock_exclusive(&path).unwrap().is_some());
    }

    #[test]
    fn retries_a_lock_unlinked_between_open_and_acquire() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pin");
        let mut acquisitions = 0;
        let held = lock(&path, |file| {
            acquisitions += 1;
            if acquisitions == 1 {
                let collector = File::options().read(true).write(true).open(&path)?;
                flock::lock_exclusive(&collector)?;
                std::fs::remove_file(&path)?;
                let _ = flock::unlock(&collector);
            }
            flock::lock_exclusive(file)
        })
        .unwrap();
        assert_eq!(acquisitions, 2);
        assert!(is_current(held.file(), &path).unwrap());
        assert!(try_lock_exclusive(&path).unwrap().is_none());
        let _ = flock::unlock(held.file());
        let exclusive = try_lock_exclusive(&path).unwrap().unwrap();
        let _ = flock::unlock(exclusive.file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_can_have_a_transient_inherited_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let writer = File::create(&path).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(2));
                drop(writer);
            });
            ensure_no_writers(&File::open(&path).unwrap()).unwrap();
        });
        let _busy = File::options().write(true).open(&path).unwrap();
        assert_eq!(
            ensure_no_writers(&File::open(&path).unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
    }

    /// A child that another thread starts has such a copy until it runs its
    /// program. A writer would end Cargo with `SIGIO`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_of_the_descriptor_does_not_extend_a_lease() {
        use std::os::fd::AsRawFd;
        let file = tempfile::tempfile().unwrap();
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        let reader = File::open(path).unwrap();
        drop(file);
        let copy = reader.try_clone().unwrap();
        ensure_no_writers(&reader).unwrap();
        drop(reader);
        // SAFETY: the descriptor remains live for the entire call.
        let lease = unsafe { libc::fcntl(copy.as_raw_fd(), libc::F_GETLEASE) };
        assert_eq!(lease, libc::F_UNLCK);
    }
}
