//! Transfer immutable file contents and conditionally replace named roots.
//!
//! A backend sees opaque bytes. Only Cargo can merge candidates, determine
//! which blobs they reference, or decide whether a candidate applies.

mod config;
#[cfg(target_os = "linux")]
pub(crate) use config::check_native_mount;
mod directory;
#[cfg(unix)]
mod ipc;
mod native;
pub(super) use native::headers::RegistryArchive;
#[cfg(target_os = "linux")]
mod packs;
mod persistence;
pub(super) use persistence::{collect_obsolete_intents, pending_uploads};
#[cfg(unix)]
mod protocol;
pub(crate) use config::{
    ClosedSelection, Destination, EnvironmentSelection, NativeFolders, OpenSelection,
    environment_selection, history_project, history_settings, host_link_id, immutable_roots,
    local_packages, macro_contracts, native_folders, observe_links, publication_wait, seed_budget,
};
pub(crate) use persistence::{Persistence, ReadPhase};
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

#[cfg(target_os = "linux")]
use anyhow::Context as _;
use anyhow::ensure;
use cargo_util::paths;
use tempfile::NamedTempFile;

use super::keys::{ContentHash, LookupKey};
use super::layout::SharedStorageLayout;
use super::store::{
    Candidate, Index, MAX_CANDIDATES, MAX_INDEX, MAX_MANIFEST, ManifestFiles, OutputDigest, Store,
    decode_index, decode_manifest,
};
use crate::{CargoResult, GlobalContext};

/// Keep metadata reads bounded even when the source is malformed.
pub(super) const MAX_OBJECT: u64 = 2 * 1024 * 1024 * 1024;
const MAX_RETRIES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Blob {
    Object(ContentHash),
    Manifest(ContentHash),
}

impl Blob {
    fn hash(self) -> ContentHash {
        match self {
            Self::Object(hash) | Self::Manifest(hash) => hash,
        }
    }

    fn path(self, layout: &SharedStorageLayout) -> PathBuf {
        match self {
            Self::Object(hash) => layout.object_path(hash),
            Self::Manifest(hash) => layout.manifest_path(hash),
        }
    }

    fn limit(self) -> u64 {
        match self {
            Self::Object(_) => MAX_OBJECT,
            Self::Manifest(_) => MAX_MANIFEST,
        }
    }
}

/// A missing token on a write requires that the root is still absent.
struct Root {
    bytes: Vec<u8>,
    token: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Publication {
    Committed,
    Conflict,
}

#[derive(Debug, PartialEq, Eq)]
enum Fetch {
    Present,
    /// A trusted Cargo writer already checked the digest of these bytes
    /// while writing them into the caller's fresh private file.
    #[cfg(unix)]
    Verified(u64),
    Missing,
}

/// Batches are already bounded and verified in memory. Pass those bytes
/// through the normal publication queue without another staging copy.
enum Payload<'a> {
    Path(&'a Path),
    /// Check the local object's contents while staging, under the
    /// publisher's budget. Only tiers opting into this receive it.
    #[cfg(unix)]
    Stream(&'a Path, &'a dyn Fn() -> io::Result<()>),
    #[cfg(target_os = "linux")]
    Bytes(&'a [u8]),
}

/// A worker which has stopped attempting connections is different from a
/// provider that returned a malformed frame or denied one request.
#[derive(Debug, thiserror::Error)]
enum ServiceError {
    #[error("storage connection retry budget exhausted")]
    Exhausted,
    #[error("storage request rejected")]
    Rejected,
}

fn retryable(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::*;
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            ConnectionAborted
                | ConnectionRefused
                | ConnectionReset
                | BrokenPipe
                | UnexpectedEof
                | TimedOut
                | WouldBlock
        )
    })
}

/// Transfer the ingredients to the worker, never its live HTTP pool.
type OpenTier = Box<dyn FnOnce() -> Box<dyn Tier> + Send>;

