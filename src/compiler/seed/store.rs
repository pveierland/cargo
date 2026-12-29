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

use super::{Origin, PACKED, Plan, SESSION, Session, exclusive, history, read_small, regular};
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
    // Charge stored bytes including the record. Packed sessions also
    // declare the exact expanded payload size, excluding the record.
    bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    packed_v1: Option<u64>,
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
            packed_v1: None,
            bytes: bytes
                .checked_add(RECORD_BYTES)
                .ok_or_else(|| anyhow::anyhow!("oversized seed"))?,
            compile_us: elapsed.as_micros().try_into()?,
            capture_us: 0,
            restore_us: None,
            digest: ContentHash::of_bytes(&[]),
        })
    }

    /// Compare storage offers independently of small changes in session size.
    pub(super) fn offer(&self, limit: u64) -> u16 {
        (1000 * u128::from(limit) / u128::from(self.logical_charge() - RECORD_BYTES)) as u16
    }

    fn logical_charge(&self) -> u64 {
        // Record::read rejects an overflowing expanded size.
        self.packed_v1
            .map_or(self.bytes, |size| size + RECORD_BYTES)
    }

    /// Estimate an upper bound on one first edit's savings. Charge roughly
    /// 1 KiB/us for unmeasured transfers including hashing. Once a session
    /// has seen reuse, amortize capture over that edit and the next one.
    fn savings(&self) -> u64 {
        let transfer = self.logical_charge().div_ceil(1024);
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
        if let Some(expanded) = record.packed_v1 {
            ensure!(record.bytes > RECORD_BYTES && record.bytes - RECORD_BYTES < expanded);
            ensure!(expanded.checked_add(RECORD_BYTES).is_some());
        }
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

    pub(super) fn packed_limit(&self) -> Option<u64> {
        self.record
            .packed_v1
            .map(|_| self.record.bytes - RECORD_BYTES)
    }

    pub(super) fn publish_packed(
        mut self,
        plan: &Plan,
        digest: ContentHash,
        elapsed: Duration,
        stored: u64,
    ) -> CargoResult<()> {
        ensure!(stored > 0 && self.packed_limit().is_some_and(|limit| stored <= limit));
        self.record.bytes = stored + RECORD_BYTES;
        self.finish(plan, digest, elapsed)
    }

    pub(super) fn publish(
        self,
        plan: &Plan,
        digest: ContentHash,
        elapsed: Duration,
    ) -> CargoResult<()> {
        ensure!(self.record.packed_v1.is_none());
        self.finish(plan, digest, elapsed)
    }

    fn finish(mut self, plan: &Plan, digest: ContentHash, elapsed: Duration) -> CargoResult<()> {
        let _guard = plan.lock_membership()?;
        let file = self.writer.file();
        ensure!(locking::is_current(file, &self.staged.path().join(RECORD))?);
        self.record.digest = digest;
        self.record.capture_us = elapsed.as_micros().try_into()?;
        self.record.write(file)?;
        let destination = plan.store.join(self.record.key.to_string());
        fs::rename(self.staged.path(), destination)?;
        if plan.budget >= history::BYTES * 2 {
            history::History::captured(plan, self.record.capture_us, None);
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
    pub(super) fn source(&self) -> PathBuf {
        self.path.join(if self.record.packed_v1.is_some() {
            PACKED
        } else {
            SESSION
        })
    }

    pub(super) fn session(&self, codegen: bool) -> CargoResult<Session> {
        ensure!(fs::read_dir(&self.path)?.take(3).count() == 2);
        let origin = match self.record.packed_v1 {
            Some(expanded) => Origin::Packed { expanded },
            None => Origin::Frozen,
        };
        let session = Session::read(&self.source(), origin, codegen)?;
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

    pub(super) fn reserve(&self, record: Record) -> CargoResult<Reservation> {
        self.reserve_inner(record, false)
    }

    pub(super) fn reserve_capture(&self, record: Record) -> CargoResult<Reservation> {
        self.reserve_inner(record, true)
    }

    fn reserve_inner(&self, mut record: Record, pack: bool) -> CargoResult<Reservation> {
        ensure!(record.packed_v1.is_none());
        record.family = Some(self.family);
        let (_guard, packed_charge) = self.admit(Some(record), pack)?;
        if let Some(charge) = packed_charge {
            record.packed_v1 = Some(record.bytes - RECORD_BYTES);
            record.bytes = charge;
        }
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
        let (_guard, _) = self.admit(None, false)?;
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
        ensure!(record.key == key && record.logical_charge() <= self.budget);
        Ok(Pin {
            path,
            record,
            reader,
        })
    }

    fn admit(
        &self,
        pending: Option<Record>,
        pack: bool,
    ) -> CargoResult<(StorageLock, Option<u64>)> {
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
            return Ok((guard, None));
        }
        let charge = self.collect(pending, &history, pack)?;
        Ok((guard, charge))
    }

    /// Inspect only the small records here. The selected session's layout
    /// and exact sizes are checked once, outside the lock. Nobody can start
    /// a new pin while we hold the store lock, so a successful exclusive
    /// probe is enough to establish that a generation can be collected.
    fn collect(
        &self,
        pending: Option<Record>,
        history: &history::History,
        pack: bool,
    ) -> CargoResult<Option<u64>> {
        let started = Instant::now();
        let mut entries = Vec::new();
        let mut remaining = if self.budget >= history::BYTES * 2 {
            self.budget - history::BYTES
        } else {
            history::History::remove(&self.store)?;
            self.budget
        };
        let capacity = remaining;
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
            if !pinned && record.logical_charge() > self.budget {
                fs::remove_dir_all(path)?;
                evicted += 1;
                continue;
            }
            duplicate |= pending.is_some_and(|new| new.key == record.key);
            if pinned {
                remaining = remaining.saturating_sub(record.bytes);
                slots = slots.saturating_sub(1);
            } else {
                entries.push((record, record.value(history)));
            }
        }
        if !duplicate && let Some(record) = pending {
            let value = record.value(history);
            if pack
                && record.bytes <= capacity
                && entries.iter().filter(|(_, v)| *v > 0).count() < slots
                && let Some(charge) = packing_charge(record, value, &entries, remaining)
                && history.can_pack(self.family, record.offer(charge - RECORD_BYTES))
            {
                // The offer only accounts for useful generations. Release
                // the rest before reserving their space for the writer.
                for (old, value) in entries {
                    if value == 0 {
                        fs::remove_dir_all(self.store.join(old.key.to_string()))?;
                    }
                }
                return Ok(Some(charge));
            }
            entries.push((record, value));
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
        Ok(None)
    }
}

/// Try to keep valuable incumbents before ranking or evicting. Leave
/// headroom for concurrent captures and charge actual bytes on publication.
fn packing_charge(
    record: Record,
    value: u64,
    entries: &[(Record, u64)],
    remaining: u64,
) -> Option<u64> {
    // Allow about 8 us per KiB for encoding and a subsequent decode.
    // Do not spend that CPU to protect a generation with no expected savings.
    if value <= 8 * record.bytes.div_ceil(1024) {
        return None;
    }
    let spare = entries
        .iter()
        .filter(|(_, v)| *v > 0)
        .try_fold(remaining, |left, (r, _)| left.checked_sub(r.bytes))?;
    if spare >= record.bytes {
        return None;
    }
    // Aim to save at least a third. Small sessions with many headers
    // and object files may need more than half of their original size.
    // Leave room for overlapping publications even on tight offers.
    let charge = (spare - spare.div_ceil(16)).min(record.bytes - record.bytes.div_ceil(3));
    (charge > RECORD_BYTES && charge >= record.bytes.div_ceil(3)).then_some(charge)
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
            ensure!(record.logical_charge() <= plan.budget);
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
    fn packing_requires_byte_pressure_and_a_plausible_return() {
        let (pending, _) = entry(12 * 1024, 0);
        let incumbents = [entry(1024, 100), entry(2048, 200)];
        let charge = |left, value| packing_charge(pending, value, &incumbents, left);
        assert_eq!(charge(15 * 1024, 100), None);
        assert_eq!(charge(14 * 1024, 100), Some(8 * 1024));
        // A two-thirds gap admits an image a little over half the
        // original size, with a concurrent reservation still possible.
        assert_eq!(charge(11 * 1024, 100), Some(7680));
        assert_eq!(charge(7 * 1024, 100), None);
        // An unprofitable incumbent cannot block a useful offer.
        let mixed = [entry(5 * 1024, 0), entry(3 * 1024, 200)];
        assert_eq!(packing_charge(pending, 100, &mixed, 8 * 1024), Some(4800));
        assert_eq!(
            packing_charge(pending, 100, &[entry(3072, 0)], 14 * 1024),
            None
        );
        assert_eq!(charge(1024, 100), None);
        assert_eq!(charge(8 * 1024, 0), None);
        assert_eq!(charge(8 * 1024, 96), None);
        assert_eq!(charge(8 * 1024, 97), Some(4800));
        let (huge, _) = entry(u64::MAX, 0);
        assert_eq!(
            packing_charge(huge, u64::MAX, &[], u64::MAX / 2),
            Some(u64::MAX / 2 - (u64::MAX / 2).div_ceil(16))
        );
    }

    #[test]
    fn packed_records_preserve_logical_transfer_cost_and_reject_bad_sizes() {
        let mut file = tempfile::tempfile().unwrap();
        let mut record = entry(8192, 0).0;
        record.compile_us = 1000;
        let savings = record.savings();
        assert!(
            serde_json::to_value(record)
                .unwrap()
                .get("packed_v1")
                .is_none()
        );
        record.write(&file).unwrap();
        file.rewind().unwrap();
        assert!(Record::read(&file).unwrap().packed_v1.is_none());

        record.packed_v1 = Some(record.bytes - RECORD_BYTES);
        record.bytes = 4096;
        record.write(&file).unwrap();
        file.rewind().unwrap();
        let packed = Record::read(&file).unwrap();
        assert_eq!(packed.logical_charge(), 8192);
        assert_eq!(packed.savings(), savings);

        for expanded in [0, record.bytes - RECORD_BYTES, u64::MAX] {
            record.packed_v1 = Some(expanded);
            record.write(&file).unwrap();
            file.rewind().unwrap();
            assert!(Record::read(&file).is_err());
        }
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
