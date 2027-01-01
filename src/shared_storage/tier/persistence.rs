//! Best-effort persistence for a single build, including any exclusive retry.
//!
//! One coordinator establishes the tier and forks connections on demand.
//! Local publication records a small intent
//! before notifying it. The manifest digest commits to the complete set of
//! members, so neither the channel nor the outbox needs to hold open files.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::ensure;
use cargo_util::paths;
#[cfg(test)]
use itertools::Itertools;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use super::{Blob, Fetch, Import, Payload, PrefetchStop, Publication, RegistryArchive, Root};
use super::{
    Candidate, ContentHash, Index, LookupKey, MAX_CANDIDATES, MAX_INDEX, SharedStorageLayout, Tier,
    decode_index, fetch_shared, publish_with_hint,
};
#[cfg(test)]
use super::{directory::Directory, fetch, publish};
use crate::shared_storage::store::Store;
use crate::shared_storage::{locking, read_limited};
use crate::util::flock;
use crate::{CargoResult, GlobalContext};

const OUTBOX_DOMAIN: &[u8] = b"cargo-storage-outbox-v1";
const SUMMARY_RECORD: &str = "storage-summary-v1";
const MAX_PRIVATE_INDEX_BYTES: usize = 32 << 20;

const PREFETCH: Duration = Duration::from_millis(250);
const FLUSH: Duration = Duration::from_millis(500);
// Only fixed-size intents are durable. A writer adds at most two MiB of intent
// data, independent of payload sizes. It also retries at most this many of the
// intents that earlier writers left at a time.
const MAX_PENDING: usize = 4096;
// Bound the priority indexes independently of the size of the unit graph.
// The remaining keys stay in discovery order in the planner's allocation.
const MAX_KEYS: usize = 4096;
const LOOKUP_BATCH: usize = 128;
/// Hand the first few results back before starting the scheduler.
const INITIAL_LOOKUPS: usize = 4;
/// Bound the critical-path cost of all late registry imports together.
/// This budget cannot extend the provider's existing prefetch deadline.
const LIBRARY_WAIT: Duration = Duration::from_millis(80);
const MAX_READERS: usize = 4;
const MAX_WRITERS: usize = 4;
const MAX_UPLOADED: usize = 4096;
const CHANNEL: usize = 32;
/// The total time that the builds of a process wait for the outbox. Another
/// process can be suspended while it holds the lock.
const PATIENCE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Intent {
    key: LookupKey,
    entry: ContentHash,
    candidate: ContentHash,
}

impl Intent {
    fn new(key: LookupKey, candidate: &Candidate) -> CargoResult<Self> {
        Ok(Self {
            key,
            entry: candidate.entry,
            candidate: ContentHash::of_bytes(&serde_json::to_vec(candidate)?),
        })
    }

    /// The position of this exact candidate, if still listed.
    fn position(&self, index: &Index) -> CargoResult<Option<usize>> {
        for (position, candidate) in index.candidates.iter().enumerate() {
            if candidate.entry == self.entry && Self::new(self.key, candidate)? == *self {
                return Ok(Some(position));
            }
        }
        Ok(None)
    }

    /// Whether the index can demand anything because of this intent. Unlike
    /// [`Intent::demand`], this does not depend on the files of the candidate.
    fn is_mentioned(&self, layout: &SharedStorageLayout) -> CargoResult<bool> {
        let bytes = read_limited(&layout.index_entry(self.key), MAX_INDEX)?;
        let index = decode_index(&bytes)?;
        // A bounded index can drop a manifest that another key retains.
        Ok(index.has_records() || index.candidates.iter().any(|c| c.entry == self.entry))
    }

    /// Whether the store still has everything that an upload needs.
    fn has_files(&self, layout: &SharedStorageLayout) -> CargoResult<bool> {
        if !layout.manifest_path(self.entry).try_exists()? {
            return Ok(false);
        }
        for hash in super::members(layout, self.entry)? {
            if !layout.object_path(hash).try_exists()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn demand(&self, store: &Store) -> CargoResult<Demand> {
        let mut index = store.current_index(self.key)?;
        if let Some(position) = self.position(&index)?
            && self.has_files(&store.layout)?
        {
            // Only this candidate survives the local index read.
            return Ok(Demand::List(index.candidates.swap_remove(position)));
        }
        Ok(match index.has_records() {
            true => Demand::Withdraw(index),
            false => Demand::Nothing,
        })
    }
}

/// What the destination has to learn because of an intent. The local index
/// decides, so this can change until the intent is removed.
enum Demand {
    /// The index lists the candidate and its files are present.
    List(Candidate),
    /// There is no such candidate, but the index has withdrawn outputs. The
    /// intent can be the only one that reports them.
    Withdraw(Index),
    Nothing,
}

impl Demand {
    /// Whether nothing is left to do after a delivery that met `earlier`.
    fn is_met_by(&self, earlier: &Self) -> bool {
        match (self, earlier) {
            (Self::Nothing, _) | (Self::List(_), Self::List(_)) => true,
            // The records stay in the index after the destination has them.
            (Self::Withdraw(index), Self::Withdraw(reported)) => {
                let mut unreported = index.clone();
                unreported.retain_new_records(reported);
                !unreported.has_records()
            }
            _ => false,
        }
    }
}

/// Reclaim stale intents even for destinations that Cargo no longer contacts.
/// The collector retains the indexes of the given keys. It holds the exclusive
/// store lock, so there are no writers or retries in progress.
pub(in crate::shared_storage) fn collect_obsolete_intents(
    layout: &SharedStorageLayout,
    retained: &BTreeSet<ContentHash>,
    remove: &mut Vec<PathBuf>,
) -> CargoResult<()> {
    visit_intents(&layout.root, |intent, path| {
        if !retained.contains(&intent.key.as_hash()) || !intent.is_mentioned(layout)? {
            remove.push(path);
        }
        Ok(())
    })
}

pub(in crate::shared_storage) fn pending_uploads(root: &Path) -> CargoResult<usize> {
    let mut count = 0;
    visit_intents(root, |_, _| {
        count += 1;
        Ok(())
    })?;
    Ok(count)
}

fn visit_intents(
    root: &Path,
    mut visit: impl FnMut(Intent, PathBuf) -> CargoResult<()>,
) -> CargoResult<()> {
    let dir = root.join(".outbox");
    if !dir.try_exists()? {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(&dir)
        .follow_root_links(false)
        .min_depth(2)
        .max_depth(2)
    {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type().is_file()
            || path.extension().is_none_or(|ext| ext != "json")
            || path
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .is_none_or(|s| ContentHash::from_hex(s).is_err())
        {
            continue;
        }
        let bytes = match read_limited(path, 512) {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => continue,
            result => result?,
        };
        if let Ok(intent) = serde_json::from_slice::<Intent>(&bytes)
            && path.file_stem() == Some(ContentHash::of_bytes(&bytes).to_hex().as_str().as_ref())
        {
            visit(intent, entry.into_path())?;
        }
    }
    Ok(())
}

#[derive(Default)]
enum Turn {
    #[default]
    Fresh,
    Recovered,
}

#[derive(Default)]
enum Window {
    #[default]
    Complete,
    Partial,
}

/// An intent that this process has to deliver.
struct Request {
    origin: Origin,
    place: Place,
    /// Announcements that did not end yet. Each will queue the request.
    announcements: usize,
    /// A one-shot hint for the first delivery only, never persisted in Intent.
    try_create: bool,
}

/// Who wrote the file of an intent. This process keeps an intent that it needs
/// in memory. The file is then for a later process, so its removal by a peer
/// does not cancel the delivery.
enum Origin {
    /// This process. The file counts towards [`MAX_PENDING`].
    Added(Intent),
    /// Another process. Only the file describes the intent. A peer that removes
    /// it has taken care of the delivery.
    Recovered,
    /// Another process, but this one needs the delivery as well.
    Adopted(Intent),
}

enum Place {
    Queued,
    /// Announced for the first time, in delivery or deferred to a later process.
    Outside,
}

impl Request {
    fn added(intent: Intent, try_create: bool) -> Self {
        Self {
            origin: Origin::Added(intent),
            try_create,
            place: Place::Outside,
            announcements: 0,
        }
    }

    fn recovered() -> Self {
        Self {
            origin: Origin::Recovered,
            try_create: false,
            place: Place::Queued,
            announcements: 0,
        }
    }

    fn intent(&self) -> Option<Intent> {
        match self.origin {
            Origin::Added(intent) | Origin::Adopted(intent) => Some(intent),
            Origin::Recovered => None,
        }
    }

    fn adopt(&mut self, intent: Intent) {
        if matches!(self.origin, Origin::Recovered) {
            self.origin = Origin::Adopted(intent);
        }
    }

    /// Whether a delivery follows that starts after the current one.
    fn is_delivered_again(&self) -> bool {
        self.announcements > 0 || matches!(self.place, Place::Queued)
    }
}

#[derive(Default)]
struct Backlog {
    // Includes announced, in-flight and deferred entries. A peer may create
    // the same intent after our scan without ever delivering it.
    owned: BTreeMap<PathBuf, Request>,
    /// The number of requests with [`Origin::Added`]. The others must not
    /// prevent new ones while the destination is slow or unavailable.
    added: usize,
    fresh: VecDeque<PathBuf>,
    recovered: VecDeque<PathBuf>,
    turn: Turn,
    window: Window,
}

impl Backlog {
    fn scan(dir: &Path) -> io::Result<Self> {
        let mut recovered = VecDeque::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                recovered.push_back(path);
                if recovered.len() > MAX_PENDING {
                    break;
                }
            }
        }
        // Vary the first retry across short commands, including when one
        // permanently unavailable item sits at the head of the directory.
        recovered.make_contiguous().shuffle(&mut rand::rng());
        let window = if recovered.len() > MAX_PENDING {
            recovered.truncate(MAX_PENDING);
            Window::Partial
        } else {
            Window::Complete
        };
        Ok(Self {
            recovered,
            window,
            ..Self::default()
        })
    }

    fn track_recovered(mut self) -> Self {
        let recovered = self.recovered.iter().cloned();
        self.owned
            .extend(recovered.map(|p| (p, Request::recovered())));
        self
    }

    fn len(&self) -> usize {
        self.fresh.len() + self.recovered.len()
    }

    fn push(&mut self, path: &Path) {
        if let Some(request) = self.owned.get_mut(path)
            && matches!(request.place, Place::Outside)
        {
            request.place = Place::Queued;
            self.fresh.push_back(path.to_owned());
        }
    }

    fn pop(&mut self) -> Option<PathBuf> {
        let path = match self.turn {
            Turn::Fresh => self
                .fresh
                .pop_front()
                .or_else(|| self.recovered.pop_front()),
            Turn::Recovered => self
                .recovered
                .pop_front()
                .or_else(|| self.fresh.pop_front()),
        };
        self.turn = match self.turn {
            Turn::Fresh => Turn::Recovered,
            Turn::Recovered => Turn::Fresh,
        };
        if let Some(request) = path.as_ref().and_then(|path| self.owned.get_mut(path)) {
            request.place = Place::Outside;
        }
        path
    }
}

struct Outbox {
    dir: PathBuf,
    repository: ContentHash,
    pending: AtomicUsize,
    ready: Mutex<Backlog>,
    /// What remains of [`PATIENCE`].
    patience: Mutex<Duration>,
    // The stripes cover only this process. Conditional writes still
    // protect against other clients and repository replacement.
    publishers: [Mutex<()>; 64],
}

impl Outbox {
    fn open(store: &Store, destination: &Path, repository: ContentHash) -> CargoResult<Self> {
        let mut id = blake3::Hasher::new();
        id.update(OUTBOX_DOMAIN);
        id.update(repository.to_hex().as_str().as_bytes());
        id.update(paths::path2bytes(destination)?.as_ref());
        let dir = store
            .layout
            .root
            .join(".outbox")
            .join(id.finalize().to_hex().as_str());
        paths::create_dir_all(&dir)?;
        let ready = Backlog::scan(&dir)?.track_recovered();
        Ok(Self {
            dir,
            repository,
            pending: AtomicUsize::new(ready.len()),
            publishers: std::array::from_fn(|_| Mutex::new(())),
            ready: Mutex::new(ready),
            patience: Mutex::new(PATIENCE),
        })
    }

    /// Write an intent. The caller then lists the candidate in the local index
    /// and calls [`Outbox::submit`].
    fn announce_with_hint(&self, intent: Intent, try_create: bool) -> CargoResult<Announced> {
        let path = self.path(&intent)?;
        let lock = self.try_lock();
        {
            // The request exists from here on, so that builds without the lock
            // cannot exceed the limit and no acknowledgement removes it.
            let ready = &mut *self.ready.lock().unwrap();
            let request = match ready.owned.entry(path.clone()) {
                btree_map::Entry::Occupied(entry) => entry.into_mut(),
                btree_map::Entry::Vacant(entry) => {
                    ensure!(ready.added < MAX_PENDING, "storage outbox full");
                    ready.added += 1;
                    self.pending.fetch_add(1, Ordering::Relaxed);
                    entry.insert(Request::added(intent, try_create))
                }
            };
            request.adopt(intent);
            request.announcements += 1;
        }
        // Do not hold the queue through file I/O. This process can deliver the
        // intent without the file.
        if let Err(error) = self.persist(&intent, &path) {
            tracing::debug!(%error, "could not save a storage upload for a later process");
        }
        Ok(Announced { path, _lock: lock })
    }

    /// End an announcement and queue its request, even if the index does not
    /// list the candidate. The delivery then discards it. Returns the number of
    /// requests in the queue.
    fn submit(&self, upload: Announced) -> usize {
        let mut ready = self.ready.lock().unwrap();
        if let Some(request) = ready.owned.get_mut(&upload.path) {
            request.announcements -= 1;
        }
        ready.push(&upload.path);
        ready.len()
    }

    /// Processes agree on the files in the outbox under this lock. A build holds
    /// it while it writes an intent and lists the candidate in the local index.
    /// So whoever holds it and finds that the index omits a candidate can
    /// remove the intent, and a process can end at any time without losing one.
    fn lock_path(&self) -> PathBuf {
        self.dir.with_extension("lock")
    }

    /// Returns `None` if another process does not release the lock. That process
    /// can remove the file of a new intent, but this one still delivers it.
    fn try_lock(&self) -> Option<locking::StorageLock> {
        let started = Instant::now();
        let patience = *self.patience.lock().unwrap();
        let path = self.lock_path();
        let lock = loop {
            match locking::try_lock_exclusive(&path) {
                Ok(None) if started.elapsed() < patience => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(lock) => break lock,
                Err(error) => {
                    tracing::debug!(%error, "could not lock the storage outbox");
                    break None;
                }
            }
        };
        let mut patience = self.patience.lock().unwrap();
        *patience = patience.saturating_sub(started.elapsed());
        lock
    }

    /// Equal intents have one file, so repeated builds do not fill the outbox
    /// while the destination is unavailable.
    fn path(&self, intent: &Intent) -> CargoResult<PathBuf> {
        let hash = ContentHash::of_bytes(&serde_json::to_vec(intent)?);
        Ok(self.dir.join(format!("{hash}.json")))
    }