/// A cancelled read says nothing about provider health. Repeated stalls
/// that use the full foreground budget must still bound subsequent reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
enum PrefetchStop {
    #[error("storage prefetch cancelled")]
    Cancelled,
    #[error("storage prefetch deadline expired")]
    Deadline,
}

/// A single worker owns the connection. Fetches write only to private files.
trait Tier {
    /// A directory provider can read loose files directly. Avoid decoding
    /// an additional package archive unless it can save round trips.
    fn prefers_local_sources(&self) -> bool {
        false
    }

    /// Open an independent connection in the same trust domain. Only
    /// the original worker can start a service.
    fn fork(&self) -> Option<OpenTier> {
        None
    }

    /// Whether a previous missing lookup can justify trying a conditional
    /// create before paying for another round trip to read the root.
    fn supports_optimistic_create(&self) -> bool {
        false
    }

    /// Stop before doing local work, including checking a cached member
    /// that may require no request to the provider.
    fn check_read(&self) -> CargoResult<()> {
        Ok(())
    }

    /// Stable repository identity. Read-only tiers have no upload destination.
    fn repository(&mut self) -> CargoResult<Option<ContentHash>>;
    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch>;
    /// Only speculative reads may be interrupted. A publisher can read
    /// the same index on the same connection after prefetch stops.
    fn prefetch_blob(
        &mut self,
        blob: Blob,
        into: &mut File,
        _stop: &dyn Fn() -> Option<PrefetchStop>,
    ) -> CargoResult<Fetch> {
        self.get(blob, into)
    }
    fn prefetch_index(
        &mut self,
        key: LookupKey,
        _stop: &dyn Fn() -> Option<PrefetchStop>,
    ) -> CargoResult<Option<Root>> {
        self.read(key)
    }
    /// Snapshot transport records have a tighter bound than the provider's
    /// object size limit. Read into private memory when possible.
    #[cfg(target_os = "linux")]
    fn get_bytes(
        &mut self,
        blob: Blob,
        limit: u64,
        staging: &Path,
    ) -> CargoResult<Option<Vec<u8>>> {
        let mut file = NamedTempFile::new_in(staging)?;
        if self.get(blob, file.as_file_mut())? == Fetch::Missing {
            return Ok(None);
        }
        Ok(Some(super::read_limited(file.path(), limit)?))
    }
    /// Optional negotiated transfer of just the missing, named members.
    /// None requests ordinary v1 transfer. Invalid responses must fail.
    #[cfg(target_os = "linux")]
    fn selected_pack(
        &mut self,
        _hash: ContentHash,
        _size: u64,
        _members: &[packs::Member],
        _cancelled: &std::sync::atomic::AtomicBool,
    ) -> CargoResult<Option<packs::Ranges>> {
        Ok(None)
    }

    /// Read a subset of a pack into private memory. Providers without
    /// positional I/O fall back to staging the complete object first.
    #[cfg(target_os = "linux")]
    fn get_ranges(
        &mut self,
        blob: Blob,
        size: u64,
        ranges: &[std::ops::Range<usize>],
        staging: &Path,
    ) -> CargoResult<Option<packs::Ranges>> {
        let mut file = NamedTempFile::new_in(staging)?;
        if self.get(blob, file.as_file_mut())? == Fetch::Missing {
            return Ok(None);
        }
        packs::read_ranges(file.as_file(), size, ranges, size).map(Some)
    }

    /// An affirmative reply must have the same durability and content
    /// verification as an immutable Put. Silence or a miss is not an ack.
    #[cfg(target_os = "linux")]
    fn pack_stored(&mut self, _hash: ContentHash, _size: u64) -> CargoResult<bool> {
        Ok(false)
    }

    /// True only if putting an object path always checks the source digest
    /// before sending anything, including when the upload can be skipped.
    #[cfg(unix)]
    fn verifies_object_on_put(&self) -> bool {
        false
    }

