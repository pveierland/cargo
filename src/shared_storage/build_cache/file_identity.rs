//! Local evidence for reusing a digest. Never part of the portable request.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

const LOCAL_FILE_IDENTITY_DOMAIN: &str = "local-file-identity-v1";

/// Linux can assign the same coarse timestamp to multiple writes, even
/// when the nanosecond field is nonzero. Sample before reading metadata
/// so we never remember a digest from a tick that is still in progress.
fn coarse_time() -> Option<Duration> {
    let mut now = std::mem::MaybeUninit::uninit();
    // SAFETY: the call writes one timespec to the supplied storage on success.
    let now = unsafe {
        if libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, now.as_mut_ptr()) != 0 {
            return None;
        }
        now.assume_init()
    };
    Some(Duration::new(
        now.tv_sec.try_into().ok()?,
        now.tv_nsec.try_into().ok()?,
    ))
}

use super::{ContentHash, KeyHasher};

pub(super) fn identity(path: &Path) -> Option<ContentHash> {
    identity_with_size(path).0
}

/// Even a file too recent to memoize can supply a read buffer hint.
pub(super) fn identity_with_size(path: &Path) -> (Option<ContentHash>, u64) {
    let Some(observed) = coarse_time() else {
        return (None, 0);
    };
    sample(path, observed)
}

fn sample(path: &Path, observed: Duration) -> (Option<ContentHash>, u64) {
    let Ok(meta) = fs::metadata(path) else {
        return (None, 0);
    };
    let size = meta.len();
    (from_metadata(path, observed, meta), size)
}

#[test]
fn recent_file_retains_its_size_without_an_identity() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let size = 128 * 1024 + 1;
    file.as_file().set_len(size).unwrap();
    // Simulate observing the clock before the file was modified.
    assert_eq!(sample(file.path(), Duration::ZERO), (None, size));
}

/// Only trust local filesystems with a high resolution inode change time.
/// Pin the mount and sample the same file descriptor used for hashing.
pub(super) fn local_identity(path: &Path, file: &fs::File) -> Option<ContentHash> {
    use std::os::fd::AsRawFd;

    let observed = coarse_time()?;
    let meta = file.metadata().ok()?;
    // Small inputs rarely amortize the additional filesystem checks.
    if meta.len() < 64 * 1024 {
        return None;
    }
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: the descriptor remains open and success initializes stat.
    let stat = unsafe {
        if libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    const ZFS: u32 = 0x2fc12fc1;
    const XFS: u32 = 0x58465342;
    if ![
        ZFS,
        XFS,
        libc::EXT4_SUPER_MAGIC as u32,
        libc::BTRFS_SUPER_MAGIC as u32,
        libc::TMPFS_MAGIC as u32,
    ]
    .contains(&(stat.f_type as u32))
    {
        return None;
    }
    from_metadata(path, observed, meta)
}

fn from_metadata(path: &Path, observed: Duration, meta: fs::Metadata) -> Option<ContentHash> {
    // Avoid reusing evidence from filesystems with second-resolution change
    // times. Restoring mtime after an edit still changes inode status time.
    if !meta.is_file() || meta.ino() == 0 || meta.ctime_nsec() == 0 {
        return None;
    }
    let changed = Duration::new(
        meta.ctime().try_into().ok()?,
        meta.ctime_nsec().try_into().ok()?,
    );
    if changed >= observed {
        return None;
    }
    let mut hash = KeyHasher::new(LOCAL_FILE_IDENTITY_DOMAIN);
    hash.bytes(path.as_os_str().as_encoded_bytes());
    hash.bytes(&meta.dev().to_le_bytes());
    hash.bytes(&meta.ino().to_le_bytes());
    hash.bytes(&meta.mode().to_le_bytes());
    hash.bytes(&meta.len().to_le_bytes());
    hash.bytes(&meta.mtime().to_le_bytes());
    hash.bytes(&meta.mtime_nsec().to_le_bytes());
    hash.bytes(&meta.ctime().to_le_bytes());
    hash.bytes(&meta.ctime_nsec().to_le_bytes());
    Some(hash.finish_hash())
}
