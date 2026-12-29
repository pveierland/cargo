//! The store lock protects directory membership, reservations and eviction.
//! A record lock pins just one generation. Retry brief contention on
//! membership only. Never wait for a pinned generation.

use std::fs::{self, File};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::ensure;
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::{Origin, Plan, SESSION, Session, exclusive, history, read_small, regular};
use crate::CargoResult;
use crate::shared_storage::keys::ContentHash;
use crate::shared_storage::locking::{self, StorageLock};
use crate::util::flock;

const MAX_ENTRIES: usize = 128;
// Reserve a fixed upper bound for each small record in the byte budget.
const RECORD_BYTES: u64 = 512;
const RECORD: &str = "seed.json";
// Older binaries remove .pending-* under the store lock. Use a different
// prefix for reservations that outlive that lock.
const RESERVED: &str = ".reserved-";
pub(super) const UPDATE: &str = ".record-";

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Record {
    key: ContentHash,
    // Advisory only. Older records have no local usage history.
    #[serde(default)]
    family: Option<u64>,
    bytes: u64,
    pub(super) compile_us: u64,
    #[serde(default)]
    capture_us: u64,
    #[serde(default)]
    restore_us: Option<u64>,
    pub(super) digest: ContentHash,
}

impl Record {
    pub(super) fn new(key: ContentHash, bytes: u64, elapsed: Duration) -> CargoResult<Self> {
        Ok(Self {
            key,
            family: None,
            bytes: bytes
                .checked_add(RECORD_BYTES)
                .ok_or_else(|| anyhow::anyhow!("oversized seed"))?,
            compile_us: elapsed.as_micros().try_into()?,
            capture_us: 0,
            restore_us: None,
            digest: ContentHash::of_bytes(&[]),
        })
    }

    /// Estimate an upper bound on one first edit's savings. Charge roughly
    /// 1 KiB/us for unmeasured transfers including hashing. Once a session
    /// has seen reuse, amortize capture over that edit and the next one.
    fn savings(&self) -> u64 {
        let transfer = self.bytes.div_ceil(1024);
        let capture = if self.capture_us == 0 {
            transfer
        } else {
            self.capture_us
        };
        let (capture, restore) = match self.restore_us {
            Some(restore) => (capture / 2, restore),
            None => (capture, transfer),
        };
        self.compile_us
            .saturating_sub(capture)
            .saturating_sub(restore)
    }

    fn value(&self, history: &history::History) -> u64 {
        let estimate = self.savings();
        self.family
            .map_or(estimate, |family| history.savings(family, estimate))
    }

    fn read(file: &File) -> CargoResult<Self> {
        let record: Self = serde_json::from_slice(&read_small(file, RECORD_BYTES)?)?;
        ensure!(record.bytes >= RECORD_BYTES);
        Ok(record)
    }

    fn write(&self, mut file: &File) -> CargoResult<()> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() as u64 <= RECORD_BYTES);
        file.rewind()?;
        file.write_all(&bytes)?;
        file.set_len(bytes.len() as u64)?;
        Ok(())
    }
}

pub(super) struct Reservation {
    staged: tempfile::TempDir,
    writer: StorageLock,
    record: Record,
}

impl Reservation {
    pub(super) fn path(&self) -> &Path {
        self.staged.path()
    }

    pub(super) fn publish(
        mut self,
        plan: &Plan,
        digest: ContentHash,
        elapsed: Duration,
    ) -> CargoResult<()> {
        let _guard = plan.lock_membership()?;
        let file = self.writer.file();
        ensure!(locking::is_current(file, &self.staged.path().join(RECORD))?);
        self.record.digest = digest;
        self.record.capture_us = elapsed.as_micros().try_into()?;
        self.record.write(file)?;
        let destination = plan.store.join(self.record.key.to_string());
        fs::rename(self.staged.path(), destination)?;
        if plan.budget >= history::BYTES * 2 {
            history::History::captured(plan, self.record.capture_us);
        }
        Ok(())
    }
}

pub(super) struct Pin {
    pub(super) path: PathBuf,
    pub(super) record: Record,
    reader: StorageLock,
}

impl Pin {
    pub(super) fn session(&self, codegen: bool) -> CargoResult<Session> {
        ensure!(fs::read_dir(&self.path)?.take(3).count() == 2);
        let session = Session::read(&self.path.join(SESSION), Origin::Frozen, codegen)?;
        ensure!(session.bytes.checked_add(RECORD_BYTES) == Some(self.record.bytes));
        Ok(session)
    }