    fn put_object(&mut self, hash: ContentHash, source: &Path) -> CargoResult<()> {
        let blob = Blob::Object(hash);
        #[cfg(unix)]
        if self.verifies_object_on_put() {
            // Keep the partition, file type and size checks before waiting
            // for another publisher. Only defer reading the contents.
            regular_file(source, blob.limit())?;
            return self.put(blob, Payload::Stream(source, &|| Ok(())));
        }
        verify(blob, source)?;
        self.put(blob, Payload::Path(source))
    }

    fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()>;
    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>>;
    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication>;
}

#[cfg(unix)]
fn request_timeout(gctx: &GlobalContext) -> CargoResult<std::time::Duration> {
    config::timeout(gctx, "request-timeout-ms", ipc::DEFAULT_TIMEOUT, 5000)
}

#[cfg(target_os = "linux")]
fn in_virtual_paths(gctx: &GlobalContext) -> bool {
    // A nested Cargo can use storage before it adopts a layout, or even
    // without requesting virtual paths itself.
    gctx.virtual_paths.is_some() || gctx.get_env_os("__CARGO_VIRTUAL_ROOT").is_some()
}

/// A persistent service would keep the first checkout's mounts alive.
/// Give only a user-configured provider a chance to start on the host.
#[cfg(target_os = "linux")]
pub(crate) fn prepare_virtual_paths(gctx: &GlobalContext) -> CargoResult<()> {
    let flags = gctx.cli_unstable();
    if !(flags.build_cache || flags.source_cache)
        || !gctx.network_allowed()
        || in_virtual_paths(gctx)
    {
        return Ok(());
    }
    if let Some(Destination::Service {
        endpoint,
        command: Some(command),
    }) = Destination::configured(gctx)?
        && let Err(error) = ipc::prepare(&endpoint, command, request_timeout(gctx)?)
    {
        // As with ordinary startup, the local cache remains available.
        tracing::debug!(%error, "storage service startup unavailable");
    }
    Ok(())
}

/// Both speculative reads and explicit requests must honor the same trust,
/// offline and service startup settings.
fn configured_tier(
    gctx: &GlobalContext,
    store: &Store,
) -> CargoResult<Option<(PathBuf, OpenTier)>> {
    #[cfg(not(unix))]
    let _ = store;
    match Destination::configured(gctx)? {
        Some(Destination::Directory(dir)) => {
            let path = dir.join("cargo").join("v1");
            let tier = Box::new(directory::Directory::new(&path));
            Ok(Some((path, Box::new(move || tier))))
        }
        #[cfg(unix)]
        Some(Destination::Service { endpoint, command }) if gctx.network_allowed() => {
            let timeout = request_timeout(gctx)?;
            // Never restart an exited provider inside a build namespace.
            // The next host invocation can retry startup.
            #[cfg(target_os = "linux")]
            let command = if command.is_some() && in_virtual_paths(gctx) {
                if let Err(error) = ipc::check_existing(&endpoint) {
                    tracing::debug!(%error, "storage service unavailable");
                    return Ok(None);
                }
                None
            } else {
                command
            };
            let path = endpoint.clone();
            let staging = store.layout.staging.clone();
            #[cfg(target_os = "linux")]
            let sealed_packs = config::sealed_packs(gctx)?;
            let open: OpenTier = Box::new(move || {
                let tier = ipc::Client::new(endpoint, staging, command, timeout);
                #[cfg(target_os = "linux")]
                let tier = tier.with_sealed_packs(sealed_packs);
                Box::new(tier)
            });
            Ok(Some((path, open)))
        }
        _ => Ok(None),
    }
}

