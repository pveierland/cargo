//! The namespace supervisor is the only process that can time teardown.
//! Give it one small file in the existing private, quota-managed history.
//! The build log is still an independent, complete record on older readers.
use std::fs;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::{io::Write as _, time::Duration};

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
use super::analysis::{directory, micros, supported};
#[cfg(target_os = "linux")]
use crate::GlobalContext;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Launch {
    pub(crate) file: String,
    pub(crate) start_us: u64,
}

#[cfg(target_os = "linux")]
pub(crate) fn monotonic_us() -> Option<u64> {
    let mut t = std::mem::MaybeUninit::uninit();
    // SAFETY: clock_gettime initializes the timespec on success. A Linux
    // mount namespace shares the supervisor's monotonic clock.
    let t = unsafe {
        if libc::clock_gettime(libc::CLOCK_MONOTONIC, t.as_mut_ptr()) != 0 {
            return None;
        }
        t.assume_init()
    };
    Some(micros(Duration::new(
        t.tv_sec.try_into().ok()?,
        t.tv_nsec.try_into().ok()?,
    )))
}

#[cfg(target_os = "linux")]
pub(crate) struct Supervisor(tempfile::NamedTempFile);

#[cfg(target_os = "linux")]
impl Supervisor {
    pub(crate) fn start(gctx: &GlobalContext, command: &str) -> Option<(Self, Launch)> {
        if !gctx.cli_unstable().build_analysis
            || !supported(command)
            || super::tier::history_settings(gctx).ok()?.is_none()
        {
            return None;
        }
        let dir = directory(gctx);
        fs::create_dir_all(&dir).ok()?;
        let timestamp = jiff::Timestamp::now().as_millisecond();
        let mut handle = tempfile::Builder::new()
            .prefix(&format!("{timestamp}-"))
            .suffix(".vfs")
            .rand_bytes(6)
            .tempfile_in(dir)
            .ok()?;
        // Charge the full length to retention even before completion.
        handle.write_all(&u64::MAX.to_le_bytes()).ok()?;
        let file = handle.path().file_name()?.to_str()?.to_owned();
        Some((
            Self(handle),
            Launch {
                file,
                start_us: monotonic_us()?,
            },
        ))
    }

    pub(crate) fn finish(self, elapsed: Duration) {
        use std::os::unix::fs::FileExt;
        // Only write through the descriptor we created before spawning.
        // The file can already have been pruned during a long build.
        if self
            .0
            .as_file()
            .write_all_at(&micros(elapsed).to_le_bytes(), 0)
            .is_ok()
        {
            let _ = self.0.keep();
        }
    }
}

pub(super) fn timestamp(name: &str) -> Option<i64> {
    super::analysis::record_timestamp(name.strip_suffix(".vfs")?)
}

/// Missing, incomplete or invalid timing must never hide a good build log.
pub(crate) fn cleanup_us(log: &Path, name: &str) -> Option<u64> {
    use std::io::Read as _;
    timestamp(name)?;
    let path = log.parent()?.join(name);
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() != 8 {
        return None;
    }
    let mut file = options.read(true).open(path).ok()?;
    let mut bytes = [0u8; 8];
    file.read_exact(&mut bytes).ok()?;
    let value = u64::from_le_bytes(bytes);
    (value != u64::MAX).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_storage::analysis::{Settings, prune};

    #[test]
    fn incomplete_and_unrelated_records_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("1-xxxxxx.jsonl");
        let name = "1-ABC123.vfs";
        let path = dir.path().join(name);
        for bytes in [&[][..], &[7][..], &u64::MAX.to_le_bytes()[..]] {
            fs::write(&path, bytes).unwrap();
            assert!(cleanup_us(&log, name).is_none());
        }
        fs::write(&path, 17_u64.to_le_bytes()).unwrap();
        assert_eq!(cleanup_us(&log, name), Some(17));
        assert!(cleanup_us(&log, "../1-ABC123.vfs").is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&path, dir.path().join("1-aaaaaa.vfs")).unwrap();
            assert!(cleanup_us(&log, "1-aaaaaa.vfs").is_none());
        }
        let settings = Settings {
            project: None,
            days: 1,
            mib: 1,
        };
        prune(dir.path(), 90_000_000, &settings).unwrap();
        assert!(!path.exists());
    }
}
