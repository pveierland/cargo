//! A one-entry queue for completed ephemeral disk inputs. Overlap removal
//! with the next launch, never with a reader of that same tree.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Instant;

use crate::GlobalContext;
use crate::context::JobsConfig;
use crate::shared_storage::{folders, snapshot};
use crate::util::flock;

pub(super) struct Queue {
    directory: File,
    budget: u64,
    candidate: Option<Candidate>,
    worker: Option<thread::JoinHandle<bool>>,
}

struct Candidate {
    path: PathBuf,
    directory: File,
    entries: usize,
    charge: u64,
}

#[allow(clippy::unnecessary_cast, reason = "statvfs fields vary by target")]
fn has_room(directory: &File, charge: u64, entries: usize) -> bool {
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: the directory stays open and fstatvfs initializes stat on success.
    let stat = unsafe {
        if libc::fstatvfs(directory.as_raw_fd(), stat.as_mut_ptr()) != 0 {
            return false;
        }
        stat.assume_init()
    };
    let free = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
    charge <= free / 2 && entries as u64 <= (stat.f_favail as u64) / 2
}

fn drain(path: &Path) -> bool {
    let start = Instant::now();
    let removed = folders::remove(path).is_ok();
    tracing::debug!(
        removed,
        drain_us = start.elapsed().as_micros(),
        "drained virtual input"
    );
    removed
}

impl Queue {
    pub(super) fn start(gctx: &GlobalContext, budget: u64, workers: u32) -> Option<Self> {
        let home = gctx.cargo_home().as_path_unlocked();
        let root = home.join(".virtual-retired-v1");
        if budget == 0 && !root.try_exists().ok()? {
            return None;
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&root)
            .ok()?;
        let directory = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root)
            .ok()?;
        let meta = directory.metadata().ok()?;
        // SAFETY: geteuid takes no arguments and always succeeds.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
            return None;
        }
        // Never make a busy build wait behind another build's cleanup.
        flock::try_lock_exclusive(&directory).ok()?;
        let mut queue = Queue {
            directory,
            budget,
            candidate: None,
            worker: None,
        };
        let mut entries = fs::read_dir(queue.root()).ok()?;
        if let Some(entry) = entries.next() {
            let entry = entry.ok()?;
            let child = entry.metadata().ok()?;
            if entries.next().is_some()
                || !child.is_dir()
                || child.uid() != meta.uid()
                || child.dev() != meta.dev()
                || entry.file_name() != format!("input-{}", child.ino()).as_str()
            {
                // Leave unexpected or replaced contents alone.
                return None;
            }
            let path = entry.path();
            let parallel = workers == 1
                && budget > 0
                && gctx.jobserver_from_env().is_none()
                && thread::available_parallelism().is_ok_and(|cpus| cpus.get() > 1)
                && !matches!(gctx.build_config().ok()?.jobs, Some(JobsConfig::Integer(n)) if n <= 1);
            if parallel {
                queue.worker = thread::Builder::new().spawn(move || drain(&path)).ok();
            }
            if queue.worker.is_none() && !drain(&entry.path()) {
                return None;
            }
        }
        Some(queue)
    }

    fn root(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    pub(super) fn consider(&mut self, tree: &snapshot::Captured, path: &Path) {
        // Only one large input, with a page for rounding and another for
        // metadata per member. This is a retention estimate, not a disk quota.
        let charge = tree
            .bytes
            .saturating_add((tree.entries as u64).saturating_mul(8192));
        if tree.entries < 128
            || charge > self.budget
            || self
                .candidate
                .as_ref()
                .is_some_and(|c| c.entries >= tree.entries)
        {
            return;
        }
        // Hold the original inode through launch. A changed name or a
        // replaced tree must never authorize retiring the replacement.
        if let Ok(directory) = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
        {
            self.candidate = Some(Candidate {
                path: path.to_owned(),
                directory,
                entries: tree.entries,
                charge,
            });
        }
    }

    fn join(&mut self) -> bool {
        self.worker
            .take()
            .is_none_or(|worker| worker.join().unwrap_or(false))
    }

    /// Called only once the supervised child exited successfully. Failure
    /// leaves the input inside its ordinary synchronously cleaned stage.
    pub(super) fn retire(mut self) {
        if !self.join() {
            return;
        }
        let Some(candidate) = self.candidate.take() else {
            return;
        };
        let Ok(original) = candidate.directory.metadata() else {
            return;
        };
        let dest = self.root().join(format!("input-{}", original.ino()));
        if has_room(&self.directory, candidate.charge, candidate.entries)
            && candidate
                .path
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && m.dev() == original.dev() && m.ino() == original.ino())
            && let Ok(mut path) = tempfile::TempPath::try_from_path(&candidate.path)
        {
            path.disable_cleanup(true);
            if path.persist_noclobber(dest).is_ok() {
                tracing::debug!(
                    entries = candidate.entries,
                    charge = candidate.charge,
                    "retired virtual input"
                );
            }
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // Early returns must also finish removal before releasing the lock.
        self.join();
        let _ = flock::unlock(&self.directory);
    }
}