/// An explicit snapshot request can need more time than speculative prefetch.
/// Open one read-only session on the first missing blob. The caller validates
/// the manifest before asking for any objects, and verifies local bytes on use.
#[cfg(target_os = "linux")]
pub(super) struct SnapshotReader<'a> {
    gctx: &'a GlobalContext,
    store: &'a Store,
    key: LookupKey,
    expected: &'a Index,
    remote: Option<packs::Reader>,
}

#[cfg(target_os = "linux")]
pub(super) fn snapshot_reader<'a>(
    gctx: &'a GlobalContext,
    store: &'a Store,
    key: LookupKey,
    expected: &'a Index,
) -> CargoResult<SnapshotReader<'a>> {
    let mut reader = SnapshotReader {
        gctx,
        store,
        key,
        expected,
        remote: None,
    };
    let [candidate] = expected.candidates.as_slice() else {
        anyhow::bail!("invalid virtual snapshot request");
    };
    let blob = Blob::Manifest(candidate.entry);
    if reader.local_size(blob)?.is_none() {
        reader.provider()?.manifest(&store.layout)?;
    }
    Ok(reader)
}

#[cfg(target_os = "linux")]
impl SnapshotReader<'_> {
    fn local_size(&self, blob: Blob) -> CargoResult<Option<u64>> {
        let dest = blob.path(&self.store.layout);
        let meta = match super::check_partition(&dest).and_then(|()| dest.symlink_metadata()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        ensure!(
            meta.is_file() && meta.len() <= blob.limit(),
            "invalid virtual snapshot member"
        );
        Ok(Some(meta.len()))
    }

    fn provider(&mut self) -> CargoResult<&mut packs::Reader> {
        if self.remote.is_none() {
            let (_, open) = configured_tier(self.gctx, self.store)?
                .context("virtual snapshot missing locally and no storage provider enabled")?;
            self.remote = Some(packs::Reader::open(
                open(),
                &self.store.layout,
                self.key,
                self.expected,
            )?);
        }
        Ok(self.remote.as_mut().unwrap())
    }

    /// Check each distinct selected object once. A local hit is only a
    /// reason to skip the transfer. Population still verifies the bytes.
    pub(super) fn prepare(
        &mut self,
        manifest: &super::snapshot::Manifest,
        selected: &BTreeMap<ContentHash, u64>,
    ) -> CargoResult<super::analysis::SnapshotWork> {
        let mut missing = BTreeSet::new();
        for (&hash, &size) in selected {
            match self.local_size(Blob::Object(hash))? {
                Some(len) => ensure!(len == size, "invalid virtual snapshot object size"),
                None => {
                    missing.insert(hash);
                }
            }
        }
        if !missing.is_empty() {
            let local = &self.store.layout;
            let transport = manifest.transport.as_deref().unwrap_or(manifest);
            return self.provider()?.fetch(local, transport, &missing);
        }
        Ok(Default::default())
    }
}

fn regular_file(path: &Path, limit: u64) -> CargoResult<File> {
    super::check_partition(path)?;
    let file = super::open_regular(path)?;
    ensure!(file.metadata()?.len() <= limit, "oversized storage entry");
    Ok(file)
}

fn verify(blob: Blob, path: &Path) -> CargoResult<()> {
    let mut hasher = blake3::Hasher::new();
    let file = regular_file(path, blob.limit())?.take(blob.limit() + 1);
    hasher.update_reader(file)?;
    let len = hasher.count();
    ensure!(
        len <= blob.limit() && ContentHash::from_blake3(hasher.finalize()) == blob.hash(),
        "invalid storage object {}",
        blob.hash()
    );
    Ok(())
}

