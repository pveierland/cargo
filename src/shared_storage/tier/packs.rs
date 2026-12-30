//! Small-object transport for virtual snapshots. Keep the local manifest,
//! object names and index unchanged. A separate, versioned provider root
//! references a normal manifest whose files are the original manifest (as
//! an object), concatenated batches and individual large objects. Thus every
//! published root describes its entire closure. Providers may still evict
//! individual objects. Existing loose roots remain usable by older readers.
//!
//! The snapshot ID commits to all names, sizes and object digests. Derive the
//! batch order and offsets from those bytes on both sides. The provider can
//! supply a batch digest but cannot choose members, offsets or output paths.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};

use super::{
    Blob, Candidate, ContentHash, Fetch, Index, LookupKey, MAX_MANIFEST, Payload,
    SharedStorageLayout, Tier, decode_index, decode_manifest, edit_index, install, read_manifest,
};
use crate::CargoResult;
use crate::shared_storage::read_limited;
use crate::shared_storage::snapshot::Manifest;
use crate::shared_storage::store::{StoredFile, encode_manifest};

const SCHEMA: &str = "cargo.virtual-snapshot-packs.v1";
// Part of v1. Cap both the transfer and the work a single miss can trigger.
const SMALL: u64 = 128 << 10;
pub(super) const MAX_BYTES: u64 = 2 << 20;
pub(super) const MAX_MEMBERS: usize = 256;
const MIN_SMALL: usize = 8;

fn key(id: ContentHash) -> LookupKey {
    let mut hasher = blake3::Hasher::new_derive_key(SCHEMA);
    hasher.update(id.to_hex().as_str().as_bytes());
    LookupKey::from_hash(hasher.finalize().into())
}

fn index(id: ContentHash, entry: ContentHash) -> Index {
    Index::new(vec![Candidate {
        request: Some(id),
        ..Candidate::unconditional(entry)
    }])
}

fn file(hash: ContentHash) -> StoredFile {
    StoredFile { hash, mode: None }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema: String,
    files: BTreeMap<String, StoredFile>,
}

#[derive(Default)]
struct Batch {
    members: Vec<(ContentHash, u64)>,
    size: u64,
}

/// Batch distinct objects in first pathname order. Large objects keep their
/// ordinary digest and can be streamed without buffering the entire object.
fn plan(manifest: &Manifest) -> Vec<Batch> {
    let mut seen = BTreeSet::new();
    let mut batches = Vec::new();
    let mut next = Batch::default();
    for item in manifest.files.values() {
        let hash = item.hash;
        if !seen.insert(hash) {
            continue;
        }
        let size = manifest.sizes[&hash];
        if size > SMALL {
            batches.push(Batch {
                members: vec![(hash, size)],
                size,
            });
            continue;
        }
        if next.members.len() == MAX_MEMBERS || next.size + size > MAX_BYTES {
            batches.push(std::mem::take(&mut next));
        }
        next.members.push((hash, size));
        next.size += size;
    }
    if !next.members.is_empty() {
        batches.push(next);
    }
    batches
}

fn put_batch(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    batch: &Batch,
) -> CargoResult<ContentHash> {
    if let [(hash, size)] = batch.members.as_slice() {
        let blob = Blob::Object(*hash);
        let source = blob.path(local);
        ensure!(
            source.symlink_metadata()?.len() == *size,
            "invalid virtual snapshot object size"
        );
        tier.put_object(*hash, &source)?;
        return Ok(*hash);
    }
    let mut bytes = Vec::with_capacity(batch.size as usize);
    for &(hash, size) in &batch.members {
        tier.check_read()?;
        let member = read_limited(&local.object_path(hash), size)?;
        ensure!(
            member.len() as u64 == size && ContentHash::of_bytes(&member) == hash,
            "invalid virtual snapshot object {hash}"
        );
        bytes.extend_from_slice(&member);
    }
    let hash = ContentHash::of_bytes(&bytes);
    tier.put(Blob::Object(hash), Payload::Bytes(&bytes))?;
    Ok(hash)
}

