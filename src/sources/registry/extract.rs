//! One bounded queue across registries for an offline `cargo fetch`.
//! Only tar extraction runs on helpers. The original package future owns
//! the completion marker, usage tracking and manifest parsing.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;

use cargo_util::collections::HashSet;
use futures::channel::oneshot;

use crate::util::cache_lock::CacheLockMode;
use crate::workspace::{PackageId, PackageSet};
use crate::{CargoResult, GlobalContext};

struct Job {
    file: File,
    dir: PathBuf,
    limit: u64,
    done: oneshot::Sender<CargoResult<u64>>,
}

#[derive(Debug, Default)]
pub(crate) struct Dispatch(Mutex<Option<Batch>>);

#[derive(Debug)]
struct Batch {
    owner: thread::ThreadId,
    count: usize,
    client: Option<jobserver::Client>,
    sender: Option<SyncSender<Job>>,
    helpers: Vec<thread::JoinHandle<()>>,
}

impl Batch {
    /// Do not reserve jobserver tokens or start threads for warm sources.
    fn start(&mut self) -> SyncSender<Job> {
        #[cfg(unix)]
        crate::util::get_umask();
        let (tx, rx) = mpsc::sync_channel::<Job>(self.count - 1);
        let rx = Arc::new(Mutex::new(rx));
        for _ in 1..self.count {
            let token = if let Some(client) = &self.client {
                match client.try_acquire() {
                    Ok(Some(token)) => Some(token),
                    Ok(None) => break,
                    Err(error) => {
                        tracing::debug!(%error, "offline extraction cannot acquire jobserver token");
                        break;
                    }
                }
            } else {
                None
            };
            let rx = rx.clone();
            let worker = thread::Builder::new().spawn(move || {
                let _token = token;
                loop {
                    let next = rx.lock().unwrap().recv();
                    let Ok(job) = next else { break };
                    if job.done.is_canceled() {
                        continue;
                    }
                    let result = super::unpack(job.limit, &job.file, &job.dir, &|_| true);
                    let _ = job.done.send(result);
                }
            });
            let Ok(worker) = worker else { break };
            self.helpers.push(worker);
        }
        tracing::debug!(
            helpers = self.helpers.len(),
            "started offline registry extraction"
        );
        self.sender = Some(tx.clone());
        tx
    }
}

impl Dispatch {
    fn activate(
        &self,
        count: usize,
        client: Option<&jobserver::Client>,
    ) -> CargoResult<Active<'_>> {
        let mut slot = self.0.lock().unwrap();
        anyhow::ensure!(slot.is_none(), "offline extraction already active");
        *slot = Some(Batch {
            owner: thread::current().id(),
            count,
            client: client.cloned(),
            sender: None,
            helpers: Vec::new(),
        });
        Ok(Active { dispatch: self })
    }

    /// Admit at most one package per helper, queue slot and caller.
    /// Otherwise ready results sit behind the entire initial work list.
    pub(crate) fn window(&self) -> Option<usize> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .filter(|batch| batch.owner == thread::current().id())
            .map(|batch| 2 * batch.count - 1)
    }

    fn sender(&self) -> Option<SyncSender<Job>> {
        let mut slot = self.0.lock().unwrap();
        let batch = slot
            .as_mut()
            .filter(|batch| batch.owner == thread::current().id())?;
        Some(batch.sender.clone().unwrap_or_else(|| batch.start()))
    }

    pub(super) async fn unpack(&self, file: File, dir: &Path, limit: u64) -> CargoResult<u64> {
        let Some(submit) = self.sender() else {
            return super::unpack(limit, &file, dir, &|_| true);
        };
        let (done, result) = oneshot::channel();
        // Never suspend a package with an open archive waiting for a
        // queue slot. A full queue makes the caller do the work instead.
        let sent = submit.try_send(Job {
            file,
            dir: dir.to_owned(),
            limit,
            done,
        });
        drop(submit);
        match sent {
            Ok(()) => result.await?,
            Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => {
                super::unpack(limit, &job.file, dir, &|_| true)
            }
        }
    }
}

struct Active<'a> {
    dispatch: &'a Dispatch,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        let batch = self.dispatch.0.lock().unwrap().take().unwrap();
        drop(batch.sender);
        for helper in batch.helpers {
            // A panic while processing a job also cancels its oneshot.
            if helper.join().is_err() {
                tracing::warn!("registry extraction helper panicked");
            }
        }
    }
}