/// The winner of the installation race must satisfy the same checks as
/// a newly fetched file. A directory or a truncated file is never a hit.
fn install(
    blob: Blob,
    dest: &Path,
    write: impl FnOnce(&mut File) -> CargoResult<Fetch>,
) -> CargoResult<Fetch> {
    if dest.try_exists()? {
        verify(blob, dest)?;
        return Ok(Fetch::Present);
    }
    let parent = dest.parent().unwrap();
    paths::create_dir_all(parent)?;
    super::check_partition(dest)?;
    let mut staged = NamedTempFile::new_in(parent)?;
    match write(staged.as_file_mut())? {
        Fetch::Missing => return Ok(Fetch::Missing),
        Fetch::Present => verify(blob, staged.path())?,
        #[cfg(unix)]
        Fetch::Verified(size) => {
            use std::os::unix::fs::MetadataExt as _;
            // This optimization applies only to the Cargo-owned file we
            // opened here. Never adopt an inode from the provider.
            let ours = staged.as_file().metadata()?;
            let named = staged.path().symlink_metadata()?;
            ensure!(
                named.is_file()
                    && named.nlink() == 1
                    && named.len() == size
                    && size <= blob.limit()
                    && (named.dev(), named.ino()) == (ours.dev(), ours.ino()),
                "storage staging file changed"
            );
        }
    }
    let staged = staged.into_temp_path();
    match staged.persist_noclobber(dest) {
        Ok(()) => {}
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => verify(blob, dest)?,
        Err(err) => return Err(err.error.into()),
    }
    Ok(Fetch::Present)
}

fn read_manifest(path: &Path, manifest: ContentHash) -> CargoResult<Vec<u8>> {
    let bytes = super::read_limited(path, MAX_MANIFEST)?;
    ensure!(
        ContentHash::of_bytes(&bytes) == manifest,
        "invalid storage manifest {manifest}"
    );
    Ok(bytes)
}

fn members(
    layout: &SharedStorageLayout,
    manifest: ContentHash,
) -> CargoResult<BTreeSet<ContentHash>> {
    Ok(transfer_manifest(layout, manifest)?.objects().collect())
}

fn transfer_manifest(
    layout: &SharedStorageLayout,
    manifest: ContentHash,
) -> CargoResult<ManifestFiles> {
    let bytes = read_manifest(&layout.manifest_path(manifest), manifest)?;
    let manifest: ManifestFiles = decode_manifest(&bytes)?;
    ensure!(
        manifest.local_rlib_v1.is_empty(),
        "cannot transfer a local archive recipe"
    );
    Ok(manifest)
}

fn present(tier: &mut dyn Tier, local: &SharedStorageLayout, blob: Blob) -> CargoResult<bool> {
    let mut file = NamedTempFile::new_in(&local.staging)?;
    if tier.get(blob, file.as_file_mut())? == Fetch::Missing {
        return Ok(false);
    }
    verify(blob, file.path())?;
    Ok(true)
}

#[cfg(test)]
fn publish(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    key: LookupKey,
    candidate: Candidate,
) -> CargoResult<()> {
    publish_with_hint(tier, local, key, &candidate, false)
}

/// Transfer the exact closure for one candidate, never the entire local
/// index. A later update may have added candidates we did not upload.
fn publish_with_hint(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    key: LookupKey,
    candidate: &Candidate,
    try_create: bool,
) -> CargoResult<()> {
    ensure!(
        !candidate.is_unconditional(),
        "cannot export a mutable snapshot"
    );
    #[cfg(target_os = "linux")]
    if key == LookupKey::from_hash(candidate.entry)
        && candidate.request == Some(candidate.entry)
        && candidate.files.is_empty()
        && candidate.env.is_empty()
        && packs::publish(tier, local, candidate.entry)?
    {
        return Ok(());
    }
    let objects = members(local, candidate.entry)?;
    // A source snapshot has one object, keyed by the digest of the
    // captured bytes. A prior acknowledgement alone cannot survive root
    // eviction or loss of an immutable member. Check the live destination
    // before suppressing either write, even on a replay after restart.
    if let Some(hash) = candidate.request
        && objects.len() == 1
        && objects.contains(&hash)
        && candidate.env.is_empty()
        && candidate.files.is_empty()
        && let Some(root) = tier.read(key)?
        && decode_index(&root.bytes)?.candidates.contains(candidate)
        && present(tier, local, Blob::Manifest(candidate.entry))?
        && present(tier, local, Blob::Object(hash))?
    {
        tracing::trace!(%key, "verified published source snapshot");
        return Ok(());
    }
    for hash in objects {
        tier.put_object(hash, &local.object_path(hash))?;
    }
    tier.put(
        Blob::Manifest(candidate.entry),
        Payload::Path(&local.manifest_path(candidate.entry)),
    )?;
    merge(tier, local, key, candidate, try_create)
}

