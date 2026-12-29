//! Experimental, private rustc incremental state for a first edit after a hit.
//!
//! The build directory or unit write guard spans the restore marker, rustc
//! execution and capture. A separate lock serializes admission and eviction
//! across checkouts. Per-record locks protect copies outside the store lock.
//! Providers never see these files. Only rustc decides whether to use them.

mod history;
mod packed;
mod physical;
mod store;

pub(super) use history::Downstream;
use history::History;
pub(super) use physical::Physical;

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
// Keep compressed files out of the directory raw-only readers recognize.
const PACKED: &str = "packed-v1";

fn directory(runner: &BuildRunner<'_, '_>) -> PathBuf {
    runner.bcx.gctx.cargo_home().as_path_unlocked().join(
        if runner.bcx.gctx.virtual_paths.is_some() {
            ".virtual-check-seeds-v1"
        } else {
            ".physical-seeds-v1"
        },
    )
}

fn eligible(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    matches!(unit.mode, CompileMode::Check { test: false })
        && unit.profile.incremental
        && unit.is_local()
        && runner.bcx.ws.is_member(&unit.pkg)
        && unit.target.is_lib()
        && !unit.target.proc_macro()
}

pub(super) fn codegen(unit: &Unit) -> bool {
    matches!(unit.mode, CompileMode::Build | CompileMode::Test)
}

pub(super) fn leaves(runner: &BuildRunner<'_, '_>, physical: Option<&Physical>) -> HashSet<Unit> {
    let bcx = runner.bcx;
    if physical.is_some() {
        return bcx
            .unit_graph
            .keys()
            .filter(|unit| physical::eligible(runner, unit))
            .cloned()
            .collect();
    }
    let Some(budget) = bcx
        .gctx
        .virtual_paths
        .as_ref()
        .and_then(|p| p.seed_budget())
    else {
        return HashSet::default();
    };
    let Some(cache) = &runner.unit_cache else {
        return HashSet::default();
    };
    if bcx.build_config.export_dir.is_some() {
        return HashSet::default();
    }
    let mut leaves: HashSet<_> = bcx
        .roots
        .iter()
        .filter(|unit| eligible(runner, unit) && cache.includes_check_unit(runner, unit))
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
    // Virtual paths already provide stable rustc input and output paths.
    // Codegen sessions can cover downstream units in the same graph because
    // their private identity participates in each dependent's metadata.
    if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) && !cache.verifying()
        && !bcx.build_config.force_rebuild
        && bcx.build_config.primary_unit_rustc.is_none()
        && bcx.rustc().wrapper.is_none()
        && bcx.rustc().workspace_wrapper.is_none()
    {
        leaves.extend(
            bcx.unit_graph
                .keys()
                .filter(|unit| physical::eligible(runner, unit))
                .cloned(),
        );
    }
    leaves
}

pub(super) struct Plan {
    codegen: bool,
    physical: Option<std::sync::Arc<Physical>>,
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
    previous: Option<Previous>,
    cloned: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
enum Previous {
    Seed(ContentHash),
    LookupOnly,
}

impl Plan {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let files = runner.files();
        let live = files.leaf_incremental_dir(unit)?.to_owned();
        let gctx = runner.bcx.gctx;
        Some(Self {
            codegen: codegen(unit),
            physical: files.physical_seeds.clone(),
            live,
            observer: gctx.cache_observer().cloned(),
            marker: files.fingerprint_file_path(unit, "seed-"),
            store: directory(runner),
            family: history::family(runner, unit),
            checkout: history::checkout(runner),
            budget: files
                .physical_seeds
                .as_ref()
                .map(|p| p.budget)
                .or_else(|| gctx.virtual_paths.as_ref()?.seed_budget())?,
            locked: !matches!(
                files.layout(unit.kind).build_dir().access(),
                BuildDirAccess::Skipped { .. }
            ),
        })
    }