    /// Best effort only. The last reader can discard corrupt state or
    /// record the first successful restore. Never change a pinned record,
    /// and avoid any mutation on subsequent hits.
    pub(super) fn finish(self, plan: &Plan, restored: Option<Duration>) {
        if restored.is_some() && self.record.restore_us.is_some() {
            return;
        }
        if let Err(error) = self.update(plan, restored) {
            debug!(%error, "skipping incremental seed record update");
        }
    }

    fn update(mut self, plan: &Plan, restored: Option<Duration>) -> CargoResult<()> {
        let _guard = lock_store(&plan.store)?;
        let path = self.path.join(RECORD);
        ensure!(locking::is_current(self.reader.file(), &path)?);
        drop(self.reader);
        let _writer = exclusive(&path)?;
        if let Some(elapsed) = restored {
            self.record.restore_us = Some(elapsed.as_micros().try_into()?);
            let file = tempfile::Builder::new()
                .prefix(UPDATE)
                .tempfile_in(&plan.store)?;
            self.record.write(file.as_file())?;
            file.persist(&path)?;
        } else {
            fs::remove_dir_all(&self.path)?;
        }
        Ok(())
    }
}

pub(super) fn lock_store(store: &Path) -> CargoResult<StorageLock> {
    create_private(store)?;
    exclusive(&store.join(".lock"))
}

pub(super) fn create_private(store: &Path) -> CargoResult<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(store)?;
    check_private(store)
}

pub(super) fn check_private(store: &Path) -> CargoResult<()> {
    let meta = store.symlink_metadata()?;
    ensure!(meta.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.permissions().mode() & 0o077 == 0,
            "non-private incremental seed store"
        );
    }
    Ok(())
}

impl Plan {
    /// Builds can have many eligible libraries finishing together. Virtual
    /// checks and builds contend for the same lock across checkouts.
    /// Retry only admission and publication, never advisory history updates.
    fn lock_membership(&self) -> CargoResult<StorageLock> {
        let started = Instant::now();
        self.lock_membership_with(|pause| {
            if started.elapsed() >= Duration::from_millis(25) {
                return false;
            }
            std::thread::sleep(pause);
            true
        })
    }

    pub(super) fn lock_membership_with(
        &self,
        mut wait: impl FnMut(Duration) -> bool,
    ) -> CargoResult<StorageLock> {
        create_private(&self.store)?;
        let path = self.store.join(".lock");
        let mut pause = Duration::from_micros(100);
        loop {
            if let Some(lock) = locking::try_lock_exclusive(&path)? {
                return Ok(lock);
            }
            ensure!(wait(pause), "incremental seed busy");
            pause = (pause * 2).min(Duration::from_millis(2));
        }
    }

    pub(super) fn reserve(&self, mut record: Record) -> CargoResult<Reservation> {
        record.family = Some(self.family);
        let _guard = self.admit(Some(record))?;
        let staged = tempfile::Builder::new()
            .prefix(RESERVED)
            .tempdir_in(&self.store)?;
        let writer = exclusive(&staged.path().join(RECORD))?;
        record.write(writer.file())?;
        Ok(Reservation {
            staged,
            writer,
            record,
        })
    }

    pub(super) fn pin(&self, key: ContentHash) -> CargoResult<Pin> {
        let _guard = self.admit(None)?;
        let path = self.store.join(key.to_string());
        ensure!(
            path.symlink_metadata().is_ok_and(|m| m.is_dir()),
            "no compatible incremental seed"
        );
        let reader = locking::try_lock(&path.join(RECORD), |file| {
            match flock::try_lock_shared(file) {
                Ok(()) => Ok(true),
                Err(fs::TryLockError::WouldBlock) => Ok(false),
                Err(fs::TryLockError::Error(e)) => Err(e),
            }
        })?
        .ok_or_else(|| anyhow::anyhow!("incremental seed busy"))?;
        let record = Record::read(reader.file())?;
        ensure!(record.key == key && record.bytes <= self.budget);
        Ok(Pin {
            path,
            record,
            reader,
        })
    }

    fn admit(&self, pending: Option<Record>) -> CargoResult<StorageLock> {
        // Reading the small history file is advisory. An older view affects
        // only retention priority, never identity, pins or capacity.
        let history = std::cell::LazyCell::new(|| {
            if self.budget >= history::BYTES * 2 {
                history::History::read(&self.store)
            } else {
                history::History::default()
            }
        });
        #[cfg(target_os = "linux")]
        let snapshot = if pending.is_none_or(|new| new.value(&history) > 0) {
            Snapshot::read(self, pending).ok()
        } else {
            None
        };
        let guard = self.lock_membership()?;
        #[cfg(target_os = "linux")]
        if snapshot.is_some_and(|s| s.current(&self.store).unwrap_or(false)) {
            return Ok(guard);
        }
        self.collect(pending, &history)?;
        Ok(guard)
    }

