//! A named root lists candidate manifests, newest first. Each manifest has a
//! versioned envelope and a files map for reachability. Unknown formats miss
//! on read and are never rewritten by an index update. Only explicit mutable
//! snapshots replace unconditional roots. Their caller must validate freshness
//! independently before using a snapshot.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, ensure};
use cargo_util::paths;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::folders::FolderName;
use super::health::Recorder;
use super::keys::{ContentHash, InputDigest, LookupKey, RootedPath};
use super::layout::SharedStorageLayout;
use super::{check_directory, check_partition, locking, open_regular, read_limited};
use crate::CargoResult;

const WITHDRAWN_ENTRY: &[u8] = b"cargo.index.withdrawn.v1";

pub(crate) type EntryPin = Arc<locking::StorageLock>;
pub(super) const MAX_MANIFEST: u64 = 16 << 20;
pub(super) const MAX_INDEX: u64 = 4 << 20;
pub(crate) const MAX_CANDIDATES: usize = 64;
/// The number of withdrawn outputs that an index remembers.
const MAX_WITHDRAWN: usize = 16;

/// One regular file of a stored tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredFile {
    /// BLAKE3 hash of the file's contents, naming its object.
    pub(crate) hash: ContentHash,
    /// Unix permission bits.
    #[serde(default)]
    pub(crate) mode: Option<u32>,
}

impl StoredFile {
    pub(super) fn new(hash: ContentHash, metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(metadata.permissions().mode() & 0o777)
        };
        #[cfg(not(unix))]
        let mode = {
            let _ = metadata;
            None
        };
        Self { hash, mode }
    }
}

/// The part of every manifest that garbage collection follows.
#[derive(Deserialize)]
pub(crate) struct ManifestFiles {
    /// The permanent folder that contains the files.
    #[serde(default)]
    pub(crate) folder: Option<FolderName>,
    pub(crate) files: BTreeMap<PathBuf, StoredFile>,
    #[serde(default)]
    pub(super) local_rlib_v1: BTreeMap<PathBuf, super::archive::Archive>,
}

impl ManifestFiles {
    /// Walk the same physical objects for local publication and collection.
    /// A reconstructed library has a logical digest but no whole-file object.
    pub(super) fn objects(&self) -> impl Iterator<Item = ContentHash> + '_ {
        self.files
            .iter()
            .filter(|(path, _)| !self.local_rlib_v1.contains_key(*path))
            .map(|(_, file)| file.hash)
            .chain(
                self.local_rlib_v1
                    .values()
                    .flat_map(super::archive::Archive::objects),
            )
    }
}

/// Identifies what a manifest provides, without the messages of its build.
///
/// Two builds can have the same effect and still print different messages, for
/// example how long they took. It does not matter which of their manifests a
/// reader uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct OutputDigest(ContentHash);

impl OutputDigest {
    pub(super) fn of_manifest(bytes: &[u8]) -> CargoResult<Self> {
        decode_manifest::<ManifestOutput>(bytes)?.digest()
    }
}

/// The part of every manifest that has an effect on a build. Fields that this
/// client does not know count as one.
#[derive(Deserialize, Serialize)]
struct ManifestOutput {
    // A local storage recipe has no effect on the verified output.
    #[serde(default, rename = "local_rlib_v1", skip_serializing)]
    _local_rlib_v1: IgnoredAny,
    // Independent native builds can write identical files in different
    // orders. Keep explicitly preserved timestamps in the conflict check.
    #[serde(default, rename = "native_mtime_order_v1", skip_serializing)]
    _native_mtime_order_v1: IgnoredAny,
    #[serde(default, rename = "diagnostics", skip_serializing)]
    _diagnostics: IgnoredAny,
    #[serde(default, rename = "stderr", skip_serializing)]
    _stderr: IgnoredAny,
    #[serde(default, deserialize_with = "instructions")]
    stdout: Vec<String>,
    #[serde(default, serialize_with = "contents")]
    files: BTreeMap<PathBuf, StoredFile>,
    /// The run of a build script stores its streams below its kind.
    #[serde(default)]
    result: BTreeMap<String, ManifestOutput>,
    #[serde(flatten)]
    rest: BTreeMap<String, serde_json::Value>,
}

impl ManifestOutput {
    fn digest(&self) -> CargoResult<OutputDigest> {
        let bytes = if self.result.contains_key("build-directory") {
            // Native runs bind the directory mode in the request and restore
            // exact permissions. Two scripts producing the same bytes can
            // disagree on whether the next tool may modify a generated file.
            // Use the same sorted order as the files in the normalized output.
            let modes: Vec<_> = self.files.values().map(|file| file.mode).collect();
            serde_json::to_vec(&(self, modes))?
        } else {
            serde_json::to_vec(self)?
        };
        Ok(OutputDigest(ContentHash::of_bytes(&bytes)))
    }
}

/// Ignore umask differences on ordinary artifacts. Native build directories
/// also compare the exact modes in `ManifestOutput::digest`.
fn contents<S: Serializer>(
    files: &BTreeMap<PathBuf, StoredFile>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(files.iter().map(|(path, file)| {
        let is_executable = file.mode.is_some_and(|mode| mode & 0o100 != 0);
        (path, (file.hash, is_executable))
    }))
}

/// Keep the lines of a build script that Cargo acts on. A warning is a message.
fn instructions<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let stdout = String::deserialize(deserializer)?;
    let is_warning =
        |line: &str| line.starts_with("cargo::warning=") || line.starts_with("cargo:warning=");
    Ok((stdout.lines().map(str::trim))
        .filter(|line| line.starts_with("cargo:") && !is_warning(line))
        .map(ToOwned::to_owned)
        .collect())
}

/// An object stored by [`Store::store_object`].
pub(crate) struct StoredObject {
    pub(crate) file: StoredFile,
    pub(crate) pin: EntryPin,
}

/// One file condition that must hold for a [`Candidate`] to match.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateFile {
    pub(crate) path: RootedPath,
    pub(crate) digest: InputDigest,
}

/// One environment variable condition that must hold for a [`Candidate`] to
/// match.
///
/// Stores only a BLAKE3 digest of the normalized value (never the raw value) so
/// secrets in `rerun-if-env-changed` or `env!` never leak into shared indexes
/// or remote storage tiers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateEnv {
    pub(crate) name: String,
    pub(crate) value_hash: Option<ContentHash>,
}

/// One manifest listed by a named root.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Candidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request: Option<ContentHash>,
    /// Files whose observed digests must match for the candidate to apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) files: Vec<CandidateFile>,
    /// Environment variables whose hashed values must match for the candidate
    /// to apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) env: Vec<CandidateEnv>,
    /// Hash of the candidate's manifest.
    pub(crate) entry: ContentHash,
}

impl Candidate {
    /// A candidate for the manifest `entry` that always applies.
    pub(crate) fn unconditional(entry: ContentHash) -> Self {
        Self {
            request: None,
            files: Vec::new(),
            env: Vec::new(),
            entry,
        }
    }

    pub(crate) fn is_unconditional(&self) -> bool {
        self.request.is_none() && self.files.is_empty() && self.env.is_empty()
    }

    fn has_same_conditions(&self, other: &Self) -> bool {
        self.request == other.request && self.files == other.files && self.env == other.env
    }

    fn conditions(&self) -> ContentHash {
        let conditions = Self {
            entry: Withdrawn::entry(),
            ..self.clone()
        };
        let bytes = serde_json::to_vec(&conditions).expect("candidates have a JSON form");
        ContentHash::of_bytes(&bytes)
    }
}

/// An output that was removed because another build had the same conditions
/// and a different output.
///
/// A writer repeats a publication if it cannot tell whether the first attempt
/// succeeded. Without this record the repetition would find neither output and
/// add its own again. Only the known outputs are excluded. If the difference
/// comes from an input that the conditions omit, a rebuild produces one of them
/// again. If it is harmless, such as the order in which a macro generates
/// items, a rebuild produces another output that can be shared.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Withdrawn {
    conditions: ContentHash,
    output: OutputDigest,
}

impl Withdrawn {
    /// Stands in for the manifest of the withdrawn outputs. These bytes are not
    /// a manifest, so no reader can obtain one with this hash.
    fn entry() -> ContentHash {
        ContentHash::of_bytes(WITHDRAWN_ENTRY)
    }

    /// Clients that do not know these records see one candidate that never
    /// matches a request. They keep it when they add their own.
    fn encode(records: &[Self]) -> Candidate {
        // No environment contains a variable with such a name. The number
        // preserves the order, because the names have to be sorted.
        let env = (records.iter().enumerate())
            .map(|(n, record)| CandidateEnv {
                name: format!("withdrawn output {n:02} {}", record.conditions),
                value_hash: Some(record.output.0),
            })
            .collect();
        Candidate {
            request: Some(Self::entry()),
            env,
            ..Candidate::unconditional(Self::entry())
        }
    }