/// Never leave an ordinary provider root pointing to unuploaded objects.
/// Re-upload all immutable dependencies before accepting an existing root,
/// since the provider may have evicted only part of an earlier publication.
pub(super) fn publish(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    id: ContentHash,
) -> CargoResult<bool> {
    let bytes = read_manifest(&local.manifest_path(id), id)?;
    let manifest: Manifest = decode_manifest(&bytes)?;
    ensure!(
        manifest.id()? == id,
        "noncanonical virtual snapshot manifest"
    );
    manifest.validate()?;
    let batches = plan(&manifest);
    let packed: usize = batches
        .iter()
        .filter(|b| b.members.len() > 1)
        .map(|b| b.members.len())
        .sum();
    if packed < MIN_SMALL {
        return Ok(false);
    }
    let mut catalog = Catalog {
        schema: SCHEMA.to_owned(),
        files: BTreeMap::from([("snapshot".into(), file(id))]),
    };
    tier.put(Blob::Object(id), Payload::Path(&local.manifest_path(id)))?;
    for (i, batch) in batches.iter().enumerate() {
        let hash = put_batch(tier, local, batch)?;
        catalog.files.insert(i.to_string(), file(hash));
    }
    let bytes = encode_manifest(&catalog)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "oversized snapshot catalog"
    );
    let entry = ContentHash::of_bytes(&bytes);
    tier.put(Blob::Manifest(entry), Payload::Bytes(&bytes))?;
    let desired = index(id, entry);
    edit_index(tier, key(id), |_, current| {
        ensure!(
            current == Index::default() || current == desired,
            "conflicting virtual snapshot pack index"
        );
        Ok((current != desired).then(|| desired.clone()))
    })?;
    tracing::debug!(%id, batches = batches.len(), packed, "published virtual snapshot packs");
    Ok(true)
}

fn get_bytes(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    blob: Blob,
    limit: u64,
) -> CargoResult<Option<Vec<u8>>> {
    let Some(bytes) = tier.get_bytes(blob, limit, &local.staging)? else {
        return Ok(None);
    };
    ensure!(
        bytes.len() as u64 <= limit && ContentHash::of_bytes(&bytes) == blob.hash(),
        "invalid virtual snapshot transport object {}",
        blob.hash()
    );
    Ok(Some(bytes))
}

pub(super) struct Reader {
    tier: Box<dyn Tier>,
    id: ContentHash,
    catalog: Option<Catalog>,
}

impl Reader {
    pub(super) fn open(
        mut tier: Box<dyn Tier>,
        local: &SharedStorageLayout,
        ordinary: LookupKey,
        expected: &Index,
    ) -> CargoResult<Self> {
        let [candidate] = expected.candidates.as_slice() else {
            anyhow::bail!("invalid virtual snapshot request");
        };
        let id = candidate.entry;
        let mut catalog = None;
        if let Some(root) = tier.read(key(id))? {
            let found = decode_index(&root.bytes)?;
            let entry = found
                .candidates
                .first()
                .context("empty virtual snapshot pack index")?
                .entry;
            ensure!(
                found == index(id, entry),
                "unexpected virtual snapshot pack index"
            );
            if let Some(bytes) = get_bytes(&mut *tier, local, Blob::Manifest(entry), MAX_MANIFEST)?
            {
                let decoded: Catalog = decode_manifest(&bytes)?;
                ensure!(
                    decoded.schema == SCHEMA
                        && decoded.files.get("snapshot") == Some(&file(id))
                        && encode_manifest(&decoded)? == bytes,
                    "invalid virtual snapshot catalog"
                );
                catalog = Some(decoded);
            }
        }
        if catalog.is_none() {
            let root = tier
                .read(ordinary)?
                .context("virtual snapshot missing from provider")?;
            ensure!(
                decode_index(&root.bytes)? == *expected,
                "unexpected virtual snapshot index"
            );
        }
        Ok(Self { tier, id, catalog })
    }

    pub(super) fn manifest(&mut self, local: &SharedStorageLayout) -> CargoResult<()> {
        let id = self.id;
        let blob = Blob::Manifest(id);
        if self.catalog.is_some()
            && let Some(bytes) = get_bytes(&mut *self.tier, local, Blob::Object(id), MAX_MANIFEST)?
        {
            install_bytes(local, blob, &bytes)?;
            return Ok(());
        }
        // A loose manifest may survive eviction of its packed copy.
        ensure!(
            install(blob, &blob.path(local), |out| self.tier.get(blob, out))? == Fetch::Present,
            "virtual snapshot is missing member {id}"
        );
        Ok(())
    }