    /// Keep the file of a peer, unless an interruption of the system truncated
    /// it.
    fn persist(&self, intent: &Intent, path: &Path) -> CargoResult<()> {
        let bytes = serde_json::to_vec(intent)?;
        if read_limited(path, 512).is_ok_and(|current| current == bytes) {
            return Ok(());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        tmp.write_all(&bytes)?;
        tmp.persist(path)?;
        Ok(())
    }

    fn next(&self) -> Option<PathBuf> {
        let mut ready = self.ready.lock().unwrap();
        if let Some(path) = ready.pop() {
            return Some(path);
        }
        // Multiple processes can collectively exceed one writer's window.
        // Only rescan after the previous window was fully acknowledged.
        // A failed item must never cause an unbounded retry loop.
        if matches!(ready.window, Window::Partial) && self.pending.load(Ordering::Relaxed) == 0 {
            let Ok(next) = Backlog::scan(&self.dir) else {
                self.pending.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            self.pending.fetch_add(next.len(), Ordering::Relaxed);
            *ready = next.track_recovered();
            return ready.pop();
        }
        None
    }

    /// Forget an intent, or queue it again if the local index has changed since
    /// the delivery in a way that the destination has to know. If this fails,
    /// the intent stays pending for a later process.
    fn acknowledge(&self, store: &Store, path: &Path, met: Demand) -> CargoResult<()> {
        // A worker can wait, because nothing waits for it without a limit.
        let _lock = locking::lock(&self.lock_path(), flock::lock_exclusive)?;
        if let Some((intent, _)) = self.intent(path)?
            && !intent.demand(store)?.is_met_by(&met)
        {
            self.persist(&intent, path)?;
            let mut ready = self.ready.lock().unwrap();
            if let Some(request) = ready.owned.get_mut(path) {
                request.adopt(intent);
            }
            ready.push(path);
            return Ok(());
        }
        // Hold the queue until the file is gone. A build without the lock could
        // otherwise announce the intent again in between.
        let mut ready = self.ready.lock().unwrap();
        if (ready.owned.get(path)).is_some_and(Request::is_delivered_again) {
            return Ok(());
        }
        // An older client can remove the same file.
        match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        if let Some(request) = ready.owned.remove(path) {
            if matches!(request.origin, Origin::Added(_)) {
                ready.added -= 1;
            }
            self.pending.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Take a fresh request's hint before any fallible delivery work. Retries
    /// and acknowledgements only need the intent itself.
    fn intent(&self, path: &Path) -> CargoResult<Option<(Intent, bool)>> {
        let mut ready = self.ready.lock().unwrap();
        if let Some(request) = ready.owned.get_mut(path)
            && let Some(intent) = request.intent()
        {
            return Ok(Some((intent, std::mem::take(&mut request.try_create))));
        }
        drop(ready);
        let bytes = match read_limited(path, 512) {
            Ok(bytes) => bytes,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let name = ContentHash::of_bytes(&bytes).to_hex();
        if path.file_stem() != Some(name.as_str().as_ref()) {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&bytes)
            .ok()
            .map(|intent| (intent, false)))
    }

    /// Meet what the local index demands. Returns what the destination knows
    /// now, for [`Outbox::acknowledge`].
    fn replay(&self, tier: &mut dyn Tier, store: &Store, path: &Path) -> CargoResult<Demand> {
        let Some((intent, try_create)) = self.intent(path)? else {
            return Ok(Demand::Nothing);
        };
        // A newer root may no longer contain this precise request. Never
        // publish a reread index with the closure of an older manifest.
        let mut hash = DefaultHasher::new();
        intent.key.hash(&mut hash);
        let stripe = hash.finish() as usize % self.publishers.len();
        let _guard = self.publishers[stripe].lock().unwrap();
        let demand = intent.demand(store)?;
        if !matches!(demand, Demand::Nothing) {
            ensure!(
                tier.repository()? == Some(self.repository),
                "storage repository changed"
            );
        }
        match &demand {
            Demand::List(candidate) => {
                if let Err(error) =
                    publish_with_hint(tier, &store.layout, intent.key, candidate, try_create)
                {
                    // Provider errors can be transient too. Only discard when
                    // the local closure has actually been evicted.
                    return match intent.demand(store)? {
                        Demand::List(_) => Err(error),
                        Demand::Withdraw(_) | Demand::Nothing => Ok(Demand::Nothing),
                    };
                }
                tracing::trace!(key = %intent.key, "storage publication acknowledged");
            }
            Demand::Withdraw(index) => super::withdraw(tier, &store.layout, intent.key, index)?,
            Demand::Nothing => {}
        }
        Ok(demand)
    }
}

/// An intent whose candidate the local index does not have to list yet.
#[must_use]
struct Announced {
    path: PathBuf,
    _lock: Option<locking::StorageLock>,
}

/// An upload that the worker receives when this is dropped. A build that cannot
/// update the local index has nothing to undo.
#[must_use]
pub(crate) struct Submission<'a> {
    persistence: &'a Persistence,
    outbox: &'a Outbox,
    key: LookupKey,
    /// Present until the drop.
    upload: Option<Announced>,
}

impl Drop for Submission<'_> {
    fn drop(&mut self) {
        let Some(upload) = self.upload.take() else {
            return;
        };
        let queued = self.outbox.submit(upload);
        tracing::trace!(key = %self.key, "storage publication queued");
        // Wake the worker only on the transition to nonempty. A full
        // channel already guarantees a wakeup. The durable intent
        // survives shutdown even if no more messages are processed.
        if queued == 1
            && let Some(tx) = self.persistence.queue.lock().unwrap().as_ref()
        {
            let _ = tx.try_send(Work::Publish);
        }
    }
}

/// Break ties in discovery order. A newly runnable job can move before
/// speculative reads, but no key can be assigned to two connections.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Priority {
    cost: usize,
    order: Reverse<usize>,
    key: LookupKey,
}

/// A claimed key may still turn out to be a miss. Only a payload
/// transfer can borrow any unused time from foreground prefetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadPhase {
    Lookup,
    Payload { deadline: Instant },
}

#[derive(Default)]
struct Schedule {
    remaining: std::vec::IntoIter<LookupKey>,
    next_order: usize,
    pending: BTreeMap<LookupKey, Priority>,
    ranked: BTreeSet<Priority>,
    active: BTreeMap<LookupKey, ReadPhase>,
    deadline: Option<Instant>,
    library_until: Option<Instant>,
    worker_until: Option<Instant>,
    waiting: BTreeMap<LookupKey, Arc<Condvar>>,
}

impl Schedule {
    fn new(remaining: std::vec::IntoIter<LookupKey>) -> Self {
        let mut schedule = Self {
            remaining,
            ..Self::default()
        };
        schedule.fill();
        schedule
    }

    fn fill(&mut self) {
        for key in self.remaining.by_ref().take(MAX_KEYS - self.pending.len()) {
            let rank = Priority {
                key,
                cost: 0,
                order: Reverse(self.next_order),
            };
            self.next_order += 1;
            self.pending.insert(key, rank);
            self.ranked.insert(rank);
        }
    }

    fn prioritize(&mut self, key: LookupKey, cost: usize) {
        if let Some(rank) = self.pending.get_mut(&key)
            && rank.cost < cost
        {
            self.ranked.remove(rank);
            rank.cost = cost;
            self.ranked.insert(*rank);
        }
    }

    fn claim(&mut self) -> Option<LookupKey> {
        let key = self.ranked.pop_last()?.key;
        self.pending.remove(&key);
        self.fill();
        self.active.insert(key, ReadPhase::Lookup);
        Some(key)
    }

    fn receiving(&mut self, key: LookupKey) {
        if let Some(deadline) = self.deadline
            && let Some(phase) = self.active.get_mut(&key)
        {
            *phase = ReadPhase::Payload { deadline };
        }
    }

    fn library_window(&mut self, now: Instant, deadline: Instant) -> Option<Instant> {
        if deadline <= now {
            return None;
        }
        let end = self.library_until.get_or_insert(now + LIBRARY_WAIT);
        (now < *end).then(|| deadline.min(*end))
    }

    fn complete(&mut self, key: LookupKey) {
        self.active.remove(&key);
        self.wake(key);
    }

    fn wake(&mut self, key: LookupKey) {
        if let Some(ready) = self.waiting.remove(&key) {
            ready.notify_all();
        }
    }

    fn interrupt_waits(&mut self) {
        for (_, ready) in std::mem::take(&mut self.waiting) {
            ready.notify_all();
        }
    }
}

/// A lookup may serve multiple commands. Retire it only once every
/// consumer has obtained its outputs, including from a concurrent build.
#[derive(Default)]
struct LookupState {
    users: AtomicUsize,
    /// A one-use hint for the same repository. The conditional write
    /// checks absence again even if the hint is stale.
    missing: AtomicBool,
}

#[derive(Default)]
struct Consumers {
    /// Only a single resolved run may supply a local archive for a key.
    archives: BTreeMap<LookupKey, RegistryArchive>,
    lookups: BTreeMap<LookupKey, LookupState>,
    /// A partial import must never appear in the durable local index.
    metadata: BTreeMap<LookupKey, OnceLock<Vec<u8>>>,
    metadata_bytes: AtomicUsize,
}

impl Consumers {
    fn take_missing(&self, key: LookupKey) -> bool {
        self.lookups
            .get(&key)
            .is_some_and(|state| state.missing.swap(false, Ordering::Relaxed))
    }

    fn register(&mut self, key: LookupKey) -> bool {
        let count = self.lookups.entry(key).or_default().users.get_mut();
        *count += 1;
        if *count > 1 {
            self.archives.remove(&key);
        }
        *count == 1
    }

    fn finished(&self, key: LookupKey) {
        if let Some(LookupState { users, .. }) = self.lookups.get(&key) {
            let _ = users.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        }
    }
}

enum Work {
    Discover(SyncSender<()>),
    Fetch {
        consumers: Arc<Consumers>,
        keys: Vec<LookupKey>,
        readers: usize,
        interested: Box<dyn Fn(LookupKey, &Candidate) -> bool + Send + Sync>,
        deadline: Instant,
        reply: SyncSender<Ready>,
    },
    Publish,
}

struct Ready {
    key: LookupKey,
    index: Index,
}

impl Ready {
    /// Partial candidates can satisfy this build. Only complete entries
    /// and conflict withdrawals are visible to another command.
    fn import(self, store: &Store, consumers: &Consumers) {
        let observer = store.observer.as_ref().map(|sink| {
            move |entry| sink.send(crate::shared_storage::analysis::Event::Imported { entry })
        });
        self.import_with(store, consumers, observer);
    }

    fn import_with(
        self,
        store: &Store,
        consumers: &Consumers,
        mut observer: Option<impl FnMut(ContentHash)>,
    ) {
        let partial = consumers.metadata.get(&self.key);
        let mut transient = None;
        // One manifest can appear under multiple conditions. Compare the
        // full candidate with what was actually committed under the lock.
        let offered = (partial.is_none()
            && (observer.is_some() || tracing::enabled!(tracing::Level::TRACE)))
        .then(|| self.index.candidates.clone());
        let result = store.edit_index_and_read(self.key, |mut local| {
            local.add_records(&self.index);
            let found = Index::new(self.index.candidates);
            if partial.is_none() {
                return found.merge_downloaded(local, store);
            }
            let mut output = |entry| store.output(entry);
            // Compare the *full* output identities and persist conflict
            // withdrawals as usual. Keep new, incomplete entries private.
            let mut merged =
                found.merge_newer_with_limit(local.clone(), MAX_CANDIDATES, &mut output)?;
            let mut imports = Vec::new();
            merged.candidates.retain(|candidate| {
                if local.candidates.contains(candidate) {
                    return true;
                }
                imports.push(candidate.clone());
                false
            });
            if !imports.is_empty() {
                transient = Some(Index::new(imports).encode()?);
            }
            Ok(merged)
        });
        let Ok(committed) = result else {
            tracing::debug!(key = %self.key, "could not import shared storage index");
            return;
        };
        if let Some(slot) = partial {
            // Bound retained index bytes independently of graph size.
            // The shared store already pins the manifest and objects.
            if let Some(bytes) = transient
                && consumers
                    .metadata_bytes
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                        used.checked_add(bytes.len())
                            .filter(|&n| n <= MAX_PRIVATE_INDEX_BYTES)
                    })
                    .is_ok()
            {
                let _ = slot.set(bytes);
                tracing::trace!(key = %self.key, "private metadata index imported");
            }
            return;
        }
        if let Some(offered) = offered {
            let mut imported = 0;
            for candidate in offered {
                if committed.candidates.contains(&candidate) {
                    imported += 1;
                    if let Some(report) = &mut observer {
                        report(candidate.entry);
                    }
                } else {
                    tracing::trace!(key = %self.key, entry = %candidate.entry, "storage candidate not retained");
                }
            }
            if imported != 0 {
                tracing::trace!(key = %self.key, imported, "storage index imported");
            }
        }
    }
}

#[derive(Debug, Default, Serialize)]
struct Totals {
    offered: usize,
    batches: usize,
    started: usize,
    empty: usize,
    filtered: usize,
    already_local: usize,
    incomplete: usize,
    failed_reads: usize,
    retired: usize,
    prefetched: usize,
    misses: usize,
    unavailable: usize,
    invalid: usize,
    rejected: usize,
    exhausted: usize,
    deadlines: usize,
    transient: usize,
    retries: usize,
    cancelled: usize,
    conflicts: usize,
    index_reads: usize,
    index_writes: usize,
    blob_reads: usize,
    blob_writes: usize,
    reused_uploads: usize,
    io_time: Duration,
    bytes_read: u64,
    bytes_written: u64,
    uploads: usize,
    obsolete: usize,
}

impl Totals {
    fn finish_reads(&mut self, worker: Option<std::thread::JoinHandle<Self>>) {
        if let Some(worker) = worker {
            match worker.join() {
                Ok(reads) => self.combine(reads),
                Err(_) => self.unavailable += 1,
            }
        }
    }

    fn combine(&mut self, other: Self) {
        self.offered += other.offered;
        self.conflicts += other.conflicts;
        self.index_writes += other.index_writes;
        self.blob_writes += other.blob_writes;
        self.bytes_written += other.bytes_written;
        self.uploads += other.uploads;
        self.retries += other.retries;
        self.reused_uploads += other.reused_uploads;
        self.obsolete += other.obsolete;
        self.batches += other.batches;
        self.started += other.started;
        self.empty += other.empty;
        self.filtered += other.filtered;
        self.already_local += other.already_local;
        self.incomplete += other.incomplete;
        self.retired += other.retired;
        self.failed_reads += other.failed_reads;
        self.prefetched += other.prefetched;
        self.misses += other.misses;
        self.unavailable += other.unavailable;
        self.invalid += other.invalid;
        self.rejected += other.rejected;
        self.exhausted += other.exhausted;
        self.deadlines += other.deadlines;
        self.transient += other.transient;
        self.cancelled += other.cancelled;
        self.index_reads += other.index_reads;
        self.blob_reads += other.blob_reads;
        self.io_time += other.io_time;
        self.bytes_read += other.bytes_read;
    }

    fn failure(&mut self, error: &anyhow::Error) {
        if let Some(failure) = error.downcast_ref::<super::ServiceError>() {
            match failure {
                super::ServiceError::Exhausted => self.exhausted += 1,
                super::ServiceError::Rejected => self.rejected += 1,
            }
            return;
        }
        use io::ErrorKind::{
            BrokenPipe, ConnectionAborted, ConnectionReset, Interrupted, TimedOut, WouldBlock,
        };
        match error.downcast_ref::<io::Error>().map(io::Error::kind) {
            Some(TimedOut) => self.deadlines += 1,
            Some(Interrupted) => self.cancelled += 1,
            Some(BrokenPipe | ConnectionAborted | ConnectionReset | WouldBlock) => {
                self.transient += 1
            }
            Some(io::ErrorKind::InvalidData) | None => self.invalid += 1,
            Some(_) => self.unavailable += 1,
        }
    }
}

/// The foreground wait is bounded independently of the lifetime of a build.
/// Speculative reads check cancellation between requests. The IPC client
/// can also leave a pending read when this same budget expires.
/// Publication can continue for a bounded time after the last command exits.
#[derive(Clone, Copy)]
enum Budget<'a> {
    Fetch {
        until: Option<Instant>,
        users: Option<&'a AtomicUsize>,
        cancelled: &'a OnceLock<()>,
    },
    Publish(&'a OnceLock<Instant>),
}

impl<'a> Budget<'a> {
    fn for_lookup(mut self, consumers: &'a Consumers, key: LookupKey) -> Self {
        if let Self::Fetch { users, .. } = &mut self {
            *users = consumers.lookups.get(&key).map(|state| &state.users);
        }
        self
    }

    fn retired(self) -> bool {
        matches!(self, Self::Fetch { users: Some(count), .. } if count.load(Ordering::Relaxed) == 0)
    }

    fn prefetch_stop(self, now: Instant) -> Option<PrefetchStop> {
        let Self::Fetch {
            until, cancelled, ..
        } = self
        else {
            return None;
        };
        if self.retired() || cancelled.get().is_some() {
            return Some(PrefetchStop::Cancelled);
        }
        until
            .filter(|&end| now >= end)
            .map(|_| PrefetchStop::Deadline)
    }

    fn expired(self, now: Instant) -> bool {
        match self {
            Self::Fetch { .. } => self.prefetch_stop(now).is_some(),
            Self::Publish(stop) => stop.get().is_some_and(|end| now >= *end),
        }
    }
}

#[derive(Default)]
struct Uploads {
    entries: Mutex<BTreeMap<Blob, Arc<Mutex<Upload>>>>,
}

#[derive(Default)]
enum Upload {
    #[default]
    Pending,
    Stored,
}

impl Uploads {
    /// Keep the map lock out of I/O. A failed attempt leaves the next
    /// caller free to supply the same blob from its own verified source.
    fn slot(&self, blob: Blob) -> Option<Arc<Mutex<Upload>>> {
        let mut entries = self.entries.lock().unwrap();
        if entries.len() == MAX_UPLOADED {
            return entries.get(&blob).cloned();
        }
        Some(entries.entry(blob).or_default().clone())
    }
}

/// Check the caller's deadline between members and retries, including when
/// one index references many manifests. Each operation opens at most one
/// staged payload. The connection also enforces its own I/O timeout.
struct Transfer<'a> {
    tier: &'a mut dyn Tier,
    totals: &'a mut Totals,
    uploaded: &'a Uploads,
    budget: Budget<'a>,
    operations: usize,
}

impl Transfer<'_> {
    fn call<T>(
        &mut self,
        operation: impl FnOnce(&mut dyn Tier) -> CargoResult<T>,
    ) -> CargoResult<T> {
        let now = Instant::now();
        if self.budget.expired(now) {
            return Err(io::Error::from(io::ErrorKind::TimedOut).into());
        }
        self.operations += 1;
        ensure!(
            self.operations <= 4096,
            "storage transfer exceeds item limit"
        );
        let result = operation(self.tier);
        // ReadConcurrency divides elapsed I/O by completed and failed
        // reads. An interrupted read is counted as neither.
        let end = Instant::now();
        if result.is_ok() || self.budget.prefetch_stop(end).is_none() {
            self.totals.io_time += end.duration_since(now);
        }
        result
    }
}

impl Tier for Transfer<'_> {
    fn supports_optimistic_create(&self) -> bool {
        self.tier.supports_optimistic_create()
    }

    fn check_read(&self) -> CargoResult<()> {
        if self.budget.expired(Instant::now()) {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        Ok(())
    }

    fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
        self.call(|tier| tier.repository())
    }

    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
        let budget = self.budget;
        let result = self.call(|tier| match budget {
            Budget::Fetch { .. } => {
                // The shared download guard releases its claim even when
                // interrupted. Waiters check for verified bytes and retry.
                tier.prefetch_blob(blob, into, &|| budget.prefetch_stop(Instant::now()))
            }
            Budget::Publish(_) => tier.get(blob, into),
        })?;
        self.totals.blob_reads += 1;
        self.totals.bytes_read += into.metadata()?.len();
        Ok(result)
    }

    #[cfg(unix)]
    fn verifies_object_on_put(&self) -> bool {
        self.tier.verifies_object_on_put()
    }

    fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()> {
        // Each replay first checks that the connection still identifies
        // this worker's repository. Only reuse acknowledged immutable puts.
        let slot = self.uploaded.slot(blob);
        let mut status = slot.as_ref().map(|slot| slot.lock().unwrap());
        #[cfg(unix)]
        let check;
        #[cfg(unix)]
        let source = if let Payload::Stream(path, previous) = source {
            let budget = self.budget;
            check = move || {
                previous()?;
                if budget.expired(Instant::now()) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(())
            };
            Payload::Stream(path, &check)
        } else {
            source
        };
        if matches!(status.as_deref(), Some(Upload::Stored)) {
            // Stored is terminal. Let other publishers check their own
            // files in parallel, even for a large shared object.
            drop(status);
            // An acknowledgement covers the destination, not the local
            // file from which this caller would have uploaded the object.
            #[cfg(unix)]
            if let Payload::Stream(path, check) = source {
                super::ipc::stream_checked(blob, path, &mut io::sink(), None, check)?;
            }
            self.totals.reused_uploads += 1;
            return Ok(());
        }
        let len = match &source {
            Payload::Path(path) => path.symlink_metadata()?.len(),
            #[cfg(unix)]
            Payload::Stream(path, _) => path.symlink_metadata()?.len(),
            #[cfg(target_os = "linux")]
            Payload::Bytes(bytes) => bytes.len() as u64,
        };
        let sent = self.call(|tier| {
            #[cfg(target_os = "linux")]
            if let (Blob::Object(hash), Payload::Bytes(_)) = (blob, &source)
                && tier.pack_stored(hash, len)?
            {
                return Ok(false);
            }
            tier.put(blob, source)?;
            Ok(true)
        })?;
        if let Some(status) = status.as_deref_mut() {
            *status = Upload::Stored;
        }
        if sent {
            self.totals.blob_writes += 1;
            self.totals.bytes_written += len;
        } else {
            self.totals.reused_uploads += 1;
        }
        Ok(())
    }

    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
        let budget = self.budget;
        let root = self.call(|tier| match budget {
            Budget::Fetch { .. } => {
                tier.prefetch_index(key, &|| budget.prefetch_stop(Instant::now()))
            }
            Budget::Publish(_) => tier.read(key),
        })?;
        self.totals.index_reads += 1;
        if let Some(root) = &root {
            self.totals.bytes_read += root.bytes.len() as u64;
        }
        Ok(root)
    }

    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication> {
        let result = self.call(|tier| tier.replace(key, expected, bytes))?;
        self.totals.index_writes += 1;
        match result {
            Publication::Committed => self.totals.bytes_written += bytes.len() as u64,
            Publication::Conflict => self.totals.conflicts += 1,
        }
        Ok(result)
    }
}