    fn decode(candidate: &Candidate) -> Option<Vec<Self>> {
        let records = (candidate.env.iter())
            .map(|env| {
                let (_, conditions) = env.name.rsplit_once(' ')?;
                Some(Self {
                    conditions: conditions.parse().ok()?,
                    output: OutputDigest(env.value_hash?),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        (Self::encode(&records) == *candidate).then_some(records)
    }
}

/// Finds what a manifest provides. Returns `None` if a reader could not use the
/// manifest because it is missing or damaged.
pub(super) type FindOutput<'a> = dyn FnMut(ContentHash) -> CargoResult<Option<OutputDigest>> + 'a;

/// A named root: candidate manifests, newest first.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(into = "WireIndex")]
pub(crate) struct Index {
    pub(crate) candidates: Vec<Candidate>,
    /// Newest first.
    withdrawn: Vec<Withdrawn>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "schema", deny_unknown_fields)]
enum WireIndex {
    #[serde(rename = "cargo.index.v1")]
    Current { candidates: Vec<Candidate> },
}

impl From<Index> for WireIndex {
    fn from(mut index: Index) -> Self {
        // Earlier clients drop the last candidates of a full index.
        if index.has_records() {
            index
                .candidates
                .insert(0, Withdrawn::encode(&index.withdrawn));
        }
        Self::Current {
            candidates: index.candidates,
        }
    }
}

impl Index {
    pub(crate) fn new(candidates: Vec<Candidate>) -> Self {
        Self {
            candidates,
            withdrawn: Vec::new(),
        }
    }

    /// Bound each published index after merging and separating private entries.
    /// The wire format places withdrawal records first, then newest candidates.
    /// Never replace a valid index if even the newest candidate cannot fit.
    pub(super) fn encode(self) -> CargoResult<Vec<u8>> {
        let (bytes, _) = self.encode_with_limit(MAX_INDEX)?;
        Ok(bytes)
    }

    /// Keep the exact prefix that made it onto the wire. A local publisher
    /// can validate it without decoding its own bytes under the index lock.
    fn encode_with_limit(mut self, limit: u64) -> CargoResult<(Vec<u8>, WireIndex)> {
        let records = usize::from(self.has_records());
        self.candidates.truncate(MAX_CANDIDATES - records);
        let required = records + usize::from(!self.candidates.is_empty());
        let mut wire = WireIndex::from(self);
        let mut bytes = serde_json::to_vec(&wire)?;
        let mut size = bytes.len() as u64;
        if size > limit {
            // Measure only the discarded suffix, including each preceding
            // comma. Reuse the buffer and encode the retained prefix once.
            // This visits each candidate at most twice, even for a full index.
            let WireIndex::Current { candidates } = &mut wire;
            while size > limit {
                ensure!(candidates.len() > required, "oversized index");
                bytes.clear();
                serde_json::to_writer(&mut bytes, &candidates.pop().unwrap())?;
                size -= bytes.len() as u64 + 1;
            }
            bytes.clear();
            serde_json::to_writer(&mut bytes, &wire)?;
            ensure!(bytes.len() as u64 <= limit, "oversized index");
        }
        Ok((bytes, wire))
    }

    /// The listed candidate that applies whenever `candidate` does.
    pub(super) fn equivalent(&self, candidate: &Candidate) -> Option<&Candidate> {
        (self.candidates.iter()).find(|listed| listed.has_same_conditions(candidate))
    }

    /// Whether the output of `candidate` was withdrawn. A candidate without a
    /// usable manifest counts as well if its conditions had a conflict.
    pub(super) fn has_withdrawn(
        &self,
        candidate: &Candidate,
        output: &mut FindOutput<'_>,
    ) -> CargoResult<bool> {
        if self.withdrawn.is_empty() {
            return Ok(false);
        }
        let conditions = candidate.conditions();
        let mut records = (self.withdrawn.iter())
            .filter(|record| record.conditions == conditions)
            .peekable();
        if records.peek().is_none() {
            return Ok(false);
        }
        let output = output(candidate.entry)?;
        Ok(output.is_none_or(|output| records.any(|record| record.output == output)))
    }

    /// Remove withdrawn outputs that a client without these records added.
    pub(super) fn discard_withdrawn(&mut self, output: &mut FindOutput<'_>) -> CargoResult<()> {
        if !self.has_records() {
            return Ok(());
        }
        let mut usable = Vec::with_capacity(self.candidates.len());
        for candidate in std::mem::take(&mut self.candidates) {
            if !self.has_withdrawn(&candidate, output)? {
                usable.push(candidate);
            }
        }
        self.candidates = usable;
        Ok(())
    }

    /// Whether a reader gains nothing from the addition of `candidate`, since
    /// its output is already listed or was withdrawn.
    pub(super) fn accounts_for(
        &self,
        candidate: &Candidate,
        output: &mut FindOutput<'_>,
    ) -> CargoResult<bool> {
        Ok(match self.equivalent(candidate) {
            Some(listed) if listed.entry == candidate.entry => true,
            Some(listed) => {
                let listed = output(listed.entry)?;
                listed.is_some() && listed == output(candidate.entry)?
            }
            None => false,
        } || self.has_withdrawn(candidate, output)?)
    }

    /// Withdraw the outputs that `other` has withdrawn as well. Those that were
    /// not known here count as the newest.
    pub(super) fn add_records(&mut self, other: &Index) {
        let unknown: Vec<_> = (other.withdrawn.iter())
            .filter(|record| !self.withdrawn.contains(record))
            .copied()
            .collect();
        self.withdrawn.splice(0..0, unknown);
        self.withdrawn.truncate(MAX_WITHDRAWN);
    }

    /// Keep only the records of withdrawn outputs that `known` does not have.
    pub(super) fn retain_new_records(&mut self, known: &Index) {
        (self.withdrawn).retain(|record| !known.withdrawn.contains(record));
    }

    pub(super) fn has_records(&self) -> bool {
        !self.withdrawn.is_empty()
    }

    /// Of two manifests with the same output, keep the newer one, because the
    /// caller can still have to upload it.
    pub(super) fn merge_newer_with_limit(
        self,
        newer: Index,
        limit: usize,
        output: &mut FindOutput<'_>,
    ) -> CargoResult<Index> {
        self.merge_with_limit(newer, limit, output, |_| false)
    }

    /// Only full downloads can replace an equivalent local archive. Keep
    /// local ordering and diagnostics in every other case. Partial downloads
    /// must never displace a complete entry in the persistent index.
    pub(super) fn merge_downloaded(self, local: Index, store: &Store) -> CargoResult<Index> {
        self.merge_with_limit(
            local,
            MAX_CANDIDATES,
            &mut |entry| store.output(entry),
            |entry| {
                matches!(
                    store.load_manifest::<ManifestFiles>(entry),
                    LoadedManifest::Found(_, files) if !files.local_rlib_v1.is_empty()
                )
            },
        )
    }

    fn merge_with_limit(
        mut self,
        newer: Index,
        limit: usize,
        output: &mut FindOutput<'_>,
        replace_equivalent: impl Fn(ContentHash) -> bool,
    ) -> CargoResult<Index> {
        let mut merged = newer;
        self.add_records(&merged);
        merged.withdrawn = self.withdrawn;
        merged.candidates.append(&mut self.candidates);
        merged.discard_withdrawn(output)?;
        for candidate in std::mem::take(&mut merged.candidates) {
            let equivalent = (merged.candidates.iter())
                .position(|listed| listed.has_same_conditions(&candidate));
            let Some(position) = equivalent else {
                merged.candidates.push(candidate);
                continue;
            };
            let listed = merged.candidates[position].entry;
            if listed == candidate.entry {
                continue;
            }
            match (output(listed)?, output(candidate.entry)?) {
                (None, _) => merged.candidates[position] = candidate,
                (Some(listed), Some(other)) if listed != other => {
                    tracing::warn!("inconsistent outputs for identical shared storage inputs");
                    let conditions = candidate.conditions();
                    let records = [listed, other].map(|output| Withdrawn { conditions, output });
                    merged.withdrawn.splice(0..0, records);
                    merged.candidates.remove(position);
                }
                (Some(_), Some(_)) if replace_equivalent(listed) => {
                    merged.candidates[position] = candidate;
                }
                _ => {}
            }
        }
        merged.withdrawn.truncate(MAX_WITHDRAWN);
        let limit = limit.min(MAX_CANDIDATES - usize::from(merged.has_records()));
        merged.candidates.truncate(limit);
        Ok(merged)
    }
}

pub(crate) fn decode_index(bytes: &[u8]) -> CargoResult<Index> {
    ensure!(bytes.len() as u64 <= MAX_INDEX, "oversized index");
    validate_index(serde_json::from_slice(bytes)?)
}

fn validate_index(WireIndex::Current { candidates }: WireIndex) -> CargoResult<Index> {
    ensure!(candidates.len() <= MAX_CANDIDATES, "too many candidates");
    for (i, candidate) in candidates.iter().enumerate() {
        ensure!(
            candidate
                .files
                .windows(2)
                .all(|pair| pair[0].path < pair[1].path)
                && candidate
                    .env
                    .windows(2)
                    .all(|pair| pair[0].name < pair[1].name),
            "unordered or duplicate conditions"
        );
        ensure!(
            !candidates[..i]
                .iter()
                .any(|prior| prior.has_same_conditions(candidate)),
            "ambiguous candidate conditions"
        );
    }
    let mut index = Index::default();
    for candidate in candidates {
        match Withdrawn::decode(&candidate) {
            Some(records) => index.withdrawn.extend(records),
            None => index.candidates.push(candidate),
        }
    }
    Ok(index)
}

#[derive(Serialize, Deserialize)]
enum ManifestSchema {
    #[serde(rename = "cargo.manifest.v1")]
    Current,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest<T> {
    schema: ManifestSchema,
    payload: T,
}

pub(super) fn encode_manifest<T: Serialize>(payload: &T) -> CargoResult<Vec<u8>> {
    Ok(serde_json::to_vec(&Manifest {
        schema: ManifestSchema::Current,
        payload,
    })?)
}

#[derive(Debug, thiserror::Error)]
#[error("oversized manifest")]
pub(super) struct OversizedManifest;

pub(crate) fn decode_manifest<T: DeserializeOwned>(bytes: &[u8]) -> CargoResult<T> {
    ensure!(bytes.len() as u64 <= MAX_MANIFEST, OversizedManifest);
    Ok(serde_json::from_slice::<Manifest<T>>(bytes)?.payload)
}

pub(crate) enum LoadedManifest<T> {
    Missing,
    Unavailable(io::Error),
    Corrupted,
    Found(EntryPin, T),
}

#[derive(Debug)]
pub(crate) struct Store {
    pub(crate) observer: Option<super::analysis::Sink>,
    pub(crate) layout: SharedStorageLayout,
    pub(super) pin: EntryPin,
    health: Recorder,
    #[cfg(target_os = "linux")]
    objects: Option<File>,
    copies: Copies,
}

impl Store {
    pub(crate) fn open(root: &Path) -> CargoResult<Self> {
        Self::open_with_health(root, &Recorder::default())
    }

    pub(crate) fn open_with_health(root: &Path, health: &Recorder) -> CargoResult<Self> {
        paths::create_dir_all(root)?;
        let layout = SharedStorageLayout::new(root);
        check_directory(&layout.root)?;
        let pin = Arc::new(locking::lock(
            &layout.gc_lock,
            crate::util::flock::lock_shared,
        )?);
        for dir in [
            &layout.objects,
            &layout.manifests,
            &layout.index,
            layout.index_locks.parent().unwrap(),
            &layout.index_locks,
            &layout.staging,
        ] {
            paths::create_dir_all(dir)?;
            check_directory(dir)?;
        }
        #[cfg(target_os = "linux")]
        let objects = {
            use std::os::unix::fs::OpenOptionsExt;
            File::options()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&layout.objects)
                .ok()
        };
        Ok(Self {
            #[cfg(target_os = "linux")]
            objects,
            copies: Copies::default(),
            layout,
            pin,
            health: health.clone(),
            observer: None,
        })
    }

    pub(crate) fn pin(&self, _hash: ContentHash) -> io::Result<EntryPin> {
        Ok(self.pin.clone())
    }

    /// Check a bounded source snapshot before handing it to the consumer.
    pub(super) fn read_object(&self, hash: ContentHash, limit: u64) -> Option<Vec<u8>> {
        let path = self.layout.object_path(hash);
        let bytes = read_limited(&path, limit)
            .inspect_err(|err| self.object_read_error(err))
            .ok()?;
        self.matches_object(hash, ContentHash::of_bytes(&bytes))
            .then_some(bytes)
    }

    fn matches_object(&self, expected: ContentHash, actual: ContentHash) -> bool {
        if actual != expected {
            self.health.record(|h| h.object_corruptions += 1);
            return false;
        }
        true
    }

    pub(crate) fn object_present(&self, hash: ContentHash) -> bool {
        self.verify_object(hash).unwrap_or(false)
    }

    /// Distinguish a digest mismatch from a transient failure to read.
    pub(super) fn verify_object(&self, hash: ContentHash) -> io::Result<bool> {
        self.open_object(hash)
            .and_then(|(file, size, _)| {
                let hasher = hash_for_verification(file, size)
                    .inspect_err(|err| self.object_read_error(err))?;
                if hasher.count() != size {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(ContentHash::from_blake3(hasher.finalize()))
            })
            .map(|actual| self.matches_object(hash, actual))
    }

    fn open_object(&self, hash: ContentHash) -> io::Result<(File, u64, Option<DirectPaths<'_>>)> {
        #[cfg(target_os = "linux")]
        if let Some(objects) = &self.objects
            && let Some(result) = open_pinned(objects, hash)
        {
            return result
                .map(|(file, len)| {
                    #[cfg(target_env = "gnu")]
                    let paths = Some(DirectPaths {
                        objects,
                        _worker: std::marker::PhantomData,
                    });
                    #[cfg(not(target_env = "gnu"))]
                    let paths = None;
                    (file, len, paths)
                })
                .inspect_err(|err| self.object_read_error(err));
        }
        let path = self.layout.object_path(hash);
        check_partition(&path)
            .and_then(|()| open_regular(&path))
            .and_then(|file| {
                let len = file.metadata()?.len();
                Ok((file, len, None))
            })
            .inspect_err(|err| self.object_read_error(err))
    }

    fn object_read_error(&self, err: &io::Error) {
        self.health.record(|h| match err.kind() {
            io::ErrorKind::NotFound => h.missing_objects += 1,
            _ => h.read_failures += 1,
        });
    }

    pub(crate) fn store_object(&self, src: &Path, hash: ContentHash) -> CargoResult<StoredObject> {
        self.install_object(src, hash)
            .inspect_err(|_| self.health.record(|h| h.write_failures += 1))
    }

    fn install_object(&self, src: &Path, hash: ContentHash) -> CargoResult<StoredObject> {
        let metadata = src.symlink_metadata()?;
        ensure!(metadata.is_file(), "expected regular file");
        self.insert_object(hash, || {
            let mut staged = self.stage()?;
            // These files may have just been written. A kernel copy can
            // force writeback before sharing blocks. Stream them into our
            // private file and retain insert_object's verification on disk.
            let copied = stream_file(
                open_regular(src)?,
                metadata.len(),
                staged.as_file_mut(),
                "capture",
            )?;
            ensure!(
                copied.count() == metadata.len()
                    && ContentHash::from_blake3(copied.finalize()) == hash,
                "storage source changed"
            );
            Ok(staged)
        })?;
        Ok(StoredObject {
            file: StoredFile::new(hash, &metadata),
            pin: self.pin.clone(),
        })
    }

    /// Share the conflict and repair checks between hash-first capture
    /// and insertion from a private, already hashed stream.
    fn insert_object(
        &self,
        hash: ContentHash,
        stage: impl FnOnce() -> CargoResult<tempfile::NamedTempFile>,
    ) -> CargoResult<()> {
        let dst = self.layout.object_path(hash);
        create_partition(&dst)?;
        let existing = match file_hash(&dst) {
            Ok(actual) => Some(actual),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if existing != Some(hash) {
            if existing.is_some() {
                self.health.record(|h| h.object_corruptions += 1);
            }
            let staged = stage()?;
            if let Some(damaged) = existing {
                // Replace only a known bad regular file. An atomic rename
                // leaves any build hard-linked to the old inode untouched.
                if file_hash(&dst)? == damaged {
                    staged.into_temp_path().persist(&dst)?;
                    self.health.record(|h| h.object_repairs += 1);
                }
            } else {
                install(staged, &dst)?;
            }
            ensure!(file_hash(&dst)? == hash, "invalid stored object");
        }
        Ok(())
    }

    /// On an expected cold miss, hash while reading the source exactly
    /// once. Keep the ordinary post-install check, including for races.
    #[cfg(target_os = "linux")]
    pub(super) fn stream_object(&self, source: File, size: u64) -> CargoResult<ContentHash> {
        let mut staged = self.stage()?;
        let hash = stream_file(source, size, staged.as_file_mut(), "capture")?;
        ensure!(hash.count() == size, "virtual snapshot source changed");
        let hash = ContentHash::from_blake3(hash.finalize());
        self.insert_object(hash, || Ok(staged))?;
        Ok(hash)
    }

    /// Small members fit in the capture buffer. A hit needs no staging
    /// file and a miss never needs a second read of the source.
    pub(super) fn store_buffer(&self, hash: ContentHash, bytes: &[u8]) -> CargoResult<()> {
        self.insert_object(hash, || {
            let mut staged = self.stage()?;
            staged.write_all(bytes)?;
            Ok(staged)
        })
    }

    fn stage(&self) -> io::Result<tempfile::NamedTempFile> {
        check_directory(&self.layout.staging)?;
        tempfile::NamedTempFile::new_in(&self.layout.staging)
    }

    /// Callers supply a fresh private destination. Hash the independent copy
    /// before installation because a build may have hard links to the source.
    pub(crate) fn materialize_object(&self, file: &StoredFile, dst: &Path) -> CargoResult<u64> {
        self.materialize_with(file, dst, |out| {
            let (source, len, _) = self.open_object(file.hash)?;
            let (hasher, _) = self
                .copies
                .materialize_and_hash(source, len, out)
                .inspect_err(|_| self.health.record(|h| h.read_failures += 1))?;
            Ok(hasher)
        })
    }

    pub(super) fn materialize_with(
        &self,
        file: &StoredFile,
        dst: &Path,
        populate: impl FnOnce(&mut File) -> CargoResult<blake3::Hasher>,
    ) -> CargoResult<u64> {
        let parent = dst.parent().unwrap();
        paths::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        let hasher = populate(tmp.as_file_mut())?;
        ensure!(
            self.matches_object(file.hash, ContentHash::from_blake3(hasher.finalize())),
            "invalid stored object"
        );
        let tmp = tmp.into_temp_path();
        #[cfg(unix)]
        if let Some(mode) = file.mode {
            use std::os::unix::fs::PermissionsExt;
            ensure!(mode <= 0o777, "invalid stored mode");
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
            #[cfg(target_os = "linux")]
            if mode & 0o111 != 0 {
                locking::ensure_no_writers(&File::open(&tmp)?)?;
            }
        }
        tmp.persist_noclobber(dst)?;
        Ok(hasher.count())
    }

    /// A complete validated tree is built in an empty private directory and
    /// renamed as a unit. Avoid a second temporary and rename per member.
    /// Unlike materialize_object, a failed member may leave an invalid file
    /// behind, so the caller must discard the whole staging directory.
    /// Return the verified length and whether a kernel clone or range copy
    /// succeeded. Range copies need not share physical blocks.
    #[cfg(target_os = "linux")]
    pub(super) fn populate_member(
        &self,
        file: &StoredFile,
        dst: &Path,
        modified: std::time::SystemTime,
    ) -> CargoResult<(u64, bool)> {
        self.populate_private(file, dst, Some(modified))
            .map(|(len, copied, _)| (len, copied))
    }

    /// Compiler outputs are also staged as a unit. Preserve their ordinary
    /// creation timestamps, and retain the portable path for modeless files.
    pub(super) fn populate_output(
        &self,
        file: &StoredFile,
        dst: &Path,
    ) -> CargoResult<(u64, Option<DirectPaths<'_>>)> {
        #[cfg(target_os = "linux")]
        if file.mode.is_some() {
            return self
                .populate_private(file, dst, None)
                .map(|(len, _, paths)| (len, paths));
        }
        self.materialize_object(file, dst).map(|len| (len, None))
    }

    #[cfg(target_os = "linux")]
    fn populate_private(
        &self,
        file: &StoredFile,
        dst: &Path,
        modified: Option<std::time::SystemTime>,
    ) -> CargoResult<(u64, bool, Option<DirectPaths<'_>>)> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mode = file
            .mode
            .filter(|m| *m <= 0o777)
            .ok_or_else(|| anyhow::anyhow!("invalid stored mode"))?;
        let (source, len, paths) = self.open_object(file.hash)?;
        let mut output = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(dst)?;
        let (hash, kernel_copy) = self
            .copies
            .materialize_and_hash(source, len, &mut output)
            .inspect_err(|_| self.health.record(|h| h.read_failures += 1))?;
        ensure!(
            self.matches_object(file.hash, ContentHash::from_blake3(hash.finalize())),
            "invalid stored object"
        );
        if let Some(modified) = modified {
            output.set_modified(modified)?;
        }
        // Respect the exact snapshot mode even when a umask or an
        // inherited ACL filtered it at creation.
        if output.metadata()?.permissions().mode() & 0o7777 != mode {
            output.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        drop(output);
        if mode & 0o111 != 0 {
            locking::ensure_no_writers(&File::open(dst)?)?;
        }
        Ok((len, kernel_copy, paths))
    }

    pub(crate) fn write_manifest<T: Serialize>(
        &self,
        manifest: &T,
    ) -> CargoResult<(ContentHash, EntryPin)> {
        self.install_manifest(manifest)
            .inspect_err(|_| self.health.record(|h| h.write_failures += 1))
    }

    fn install_manifest<T: Serialize>(&self, manifest: &T) -> CargoResult<(ContentHash, EntryPin)> {
        let bytes = encode_manifest(manifest)?;
        let _: ManifestFiles = decode_manifest(&bytes)?;
        let hash = ContentHash::of_bytes(&bytes);
        let path = self.layout.manifest_path(hash);
        create_partition(&path)?;
        // A torn manifest must not poison a key permanently. Only a successful
        // read of a different regular file justifies replacing it. In particular,
        // leave links and I/O errors alone. Compare at most one extra byte.
        let matches = || -> io::Result<bool> {
            let mut existing = Vec::with_capacity(bytes.len() + 1);
            open_regular(&path)?
                .take(bytes.len() as u64 + 1)
                .read_to_end(&mut existing)?;
            Ok(existing == bytes)
        };
        enum Installation {
            New,
            Repair,
        }
        let installation = match matches() {
            Ok(true) => return Ok((hash, self.pin.clone())),
            Ok(false) => {
                self.health.record(|h| h.manifest_corruptions += 1);
                Installation::Repair
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Installation::New,
            Err(e) => return Err(e.into()),
        };
        let mut staged = self.stage()?;
        staged.write_all(&bytes)?;
        match installation {
            Installation::New => install(staged, &path)?,
            Installation::Repair if !matches()? => {
                staged.into_temp_path().persist(&path)?;
                self.health.record(|h| h.manifest_repairs += 1);
            }
            Installation::Repair => {}
        }
        ensure!(
            read_limited(&path, MAX_MANIFEST)? == bytes,
            "stored manifest changed"
        );
        Ok((hash, self.pin.clone()))
    }

    pub(crate) fn load_manifest<T: DeserializeOwned>(
        &self,
        hash: ContentHash,
    ) -> LoadedManifest<T> {
        match read_limited(&self.layout.manifest_path(hash), MAX_MANIFEST) {
            Ok(bytes) if ContentHash::of_bytes(&bytes) == hash => match decode_manifest(&bytes) {
                Ok(manifest) => LoadedManifest::Found(self.pin.clone(), manifest),
                Err(_) => {
                    self.health.record(|h| h.read_failures += 1);
                    LoadedManifest::Corrupted
                }
            },
            Ok(_) => {
                self.health.record(|h| h.manifest_corruptions += 1);
                LoadedManifest::Corrupted
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.health.record(|h| h.missing_manifests += 1);
                LoadedManifest::Missing
            }
            Err(e) => {
                self.health.record(|h| h.read_failures += 1);
                match e.kind() {
                    io::ErrorKind::InvalidData => LoadedManifest::Corrupted,
                    _ => LoadedManifest::Unavailable(e),
                }
            }
        }
    }

    /// What a manifest provides, or `None` if it is missing or damaged.
    pub(super) fn output(&self, entry: ContentHash) -> CargoResult<Option<OutputDigest>> {
        match self.load_manifest::<ManifestOutput>(entry) {
            LoadedManifest::Found(_, manifest) => manifest.digest().map(Some),
            LoadedManifest::Missing | LoadedManifest::Corrupted => Ok(None),
            LoadedManifest::Unavailable(error) => Err(error.into()),
        }
    }

    pub(super) fn current_index(&self, key: LookupKey) -> CargoResult<Index> {
        match read_limited(&self.layout.index_entry(key), MAX_INDEX) {
            Ok(bytes) => {
                let mut index = decode_index(&bytes)
                    .inspect_err(|_| self.health.record(|h| h.invalid_indexes += 1))?;
                index.discard_withdrawn(&mut |entry| self.output(entry))?;
                Ok(index)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Index::default()),
            Err(e) => {
                self.health.record(|h| h.read_failures += 1);
                Err(e.into())
            }
        }
    }

    pub(crate) fn read_index(&self, key: LookupKey) -> Index {
        self.current_index(key).unwrap_or_default()
    }

    pub(super) fn lock_index(&self, key: LookupKey) -> CargoResult<locking::StorageLock> {
        let path = self.layout.index_lock(key);
        check_directory(self.layout.index_locks.parent().unwrap())?;
        create_partition(&path)?;
        Ok(locking::lock(&path, crate::util::flock::lock_exclusive)?)
    }

    pub(super) fn edit_index(
        &self,
        key: LookupKey,
        edit: impl FnOnce(Index) -> CargoResult<Index>,
    ) -> CargoResult<()> {
        self.edit_index_and_read(key, edit).map(drop)
    }

    /// Return the validated contents of this write, even if another writer
    /// updates the index before the caller can observe it on disk.
    pub(super) fn edit_index_and_read(
        &self,
        key: LookupKey,
        edit: impl FnOnce(Index) -> CargoResult<Index>,
    ) -> CargoResult<Index> {
        self.write_index(key, edit)
            .inspect_err(|_| self.health.record(|h| h.write_failures += 1))
    }

    fn write_index(
        &self,
        key: LookupKey,
        edit: impl FnOnce(Index) -> CargoResult<Index>,
    ) -> CargoResult<Index> {
        let _lock = self.lock_index(key)?;
        let index = edit(self.current_index(key)?)?;
        let (bytes, wire) = index.encode_with_limit(MAX_INDEX)?;
        let committed = validate_index(wire)?;
        let path = self.layout.index_entry(key);
        create_partition(&path)?;
        let mut staged = self.stage()?;
        staged.write_all(&bytes)?;
        staged.persist(&path)?;
        Ok(committed)
    }

    pub(crate) fn update_index_with_limit(
        &self,
        key: LookupKey,
        candidate: Candidate,
        max_candidates: usize,
    ) -> CargoResult<()> {
        let LoadedManifest::Found(_, manifest) =
            self.load_manifest::<ManifestFiles>(candidate.entry)
        else {
            bail!("missing or invalid shared manifest")
        };
        for hash in manifest.objects() {
            ensure!(
                self.object_present(hash),
                "missing or invalid shared object"
            );
        }
        self.edit_index(key, |current| {
            current.merge_newer_with_limit(
                Index::new(vec![candidate]),
                max_candidates,
                &mut |entry| self.output(entry),
            )
        })
    }

    pub(crate) fn update_index(&self, key: LookupKey, candidate: Candidate) -> CargoResult<()> {
        self.update_index_with_limit(key, candidate, MAX_CANDIDATES)
    }

    pub(crate) fn prune_candidates(&self, key: LookupKey, dead: &[Candidate]) {
        if !dead.is_empty() {
            let _ = self.edit_index(key, |mut current| {
                current.candidates.retain(|c| !dead.contains(c));
                Ok(current)
            });
        }
    }

    pub(crate) fn touch_index(&self, key: LookupKey) {
        let path = self.layout.index_entry(key);
        if let Ok(file) = check_partition(&path).and_then(|()| open_regular(&path)) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
}

/// Evidence that this worker opened a pinned object with openat2 and procfs.
/// Keep the same directory descriptor and syscall flags. A sandbox may block
/// this syscall on other threads. Each lookup still resolves the whole path.
pub(crate) struct DirectPaths<'a> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    objects: &'a File,
    _worker: std::marker::PhantomData<(&'a (), *const ())>,
}

impl DirectPaths<'_> {
    pub(crate) fn is_direct(&self, path: &Path) -> bool {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            let bytes = path.as_os_str().as_encoded_bytes();
            let Some(parts) = bytes.strip_prefix(b"/") else {
                return false;
            };
            if parts
                .split(|&b| b == b'/')
                .any(|s| matches!(s, b"" | b"." | b".."))
            {
                return false;
            }
            // Absolute paths ignore the directory descriptor. Reject links
            // in every component, including the final name.
            std::ffi::CString::new(bytes)
                .is_ok_and(|name| open_no_links(self.objects, &name).is_ok())
        }
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        {
            let _ = path;
            false
        }
    }
}

#[cfg(target_os = "linux")]
fn open_no_links(objects: &File, path: &std::ffi::CStr) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};

    // SAFETY: open_how is a plain integer structure. Unused fields must
    // be zero. The path, options and directory are live for the syscall.
    let fd = unsafe {
        let mut how: libc::open_how = std::mem::zeroed();
        how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
        how.resolve = libc::RESOLVE_NO_SYMLINKS;
        libc::syscall(
            libc::SYS_openat2,
            objects.as_raw_fd(),
            path.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat2 returns a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd as _) })
}

/// Resolve both components under the directory held for this store's GC
/// pin. O_PATH lets us check the inode before opening a possible device.
/// Reopen that exact inode, even if a writer replaces its name. Use the
/// portable checked path when openat2 or procfs is unavailable.
#[cfg(target_os = "linux")]
fn open_pinned(objects: &File, hash: ContentHash) -> Option<io::Result<(File, u64)>> {
    use std::os::fd::AsRawFd;

    let hex = hash.to_hex();
    let (prefix, name) = hex.as_str().split_at(2);
    let path = std::ffi::CString::new(format!("{prefix}/{name}")).unwrap();
    let pin = match open_no_links(objects, &path) {
        Ok(pin) => pin,
        Err(error) => {
            return match error.raw_os_error() {
                Some(libc::ENOSYS | libc::EPERM | libc::EINVAL) => None,
                _ => Some(Err(error)),
            };
        }
    };
    let meta = match pin.metadata() {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Some(Err(io::ErrorKind::InvalidData.into())),
        Err(error) => return Some(Err(error)),
    };
    match File::open(format!("/proc/self/fd/{}", pin.as_raw_fd())) {
        Ok(file) => Some(Ok((file, meta.len()))),
        Err(_) => None,
    }
}

fn create_partition(path: &Path) -> io::Result<()> {
    let partition = path.parent().unwrap();
    check_directory(partition.parent().unwrap())?;
    match fs::create_dir(partition) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => check_directory(partition),
        Err(e) => Err(e),
    }
}

/// The caller must verify the destination before using it, including when
/// another writer installed its own version while we were staging.
fn install(staged: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    let temp = staged.into_temp_path();
    match temp.persist_noclobber(path) {
        Ok(()) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error),
    }
}

/// Hints affect only how to copy. Mount IDs can be reused, so always
/// verify the independent file and limit hints to the store's lifetime.
#[derive(Default, Debug)]
struct Copies {
    #[cfg(target_os = "linux")]
    hints: std::sync::Mutex<BTreeMap<(u64, u64), Method>>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Clone,
    Range,
    Stream,
}

impl Copies {
    fn materialize_and_hash(
        &self,
        source: File,
        len: u64,
        destination: &mut File,
    ) -> io::Result<(blake3::Hasher, bool)> {
        #[cfg(target_os = "linux")]
        let cloned = len >= 128 * 1024
            && !recent_zfs_write(&source)
            && self.clone_contents(&source, destination, len)?;
        #[cfg(not(target_os = "linux"))]
        let cloned = false;
        let hash = if cloned {
            // Hash the actual private copy. A build can still have a
            // writable hard link to the source.
            copy_and_hash(
                destination.take(len.saturating_add(1)),
                io::sink(),
                &mut [0; 64 * 1024],
            )?
        } else {
            stream_file(source, len, destination, "restore")?
        };
        if hash.count() != len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "storage object size changed",
            ));
        }
        Ok((hash, cloned))
    }

    /// ZFS datasets in the same pool can share blocks via copy_file_range
    /// despite EXDEV from FICLONE. Only remember capability errors.
    #[cfg(target_os = "linux")]
    fn clone_contents(
        &self,
        mut source: &File,
        mut destination: &File,
        len: u64,
    ) -> io::Result<bool> {
        use std::io::Seek;

        let pair = mount_id(source).zip(mount_id(destination));
        let mut method = pair
            .and_then(|key| self.hints.lock().unwrap().get(&key).copied())
            .unwrap_or(Method::Clone);
        loop {
            let start = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
            let result = match method {
                Method::Clone => reflink(source, destination),
                Method::Range => copy_range(source, destination, len),
                Method::Stream => return Ok(false),
            };
            if let Some(start) = start {
                tracing::trace!(
                    ?pair,
                    ?method,
                    len,
                    ?result,
                    us = start.elapsed().as_micros(),
                    "copying storage object"
                );
            }
            destination.rewind()?;
            let Err(error) = result else {
                return Ok(true);
            };
            // Failed attempts can advance both offsets and leave a prefix
            // behind, including on errors other than EXDEV.
            source.rewind()?;
            destination.set_len(0)?;
            method = match error.raw_os_error() {
                Some(libc::EXDEV) if method == Method::Clone => Method::Range,
                Some(libc::EXDEV | libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS) => {
                    Method::Stream
                }
                _ => return Ok(false),
            };
            if let Some(key) = pair {
                let mut hints = self.hints.lock().unwrap();
                if hints.len() < 16 || hints.contains_key(&key) {
                    hints.insert(key, method);
                }
            }
        }
    }
}