    /// The caller has validated the complete manifest and the selection.
    /// Derive all offsets from the former, independent of local hits.
    pub(super) fn fetch(
        &mut self,
        local: &SharedStorageLayout,
        manifest: &Manifest,
        missing: &BTreeSet<ContentHash>,
    ) -> CargoResult<crate::shared_storage::analysis::SnapshotWork> {
        let requests = match &self.catalog {
            Some(catalog) => catalog.requests(manifest, missing)?,
            None => missing
                .iter()
                .map(|&hash| Request::Loose(hash, manifest.sizes[&hash]))
                .collect(),
        };
        let started = std::time::Instant::now();
        let stats = transfer(&mut *self.tier, local, &requests)?;
        tracing::debug!(
            id = %self.id,
            missing = missing.len(),
            batches = stats.batches,
            requests = stats.requests,
            received = stats.received,
            copied = stats.copied,
            written = stats.written,
            unused = stats.received - stats.written,
            elapsed_us = started.elapsed().as_micros() as u64,
            "fetched virtual snapshot objects"
        );
        Ok(crate::shared_storage::analysis::SnapshotWork {
            provider_requests: stats.requests as u64,
            provider_batches: stats.batches as u64,
            provider_us: started.elapsed().as_micros() as u64,
            received_bytes: stats.received,
            staged_bytes: stats.copied,
            useful_bytes: stats.written,
            ..Default::default()
        })
    }
}

/// The selected digest, size and position in the original pack all
/// come from the authenticated snapshot. Never use a provider's index.
#[derive(Serialize, Clone, Copy)]
pub(super) struct Member {
    pub hash: ContentHash,
    pub size: u64,
    pub offset: usize,
}

enum Request {
    Loose(ContentHash, u64),
    Packed {
        hash: ContentHash,
        size: u64,
        members: Vec<Member>,
        ranges: Vec<Range<usize>>,
    },
}

impl Catalog {
    fn requests(
        &self,
        manifest: &Manifest,
        missing: &BTreeSet<ContentHash>,
    ) -> CargoResult<Vec<Request>> {
        let batches = plan(manifest);
        ensure!(
            batches.len() + 1 == self.files.len(),
            "invalid virtual snapshot batch count"
        );
        let mut requests = Vec::new();
        for (i, batch) in batches.into_iter().enumerate() {
            let item = self
                .files
                .get(&i.to_string())
                .context("missing virtual snapshot batch")?;
            ensure!(item.mode.is_none(), "invalid virtual snapshot batch mode");
            if let [(hash, size)] = batch.members.as_slice() {
                ensure!(*hash == item.hash, "invalid virtual snapshot batch digest");
                if missing.contains(hash) {
                    requests.push(Request::Loose(*hash, *size));
                }
                continue;
            }
            let mut offset = 0;
            let mut ranges: Vec<Range<usize>> = Vec::new();
            let mut members = Vec::new();
            for (hash, size) in batch.members {
                let start = offset;
                offset += size as usize;
                if !missing.contains(&hash) {
                    continue;
                }
                members.push(Member {
                    hash,
                    size,
                    offset: start,
                });
                if let Some(last) = ranges.last_mut()
                    && last.end == start
                {
                    last.end = offset;
                } else {
                    ranges.push(start..offset);
                }
            }
            if !members.is_empty() {
                requests.push(Request::Packed {
                    hash: item.hash,
                    size: batch.size,
                    members,
                    ranges,
                });
            }
        }
        Ok(requests)
    }
}

/// The provider may have staged more bytes than the consumer copied.
pub(super) struct Ranges {
    pub bytes: Vec<u8>,
    pub received: u64,
}

pub(super) fn read_ranges(
    file: &std::fs::File,
    size: u64,
    ranges: &[Range<usize>],
    received: u64,
) -> CargoResult<Ranges> {
    use std::os::unix::fs::FileExt as _;
    ensure!(
        size <= MAX_BYTES && file.metadata()?.len() == size,
        "invalid virtual snapshot pack size"
    );
    let mut bytes = Vec::new();
    for range in ranges {
        let start = bytes.len();
        ensure!(
            range.end as u64 <= size && start + range.len() <= size as usize,
            "invalid virtual snapshot range"
        );
        bytes.resize(start + range.len(), 0);
        file.read_exact_at(&mut bytes[start..], range.start as u64)?;
    }
    Ok(Ranges { bytes, received })
}

#[derive(Default)]
struct Stats {
    batches: usize,
    requests: usize,
    received: u64,
    copied: u64,
    written: u64,
}

