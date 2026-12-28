//! Experimental, private rustc incremental state for a first edit after a hit.
//!
//! The build directory or unit write guard spans the restore marker, rustc
//! execution and capture. The short-lived store lock serializes cloning,
//! capture and eviction across checkouts. Neither lock is held by a provider.
//! rustc alone decides whether to use the copied session.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::ensure;
use cargo_util::collections::HashSet;
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::layout::BuildDirAccess;
use super::{BuildRunner, CompileMode, Unit};
use crate::CargoResult;
use crate::shared_storage::keys::ContentHash;
use crate::shared_storage::locking;

const MIN_COMPILE: Duration = Duration::from_millis(100);
const MAX_ENTRIES: usize = 128;
// Reserve a fixed upper bound for each small record in the byte budget.
const RECORD_BYTES: u64 = 512;
const RECORD: &str = "seed.json";
const SESSION: &str = "incremental";

pub(super) fn leaves(runner: &BuildRunner<'_, '_>) -> HashSet<Unit> {
    let bcx = runner.bcx;
    if runner.unit_cache.is_none()
        || bcx
            .gctx
            .virtual_paths
            .as_ref()
            .and_then(|p| p.seed_budget())
            .is_none()
        || bcx.build_config.export_dir.is_some()
    {
        return HashSet::default();
    }
    let mut leaves: HashSet<_> = bcx
        .roots
        .iter()
        .filter(|unit| {
            matches!(unit.mode, CompileMode::Check { test: false })
                && unit.profile.incremental
                && unit.is_local()
                && bcx.ws.is_member(&unit.pkg)
                && unit.target.is_lib()
                && !unit.target.proc_macro()
        })
        .cloned()
        .collect();
    // A requested workspace root can also be another root's dependency.
    for dep in bcx.unit_graph.values().flatten() {
        leaves.remove(&dep.unit);
    }
    leaves
}

pub(super) struct Plan {
    live: PathBuf,
    marker: PathBuf,
    store: PathBuf,
    budget: u64,
    locked: bool,
}

pub(super) struct Seed {
    plan: Plan,
    context: ContentHash,
    previous: Option<ContentHash>,
    cloned: bool,
}

