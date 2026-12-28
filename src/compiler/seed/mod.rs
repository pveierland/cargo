//! Experimental, private rustc incremental state for a first edit after a hit.
//!
//! The build directory or unit write guard spans the restore marker, rustc
//! execution and capture. A separate lock serializes admission and eviction
//! across checkouts. Per-record locks protect copies outside the store lock.
//! Providers never see these files. Only rustc decides whether to use them.

mod history;
mod store;

pub(super) use history::Downstream;
use history::History;

#[cfg(test)]
mod tests;

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::ensure;
use cargo_util::collections::HashSet;
use tracing::debug;

use super::layout::BuildDirAccess;
use super::{BuildRunner, CompileMode, Unit};
use crate::CargoResult;
use crate::shared_storage::analysis::{self, Event, SeedObservation};
use crate::shared_storage::keys::ContentHash;
use crate::shared_storage::locking;
use store::Record;

const MIN_COMPILE: Duration = Duration::from_millis(100);
const SESSION: &str = "incremental";

fn directory(runner: &BuildRunner<'_, '_>) -> PathBuf {
    runner
        .bcx
        .gctx
        .cargo_home()
        .as_path_unlocked()
        .join(".virtual-check-seeds-v1")
}

fn eligible(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    matches!(unit.mode, CompileMode::Check { test: false })
        && unit.profile.incremental
        && unit.is_local()
        && runner.bcx.ws.is_member(&unit.pkg)
        && unit.target.is_lib()
        && !unit.target.proc_macro()
}

pub(super) fn leaves(runner: &BuildRunner<'_, '_>) -> HashSet<Unit> {
    let bcx = runner.bcx;
    let Some(budget) = bcx
        .gctx
        .virtual_paths
        .as_ref()
        .and_then(|p| p.seed_budget())
    else {
        return HashSet::default();
    };
    if runner.unit_cache.is_none() || bcx.build_config.export_dir.is_some() {
        return HashSet::default();
    }
    let mut leaves: HashSet<_> = bcx
        .roots
        .iter()
        .filter(|unit| eligible(runner, unit))
        .cloned()
        .collect();
    // A requested workspace root can also be another root's dependency.
    for dep in bcx.unit_graph.values().flatten() {
        leaves.remove(&dep.unit);
    }
    // Decide before metadata and incremental paths are chosen. Suppressed
    // leaves use the ordinary identity, never an existing private session.
    if !leaves.is_empty() && budget >= history::BYTES * 2 {
        let history = History::read(&directory(runner));
        let checkout = history::checkout(runner);
        leaves.retain(|unit| history.admit(history::family(runner, unit), checkout));
    }
    leaves
}

pub(super) struct Plan {
    observer: Option<analysis::Sink>,
    live: PathBuf,
    marker: PathBuf,
    store: PathBuf,
    budget: u64,
    locked: bool,
    family: u64,
    checkout: Option<u64>,
}

pub(super) struct Seed {
    plan: Plan,
    context: ContentHash,
    previous: Option<ContentHash>,
    cloned: Option<(u64, u64)>,
}

impl Plan {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let files = runner.files();
        let live = files.leaf_incremental_dir(unit)?.to_owned();
        let gctx = runner.bcx.gctx;
        Some(Self {
            live,
            observer: gctx.cache_observer().cloned(),
            marker: files.fingerprint_file_path(unit, "seed-"),
            store: directory(runner),
            family: history::family(runner, unit),
            checkout: history::checkout(runner),
            budget: gctx.virtual_paths.as_ref()?.seed_budget()?,
            locked: !matches!(
                files.layout(unit.kind).build_dir().access(),
                BuildDirAccess::Skipped { .. }
            ),
        })
    }

    // Consume the marker under the unit write guard on every dirty job,
    // including a bypass (for example when a wrapper is present). Only a
    // successful restore in this invocation may leave a new one.
    fn take_marker(&self) -> Option<ContentHash> {
        if !self.locked || self.marker.symlink_metadata().is_err() {
            return None;
        }
        let bytes = regular(&self.marker).and_then(|(file, _)| read_small(&file, 64));
        fs::remove_file(&self.marker).ok()?;
        std::str::from_utf8(&bytes.ok()?).ok()?.parse().ok()
    }

    pub(super) fn bind(self, context: Option<ContentHash>) -> Option<Seed> {
        let previous = self.take_marker();
        Some(Seed {
            plan: self,
            context: context?,
            previous,
            cloned: None,
        })
    }
}