pub(crate) struct Persistence {
    observer: Option<crate::shared_storage::analysis::Sink>,
    cli_report: bool,
    prefetch_timeout: Duration,
    queue: Mutex<Option<SyncSender<Work>>>,
    consumers: OnceLock<Arc<Consumers>>,
    unqueued: AtomicUsize,
    done: Mutex<Receiver<Totals>>,
    reads: Arc<Mutex<Schedule>>,
    outbox: Arc<OnceLock<Outbox>>,
    stop: Arc<OnceLock<Instant>>,
    cancelled: Arc<OnceLock<()>>,
}

impl Persistence {
    pub(crate) fn start(gctx: &GlobalContext, store: Arc<Store>) -> CargoResult<Option<Self>> {
        let prefetch_timeout =
            super::config::timeout(gctx, "prefetch-timeout-ms", PREFETCH, 10_000)?;
        let Some((path, open)) = super::configured_tier(gctx, &store)? else {
            return Ok(None);
        };
        match Self::spawn_with(store, path, open, prefetch_timeout) {
            Ok(mut worker) => {
                worker.cli_report = gctx.cli_unstable().build_cache_report;
                Ok(Some(worker))
            }
            Err(_) => {
                tracing::debug!("storage worker unavailable");
                Ok(None)
            }
        }
    }

    #[cfg(test)]
    fn spawn(
        store: Arc<Store>,
        path: PathBuf,
        tier: Box<dyn Tier + Send>,
        prefetch_timeout: Duration,
    ) -> CargoResult<Self> {
        Self::spawn_with(store, path, Box::new(move || tier), prefetch_timeout)
    }

    fn spawn_with(
        store: Arc<Store>,
        path: PathBuf,
        open: super::OpenTier,
        prefetch_timeout: Duration,
    ) -> CargoResult<Self> {
        let (tx, rx) = mpsc::sync_channel(CHANNEL);
        let (finish, done) = mpsc::sync_channel(1);
        let outbox = Arc::new(OnceLock::new());
        let stop = Arc::new(OnceLock::new());
        let cancelled = Arc::default();
        let reads = Arc::default();
        let observer = store.observer.clone();
        let worker = Worker {
            reads: Arc::clone(&reads),
            store,
            outbox: outbox.clone(),
            stop: stop.clone(),
            cancelled: Arc::clone(&cancelled),
            totals: Totals::default(),
            uploaded: Arc::default(),
        };
        std::thread::Builder::new()
            .name("cargo-storage".into())
            .spawn(move || {
                let mut tier = open();
                let totals = worker.run(tier.as_mut(), path, rx);
                // The process can end as soon as it has the totals.
                drop(tier);
                let _ = finish.send(totals);
            })?;
        Ok(Self {
            observer,
            cli_report: false,
            reads,
            prefetch_timeout,
            queue: Mutex::new(Some(tx)),
            consumers: OnceLock::new(),
            unqueued: AtomicUsize::new(0),
            done: Mutex::new(done),
            outbox,
            stop,
            cancelled,
        })
    }

    pub(crate) fn completed(&self, key: LookupKey) {
        if let Some(consumers) = self.consumers.get() {
            consumers.finished(key);
        }
    }

    pub(crate) fn reading(&self, key: LookupKey) -> Option<ReadPhase> {
        if self.cancelled.get().is_some() {
            return None;
        }
        self.reads.lock().unwrap().active.get(&key).copied()
    }

    pub(crate) fn prioritize(&self, key: LookupKey, cost: usize) {
        self.reads.lock().unwrap().prioritize(key, cost);
    }

    /// Wake the workers to observe a tighter bound on waiting for a payload.
    pub(crate) fn limit_library_waits(&self, until: Option<Instant>) {
        let mut reads = self.reads.lock().unwrap();
        reads.worker_until = until;
        if let Some(until) = until {
            if until <= Instant::now() {
                reads.interrupt_waits();
            } else {
                for wait in reads.waiting.values() {
                    wait.notify_all();
                }
            }
        }
    }

    /// A registry compiler job has already been admitted and found no
    /// candidates. Give an active transfer part of its remaining budget
    /// before launching rustc. Keep its existing worker slot. Returning
    /// a token and then reacquiring it could exceed the deadline.
    pub(crate) fn wait_for_library(&self, key: LookupKey, was_receiving: bool) -> bool {
        let mut reads = self.reads.lock().unwrap();
        if self.cancelled.get().is_some() {
            return false;
        }
        let Some(ReadPhase::Payload { deadline }) = reads.active.get(&key).copied() else {
            return was_receiving;
        };
        let start = Instant::now();
        if reads.worker_until.is_some_and(|until| until <= start) {
            drop(reads);
            tracing::trace!(%key, "incoming library skipped for ready work");
            return false;
        }
        let Some(end) = reads.library_window(start, deadline) else {
            drop(reads);
            tracing::trace!(%key, "incoming library wait budget spent");
            return false;
        };
        let ready = reads.waiting.entry(key).or_default().clone();
        drop(reads);
        tracing::trace!(%key, "waiting for incoming library");
        let mut reads = self.reads.lock().unwrap();
        while reads
            .waiting
            .get(&key)
            .is_some_and(|wait| Arc::ptr_eq(wait, &ready))
        {
            let until = reads.worker_until.map_or(end, |limit| limit.min(end));
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Every waiter for this transfer has the same limits.
                reads.wake(key);
                break;
            }
            reads = ready.wait_timeout(reads, remaining).unwrap().0;
        }
        let active = reads.active.contains_key(&key);
        let expired = active && Instant::now() >= end;
        drop(reads);
        tracing::trace!(%key, expired, elapsed = ?start.elapsed(), active, "incoming library wait finished");
        self.cancelled.get().is_none()
    }

    pub(crate) fn cancel_prefetch(&self) {
        if self.cancelled.set(()).is_ok() {
            self.reads.lock().unwrap().interrupt_waits();
        }
    }

    /// Would the initial batch consist solely of these requests? Multiple
    /// consumers of one lookup key share a single provider read.
    pub(crate) fn fills_foreground(mut keys: impl Iterator<Item = LookupKey>) -> bool {
        let mut seen = BTreeSet::new();
        keys.any(|key| seen.insert(key) && seen.len() == INITIAL_LOOKUPS)
    }

    pub(crate) fn prefetch(&self, store: &Store, keys: impl Iterator<Item = LookupKey>) {
        self.prefetch_matching(store, keys, 1, BTreeSet::new(), BTreeMap::new(), |_, _| {
            true
        });
    }

    /// Recheck local withdrawals and newly published results at admission.
    pub(crate) fn metadata_index(&self, store: &Store, key: LookupKey) -> CargoResult<Index> {
        let current = store.current_index(key)?;
        let Some(bytes) = self
            .consumers
            .get()
            .and_then(|consumers| consumers.metadata.get(&key))
            .and_then(OnceLock::get)
        else {
            return Ok(current);
        };
        let mut merged = decode_index(bytes)?.merge_newer_with_limit(
            current.clone(),
            MAX_CANDIDATES,
            &mut |entry| store.output(entry),
        )?;
        // A concurrent publication may have conflicted since import. Do
        // not let the end of this invocation erase a newly found conflict.
        merged.retain_new_records(&current);
        if merged.has_records() {
            store.edit_index(key, |mut local| {
                local.add_records(&merged);
                local.discard_withdrawn(&mut |entry| store.output(entry))?;
                Ok(local)
            })?;
        }
        Ok(merged)
    }

    /// Filter before moving any payload. The consumer still rechecks all
    /// predicates after local admission, including the ones used here.
    pub(in crate::shared_storage) fn prefetch_matching(
        &self,
        store: &Store,
        keys: impl Iterator<Item = LookupKey>,
        jobs: u32,
        metadata: BTreeSet<LookupKey>,
        archives: BTreeMap<LookupKey, RegistryArchive>,
        interested: impl Fn(LookupKey, &Candidate) -> bool + Send + Sync + 'static,
    ) {
        let deadline = Instant::now() + self.prefetch_timeout;
        let mut consumers = Consumers {
            archives,
            metadata: metadata
                .into_iter()
                .map(|key| (key, OnceLock::new()))
                .collect(),
            ..Default::default()
        };
        let keys: Vec<_> = keys.filter(|&key| consumers.register(key)).collect();
        let consumers = Arc::new(consumers);
        // Even a small graph can have a tail after a slow handshake.
        let _ = self.consumers.set(consumers.clone());
        let (reply, results) = mpsc::sync_channel(0);
        let task = Work::Fetch {
            consumers: consumers.clone(),
            keys,
            readers: (jobs as usize).clamp(1, MAX_READERS),
            interested: Box::new(interested),
            deadline,
            reply,
        };
        if self
            .queue
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|tx| tx.try_send(task).is_err())
        {
            return;
        }
        while let Ok(ready) =
            results.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if Instant::now() >= deadline {
                break;
            }
            ready.import(store, &consumers);
        }
    }

    pub(crate) fn writable(&self) -> bool {
        self.outbox.get().is_some()
    }

    /// A write-only invocation may have no preceding fetch to establish
    /// the destination. Respect the remaining publication budget.
    pub(crate) fn discover(&self, wait: Option<Duration>) {
        if self.outbox.get().is_some() {
            return;
        }
        let (reply, ready) = mpsc::sync_channel(1);
        if let Some(tx) = self.queue.lock().unwrap().as_ref()
            && tx.try_send(Work::Discover(reply)).is_ok()
        {
            let _ = ready.recv_timeout(wait.unwrap_or(self.prefetch_timeout));
        }
    }

    /// Request the upload of a candidate. The caller then adds it to the local
    /// index and calls [`Persistence::submit`]. If the process ends in between,
    /// a later one finds either both or an intent that it can remove.
    pub(crate) fn announce(
        &self,
        key: LookupKey,
        candidate: &Candidate,
    ) -> CargoResult<Submission<'_>> {
        self.announce_with_hint(key, candidate, false)
    }

    /// Only new build outputs can use a missing-root hint. Snapshots use
    /// their own presence checks and recovered requests must reread the root.
    pub(crate) fn announce_build(
        &self,
        key: LookupKey,
        candidate: &Candidate,
    ) -> CargoResult<Submission<'_>> {
        let try_create = self
            .consumers
            .get()
            .is_some_and(|consumers| consumers.take_missing(key));
        self.announce_with_hint(key, candidate, try_create)
    }

    fn announce_with_hint(
        &self,
        key: LookupKey,
        candidate: &Candidate,
        try_create: bool,
    ) -> CargoResult<Submission<'_>> {
        let outbox = (self.outbox.get())
            .ok_or_else(|| anyhow::anyhow!("storage destination unavailable or read-only"));
        outbox
            .and_then(|outbox| {
                Ok(Submission {
                    persistence: self,
                    outbox,
                    key,
                    upload: Some(
                        outbox.announce_with_hint(Intent::new(key, candidate)?, try_create)?,
                    ),
                })
            })
            .inspect_err(|_| {
                self.unqueued.fetch_add(1, Ordering::Relaxed);
            })
    }

    /// The local index lists the candidate now.
    pub(crate) fn submit(&self, upload: Submission<'_>) {
        drop(upload);
    }

    pub(crate) fn finish_best_effort(&self) {
        let _ = self.finish(FLUSH);
    }

    /// Close after all producers have finished. The explicit completion
    /// check runs outside unit locks and before a caller can exec a binary.
    pub(crate) fn finish(&self, wait: Duration) -> CargoResult<()> {
        let started = Instant::now();
        self.cancel_prefetch();
        if self.stop.set(started + wait).is_err() {
            return Ok(());
        }
        // A standalone flush may have no preceding fetch or schedule.
        // If the channel is full, any queued message also drains the outbox.
        if let Some(tx) = self.queue.lock().unwrap().take() {
            let _ = tx.try_send(Work::Publish);
        }
        let totals = self
            .done
            .lock()
            .unwrap()
            .recv_timeout(wait.saturating_sub(started.elapsed()));
        let pending = self
            .outbox
            .get()
            .map_or(0, |queue| queue.pending.load(Ordering::Relaxed));
        let unqueued = self.unqueued.load(Ordering::Relaxed);
        tracing::debug!(?totals, pending, unqueued, elapsed = ?started.elapsed(), "storage flush");
        if let Some(sink) = &self.observer {
            sink.send(crate::shared_storage::analysis::Event::Transfer {
                totals: totals
                    .as_ref()
                    .ok()
                    .and_then(|v| serde_json::to_value(v).ok()),
                pending,
                unqueued,
                flush_us: crate::shared_storage::analysis::micros(started.elapsed()),
            });
        }
        // Use a separate target so collecting counters doesn't require logs
        // that include paths, lookup keys or package names.
        let summary = || {
            serde_json::json!({
                "pending": pending,
                "unqueued": unqueued,
                "writable": self.writable(),
                "totals": totals.as_ref().ok(),
            })
        };
        if self.cli_report {
            super::super::write_cache_report(SUMMARY_RECORD, summary());
        } else {
            tracing::debug!(target: "cargo::storage_summary", "{SUMMARY_RECORD} {}", summary());
        }
        ensure!(
            totals.is_ok(),
            "storage publication did not finish within {} seconds",
            wait.as_secs_f64()
        );
        ensure!(
            self.outbox.get().is_some(),
            "storage destination unavailable or read-only"
        );
        ensure!(
            pending == 0 && unqueued == 0,
            "storage publication incomplete ({pending} pending, {unqueued} could not be queued)"
        );
        Ok(())
    }
}

impl Drop for Persistence {
    fn drop(&mut self) {
        self.finish_best_effort();
    }
}

/// Readers share the admission predicate and cancellation signal. Each
/// connection keeps its own file handles and per-operation timeouts.
/// Compare like batches. A batch of absent keys has no byte rate and
/// should not be compared with a batch that delivered actual artifacts.
struct ReadSample {
    latency: Duration,
    bytes_per_sec: f64,
}

struct ReadConcurrency {
    limit: usize,
    current: usize,
    previous: Option<ReadSample>,
}

impl ReadConcurrency {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            current: limit,
            previous: None,
        }
    }

    fn observe(&mut self, totals: &Totals, elapsed: Duration) {
        let calls = totals.index_reads + totals.blob_reads + totals.failed_reads;
        if calls == 0 || elapsed.is_zero() {
            return;
        }
        let sample = ReadSample {
            latency: totals.io_time / calls as u32,
            bytes_per_sec: totals.bytes_read as f64 / elapsed.as_secs_f64(),
        };
        let slowing = self.previous.as_ref().is_some_and(|last| {
            sample.bytes_per_sec > 0.0
                && sample.bytes_per_sec < last.bytes_per_sec * 0.8
                && sample.latency > last.latency * 2
        });
        // Leave headroom for publication and other builds before the
        // connection timeout. Recover additively with a lower threshold
        // to avoid oscillating around one latency boundary.
        if totals.failed_reads * 8 >= totals.started.max(1)
            || sample.latency >= Duration::from_millis(50)
            || slowing
        {
            self.current = (self.current / 2).max(1);
        } else if totals.failed_reads == 0 && sample.latency < Duration::from_millis(25) {
            self.current = (self.current + 1).min(self.limit);
        }
        tracing::trace!(readers = self.current, latency = ?sample.latency,
            bytes_per_second = sample.bytes_per_sec, "storage read capacity");
        self.previous = Some(sample);
    }
}

struct Lookups<'a> {
    downloads: super::Downloads,
    consumers: &'a Consumers,
    store: &'a Store,
    interested: &'a (dyn Fn(LookupKey, &Candidate) -> bool + Sync),
    budget: Budget<'a>,
}