impl Plan {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let files = runner.files();
        let live = files.leaf_incremental_dir(unit)?.to_owned();
        let gctx = runner.bcx.gctx;
        Some(Self {
            live,
            marker: files.fingerprint_file_path(unit, "seed-"),
            store: gctx
                .cargo_home()
                .as_path_unlocked()
                .join(".virtual-check-seeds-v1"),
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
        let bytes = read_small(&self.marker, 64);
        fs::remove_file(&self.marker).ok()?;
        std::str::from_utf8(&bytes.ok()?).ok()?.parse().ok()
    }

    pub(super) fn bind(self, context: Option<ContentHash>) -> Option<Seed> {
        let previous = self.take_marker();
        Some(Seed {
            plan: self,
            context: context?,
            previous,
            cloned: false,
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
        let restore = || -> CargoResult<()> {
            let key = self.key(entry);
            let (_guard, entries) = plan.collect(None)?;
            let record = entries
                .iter()
                .find(|record| record.key == key)
                .ok_or_else(|| anyhow::anyhow!("no compatible incremental seed"))?;
            let directory = plan.store.join(key.to_string());
            let source = directory.join(SESSION);
            let session = Session::read(&source, Origin::Frozen)?;
            ensure!(session.bytes.checked_add(RECORD_BYTES) == Some(record.bytes));
            let staged = tempfile::tempdir_in(plan.live.parent().unwrap())?;
            let digest = session.copy(&source, staged.path())?;
            if digest != record.digest {
                fs::remove_dir_all(directory)?;
                anyhow::bail!("incremental seed checksum mismatch");
            }
            fs::rename(staged.path(), &plan.live)?;
            debug!(%key, bytes = session.bytes, elapsed_us = started.elapsed().as_micros(), "cloned private incremental seed");
            Ok(())
        };
        match restore() {
            Ok(()) => {
                self.cloned = true;
                true
            }
            Err(error) => {
                debug!(%error, elapsed_us = started.elapsed().as_micros(), "skipping incremental seed");
                false
            }
        }
    }

    /// Leave the next retry cold if a compiler failed while using a newly
    /// installed copy. Always preserve the diagnostic and exit status.
    pub(super) fn failed(&self) {
        if self.cloned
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
            let mut record = Record {
                key,
                bytes: session
                    .bytes
                    .checked_add(RECORD_BYTES)
                    .ok_or_else(|| anyhow::anyhow!("oversized seed"))?,
                compile_us: elapsed.as_micros().try_into()?,
                digest: ContentHash::of_bytes(&[]),
            };
            let (_guard, _) = plan.collect(Some(record))?;
            let staged = tempfile::Builder::new()
                .prefix(".pending-")
                .tempdir_in(&plan.store)?;
            let target = staged.path().join(SESSION);
            fs::create_dir(&target)?;
            record.digest = session.copy(&plan.live, &target)?;
            let data = serde_json::to_vec(&record)?;
            ensure!(data.len() as u64 <= RECORD_BYTES);
            fs::write(staged.path().join(RECORD), data)?;
            fs::rename(staged.path(), plan.store.join(key.to_string()))?;
            debug!(%key, bytes = session.bytes, compile_us = record.compile_us, elapsed_us = started.elapsed().as_micros(), "captured private incremental seed");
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

fn regular(path: &Path) -> CargoResult<File> {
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
    Ok(file)
}

fn read_small(path: &Path, limit: u64) -> CargoResult<Vec<u8>> {
    let mut bytes = Vec::new();
    regular(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit);
    Ok(bytes)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Record {
    key: ContentHash,
    bytes: u64,
    compile_us: u64,
    digest: ContentHash,
}

impl Record {
    fn read(path: &Path, key: ContentHash) -> CargoResult<Self> {
        ensure!(path.symlink_metadata()?.is_dir());
        ensure!(fs::read_dir(path)?.take(3).count() == 2);
        let record: Self = serde_json::from_slice(&read_small(&path.join(RECORD), RECORD_BYTES)?)?;
        ensure!(record.key == key);
        let session = Session::read(&path.join(SESSION), Origin::Frozen)?;
        ensure!(session.bytes.checked_add(RECORD_BYTES) == Some(record.bytes));
        Ok(record)
    }
}

impl Plan {
    /// Reserve space before starting a copy. Prefer the largest potential
    /// saving per byte, using the observed cold compiler time as an estimate.
    fn collect(&self, pending: Option<Record>) -> CargoResult<(locking::StorageLock, Vec<Record>)> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&self.store)?;
        let meta = self.store.symlink_metadata()?;
        ensure!(meta.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                meta.permissions().mode() & 0o077 == 0,
                "non-private incremental seed store"
            );
        }
        let guard = exclusive(&self.store.join(".lock"))?;
        let started = Instant::now();
        let mut entries = Vec::new();
        for child in fs::read_dir(&self.store)? {
            let child = child?;
            let path = child.path();
            let name = child.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(".pending-") && child.file_type()?.is_dir() {
                fs::remove_dir_all(path)?;
                continue;
            }
            let Ok(key) = name.parse() else { continue };
            match Record::read(&path, key) {
                Ok(record) => entries.push(record),
                Err(_) if child.file_type()?.is_dir() => fs::remove_dir_all(path)?,
                Err(error) => return Err(error),
            }
        }
        let duplicate = pending.is_some_and(|new| entries.iter().any(|old| old.key == new.key));
        if !duplicate && let Some(record) = pending {
            entries.push(record);
        }
        entries.sort_unstable_by(|a, b| {
            (u128::from(b.compile_us) * u128::from(a.bytes))
                .cmp(&(u128::from(a.compile_us) * u128::from(b.bytes)))
        });
        // Also enforce a newly reduced budget if this candidate cannot fit.
        let mut remaining = self.budget;
        let mut retained = Vec::new();
        let mut evicted = 0;
        let mut admitted = pending.is_none();
        for record in entries {
            let new = !duplicate && pending.is_some_and(|new| record.key == new.key);
            if record.bytes <= remaining && retained.len() < MAX_ENTRIES {
                remaining -= record.bytes;
                retained.push(record);
                admitted |= new;
            } else if !new {
                fs::remove_dir_all(self.store.join(record.key.to_string()))?;
                evicted += 1;
            }
        }
        debug!(
            evicted,
            elapsed_us = started.elapsed().as_micros(),
            "collected incremental seeds"
        );
        ensure!(!duplicate, "seed already present");
        ensure!(admitted, "seed exceeds retention budget");
        Ok((guard, retained))
    }
}

enum Origin {
    Compiler,
    Frozen,
}

/// One crate, one finalized session and its lock. Reject unfamiliar rustc
/// layouts, incomplete sessions, extra files and symlinks before any cloning.
struct Session {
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
        Ok(Self { lock, files, bytes })
    }

    /// Both directions copy into a fresh, unpublished directory. Never
    /// install a hard link or pass a path in the store to the compiler.
    fn copy(&self, source: &Path, target: &Path) -> CargoResult<ContentHash> {
        let mut digest = blake3::Hasher::new_derive_key("cargo.virtual-check.session.v1");
        for (file, size) in &self.files {
            let dest = target.join(file);
            fs::create_dir_all(dest.parent().unwrap())?;
            let input = regular(&source.join(file))?;
            ensure!(input.metadata()?.len() == *size);
            let mut output = File::create_new(dest)?;
            // Bound both paths by the reserved size, even if an external
            // process grows the source after the session was inventoried.
            if let Some(length) = NonZeroU64::new(*size)
                && reflink_copy::ReflinkBlockBuilder::new(&input, &output, length)
                    .reflink_block()
                    .is_err()
            {
                ensure!(io::copy(&mut input.take(*size), &mut output)? == *size);
            }
            output.rewind()?;
            let path = file.as_os_str().as_encoded_bytes();
            digest.update(&(path.len() as u64).to_le_bytes());
            digest.update(path);
            digest.update(&size.to_le_bytes());
            ensure!(io::copy(&mut output.take(size.saturating_add(1)), &mut digest)? == *size);
        }
        Ok(digest.finalize().into())
    }
}