impl Seed {
    fn key(&self, entry: ContentHash) -> ContentHash {
        // Both digests have a fixed-width, canonical encoding.
        ContentHash::of_bytes(format!("virtual-check-v1/{}/{entry}", self.context).as_bytes())
    }

    /// An installed cache manifest identifies the exact product of the
    /// producer. Remember it without copying or even opening its seed.
    pub(super) fn restored(&self, entry: ContentHash) {
        let plan = &self.plan;
        if !plan.locked || !matches!(plan.live.try_exists(), Ok(false)) {
            return;
        }
        let remember = || -> CargoResult<()> {
            let mut file = tempfile::NamedTempFile::new_in(plan.marker.parent().unwrap())?;
            write!(file, "{entry}")?;
            file.persist(&plan.marker)?;
            Ok(())
        };
        if let Err(error) = remember() {
            debug!(%error, "could not remember incremental seed");
        }
    }

    /// Only a cold compiler with no preexisting state can publish. This
    /// remains true after cancellation, cache eviction or marker removal.
    pub(super) fn private_session(&mut self) -> bool {
        let plan = &self.plan;
        if !plan.locked
            || !matches!(plan.live.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            debug!("keeping existing leaf session private");
            return true;
        }
        let Some(entry) = self.previous else {
            return false;
        };
        let started = Instant::now();
        let restore = || -> CargoResult<(u64, u64)> {
            let key = self.key(entry);
            let pin = plan.pin(key)?;
            let source = pin.path.join(SESSION);
            let session = match pin.session() {
                Ok(session) => session,
                Err(error) => {
                    pin.finish(plan, None);
                    return Err(error);
                }
            };
            let staged = tempfile::tempdir_in(plan.live.parent().unwrap())?;
            let copy = session.copy(&source, staged.path())?;
            if copy.digest != pin.record.digest {
                pin.finish(plan, None);
                anyhow::bail!("incremental seed checksum mismatch");
            }
            fs::rename(staged.path(), &plan.live)?;
            // Once installed, accounting failures cannot make this session
            // eligible for publication.
            let cold_us = pin.record.compile_us;
            pin.finish(plan, Some(started.elapsed()));
            debug!(
                %key,
                bytes = session.bytes,
                reflinked_bytes = copy.reflinked,
                streamed_bytes = session.bytes - copy.reflinked,
                fallbacks = copy.fallbacks,
                copy_us = copy.elapsed.as_micros(),
                elapsed_us = started.elapsed().as_micros(),
                "cloned private incremental seed"
            );
            Ok((cold_us, started.elapsed().as_micros() as u64))
        };
        match restore() {
            Ok(costs) => {
                self.cloned = Some(costs);
                true
            }
            Err(error) => {
                debug!(%error, elapsed_us = started.elapsed().as_micros(), "skipping incremental seed");
                false
            }
        }
    }

    pub(super) fn succeeded(&self, elapsed: Duration) {
        let Some((cold_us, restore_us)) = self.cloned else {
            return;
        };
        if let Some(sink) = &self.plan.observer {
            sink.send(Event::Seed {
                observation: SeedObservation::Edited {
                    cold_us,
                    restore_us,
                    edit_us: analysis::micros(elapsed),
                },
            });
        }
        if self.plan.budget >= history::BYTES * 2
            && let Err(error) = History::edited(&self.plan, cold_us, restore_us, elapsed)
        {
            debug!(%error, "skipping incremental seed edit feedback");
        }
    }

    /// Leave the next retry cold if a compiler failed while using a newly
    /// installed copy. Always preserve the diagnostic and exit status.
    pub(super) fn failed(&self) {
        if self.cloned.is_some()
            && let Err(error) = fs::remove_dir_all(&self.plan.live)
        {
            debug!(%error, "could not discard failed incremental seed");
        }
    }