/// Tell the destination which outputs the local index has withdrawn. It can
/// still list one of them, because an output that conflicts in the local index
/// is not uploaded.
fn withdraw(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    key: LookupKey,
    withdrawn: &Index,
) -> CargoResult<()> {
    let mut listed = Listed::new(local);
    edit_index(tier, key, |tier, current| {
        let mut next = current.clone();
        next.add_records(withdrawn);
        next.discard_withdrawn(&mut |entry| listed.output(tier, entry))?;
        Ok((next != current).then_some(next))
    })
}

fn merge(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    key: LookupKey,
    candidate: &Candidate,
    try_create: bool,
) -> CargoResult<()> {
    let bytes = read_manifest(&local.manifest_path(candidate.entry), candidate.entry)?;
    let mut listed = Listed::new(local);
    (listed.outputs).insert(candidate.entry, OutputDigest::of_manifest(&bytes)?);
    let mut edit = |tier: &mut dyn Tier, current: Index| {
        let mut output = |entry| listed.output(tier, entry);
        if current.accounts_for(candidate, &mut output)? {
            return Ok(None);
        }
        let next = Index::new(vec![candidate.clone()]);
        (current.merge_newer_with_limit(next, MAX_CANDIDATES, &mut output)).map(Some)
    };
    // A miss is only a hint. The provider must still check absence at
    // commit. On conflict, start the normal read/merge loop from scratch.
    // A lost reply instead restarts the whole delivery without the hint.
    if try_create
        && tier.supports_optimistic_create()
        && let Some(next) = edit(tier, Index::default())?
        && let Ok(bytes) = next.encode()
        && tier.replace(key, None, &bytes)? == Publication::Committed
    {
        return Ok(());
    }
    edit_index(tier, key, edit)
}

/// What the manifests at the destination provide.
struct Listed<'a> {
    local: &'a SharedStorageLayout,
    outputs: BTreeMap<ContentHash, OutputDigest>,
}

impl<'a> Listed<'a> {
    fn new(local: &'a SharedStorageLayout) -> Self {
        Self {
            local,
            outputs: BTreeMap::new(),
        }
    }

    /// Returns `None` if a reader cannot use the manifest because it is missing
    /// or damaged. Another writer can repair it at any time.
    fn output(
        &mut self,
        tier: &mut dyn Tier,
        entry: ContentHash,
    ) -> CargoResult<Option<OutputDigest>> {
        if let Some(output) = self.outputs.get(&entry) {
            return Ok(Some(*output));
        }
        let mut file = NamedTempFile::new_in(&self.local.staging)?;
        if tier.get(Blob::Manifest(entry), file.as_file_mut())? == Fetch::Missing {
            return Ok(None);
        }
        match read_manifest(file.path(), entry).and_then(|b| OutputDigest::of_manifest(&b)) {
            Ok(output) => {
                self.outputs.insert(entry, output);
                Ok(Some(output))
            }
            Err(error) => {
                tracing::debug!(%entry, %error, "damaged storage manifest");
                Ok(None)
            }
        }
    }
}