    // Consume the marker under the unit write guard on every dirty job,
    // including a bypass (for example when a wrapper is present). Only a
    // successful restore in this invocation may leave a new one.
    fn take_marker(&self) -> Option<Previous> {
        if !self.locked || self.marker.symlink_metadata().is_err() {
            return None;
        }
        let bytes = regular(&self.marker).and_then(|(file, _)| read_small(&file, 64));
        fs::remove_file(&self.marker).ok()?;
        match bytes.ok()?.as_slice() {
            b"lookup-only" => Some(Previous::LookupOnly),
            bytes => Some(Previous::Seed(
                std::str::from_utf8(bytes).ok()?.parse().ok()?,
            )),
        }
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
    pub(super) fn codegen(&self) -> bool {
        self.plan.codegen
    }

    /// Even if the original session no longer matches, a restored product
    /// can still serve the next checkout. Keep subsequent edits private.
    pub(super) fn after_codegen_restore(&self) -> bool {
        self.plan.codegen && self.previous.is_some()
    }

    pub(super) fn has_private_state(&self) -> bool {
        !self.plan.locked
            || !matches!(self.plan.live.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
    }

    fn key(&self, entry: ContentHash) -> ContentHash {
        // Both digests have a fixed-width, canonical encoding.
        let domain = if self.plan.physical.is_some() {
            "physical-incremental-v1"
        } else if self.plan.codegen {
            "virtual-codegen-v1"
        } else {
            "virtual-check-v1"
        };
        ContentHash::of_bytes(format!("{domain}/{}/{entry}", self.context).as_bytes())
    }

    /// An installed cache manifest identifies the exact product of the
    /// producer. Remember it without copying or even opening its seed.
    pub(super) fn restored(&self, entry: ContentHash) {
        self.remember(Previous::Seed(entry));
    }

    /// Generated inputs can invalidate the original cache entry on an edit.
    /// Remember that we restored the unit, without authorizing a seed copy.
    pub(super) fn restored_without_seed(&self) {
        self.remember(Previous::LookupOnly);
    }

    fn remember(&self, previous: Previous) {
        let plan = &self.plan;
        if !plan.locked || !matches!(plan.live.try_exists(), Ok(false)) {
            return;
        }
        let remember = || -> CargoResult<()> {
            let mut file = tempfile::NamedTempFile::new_in(plan.marker.parent().unwrap())?;
            match previous {
                Previous::Seed(entry) => write!(file, "{entry}")?,
                Previous::LookupOnly => write!(file, "lookup-only")?,
            }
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
        if self.has_private_state() {
            debug!("keeping existing leaf session private");
            return true;
        }
        let Some(Previous::Seed(entry)) = self.previous else {
            return false;
        };
        let started = Instant::now();
        let restore = || -> CargoResult<(u64, u64)> {
            let key = self.key(entry);
            let pin = plan.pin(key)?;
            let source = pin.source();
            let session = match pin.session(plan.codegen) {
                Ok(session) => session,
                Err(error) => {
                    pin.finish(plan, None);
                    return Err(error);
                }
            };
            let staged = tempfile::tempdir_in(plan.live.parent().unwrap())?;
            let copy = match session.copy(&source, staged.path()) {
                Ok(copy) => copy,
                Err(error) => {
                    // Leave usable entries alone on local I/O failures.
                    if error.downcast_ref::<io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                        )
                    }) {
                        pin.finish(plan, None);
                    }
                    return Err(error);
                }
            };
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
                bytes = session.logical_bytes(),
                stored_bytes = session.bytes,
                reflinked_bytes = copy.reflinked,
                streamed_bytes = session.logical_bytes() - copy.reflinked,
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
    pub(super) fn failed(&self, diagnostic: bool) {
        if self.cloned.is_some()
            && let Err(error) = fs::remove_dir_all(&self.plan.live)
        {
            debug!(%error, "could not discard failed incremental seed");
        } else if diagnostic
            && self.plan.codegen
            && let Some(previous) = self.previous
        {
            // A failed edit consumes no restore opportunity, even when
            // the original session was unavailable. restored() leaves
            // existing private directories alone.
            self.remember(previous);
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
            let session = Session::read(&plan.live, Origin::Compiler, plan.codegen)?;
            let _session_lock = exclusive(&plan.live.join(&session.lock))?;
            let key = self.key(entry);
            let record = Record::new(key, session.bytes, elapsed)?;
            let copy = session.capture(plan, record, started)?;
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
                stored_bytes = copy.stored,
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
    Packed { expanded: u64 },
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
    fn read(root: &Path, origin: Origin, codegen: bool) -> CargoResult<Self> {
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
                    if !matches!(origin, Origin::Compiler) {
                        #[cfg(unix)]
                        ensure!(std::os::unix::fs::MetadataExt::nlink(&metadata) == 1);
                    }
                    let size = metadata.len();
                    if item.depth() == 2 {
                        ensure!(path.extension().is_some_and(|ext| ext == "lock") && size == 0);
                        ensure!(lock.replace(path.to_owned()).is_none());
                    } else {
                        ensure!(
                            (codegen && physical::codegen_file(item.file_name()))
                                || matches!(
                                    item.file_name().to_str(),
                                    Some(
                                        "dep-graph.bin"
                                            | "query-cache.bin"
                                            | "work-products.bin"
                                            | "metadata.rmeta"
                                    )
                                )
                        );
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

    fn logical_bytes(&self) -> u64 {
        match self.origin {
            Origin::Packed { expanded } => expanded,
            _ => self.bytes,
        }
    }

    /// On byte pressure, try the unallocated space before displacing
    /// another session. The rustc session lock spans both attempts.
    fn capture(
        &self,
        plan: &Plan,
        record: Record,
        mut started: Instant,
    ) -> CargoResult<SessionCopy> {
        let mut reservation = plan.reserve_capture(record)?;
        if let Some(limit) = reservation.packed_limit() {
            let target = reservation.path().join(PACKED);
            match self.transfer(&plan.live, &target, Some(limit), |_| false) {
                Ok(copy) => {
                    reservation.publish_packed(
                        plan,
                        copy.digest,
                        started.elapsed(),
                        copy.stored,
                    )?;
                    return Ok(copy);
                }
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::FileTooLarge) =>
                {
                    // Free the staging space before ordinary admission.
                    drop(reservation);
                    let offer = record.offer(limit);
                    History::overflow(plan, started.elapsed(), offer);
                    debug!(
                        offer,
                        elapsed_us = started.elapsed().as_micros(),
                        "incremental seed exceeded packing reservation"
                    );
                    // Estimate future raw transfers independently. The
                    // outer observer still measures the entire capture.
                    started = Instant::now();
                    reservation = plan.reserve(record)?;
                }
                Err(error) => return Err(error),
            }
        }
        let target = reservation.path().join(SESSION);
        let copy = self.copy(&plan.live, &target)?;
        reservation.publish(plan, copy.digest, started.elapsed())?;
        Ok(copy)
    }

    /// Both directions copy into a fresh, unpublished directory. Never
    /// install a hard link or pass a path in the store to the compiler.
    fn copy(&self, source: &Path, target: &Path) -> CargoResult<SessionCopy> {
        #[cfg(target_os = "linux")]
        let recent = crate::shared_storage::store::recent_zfs_write;
        #[cfg(not(target_os = "linux"))]
        let recent = |_: &File| false;
        self.copy_with(source, target, recent)
    }

    fn copy_with(
        &self,
        source: &Path,
        target: &Path,
        recent: impl Fn(&File) -> bool,
    ) -> CargoResult<SessionCopy> {
        self.transfer(source, target, None, recent)
    }

    fn transfer(
        &self,
        source: &Path,
        target: &Path,
        pack_limit: Option<u64>,
        recent: impl Fn(&File) -> bool,
    ) -> CargoResult<SessionCopy> {
        let started = Instant::now();
        let mut digest = blake3::Hasher::new_derive_key("cargo.virtual-check.session.v1");
        let mut buffer = vec![0; 256 * 1024];
        let mut reflinked = 0;
        let mut fallbacks = 0;
        let mut stored = 0;
        let mut remaining = self.logical_bytes();
        fs::create_dir_all(target.join(&self.dir))?;
        for (file, size) in &self.files {
            let (mut input, metadata) = regular(&source.join(file))?;
            ensure!(metadata.len() == *size);
            #[cfg(unix)]
            if !matches!(self.origin, Origin::Compiler) {
                ensure!(std::os::unix::fs::MetadataExt::nlink(&metadata) == 1);
            }
            // Validate each length against the remaining logical budget
            // before writing any bytes. Empty files stay empty on disk.
            let logical = if matches!(self.origin, Origin::Packed { .. }) && *size != 0 {
                packed::read_length(&mut input, *size, remaining)?
            } else {
                *size
            };
            remaining -= logical;
            let mut output = File::create_new(target.join(file))?;
            let path = file.as_os_str().as_encoded_bytes();
            digest.update(&(path.len() as u64).to_le_bytes());
            digest.update(path);
            digest.update(&logical.to_le_bytes());

            let mut output_size = logical;
            match (&self.origin, pack_limit) {
                (Origin::Compiler, Some(limit)) if logical != 0 => {
                    output_size = packed::encode_file(
                        &mut input,
                        &mut output,
                        logical,
                        limit - stored,
                        &mut buffer,
                        &mut digest,
                    )?;
                }
                (Origin::Compiler, _) => {
                    // Cloning recently written rustc data can wait for a
                    // transaction on ZFS. Hash the exact stream we write.
                    chunks(&mut input, *size, &mut buffer, |chunk| {
                        output.write_all(chunk)?;
                        digest.update(chunk);
                        Ok(())
                    })?;
                }
                (Origin::Packed { .. }, _) => {
                    if logical != 0 {
                        packed::decode_file(&mut input, &mut output, *size, logical, &mut buffer)?;
                    }
                }
                (Origin::Frozen, _) => {
                    // Avoid an ioctl for tiny files. Range cloning bounds
                    // the copy even if a file grows after the inventory.
                    let length = NonZeroU64::new(*size).filter(|n| n.get() >= 4096);
                    // Shortly after capture, cloning the seed can block
                    // until ZFS commits its newly written blocks.
                    let length = length.filter(|_| !recent(&input));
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
                }
            }
            if !matches!(self.origin, Origin::Compiler) {
                // Hash the actual private destination on every restore
                // before it becomes visible at rustc's live path.
                output.rewind()?;
                chunks(&mut output, logical, &mut buffer, |chunk| {
                    digest.update(chunk);
                    Ok(())
                })?;
            }
            ensure!(input.metadata()?.len() == *size && output.metadata()?.len() == output_size);
            stored += output_size;
        }
        if remaining != 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        Ok(SessionCopy {
            digest: digest.finalize().into(),
            stored,
            reflinked,
            fallbacks,
            elapsed: started.elapsed(),
        })
    }
}

struct SessionCopy {
    digest: ContentHash,
    stored: u64,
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