    /// Called only for a successful cold compilation whose outputs and
    /// inputs passed the ordinary cache's publication checks.
    pub(super) fn capture(&self, entry: ContentHash, elapsed: Duration) {
        if elapsed < MIN_COMPILE {
            return;
        }
        let plan = &self.plan;
        let started = Instant::now();
        let capture = || -> CargoResult<()> {
            let session = Session::read(&plan.live, Origin::Compiler)?;
            let _session_lock = exclusive(&plan.live.join(&session.lock))?;
            let key = self.key(entry);
            let record = Record::new(key, session.bytes, elapsed)?;
            let reservation = plan.reserve(record)?;
            let target = reservation.path().join(SESSION);
            fs::create_dir(&target)?;
            let copy = session.copy(&plan.live, &target)?;
            reservation.publish(plan, copy.digest, started.elapsed())?;
            if let Some(sink) = &plan.observer {
                sink.send(Event::Seed {
                    observation: SeedObservation::Captured {
                        bytes: session.bytes,
                        capture_us: analysis::micros(started.elapsed()),
                    },
                });
            }
            debug!(
                %key,
                bytes = session.bytes,
                streamed_bytes = session.bytes,
                compile_us = elapsed.as_micros(),
                copy_us = copy.elapsed.as_micros(),
                elapsed_us = started.elapsed().as_micros(),
                "captured private incremental seed"
            );
            Ok(())
        };
        if let Err(error) = capture() {
            debug!(%error, elapsed_us = started.elapsed().as_micros(), "skipping incremental seed capture");
        }
    }
}

fn exclusive(path: &Path) -> CargoResult<locking::StorageLock> {
    locking::try_lock_exclusive(path)?.ok_or_else(|| anyhow::anyhow!("incremental seed busy"))
}

fn regular(path: &Path) -> CargoResult<(File, fs::Metadata)> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file());
    Ok((file, meta))
}

fn read_small(file: &File, limit: u64) -> CargoResult<Vec<u8>> {
    // All limits here are small constants. Avoid repeated short reads
    // and reallocations when accounting for many seed records.
    let mut bytes = Vec::with_capacity(usize::try_from(limit)? + 1);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit);
    Ok(bytes)
}

enum Origin {
    Compiler,
    Frozen,
}

/// One crate, one finalized session and its lock. Reject unfamiliar rustc
/// layouts, incomplete sessions, extra files and symlinks before any cloning.
struct Session {
    origin: Origin,
    dir: PathBuf,
    lock: PathBuf,
    files: Vec<(PathBuf, u64)>,
    bytes: u64,
}

impl Session {
    fn read(root: &Path, origin: Origin) -> CargoResult<Self> {
        let mut files = Vec::new();
        let mut bytes = 0u64;
        let mut lock = None;
        let mut finalized = None;
        let mut crate_dir = None;
        let tree = walkdir::WalkDir::new(root).follow_root_links(false);
        for item in tree {
            let item = item?;
            let path = item.path().strip_prefix(root)?;
            let kind = item.file_type();
            match item.depth() {
                0 => ensure!(kind.is_dir()),
                1 if kind.is_dir() => ensure!(crate_dir.replace(path.to_owned()).is_none()),
                2 if kind.is_dir() => {
                    let name = item.file_name().to_str().unwrap_or_default();
                    ensure!(name.starts_with("s-") && !name.ends_with("-working"));
                    ensure!(finalized.replace(path.to_owned()).is_none());
                }
                2 | 3 if kind.is_file() => {
                    let metadata = item.metadata()?;
                    // rustc may link its own metadata to the output. Every
                    // file in our frozen copy must have its own inode.
                    if matches!(origin, Origin::Frozen) {
                        #[cfg(unix)]
                        ensure!(std::os::unix::fs::MetadataExt::nlink(&metadata) == 1);
                    }
                    let size = metadata.len();
                    if item.depth() == 2 {
                        ensure!(path.extension().is_some_and(|ext| ext == "lock") && size == 0);
                        ensure!(lock.replace(path.to_owned()).is_none());
                    } else {
                        ensure!(matches!(
                            item.file_name().to_str(),
                            Some(
                                "dep-graph.bin"
                                    | "query-cache.bin"
                                    | "work-products.bin"
                                    | "metadata.rmeta"
                            )
                        ));
                    }
                    files.push((path.to_owned(), size));
                    bytes = bytes
                        .checked_add(size)
                        .ok_or_else(|| anyhow::anyhow!("oversized session"))?;
                }
                _ => anyhow::bail!("unexpected incremental session layout"),
            }
        }
        let lock = lock.ok_or_else(|| anyhow::anyhow!("missing incremental lock"))?;
        let dir = finalized.ok_or_else(|| anyhow::anyhow!("missing incremental session"))?;
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let (prefix, hash) = name
            .rsplit_once('-')
            .ok_or_else(|| anyhow::anyhow!("invalid session name"))?;
        ensure!(!hash.is_empty() && hash.bytes().all(|b| b.is_ascii_alphanumeric()));
        ensure!(lock.file_stem().and_then(|n| n.to_str()) == Some(prefix));
        for name in ["dep-graph.bin", "query-cache.bin"] {
            ensure!(
                files
                    .iter()
                    .any(|(file, len)| file == &dir.join(name) && *len > 0)
            );
        }
        files.sort_unstable();
        Ok(Self {
            origin,
            dir,
            lock,
            files,
            bytes,
        })
    }