/// Repeat an edit until no other writer interferes. The edit returns `None` if
/// the index needs no change.
fn edit_index(
    tier: &mut dyn Tier,
    key: LookupKey,
    mut edit: impl FnMut(&mut dyn Tier, Index) -> CargoResult<Option<Index>>,
) -> CargoResult<()> {
    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            // Contended filesystem locks can otherwise consume the entire
            // retry budget while the winning writer is still replacing a file.
            std::thread::sleep(std::time::Duration::from_micros(250 << attempt));
        }
        let root = tier.read(key)?;
        let current = match &root {
            Some(root) => decode_index(&root.bytes)?,
            None => Index::default(),
        };
        let Some(next) = edit(tier, current)? else {
            return Ok(());
        };
        let bytes = next.encode()?;
        let expected = root.as_ref().map(|root| root.token.as_str());
        if tier.replace(key, expected, &bytes)? == Publication::Committed {
            return Ok(());
        }
    }
    anyhow::bail!("storage index remains busy")
}

/// Candidates are counted separately from keys. A single root can contain
/// a local match, a stale alternative and a new variant worth importing.
#[derive(Default)]
struct Lookup {
    /// An explicit missing root, distinct from an empty or filtered index.
    missing_root: bool,
    index: Index,
    filtered: usize,
    local: usize,
    incomplete: usize,
}

/// Entries exist only during an installation, so the set cannot grow
/// beyond the number of active readers. Hold no map lock over provider I/O.
#[derive(Default)]
struct Downloads {
    active: Mutex<BTreeSet<Blob>>,
    changed: Condvar,
}

struct Download<'a>(&'a Downloads, Blob);

impl Drop for Download<'_> {
    fn drop(&mut self) {
        self.0.active.lock().unwrap().remove(&self.1);
        self.0.changed.notify_all();
    }
}

impl Downloads {
    fn claim(&self, tier: &dyn Tier, blob: Blob) -> CargoResult<Download<'_>> {
        let mut active = self.active.lock().unwrap();
        while !active.insert(blob) {
            // Cancellation and consumer retirement do not send a wakeup.
            tier.check_read()?;
            (active, _) = self
                .changed
                .wait_timeout(active, std::time::Duration::from_millis(5))
                .unwrap();
        }
        drop(active);
        let claim = Download(self, blob);
        tier.check_read()?;
        Ok(claim)
    }

    fn install_member(
        &self,
        tier: &dyn Tier,
        local: &SharedStorageLayout,
        hash: ContentHash,
        bytes: &[u8],
    ) -> CargoResult<()> {
        let blob = Blob::Object(hash);
        // Use the same claim, staging and verification as a loose download,
        // including validation of concurrent winners.
        let _claim = self.claim(tier, blob)?;
        install(blob, &blob.path(local), |out| {
            out.write_all(bytes)?;
            Ok(Fetch::Present)
        })?;
        Ok(())
    }

    fn install(
        &self,
        tier: &mut dyn Tier,
        local: &SharedStorageLayout,
        blob: Blob,
        receiving: impl FnOnce(),
    ) -> CargoResult<Fetch> {
        let _claim = self.claim(tier, blob)?;
        // Recheck the winner's bytes after waiting. A failed transfer is
        // never cached as an acknowledgement.
        install(blob, &blob.path(local), |out| {
            receiving();
            tier.get(blob, out)
        })
    }
}

#[cfg(test)]
fn fetch(
    tier: &mut dyn Tier,
    store: &Store,
    key: LookupKey,
    interested: impl Fn(LookupKey, &Candidate) -> bool,
) -> CargoResult<Lookup> {
    fetch_shared(
        &Downloads::default(),
        tier,
        store,
        key,
        Import::Full,
        interested,
        || {},
    )
}

enum Import<'a> {
    Full,
    Metadata,
    Registry(&'a RegistryArchive),
}