/// Sharing dirty blocks on ZFS can force synchronous writeback on the
/// critical path, even for small files. Prefer the single-pass stream for
/// roughly one transaction group after a write. Age is only a performance
/// hint. Both paths verify the bytes before publishing the private file.
#[cfg(target_os = "linux")]
pub(crate) fn recent_zfs_write(source: &File) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(modified) = source.metadata().and_then(|meta| meta.modified()) else {
        return false;
    };
    if !recent_write(modified, std::time::SystemTime::now()) {
        return false;
    }
    const ZFS: u32 = 0x2fc12fc1;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: source stays open and fstatfs initializes stat on success.
    unsafe {
        libc::fstatfs(source.as_raw_fd(), stat.as_mut_ptr()) == 0
            && stat.assume_init().f_type as u32 == ZFS
    }
}

#[cfg(target_os = "linux")]
fn recent_write(modified: std::time::SystemTime, now: std::time::SystemTime) -> bool {
    now.duration_since(modified)
        .is_ok_and(|age| age < std::time::Duration::from_secs(5))
}

/// Stop after one extra byte, so growth can be detected without chasing a
/// moving EOF. The caller checks both the copied length and the digest.
fn stream_file(
    source: File,
    len: u64,
    destination: &mut File,
    _operation: &'static str,
) -> io::Result<blake3::Hasher> {
    #[cfg(target_os = "linux")]
    let trace = tracing::enabled!(tracing::Level::TRACE).then(|| {
        let pair = mount_id(&source).zip(mount_id(destination));
        (pair, std::time::Instant::now())
    });
    // Write full 128 KiB blocks for large objects without increasing the
    // worker's stack or allocating for the common small files.
    const SMALL_BLOCK: usize = 64 * 1024;
    let source = source.take(len.saturating_add(1));
    let result = if len > SMALL_BLOCK as u64 {
        copy_and_hash(source, destination, &mut vec![0; 2 * SMALL_BLOCK])
    } else {
        copy_and_hash(source, destination, &mut [0; SMALL_BLOCK])
    };
    #[cfg(target_os = "linux")]
    if let Some((pair, start)) = trace {
        tracing::trace!(
            ?pair,
            operation = _operation,
            len,
            written = ?result.as_ref().map(|hash| hash.count()),
            us = start.elapsed().as_micros(),
            "streaming storage object"
        );
    }
    result
}