/// Claim a request only after finishing the last installation. Each of
/// the two sessions has at most one pack or bounded stream in flight.
/// An error stops new work. Join both workers before releasing the store.
fn transfer(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    requests: &[Request],
) -> CargoResult<Stats> {
    let next = AtomicUsize::new(0);
    let cancelled = AtomicBool::new(false);
    let run = |tier: &mut dyn Tier| -> CargoResult<Stats> {
        let mut stats = Stats::default();
        while !cancelled.load(Ordering::Relaxed) {
            let Some(request) = requests.get(next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            if let Err(err) = request.fetch(tier, local, &cancelled, &mut stats) {
                cancelled.store(true, Ordering::Relaxed);
                return Err(err);
            }
        }
        Ok(stats)
    };
    std::thread::scope(|scope| {
        let worker = (requests.len() > 1)
            .then(|| tier.fork())
            .flatten()
            .and_then(|open| {
                let run = &run;
                std::thread::Builder::new()
                    .name("cargo-snapshot-reader".into())
                    .spawn_scoped(scope, move || run(open().as_mut()))
                    .ok()
            });
        let mut stats = run(tier)?;
        if let Some(worker) = worker {
            let other = worker
                .join()
                .map_err(|_| anyhow::anyhow!("snapshot reader panicked"))??;
            stats.batches += other.batches;
            stats.requests += other.requests;
            stats.received += other.received;
            stats.copied += other.copied;
            stats.written += other.written;
        }
        Ok(stats)
    })
}

impl Request {
    fn fetch(
        &self,
        tier: &mut dyn Tier,
        local: &SharedStorageLayout,
        cancelled: &AtomicBool,
        stats: &mut Stats,
    ) -> CargoResult<()> {
        tier.check_read()?;
        let (hash, size, members, ranges) = match self {
            Self::Loose(hash, size) => return loose(tier, local, *hash, *size, stats),
            Self::Packed {
                hash,
                size,
                members,
                ranges,
            } => (hash, size, members, ranges),
        };
        let blob = Blob::Object(*hash);
        stats.requests += 1;
        stats.batches += 1;
        let full =
            matches!(ranges.as_slice(), [range] if range.start == 0 && range.end == *size as usize);
        let data = if let Some(selected) = tier.selected_pack(*hash, *size, members, cancelled)? {
            ensure!(
                !full || ContentHash::of_bytes(&selected.bytes) == *hash,
                "invalid sealed snapshot pack"
            );
            Some(selected)
        } else if full {
            get_bytes(tier, local, blob, *size)?.map(|bytes| Ranges {
                bytes,
                received: *size,
            })
        } else {
            tier.get_ranges(blob, *size, ranges, &local.staging)?
        };
        let Some(data) = data else {
            // An evicted batch may still have loose copies. Only probe
            // selected misses and never retry the same pack per member.
            for &Member { hash, size, .. } in members {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                tier.check_read()?;
                loose(tier, local, hash, size, stats)?;
            }
            return Ok(());
        };
        stats.received += data.received;
        stats.copied += data.bytes.len() as u64;
        let mut bytes = data.bytes.as_slice();
        for &Member { hash, size, .. } in members {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            let (member, rest) = bytes
                .split_at_checked(size as usize)
                .context("invalid virtual snapshot pack size")?;
            // The catalog is outside the snapshot identity. Authenticate
            // every selected slice against the original manifest.
            ensure!(
                ContentHash::of_bytes(member) == hash,
                "invalid virtual snapshot member {hash}"
            );
            if install_bytes(local, Blob::Object(hash), member)? {
                stats.written += size;
            }
            bytes = rest;
        }
        ensure!(bytes.is_empty(), "invalid virtual snapshot pack size");
        Ok(())
    }
}

fn loose(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    hash: ContentHash,
    size: u64,
    stats: &mut Stats,
) -> CargoResult<()> {
    let blob = Blob::Object(hash);
    let result = install(blob, &blob.path(local), |out| {
        stats.requests += 1;
        let result = tier.get(blob, out)?;
        if result != Fetch::Missing {
            ensure!(
                out.metadata()?.len() == size,
                "invalid virtual snapshot object size"
            );
            stats.received += size;
            stats.copied += size;
            stats.written += size;
        }
        Ok(result)
    })?;
    ensure!(
        result == Fetch::Present,
        "virtual snapshot is missing member {hash}"
    );
    Ok(())
}

fn install_bytes(local: &SharedStorageLayout, blob: Blob, bytes: &[u8]) -> CargoResult<bool> {
    let mut written = false;
    install(blob, &blob.path(local), |out| {
        out.write_all(bytes)?;
        written = true;
        Ok(Fetch::Verified(bytes.len() as u64))
    })?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use cargo_util_terminal::Shell;

    use super::*;
    use crate::GlobalContext;
    use crate::shared_storage::snapshot;
    use crate::shared_storage::tier::Publication;
    use crate::shared_storage::tier::directory::Directory;

    fn context(home: &Path, provider: &Path) -> CargoResult<GlobalContext> {
        fs::create_dir_all(home)?;
        let mut gctx = GlobalContext::new(Shell::new(), home.to_owned(), home.to_owned());
        gctx.set_search_stop_path(home);
        gctx.nightly_features_allowed = true;
        gctx.set_env(
            [(
                "CARGO_STORAGE_DIR".into(),
                provider.to_str().unwrap().to_owned(),
            )]
            .into_iter()
            .collect(),
        );
        gctx.configure(
            0,
            true,
            None,
            false,
            false,
            false,
            &None,
            &["virtual-paths".into()],
            &[],
        )?;
        Ok(gctx)
    }

    fn catalog(remote: &SharedStorageLayout, id: ContentHash) -> CargoResult<Catalog> {
        let root = decode_index(&fs::read(remote.index_entry(key(id)))?)?;
        let entry = root.candidates[0].entry;
        assert_eq!(root, index(id, entry));
        let catalog: Catalog =
            decode_manifest(&read_manifest(&remote.manifest_path(entry), entry)?)?;
        // The generic manifest reader used to follow object references sees
        // exactly the dependencies of the provider-side representation.
        let members = super::super::members(remote, entry)?;
        assert_eq!(
            members,
            catalog
                .files
                .values()
                .map(|item| item.hash)
                .collect::<BTreeSet<_>>()
        );
        Ok(catalog)
    }

    #[test]
    fn selected_ranges_coalesce_without_installing_other_members() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let provider = root.join("remote");
        let producer = context(&root.join("producer"), &provider)?;
        let src = root.join("src");
        fs::create_dir(&src)?;
        let data = b"abcdefgh";
        for (i, byte) in data.iter().enumerate() {
            fs::write(src.join(i.to_string()), [*byte])?;
        }
        let id = snapshot::capture(&producer, &src, &[], true)?;
        let hash = ContentHash::from_hex(&id)?;
        let remote = SharedStorageLayout::new(&provider.join("cargo/v1"));
        let catalog = catalog(&remote, hash)?;
        let pack = remote.object_path(catalog.files["0"].hash);
        assert_eq!(fs::read(&pack)?, data);
        let manifest: Manifest = decode_manifest(&fs::read(remote.object_path(hash))?)?;
        let missing = [b"b", b"c", b"f"]
            .map(|bytes| ContentHash::of_bytes(bytes))
            .into_iter()
            .collect();
        let requests = catalog.requests(&manifest, &missing)?;
        let [Request::Packed { ranges, .. }] = requests.as_slice() else {
            panic!("expected one pack")
        };
        assert_eq!(ranges, &[1..3, 5..6]);
        let consumer = context(&root.join("consumer"), &provider)?;
        let local = &consumer.shared_store().unwrap().layout;
        let mut tier = Directory::new(&remote.root);
        let stats = transfer(&mut tier, local, &requests)?;
        assert_eq!(
            (stats.requests, stats.batches, stats.received, stats.written),
            (1, 1, 3, 3)
        );
        for byte in data {
            let hash = ContentHash::of_bytes(&[*byte]);
            assert_eq!(local.object_path(hash).exists(), missing.contains(&hash));
        }

        // A malicious replacement of the selected slice has the right
        // length but cannot pass the independently authenticated digest.
        fs::write(&pack, b"abcdXfgh")?;
        let dst = root.join("dst");
        let err = snapshot::materialize_subtree(&consumer, &id, &dst, Path::new("4")).unwrap_err();
        assert!(format!("{err:#}").contains("invalid virtual snapshot member"));
        assert!(!dst.exists());
        assert!(!local.object_path(ContentHash::of_bytes(b"e")).exists());
        assert!(!local.index_entry(LookupKey::from_hash(hash)).exists());
        Ok(())
    }

    #[test]
    fn parallel_reads_stop_claiming_work_on_failure() -> CargoResult<()> {
        use std::fs::File;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        struct Reader {
            calls: Arc<AtomicUsize>,
            notify: mpsc::Sender<()>,
            wait: Arc<Mutex<mpsc::Receiver<()>>>,
        }
        impl Tier for Reader {
            fn fork(&self) -> Option<super::super::OpenTier> {
                let reader = Self {
                    calls: self.calls.clone(),
                    notify: self.notify.clone(),
                    wait: self.wait.clone(),
                };
                Some(Box::new(move || Box::new(reader)))
            }
            fn get(&mut self, _: Blob, _: &mut File) -> CargoResult<Fetch> {
                if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.wait
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))?;
                } else {
                    self.notify.send(())?;
                }
                anyhow::bail!("service interrupted")
            }
            fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
                unreachable!()
            }
            fn put(&mut self, _: Blob, _: Payload<'_>) -> CargoResult<()> {
                unreachable!()
            }
            fn read(&mut self, _: LookupKey) -> CargoResult<Option<super::super::Root>> {
                unreachable!()
            }
            fn replace(
                &mut self,
                _: LookupKey,
                _: Option<&str>,
                _: &[u8],
            ) -> CargoResult<Publication> {
                unreachable!()
            }
        }
        let tmp = tempfile::tempdir()?;
        let (notify, wait) = mpsc::channel();
        let mut reader = Reader {
            calls: Arc::default(),
            notify,
            wait: Arc::new(Mutex::new(wait)),
        };
        let requests = (0..10)
            .map(|n| Request::Loose(ContentHash::of_bytes(&[n]), 1))
            .collect::<Vec<_>>();
        let local = SharedStorageLayout::new(tmp.path());
        let error = transfer(&mut reader, &local, &requests).err().unwrap();
        assert_eq!(error.to_string(), "service interrupted");
        assert_eq!(reader.calls.load(Ordering::Relaxed), 2);
        assert!(
            fs::read_dir(&local.objects)?
                .all(|e| fs::read_dir(e.unwrap().path()).unwrap().next().is_none())
        );
        Ok(())
    }

    #[test]
    fn an_older_root_survives_and_can_supply_evicted_packs() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let provider = root.join("remote");
        let producer = context(&root.join("producer"), &provider)?;
        let src = root.join("src");
        fs::create_dir(&src)?;
        for i in 0..MIN_SMALL {
            fs::write(src.join(i.to_string()), i.to_le_bytes())?;
        }
        let id = snapshot::capture(&producer, &src, &[], false)?;
        let hash = ContentHash::from_hex(&id)?;
        let remote = SharedStorageLayout::new(&provider.join("cargo/v1"));
        let mut tier = Directory::new(&remote.root);
        let local = &producer.shared_store().unwrap().layout;
        let ordinary = LookupKey::from_hash(hash);
        for item in super::super::members(local, hash)? {
            tier.put(Blob::Object(item), Payload::Path(&local.object_path(item)))?;
        }
        tier.put(
            Blob::Manifest(hash),
            Payload::Path(&local.manifest_path(hash)),
        )?;
        let old = fs::read(local.index_entry(ordinary))?;
        assert_eq!(tier.replace(ordinary, None, &old)?, Publication::Committed);
        assert_eq!(snapshot::capture(&producer, &src, &[], true)?, id);
        assert_eq!(fs::read(remote.index_entry(ordinary))?, old);
        let catalog = catalog(&remote, hash)?;
        for item in catalog.files.values() {
            fs::remove_file(remote.object_path(item.hash))?;
        }
        let consumer = context(&root.join("consumer"), &provider)?;
        let dst = root.join("dst");
        snapshot::materialize(&consumer, &id, &dst)?;
        assert_eq!(snapshot::capture(&consumer, &dst, &[], false)?, id);
        Ok(())
    }

    #[test]
    fn partial_hits_skip_whole_batches_and_republication_repairs_eviction() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let provider = root.join("remote");
        let remote = SharedStorageLayout::new(&provider.join("cargo/v1"));
        let producer = context(&root.join("producer"), &provider)?;
        let warm = context(&root.join("warm"), &provider)?;
        let src = root.join("src");
        fs::create_dir(&src)?;
        // Enough full-sized members to exercise the byte bound. Seed all
        // but one of the objects in the second batch too.
        let count = (MAX_BYTES / SMALL) as usize;
        for i in 0..count + 2 {
            fs::write(
                src.join(format!("file{i:03}")),
                vec![i as u8; SMALL as usize],
            )?;
            if i == count {
                snapshot::capture(&warm, &src, &[], false)?;
            }
        }
        fs::copy(src.join("file000"), src.join("same"))?;
        let large = vec![42; SMALL as usize + 1];
        fs::write(src.join("0large"), &large)?;
        let id = snapshot::capture(&producer, &src, &[], true)?;
        let hash = ContentHash::from_hex(&id)?;
        let catalog = catalog(&remote, hash)?;
        assert_eq!(catalog.files.len(), 4);
        assert_eq!(catalog.files["snapshot"].hash, hash);
        assert_eq!(catalog.files["0"].hash, ContentHash::of_bytes(&large));
        let pack = remote.object_path(catalog.files["1"].hash);
        assert_eq!(pack.metadata()?.len(), MAX_BYTES);
        assert!(!remote.index_entry(LookupKey::from_hash(hash)).exists());
        assert!(
            !remote
                .object_path(ContentHash::of_bytes(&vec![0; SMALL as usize]))
                .exists()
        );
        fs::remove_file(&pack)?;

        let dst = root.join("dst");
        snapshot::materialize(&warm, &id, &dst)?;
        assert_eq!(snapshot::capture(&warm, &dst, &[], false)?, id);
        let local = &warm.shared_store().unwrap().layout;
        assert!(!local.object_path(catalog.files["1"].hash).exists());
        assert!(!local.object_path(catalog.files["2"].hash).exists());
        assert!(local.index_entry(LookupKey::from_hash(hash)).exists());

        let cold = context(&root.join("cold"), &provider)?;
        let dst = root.join("restored");
        assert!(snapshot::materialize(&cold, &id, &dst).is_err());
        assert!(!dst.exists());
        assert_eq!(snapshot::capture(&producer, &src, &[], true)?, id);
        assert!(pack.is_file());
        fs::rename(src, root.join("removed"))?;
        snapshot::materialize(&cold, &id, &dst)?;
        assert_eq!(snapshot::capture(&cold, &dst, &[], false)?, id);
        Ok(())
    }

    #[test]
    fn provider_cannot_redefine_members_even_with_a_self_consistent_pack() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let provider = root.join("remote");
        let producer = context(&root.join("producer"), &provider)?;
        let src = root.join("src");
        fs::create_dir(&src)?;
        for i in 0..MAX_MEMBERS + 2 {
            fs::write(src.join(format!("{i:04}")), i.to_le_bytes())?;
        }
        let id = snapshot::capture(&producer, &src, &[], true)?;
        let hash = ContentHash::from_hex(&id)?;
        let remote = SharedStorageLayout::new(&provider.join("cargo/v1"));
        let mut catalog = catalog(&remote, hash)?;
        assert_eq!(catalog.files.len(), 3);
        let first = remote.object_path(catalog.files["0"].hash);
        let mut bad = fs::read(&first)?;
        assert_eq!(bad.len(), MAX_MEMBERS * size_of::<usize>());
        bad[0] ^= 1;
        let wrong = ContentHash::of_bytes(&bad);
        let mut tier = Directory::new(&remote.root);
        tier.put(Blob::Object(wrong), Payload::Bytes(&bad))?;
        catalog.files.insert("0".into(), file(wrong));
        let bytes = encode_manifest(&catalog)?;
        let entry = ContentHash::of_bytes(&bytes);
        tier.put(Blob::Manifest(entry), Payload::Bytes(&bytes))?;
        fs::write(
            remote.index_entry(key(hash)),
            serde_json::to_vec(&index(hash, entry))?,
        )?;
        let consumer = context(&root.join("consumer"), &provider)?;
        let dst = root.join("dst");
        let err = snapshot::materialize(&consumer, &id, &dst).unwrap_err();
        assert!(format!("{err:#}").contains("invalid virtual snapshot member"));
        assert!(!dst.exists());
        let local = &consumer.shared_store().unwrap().layout;
        assert!(
            !local
                .object_path(ContentHash::of_bytes(&0usize.to_le_bytes()))
                .exists()
        );
        assert!(!local.index_entry(LookupKey::from_hash(hash)).exists());
        Ok(())
    }
}