    /// Both directions copy into a fresh, unpublished directory. Never
    /// install a hard link or pass a path in the store to the compiler.
    fn copy(&self, source: &Path, target: &Path) -> CargoResult<SessionCopy> {
        let started = Instant::now();
        let mut digest = blake3::Hasher::new_derive_key("cargo.virtual-check.session.v1");
        let mut buffer = vec![0; 256 * 1024];
        let mut reflinked = 0;
        let mut fallbacks = 0;
        fs::create_dir_all(target.join(&self.dir))?;
        for (file, size) in &self.files {
            let (mut input, metadata) = regular(&source.join(file))?;
            ensure!(metadata.len() == *size);
            let mut output = File::create_new(target.join(file))?;
            let path = file.as_os_str().as_encoded_bytes();
            digest.update(&(path.len() as u64).to_le_bytes());
            digest.update(path);
            digest.update(&size.to_le_bytes());

            match self.origin {
                Origin::Compiler => {
                    // Cloning recently written rustc data can wait for a
                    // transaction on ZFS. Hash the exact stream we write.
                    chunks(&mut input, *size, &mut buffer, |chunk| {
                        output.write_all(chunk)?;
                        digest.update(chunk);
                        Ok(())
                    })?;
                }
                Origin::Frozen => {
                    #[cfg(unix)]
                    ensure!(std::os::unix::fs::MetadataExt::nlink(&metadata) == 1);
                    // Avoid an ioctl for tiny files. Range cloning bounds
                    // the copy even if a file grows after the inventory.
                    let length = NonZeroU64::new(*size).filter(|n| n.get() >= 4096);
                    if let Some(length) = length
                        && reflink_copy::ReflinkBlockBuilder::new(&input, &output, length)
                            .reflink_block()
                            .is_ok()
                    {
                        reflinked += size;
                    } else {
                        if length.is_some() {
                            // A failed range clone may leave partial data.
                            fallbacks += 1;
                            output.set_len(0)?;
                            output.rewind()?;
                            input.rewind()?;
                        }
                        chunks(&mut input, *size, &mut buffer, |chunk| {
                            output.write_all(chunk)
                        })?;
                    }
                    // Verify the private destination on both restore paths
                    // before it becomes visible at rustc's live path.
                    output.rewind()?;
                    chunks(&mut output, *size, &mut buffer, |chunk| {
                        digest.update(chunk);
                        Ok(())
                    })?;
                }
            }
            ensure!(input.metadata()?.len() == *size && output.metadata()?.len() == *size);
        }
        Ok(SessionCopy {
            digest: digest.finalize().into(),
            reflinked,
            fallbacks,
            elapsed: started.elapsed(),
        })
    }
}

struct SessionCopy {
    digest: ContentHash,
    reflinked: u64,
    fallbacks: usize,
    elapsed: Duration,
}

/// Read exactly the reserved bytes. Use explicit reads and writes to keep
/// streaming independent of the platform's choice of io::copy fast paths.
fn chunks(
    file: &mut File,
    mut remaining: u64,
    buffer: &mut [u8],
    mut consume: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    while remaining > 0 {
        let len = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..len])?;
        consume(&buffer[..len])?;
        remaining -= len as u64;
    }
    Ok(())
}