#[derive(Clone, Copy)]
enum Delivery<'a> {
    Foreground(&'a SyncSender<Ready>),
    Background(&'a Mutex<Schedule>),
}

impl Lookups<'_> {
    fn expired(&self) -> bool {
        self.budget.expired(Instant::now())
    }

    fn read(
        &self,
        tier: &mut dyn Tier,
        mut keys: impl Iterator<Item = LookupKey>,
        delivery: Delivery<'_>,
        totals: &mut Totals,
    ) {
        let uploaded = Uploads::default();
        while !self.expired()
            && let Some(key) = keys.next()
        {
            let budget = self.budget.for_lookup(self.consumers, key);
            if budget.retired() {
                totals.retired += 1;
                continue;
            }
            let import = if self.consumers.metadata.contains_key(&key) {
                Import::Metadata
            } else if tier.prefers_local_sources()
                && let Some(archive) = self.consumers.archives.get(&key)
            {
                Import::Registry(archive)
            } else {
                Import::Full
            };
            let mut transfer = Transfer {
                tier,
                totals,
                uploaded: &uploaded,
                budget,
                operations: 0,
            };
            transfer.totals.started += 1;
            tracing::trace!(%key, "storage lookup started");
            match fetch_shared(
                &self.downloads,
                &mut transfer,
                self.store,
                key,
                import,
                self.interested,
                || {
                    if let Delivery::Background(schedule) = delivery {
                        schedule.lock().unwrap().receiving(key);
                        tracing::trace!(%key, "storage payload started");
                    }
                },
            ) {
                _ if budget.retired() => {
                    totals.retired += 1;
                }
                _ if self.expired() => {
                    totals.cancelled += 1;
                    break;
                }
                Ok(result) => {
                    if result.missing_root
                        && transfer.supports_optimistic_create()
                        && let Some(state) = self.consumers.lookups.get(&key)
                    {
                        state.missing.store(true, Ordering::Relaxed);
                    }
                    totals.filtered += result.filtered;
                    totals.already_local += result.local;
                    totals.incomplete += result.incomplete;
                    let is_found = !result.index.candidates.is_empty();
                    if !is_found {
                        if result.filtered + result.local + result.incomplete == 0 {
                            totals.empty += 1;
                        }
                        tracing::trace!(%key, filtered = result.filtered, local = result.local,
                            incomplete = result.incomplete, "storage lookup missed");
                        totals.misses += 1;
                        // A copy of a withdrawn output can be in this store.
                        if !result.index.has_records() {
                            continue;
                        }
                    }
                    let ready = Ready {
                        key,
                        index: result.index,
                    };
                    if let Delivery::Foreground(reply) = delivery {
                        if reply.send(ready).is_err() {
                            totals.cancelled += 1;
                            break;
                        }
                    } else {
                        ready.import(self.store, self.consumers);
                    }
                    totals.prefetched += usize::from(is_found);
                }
                Err(error) => {
                    totals.failed_reads += 1;
                    totals.failure(&error);
                    tracing::debug!(%key, "storage lookup failed");
                }
            }
        }
    }

    /// Check source predicates and verify incoming bytes independently.
    /// A slow artifact cannot hold up a ready result on another connection.
    /// Only the caller imports indexes under the foreground deadline.
    fn foreground(
        &self,
        tier: &mut dyn Tier,
        keys: &mut std::vec::IntoIter<LookupKey>,
        readers: usize,
        reply: &SyncSender<Ready>,
        totals: &mut Totals,
    ) {
        let n = keys.len().min(INITIAL_LOOKUPS);
        if n <= 1 || readers == 1 {
            self.read(
                tier,
                keys.by_ref().take(n),
                Delivery::Foreground(reply),
                totals,
            );
            return;
        }
        let first = &keys.as_slice()[..n];
        let next = AtomicUsize::new(0);
        self.parallel(tier, readers.min(n), totals, |reader, stats| {
            let assigned =
                std::iter::from_fn(|| first.get(next.fetch_add(1, Ordering::Relaxed)).copied());
            self.read(reader, assigned, Delivery::Foreground(reply), stats);
        });
        let consumed = next.into_inner().min(n);
        if consumed != 0 {
            keys.nth(consumed - 1);
        }
    }

    fn background(
        &self,
        tier: &mut dyn Tier,
        schedule: &Mutex<Schedule>,
        count: usize,
        readers: usize,
        totals: &mut Totals,
    ) {
        let next = AtomicUsize::new(0);
        let claim = || {
            if next.fetch_add(1, Ordering::Relaxed) >= count {
                return None;
            }
            schedule.lock().unwrap().claim()
        };
        let run = |reader: &mut dyn Tier, totals: &mut Totals| {
            while !self.expired()
                && let Some(key) = claim()
            {
                self.read(
                    reader,
                    std::iter::once(key),
                    Delivery::Background(schedule),
                    totals,
                );
                schedule.lock().unwrap().complete(key);
            }
        };
        self.parallel(tier, readers.min(count), totals, run);
    }

    fn parallel(
        &self,
        tier: &mut dyn Tier,
        readers: usize,
        totals: &mut Totals,
        run: impl Fn(&mut dyn Tier, &mut Totals) + Sync,
    ) {
        let run = &run;
        std::thread::scope(|scope| {
            let mut helpers = Vec::new();
            for _ in 1..readers {
                let Some(open) = tier.fork() else {
                    break;
                };
                let worker = std::thread::Builder::new().name("cargo-storage-read".into());
                let Ok(handle) = worker.spawn_scoped(scope, move || {
                    let mut stats = Totals::default();
                    run(open().as_mut(), &mut stats);
                    stats
                }) else {
                    break;
                };
                helpers.push(handle);
            }
            run(tier, totals);
            for helper in helpers {
                match helper.join() {
                    Ok(stats) => totals.combine(stats),
                    Err(_) => totals.unavailable += 1,
                }
            }
        });
    }
}

/// Whether a connection can deliver more uploads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Connection {
    Usable,
    /// Too many requests failed. Every other request would as well.
    GivenUp,
}

struct Publisher {
    wake: SyncSender<()>,
    handle: std::thread::JoinHandle<Totals>,
}

struct Worker {
    store: Arc<Store>,
    reads: Arc<Mutex<Schedule>>,
    outbox: Arc<OnceLock<Outbox>>,
    stop: Arc<OnceLock<Instant>>,
    cancelled: Arc<OnceLock<()>>,
    totals: Totals,
    uploaded: Arc<Uploads>,
}

impl Worker {
    fn expired(&self) -> bool {
        self.stop
            .get()
            .is_some_and(|deadline| Instant::now() >= *deadline)
    }

    fn run(mut self, tier: &mut dyn Tier, path: PathBuf, rx: Receiver<Work>) -> Totals {
        if let Ok(Some(id)) = tier.repository()
            && let Ok(outbox) = Outbox::open(&self.store, &path, id)
        {
            let _ = self.outbox.set(outbox);
        }
        let mut publishers = Vec::new();
        let mut background = None;
        let mut connection = Connection::Usable;
        // Admission has priority over retries from an earlier process.
        for message in rx {
            if self.expired() {
                break;
            }
            match message {
                Work::Fetch {
                    consumers,
                    keys,
                    interested,
                    readers,
                    deadline,
                    reply,
                } => {
                    self.totals.finish_reads(background.take());
                    self.totals.offered += keys.len();
                    let batch = Lookups {
                        downloads: Default::default(),
                        consumers: &consumers,
                        store: &self.store,
                        budget: Budget::Fetch {
                            until: Some(deadline),
                            users: None,
                            cancelled: &self.cancelled,
                        },
                        interested: &interested,
                    };
                    let mut keys = keys.into_iter();
                    batch.foreground(tier, &mut keys, readers, &reply, &mut self.totals);
                    // Unstarted foreground lookups are still useful after
                    // the planner has stopped waiting.
                    let count = keys.len();
                    if count != 0 {
                        let mut schedule = Schedule::new(keys);
                        schedule.deadline = Some(deadline);
                        *self.reads.lock().unwrap() = schedule;
                    }
                    // Release the planner. No writer or jobserver slot waits on the tail.
                    drop(reply);
                    // Only build graphs have a tail. Source requests use one
                    // key and stay on the established connection. The reader
                    // inherits the repository identity but cannot start a service.
                    if count != 0
                        && let Some(open) = tier.fork()
                    {
                        let store = self.store.clone();
                        let cancelled = self.cancelled.clone();
                        let reads = self.reads.clone();
                        let handle = std::thread::Builder::new()
                            .name("cargo-storage-prefetch".into())
                            .spawn(move || {
                                let mut reader = open();
                                let batch = Lookups {
                                    downloads: Default::default(),
                                    consumers: &consumers,
                                    store: &store,
                                    budget: Budget::Fetch {
                                        until: None,
                                        users: None,
                                        cancelled: &cancelled,
                                    },
                                    interested: &interested,
                                };
                                let mut totals = Totals::default();
                                let mut capacity = ReadConcurrency::new(readers);
                                for start in (0..count).step_by(LOOKUP_BATCH) {
                                    if batch.expired() {
                                        break;
                                    }
                                    let mut stats = Totals::default();
                                    let start_time = Instant::now();
                                    totals.batches += 1;
                                    batch.background(
                                        reader.as_mut(),
                                        &reads,
                                        (count - start).min(LOOKUP_BATCH),
                                        capacity.current,
                                        &mut stats,
                                    );
                                    capacity.observe(&stats, start_time.elapsed());
                                    totals.combine(stats);
                                }
                                totals
                            });
                        match handle {
                            Ok(handle) => background = Some(handle),
                            Err(_) => self.totals.unavailable += 1,
                        }
                    }
                }
                Work::Discover(reply) => {
                    let _ = reply.try_send(());
                }
                Work::Publish => {}
            }
            // More work may have arrived during the last upload. Recheck
            // demand after every delivery, even if the wakeup was coalesced.
            while !self.expired()
                && let Some(queue) = self.outbox.get()
            {
                let path = match connection {
                    Connection::Usable => queue.next(),
                    Connection::GivenUp => None,
                };
                let mut wanted = queue.ready.lock().unwrap().len();
                for slot in 0..MAX_WRITERS - 1 {
                    if wanted == 0 {
                        break;
                    }
                    if slot == publishers.len() {
                        let Some(publisher) = self.publisher(tier) else {
                            break;
                        };
                        publishers.push(publisher);
                    }
                    // A publisher that has given up does not receive this.
                    match publishers[slot].wake.try_send(()) {
                        Ok(()) | Err(TrySendError::Full(())) => wanted -= 1,
                        Err(TrySendError::Disconnected(())) => {}
                    }
                }
                let Some(path) = path else {
                    break;
                };
                connection = self.deliver(tier, &path);
            }
        }
        for Publisher { wake, handle } in publishers {
            drop(wake);
            match handle.join() {
                Ok(totals) => self.totals.combine(totals),
                Err(_) => self.totals.unavailable += 1,
            }
        }
        self.totals.finish_reads(background);
        self.totals
    }

    fn publisher(&self, tier: &dyn Tier) -> Option<Publisher> {
        let open = tier.fork()?;
        let (wake, rx) = mpsc::sync_channel(1);
        let mut worker = Worker {
            store: self.store.clone(),
            reads: self.reads.clone(),
            outbox: self.outbox.clone(),
            stop: self.stop.clone(),
            cancelled: self.cancelled.clone(),
            totals: Totals::default(),
            uploaded: self.uploaded.clone(),
        };
        let handle = std::thread::Builder::new()
            .name("cargo-storage-publish".into())
            .spawn(move || {
                let mut connection = open();
                for () in rx {
                    if worker.drain(connection.as_mut()) == Connection::GivenUp {
                        break;
                    }
                }
                worker.totals
            })
            .ok()?;
        Some(Publisher { wake, handle })
    }

    /// Deliver what is in the queue. A connection that has given up leaves the
    /// rest to the others.
    fn drain(&mut self, tier: &mut dyn Tier) -> Connection {
        let mut connection = Connection::Usable;
        while connection == Connection::Usable
            && !self.expired()
            && let Some(path) = self.outbox.get().and_then(Outbox::next)
        {
            connection = self.deliver(tier, &path);
        }
        connection
    }

    fn deliver(&mut self, tier: &mut dyn Tier, path: &Path) -> Connection {
        let Some(outbox) = self.outbox.get() else {
            return Connection::Usable;
        };
        let mut transfer = Transfer {
            tier,
            totals: &mut self.totals,
            uploaded: &self.uploaded,
            budget: Budget::Publish(&self.stop),
            operations: 0,
        };
        // Replay from the intent, never from a stale conditional write.
        // A lost response requires a fresh membership and root check.
        let mut delays = [5, 20].into_iter().map(Duration::from_millis);
        let result = loop {
            match outbox.replay(&mut transfer, &self.store, path) {
                Err(error) if super::retryable(&error) => {
                    let Some(delay) = delays.next() else {
                        break Err(error);
                    };
                    if transfer.budget.expired(Instant::now() + delay) {
                        break Err(error);
                    }
                    transfer.totals.failure(&error);
                    transfer.totals.retries += 1;
                    std::thread::sleep(delay);
                }
                result => break result,
            }
        };
        let met = match result {
            Ok(met) => met,
            Err(error) => {
                self.totals.failure(&error);
                tracing::debug!("storage upload deferred");
                return match error.downcast_ref() {
                    Some(super::ServiceError::Exhausted) => Connection::GivenUp,
                    Some(super::ServiceError::Rejected) | None => Connection::Usable,
                };
            }
        };
        match met {
            Demand::List(_) => self.totals.uploads += 1,
            Demand::Withdraw(_) | Demand::Nothing => self.totals.obsolete += 1,
        }
        if let Err(error) = outbox.acknowledge(&self.store, path, met) {
            tracing::debug!(%error, "storage upload remains pending");
        }
        Connection::Usable
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::candidate;
    use super::*;

    #[test]
    fn foreground_expiry_does_not_cancel_an_active_build() {
        let now = Instant::now();
        let cancelled = OnceLock::new();
        let foreground = Budget::Fetch {
            until: Some(now + PREFETCH),
            users: None,
            cancelled: &cancelled,
        };
        let background = Budget::Fetch {
            until: None,
            users: None,
            cancelled: &cancelled,
        };
        let later = now + Duration::from_secs(30);
        assert_eq!(foreground.prefetch_stop(now), None);
        assert_eq!(
            foreground.prefetch_stop(now + PREFETCH),
            Some(PrefetchStop::Deadline)
        );
        assert!(foreground.expired(later));
        assert!(!background.expired(later));
        cancelled.set(()).unwrap();
        assert!(background.expired(later));
        let stop = OnceLock::new();
        let writer = Budget::Publish(&stop);
        assert!(!writer.expired(later));
        stop.set(now + FLUSH).unwrap();
        assert!(writer.expired(later));
        assert_eq!(writer.prefetch_stop(later), None);
    }

    #[test]
    fn service_outages_do_not_count_as_corrupt_data() {
        let mut part = Totals::default();
        part.failure(&super::super::ServiceError::Exhausted.into());
        part.failure(&super::super::ServiceError::Rejected.into());
        part.failure(&io::Error::from(io::ErrorKind::TimedOut).into());
        part.failure(&io::Error::from(io::ErrorKind::ConnectionReset).into());
        part.failure(&io::Error::from(io::ErrorKind::ConnectionRefused).into());
        let mut totals = Totals::default();
        totals.combine(part);
        assert_eq!(totals.invalid, 0);
        assert_eq!(totals.exhausted, 1);
        assert_eq!(totals.rejected, 1);
        assert_eq!(totals.deadlines, 1);
        assert_eq!(totals.unavailable, 1);
        assert_eq!(totals.transient, 1);
    }

    #[test]
    fn cancelled_prefetch_installs_only_immutable_data() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Arc::new(Store::open(&tmp.path().join("consumer"))?);
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&source, b"payload");
        publish(&mut remote, &source.layout, key, item)?;

        let worker = Worker {
            store: store.clone(),
            reads: Arc::default(),
            outbox: Arc::default(),
            stop: Arc::default(),
            cancelled: Arc::default(),
            totals: Totals::default(),
            uploaded: Arc::default(),
        };
        let (queue, rx) = mpsc::sync_channel(1);
        let (reply, results) = mpsc::sync_channel(0);
        queue
            .try_send(Work::Fetch {
                consumers: Arc::default(),
                keys: vec![key],
                readers: 1,
                interested: Box::new(|_, _| true),
                deadline: Instant::now() + Duration::from_secs(30),
                reply,
            })
            .unwrap();
        drop(queue);
        // The caller stopped waiting while the transfer was queued.
        drop(results);
        let totals = worker.run(&mut remote, path, rx);
        assert_eq!(totals.prefetched, 0);
        assert_eq!(totals.cancelled, 1);
        assert!(store.object_present(ContentHash::of_bytes(b"payload")));
        assert!(store.current_index(key)?.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn background_groups_consider_keys_beyond_the_first_batch() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("remote");
        let mut tier = Directory::new(&path);
        let count = INITIAL_LOOKUPS + 2 * LOOKUP_BATCH + 1;
        let keys = (0..count)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let (queue, rx) = mpsc::sync_channel(1);
        let (reply, _results) = mpsc::sync_channel(0);
        queue
            .try_send(Work::Fetch {
                consumers: Arc::default(),
                keys,
                readers: 1,
                interested: Box::new(|_, _| true),
                // Simulate a caller that has already stopped waiting.
                deadline: Instant::now(),
                reply,
            })
            .unwrap();
        drop(queue);
        let worker = Worker {
            store,
            reads: Arc::default(),
            outbox: Arc::default(),
            stop: Arc::default(),
            cancelled: Arc::default(),
            totals: Totals::default(),
            uploaded: Arc::default(),
        };
        let totals = worker.run(&mut tier, path, rx);
        assert_eq!(totals.batches, 3);
        assert_eq!(totals.index_reads, count);
        Ok(())
    }

    #[test]
    fn foreground_counts_distinct_keys() {
        let mut keys: Vec<_> = (0..INITIAL_LOOKUPS)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let last = keys.pop().unwrap();
        keys.extend_from_within(..);
        assert!(!Persistence::fills_foreground(keys.iter().copied()));
        keys.push(last);
        assert!(Persistence::fills_foreground(keys.into_iter()));
    }

    #[test]
    fn newly_ready_keys_overtake_speculative_reads_once() {
        let keys = [0, 1, 2, 3].map(|n| LookupKey::from_hash(ContentHash::of_bytes(&[n])));
        let mut schedule = Schedule::new(Vec::from(keys).into_iter());
        schedule.prioritize(keys[2], 5);
        schedule.prioritize(keys[3], 9);
        schedule.prioritize(keys[3], 3);
        assert_eq!(schedule.claim(), Some(keys[3]));
        schedule.prioritize(keys[3], 42);
        assert_eq!(schedule.claim(), Some(keys[2]));
        assert_eq!(schedule.claim(), Some(keys[0]));
        assert_eq!(schedule.claim(), Some(keys[1]));
        assert!(schedule.claim().is_none());
    }

    #[test]
    fn reprioritizing_a_full_queue_never_duplicates_work() {
        let keys: Vec<_> = (0..MAX_KEYS)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let mut schedule = Schedule::new(keys.clone().into_iter());
        let mut observed = BTreeSet::new();
        for &key in keys.iter().rev() {
            schedule.prioritize(key, usize::MAX);
            assert_eq!(schedule.claim(), Some(key));
            assert!(observed.insert(key));
            schedule.prioritize(key, 1);
        }
        assert_eq!(observed.len(), MAX_KEYS);
        assert!(schedule.claim().is_none());
    }