#[cfg(target_os = "linux")]
pub(crate) fn mount_id(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;

    #[cfg(target_env = "gnu")]
    {
        let mut stat = std::mem::MaybeUninit::<libc::statx>::uninit();
        // SAFETY: AT_EMPTY_PATH selects the open descriptor. On success
        // statx initializes the output, including the mask of valid fields.
        let stat = unsafe {
            if libc::syscall(
                libc::SYS_statx,
                file.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                libc::STATX_MNT_ID,
                stat.as_mut_ptr(),
            ) != 0
            {
                return None;
            }
            stat.assume_init()
        };
        (stat.stx_mask & libc::STATX_MNT_ID != 0).then_some(stat.stx_mnt_id)
    }
    #[cfg(not(target_env = "gnu"))]
    {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
        info.lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))?
            .trim()
            .parse()
            .ok()
    }
}

#[cfg(target_os = "linux")]
fn reflink(source: &File, destination: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: FICLONE takes the source descriptor by value. Both
    // descriptors stay live and the destination is a fresh private file.
    let result = unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
    if result == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

/// Copy the first `len` bytes in the kernel. This fails with `EXDEV` for two
/// file systems of different types.
#[cfg(target_os = "linux")]
fn copy_range(source: &File, destination: &File, len: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let mut remaining = len;
    while remaining > 0 {
        let count = usize::try_from(remaining).unwrap_or(usize::MAX);
        // SAFETY: Both descriptors stay live. Null offsets select and advance
        // the positions of the files.
        let copied = unsafe {
            libc::copy_file_range(
                source.as_raw_fd(),
                std::ptr::null_mut(),
                destination.as_raw_fd(),
                std::ptr::null_mut(),
                count,
                0,
            )
        };
        match u64::try_from(copied) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(copied) => remaining -= copied,
            Err(_) => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

const LARGE_READ_SIZE: usize = 256 * 1024;

/// Reduce read calls on large files without growing the worker stack
/// or sizing an allocation from an untrusted file length.
pub(super) fn large_read_buffer(size: u64) -> Option<Vec<u8>> {
    (size > 128 * 1024).then(|| vec![0; LARGE_READ_SIZE])
}

/// Read at most one byte past the expected size. The caller must check the
/// count as well as the digest to detect growth and truncation.
fn hash_for_verification(source: impl io::Read, size: u64) -> io::Result<blake3::Hasher> {
    let source = source.take(size.saturating_add(1));
    if let Some(mut buffer) = large_read_buffer(size) {
        return copy_and_hash(source, io::sink(), &mut buffer);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(source)?;
    Ok(hasher)
}

/// Hash the bytes written to a private file in the same pass that copies
/// them. Never reopen the source between verification and materialization.
pub(super) fn copy_and_hash(
    mut source: impl io::Read,
    mut output: impl io::Write,
    buffer: &mut [u8],
) -> io::Result<blake3::Hasher> {
    assert!(!buffer.is_empty());
    let mut hasher = blake3::Hasher::new();
    loop {
        let n = match source.read(buffer) {
            Ok(0) => return Ok(hasher),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        output.write_all(&buffer[..n])?;
        hasher.update(&buffer[..n]);
    }
}

pub(super) fn file_hash(path: &Path) -> io::Result<ContentHash> {
    let (file, len) = super::open_regular_with_len(path)?;
    hash_to_eof(file, len)
}

/// A file can grow after opening. Use its initial length only to decide
/// whether enough reads remain to justify allocating a larger buffer.
fn hash_to_eof(source: impl io::Read, len: u64) -> io::Result<ContentHash> {
    let hasher = if len > 2 * LARGE_READ_SIZE as u64 {
        copy_and_hash(source, io::sink(), &mut vec![0; LARGE_READ_SIZE])?
    } else {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(source)?;
        hasher
    };
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_hash_reads_to_eof_despite_length_changes() -> io::Result<()> {
        let boundary = 2 * LARGE_READ_SIZE;
        let bytes = vec![17; boundary + 37];
        let expected = ContentHash::of_bytes(&bytes);
        for hint in [0, boundary - 1, boundary, boundary + 1, usize::MAX] {
            assert_eq!(hash_to_eof(&bytes[..], hint as u64)?, expected);
        }
        Ok(())
    }

    #[test]
    fn file_hash_checks_tail_bytes_and_rejects_nonfiles() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("object");
        assert!(file_hash(&path).is_err());
        assert!(file_hash(dir.path()).is_err());

        let boundary = 2 * LARGE_READ_SIZE;
        let mut bytes = vec![17; boundary + 1];
        fs::write(&path, &bytes)?;
        let expected = ContentHash::of_bytes(&bytes);
        assert_eq!(file_hash(&path)?, expected);
        bytes[boundary] ^= 1;
        fs::write(&path, &bytes)?;
        assert_ne!(file_hash(&path)?, expected);
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(file_hash(&link).is_err());
        }
        Ok(())
    }

    #[test]
    fn verification_bounds_reads_and_retries_interruptions() -> io::Result<()> {
        struct Reader<'a> {
            bytes: &'a [u8],
            error: Option<io::ErrorKind>,
        }

        impl io::Read for Reader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if let Some(kind) = self.error.take() {
                    return Err(kind.into());
                }
                let n = buf.len().min(10_007);
                self.bytes.read(&mut buf[..n])
            }
        }

        let bytes: Vec<_> = (0..300_000).map(|n| n as u8).collect();
        for size in [
            0,
            131_071,
            131_072,
            131_073,
            262_144,
            300_000,
            300_001,
            u64::MAX,
        ] {
            let mut input = Reader {
                bytes: &bytes,
                error: Some(io::ErrorKind::Interrupted),
            };
            let hash = hash_for_verification(&mut input, size)?;
            let n = size.saturating_add(1).min(bytes.len() as u64) as usize;
            assert_eq!(input.bytes.len(), bytes.len() - n);
            assert_eq!(hash.count(), n as u64);
            assert_eq!(hash.finalize(), blake3::hash(&bytes[..n]));

            input.error = Some(io::ErrorKind::PermissionDenied);
            assert_eq!(
                hash_for_verification(input, size).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        Ok(())
    }

    #[test]
    fn verification_detects_large_object_corruption() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let mut bytes = vec![17; 300_000];
        let hash = ContentHash::of_bytes(&bytes);
        let path = store.layout.object_path(hash);
        create_partition(&path)?;
        fs::write(&path, &bytes)?;
        assert!(store.verify_object(hash)?);
        bytes[280_000] ^= 1;
        fs::write(&path, bytes)?;
        assert!(!store.verify_object(hash)?);
        Ok(())
    }

    #[test]
    fn stream_file_hashes_only_the_bounded_copy() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        let bytes: Vec<_> = (0..300_000).map(|n| n as u8).collect();
        fs::write(&source, &bytes)?;
        for len in [0, 65_536, 65_537, 131_072, 300_000, 300_001, u64::MAX] {
            let copied = stream_file(
                File::open(&source)?,
                len,
                &mut File::create(&destination)?,
                "capture",
            )?;
            let expected = &bytes[..len.saturating_add(1).min(bytes.len() as u64) as usize];
            assert_eq!(copied.count(), expected.len() as u64);
            assert_eq!(copied.finalize(), blake3::hash(expected));
            assert_eq!(fs::read(&destination)?, expected);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_range_requires_the_expected_length() {
        let dir = tempfile::tempdir().unwrap();
        let bytes: Vec<_> = (0..300_000).map(|n: u32| n as u8).collect();
        fs::write(dir.path().join("source"), &bytes).unwrap();
        let copy = |len| {
            let source = File::open(dir.path().join("source")).unwrap();
            let destination = File::create(dir.path().join("destination")).unwrap();
            copy_range(&source, &destination, len)
        };
        copy(bytes.len() as u64).unwrap();
        assert_eq!(fs::read(dir.path().join("destination")).unwrap(), bytes);
        assert_eq!(
            copy(bytes.len() as u64 + 1).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    /// The streaming fallback reads from the start after a partial clone.
    #[test]
    fn materialized_file_has_the_digest_of_its_source() {
        let dir = tempfile::tempdir().unwrap();
        for len in [0, 100, 128 * 1024, 300_000] {
            let bytes = vec![7; len];
            let path = dir.path().join("source");
            fs::write(&path, &bytes).unwrap();
            // Exercise kernel copies even on filesystems where a recent
            // write would otherwise select the streaming path.
            #[cfg(target_os = "linux")]
            File::open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
            let mut destination = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            let (hash, kernel_copy) = Copies::default()
                .materialize_and_hash(
                    File::open(&path).unwrap(),
                    len as u64,
                    destination.as_file_mut(),
                )
                .unwrap();
            assert_eq!(hash.finalize(), blake3::hash(&bytes));
            if len < 128 * 1024 {
                assert!(!kernel_copy);
            }
            assert_eq!(fs::read(destination.path()).unwrap(), bytes);
        }
    }

    #[test]
    fn restore_rejects_growth_and_short_reads() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source");
        fs::write(&path, b"abc")?;
        for len in [2, 4] {
            let mut output = tempfile::tempfile_in(dir.path())?;
            let result =
                Copies::default().materialize_and_hash(File::open(&path)?, len, &mut output);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recent_write_window() {
        use std::time::{Duration, UNIX_EPOCH};

        let now = UNIX_EPOCH + Duration::from_secs(10);
        assert!(recent_write(now, now));
        assert!(recent_write(now - Duration::from_secs(4), now));
        assert!(!recent_write(now - Duration::from_secs(5), now));
        assert!(!recent_write(now + Duration::from_secs(1), now));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn incomplete_range_restarts_stream_at_zero() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source");
        let bytes = vec![9; 128 * 1024];
        fs::write(&path, &bytes)?;
        let source = File::open(&path)?;
        source.set_modified(std::time::UNIX_EPOCH)?;
        assert!(!recent_zfs_write(&source));
        let mut output = tempfile::tempfile_in(dir.path())?;
        let Some(pair) = mount_id(&source).zip(mount_id(&output)) else {
            return Ok(());
        };
        let copies = Copies::default();
        copies.hints.lock().unwrap().insert(pair, Method::Range);
        // Request one byte too many. Even after an incomplete kernel
        // copy the fallback writes exactly one copy before rejecting it.
        let result = copies.materialize_and_hash(source, bytes.len() as u64 + 1, &mut output);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(output.metadata()?.len(), bytes.len() as u64);
        Ok(())
    }

    fn candidate(condition: u8, output: u8) -> Candidate {
        Candidate {
            request: Some(ContentHash::of_bytes(&[condition])),
            ..Candidate::unconditional(ContentHash::of_bytes(&[output]))
        }
    }

    #[test]
    fn health_separates_missing_damaged_and_unreadable_records() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let recorder = Recorder::default();
        let hash = ContentHash::of_bytes(b"stored");
        let disabled = Store::open_with_health(dir.path(), &recorder)?;
        recorder.enable();
        let store = Store::open_with_health(dir.path(), &recorder)?;
        assert!(!disabled.object_present(hash));
        assert!(!store.object_present(hash));
        assert!(matches!(
            store.load_manifest::<ManifestFiles>(hash),
            LoadedManifest::Missing
        ));
        let key = LookupKey::from_hash(hash);
        assert!(store.read_index(key).candidates.is_empty());
        let index = store.layout.index_entry(key);
        create_partition(&index)?;
        fs::write(index, b"unsupported")?;
        assert!(store.read_index(key).candidates.is_empty());

        let src = dir.path().join("input");
        fs::write(&src, b"stored")?;
        let object = store.store_object(&src, hash)?;
        assert_eq!(store.read_object(hash, 6).unwrap(), b"stored");
        fs::write(store.layout.object_path(hash), b"bad")?;
        assert!(store.read_object(hash, 6).is_none());
        assert!(
            store
                .materialize_object(&object.file, &dir.path().join("copy"))
                .is_err()
        );
        store.store_object(&src, hash)?;
        assert!(store.object_present(hash));
        assert!(
            store
                .store_object(&src, ContentHash::of_bytes(b"other"))
                .is_err()
        );

        let manifest = serde_json::json!({"files":{}});
        let (id, _pin) = store.write_manifest(&manifest)?;
        // Correct digest but incompatible payload type.
        assert!(matches!(
            store.load_manifest::<u64>(id),
            LoadedManifest::Corrupted
        ));
        fs::write(store.layout.manifest_path(id), b"bad")?;
        assert!(matches!(
            store.load_manifest::<ManifestFiles>(id),
            LoadedManifest::Corrupted
        ));
        store.write_manifest(&manifest)?;

        let counts = recorder.take();
        assert_eq!(counts.missing_objects, 1);
        assert_eq!(counts.missing_manifests, 1);
        assert_eq!(counts.invalid_indexes, 1);
        assert_eq!(counts.object_corruptions, 3);
        assert_eq!(counts.object_repairs, 1);
        assert_eq!(counts.manifest_corruptions, 2);
        assert_eq!(counts.manifest_repairs, 1);
        assert_eq!(counts.write_failures, 1);
        assert_eq!(counts.read_failures, 1);
        assert_eq!(recorder.take().object_corruptions, 0);
        Ok(())
    }

    #[test]
    fn materialization_respects_destination_filesystem_aliases() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("store"))?;
        let src = dir.path().join("source");
        fs::write(&src, b"stored")?;
        let object = store.store_object(&src, ContentHash::of_bytes(b"stored"))?;
        // Probe the actual volume. Case sensitivity and Unicode normalization
        // can differ between two volumes mounted on the same host.
        for (existing, requested) in [
            ("File", "file"),
            ("caf\u{e9}", "cafe\u{301}"),
            ("identical", "identical"),
        ] {
            let original = dir.path().join(existing);
            let target = dir.path().join(requested);
            fs::write(&original, b"keep")?;
            let alias = target.try_exists()?;
            let result = store.materialize_object(&object.file, &target);
            if alias {
                assert!(result.is_err());
            } else {
                result?;
                assert_eq!(fs::read(target)?, b"stored");
            }
            assert_eq!(fs::read(original)?, b"keep");
        }
        Ok(())
    }

    #[test]
    fn materialization_verifies_an_independent_copy() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store")).unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("output");
        let bytes = vec![9; 128 * 1024 + 1];
        fs::write(&src, &bytes).unwrap();
        let hash = ContentHash::of_bytes(&bytes);
        let object = store.store_object(&src, hash).unwrap();
        store.materialize_object(&object.file, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), bytes);
        fs::write(&dst, "edited").unwrap();
        assert_eq!(fs::read(store.layout.object_path(hash)).unwrap(), bytes);
        fs::write(&dst, &bytes).unwrap();
        fs::write(store.layout.object_path(hash), vec![2; bytes.len()]).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), bytes);
        let other = dir.path().join("other");
        assert!(store.materialize_object(&object.file, &other).is_err());
        assert!(!other.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn private_outputs_are_verified_and_independent() -> CargoResult<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let store = Store::open(root.path())?;
        let bytes = vec![7; 256 * 1024];
        let hash = ContentHash::of_bytes(&bytes);
        store.store_buffer(hash, &bytes)?;
        let file = StoredFile {
            hash,
            mode: Some(0o755),
        };
        let private = tempfile::tempdir_in(root.path())?;
        let output = private.path().join("output");
        assert_eq!(store.populate_output(&file, &output)?.0, bytes.len() as u64);
        assert_eq!(output.metadata()?.permissions().mode() & 0o7777, 0o755);
        assert!(store.populate_output(&file, &output).is_err());
        fs::write(store.layout.object_path(hash), vec![8; bytes.len()])?;
        assert_eq!(fs::read(output)?, bytes);
        assert!(
            store
                .populate_output(&file, &private.path().join("bad"))
                .is_err()
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn private_members_keep_exact_modes_and_never_replace_names() -> CargoResult<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let store = Store::open(root.path())?;
        let hash = ContentHash::of_bytes(b"member");
        store.store_buffer(hash, b"member")?;
        for mode in [0o400, 0o644, 0o777] {
            let file = StoredFile {
                hash,
                mode: Some(mode),
            };
            let dst = root.path().join(mode.to_string());
            assert_eq!(
                store.populate_member(&file, &dst, std::time::UNIX_EPOCH)?,
                (6, false)
            );
            assert_eq!(dst.metadata()?.permissions().mode() & 0o7777, mode);
            assert!(
                store
                    .populate_member(&file, &dst, std::time::UNIX_EPOCH)
                    .is_err()
            );
            assert_eq!(fs::read(dst)?, b"member");
        }
        Ok(())
    }

    #[test]
    fn republishing_repairs_a_torn_manifest_without_modifying_its_readers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let manifest = serde_json::json!({"files":{}});
        let (hash, _pin) = store.write_manifest(&manifest).unwrap();
        let path = store.layout.manifest_path(hash);
        let bytes = fs::read(&path).unwrap();
        for damaged in [
            bytes[..bytes.len() / 2].to_vec(),
            [bytes.as_slice(), b"x"].concat(),
        ] {
            fs::write(&path, &damaged).unwrap();
            let reader = dir.path().join("reader");
            fs::hard_link(&path, &reader).unwrap();
            assert_eq!(store.write_manifest(&manifest).unwrap().0, hash);
            assert_eq!(fs::read(&reader).unwrap(), damaged);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            fs::remove_file(reader).unwrap();
        }
    }

    #[test]
    fn index_schema_and_merge() {
        let bytes = serde_json::to_vec(&Index::default()).unwrap();
        assert_eq!(bytes, br#"{"schema":"cargo.index.v1","candidates":[]}"#);
        assert!(decode_index(br#"{"schema":"unknown","candidates":[]}"#).is_err());
        let older = Index::new(vec![candidate(1, 1), candidate(2, 2), candidate(3, 3)]);
        let newer = Index::new(vec![candidate(1, 1), candidate(4, 1), candidate(2, 0)]);
        let merged = older
            .merge_newer_with_limit(newer, 2, &mut provides_entry)
            .unwrap();
        assert_eq!(merged.candidates, [candidate(1, 1), candidate(4, 1)]);
    }

    /// The hash of a manifest stands for its output.
    fn provides_entry(entry: ContentHash) -> CargoResult<Option<OutputDigest>> {
        Ok(Some(OutputDigest(entry)))
    }

    fn add_with(index: Index, candidate: Candidate, output: &mut FindOutput<'_>) -> Index {
        let added = Index::new(vec![candidate]);
        let merged = index
            .merge_newer_with_limit(added, MAX_CANDIDATES, output)
            .unwrap();
        decode_index(&serde_json::to_vec(&merged).unwrap()).unwrap()
    }

    fn add(index: Index, candidate: Candidate) -> Index {
        add_with(index, candidate, &mut provides_entry)
    }

    #[test]
    fn index_byte_limit_includes_withdrawals_and_encoded_paths() -> CargoResult<()> {
        let mut old = add(add(Index::default(), candidate(1, 1)), candidate(1, 2));
        assert!(old.has_records());
        old.candidates = vec![candidate(3, 3), candidate(4, 4)];
        let mut newest = candidate(2, 2);
        newest.files.push(CandidateFile {
            path: RootedPath::Cwd(vec![255; 128]),
            digest: InputDigest::Absent,
        });
        let merged = old.merge_newer_with_limit(
            Index::new(vec![newest]),
            MAX_CANDIDATES,
            &mut provides_entry,
        )?;
        let mut expected = merged.clone();
        expected.candidates.truncate(2);
        let limit = serde_json::to_vec(&expected)?.len() as u64;
        for limit in [limit, limit - 1] {
            let (bytes, wire) = merged.clone().encode_with_limit(limit)?;
            assert_eq!(bytes, serde_json::to_vec(&expected)?);
            assert_eq!(decode_index(&bytes)?, expected);
            assert_eq!(validate_index(wire)?, expected);
            expected.candidates.pop();
        }
        Ok(())
    }

    #[test]
    fn index_write_returns_only_validated_committed_candidates() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let recorder = Recorder::default();
        recorder.enable();
        let store = Store::open_with_health(dir.path(), &recorder)?;
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"local"));
        let path = store.layout.index_entry(key);

        // A duplicate outside the retained prefix has no effect.
        let mut candidates: Vec<_> = (0..MAX_CANDIDATES).map(|i| candidate(i as u8, 0)).collect();
        let expected = Index::new(candidates.clone());
        candidates.push(candidate(0, 1));
        let committed = store.edit_index_and_read(key, |_| Ok(Index::new(candidates)))?;
        let bytes = fs::read(&path)?;
        assert_eq!(committed, expected);
        assert_eq!(committed, decode_index(&bytes)?);

        // A duplicate inside it must fail before the published index changes.
        let mut unordered = candidate(1, 1);
        for name in ["b", "a"] {
            unordered.env.push(CandidateEnv {
                name: name.into(),
                value_hash: None,
            });
        }
        for invalid in [
            Index::new(vec![candidate(0, 1), candidate(0, 2)]),
            Index::new(vec![unordered]),
        ] {
            let error = decode_index(&invalid.clone().encode()?).unwrap_err();
            let result = store.edit_index_and_read(key, |_| Ok(invalid));
            assert_eq!(result.unwrap_err().to_string(), error.to_string());
            assert_eq!(fs::read(&path)?, bytes);
        }
        assert_eq!(recorder.take().write_failures, 2);
        Ok(())
    }

    #[test]
    fn withdrawn_outputs_stay_out_in_any_order_of_repetition() {
        let known = [candidate(1, 1), candidate(1, 2)];
        let conflicted = add(add(Index::default(), known[0].clone()), known[1].clone());
        assert!(conflicted.candidates.is_empty());
        for repeated in [[0, 0], [0, 1], [1, 0], [1, 1]] {
            let index = (repeated.into_iter())
                .fold(conflicted.clone(), |index, n| add(index, known[n].clone()));
            assert_eq!(index, conflicted);
        }
        // Other conditions and another output of the same conditions are usable.
        let shared = add(add(conflicted, candidate(2, 1)), candidate(1, 3));
        assert_eq!(shared.candidates, [candidate(1, 3), candidate(2, 1)]);
        let repeated = add(add(shared.clone(), known[0].clone()), known[1].clone());
        assert_eq!(repeated, shared);
    }

    #[test]
    fn withdrawn_outputs_leave_room_for_candidates() {
        let mut index = Index::default();
        for n in 0..100 {
            index = add(add(index, candidate(n, 1)), candidate(n, 2));
        }
        assert_eq!(index.withdrawn.len(), MAX_WITHDRAWN);
        assert!(
            index
                .has_withdrawn(&candidate(99, 1), &mut provides_entry)
                .unwrap()
        );
        for n in 100..200 {
            index = add(index, candidate(n, 1));
        }
        assert_eq!(index.withdrawn.len(), MAX_WITHDRAWN);
        assert_eq!(index.candidates.len(), MAX_CANDIDATES - 1);
    }

    #[test]
    fn native_write_order_does_not_withdraw_identical_results() -> CargoResult<()> {
        let output = |order: [usize; 3], seconds: i64| {
            let manifest = serde_json::json!({
                "result": {"build-directory": {
                    "native_mtime_order_v1": order, "preserved": [[0, seconds, 0]]
                }},
                "files": {}
            });
            OutputDigest::of_manifest(&encode_manifest(&manifest)?)
        };
        let a = output([0, 0, 0], 42)?;
        let b = output([0, 0, 1], 42)?;
        assert_ne!(a, output([0, 0, 0], 43)?);
        let first = candidate(1, 2);
        let second = candidate(1, 3);
        let index = Index::new(vec![first.clone()]);
        let merged =
            index.merge_newer_with_limit(Index::new(vec![second.clone()]), 2, &mut |entry| {
                Ok(Some(if entry == first.entry { a } else { b }))
            })?;
        assert_eq!(merged.candidates, [second]);
        Ok(())
    }

    #[test]
    fn manifests_with_one_output_do_not_conflict() {
        // Two manifests form a pair with the same output.
        let mut pairs = |entry| {
            let number = (0..=9u8).find(|n| ContentHash::of_bytes(&[*n]) == entry);
            Ok(number.map(|n| OutputDigest(ContentHash::of_bytes(&[n / 2]))))
        };
        let index = add_with(Index::default(), candidate(1, 2), &mut pairs);
        assert!(index.accounts_for(&candidate(1, 3), &mut pairs).unwrap());
        assert!(!index.accounts_for(&candidate(1, 4), &mut pairs).unwrap());
        assert!(!index.accounts_for(&candidate(2, 3), &mut pairs).unwrap());
        let index = add_with(index, candidate(1, 3), &mut pairs);
        assert_eq!(index, Index::new(vec![candidate(1, 3)]));

        // A withdrawn output stays out under each of its manifests.
        let index = add_with(index, candidate(1, 4), &mut pairs);
        assert!(index.candidates.is_empty());
        for output in [2, 3, 4, 5] {
            let candidate = candidate(1, output);
            assert!(index.accounts_for(&candidate, &mut pairs).unwrap());
            assert_eq!(add_with(index.clone(), candidate, &mut pairs), index);
        }
        let index = add_with(index, candidate(1, 6), &mut pairs);
        assert_eq!(index.candidates, [candidate(1, 6)]);
    }

    #[test]
    fn preferring_a_storage_format_cannot_override_a_conflict() -> CargoResult<()> {
        let local = Index::new(vec![candidate(1, 1)]);
        let remote = Index::new(vec![candidate(1, 2)]);
        let merged = remote.clone().merge_with_limit(
            local.clone(),
            MAX_CANDIDATES,
            &mut provides_entry,
            |_| panic!("storage preference only applies to equal outputs"),
        )?;
        assert!(merged.candidates.is_empty());
        assert_eq!(merged.withdrawn.len(), 2);
        for repeated in [local, remote] {
            assert_eq!(
                repeated.merge_with_limit(
                    merged.clone(),
                    MAX_CANDIDATES,
                    &mut provides_entry,
                    |_| true,
                )?,
                merged,
            );
        }
        Ok(())
    }

    #[test]
    fn a_candidate_without_a_manifest_does_not_conflict() {
        let missing = candidate(1, 1);
        let present = candidate(1, 2);
        let mut output =
            |entry| Ok((entry == present.entry).then_some(OutputDigest(present.entry)));
        for (first, second) in [(&missing, &present), (&present, &missing)] {
            let index = add_with(Index::default(), first.clone(), &mut output);
            let index = add_with(index, second.clone(), &mut output);
            assert_eq!(index, Index::new(vec![present.clone()]));
        }
    }

    /// Reads and writes an index like a client without these records.
    #[test]
    fn older_clients_keep_withdrawn_outputs() {
        let known = [candidate(1, 1), candidate(1, 2)];
        let index = add(add(Index::default(), known[0].clone()), known[1].clone());
        let WireIndex::Current { mut candidates } = index.clone().into();
        assert_eq!(candidates.len(), 1);
        // It neither matches a request nor causes a transfer.
        assert!(candidates.iter().all(|c| c.request != known[0].request));
        assert!((candidates.iter().flat_map(|c| &c.env)).all(|env| env.name.contains(' ')));
        candidates.insert(0, known[0].clone());
        let bytes = serde_json::to_vec(&WireIndex::Current { candidates }).unwrap();
        let mut read = decode_index(&bytes).unwrap();
        assert_eq!(read.candidates, [known[0].clone()]);
        read.discard_withdrawn(&mut provides_entry).unwrap();
        assert_eq!(read, index);

        // They put their own candidate first and then shorten a full index.
        let full = (100..200).fold(index.clone(), |index, n| add(index, candidate(n, 1)));
        let WireIndex::Current { mut candidates } = full.into();
        assert_eq!(candidates.len(), MAX_CANDIDATES);
        candidates.insert(0, candidate(200, 1));
        candidates.truncate(MAX_CANDIDATES);
        let bytes = serde_json::to_vec(&WireIndex::Current { candidates }).unwrap();
        assert_eq!(decode_index(&bytes).unwrap().withdrawn, index.withdrawn);
    }

    #[test]
    fn a_full_list_of_withdrawn_outputs_admits_new_ones() {
        let conflicts = |range: std::ops::Range<u8>| {
            range.fold(Index::default(), |index, n| {
                add(add(index, candidate(n, 1)), candidate(n, 2))
            })
        };
        let (mut known, other) = (conflicts(0..20), conflicts(20..21));
        assert_eq!(known.withdrawn.len(), MAX_WITHDRAWN);
        known.add_records(&other);
        assert_eq!(known.withdrawn.len(), MAX_WITHDRAWN);
        assert_eq!(known.withdrawn[..2], other.withdrawn);
        let mut news = other.clone();
        news.retain_new_records(&known);
        assert!(!news.has_records());
        // The order survives a round trip.
        let bytes = serde_json::to_vec(&known).unwrap();
        assert_eq!(decode_index(&bytes).unwrap(), known);
    }

    #[test]
    fn native_output_conflicts_include_write_permissions() -> CargoResult<()> {
        let output = |mode| {
            let file = StoredFile {
                hash: ContentHash::of_bytes(b"generated"),
                mode: Some(mode),
            };
            let manifest = serde_json::json!({
                "result": {"build-directory": {"native_mtime_order_v1": [0], "preserved": []}},
                "files": {"config.h": file}
            });
            OutputDigest::of_manifest(&encode_manifest(&manifest)?)
        };
        assert_ne!(output(0o444)?, output(0o644)?);
        assert_ne!(output(0o640)?, output(0o660)?);
        Ok(())
    }

    #[test]
    fn the_umask_does_not_change_the_output() -> CargoResult<()> {
        let output = |mode: Option<u32>| {
            let hash = ContentHash::of_bytes(b"contents");
            let files = BTreeMap::from([("lib.rlib", StoredFile { hash, mode })]);
            OutputDigest::of_manifest(&encode_manifest(&serde_json::json!({"files": files}))?)
        };
        assert_eq!(output(Some(0o644))?, output(Some(0o664))?);
        assert_eq!(output(Some(0o755))?, output(Some(0o700))?);
        assert_ne!(output(Some(0o755))?, output(Some(0o644))?);
        Ok(())
    }

    #[test]
    fn a_store_does_not_return_a_withdrawn_output() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let build = |output: &str, message: &str| -> CargoResult<Candidate> {
            let payload = serde_json::json!({"files": {}, "output": output, "stderr": message});
            let (entry, _pin) = store.write_manifest(&payload)?;
            Ok(Candidate {
                entry,
                ..candidate(1, 0)
            })
        };
        store.update_index(key, build("a", "one second")?)?;
        store.update_index(key, build("a", "two seconds")?)?;
        assert_eq!(
            store.read_index(key).candidates,
            [build("a", "two seconds")?]
        );
        store.update_index(key, build("b", "")?)?;
        store.update_index(key, build("a", "three seconds")?)?;
        assert!(store.read_index(key).candidates.is_empty());

        // An older client that shares the store ignores the records.
        let path = store.layout.index_entry(key);
        let WireIndex::Current { mut candidates } = serde_json::from_slice(&fs::read(&path)?)?;
        candidates.push(build("a", "one second")?);
        fs::write(
            &path,
            serde_json::to_vec(&WireIndex::Current { candidates })?,
        )?;
        assert!(store.read_index(key).candidates.is_empty());
        store.update_index(key, build("c", "")?)?;
        assert_eq!(store.read_index(key).candidates, [build("c", "")?]);
        Ok(())
    }

    #[test]
    fn racing_writers_retain_distinct_conditions_for_one_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let (entry, _pin) = store
            .write_manifest(&serde_json::json!({"files":{}}))
            .unwrap();
        let key = LookupKey::from_hash(entry);
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for i in [1, 2, 1] {
                let barrier = &barrier;
                let store = &store;
                scope.spawn(move || {
                    barrier.wait();
                    store
                        .update_index(
                            key,
                            Candidate {
                                entry,
                                ..candidate(i, 0)
                            },
                        )
                        .unwrap();
                });
            }
        });
        assert_eq!(store.read_index(key).candidates.len(), 2);
        store.prune_candidates(
            key,
            &[Candidate {
                entry,
                ..candidate(1, 0)
            }],
        );
        assert_eq!(
            store.read_index(key).candidates,
            [Candidate {
                entry,
                ..candidate(2, 0)
            }]
        );
    }
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn object_reads_refuse_links_in_both_components() -> CargoResult<()> {
        let root = tempfile::tempdir()?;
        let store = Store::open(root.path())?;
        let hash = ContentHash::of_bytes(b"payload");
        let path = store.layout.object_path(hash);
        let partition = path.parent().unwrap();
        let foreign = root.path().join("foreign");
        fs::create_dir(&foreign)?;
        let object = foreign.join(path.file_name().unwrap());
        fs::write(&object, b"payload")?;
        symlink(&foreign, partition)?;
        assert!(!store.object_present(hash));
        fs::remove_file(partition)?;
        fs::create_dir(partition)?;
        symlink(&object, &path)?;
        assert!(!store.object_present(hash));
        fs::remove_file(&path)?;
        fs::rename(object, &path)?;
        assert!(store.object_present(hash));
        Ok(())
    }

    #[test]
    fn publication_leaves_obstructions_alone() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("store")).unwrap();
        let foreign = root.path().join("foreign");
        fs::write(&foreign, b"keep").unwrap();
        let manifest = serde_json::json!({"files":{}});
        let digest = ContentHash::of_bytes(&encode_manifest(&manifest).unwrap());
        let path = store.layout.manifest_path(digest);
        create_partition(&path).unwrap();
        symlink(&foreign, &path).unwrap();
        assert!(store.write_manifest(&manifest).is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"keep");

        let digest = ContentHash::of_bytes(b"keep");
        let path = store.layout.object_path(digest);
        let partition = path.parent().unwrap();
        symlink(root.path(), partition).unwrap();
        assert!(store.store_object(&foreign, digest).is_err());
        assert!(!root.path().join(path.file_name().unwrap()).exists());
        fs::remove_file(partition).unwrap();
        fs::create_dir(partition).unwrap();
        let consumer = root.path().join("consumer");
        fs::write(&consumer, b"damaged").unwrap();
        fs::hard_link(&consumer, &path).unwrap();
        store.store_object(&foreign, digest).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"keep");
        assert_eq!(fs::read(consumer).unwrap(), b"damaged");
    }
}
