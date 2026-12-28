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
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};

use super::{
    Blob, Candidate, ContentHash, Fetch, Index, LookupKey, MAX_MANIFEST, Payload,
    SharedStorageLayout, Tier, decode_index, decode_manifest, edit_index, install, read_manifest,
    verify,
};
use crate::CargoResult;
use crate::shared_storage::read_limited;
use crate::shared_storage::snapshot::Manifest;
use crate::shared_storage::store::{StoredFile, encode_manifest};

const SCHEMA: &str = "cargo.virtual-snapshot-packs.v1";
// Part of v1. Cap both the transfer and the work a single miss can trigger.
const SMALL: u64 = 128 << 10;
const MAX_BYTES: u64 = 2 << 20;
const MAX_MEMBERS: usize = 256;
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
fn plan(local: &SharedStorageLayout, id: ContentHash) -> CargoResult<Vec<Batch>> {
    let bytes = read_manifest(&local.manifest_path(id), id)?;
    let manifest: Manifest = decode_manifest(&bytes)?;
    ensure!(
        manifest.id()? == id,
        "noncanonical virtual snapshot manifest"
    );
    manifest.validate()?;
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
    Ok(batches)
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
        verify(blob, &source)?;
        tier.put(blob, Payload::Path(&source))?;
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
    let batches = plan(local, id)?;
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

struct Pack {
    hash: ContentHash,
    batch: Batch,
}

pub(super) struct Reader {
    tier: Box<dyn Tier>,
    id: ContentHash,
    catalog: Option<Catalog>,
    packs: BTreeMap<ContentHash, Arc<Pack>>,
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
        Ok(Self {
            tier,
            id,
            catalog,
            packs: BTreeMap::new(),
        })
    }

    /// Called only after the snapshot client has checked its manifest. A
    /// fully warm receiver needs neither a provider session nor this map.
    fn prepare(&mut self, local: &SharedStorageLayout, catalog: Catalog) -> CargoResult<()> {
        let batches = plan(local, self.id)?;
        ensure!(
            batches.len() + 1 == catalog.files.len(),
            "invalid virtual snapshot batch count"
        );
        for (i, batch) in batches.into_iter().enumerate() {
            let item = catalog
                .files
                .get(&i.to_string())
                .context("missing virtual snapshot batch")?;
            ensure!(item.mode.is_none(), "invalid virtual snapshot batch mode");
            if let [(hash, _)] = batch.members.as_slice() {
                ensure!(*hash == item.hash, "invalid virtual snapshot batch digest");
                continue;
            }
            let pack = Arc::new(Pack {
                hash: item.hash,
                batch,
            });
            for &(hash, _) in &pack.batch.members {
                self.packs.insert(hash, pack.clone());
            }
        }
        Ok(())
    }

    pub(super) fn require(&mut self, local: &SharedStorageLayout, blob: Blob) -> CargoResult<()> {
        if let Blob::Manifest(id) = blob
            && self.catalog.is_some()
            && let Some(bytes) = get_bytes(&mut *self.tier, local, Blob::Object(id), MAX_MANIFEST)?
        {
            install_bytes(local, blob, &bytes)?;
            return Ok(());
        }
        if let Blob::Object(hash) = blob {
            if let Some(catalog) = self.catalog.take() {
                self.prepare(local, catalog)?;
            }
            if let Some(pack) = self.packs.get(&hash).cloned() {
                let batch = &pack.batch;
                let data = get_bytes(&mut *self.tier, local, Blob::Object(pack.hash), batch.size)?;
                for &(member, _) in &batch.members {
                    self.packs.remove(&member);
                }
                if let Some(bytes) = data {
                    return batch.unpack(local, &bytes);
                }
                // A loose copy can survive eviction of a batch. Do not
                // repeatedly ask for the same missing pack.
            }
        }
        ensure!(
            install(blob, &blob.path(local), |out| self.tier.get(blob, out))? == Fetch::Present,
            "virtual snapshot is missing member {}",
            blob.hash()
        );
        Ok(())
    }
}

fn install_bytes(local: &SharedStorageLayout, blob: Blob, bytes: &[u8]) -> CargoResult<bool> {
    let mut written = false;
    install(blob, &blob.path(local), |out| {
        out.write_all(bytes)?;
        written = true;
        Ok(Fetch::Present)
    })?;
    Ok(written)
}

impl Batch {
    fn unpack(&self, local: &SharedStorageLayout, bytes: &[u8]) -> CargoResult<()> {
        ensure!(
            bytes.len() as u64 == self.size,
            "invalid virtual snapshot pack size"
        );
        let mut offset = 0;
        let mut written = 0;
        for &(hash, size) in &self.members {
            let end = offset + size as usize;
            let member = &bytes[offset..end];
            // The catalog is outside the snapshot identity. Check each
            // slice against its independently authenticated digest.
            ensure!(
                ContentHash::of_bytes(member) == hash,
                "invalid virtual snapshot member {hash}"
            );
            if install_bytes(local, Blob::Object(hash), member)? {
                written += size;
            }
            offset = end;
        }
        tracing::debug!(
            members = self.members.len(),
            received = self.size,
            written,
            "unpacked virtual snapshot batch"
        );
        Ok(())
    }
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