    #[test]
    fn bounded_rankings_replenish_beyond_the_first_window() {
        let keys: Vec<_> = (0..(2 * MAX_KEYS + 3))
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let mut schedule = Schedule::new(keys.clone().into_iter());
        for expected in keys {
            assert!(schedule.ranked.len() <= MAX_KEYS);
            assert_eq!(schedule.claim(), Some(expected));
            schedule.active.remove(&expected);
        }
        assert!(schedule.claim().is_none());
        assert!(schedule.pending.is_empty());
    }

    #[test]
    fn last_consumer_retires_a_lookup_between_members() {
        let mut consumers = Consumers::default();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"shared"));
        assert!(consumers.register(key));
        assert!(!consumers.register(key));
        let cancelled = OnceLock::new();
        let budget = Budget::Fetch {
            until: None,
            cancelled: &cancelled,
            users: None,
        }
        .for_lookup(&consumers, key);
        assert!(!consumers.take_missing(key));
        consumers.lookups[&key]
            .missing
            .store(true, Ordering::Relaxed);
        consumers.finished(key);
        assert!(consumers.take_missing(key));
        assert!(!consumers.take_missing(key));
        assert!(!budget.expired(Instant::now()));
        consumers.finished(key);
        assert!(budget.retired());
        assert!(budget.expired(Instant::now()));
        assert_eq!(
            budget.prefetch_stop(Instant::now()),
            Some(PrefetchStop::Cancelled)
        );
        assert!(cancelled.get().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn last_consumer_interrupts_in_flight_index_and_blob_reads() -> CargoResult<()> {
        use super::super::{Downloads, ipc::tests::interrupt_get};

        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let downloads = Downloads::default();
        let blob = Blob::Object(ContentHash::of_bytes(b"data"));
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"shared"));
        let cancelled = OnceLock::new();
        for index in [true, false] {
            let mut consumers = Consumers::default();
            consumers.register(key);
            let budget = Budget::Fetch {
                until: None,
                cancelled: &cancelled,
                users: None,
            }
            .for_lookup(&consumers, key);
            let mut totals = Totals::default();
            interrupt_get(
                || consumers.finished(key),
                |tier| {
                    let mut transfer = Transfer {
                        tier,
                        totals: &mut totals,
                        uploaded: &Uploads::default(),
                        budget,
                        operations: 0,
                    };
                    if index {
                        transfer.read(key)?;
                    } else {
                        downloads.install(&mut transfer, &store.layout, blob, || {})?;
                    }
                    Ok(())
                },
            )?;
            assert!(budget.retired());
            assert!(cancelled.get().is_none());
            assert_eq!(totals.index_reads + totals.blob_reads, 0);
            assert_eq!(totals.io_time, Duration::ZERO);
        }
        assert!(downloads.active.lock().unwrap().is_empty());
        assert!(!blob.path(&store.layout).try_exists()?);
        Ok(())
    }

    #[test]
    fn reader_pressure_reduces_concurrency_and_recovers_gradually() {
        let mut capacity = ReadConcurrency::new(4);
        let mut stats = Totals {
            started: 100,
            index_reads: 100,
            io_time: Duration::from_millis(100),
            bytes_read: 8192,
            ..Totals::default()
        };
        capacity.observe(&stats, Duration::from_millis(30));
        assert_eq!(capacity.current, 4);
        stats.io_time = Duration::from_millis(350);
        capacity.observe(&stats, Duration::from_millis(120));
        assert_eq!(capacity.current, 2);
        stats.failed_reads = 20;
        capacity.observe(&stats, Duration::from_secs(1));
        assert_eq!(capacity.current, 1);
        stats.failed_reads = 0;
        stats.io_time = Duration::from_secs(3);
        capacity.observe(&stats, Duration::from_secs(3));
        assert_eq!(capacity.current, 1);
        stats.io_time = Duration::from_millis(100);
        for expected in [2, 3, 4, 4] {
            capacity.observe(&stats, Duration::from_millis(30));
            assert_eq!(capacity.current, expected);
        }
    }

    #[test]
    fn foreground_returns_verified_dependencies_once_and_preserves_the_tail() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut tier = Directory::new(&tmp.path().join("remote"));
        let keys: Vec<_> = (0..INITIAL_LOOKUPS + 1)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        for (n, &key) in keys.iter().enumerate() {
            publish(
                &mut tier,
                &source.layout,
                key,
                candidate(&source, &n.to_le_bytes()),
            )?;
        }
        let batch = Lookups {
            downloads: Default::default(),
            consumers: &Consumers::default(),
            store: &store,
            interested: &|_, _| true,
            budget: Budget::Fetch {
                until: None,
                users: None,
                cancelled: &OnceLock::new(),
            },
        };
        let mut remaining = keys.clone().into_iter();
        let (tx, rx) = mpsc::sync_channel(INITIAL_LOOKUPS);
        let mut totals = Totals::default();
        batch.foreground(&mut tier, &mut remaining, MAX_READERS, &tx, &mut totals);
        assert_eq!(totals.prefetched, INITIAL_LOOKUPS);
        assert_eq!(remaining.as_slice(), &keys[INITIAL_LOOKUPS..]);
        let got: BTreeSet<_> = rx.try_iter().map(|ready| ready.key).collect();
        assert_eq!(got, keys[..INITIAL_LOOKUPS].iter().copied().collect());
        Ok(())
    }

    #[test]
    fn competing_consumers_reach_a_late_key_without_requesting_retired_work() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let path = tmp.path().join("remote");
        let mut tier = Directory::new(&path);
        let store = Store::open(&tmp.path().join("local"))?;
        let keys: Vec<_> = (0..MAX_KEYS + LOOKUP_BATCH)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let last = *keys.last().unwrap();
        let item = candidate(&source, b"payload");
        publish(&mut tier, &source.layout, last, item.clone())?;
        let mut consumers = Consumers::default();
        for &key in &keys {
            consumers.register(key);
            if key != last {
                consumers.finished(key);
            }
        }
        let batch = Lookups {
            downloads: Default::default(),
            store: &store,
            interested: &|_, _| true,
            consumers: &consumers,
            budget: Budget::Fetch {
                until: None,
                users: None,
                cancelled: &OnceLock::new(),
            },
        };
        let mut totals = Totals::default();
        let count = keys.len();
        let schedule = Mutex::new(Schedule::new(keys.into_iter()));
        batch.background(&mut tier, &schedule, count, MAX_READERS, &mut totals);
        assert_eq!(totals.retired, count - 1);
        assert_eq!(totals.index_reads, 1);
        assert_eq!(totals.prefetched, 1);
        assert_eq!(store.current_index(last)?.candidates, [item]);
        Ok(())
    }

    #[test]
    fn concurrent_keys_fetch_each_shared_blob_once() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut tier = Directory::new(&tmp.path().join("remote"));
        let item = candidate(&source, &[17; 128 << 10]);
        let keys = (0..MAX_READERS)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect::<Vec<_>>();
        for &key in &keys {
            publish(&mut tier, &source.layout, key, item.clone())?;
        }
        let batch = Lookups {
            downloads: Default::default(),
            consumers: &Consumers::default(),
            store: &store,
            interested: &|_, _| true,
            budget: Budget::Fetch {
                until: None,
                users: None,
                cancelled: &OnceLock::new(),
            },
        };
        let mut totals = Totals::default();
        batch.background(
            &mut tier,
            &Mutex::new(Schedule::new(keys.into_iter())),
            MAX_READERS,
            MAX_READERS,
            &mut totals,
        );
        assert_eq!(totals.prefetched, MAX_READERS);
        assert_eq!(totals.blob_reads, 2, "one manifest and one object");
        assert!(batch.downloads.active.lock().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn concurrent_readers_claim_each_key_once() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut tier = Directory::new(&tmp.path().join("remote"));
        let keys: Vec<_> = (0..33_u32)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let batch = Lookups {
            downloads: Default::default(),
            consumers: &Consumers::default(),
            store: &store,
            interested: &|_, _| true,
            budget: Budget::Fetch {
                until: None,
                users: None,
                cancelled: &OnceLock::new(),
            },
        };
        for readers in [1, MAX_READERS] {
            let mut totals = Totals::default();
            batch.background(
                &mut tier,
                &Mutex::new(Schedule::new(keys.clone().into_iter())),
                keys.len(),
                readers,
                &mut totals,
            );
            assert_eq!(totals.index_reads, keys.len());
            assert_eq!(totals.started, keys.len());
            assert_eq!(totals.empty, keys.len());
            assert_eq!(totals.failed_reads, 0);
            assert_eq!(totals.misses, keys.len());
            assert_eq!(totals.index_writes, 0);
        }
        Ok(())
    }

    #[test]
    fn late_libraries_share_a_window_inside_the_prefetch_deadline() {
        let now = Instant::now();
        let mut reads = Schedule::default();
        let long = now + Duration::from_secs(5);
        let short = now + Duration::from_millis(2);
        assert_eq!(reads.library_window(now, now), None);
        assert!(reads.library_until.is_none());
        let limit = now + LIBRARY_WAIT;
        assert_eq!(reads.library_window(now, long), Some(limit));
        assert_eq!(reads.library_window(now, short), Some(short));
        assert_eq!(
            reads.library_window(now + LIBRARY_WAIT / 2, long),
            Some(limit)
        );
        assert_eq!(reads.library_window(limit, long), None);
    }

    fn incoming_tier() -> Persistence {
        Persistence {
            observer: None,
            cli_report: false,
            prefetch_timeout: PREFETCH,
            queue: Mutex::new(None),
            consumers: OnceLock::new(),
            unqueued: AtomicUsize::new(0),
            done: Mutex::new(mpsc::sync_channel(0).1),
            reads: Arc::default(),
            outbox: Arc::default(),
            stop: Arc::default(),
            cancelled: Arc::default(),
        }
    }

    #[test]
    fn late_library_retry_requires_a_transfer_and_respects_cancellation() {
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"library"));
        let tier = incoming_tier();
        assert!(!tier.wait_for_library(key, false));
        let mut schedule = Schedule::new(vec![key].into_iter());
        schedule.deadline = Some(Instant::now() + PREFETCH);
        assert_eq!(schedule.claim(), Some(key));
        *tier.reads.lock().unwrap() = schedule;
        assert!(!tier.wait_for_library(key, false));
        {
            let mut reads = tier.reads.lock().unwrap();
            assert!(reads.library_until.is_none());
            reads.receiving(key);
        }
        tier.limit_library_waits(Some(Instant::now()));
        assert!(!tier.wait_for_library(key, true));
        assert!(tier.reads.lock().unwrap().library_until.is_none());
        tier.limit_library_waits(None);
        tier.reads.lock().unwrap().complete(key);
        // The import completed while the worker read an empty index.
        assert!(tier.wait_for_library(key, true));
        assert!(tier.reads.lock().unwrap().library_until.is_none());
        tier.cancel_prefetch();
        assert!(!tier.wait_for_library(key, true));
    }

    #[test]
    fn incoming_library_wakes_on_completion_cancellation_or_queued_work() {
        enum Wake {
            Complete,
            Cancel,
            Queued,
            TokenPending,
            TokenGranted,
        }
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"library"));
        for wake in [
            Wake::Complete,
            Wake::Cancel,
            Wake::Queued,
            Wake::TokenPending,
            Wake::TokenGranted,
        ] {
            let tier = incoming_tier();
            // A long, synthetic budget distinguishes a notification from a timeout.
            let deadline = Instant::now() + Duration::from_secs(30);
            {
                let mut reads = tier.reads.lock().unwrap();
                reads.active.insert(key, ReadPhase::Payload { deadline });
                reads.library_until = Some(deadline);
            }
            std::thread::scope(|scope| {
                let (done, result) = mpsc::sync_channel(1);
                let worker = &tier;
                scope.spawn(move || done.send(worker.wait_for_library(key, false)).unwrap());
                let guard = Instant::now() + Duration::from_secs(5);
                while !tier.reads.lock().unwrap().waiting.contains_key(&key) {
                    assert!(Instant::now() < guard, "worker failed to register");
                    std::thread::yield_now();
                }
                match wake {
                    Wake::Complete => tier.reads.lock().unwrap().complete(key),
                    Wake::Cancel => tier.cancel_prefetch(),
                    Wake::Queued => tier.limit_library_waits(Some(Instant::now())),
                    Wake::TokenPending => {
                        let limit = Instant::now() + Duration::from_millis(5);
                        tier.limit_library_waits(Some(limit));
                        assert!(result.recv_timeout(Duration::from_secs(5)).unwrap());
                        assert!(Instant::now() >= limit);
                        assert!(tier.reads.lock().unwrap().waiting.is_empty());
                        return;
                    }
                    Wake::TokenGranted => {
                        tier.limit_library_waits(Some(deadline));
                        tier.limit_library_waits(None);
                        let mut reads = tier.reads.lock().unwrap();
                        assert!(reads.waiting.contains_key(&key));
                        reads.complete(key);
                    }
                }
                assert_eq!(
                    result.recv_timeout(Duration::from_secs(5)).unwrap(),
                    !matches!(wake, Wake::Cancel)
                );
                assert!(tier.reads.lock().unwrap().waiting.is_empty());
            });
        }
    }

    #[test]
    fn only_remote_payloads_can_defer_admission() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("producer"))?;
        let local = Store::open(&tmp.path().join("consumer"))?;
        let mut tier = Directory::new(&tmp.path().join("provider"));
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&source, b"payload");
        let downloads = super::super::Downloads::default();
        let until = Instant::now() + PREFETCH;
        let mut schedule = Schedule::new(vec![key].into_iter());
        schedule.deadline = Some(until);
        assert_eq!(schedule.claim(), Some(key));
        let mut fetch = |tier: &mut Directory, allow| {
            fetch_shared(
                &downloads,
                tier,
                &local,
                key,
                Import::Full,
                |_, _| allow,
                || schedule.receiving(key),
            )
        };
        assert!(fetch(&mut tier, true)?.index.candidates.is_empty());
        publish(&mut tier, &source.layout, key, item.clone())?;
        assert_eq!(fetch(&mut tier, false)?.filtered, 1);
        assert_eq!(schedule.active[&key], ReadPhase::Lookup);
        let result = fetch_shared(
            &downloads,
            &mut tier,
            &local,
            key,
            Import::Full,
            |_, _| true,
            || schedule.receiving(key),
        )?;
        assert_eq!(result.index.candidates, [item]);
        assert_eq!(
            schedule.active[&key],
            ReadPhase::Payload { deadline: until }
        );
        // The object now exists locally. A second fetch verifies the
        // bytes without signalling another transfer.
        fetch_shared(
            &downloads,
            &mut tier,
            &local,
            key,
            Import::Full,
            |_, _| true,
            || panic!("local object"),
        )?;
        Ok(())
    }

    #[test]
    fn later_lookups_do_not_block_the_caller() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Arc::new(Store::open(&tmp.path().join("consumer"))?);
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let keys: Vec<_> = (0..=INITIAL_LOOKUPS)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let last = keys[INITIAL_LOOKUPS];
        let item = candidate(&source, b"payload");
        publish(&mut remote, &source.layout, last, item)?;
        let worker = Persistence::spawn(store.clone(), path.clone(), Box::new(remote), PREFETCH)?;
        let (resume, hold) = mpsc::channel();
        let (started, waiting) = mpsc::channel();
        let hold = Mutex::new(hold);
        worker.prefetch_matching(
            &store,
            keys.into_iter(),
            1,
            BTreeSet::new(),
            BTreeMap::new(),
            move |_, _| {
                started.send(()).unwrap();
                hold.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                true
            },
        );
        waiting.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(worker.reading(last), Some(ReadPhase::Lookup));
        assert!(
            worker
                .reading(LookupKey::from_hash(ContentHash::of_bytes(b"other")))
                .is_none()
        );
        // A blocked read must not delay an unrelated, complete publication.
        let upload = LookupKey::from_hash(ContentHash::of_bytes(b"publish"));
        let item = candidate(&store, b"new contents");
        store.update_index(upload, item.clone())?;
        worker.schedule(upload, &item)?;
        let mut observer = Directory::new(&path);
        let deadline = Instant::now() + Duration::from_secs(5);
        while observer.read(upload)?.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // The final transfer is still in progress. Recovery cancels
        // publication even if that transfer subsequently succeeds.
        worker.cancel_prefetch();
        assert!(worker.reading(last).is_none());
        resume.send(())?;
        drop(worker);
        assert!(store.current_index(last)?.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn delivery_selects_the_exact_candidate_without_reordering_the_index() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("home"))?;
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&store, b"contents");
        let mut newer = item.clone();
        newer.request = Some(ContentHash::of_bytes(b"other request"));
        let older = candidate(&store, b"older");
        let index = Index::new(vec![newer, item.clone(), older]);
        store.edit_index(key, |_| Ok(index.clone()))?;
        let intent = Intent::new(key, &item)?;
        assert!(matches!(intent.demand(&store)?, Demand::List(found) if found == item));
        assert_eq!(store.current_index(key)?, index);
        Ok(())
    }

    #[test]
    fn replay_checks_destination_and_current_membership() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("home"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&store, b"contents");
        store.update_index(key, item.clone())?;
        let id = remote.repository()?.unwrap();
        let outbox = Outbox::open(&store, &path, id)?;
        let intent = outbox.record(Intent::new(key, &item)?)?.unwrap();
        // A second process may finish the same work after an interrupted reply.
        for _ in 0..2 {
            assert!(matches!(
                outbox.replay(&mut remote, &store, &intent)?,
                Demand::List(_)
            ));
        }
        fs::rename(&path, tmp.path().join("old"))?;
        let replacement = Outbox::open(&store, &path, remote.repository()?.unwrap())?;
        assert_ne!(replacement.dir, outbox.dir);
        assert!(outbox.replay(&mut remote, &store, &intent).is_err());
        assert!(remote.read(key)?.is_none());
        store.edit_index(key, |_| Ok(Index::default()))?;
        assert!(matches!(
            outbox.replay(&mut remote, &store, &intent)?,
            Demand::Nothing
        ));
        Ok(())
    }

    #[test]
    fn a_missing_member_cannot_publish_a_root() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("home"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&store, b"contents");
        store.update_index(key, item.clone())?;
        let outbox = Outbox::open(&store, &path, remote.repository()?.unwrap())?;
        let intent = outbox.record(Intent::new(key, &item)?)?.unwrap();
        fs::remove_file(store.layout.object_path(ContentHash::of_bytes(b"contents")))?;
        assert!(matches!(
            outbox.replay(&mut remote, &store, &intent)?,
            Demand::Nothing
        ));
        assert!(remote.read(key)?.is_none());
        Ok(())
    }

    #[test]
    fn parallel_publications_share_one_copy_of_each_member() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let item = candidate(&store, b"contents");
        let uploads = Uploads::default();
        let totals = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for n in 0..MAX_WRITERS {
                let mut remote = Directory::new(&tmp.path().join("remote"));
                let item = item.clone();
                let layout = &store.layout;
                let uploaded = &uploads;
                handles.push(scope.spawn(move || -> CargoResult<Totals> {
                    let mut totals = Totals::default();
                    let mut transfer = Transfer {
                        tier: &mut remote,
                        totals: &mut totals,
                        budget: Budget::Publish(&OnceLock::new()),
                        uploaded,
                        operations: 0,
                    };
                    let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
                    publish(&mut transfer, layout, key, item)?;
                    Ok(totals)
                }));
            }
            let mut total = Totals::default();
            for handle in handles {
                total.combine(handle.join().unwrap()?);
            }
            Ok::<_, anyhow::Error>(total)
        })?;
        assert_eq!(totals.blob_writes, 2);
        assert_eq!(totals.reused_uploads, 2 * (MAX_WRITERS - 1));
        assert_eq!(totals.index_writes, MAX_WRITERS);
        Ok(())
    }

    #[test]
    fn only_acknowledged_blobs_are_reused() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut remote = Directory::new(&tmp.path().join("remote"));
        let item = candidate(&store, b"contents");
        let mut totals = Totals::default();
        let mut transfer = Transfer {
            tier: &mut remote,
            totals: &mut totals,
            budget: Budget::Publish(&OnceLock::new()),
            uploaded: &Uploads::default(),
            operations: 0,
        };
        let blob = Blob::Object(ContentHash::of_bytes(b"contents"));
        assert!(
            transfer
                .put(blob, Payload::Path(&tmp.path().join("missing")))
                .is_err()
        );
        for id in [b"one", b"two"] {
            let key = LookupKey::from_hash(ContentHash::of_bytes(id));
            publish(&mut transfer, &store.layout, key, item.clone())?;
        }
        assert_eq!(totals.blob_writes, 2);
        assert_eq!(totals.reused_uploads, 2);
        assert_eq!(totals.index_writes, 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn publication_can_expire_while_staging_or_rechecking_an_object() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let mut client = super::super::ipc::Client::new(
            tmp.path().join("missing-socket"),
            tmp.path().to_owned(),
            None,
            Duration::from_secs(5),
        );
        let bytes = vec![7; 256 << 10];
        let hash = ContentHash::of_bytes(&bytes);
        let path = tmp.path().join("source");
        fs::write(&path, bytes)?;
        for reused in [false, true] {
            let stop = OnceLock::new();
            let uploaded = Uploads::default();
            if reused {
                *uploaded.slot(Blob::Object(hash)).unwrap().lock().unwrap() = Upload::Stored;
            }
            let mut transfer = Transfer {
                tier: &mut client,
                totals: &mut Totals::default(),
                budget: Budget::Publish(&stop),
                uploaded: &uploaded,
                operations: 0,
            };
            let checks = std::cell::Cell::new(0);
            let check = || {
                let slot = uploaded.slot(Blob::Object(hash)).unwrap();
                assert_eq!(slot.try_lock().is_ok(), reused);
                checks.set(checks.get() + 1);
                if checks.get() == 2 {
                    stop.set(Instant::now()).unwrap();
                }
                Ok(())
            };
            let source = Payload::Stream(&path, &check);
            let error = transfer.put(Blob::Object(hash), source).unwrap_err();
            assert_eq!(
                error.downcast::<io::Error>()?.kind(),
                io::ErrorKind::TimedOut
            );
            assert_eq!(checks.get(), 2);
            assert_eq!(transfer.totals.blob_writes, 0);
            assert_eq!(transfer.totals.reused_uploads, 0);
            assert_eq!(transfer.operations, usize::from(!reused));
            assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reusing_a_streamed_upload_requires_a_matching_source() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let mut client = super::super::ipc::Client::new(
            tmp.path().join("missing-socket"),
            tmp.path().to_owned(),
            None,
            Duration::from_secs(5),
        );
        let hash = ContentHash::of_bytes(b"contents");
        let uploaded = Uploads::default();
        *uploaded.slot(Blob::Object(hash)).unwrap().lock().unwrap() = Upload::Stored;
        let mut transfer = Transfer {
            tier: &mut client,
            totals: &mut Totals::default(),
            budget: Budget::Publish(&OnceLock::new()),
            uploaded: &uploaded,
            operations: 0,
        };
        assert!(transfer.verifies_object_on_put());
        let path = tmp.path().join("source");
        fs::write(&path, b"modified")?;
        assert!(transfer.put_object(hash, &path).is_err());
        assert_eq!(transfer.totals.reused_uploads, 0);
        fs::write(&path, b"contents")?;
        transfer.put_object(hash, &path)?;
        assert_eq!(transfer.totals.reused_uploads, 1);
        assert_eq!(transfer.operations, 0);
        Ok(())
    }

    #[test]
    fn acknowledged_upload_still_checks_the_local_object() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut remote = Directory::new(&tmp.path().join("remote"));
        let item = candidate(&store, b"contents");
        let mut totals = Totals::default();
        let mut transfer = Transfer {
            tier: &mut remote,
            totals: &mut totals,
            budget: Budget::Publish(&OnceLock::new()),
            uploaded: &Uploads::default(),
            operations: 0,
        };
        let key = |bytes| LookupKey::from_hash(ContentHash::of_bytes(bytes));
        publish(&mut transfer, &store.layout, key(b"one"), item.clone())?;
        let path = store.layout.object_path(ContentHash::of_bytes(b"contents"));
        fs::remove_file(&path)?;
        fs::write(&path, b"modified")?;
        assert!(publish(&mut transfer, &store.layout, key(b"two"), item.clone()).is_err());
        assert_eq!(totals.reused_uploads, 0);
        assert!(remote.read(key(b"two"))?.is_none());
        // A new connection may also skip the copy on finding a valid
        // destination object. It must still reject a damaged source.
        assert!(publish(&mut remote, &store.layout, key(b"two"), item.clone()).is_err());
        assert!(remote.read(key(b"two"))?.is_none());
        fs::write(path, b"contents")?;
        publish(&mut remote, &store.layout, key(b"two"), item)?;
        Ok(())
    }

    #[test]
    fn backlogs_give_new_and_recovered_work_a_turn() {
        let mut ready = Backlog::default();
        ready.fresh.extend(["one".into(), "two".into()]);
        ready.recovered.extend(["old".into(), "older".into()]);
        for name in ["one", "old", "two", "older"] {
            assert_eq!(ready.pop().unwrap(), Path::new(name));
        }
    }

    #[test]
    fn adopt_an_unacknowledged_intent_created_after_open() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let worker = Outbox::open(&store, &path, id)?;
        let peer = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"payload");
        let intent = Intent::new(LookupKey::from_hash(id), &item)?;
        let file = peer.record(intent)?.unwrap();
        drop(peer);
        assert_eq!(worker.record(intent)?, Some(file.clone()));
        assert!(worker.record(intent)?.is_none());
        assert_eq!(worker.pending.load(Ordering::Relaxed), 1);
        assert_eq!(worker.next().as_ref(), Some(&file));
        worker.acknowledge(&store, &file, Demand::Nothing)?;
        assert_eq!(worker.pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn acknowledgement_by_a_peer_releases_capacity() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let a = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"payload");
        let intent = Intent::new(LookupKey::from_hash(id), &item)?;
        a.record(intent)?;
        let b = Outbox::open(&store, &path, id)?;
        a.acknowledge(&store, &a.next().unwrap(), Demand::Nothing)?;
        b.acknowledge(&store, &b.next().unwrap(), Demand::Nothing)?;
        assert_eq!(b.pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn backlog_outlives_the_notification_channel() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let outbox = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"payload");
        for n in 0..272_u32 {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
            let intent = Intent::new(key, &item)?;
            assert!(outbox.record(intent)?.is_some());
            assert!(outbox.record(intent)?.is_none());
        }
        assert_eq!(std::iter::from_fn(|| outbox.next()).count(), 272);
        let reopened = Outbox::open(&store, &path, id)?;
        assert_eq!(reopened.pending.load(Ordering::Relaxed), 272);
        assert_eq!(std::iter::from_fn(|| reopened.next()).unique().count(), 272);
        Ok(())
    }

    #[test]
    fn publisher_totals_include_completed_and_deferred_work() {
        let mut totals = Totals::default();
        for _ in 0..MAX_WRITERS {
            totals.combine(Totals {
                uploads: 1,
                index_writes: 2,
                blob_writes: 3,
                retries: 4,
                ..Totals::default()
            });
        }
        assert_eq!(totals.uploads, MAX_WRITERS);
        assert_eq!(totals.index_writes, MAX_WRITERS * 2);
        assert_eq!(totals.blob_writes, MAX_WRITERS * 3);
        assert_eq!(totals.retries, MAX_WRITERS * 4);
    }

    #[test]
    fn recovered_work_refills_a_full_window_after_acknowledgement() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let dir = Outbox::open(&store, &path, id)?.dir;
        for n in 0..MAX_PENDING + 3 {
            fs::write(dir.join(format!("{n}.json")), [])?;
        }
        let queue = Outbox::open(&store, &path, id)?;
        assert_eq!(queue.pending.load(Ordering::Relaxed), MAX_PENDING);
        let held = queue.next().unwrap();
        while let Some(path) = queue.next() {
            queue.acknowledge(&store, &path, Demand::Nothing)?;
        }
        assert_eq!(fs::read_dir(&dir)?.count(), 4);
        queue.acknowledge(&store, &held, Demand::Nothing)?;
        let mut more = 0;
        while let Some(path) = queue.next() {
            more += 1;
            queue.acknowledge(&store, &path, Demand::Nothing)?;
        }
        assert_eq!(more, 3);
        assert_eq!(queue.pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn leftovers_leave_room_for_new_uploads() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let dir = Outbox::open(&store, &path, id)?.dir;
        for n in 0..MAX_PENDING {
            fs::write(dir.join(format!("{n}.json")), [])?;
        }
        let queue = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"payload");
        let intent = |n: usize| {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
            Intent::new(key, &item)
        };
        for n in 0..MAX_PENDING {
            assert!(queue.record(intent(n)?)?.is_some());
        }
        // The limit still applies to what this process adds.
        assert!(queue.record(intent(MAX_PENDING)?).is_err());
        assert!(queue.record(intent(0)?)?.is_none());
        Ok(())
    }

    #[test]
    fn open_announcements_count_towards_the_limit() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let outbox = Outbox::open(&store, &path, ContentHash::of_bytes(b"repository"))?;
        let item = candidate(&store, b"payload");
        let intent = |n: usize| {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
            Intent::new(key, &item)
        };
        for n in 1..MAX_PENDING {
            outbox.record(intent(n)?)?;
        }
        // Another thread that waited too long continues without the lock.
        *outbox.patience.lock().unwrap() = Duration::ZERO;
        let last = outbox.announce(intent(0)?)?;
        assert!(outbox.announce(intent(MAX_PENDING)?).is_err());
        outbox.submit(last);
        assert_eq!(pending_uploads(&store.layout.root)?, MAX_PENDING);
        // A delivery makes room for exactly one more.
        let file = outbox.next().unwrap();
        outbox.acknowledge(&store, &file, Demand::Nothing)?;
        outbox.record(intent(MAX_PENDING)?)?;
        assert!(outbox.record(intent(MAX_PENDING + 1)?).is_err());
        Ok(())
    }

    #[test]
    fn leftovers_that_are_needed_again_leave_room_for_new_uploads() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let item = candidate(&store, b"payload");
        let intent = |n: usize| {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
            Intent::new(key, &item)
        };
        Outbox::open(&store, &path, id)?.record(intent(0)?)?;
        let outbox = Outbox::open(&store, &path, id)?;
        assert!(outbox.record(intent(0)?)?.is_none());
        for n in 1..=MAX_PENDING {
            assert!(outbox.record(intent(n)?)?.is_some());
        }
        assert!(outbox.record(intent(MAX_PENDING + 1)?).is_err());
        // Its delivery makes no room either.
        let leftover = outbox.path(&intent(0)?)?;
        while outbox.next().unwrap() != leftover {}
        outbox.acknowledge(&store, &leftover, Demand::Nothing)?;
        assert_eq!(pending_uploads(&store.layout.root)?, MAX_PENDING);
        assert!(outbox.record(intent(MAX_PENDING + 1)?).is_err());
        Ok(())
    }

    #[test]
    fn an_upload_that_the_index_never_lists_is_discarded() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("tier");
        let tier = Box::new(Directory::new(&path));
        let worker = Persistence::spawn(store.clone(), path, tier, PREFETCH)?;
        worker.discover(Some(Duration::from_secs(10)));
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        // The build could not update the index.
        drop(worker.announce(key, &candidate(&store, b"payload"))?);
        worker.finish(Duration::from_secs(10))?;
        assert_eq!(pending_uploads(&store.layout.root)?, 0);
        Ok(())
    }

    /// A connection after too many failed requests. Its copies still work.
    struct GivenUp(Directory);

    impl Tier for GivenUp {
        fn fork(&self) -> Option<super::super::OpenTier> {
            self.0.fork()
        }
        fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
            self.0.repository()
        }
        fn get(&mut self, _: Blob, _: &mut File) -> CargoResult<Fetch> {
            Err(super::super::ServiceError::Exhausted.into())
        }
        fn put(&mut self, _: Blob, _: Payload<'_>) -> CargoResult<()> {
            Err(super::super::ServiceError::Exhausted.into())
        }
        fn read(&mut self, _: LookupKey) -> CargoResult<Option<Root>> {
            Err(super::super::ServiceError::Exhausted.into())
        }
        fn replace(&mut self, _: LookupKey, _: Option<&str>, _: &[u8]) -> CargoResult<Publication> {
            Err(super::super::ServiceError::Exhausted.into())
        }
    }

    #[test]
    fn other_connections_continue_after_the_first_gave_up() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("tier");
        let tier = Box::new(GivenUp(Directory::new(&path)));
        let worker = Persistence::spawn(store.clone(), path.clone(), tier, PREFETCH)?;
        worker.discover(Some(Duration::from_secs(10)));
        for n in 0..8_u8 {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&[n]));
            let item = candidate(&store, &[n]);
            store.update_index(key, item.clone())?;
            worker.schedule(key, &item)?;
        }
        let error = worker.finish(Duration::from_secs(10)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "storage publication incomplete (1 pending, 0 could not be queued)"
        );
        Ok(())
    }

    #[test]
    fn a_connection_that_gave_up_leaves_the_queue_to_others() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("tier");
        let mut tier = Directory::new(&path);
        let queue = Outbox::open(&store, &path, tier.repository()?.unwrap())?;
        for n in 0..4_u8 {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&[n]));
            let item = candidate(&store, &[n]);
            store.update_index(key, item.clone())?;
            queue.record(Intent::new(key, &item)?)?;
        }
        let mut worker = Worker {
            store,
            reads: Arc::default(),
            outbox: Arc::new(OnceLock::from(queue)),
            stop: Arc::default(),
            cancelled: Arc::default(),
            totals: Totals::default(),
            uploaded: Arc::default(),
        };
        worker.drain(&mut GivenUp(tier.clone()));
        assert_eq!(worker.totals.exhausted, 1);
        worker.drain(&mut tier);
        assert_eq!(worker.totals.uploads, 3);
        Ok(())
    }

    #[test]
    fn two_recovering_workers_publish_only_complete_roots() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("tier");
        let mut target = Directory::new(&path);
        let id = target.repository()?.unwrap();
        let queue = Outbox::open(&store, &path, id)?;
        let mut keys = Vec::new();
        for n in 0..16_u32 {
            let data = n.to_le_bytes();
            let key = LookupKey::from_hash(ContentHash::of_bytes(&data));
            let item = candidate(&store, &data);
            store.update_index(key, item.clone())?;
            queue.record(Intent::new(key, &item)?)?;
            keys.push(key);
        }
        let start = || {
            Persistence::spawn(
                store.clone(),
                path.clone(),
                Box::new(Directory::new(&path)),
                PREFETCH,
            )
        };
        let first = start()?;
        let second = start()?;
        std::thread::scope(|scope| {
            let peer = scope.spawn(|| first.finish(Duration::from_secs(10)));
            second.finish(Duration::from_secs(10))?;
            peer.join().unwrap()
        })?;
        let consumer = Store::open(&tmp.path().join("consumer"))?;
        for key in keys {
            let restored = fetch(&mut target, &consumer, key, |_, _| true)?;
            assert_eq!(
                restored.index.candidates,
                store.current_index(key)?.candidates
            );
        }
        assert_eq!(fs::read_dir(&queue.dir)?.count(), 0);
        Ok(())
    }

    #[test]
    fn saturated_queue_is_replayed_after_restart() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("tier");
        let mut tier = Directory::new(&path);
        let id = tier.repository()?.unwrap();
        let outbox = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"same");
        // Simulate exit between writing an intent and the worker receiving it.
        let mut keys = Vec::new();
        for n in 0..=CHANNEL {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
            store.update_index(key, item.clone())?;
            outbox.record(Intent::new(key, &item)?)?.unwrap();
            keys.push(key);
        }
        let worker = Persistence::spawn(
            store.clone(),
            path.clone(),
            Box::new(Directory::new(&path)),
            PREFETCH,
        )?;
        worker.prefetch(&store, std::iter::empty());
        worker.finish(Duration::from_secs(5))?;
        drop(worker);
        for key in keys {
            assert!(tier.read(key)?.is_some());
        }
        assert_eq!(fs::read_dir(&outbox.dir)?.count(), 0);
        Ok(())
    }

    #[test]
    fn repeated_builds_release_store_pins_and_drain_restart_backlogs() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let local = tmp.path().join("local");
        let remote = tmp.path().join("remote");
        let mut directory = Directory::new(&remote);
        let repository = directory.repository()?.unwrap();
        for count in [CHANNEL - 1, CHANNEL, CHANNEL + 1, 1] {
            let store = Arc::new(Store::open(&local)?);
            let outbox = Outbox::open(&store, &remote, repository)?;
            assert_eq!(outbox.pending.load(Ordering::Relaxed), 0);
            let item = candidate(&store, b"same");
            let mut keys = Vec::new();
            for index in 0..count {
                let key = LookupKey::from_hash(ContentHash::of_bytes(&index.to_le_bytes()));
                store.update_index(key, item.clone())?;
                outbox.record(Intent::new(key, &item)?)?.unwrap();
                keys.push(key);
            }
            let worker = Persistence::spawn(
                store.clone(),
                remote.clone(),
                Box::new(Directory::new(&remote)),
                PREFETCH,
            )?;
            worker.prefetch(&store, keys.iter().copied());
            worker.finish(Duration::from_secs(15))?;
            drop(worker);
            assert_eq!(Arc::strong_count(&store), 1);
            assert_eq!(fs::read_dir(&store.layout.staging)?.count(), 0);
            assert_eq!(fs::read_dir(&outbox.dir)?.count(), 0);
            for key in keys {
                let root = directory.read(key)?.unwrap();
                let index = super::super::decode_index(&root.bytes)?;
                assert_eq!(index.candidates, [item.clone()]);
            }
            drop(store);
            let report = crate::shared_storage::report(&local)?;
            assert_eq!(report.objects, 1);
            assert_eq!(report.manifests, 1);
        }
        Ok(())
    }

    #[test]
    fn gc_reclaims_displaced_intents_after_publication_releases_the_store() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let local = tmp.path().join("local");
        let path = tmp.path().join("provider");
        let store = Store::open(&local)?;
        let layout = store.layout.clone();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"input"));
        let outbox = Outbox::open(&store, &path, ContentHash::of_bytes(b"repository"))?;
        let enqueue = |bytes: &[u8]| -> CargoResult<PathBuf> {
            let item = candidate(&store, bytes);
            store.update_index_with_limit(key, item.clone(), 1)?;
            Ok(outbox.record(Intent::new(key, &item)?)?.unwrap())
        };
        let old = enqueue(b"older")?;
        let current = enqueue(b"newer")?;
        let publisher = store.pin(key.as_hash())?;
        drop(store);
        assert!(crate::shared_storage::report(&local).is_err());
        drop(publisher);
        let _exclusive =
            crate::shared_storage::locking::try_lock_exclusive(&layout.gc_lock)?.unwrap();
        let removed = crate::shared_storage::garbage(&layout, None, None)?;
        assert!(removed.contains(&old));
        assert!(!removed.contains(&current));
        assert!(
            old.exists() && current.exists(),
            "preview must preserve both requests"
        );
        Ok(())
    }

    /// Commits a write and then loses the reply.
    struct LostReply {
        dir: Directory,
        remaining: usize,
        edits: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Tier for LostReply {
        fn supports_optimistic_create(&self) -> bool {
            true
        }
        fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
            self.dir.repository()
        }
        fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
            self.dir.get(blob, into)
        }
        fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()> {
            self.dir.put(blob, source)
        }
        fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
            self.edits.lock().unwrap().push("read");
            self.dir.read(key)
        }
        fn replace(
            &mut self,
            key: LookupKey,
            expected: Option<&str>,
            bytes: &[u8],
        ) -> CargoResult<Publication> {
            self.edits.lock().unwrap().push(if expected.is_none() {
                "create"
            } else {
                "replace"
            });
            let result = self.dir.replace(key, expected, bytes)?;
            if self.remaining > 0 {
                self.remaining -= 1;
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
            Ok(result)
        }
    }

    fn library(store: &Store, archive: &[u8]) -> CargoResult<Candidate> {
        let metadata = ContentHash::of_bytes(b"metadata");
        store.store_buffer(metadata, b"metadata")?;
        let hash = ContentHash::of_bytes(archive);
        store.store_buffer(hash, archive)?;
        let (entry, _pin) = store.write_manifest(&serde_json::json!({
            "files": {
                "libtest.rmeta": {"hash": metadata},
                "libtest.rlib": {"hash": hash}
            }
        }))?;
        Ok(Candidate {
            request: Some(ContentHash::of_bytes(b"conditions")),
            ..Candidate::unconditional(entry)
        })
    }

    #[test]
    fn imports_report_only_committed_candidates() -> CargoResult<()> {
        use crate::shared_storage::store::CandidateEnv;

        let tmp = tempfile::tempdir()?;
        let store = Store::open(tmp.path())?;
        let local = candidate(&store, b"local");
        let first = candidate(&store, b"first");
        // A manifest can be listed multiple times under different conditions.
        let second = Candidate {
            entry: local.entry,
            ..candidate(&store, b"second")
        };
        for by_bytes in [false, true] {
            let key = LookupKey::from_hash(if by_bytes { first.entry } else { second.entry });
            let mut current = Index::new(vec![local.clone()]);
            if by_bytes {
                current.candidates[0].env.push(CandidateEnv {
                    name: "x".repeat(MAX_INDEX as usize - 1024),
                    value_hash: None,
                });
            } else {
                for i in 1..MAX_CANDIDATES - 1 {
                    current.candidates.push(Candidate {
                        request: Some(ContentHash::of_bytes(&i.to_le_bytes())),
                        ..local.clone()
                    });
                }
            }
            store.edit_index(key, |_| Ok(current))?;
            let mut dropped = second.clone();
            if by_bytes {
                dropped.env.push(CandidateEnv {
                    name: "y".repeat(1024),
                    value_hash: None,
                });
            }
            let index = Index::new(vec![first.clone(), dropped]);
            let mut reported = Vec::new();
            Ready { key, index }.import_with(
                &store,
                &Consumers::default(),
                Some(|entry| reported.push(entry)),
            );
            assert_eq!(reported, [first.entry]);
            assert_eq!(store.current_index(key)?.candidates.last(), Some(&first));
        }
        Ok(())
    }

    #[test]
    fn metadata_import_is_private_and_respects_withdrawals() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Arc::new(Store::open(&tmp.path().join("consumer"))?);
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let original = library(&source, b"original")?;
        publish(&mut remote, &source.layout, key, original.clone())?;

        // The private candidate does not promise a complete local build.
        let worker = Persistence::spawn(
            store.clone(),
            path.clone(),
            Box::new(remote),
            Duration::from_secs(5),
        )?;
        worker.prefetch_matching(
            &store,
            [key].into_iter(),
            1,
            [key].into(),
            BTreeMap::new(),
            |_, _| true,
        );
        assert_eq!(worker.metadata_index(&store, key)?.candidates, [original]);
        assert!(store.current_index(key)?.candidates.is_empty());
        assert!(store.object_present(ContentHash::of_bytes(b"metadata")));
        assert!(
            !store
                .layout
                .object_path(ContentHash::of_bytes(b"original"))
                .exists()
        );

        // A different archive with identical metadata still conflicts.
        // Withdrawals learned after the provider lookup matter as well.
        let later = library(&store, b"other")?;
        store.update_index(key, later.clone())?;
        assert!(worker.metadata_index(&store, key)?.candidates.is_empty());
        let current = store.current_index(key)?;
        assert!(current.has_records() && current.candidates.is_empty());
        assert!(worker.metadata_index(&store, key)?.candidates.is_empty());
        store.update_index(key, later)?;
        assert!(store.current_index(key)?.candidates.is_empty());
        worker.finish(Duration::from_secs(5))
    }

    #[test]
    fn metadata_import_requires_intact_selected_files() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Store::open(&tmp.path().join("consumer"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        publish(
            &mut remote,
            &source.layout,
            key,
            library(&source, b"archive")?,
        )?;
        let layout = SharedStorageLayout::new(&path);
        let file = layout.object_path(ContentHash::of_bytes(b"metadata"));
        fs::write(&file, b"corrupted")?;
        let fetch = |remote: &mut Directory| {
            fetch_shared(
                &Default::default(),
                remote,
                &store,
                key,
                Import::Metadata,
                |_, _| true,
                || {},
            )
        };
        assert!(fetch(&mut remote).is_err());
        fs::remove_file(file)?;
        let missing = fetch(&mut remote)?;
        assert_eq!(missing.incomplete, 1);
        assert!(missing.index.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn repeated_delivery_does_not_restore_a_withdrawn_output() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let first = Store::open(&tmp.path().join("first"))?;
        let second = Arc::new(Store::open(&tmp.path().join("second"))?);
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let repository = remote.repository()?.unwrap();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let x = candidate(&first, b"first output");
        let with_same_inputs = |store: &Store, data: &[u8]| Candidate {
            request: x.request,
            ..candidate(store, data)
        };
        let y = with_same_inputs(&second, b"second output");
        publish(&mut remote, &first.layout, key, x.clone())?;
        second.update_index(key, y.clone())?;

        // The worker repeats the delivery because the reply was lost.
        let tier = LostReply {
            dir: Directory::new(&path),
            remaining: 1,
            edits: Arc::default(),
        };
        let worker = Persistence::spawn(second.clone(), path.clone(), Box::new(tier), PREFETCH)?;
        worker.discover(Some(Duration::from_secs(10)));
        worker.schedule(key, &y)?;
        worker.finish(Duration::from_secs(10))?;
        let conflicted = remote.read(key)?.unwrap();
        assert!(decode_index(&conflicted.bytes)?.candidates.is_empty());

        // A later process repeats it because the first one could not remove
        // the request.
        let outbox = Outbox::open(&second, &path, repository)?;
        let request = outbox.record(Intent::new(key, &y)?)?.unwrap();
        assert!(matches!(
            outbox.replay(&mut remote, &second, &request)?,
            Demand::List(_)
        ));
        publish(&mut remote, &first.layout, key, x.clone())?;
        assert_eq!(remote.read(key)?.unwrap().token, conflicted.token);

        // The output of a rebuild is shared, also with a home that still has
        // a withdrawn one.
        let z = with_same_inputs(&first, b"third output");
        publish(&mut remote, &first.layout, key, z.clone())?;
        let index = fetch(&mut remote, &second, key, |_, _| true)?.index;
        Ready { key, index }.import(&second, &Consumers::default());
        assert_eq!(second.current_index(key)?.candidates, [z]);
        Ok(())
    }

    /// Publish a result with the given messages. All results have the same
    /// conditions.
    fn result(store: &Store, output: &str, messages: &str) -> CargoResult<Candidate> {
        let object = candidate(store, output.as_bytes());
        let mut manifest: serde_json::Value =
            super::super::decode_manifest(&fs::read(store.layout.manifest_path(object.entry))?)?;
        manifest["stderr"] = messages.into();
        let (entry, _pin) = store.write_manifest(&manifest)?;
        Ok(Candidate {
            request: Some(ContentHash::of_bytes(b"conditions")),
            ..Candidate::unconditional(entry)
        })
    }

    #[test]
    fn optimistic_create_requires_an_explicit_miss_and_replays_after_conflict() -> CargoResult<()> {
        let cases: [(&str, &[&str]); 5] = [
            ("missing", &["read", "create"]),
            ("empty", &["read", "read", "replace"]),
            ("filtered", &["read", "read", "replace"]),
            ("race", &["read", "create", "read", "replace"]),
            ("lost", &["read", "create", "read"]),
        ];
        for (case, expected) in cases {
            let tmp = tempfile::tempdir()?;
            let store = Arc::new(Store::open(&tmp.path().join("local"))?);
            let path = tmp.path().join("remote");
            let mut remote = Directory::new(&path);
            let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
            let built = result(&store, "local", "")?;
            let peer = Candidate {
                request: Some(ContentHash::of_bytes(b"other conditions")),
                ..result(&store, "other", "")?
            };
            if case == "empty" {
                assert_eq!(
                    remote.replace(key, None, &Index::default().encode()?)?,
                    Publication::Committed
                );
            } else if case == "filtered" {
                publish(&mut remote, &store.layout, key, peer.clone())?;
            }
            let edits = Arc::default();
            let tier = LostReply {
                dir: Directory::new(&path),
                remaining: usize::from(case == "lost"),
                edits: Arc::clone(&edits),
            };
            let wait = Duration::from_secs(10);
            let worker = Persistence::spawn(store.clone(), path, Box::new(tier), wait)?;
            worker.prefetch_matching(
                &store,
                [key].into_iter(),
                1,
                BTreeSet::new(),
                BTreeMap::new(),
                |_, _| false,
            );
            if case == "race" {
                publish(&mut remote, &store.layout, key, peer.clone())?;
            }
            let upload = worker.announce_build(key, &built)?;
            store.update_index(key, built.clone())?;
            worker.submit(upload);
            worker.finish(wait)?;
            assert_eq!(edits.lock().unwrap().as_slice(), expected, "{case}");
            let index = decode_index(&remote.read(key)?.unwrap().bytes)?;
            let mut wanted = vec![built];
            if matches!(case, "race" | "filtered") {
                wanted.push(peer);
            }
            assert_eq!(index.candidates, wanted, "{case}");
        }
        Ok(())
    }

    #[test]
    fn optimistic_create_is_not_recovered_or_adopted() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("remote");
        let mut tier = LostReply {
            dir: Directory::new(&path),
            remaining: 0,
            edits: Arc::default(),
        };
        let id = tier.repository()?.unwrap();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = result(&store, "local", "")?;
        let intent = Intent::new(key, &item)?;
        let first = Outbox::open(&store, &path, id)?;
        let upload = first.announce_with_hint(intent, true)?;
        store.update_index(key, item)?;
        first.submit(upload);
        drop(first);

        let later = Outbox::open(&store, &path, id)?;
        // Announcing the same candidate again must not rearm an existing request.
        later.submit(later.announce_with_hint(intent, true)?);
        let file = later.next().unwrap();
        let met = later.replay(&mut tier, &store, &file)?;
        later.acknowledge(&store, &file, met)?;
        assert_eq!(tier.edits.lock().unwrap().as_slice(), ["read", "create"]);
        Ok(())
    }

    #[test]
    fn builds_with_other_messages_share_one_result() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let first = Store::open(&tmp.path().join("first"))?;
        let second = Store::open(&tmp.path().join("second"))?;
        let mut remote = Directory::new(&tmp.path().join("remote"));
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let x = result(&first, "output", "took one second")?;
        let y = result(&second, "output", "took two seconds")?;
        publish(&mut remote, &first.layout, key, x.clone())?;
        let published = remote.read(key)?.unwrap().token;
        second.update_index(key, y.clone())?;
        publish(&mut remote, &second.layout, key, y.clone())?;
        assert_eq!(remote.read(key)?.unwrap().token, published);

        // The second home keeps its own result and transfers no other one.
        let found = fetch(&mut remote, &second, key, |_, _| true)?;
        assert!(found.index.candidates.is_empty() && !found.index.has_records());
        assert_eq!((found.local, found.incomplete), (1, 0));
        // This also holds if it published the result during the lookup.
        let index = Index::new(vec![x]);
        Ready { key, index }.import(&second, &Consumers::default());
        assert_eq!(second.current_index(key)?.candidates, [y]);
        Ok(())
    }

    #[test]
    fn a_withdrawn_output_leaves_every_store() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let first = Store::open(&tmp.path().join("first"))?;
        let second = Store::open(&tmp.path().join("second"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        for (store, output) in [(&first, "x"), (&second, "y")] {
            let item = result(store, output, "")?;
            store.update_index(key, item.clone())?;
            publish(&mut remote, &store.layout, key, item)?;
        }
        // The first home still has its output, which no longer has a copy at
        // the destination. The lookup finds nothing, but tells it so.
        assert_eq!(first.current_index(key)?.candidates.len(), 1);
        let store = Arc::new(Store::open(&tmp.path().join("first"))?);
        let worker = Persistence::spawn(
            store.clone(),
            path.clone(),
            Box::new(Directory::new(&path)),
            PREFETCH,
        )?;
        worker.prefetch(&store, [key].into_iter());
        worker.finish(Duration::from_secs(10))?;
        assert!(first.current_index(key)?.candidates.is_empty());

        // A rebuild of the same output does not bring it back.
        let again = result(&first, "x", "with a message")?;
        first.update_index(key, again.clone())?;
        assert!(first.current_index(key)?.candidates.is_empty());
        publish(&mut remote, &first.layout, key, again)?;
        let root = remote.read(key)?.unwrap();
        assert!(decode_index(&root.bytes)?.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn a_finished_worker_leaves_no_staging_directory() -> CargoResult<()> {
        /// Takes its time to close.
        struct Slow(Directory);

        impl Drop for Slow {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        impl Tier for Slow {
            fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
                self.0.repository()
            }
            fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
                self.0.get(blob, into)
            }
            fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()> {
                self.0.put(blob, source)
            }
            fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
                self.0.read(key)
            }
            fn replace(
                &mut self,
                key: LookupKey,
                expected: Option<&str>,
                bytes: &[u8],
            ) -> CargoResult<Publication> {
                self.0.replace(key, expected, bytes)
            }
        }

        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("home"))?);
        let path = tmp.path().join("remote");
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&store, b"contents");
        store.update_index(key, item.clone())?;
        let tier = Box::new(Slow(Directory::new(&path)));
        let worker = Persistence::spawn(store, path.clone(), tier, PREFETCH)?;
        worker.discover(Some(Duration::from_secs(10)));
        worker.schedule(key, &item)?;
        worker.finish(Duration::from_secs(10))?;
        let mut uploads = 0;
        for entry in fs::read_dir(path.join("index"))? {
            assert_eq!(entry?.file_name().len(), 2);
            uploads += 1;
        }
        assert_eq!(uploads, 1);
        Ok(())
    }

    /// The upload of one output is still pending when the store obtains the
    /// other one.
    #[test]
    fn a_conflict_in_the_local_index_reaches_the_destination() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let first = Store::open(&tmp.path().join("first"))?;
        let second = Store::open(&tmp.path().join("second"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let outbox = Outbox::open(&second, &path, remote.repository()?.unwrap())?;
        let y = result(&second, "y", "")?;
        second.update_index(key, y.clone())?;
        let request = outbox.record(Intent::new(key, &y)?)?.unwrap();
        publish(&mut remote, &first.layout, key, result(&first, "x", "")?)?;

        let index = fetch(&mut remote, &second, key, |_, _| true)?.index;
        assert_eq!(index.candidates.len(), 1);
        Ready { key, index }.import(&second, &Consumers::default());
        assert!(second.current_index(key)?.candidates.is_empty());
        for _ in 0..2 {
            let delivery = outbox.replay(&mut remote, &second, &request)?;
            assert!(matches!(delivery, Demand::Withdraw(_)));
            let index = decode_index(&remote.read(key)?.unwrap().bytes)?;
            assert_eq!(index, second.current_index(key)?);
        }
        // The first home learns about it as well.
        let news = fetch(&mut remote, &first, key, |_, _| true)?.index;
        assert!(news.has_records());
        Ok(())
    }

    /// A home that produces y after it has shared x for the same inputs.
    struct Conflicting {
        _tmp: tempfile::TempDir,
        store: Store,
        consumer: Store,
        path: PathBuf,
        remote: Directory,
        repository: ContentHash,
        key: LookupKey,
        x: Candidate,
        y: Candidate,
    }

    impl Conflicting {
        fn new() -> CargoResult<Self> {
            let tmp = tempfile::tempdir()?;
            let store = Store::open(&tmp.path().join("home"))?;
            let path = tmp.path().join("remote");
            let mut remote = Directory::new(&path);
            let mut test = Self {
                consumer: Store::open(&tmp.path().join("consumer"))?,
                repository: remote.repository()?.unwrap(),
                remote,
                key: LookupKey::from_hash(ContentHash::of_bytes(b"key")),
                x: result(&store, "x", "")?,
                y: result(&store, "y", "")?,
                store,
                path,
                _tmp: tmp,
            };
            test.store.update_index(test.key, test.x.clone())?;
            publish(
                &mut test.remote,
                &test.store.layout,
                test.key,
                test.x.clone(),
            )?;
            assert_eq!(test.shared()?, 1);
            Ok(test)
        }

        fn open(&self) -> CargoResult<Outbox> {
            Outbox::open(&self.store, &self.path, self.repository)
        }

        /// What a build does with a result.
        fn build(&self, outbox: &Outbox, item: &Candidate) -> CargoResult<()> {
            let upload = outbox.announce(Intent::new(self.key, item)?)?;
            self.store.update_index(self.key, item.clone())?;
            outbox.submit(upload);
            Ok(())
        }

        /// The number of results that a new home finds at the destination.
        fn shared(&mut self) -> CargoResult<usize> {
            let found = fetch(&mut self.remote, &self.consumer, self.key, |_, _| true)?;
            Ok(found.index.candidates.len())
        }

        /// Deliver everything as a process that starts later.
        fn finish_later(&mut self) -> CargoResult<()> {
            let later = self.open()?;
            let mut deliveries = 0;
            while let Some(file) = later.next() {
                deliveries += 1;
                assert!(deliveries < 10, "a delivery repeats without a reason");
                let delivery = later.replay(&mut self.remote, &self.store, &file)?;
                later.acknowledge(&self.store, &file, delivery)?;
            }
            assert_eq!(pending_uploads(&self.store.layout.root)?, 0);
            Ok(())
        }
    }

    #[test]
    fn a_conflict_during_a_delivery_reaches_the_destination() -> CargoResult<()> {
        for is_peer in [false, true] {
            let mut test = Conflicting::new()?;
            // A build ended before the index listed y.
            drop(test.open()?.announce(Intent::new(test.key, &test.y)?)?);
            let retry = test.open()?;
            let file = retry.next().unwrap();
            let delivery = retry.replay(&mut test.remote, &test.store, &file)?;
            assert_eq!(test.shared()?, 1, "there is no conflict yet");
            if is_peer {
                test.build(&test.open()?, &test.y)?;
            } else {
                test.build(&retry, &test.y)?;
            }
            assert!(test.store.current_index(test.key)?.candidates.is_empty());
            retry.acknowledge(&test.store, &file, delivery)?;
            drop(retry);
            test.finish_later()?;
            assert_eq!(test.shared()?, 0, "is_peer: {is_peer}");
        }
        Ok(())
    }

    #[test]
    fn a_reported_conflict_does_not_hide_a_later_one() -> CargoResult<()> {
        let mut test = Conflicting::new()?;
        // Two results for other inputs with the same key.
        for output in ["v", "w"] {
            let other = Candidate {
                request: Some(ContentHash::of_bytes(b"other conditions")),
                ..result(&test.store, output, "")?
            };
            test.store.update_index(test.key, other)?;
        }
        drop(test.open()?.announce(Intent::new(test.key, &test.y)?)?);
        let retry = test.open()?;
        let file = retry.next().unwrap();
        let delivery = retry.replay(&mut test.remote, &test.store, &file)?;
        let root = test.remote.read(test.key)?.unwrap();
        assert!(decode_index(&root.bytes)?.has_records());
        assert_eq!(test.shared()?, 1, "only the other results conflict");
        test.build(&test.open()?, &test.y)?;
        retry.acknowledge(&test.store, &file, delivery)?;
        test.finish_later()?;
        assert_eq!(test.shared()?, 0);
        Ok(())
    }

    #[test]
    fn a_conflict_after_an_upload_reaches_the_destination() -> CargoResult<()> {
        let mut test = Conflicting::new()?;
        let outbox = test.open()?;
        test.build(&outbox, &test.x)?;
        let file = outbox.next().unwrap();
        let delivery = outbox.replay(&mut test.remote, &test.store, &file)?;
        // The index loses x and lists y instead, so x is new to it.
        test.store.edit_index(test.key, |_| Ok(Index::default()))?;
        test.store.update_index(test.key, test.y.clone())?;
        test.build(&test.open()?, &test.x)?;
        assert!(test.store.current_index(test.key)?.candidates.is_empty());
        outbox.acknowledge(&test.store, &file, delivery)?;
        test.finish_later()?;
        assert_eq!(test.shared()?, 0);
        Ok(())
    }

    #[test]
    fn collection_keeps_a_conflict_that_the_destination_does_not_know() -> CargoResult<()> {
        let test = Conflicting::new()?;
        let outbox = test.open()?;
        test.build(&outbox, &test.y)?;
        let file = outbox.path(&Intent::new(test.key, &test.y)?)?;
        let layout = test.store.layout.clone();
        let removed = crate::shared_storage::garbage(&layout, None, None)?;
        assert!(!removed.contains(&file));
        // Without the index, nothing is left to report.
        let removed = crate::shared_storage::garbage(&layout, None, Some(0))?;
        assert!(removed.contains(&layout.index_entry(test.key)) && removed.contains(&file));
        Ok(())
    }

    #[test]
    fn a_result_replaces_one_that_lost_its_manifest() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let first = Store::open(&tmp.path().join("first"))?;
        let second = Store::open(&tmp.path().join("second"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let lost = result(&first, "x", "")?;
        publish(&mut remote, &first.layout, key, lost.clone())?;
        let layout = SharedStorageLayout::new(&path);
        fs::remove_file(layout.manifest_path(lost.entry))?;
        let built = result(&second, "y", "")?;
        publish(&mut remote, &second.layout, key, built.clone())?;
        let root = remote.read(key)?.unwrap();
        assert_eq!(decode_index(&root.bytes)?.candidates, [built]);
        Ok(())
    }

    impl Outbox {
        fn announce(&self, intent: Intent) -> CargoResult<Announced> {
            self.announce_with_hint(intent, false)
        }

        /// Request the upload of a candidate that the index lists already.
        /// Returns the path if this process did not own the intent yet.
        fn record(&self, intent: Intent) -> CargoResult<Option<PathBuf>> {
            self.record_after(intent, || Ok(()))
        }

        fn record_after(
            &self,
            intent: Intent,
            update_index: impl FnOnce() -> CargoResult<()>,
        ) -> CargoResult<Option<PathBuf>> {
            let path = self.path(&intent)?;
            let is_new = !self.ready.lock().unwrap().owned.contains_key(&path);
            let upload = self.announce(intent)?;
            update_index()?;
            self.submit(upload);
            Ok(is_new.then_some(path))
        }
    }

    impl Persistence {
        fn schedule(&self, key: LookupKey, candidate: &Candidate) -> CargoResult<()> {
            self.submit(self.announce(key, candidate)?);
            Ok(())
        }
    }

    /// A candidate that a bounded index has dropped, and the delivery of its
    /// intent up to the point where the file is removed.
    struct Displaced {
        _tmp: tempfile::TempDir,
        store: Store,
        path: PathBuf,
        remote: Directory,
        repository: ContentHash,
        key: LookupKey,
        item: Candidate,
        outbox: Outbox,
        file: PathBuf,
    }

    impl Displaced {
        fn new() -> CargoResult<Self> {
            let tmp = tempfile::tempdir()?;
            let store = Store::open(&tmp.path().join("home"))?;
            let path = tmp.path().join("remote");
            let mut remote = Directory::new(&path);
            let repository = remote.repository()?.unwrap();
            let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
            let item = candidate(&store, b"contents");
            Outbox::open(&store, &path, repository)?.record(Intent::new(key, &item)?)?;
            let outbox = Outbox::open(&store, &path, repository)?;
            let file = outbox.next().unwrap();
            let delivery = outbox.replay(&mut remote, &store, &file)?;
            assert!(matches!(delivery, Demand::Nothing));
            Ok(Self {
                _tmp: tmp,
                store,
                path,
                remote,
                repository,
                key,
                item,
                outbox,
                file,
            })
        }

        /// Another build lists the candidate again and requests its upload.
        fn publish_again(&self, outbox: &Outbox) -> CargoResult<Option<PathBuf>> {
            outbox.record_after(Intent::new(self.key, &self.item)?, || {
                self.store.update_index(self.key, self.item.clone())
            })
        }

        /// Deliver everything as a process that starts later.
        fn finish_later(&mut self) -> CargoResult<()> {
            let later = Outbox::open(&self.store, &self.path, self.repository)?;
            while let Some(file) = later.next() {
                let delivery = later.replay(&mut self.remote, &self.store, &file)?;
                later.acknowledge(&self.store, &file, delivery)?;
            }
            assert!(self.remote.read(self.key)?.is_some(), "lost an upload");
            assert_eq!(later.pending.load(Ordering::Relaxed), 0);
            assert_eq!(pending_uploads(&self.store.layout.root)?, 0);
            Ok(())
        }
    }

    #[test]
    fn an_older_client_cannot_cancel_a_scheduled_upload() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        let build = Outbox::open(&test.store, &test.path, test.repository)?;
        // The build owns the intent since its start and schedules it again.
        assert!(test.publish_again(&build)?.is_none());
        // An older client removes the file without the lock.
        fs::remove_file(&test.file)?;
        let file = build.next().unwrap();
        let delivery = build.replay(&mut test.remote, &test.store, &file)?;
        assert!(matches!(delivery, Demand::List(_)));
        assert!(test.remote.read(test.key)?.is_some());
        Ok(())
    }

    /// Every process can end at any time without losing the upload.
    #[test]
    fn an_intent_that_is_needed_again_keeps_its_file() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        let build = Outbox::open(&test.store, &test.path, test.repository)?;
        test.publish_again(&build)?;
        drop(build);
        (test.outbox).acknowledge(&test.store, &test.file, Demand::Nothing)?;
        assert_eq!(pending_uploads(&test.store.layout.root)?, 1);
        assert_eq!(test.outbox.pending.load(Ordering::Relaxed), 1);
        assert_eq!(test.outbox.next().as_ref(), Some(&test.file));
        test.finish_later()
    }

    #[test]
    fn a_build_can_end_between_the_intent_and_the_index() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        let build = Outbox::open(&test.store, &test.path, test.repository)?;
        let intent = Intent::new(test.key, &test.item)?;
        // Nothing is lost if no index lists the candidate.
        drop(build.announce(intent)?);
        (test.outbox).acknowledge(&test.store, &test.file, Demand::Nothing)?;
        assert_eq!(pending_uploads(&test.store.layout.root)?, 0);
        // If one lists it, the intent is already there.
        let upload = build.announce(intent)?;
        test.store.update_index(test.key, test.item.clone())?;
        drop(upload);
        (test.outbox).acknowledge(&test.store, &test.file, Demand::Nothing)?;
        test.finish_later()
    }

    #[test]
    fn a_suspended_process_does_not_stop_a_build() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        (test.outbox).acknowledge(&test.store, &test.file, Demand::Nothing)?;
        let build = Outbox::open(&test.store, &test.path, test.repository)?;
        *build.patience.lock().unwrap() = Duration::from_millis(20);
        let suspended = locking::try_lock_exclusive(&build.lock_path())?.unwrap();
        let file = test.publish_again(&build)?.unwrap();
        assert!(build.patience.lock().unwrap().is_zero());
        assert_eq!(build.next().as_ref(), Some(&file));
        // It continues and removes the intent that it found to be obsolete.
        fs::remove_file(&file)?;
        drop(suspended);
        let delivery = build.replay(&mut test.remote, &test.store, &file)?;
        assert!(matches!(delivery, Demand::List(_)));
        build.acknowledge(&test.store, &file, delivery)?;
        assert_eq!(build.pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn scheduling_during_a_delivery_repeats_it() -> CargoResult<()> {
        let test = Displaced::new()?;
        let (outbox, store) = (&test.outbox, &test.store);
        assert!(test.publish_again(outbox)?.is_none());
        outbox.acknowledge(store, &test.file, Demand::Nothing)?;
        assert_eq!(outbox.next().as_ref(), Some(&test.file));
        // After the removal it is a new request.
        store.edit_index(test.key, |_| Ok(Index::default()))?;
        outbox.acknowledge(store, &test.file, Demand::Nothing)?;
        assert_eq!(outbox.pending.load(Ordering::Relaxed), 0);
        assert_eq!(test.publish_again(outbox)?.as_ref(), Some(&test.file));
        Ok(())
    }

    /// Without the lock, an acknowledgement can run while a build is between the
    /// intent and the index.
    #[test]
    fn an_acknowledgement_leaves_an_open_announcement_alone() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        *test.outbox.patience.lock().unwrap() = Duration::ZERO;
        let peer = locking::try_lock_exclusive(&test.outbox.lock_path())?.unwrap();
        let upload = test.outbox.announce(Intent::new(test.key, &test.item)?)?;
        drop(peer);
        (test.outbox).acknowledge(&test.store, &test.file, Demand::Nothing)?;
        assert_eq!(pending_uploads(&test.store.layout.root)?, 1);
        assert_eq!(test.outbox.pending.load(Ordering::Relaxed), 1);
        test.store.update_index(test.key, test.item.clone())?;
        test.outbox.submit(upload);
        assert_eq!(test.outbox.next().as_ref(), Some(&test.file));
        test.finish_later()
    }

    /// The index can change again until the second build submits the request.
    #[test]
    fn a_request_stays_if_a_build_repeats_it_during_an_upload() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        test.publish_again(&test.outbox)?;
        let file = test.outbox.next().unwrap();
        let delivery = (test.outbox).replay(&mut test.remote, &test.store, &file)?;
        assert!(matches!(delivery, Demand::List(_)));
        assert!(test.publish_again(&test.outbox)?.is_none());
        test.outbox.acknowledge(&test.store, &file, delivery)?;
        assert_eq!(test.outbox.pending.load(Ordering::Relaxed), 1);
        assert_eq!(pending_uploads(&test.store.layout.root)?, 1);
        assert_eq!(test.outbox.next().as_ref(), Some(&file));
        test.finish_later()
    }

    #[test]
    fn an_upload_does_not_need_its_file() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        (test.outbox).acknowledge(&test.store, &test.file, Demand::Nothing)?;
        // Nothing can be written there, as on a full disk.
        fs::remove_dir_all(&test.outbox.dir)?;
        test.publish_again(&test.outbox)?;
        let delivery = (test.outbox).replay(&mut test.remote, &test.store, &test.file)?;
        assert!(matches!(delivery, Demand::List(_)));
        assert!(test.remote.read(test.key)?.is_some());
        Ok(())
    }

    #[test]
    fn a_truncated_intent_is_replaced() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        fs::write(&test.file, b"")?;
        let build = Outbox::open(&test.store, &test.path, test.repository)?;
        // A process that has read the truncated file does not remove the new one.
        assert_eq!(build.next().as_ref(), Some(&test.file));
        assert!(build.intent(&test.file)?.is_none());
        test.publish_again(&test.outbox)?;
        assert_eq!(pending_uploads(&test.store.layout.root)?, 1);
        build.acknowledge(&test.store, &test.file, Demand::Nothing)?;
        assert_eq!(pending_uploads(&test.store.layout.root)?, 1);
        test.finish_later()
    }

    #[test]
    fn repeated_builds_do_not_fill_the_outbox() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        for _ in 0..5 {
            let build = Outbox::open(&test.store, &test.path, test.repository)?;
            test.publish_again(&build)?;
        }
        assert_eq!(pending_uploads(&test.store.layout.root)?, 1);
        test.finish_later()
    }

    #[test]
    fn an_upload_without_its_files_is_not_repeated() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        test.publish_again(&test.outbox)?;
        assert_eq!(test.outbox.next().as_ref(), Some(&test.file));
        fs::remove_file(test.store.layout.manifest_path(test.item.entry))?;
        let (outbox, store) = (&test.outbox, &test.store);
        let delivery = outbox.replay(&mut test.remote, store, &test.file)?;
        assert!(matches!(delivery, Demand::Nothing));
        outbox.acknowledge(store, &test.file, delivery)?;
        assert!(outbox.next().is_none());
        assert_eq!(outbox.pending.load(Ordering::Relaxed), 0);
        assert_eq!(pending_uploads(&store.layout.root)?, 0);
        Ok(())
    }

    /// A process discards an intent while another one schedules it again and
    /// ends. The order in which they proceed is different in each round.
    #[test]
    fn racing_processes_do_not_lose_an_upload() -> CargoResult<()> {
        let mut test = Displaced::new()?;
        (test.outbox).acknowledge(&test.store, &test.file, Demand::Nothing)?;
        for round in 0..100 {
            (test.store).edit_index(test.key, |_| Ok(Index::default()))?;
            fs::remove_dir_all(&test.path)?;
            test.remote = Directory::new(&test.path);
            test.repository = test.remote.repository()?.unwrap();
            let intent = Intent::new(test.key, &test.item)?;
            let discarding = Outbox::open(&test.store, &test.path, test.repository)?;
            discarding.record(intent)?;
            let file = discarding.next().unwrap();
            let building = Outbox::open(&test.store, &test.path, test.repository)?;
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| -> CargoResult<()> {
                let discard = scope.spawn(|| -> CargoResult<()> {
                    barrier.wait();
                    std::thread::sleep(Duration::from_micros(round * 5));
                    discarding.acknowledge(&test.store, &file, Demand::Nothing)
                });
                barrier.wait();
                test.publish_again(&building)?;
                discard.join().unwrap()
            })?;
            drop((discarding, building));
            test.finish_later()?;
        }
        Ok(())
    }
}