    /// Inspect only the small records here. The selected session's layout
    /// and exact sizes are checked once, outside the lock. Nobody can start
    /// a new pin while we hold the store lock, so a successful exclusive
    /// probe is enough to establish that a generation can be collected.
    fn collect(&self, pending: Option<Record>, history: &history::History) -> CargoResult<()> {
        let started = Instant::now();
        let mut entries = Vec::new();
        let mut remaining = if self.budget >= history::BYTES * 2 {
            self.budget - history::BYTES
        } else {
            history::History::remove(&self.store)?;
            self.budget
        };
        let mut slots = MAX_ENTRIES;
        let mut duplicate = false;
        let mut evicted = 0;
        for child in fs::read_dir(&self.store)? {
            let child = child?;
            let path = child.path();
            let name = child.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(UPDATE) && child.file_type()?.is_file() {
                fs::remove_file(path)?;
                continue;
            }
            if name.starts_with(".pending-") && child.file_type()?.is_dir() {
                fs::remove_dir_all(path)?;
                continue;
            }
            let reserved = name.starts_with(RESERVED);
            let key = name.parse::<ContentHash>().ok();
            if !reserved && key.is_none() {
                continue;
            }
            ensure!(child.file_type()?.is_dir());
            let record_path = path.join(RECORD);
            let file = match regular(&record_path) {
                Ok((file, _)) => file,
                Err(error) => {
                    // An absent record or a non-file cannot hold a pin.
                    // Leave inaccessible but otherwise valid entries alone.
                    match record_path.symlink_metadata() {
                        Ok(meta) if !meta.is_file() => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        _ => return Err(error),
                    }
                    fs::remove_dir_all(path)?;
                    debug!(%error, "removed incomplete incremental seed");
                    continue;
                }
            };
            let pinned = match flock::try_lock_exclusive(&file) {
                Ok(()) => {
                    flock::unlock(&file)?;
                    false
                }
                Err(fs::TryLockError::WouldBlock) => true,
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            };
            if reserved && !pinned {
                // The writer exited without publishing its reservation.
                fs::remove_dir_all(path)?;
                continue;
            }
            let record = match Record::read(&file) {
                Ok(record) if reserved || Some(record.key) == key => record,
                _ if !pinned => {
                    fs::remove_dir_all(path)?;
                    continue;
                }
                _ => anyhow::bail!("invalid pinned incremental seed"),
            };
            duplicate |= pending.is_some_and(|new| new.key == record.key);
            if pinned {
                remaining = remaining.saturating_sub(record.bytes);
                slots = slots.saturating_sub(1);
            } else {
                entries.push((record, record.value(history)));
            }
        }
        if !duplicate && let Some(record) = pending {
            entries.push((record, record.value(history)));
        }
        rank(&mut entries, remaining, slots);
        // Also enforce a newly reduced budget if this candidate cannot fit.
        let mut admitted = pending.is_none();
        for (record, value) in entries {
            let new = !duplicate && pending.is_some_and(|new| record.key == new.key);
            if record.bytes <= remaining && slots > 0 && (!new || value > 0) {
                remaining -= record.bytes;
                slots -= 1;
                admitted |= new;
            } else if !new {
                fs::remove_dir_all(self.store.join(record.key.to_string()))?;
                evicted += 1;
            }
        }
        debug!(
            evicted,
            remaining,
            elapsed_us = started.elapsed().as_micros(),
            "collected incremental seeds"
        );
        ensure!(!duplicate, "seed already present");
        ensure!(admitted, "seed exceeds retention or transfer budget");
        Ok(())
    }
}

/// A small seed with high savings per byte can leave too little room
/// for one much more valuable edit. Compare both orders before evicting
/// anything, using only the capacity left after accounting for pins.
fn rank(entries: &mut [(Record, u64)], bytes: u64, slots: usize) {
    if entries.len() <= slots
        && entries
            .iter()
            .try_fold(bytes, |left, (r, _)| left.checked_sub(r.bytes))
            .is_some()
    {
        return;
    }
    let density = |(a, av): &(Record, u64), (b, bv): &(Record, u64)| {
        (u128::from(*bv) * u128::from(a.bytes))
            .cmp(&(u128::from(*av) * u128::from(b.bytes)))
            .then_with(|| a.key.cmp(&b.key))
    };
    entries.sort_unstable_by(density);
    // Bound the extra work to an ordinary inventory plus one candidate.
    if slots == 0 || entries.len() < 2 || entries.len() > MAX_ENTRIES + 1 {
        return;
    }
    // Both orders put zero-value records last. Skipping a zero-value
    // candidate in collect therefore cannot change the estimated total.
    let savings = |entries: &[(Record, u64)]| {
        let mut left = bytes;
        let mut total = 0u128;
        let mut available = slots;
        for (record, value) in entries {
            if record.bytes <= left && available > 0 {
                left -= record.bytes;
                available -= 1;
                total += u128::from(*value);
            }
        }
        total
    };
    let original = savings(entries);
    entries.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| density(a, b)));
    if savings(entries) <= original {
        entries.sort_unstable_by(density);
    }
}