pub(crate) fn fetch(
    gctx: &GlobalContext,
    packages: &PackageSet<'_>,
    ids: Vec<PackageId>,
    requested: u32,
) -> CargoResult<()> {
    if requested == 1 || gctx.network_allowed() {
        packages.get_many(ids)?;
        return Ok(());
    }
    let count = (requested as usize)
        .min(thread::available_parallelism().map_or(1, |n| n.get()))
        .min(ids.len());
    // Source replacement can map two IDs onto one destination. Fall back
    // for ambiguous basenames, including case-insensitive filesystems.
    let mut names = HashSet::default();
    if count < 2
        || !ids
            .iter()
            .all(|id| names.insert(id.tarball_name().to_ascii_lowercase()))
    {
        packages.get_many(ids)?;
        return Ok(());
    }

    // Drop the batch (closing the queue and joining helpers) before
    // releasing this outer guard, including on early errors and unwinding.
    let _lock = gctx.acquire_package_cache_lock(CacheLockMode::DownloadExclusive)?;
    let _active = gctx.extraction.activate(count, gctx.jobserver_from_env())?;
    packages.get_many(ids)?;
    Ok(())
}

#[test]
fn bounded_dispatch_keeps_original_file_and_cancels_pending_work() {
    use futures::FutureExt as _;
    use std::io::{Read as _, Seek as _, Write as _};

    let (tx, rx) = mpsc::sync_channel(1);
    let dispatch = Dispatch::default();
    let _active = dispatch.activate(2, None).unwrap();
    dispatch.0.lock().unwrap().as_mut().unwrap().sender = Some(tx);
    let dir = tempfile::tempdir().unwrap();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"original").unwrap();
    file.rewind().unwrap();

    // Poll once without a helper, then drop the future while it is queued.
    assert!(
        dispatch
            .unpack(file, dir.path(), 123)
            .now_or_never()
            .is_none()
    );
    // The only slot is occupied. Invalid data must now fail synchronously.
    let empty = tempfile::tempfile().unwrap();
    assert!(
        dispatch
            .unpack(empty, dir.path(), 123)
            .now_or_never()
            .unwrap()
            .is_err()
    );

    let mut queued = rx.try_recv().unwrap();
    assert!(queued.done.is_canceled());
    assert_eq!(queued.limit, 123);
    let mut bytes = Vec::new();
    queued.file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"original");
}

#[cfg(test)]
fn test_archive() -> CargoResult<File> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Seek as _;

    let mut tar = tar::Builder::new(GzEncoder::new(tempfile::tempfile()?, Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(2);
    tar.append_data(&mut header, "demo-1.0.0/data", &b"ok"[..])?;
    let mut file = tar.into_inner()?.finish()?;
    file.rewind()?;
    Ok(file)
}

#[test]
fn helper_skips_cancelled_jobs_and_joins_on_early_error() -> CargoResult<()> {
    let dir = tempfile::tempdir()?;
    let cancelled = dir.path().join("cancelled/demo-1.0.0");
    let dst = dir.path().join("demo-1.0.0");
    std::fs::create_dir_all(&cancelled)?;
    std::fs::create_dir(&dst)?;
    let dispatch = Dispatch::default();
    let (done, mut result) = oneshot::channel();
    let fail = || -> CargoResult<()> {
        let _active = dispatch.activate(2, None)?;
        assert_eq!(dispatch.window(), Some(3));
        // Send directly so inline overflow cannot satisfy the assertions.
        let sender = dispatch.sender().unwrap();
        let (abandoned, receiver) = oneshot::channel();
        drop(receiver);
        sender
            .send(Job {
                file: test_archive()?,
                dir: cancelled.clone(),
                limit: 4096,
                done: abandoned,
            })
            .unwrap();
        sender
            .send(Job {
                file: test_archive()?,
                dir: dst.clone(),
                limit: 4096,
                done,
            })
            .unwrap();
        // Return before reading the result. The active guard must join.
        anyhow::bail!("stop fetching")
    };
    assert_eq!(fail().unwrap_err().to_string(), "stop fetching");
    assert_eq!(dispatch.window(), None);
    assert_eq!(std::fs::read_dir(cancelled)?.count(), 0);
    assert_eq!(result.try_recv()?.unwrap()?, 2);
    assert_eq!(std::fs::read(dst.join("data"))?, b"ok");
    assert!(!dst.join(super::PACKAGE_SOURCE_LOCK).exists());
    Ok(())
}

#[test]
fn unpack_starts_helpers_only_on_demand_and_reports_errors() -> CargoResult<()> {
    let dispatch = Dispatch::default();
    let dir = tempfile::tempdir()?;
    let _active = dispatch.activate(2, None)?;
    assert!(
        dispatch
            .0
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .helpers
            .is_empty()
    );
    let file = tempfile::tempfile()?;
    assert!(crate::util::block_on(dispatch.unpack(file, dir.path(), 4096)).is_err());
    assert_eq!(
        dispatch.0.lock().unwrap().as_ref().unwrap().helpers.len(),
        1
    );
    Ok(())
}