/// Make immutable data available first. The caller can then merge the
/// returned candidates under its short local lock without any provider I/O.
fn fetch_shared(
    downloads: &Downloads,
    tier: &mut dyn Tier,
    store: &Store,
    key: LookupKey,
    import: Import<'_>,
    interested: impl Fn(LookupKey, &Candidate) -> bool,
    receiving: impl FnOnce(),
) -> CargoResult<Lookup> {
    let Some(root) = tier.read(key)? else {
        return Ok(Lookup {
            missing_root: true,
            ..Lookup::default()
        });
    };
    let local = &store.layout;
    let known = store.read_index(key);
    let mut index = decode_index(&root.bytes)?;
    let candidates = std::mem::take(&mut index.candidates);
    let is_complete = |entry| {
        members(local, entry)
            .is_ok_and(|files| (files.iter()).all(|hash| local.object_path(*hash).is_file()))
    };
    let mut fetched = Lookup {
        index,
        ..Lookup::default()
    };
    let metadata_only = matches!(import, Import::Metadata);
    let mut package = match import {
        Import::Registry(archive) => Some(archive),
        _ => None,
    };
    let mut receiving = Some(receiving);
    'candidate: for candidate in candidates {
        tier.check_read()?;
        if candidate.is_unconditional() || !interested(key, &candidate) {
            fetched.filtered += 1;
            continue;
        }
        // Checking reachability suffices to skip a redundant transfer. The
        // consumer still verifies the bytes it actually materializes.
        if known.candidates.contains(&candidate) && is_complete(candidate.entry) {
            fetched.local += 1;
            continue;
        }
        let manifest = Blob::Manifest(candidate.entry);
        if downloads.install(tier, local, manifest, || {})? == Fetch::Missing {
            fetched.incomplete += 1;
            continue;
        }
        let mut output = |entry| store.output(entry);
        if known.has_withdrawn(&candidate, &mut output)?
            || (fetched.index).has_withdrawn(&candidate, &mut output)?
        {
            fetched.filtered += 1;
            continue;
        }
        // Another build of the same output printed other messages.
        if let Some(own) = known.equivalent(&candidate)
            && let Some(output) = store.output(own.entry)?
            && store.output(candidate.entry)? == Some(output)
            && is_complete(own.entry)
        {
            fetched.local += 1;
            continue;
        }
        let manifest = transfer_manifest(local, candidate.entry)?;
        let headers = package.and_then(|_| native::headers::plan(local, &manifest));
        let archive = if metadata_only {
            None
        } else {
            native::plan(&manifest)
        };
        let mut objects: BTreeSet<_> = manifest
            .files
            .into_iter()
            .filter(|(name, _)| !metadata_only || name.extension().is_none_or(|ext| ext != "rlib"))
            .map(|(_, file)| file.hash)
            .collect();
        // Mark only nonlocal objects of a candidate which passed the
        // initial filters. The worker must still validate the request.
        let mut start = || {
            if let Some(begin) = receiving.take() {
                begin();
            }
        };
        if let Some((hash, mut wanted)) = archive {
            let archive = Blob::Object(hash);
            if downloads.install(tier, local, archive, &mut start)? == Fetch::Missing {
                fetched.incomplete += 1;
                continue;
            }
            objects.remove(&hash);
            native::recover(tier, &archive.path(local), &mut wanted, |hash, bytes| {
                downloads.install_member(tier, local, hash, bytes)?;
                objects.remove(&hash);
                Ok(())
            })?;
        }
        if let Some(headers) = headers
            && let Some(package) = package.take()
        {
            package.recover(tier, headers, &mut start, |hash, bytes| {
                if objects.contains(&hash) {
                    downloads.install_member(tier, local, hash, bytes)?;
                    objects.remove(&hash);
                }
                Ok(())
            })?;
        }
        for hash in objects {
            if downloads.install(tier, local, Blob::Object(hash), &mut start)? == Fetch::Missing {
                fetched.incomplete += 1;
                continue 'candidate;
            }
        }
        fetched.index.candidates.push(candidate);
    }
    fetched.index.retain_new_records(&known);
    Ok(fetched)
}