/// In a store with spare capacity nobody needs to be evicted or probed for
/// pins. Read and account for a bounded set of published records before
/// locking. Under the lock confirm the inventory is still current. Any race,
/// debris, reservation, or pressure falls back to the full collector.
#[cfg(target_os = "linux")]
pub(super) struct Snapshot(std::collections::BTreeMap<std::ffi::OsString, (File, fs::Metadata)>);

#[cfg(target_os = "linux")]
impl Snapshot {
    pub(super) fn read(plan: &Plan, pending: Option<Record>) -> CargoResult<Self> {
        ensure!(plan.budget >= history::BYTES * 2);
        check_private(&plan.store)?;
        let mut bytes = history::BYTES;
        let mut entries = std::collections::BTreeMap::new();
        if let Some(new) = pending {
            ensure!(new.bytes <= plan.budget - bytes);
            bytes += new.bytes;
        }
        for child in fs::read_dir(&plan.store)? {
            let child = child?;
            let name = child.file_name();
            if name == ".lock" || name == history::FILE || name == "mount" {
                continue;
            }
            ensure!(entries.len() + usize::from(pending.is_some()) < MAX_ENTRIES);
            ensure!(child.file_type()?.is_dir());
            let (file, meta) = regular(&child.path().join(RECORD))?;
            let record = Record::read(&file)?;
            ensure!(name.to_str() == Some(record.key.to_hex().as_str()));
            ensure!(!pending.is_some_and(|new| new.key == record.key));
            ensure!(record.bytes <= plan.budget - bytes);
            bytes += record.bytes;
            ensure!(entries.insert(name, (file, meta)).is_none());
        }
        Ok(Self(entries))
    }

    pub(super) fn current(&self, store: &Path) -> CargoResult<bool> {
        use std::os::unix::fs::MetadataExt;
        for child in fs::read_dir(store)? {
            let child = child?;
            let name = child.file_name();
            if name == ".lock" || name == history::FILE || name == "mount" {
                continue;
            }
            let Some((_, prior)) = self.0.get(&name) else {
                return Ok(false);
            };
            // Published records are replaced atomically. Keep each descriptor
            // open until this check so its inode cannot be recycled.
            if !child.file_type()?.is_dir() {
                return Ok(false);
            }
            let current = child.path().join(RECORD).symlink_metadata()?;
            if prior.dev() != current.dev()
                || prior.ino() != current.ino()
                || prior.ctime() != current.ctime()
                || prior.ctime_nsec() != current.ctime_nsec()
            {
                return Ok(false);
            }
        }
        // Removed entries can only increase available capacity.
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(bytes: u64, value: u64) -> (Record, u64) {
        let key = ContentHash::of_bytes(&bytes.to_le_bytes());
        let record = Record::new(key, bytes - RECORD_BYTES, Duration::ZERO).unwrap();
        (record, value)
    }

    #[test]
    fn retain_density_order_on_equal_or_better_total_savings() {
        // The two smaller seeds together save 11. The larger
        // alternative must beat that total, not just each individual.
        for value in [10, 11, 12] {
            let mut entries = [entry(5000, value), entry(2000, 5), entry(3000, 6)];
            rank(&mut entries, 5000, 3);
            assert_eq!(entries[0].0.bytes, if value > 11 { 5000 } else { 2000 });
        }
    }

    #[test]
    fn rank_accounts_for_slots_and_wide_totals() {
        let mut entries = [
            entry(u64::MAX, u64::MAX),
            entry(1024, u64::MAX - 2),
            entry(2048, u64::MAX - 1),
        ];
        // Both small entries fit. Their combined value exceeds u64::MAX.
        rank(&mut entries, u64::MAX, 3);
        assert_eq!(entries[0].0.bytes, 1024);
        // With a single available slot the largest entry wins outright.
        rank(&mut entries, u64::MAX, 1);
        assert_eq!(entries[0].0.bytes, u64::MAX);
    }
}
