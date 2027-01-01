//! Reuse the runs of build scripts.
//!
//! Cargo observes each run. If it had no effect besides its output, the result
//! is valid wherever its inputs are the same: the program, the variables that
//! Cargo sets, and the files and inherited variables that the script used.
//!
//! Native scripts at stable virtual paths can embed their ordinary `OUT_DIR`.
//! Cargo restores private copies with the same modes at the same location.
//!
//! Other shared results use a permanent folder as `OUT_DIR`. See
//! [`folders`](crate::shared_storage::folders). Usually Cargo moves them there
//! after the first run. This is not possible if they contain the path of
//! `OUT_DIR`. The next worktree then runs the script in the permanent folder,
//! whose name follows from the inputs of the first run.

mod directory;
mod sealed;
pub(crate) use sealed::check_previous;
mod timestamps;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context as _, ensure};
use cargo_util::{ProcessBuilder, paths};
use filetime::FileTime;
use serde::{Deserialize, Serialize};

use super::effects::{Evidence, ObservedInput, Placement, Surroundings, Unshared, Watch};
use super::environment::SEARCH_PATH;
use super::lease::Turn;
use super::macros::{NativeOutput, Program, UncoveredInput, Withheld};
use super::relocation::{Parents, Relocation, Role};
use super::report::{Measurement, Miss, PublicationStatus};
use super::{
    Admission, BuildRunner, Candidate, CandidateEnv, ContentHash, KeyHasher, LookupKey,
    Publication, RootedPath, StoredFile, Unit, valid_env_name, within_root,
};
use crate::CargoResult;
use crate::compiler::BuildOutput;
use crate::compiler::build_environment::{ACTIVE_OUTPUTS, Recipient};
use crate::shared_storage::folders::{FolderName, Folders};
use crate::shared_storage::locking::StorageLock;
use crate::shared_storage::store::{LoadedManifest, OversizedManifest};

const SCRIPT_FINISHED_DOMAIN: &str = "script-finished-v1";
const SCRIPT_DIRECTORY_DOMAIN: &str = "script-build-directory-v1";
const SCRIPT_FOLDER_CONTENTS_DOMAIN: &str = "script-folder-contents-v1";
const SCRIPT_FOLDER_INPUTS_DOMAIN: &str = "script-folder-inputs-v1";
const SCRIPT_LOCAL_DOMAIN: &str = "script-local-v1";
const SCRIPT_REQUIRES_FOLDER_DOMAIN: &str = "script-requires-folder-v1";
const SCRIPT_NATIVE_OUTPUT_DOMAIN: &str = "script-native-container-v1";
const SCRIPT_OBSERVED_METADATA: &[u8] = b"script-directory-probes-and-original-names-v1";
const SCRIPT_RUN_DOMAIN: &str = "cargo-script-run-v1";
const SCRIPT_RUN_REQUEST_DOMAIN: &str = "script-run-request-v1";
const SCRIPT_TURN_DOMAIN: &str = "script-turn-v1";

/// Variables that Cargo sets for a single run. None of them changes the
/// result, or observation covers what the script does with it.
const VOLATILE: [&str; 4] = [
    "CARGO_MAKEFLAGS",
    "NUM_JOBS",
    "OUT_DIR",
    crate::context::NESTED_SCRIPT, // Always removed by script_command.
];

/// Everything about the run of a script that is known before it starts.
pub(crate) struct Recipe {
    surroundings: Surroundings,
    key: LookupKey,
    package: String,
    version: String,
    folders: Folders,
    may_wait: bool,
    native_folder: bool,
    /// Private output for a native script or a consumer of dependency metadata.
    fixed_run: Option<Box<directory::Layout>>,
}

/// The run and its consumers must agree on which scripts can allocate
/// native folders, even when a different process wins admission.
pub(crate) fn native_output_candidate(unit: &Unit) -> bool {
    unit.mode.is_run_custom_build()
        && unit.pkg.package_id().source_id().is_registry()
        && unit.pkg.manifest().links().is_some()
}

impl super::UnitCache {
    /// The script's remapping and run key must agree on its output policy.
    pub(crate) fn uses_native_folder(&self, unit: &Unit) -> bool {
        native_output_candidate(unit) && self.native_folders.selects(unit.pkg.package_id())
    }

    /// Translating an inherited variable only changes its spelling. Keep the
    /// usual conditions on declared and observed names for such values.
    pub(super) fn translated_output(&self, name: &str, value: Option<&OsStr>) -> bool {
        self.virtual_paths
            .as_ref()
            .and_then(|layout| self.environment.output_mount(layout, name))
            .is_some_and(|path| {
                value == Some(path.as_os_str()) && !self.configured.contains_key(name)
            })
    }
}

impl Recipe {
    pub(crate) fn prepare(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let bcx = runner.bcx;
        if !unit.mode.is_run_custom_build()
            || unit.pkg.manifest().metabuild().is_some()
            || runner.unit_deps(unit).is_empty()
            || bcx.build_config.force_rebuild
        {
            return None;
        }
        let surroundings = Surroundings::new(runner, unit)?;
        let id = unit.pkg.package_id();
        let source = id.source_id();
        let native_folder = surroundings.cache.uses_native_folder(unit);
        let fixed_run =
            if cfg!(target_os = "linux") && !native_folder && surroundings.fixed_locations() {
                directory::Layout::new(runner, unit)
            } else {
                None
            };
        let mut key = KeyHasher::new(SCRIPT_RUN_DOMAIN);
        if let Some(run) = &fixed_run
            && run.native
        {
            // Keep old folder-promotion records out of this lookup and its lease.
            key.field(
                SCRIPT_DIRECTORY_DOMAIN,
                run.path.as_os_str().as_encoded_bytes(),
            );
        }
        if native_folder {
            key.field(SCRIPT_NATIVE_OUTPUT_DOMAIN, b"");
            if let Some(layout) = &surroundings.cache.virtual_paths {
                key.field("native", layout.native()?.as_os_str().as_encoded_bytes());
            }
        }
        key.str_field("name", &id.name());
        key.str_field("version", &id.version().to_string());
        if source.is_registry() {
            key.str_field("registry", source.url().as_str());
            key.str_field("checksum", unit.pkg.summary().checksum()?);
        } else if source.is_git() {
            key.str_field("repository", source.url().as_str());
            key.str_field("revision", source.precise_git_fragment()?);
        } else if let Ok(relative) = unit.pkg.root().strip_prefix(bcx.ws.root()) {
            key.field("member", relative.as_os_str().as_encoded_bytes());
        }
        key.str_field("version", &bcx.rustc().verbose_version);
        key.str_field("unit", &runner.files().metadata(unit).unit_id().to_string());
        surroundings.hash_locations(&mut key);
        if let Some(layout) = &surroundings.cache.virtual_paths {
            for (path, id) in layout.snapshots() {
                key.field("snapshot", path.as_os_str().as_encoded_bytes());
                key.str_field("snapshot-id", id);
            }
        }
        let folders = surroundings.cache.folders.clone();
        // The files and the environment of a result contain this location.
        key.field("folders", folders.root().as_os_str().as_encoded_bytes());
        surroundings.cache.environment.hash_kind(&mut key);
        surroundings.cache.environment.hash_script_policy(&mut key);
        Some(Self {
            native_folder,
            fixed_run,
            surroundings,
            key: key.finish_key(),
            package: id.name().to_string(),
            version: id.version().to_string(),
            folders,
            may_wait: !bcx.gctx.avoid_script_wait(),
        })
    }

    pub(crate) fn lookup_key(&self) -> LookupKey {
        self.key
    }

    /// Only native producers always need their ordinary virtual directory.
    /// A consumer can ignore a DEP_* value and still reuse a permanent folder.
    fn private_native_output(&self) -> bool {
        self.fixed_run.as_ref().is_some_and(|run| run.native)
    }

    /// Add what is only known once the dependencies of the script are ready.
    pub(crate) fn request(mut self, cmd: &ProcessBuilder, out: &Path) -> Option<Request> {
        // A withheld native run must be able to pin a private output even
        // after this mount namespace disappears. Check before running it.
        if self.native_folder
            && let Some(layout) = &self.surroundings.cache.virtual_paths
        {
            layout.durable_build_path(out.parent()?)?;
        }
        let program = PathBuf::from(cmd.get_program());
        let relocation = self.surroundings.relocation(None);
        let mut hash = KeyHasher::new(SCRIPT_RUN_REQUEST_DOMAIN);
        hash.hash_field("index", b"", self.key.as_hash());
        // Older records can omit the producer's spelling or a directory
        // inspection, including in fixed layouts. Checking just the files
        // they list cannot recover the missing evidence.
        hash.field("observed-metadata", SCRIPT_OBSERVED_METADATA);
        // Profiles with identical settings can share a unit ID and PROFILE,
        // but a script can walk up from OUT_DIR to a different profile tree.
        // Bind [target/]profile/build/package, excluding the movable build
        // root and the final unit-hash/out already identified by the unit.
        let [build, _] = relocation.roots(Role::Build)?;
        let layout = out.strip_prefix(build).ok()?.parent()?.parent()?;
        hash.field("out-layout", layout.as_os_str().as_encoded_bytes());
        let executable = self.digest(&program)?;
        hash.hash_field("program", b"", executable);
        let directory = if let Some(run) = &mut self.fixed_run
            && run.select(cmd)
        {
            Some(directory::Destination::capture(
                &self.surroundings,
                cmd,
                out,
                run,
                executable,
                &mut hash,
            ))
        } else {
            self.fixed_run = None;
            None
        };
        self.surroundings.cache.hash_tracked(&mut hash, cmd);
        for (name, value) in cmd.get_envs() {
            if VOLATILE.contains(&name.as_str())
                || name == paths::dylib_path_envvar()
                || self
                    .surroundings
                    .cache
                    .translated_output(name, value.as_deref())
            {
                continue;
            }
            hash.str_field("env", name);
            match value {
                // Bind the turn and result to the actual guard. A script
                // can enumerate variables and derive a value from its
                // output directory without emitting any absolute paths.
                Some(value) if name == ACTIVE_OUTPUTS => {
                    hash.field("active-outputs", value.as_encoded_bytes());
                }
                Some(value) => {
                    hash.field("value", &relocation.generalize(value.as_encoded_bytes())?);
                }
                None => hash.field("removed", b""),
            }
        }
        // A relocatable run can still reuse its permanent folder on a
        // rerun. Only replacing the two directories requires both empty.
        let is_empty = fs::read_dir(out).is_ok_and(|mut entries| entries.next().is_none());
        Some(Request {
            directory,
            digest: hash.finish_hash(),
            recipe: self,
            relocation,
            program,
            out: out.to_owned(),
            previous: if is_empty {
                PreviousFiles::Absent
            } else {
                PreviousFiles::Present
            },
        })
    }

    fn digest(&self, path: &Path) -> Option<ContentHash> {
        let cache = &self.surroundings.cache;
        cache.artifacts.digest(path, &cache.store.layout.root)
    }
}

/// Files of an earlier run in the ordinary `OUT_DIR`, which the script can use
/// without Cargo knowing where they come from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviousFiles {
    Absent,
    Present,
}

pub(crate) struct Request {
    recipe: Recipe,
    digest: ContentHash,
    relocation: Relocation,
    program: PathBuf,
    /// The ordinary `OUT_DIR`.
    out: PathBuf,
    previous: PreviousFiles,
    /// A selected location can be unavailable for this run. Only report
    /// that reason if the observed output actually needs a private tree.
    directory: Option<Result<Box<directory::Destination>, NativeOutput>>,
}

/// How to get the result of a script.
pub(crate) enum Plan<'a> {
    Restore(Finished),
    RestoreDirectory(Box<directory::Saved>),
    /// Run the script in its permanent folder.
    RunInFolder(Rerun<'a>),
    /// Run the script in the ordinary `OUT_DIR`. Other builds can wait for the
    /// result.
    RunLocally(Option<Turn>, Miss),
}

/// Exclusive access to a permanent folder until it is complete.
struct Claim<'a> {
    folders: &'a Folders,
    name: FolderName,
    path: PathBuf,
    state: ClaimState,
    _lock: StorageLock,
}

/// A first run can already contain the path of its output. Never repeat it
/// if observation withholds the result, or if the script fails.
pub(crate) struct Initial<'a> {
    claim: Claim<'a>,
    sealed: Option<ContentHash>,
}

impl Initial<'_> {
    pub(crate) fn path(&self) -> &Path {
        &self.claim.path
    }

    /// Even a local result needs its files until the build record changes.
    pub(crate) fn keep(&mut self, record: &Path, stdout: &[u8]) -> CargoResult<()> {
        let claim = &mut self.claim;
        if let Some(digest) = self.sealed {
            // The initial path is unique. If we cannot save optional
            // evidence the next build must revalidate or run the script.
            if let Err(error) = sealed::record(record, stdout, digest) {
                tracing::debug!(%error, "could not record the initial script output");
            }
            return claim.folders.retain(&claim.name, record);
        }
        claim.folders.retain_private(&claim.name, record)?;
        claim.state = ClaimState::Complete;
        Ok(())
    }
}

/// A permanent folder in which to run a script again.
pub(crate) struct Rerun<'a> {
    claim: Claim<'a>,
    /// The conditions of the first run.
    conditions: Conditions,
}

impl Rerun<'_> {
    pub(crate) fn path(&self) -> &Path {
        &self.claim.path
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaimState {
    Incomplete,
    Complete,
}

impl Claim<'_> {
    fn seal(&mut self) -> CargoResult<()> {
        self.folders.seal(&self.name)?;
        self.state = ClaimState::Complete;
        Ok(())
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if self.state == ClaimState::Incomplete
            && let Err(error) = self.folders.discard(&self.name)
        {
            tracing::debug!(%error, "failed to discard an incomplete folder");
        }
    }
}

/// A result that this worktree can use.
pub(crate) struct Finished {
    pub(crate) entry: ContentHash,
    pub(crate) output: ScriptOutput,
    pub(crate) missing_programs: BTreeSet<String>,
}

/// A run publishes its manifest before installation. Only the later
/// fingerprint write can certify what the observed run actually installed.
pub(crate) struct Receipt(Origin);

/// Path comparisons must preserve repeated separators and dot components.
pub(crate) type Generated = BTreeMap<OsString, ContentHash>;

/// Joining a common directory to many small names can amplify the
/// manifest. Charge each full name and record against the store budget.
pub(super) fn generated_files(
    files: impl Iterator<Item = Option<(OsString, ContentHash)>>,
) -> Option<Generated> {
    let mut remaining = crate::shared_storage::store::MAX_MANIFEST as usize;
    let mut generated = Generated::new();
    for file in files {
        let (path, hash) = file?;
        remaining = remaining
            .checked_sub(size_of::<(OsString, ContentHash)>())?
            .checked_sub(path.len())?;
        if generated.insert(path, hash).is_some() {
            return None;
        }
    }
    Some(generated)
}

enum Origin {
    Pending(std::sync::Arc<super::UnitCache>, ContentHash),
    Restored(blake3::Hash, Option<Generated>),
}

impl Receipt {
    pub(crate) fn expected(&self) -> Option<blake3::Hash> {
        match &self.0 {
            Origin::Pending(..) => None,
            Origin::Restored(digest, _) => Some(*digest),
        }
    }

    /// Pass generated inputs to the consumer only after a proven restore.
    /// A new local run publishes its receipt and keeps its usual semantics.
    pub(crate) fn publish(self, digest: blake3::Hash) -> Option<Generated> {
        let (cache, key) = match self.0 {
            Origin::Restored(_, files) => return files,
            Origin::Pending(cache, key) => (cache, key),
        };
        #[cfg(target_os = "linux")]
        {
            let attempt = cache.admission.read().unwrap();
            if matches!(*attempt, super::pipeline::Attempt::Active) && !cache.verifying() {
                super::authorship::record(&cache.store.layout.root, key, digest);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (cache, key, digest);
        None
    }
}

/// The output of a script whose files have a permanent folder.
pub(crate) struct ScriptOutput {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// The permanent folder.
    pub(crate) out: PathBuf,
    folder: FolderName,
    files: BTreeMap<PathBuf, StoredFile>,
    tree: Tree,
}

#[derive(Clone, Copy)]
pub(crate) enum ScriptFiles<'a> {
    Recorded,
    Produced(&'a ScriptOutput),
    Restored(&'a ScriptOutput),
}

impl<'a> ScriptFiles<'a> {
    pub(crate) fn expected(self) -> Option<&'a ScriptOutput> {
        match self {
            Self::Recorded => None,
            Self::Produced(output) | Self::Restored(output) => Some(output),
        }
    }
}

/// Bind a retained, content-named folder to the files actually installed.
/// Only the producing run can supply the expected manifest. A later Check
/// compares the same digest with the one recorded by the producer.
#[cfg(target_os = "linux")]
pub(crate) fn verified_script_files(out: &Path, source: ScriptFiles<'_>) -> Option<blake3::Hash> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    fn unchanged(a: &fs::Metadata, b: &fs::Metadata) -> bool {
        a.dev() == b.dev()
            && a.ino() == b.ino()
            && a.mode() == b.mode()
            && a.len() == b.len()
            && a.nlink() == b.nlink()
            && a.ctime() == b.ctime()
            && a.ctime_nsec() == b.ctime_nsec()
    }

    // Bound the additional hashing on a cache hit. Preserve local producers
    // and existing Check evidence regardless of the size of their outputs.
    let mut remaining = match source {
        ScriptFiles::Restored(_) => crate::shared_storage::store::MAX_MANIFEST,
        _ => u64::MAX,
    };
    let expected = source.expected();
    if expected.is_some_and(|run| {
        run.out.as_os_str() != out.as_os_str()
            || run.folder.has_parent()
            || !run.tree.directories.is_empty()
            || !run.tree.links.is_empty()
    }) {
        return None;
    }

    // A trailing slash or dot would make the last name an intermediate
    // component, bypassing O_NOFOLLOW. Anchor all children to the open fd.
    if out.parent()?.join(out.file_name()?).as_os_str() != out.as_os_str() {
        return None;
    }
    let dir = fs::File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(out)
        .ok()?;
    let root = dir.metadata().ok()?;
    if !root.permissions().readonly() {
        return None;
    }
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(&pinned).ok()? {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_file() || !names.insert(entry.file_name()) {
            return None;
        }
    }
    if expected.is_some_and(|run| run.files.len() != names.len()) {
        return None;
    }

    let mut hash = blake3::Hasher::new();
    hash.update(b"cargo-check-script-files-v1");
    let path = out.as_os_str().as_encoded_bytes();
    hash.update(&(path.len() as u64).to_le_bytes());
    hash.update(path);
    hash.update(&root.mode().to_le_bytes());
    hash.update(&(names.len() as u64).to_le_bytes());
    let mut buffer: Option<Vec<u8>> = None;
    for name in names {
        let path = pinned.join(&name);
        let (file, len) = crate::shared_storage::open_regular_with_len(&path).ok()?;
        remaining = remaining.checked_sub(len)?;
        let metadata = file.metadata().ok()?;
        let mode = metadata.mode() & 0o7777;
        if metadata.nlink() != 1 || mode & 0o7222 != 0 {
            return None;
        }
        let buffer = buffer.get_or_insert_with(|| vec![0; 64 * 1024]);
        let bytes = super::hash_input(std::io::Read::take(file, len.checked_add(1)?), buffer)?;
        if bytes.count() != len || !unchanged(&metadata, &path.symlink_metadata().ok()?) {
            return None;
        }
        let digest = bytes.finalize();
        if let Some(run) = expected {
            let (key, stored) = run.files.get_key_value(Path::new(&name))?;
            if key.as_os_str() != name.as_os_str()
                || stored.mode? & !0o222 != mode
                || stored.hash != ContentHash::from_blake3(digest)
            {
                return None;
            }
        }
        let name = name.to_str()?.as_bytes();
        hash.update(&(name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update(&len.to_le_bytes());
        hash.update(&mode.to_le_bytes());
        hash.update(digest.as_bytes());
    }
    unchanged(&root, &out.symlink_metadata().ok()?).then(|| hash.finalize())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn verified_script_files(_: &Path, _: ScriptFiles<'_>) -> Option<blake3::Hash> {
    None
}

/// The entries of a folder besides its regular files.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Tree {
    directories: BTreeSet<PathBuf>,
    /// The target of each symbolic link.
    links: BTreeMap<PathBuf, PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    evidence: Conditions,
    result: RunResult,
    folder: Option<FolderName>,
    files: BTreeMap<PathBuf, StoredFile>,
}

/// What has to be the same for a result to be valid.
#[derive(Serialize, Deserialize)]
struct Conditions {
    request: ContentHash,
    /// Independent cold producers can embed different fixed locations.
    /// Their candidates must coexist in the provider's index. On a hit
    /// the manifest supplies this input along with the finished files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial: Option<FolderName>,
    #[serde(default, skip_serializing_if = "Parents::is_empty")]
    parents: Parents,
    inputs: Vec<ObservedInput>,
    env: Vec<CandidateEnv>,
    /// Programs that can use other variables.
    programs: Vec<RootedPath>,
    /// Variables that the programs do not mention.
    unused: BTreeSet<String>,
    /// Programs that the script looked for in vain in a closed environment. The
    /// inputs do not name those in immutable directories.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    missing_programs: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RunResult {
    Finished {
        stdout: String,
        stderr: String,
        #[serde(flatten)]
        tree: Tree,
    },
    /// An ordinary virtual OUT_DIR. Streams and files keep their original bytes.
    BuildDirectory {
        stdout: String,
        stderr: directory::Stderr,
        tree: directory::OutputTree,
        hard_links: BTreeMap<PathBuf, PathBuf>,
        #[serde(flatten)]
        times: timestamps::Times,
    },
    /// The files are only valid where the script wrote them.
    RequiresFolder {},
    /// The script had another result in a permanent folder.
    Local {},
}

impl Manifest {
    fn without_files(evidence: Conditions, result: RunResult) -> Self {
        Self {
            evidence,
            result,
            folder: None,
            files: BTreeMap::new(),
        }
    }
}

impl Conditions {
    fn digest(&self, domain: &str) -> CargoResult<ContentHash> {
        let mut hash = KeyHasher::new(domain);
        hash.field("conditions", &serde_json::to_vec(self)?);
        Ok(hash.finish_hash())
    }
}

/// The outcome of an observed run.
pub(crate) enum Verdict {
    Shared(Finished, PublicationStatus),
    /// This producer keeps its original, writable output.
    Recorded(ContentHash, PublicationStatus),
    /// Another worktree has to run the script again.
    Local,
    Withheld {
        reason: Withheld,
        /// The files of a script that has to run in each worktree. If they are
        /// the same everywhere, what is compiled from them is as well.
        output: Option<ScriptOutput>,
    },
}

#[derive(Debug, thiserror::Error)]
enum UnsupportedOutput {
    #[error("invalid name")]
    Name,
    #[error("unsupported type of file")]
    FileType,
}

impl Verdict {
    /// Input races and storage failures can clear on the next attempt.
    /// Incomplete observation can recur on every ordinary run, so other
    /// builds should stop waiting for that result.
    pub(crate) fn retryable(result: &CargoResult<Self>) -> bool {
        match result {
            Ok(Self::Withheld { reason, .. }) => reason.retryable(),
            Err(error) => !error.is::<UnsupportedOutput>() && !error.is::<OversizedManifest>(),
            _ => false,
        }
    }

    fn private_output(reason: NativeOutput) -> Self {
        Self::Withheld {
            reason: Withheld {
                program: Program::BuildScript {},
                input: UncoveredInput::NativeOutput(reason),
            },
            output: None,
        }
    }
}

impl Request {
    fn receipt_key(&self, run: &Finished) -> Option<ContentHash> {
        let output = &run.output;
        if !cfg!(target_os = "linux")
            || self.recipe.surroundings.cache.verifying()
            || output.folder.has_parent()
            || !output.tree.directories.is_empty()
            || !output.tree.links.is_empty()
            || !output.stderr.is_empty()
        {
            return None;
        }
        let mut key = KeyHasher::new("cargo-local-check-script-receipt-v1");
        key.hash_field("manifest", b"", run.entry);
        Some(key.finish_hash())
    }

    pub(crate) fn pending_receipt(
        &self,
        run: &Finished,
        status: PublicationStatus,
    ) -> Option<Receipt> {
        // Even a failed upload queue leaves the local index updated.
        if !matches!(
            status,
            PublicationStatus::Local | PublicationStatus::Submitted | PublicationStatus::QueueError
        ) {
            return None;
        }
        let key = self.receipt_key(run)?;
        let cache = self.recipe.surroundings.cache.clone();
        Some(Receipt(Origin::Pending(cache, key)))
    }

    pub(crate) fn restored_receipt(&self, run: &Finished) -> Option<Receipt> {
        let key = self.receipt_key(run)?;
        #[cfg(target_os = "linux")]
        let digest =
            super::authorship::read(&self.recipe.surroundings.cache.store.layout.root, key);
        #[cfg(not(target_os = "linux"))]
        let digest = {
            let _ = key;
            None
        };
        let digest = digest?;
        let output = &run.output;
        if !output.out.is_absolute() {
            return None;
        }
        let files = generated_files(output.files.iter().map(|(name, file)| {
            if name.file_name()? != name.as_os_str() {
                return None;
            }
            Some((output.out.join(name).into_os_string(), file.hash))
        }))?;
        Some(Receipt(Origin::Restored(
            digest,
            (!files.is_empty()).then_some(files),
        )))
    }

    fn destination(&self) -> Option<&directory::Destination> {
        self.directory.as_ref()?.as_deref().ok()
    }

    // Even an occupied run directory can have valid dependency metadata.
    // Keep location checks independent of whether we can install a tree.
    fn dependency_outputs(&self) -> &[PathBuf] {
        self.recipe
            .fixed_run
            .as_deref()
            .map_or(&[], |run| &run.outputs)
    }

    pub(crate) fn previous_native_output(&self) -> bool {
        self.recipe.private_native_output() && self.previous == PreviousFiles::Present
    }

    pub(crate) fn outcomes(&self) -> Admission<'_> {
        Admission {
            key: self.recipe.key,
            outcomes: &self.recipe.surroundings.cache.scripts,
        }
    }

    /// Find out how to get the result. This calls `notify` before it waits for
    /// another build that runs the script.
    pub(crate) fn plan(
        &self,
        cmd: &ProcessBuilder,
        measurement: Option<&Measurement>,
        notify: impl FnOnce(),
    ) -> Plan<'_> {
        if self.previous_native_output() {
            return Plan::RunLocally(None, Miss::NoMatch);
        }
        // A turn and then a folder can both be busy. Report once, but
        // account for each actual wait separately from the lookups.
        let mut notify = Some(notify);
        let mut begin_wait = || {
            if let Some(notify) = notify.take() {
                notify();
            }
            measurement.map(|m| {
                std::mem::DropGuard::new(Instant::now(), move |start| m.waited(start.elapsed()))
            })
        };
        let found = match self.find(cmd) {
            Ok(found) => found,
            Err(_) => {
                let mut wait = None;
                let turn = self.wait_for_turn(cmd, || wait = begin_wait());
                drop(wait);
                // Another build can have shared its result in the meantime.
                match self.find(cmd) {
                    Ok(found) => found,
                    Err(reason) => return Plan::RunLocally(turn, reason),
                }
            }
        };
        match found {
            Match::Finished(run) => Plan::Restore(run),
            Match::Directory(saved) => Plan::RestoreDirectory(saved),
            Match::RequiresFolder(conditions) => {
                let claim = (self.fixed_folder(&conditions))
                    .and_then(|name| self.claim_for_run(name, begin_wait))
                    .unwrap_or_else(|error| {
                        tracing::debug!(%error, "no permanent folder for a build script");
                        None
                    });
                // Another build can have finished the folder in the meantime.
                match (self.find(cmd), claim) {
                    (Ok(Match::Finished(run)), _) => Plan::Restore(run),
                    (Ok(Match::RequiresFolder(_)), Some(claim)) => {
                        Plan::RunInFolder(Rerun { claim, conditions })
                    }
                    (Err(reason), _) => Plan::RunLocally(None, reason),
                    _ => Plan::RunLocally(None, Miss::NoMatch),
                }
            }
            Match::Local => Plan::RunLocally(None, Miss::NoMatch),
        }
    }

    fn wait_for_turn(&self, cmd: &ProcessBuilder, notify: impl FnOnce()) -> Option<Turn> {
        let leases = &self.recipe.surroundings.cache.store.layout.leases;
        let turn = Turn::acquire(leases, self.turn_key(cmd)?, self.recipe.may_wait, notify)
            .unwrap_or_else(|error| {
                tracing::debug!(%error, "running a build script without coordination");
                None
            });
        match self.previous {
            PreviousFiles::Absent => turn,
            // Cargo does not share the result of this run.
            PreviousFiles::Present => None,
        }
    }

    /// Identify the runs that are likely to have the same result. Files that only
    /// matter to this script are not known before it runs.
    fn turn_key(&self, cmd: &ProcessBuilder) -> Option<ContentHash> {
        let mut key = KeyHasher::new(SCRIPT_TURN_DOMAIN);
        key.hash_field("request", b"", self.digest);
        // The script can start the compiler and the linker of the user.
        if let Some(id) = &self.recipe.surroundings.cache.host_link_id {
            key.str_field("native environment", id);
        }
        let programs = self.known_programs();
        let programs = programs.iter().map(PathBuf::as_path);
        for name in self.mentioned(&self.inherited_names(cmd), programs)? {
            let name = name.to_str()?;
            match self.value_digest(cmd, name) {
                Some(value) => key.hash_field("env", name.as_bytes(), value),
                None => key.str_field("absent", name),
            }
        }
        Some(key.finish_hash())
    }

    /// Return the programs that earlier runs of the script started.
    fn known_programs(&self) -> BTreeSet<PathBuf> {
        let surroundings = &self.recipe.surroundings;
        let store = &surroundings.cache.store;
        (store.read_index(self.recipe.key).candidates.iter())
            .filter_map(
                |candidate| match store.load_manifest::<Manifest>(candidate.entry) {
                    LoadedManifest::Found(_pin, manifest) => Some(manifest.evidence.programs),
                    _ => None,
                },
            )
            .flatten()
            .filter_map(|program| surroundings.locate(&program))
            .filter(|program| {
                surroundings
                    .cache
                    .immutable
                    .readable_program(program, || self.recipe.digest(program).is_some())
            })
            .collect()
    }

    /// A local build may keep a silent script fresh if a normal cache lookup
    /// would install exactly the same empty result at the same location.
    pub(crate) fn matches_empty(&self, cmd: &ProcessBuilder, out: &Path) -> bool {
        if self.previous != PreviousFiles::Absent {
            return false;
        }
        let Ok(Match::Finished(run)) = self.find(cmd) else {
            return false;
        };
        let output = run.output;
        run.missing_programs.is_empty()
            && output.out == out
            && output.stdout.is_empty()
            && output.stderr.is_empty()
            && output.files.is_empty()
            && output.tree.directories.is_empty()
            && output.tree.links.is_empty()
    }

    fn find(&self, cmd: &ProcessBuilder) -> Result<Match, Miss> {
        self.find_excluding(cmd, &BTreeSet::new())
    }

    pub(crate) fn alternative(
        &self,
        cmd: &ProcessBuilder,
        failed: &BTreeSet<ContentHash>,
    ) -> Option<Finished> {
        if !self.recipe.native_folder {
            return None;
        }
        match self.find_excluding(cmd, failed) {
            Ok(Match::Finished(run)) => Some(run),
            _ => None,
        }
    }

    fn find_excluding(
        &self,
        cmd: &ProcessBuilder,
        failed: &BTreeSet<ContentHash>,
    ) -> Result<Match, Miss> {
        let store = &self.recipe.surroundings.cache.store;
        let mut requires_folder = None;
        let mut closest = FailedCheck::Index;
        for candidate in store.read_index(self.recipe.key).candidates {
            if failed.contains(&candidate.entry) {
                continue;
            }
            let LoadedManifest::Found(_pin, manifest) =
                store.load_manifest::<Manifest>(candidate.entry)
            else {
                closest = closest.max(FailedCheck::Manifest);
                continue;
            };
            let request = if matches!(manifest.result, RunResult::BuildDirectory { .. }) {
                let Some(destination) = self.destination() else {
                    closest = closest.max(FailedCheck::Destination);
                    continue;
                };
                destination.request_hash(self)
            } else {
                self.digest
            };
            if manifest.evidence.request != request {
                closest = closest.max(FailedCheck::Request);
                continue;
            }
            if requires_folder.is_some() && matches!(manifest.result, RunResult::RequiresFolder {})
            {
                continue;
            }
            if let Err(check) = self.check_inputs(&manifest.evidence, cmd, None, None) {
                closest = closest.max(check);
                continue;
            }
            closest = FailedCheck::Output;
            if matches!(manifest.result, RunResult::BuildDirectory { .. })
                && (candidate.request.is_none()
                    || candidate.request != manifest.evidence.digest(SCRIPT_DIRECTORY_DOMAIN).ok()
                    || !candidate.env.is_empty()
                    || !candidate.files.is_empty())
            {
                continue;
            }
            match self.resolve(candidate.entry, manifest) {
                Ok(Match::RequiresFolder(conditions)) => requires_folder = Some(conditions),
                Ok(run) => {
                    store.touch_index(self.recipe.key);
                    return Ok(run);
                }
                Err(error) => tracing::debug!(%error, "invalid result of a build script"),
            }
        }
        requires_folder
            .map(Match::RequiresFolder)
            .ok_or(closest.reason())
    }

    fn resolve(&self, entry: ContentHash, manifest: Manifest) -> CargoResult<Match> {
        let (stdout, stderr, tree) = match manifest.result {
            RunResult::Finished {
                stdout,
                stderr,
                tree,
            } => (stdout, stderr, tree),
            RunResult::BuildDirectory { .. } => {
                ensure!(
                    self.destination().is_some()
                        && manifest.folder.is_none()
                        && manifest.evidence.initial.is_none(),
                    "unexpected build directory"
                );
                return Ok(Match::Directory(Box::new(directory::Saved {
                    entry,
                    manifest,
                })));
            }
            RunResult::RequiresFolder {} => {
                ensure!(
                    !self.recipe.private_native_output(),
                    "unexpected folder promotion"
                );
                return Ok(Match::RequiresFolder(manifest.evidence));
            }
            RunResult::Local {} => return Ok(Match::Local),
        };
        let folder = manifest.folder.context("missing folder")?;
        ensure!(
            manifest
                .evidence
                .initial
                .as_ref()
                .map_or(!folder.has_parent(), |name| self.recipe.native_folder
                    && folder.has_parent()
                    && *name == folder),
            "incorrect initial folder"
        );
        let output = self.place(folder, tree, manifest.files, &stdout, &stderr)?;
        Ok(Match::Finished(Finished {
            entry,
            output,
            missing_programs: manifest.evidence.missing_programs,
        }))
    }

    /// Adapt the output of a script to this worktree and to a folder.
    fn place(
        &self,
        folder: FolderName,
        tree: Tree,
        files: BTreeMap<PathBuf, StoredFile>,
        stdout: &str,
        stderr: &str,
    ) -> CargoResult<ScriptOutput> {
        let names = tree.directories.iter().chain(tree.links.keys());
        ensure!(
            names.chain(files.keys()).all(|name| is_plain(name)),
            "invalid name"
        );
        let out = self.recipe.folders.path(&folder);
        let relocation = self.recipe.surroundings.relocation(Some(&out));
        let specialize = |text: &str| relocation.specialize(text).context("invalid output");
        Ok(ScriptOutput {
            stdout: specialize(stdout)?,
            stderr: specialize(stderr)?,
            out,
            folder,
            files,
            tree,
        })
    }

    /// Whether this worktree has the same inputs as an earlier run.
    fn check_inputs(
        &self,
        conditions: &Conditions,
        cmd: &ProcessBuilder,
        staging: Option<&tempfile::TempDir>,
        started: Option<FileTime>,
    ) -> Result<(), FailedCheck> {
        let surroundings = &self.recipe.surroundings;
        // The environment is much faster to compare than files.
        if conditions
            .env
            .iter()
            .any(|variable| self.value_digest(cmd, &variable.name) != variable.value_hash)
        {
            return Err(FailedCheck::Environment);
        }
        let intermediate = conditions
            .parents
            .intermediate_roots(&self.relocation)
            .ok_or(FailedCheck::Inputs)?;
        if !conditions.parents.matches(&self.relocation)
            || conditions.inputs.iter().any(|input| {
                !surroundings.has_state(input, &intermediate, staging, started, &self.out)
            })
        {
            return Err(FailedCheck::Inputs);
        }
        if !self.uses_no_other_variable(conditions, cmd) {
            return Err(FailedCheck::NewVariable);
        }
        Ok(())
    }

    /// Check variables that the earlier run did not have.
    fn uses_no_other_variable(&self, conditions: &Conditions, cmd: &ProcessBuilder) -> bool {
        let mut names = self.inherited_names(cmd);
        names.retain(|name| {
            let Some(name) = name.to_str() else {
                return true;
            };
            !conditions.unused.contains(name)
                && !conditions.env.iter().any(|variable| variable.name == name)
        });
        if names.is_empty() {
            return true;
        }
        let programs: Option<Vec<_>> = (conditions.programs.iter())
            .map(|program| self.recipe.surroundings.locate(program))
            .collect();
        programs
            .and_then(|programs| self.mentioned(&names, programs.iter().map(PathBuf::as_path)))
            .is_some_and(|mentioned| mentioned.is_empty())
    }

    /// Return the variables that the script inherits from the user.
    fn inherited_names(&self, cmd: &ProcessBuilder) -> BTreeSet<OsString> {
        let cache = &self.recipe.surroundings.cache;
        cache
            .environment
            .relevant(Recipient::BuildScript)
            .filter(|name| {
                valid_env_name(name)
                    && cmd
                        .get_envs()
                        .get(*name)
                        .is_none_or(|value| cache.translated_output(name, value.as_deref()))
            })
            .map(OsString::from)
            .collect()
    }

    /// Return the names that occur in the script or in another program.
    fn mentioned<'a>(
        &'a self,
        names: &BTreeSet<OsString>,
        programs: impl Iterator<Item = &'a Path>,
    ) -> Option<BTreeSet<OsString>> {
        if self.recipe.surroundings.cache.environment.is_closed() {
            // The script can use everything that it sees.
            return Some(names.clone());
        }
        let cache = &self.recipe.surroundings.cache;
        // Every script can start a program.
        let mut mentioned: BTreeSet<_> =
            (names.iter().filter(|name| *name == SEARCH_PATH).cloned()).collect();
        for path in programs.chain([self.program.as_path()]) {
            mentioned.append(&mut cache.mentions.find_program(
                path,
                names,
                &cache.immutable,
                &cache.store.layout.root,
                || self.recipe.digest(path),
            )?);
        }
        Some(mentioned)
    }

    fn value_digest(&self, cmd: &ProcessBuilder, name: &str) -> Option<ContentHash> {
        let value = cmd.get_env(name)?;
        let value = self.relocation.generalize(value.as_encoded_bytes())?;
        Some(ContentHash::of_bytes(&value))
    }

    /// The folder of files that contain its path. They are not known before
    /// the script runs, so the inputs identify them.
    fn fixed_folder(&self, conditions: &Conditions) -> CargoResult<FolderName> {
        let digest = conditions.digest(SCRIPT_FOLDER_INPUTS_DOMAIN)?;
        Ok(self.folder_name(digest))
    }

    fn folder_name(&self, digest: ContentHash) -> FolderName {
        FolderName::new(digest, &self.recipe.package, &self.recipe.version)
    }

    /// Wait for a concurrent trial's result, but never queue a second
    /// speculative execution behind it if it could not publish.
    fn claim_for_run<W>(
        &self,
        name: FolderName,
        begin_wait: impl FnOnce() -> W,
    ) -> CargoResult<Option<Claim<'_>>> {
        let folders = &self.recipe.folders;
        let Some(lock) = folders.try_lock(&name)? else {
            ensure!(self.recipe.may_wait, "script output folder is busy");
            let _wait = begin_wait();
            tracing::debug!("waiting for a concurrent build script trial");
            drop(folders.lock(&name)?);
            return Ok(None);
        };
        self.create_claim(name, lock)
    }

    /// Return `None` if the folder already exists.
    fn claim(&self, name: FolderName) -> CargoResult<Option<Claim<'_>>> {
        let folders = &self.recipe.folders;
        // The parent can be running a script while holding the claim.
        // A busy folder is unavailable, not a completed installation.
        let lock = if self.recipe.may_wait {
            folders.lock(&name)?
        } else {
            folders
                .try_lock(&name)?
                .context("script output folder is busy")?
        };
        self.create_claim(name, lock)
    }

    fn create_claim(&self, name: FolderName, lock: StorageLock) -> CargoResult<Option<Claim<'_>>> {
        let folders = &self.recipe.folders;
        let Some(path) = folders.create(&name)? else {
            return Ok(None);
        };
        Ok(Some(Claim {
            folders,
            name,
            path,
            state: ClaimState::Incomplete,
            _lock: lock,
        }))
    }

    /// Inputs are not yet known, so the folder name cannot be derived from
    /// the request alone. Reserve an unused name exclusively. Only a verified
    /// manifest may later advertise it, together with the observed inputs.
    pub(crate) fn initial_folder(&self) -> Option<Initial<'_>> {
        if !self.recipe.native_folder || self.previous != PreviousFiles::Absent {
            return None;
        }
        let name = self
            .folder_name(ContentHash::of_bytes(&rand::random::<[u8; 32]>()))
            .with_parent();
        let folders = &self.recipe.folders;
        let lock = folders
            .lock(&name)
            .inspect_err(|error| tracing::debug!(%error,"could not lock initial script folder"))
            .ok()?;
        let path = folders
            .create_private(&name)
            .inspect_err(|error| tracing::debug!(%error,"could not create initial script folder"))
            .ok()?;
        Some(Initial {
            claim: Claim {
                folders,
                name,
                path,
                state: ClaimState::Incomplete,
                _lock: lock,
            },
            sealed: None,
        })
    }

    /// Observe the next run in the ordinary `OUT_DIR`, either to share its result
    /// or to find out which hidden programs it looks for.
    pub(crate) fn watch(
        &self,
        cmd: &mut ProcessBuilder,
        out: &Path,
    ) -> CargoResult<Option<Watch<'_>>> {
        let surroundings = &self.recipe.surroundings;
        match self.previous {
            PreviousFiles::Present if !surroundings.cache.environment.is_closed() => Ok(None),
            PreviousFiles::Absent | PreviousFiles::Present => {
                Ok(Some(surroundings.watch(cmd, out)?))
            }
        }
    }

    /// Establish a single publication guard before rechecking the inputs
    /// that selected this folder. Keep the watch (and its temporary directory)
    /// alive until a decision has been made, including on failure.
    pub(crate) fn prepare_trial(
        &self,
        rerun: &Rerun<'_>,
        cmd: &ProcessBuilder,
        timestamp: &Path,
        invocation: FileTime,
    ) -> CargoResult<Option<(ProcessBuilder, Watch<'_>, FileTime)>> {
        let mut trial = cmd.clone();
        trial.env("OUT_DIR", rerun.path());
        let watch = self.recipe.surroundings.watch(&mut trial, rerun.path())?;
        let started = watch.start(timestamp, invocation);
        if !self.trial_inputs_match(rerun, cmd, started) {
            return Ok(None);
        }
        tracing::debug!("starting a build script trial in a permanent folder");
        Ok(Some((trial, watch, started)))
    }

    /// Prepare the folder of a finished run for this worktree. `write` records
    /// the use of the folder in the given file.
    pub(crate) fn install(
        &self,
        run: &ScriptOutput,
        sealed: Option<Rerun<'_>>,
        record: &Path,
        write: impl FnOnce(&ScriptOutput) -> CargoResult<()>,
    ) -> CargoResult<u64> {
        let mut bytes = 0;
        let folders = &self.recipe.folders;
        let expected = sealed::fingerprint(&run.out, &run.tree, &run.files);
        if let Some(rerun) = sealed {
            // Release our exclusive claim after publication, before
            // recording this worktree's use. The result is immutable.
            ensure!(
                rerun.claim.state == ClaimState::Complete && rerun.claim.name == run.folder,
                "unexpected script output folder"
            );
        } else if !folders.installed(&run.folder)?
            && let Some(mut claim) = self.claim(run.folder.clone())?
        {
            let store = &self.recipe.surroundings.cache.store;
            for name in &run.tree.directories {
                fs::create_dir(claim.path.join(name))?;
            }
            for (name, file) in &run.files {
                bytes += store.materialize_object(file, &claim.path.join(name))?;
            }
            for (name, target) in &run.tree.links {
                symlink(target, &claim.path.join(name))?;
            }
            claim.seal()?;
        } else {
            // A sealed folder may also have appeared while we waited for the
            // claim. Check either winner before replacing the local output
            // or recording its use. Other builds may still need the folder.
            folders.check_public(&run.folder)?;
            ensure!(
                sealed::inspect(&run.out)? == expected,
                "shared script folder does not match its manifest"
            );
        }
        sealed::record(record, run.stdout.as_bytes(), expected)?;
        write(run)?;
        folders.retain(&run.folder, record)?;
        Ok(bytes)
    }

    /// Judge a successful run without ever retrying it.
    pub(crate) fn finish(
        &self,
        initial: Option<&mut Initial<'_>>,
        watch: Option<Watch<'_>>,
        cmd: &ProcessBuilder,
        output: &std::process::Output,
        parsed: &BuildOutput,
        started: FileTime,
        measurement: Option<&Measurement>,
    ) -> CargoResult<Verdict> {
        if self.previous == PreviousFiles::Present {
            if let Some(watch) = watch {
                watch.abandon();
            }
            return Ok(if self.previous_native_output() {
                Verdict::private_output(NativeOutput::Destination)
            } else {
                Verdict::Local
            });
        }
        let Some(watch) = watch else {
            return Ok(Verdict::Local);
        };
        let written = initial
            .as_deref()
            .map_or(self.out.as_path(), Initial::path)
            .to_owned();
        let fixed_temporary = self.recipe.fixed_run.is_some() && watch.fixed_temporary();
        let observed = watch.finish(started, self.dependency_outputs());
        // Native output verification checks that the temporary directory
        // has already gone away. Only a trial needs it during rejection.
        drop(watch);
        let evidence = match observed {
            Ok(evidence) => evidence,
            Err(Unshared { reason, placement }) => {
                let output = match placement {
                    // A withheld run may have written its output path into
                    // other files, including through a storage alias. The
                    // first uncovered input need not be that write.
                    Some(Placement::Anywhere) if initial.is_none() => {
                        let (folder, tree, files) = self.store_by_contents(&written)?;
                        (self.generalize(&written, output))
                            .map(|(stdout, stderr)| {
                                self.place(folder, tree, files, &stdout, &stderr)
                            })
                            .transpose()?
                    }
                    _ => None,
                };
                return Ok(Verdict::Withheld { reason, output });
            }
        };
        if let Some(initial) = initial.as_deref()
            && (!initial.claim.folders.only_output(&initial.claim.name)
                || self.generalize(&written, output).is_none())
        {
            return Ok(Verdict::Local);
        }
        let placement = evidence.placement;
        let Some(mut conditions) = self.conditions(evidence, cmd, parsed) else {
            return Ok(Verdict::Local);
        };
        // Even when the paths are absent in plain text, a tool can encode
        // them or derive archive member names from a directory hash. Keep
        // every initial installation at its exact location and include that
        // input in the provider's conflict check.
        if let Some(initial) = initial {
            let claim = &mut initial.claim;
            if !sealed::may_seal(&claim.path, None)? {
                return Ok(Verdict::Local);
            }
            let (tree, files) = self.store(&claim.path)?;
            claim.seal()?;
            // A failed publication can still leave a valid local run.
            initial.sealed = Some(sealed::fingerprint(&claim.path, &tree, &files));
            conditions.initial = Some(claim.name.clone());
            return self.share(
                conditions,
                &claim.path,
                claim.name.clone(),
                tree,
                files,
                output,
                measurement,
                None,
            );
        }
        if placement != Placement::Anywhere {
            if placement == Placement::Dependency || self.recipe.private_native_output() {
                if !fixed_temporary {
                    return Ok(Verdict::private_output(NativeOutput::Temporary));
                }
                let destination = match &self.directory {
                    Some(Ok(destination)) => destination,
                    Some(Err(reason)) => return Ok(Verdict::private_output(*reason)),
                    None => return Ok(Verdict::Local),
                };
                return self.record_directory(
                    destination,
                    conditions,
                    output,
                    started,
                    measurement,
                );
            }
            let result = RunResult::RequiresFolder {};
            self.publish(
                &Manifest::without_files(conditions, result),
                measurement,
                None,
            )?;
            return Ok(Verdict::Local);
        }
        let (folder, tree, files) = self.store_by_contents(&written)?;
        self.share(
            conditions,
            &written,
            folder,
            tree,
            files,
            output,
            measurement,
            None,
        )
    }

    /// Judge a run in a permanent folder. Only a shared result can replace
    /// execution in the ordinary `OUT_DIR`. Preserve the reason for withholding
    /// it so a transient input change does not rule out a future attempt.
    pub(crate) fn finish_in(
        &self,
        rerun: &mut Rerun<'_>,
        watch: &Watch<'_>,
        cmd: &ProcessBuilder,
        output: &std::process::Output,
        parsed: &BuildOutput,
        started: FileTime,
        measurement: Option<&Measurement>,
    ) -> CargoResult<Verdict> {
        let evidence = match watch.finish(started, &[]) {
            Ok(evidence) => evidence,
            Err(Unshared { reason, .. }) => {
                tracing::debug!(%reason, "discarding the folder of a build script");
                return Ok(Verdict::Withheld {
                    reason,
                    output: None,
                });
            }
        };
        let Some(conditions) = self.conditions(evidence, cmd, parsed) else {
            return Ok(Verdict::Local);
        };
        let claim = &mut rerun.claim;
        if !sealed::may_seal(&claim.path, Some(watch.temporary()))? {
            return Ok(Verdict::Local);
        }
        let (tree, files) = self.store(&claim.path)?;
        let (path, name) = (claim.path.clone(), claim.name.clone());
        self.share(
            conditions,
            &path,
            name,
            tree,
            files,
            output,
            measurement,
            Some(claim),
        )
    }

    /// A trial cannot publish if a known input already fails the timestamp
    /// guard. Check again after failure, including an unsuccessful command
    /// with no observation, before attributing it to the original inputs.
    fn trial_inputs_match(
        &self,
        rerun: &Rerun<'_>,
        cmd: &ProcessBuilder,
        started: FileTime,
    ) -> bool {
        self.check_inputs(&rerun.conditions, cmd, None, Some(started))
            .is_ok()
    }

    /// Remember that running the script in a permanent folder is futile.
    pub(crate) fn reject(
        &self,
        rerun: Rerun<'_>,
        cmd: &ProcessBuilder,
        started: FileTime,
        measurement: Option<&Measurement>,
    ) {
        if !self.trial_inputs_match(&rerun, cmd, started) {
            tracing::debug!("discarding a rejected folder after its inputs changed");
            return;
        }
        let manifest = Manifest::without_files(rerun.conditions, RunResult::Local {});
        if let Err(error) = self.publish(&manifest, measurement, None) {
            tracing::debug!(%error, "failed to record a rejected folder");
        }
    }

    fn conditions(
        &self,
        evidence: Evidence,
        cmd: &ProcessBuilder,
        parsed: &BuildOutput,
    ) -> Option<Conditions> {
        let names = self.inherited_names(cmd);
        let programs = evidence.programs.iter().map(PathBuf::as_path);
        let mentioned: BTreeSet<_> = (self.mentioned(&names, programs)?.into_iter())
            .filter_map(|name| name.into_string().ok())
            .collect();
        // Cargo supplies the installed folder as OUT_DIR. A fresh initial
        // name is never an environment input from the calling worktree.
        let declared = parsed
            .rerun_if_env_changed
            .iter()
            .filter(|name| !self.recipe.native_folder || *name != "OUT_DIR");
        let used: BTreeSet<_> = declared.chain(&mentioned).cloned().collect();
        Some(Conditions {
            request: self.digest,
            initial: None,
            parents: evidence.parents,
            inputs: evidence.inputs,
            env: (used.iter())
                .map(|name| CandidateEnv {
                    name: name.clone(),
                    value_hash: self.value_digest(cmd, name),
                })
                .collect(),
            programs: (evidence.programs.iter())
                .map(|program| self.recipe.surroundings.rooted(program))
                .collect::<Option<_>>()?,
            unused: (names.into_iter())
                .filter_map(|name| name.into_string().ok())
                .filter(|name| !used.contains(name))
                .collect(),
            missing_programs: evidence.missing_programs,
        })
    }

    /// Copy the files in the ordinary `OUT_DIR` to the storage, and name their
    /// folder after them.
    fn store_by_contents(
        &self,
        written: &Path,
    ) -> CargoResult<(FolderName, Tree, BTreeMap<PathBuf, StoredFile>)> {
        let (tree, files) = self.store(written)?;
        let mut hash = KeyHasher::new(SCRIPT_FOLDER_CONTENTS_DOMAIN);
        hash.field("tree", &serde_json::to_vec(&(&tree, &files))?);
        Ok((self.folder_name(hash.finish_hash()), tree, files))
    }

    /// Replace the locations in the messages of a script that wrote its files
    /// to `written`.
    fn generalize(
        &self,
        written: &Path,
        output: &std::process::Output,
    ) -> Option<(String, String)> {
        let relocation = self.recipe.surroundings.relocation(Some(written));
        let parent = self
            .recipe
            .folders
            .parent_digest(written)
            .map(|name| memchr::memmem::Finder::new(name.as_bytes()));
        let generalize = |text: &[u8]| {
            if parent
                .as_ref()
                .is_some_and(|marker| relocation.references_parent(marker, text))
            {
                return None;
            }
            let text = String::from_utf8(relocation.generalize(text)?).ok()?;
            // Every complete OUT_DIR must also have generalized.
            (!parent
                .as_ref()
                .is_some_and(|marker| marker.find(text.as_bytes()).is_some()))
            .then_some(text)
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        Some((generalize(&output.stdout)?, generalize(stderr.as_bytes())?))
    }

    /// Copy the files of a run to the storage.
    fn store(&self, directory: &Path) -> CargoResult<(Tree, BTreeMap<PathBuf, StoredFile>)> {
        let store = &self.recipe.surroundings.cache.store;
        Self::collect_files(directory, |path, digest| {
            Ok(store.store_object(path, digest)?.file)
        })
    }

    fn collect_files(
        directory: &Path,
        mut record: impl FnMut(&Path, ContentHash) -> CargoResult<StoredFile>,
    ) -> CargoResult<(Tree, BTreeMap<PathBuf, StoredFile>)> {
        let mut tree = Tree::default();
        let mut files = BTreeMap::new();
        let mut buffer = None;
        for entry in walkdir::WalkDir::new(directory).min_depth(1) {
            let entry = entry?;
            let name = entry.path().strip_prefix(directory)?.to_owned();
            ensure!(name.to_str().is_some(), UnsupportedOutput::Name);
            let kind = entry.file_type();
            if kind.is_dir() {
                tree.directories.insert(name);
            } else if kind.is_symlink() {
                let target = fs::read_link(entry.path())?;
                ensure!(target.to_str().is_some(), UnsupportedOutput::Name);
                tree.links.insert(name, target);
            } else {
                ensure!(kind.is_file(), UnsupportedOutput::FileType);
                let digest = fs::File::open(entry.path())
                    .ok()
                    .and_then(|file| {
                        let buffer = buffer.get_or_insert_with(|| vec![0; 64 * 1024]);
                        super::digest_with_buffer(file, buffer)
                    })
                    .context("unreadable file")?;
                files.insert(name, record(entry.path(), digest)?);
            }
        }
        Ok((tree, files))
    }

    #[expect(clippy::too_many_arguments, reason = "the parts of a manifest")]
    fn share(
        &self,
        conditions: Conditions,
        written: &Path,
        folder: FolderName,
        tree: Tree,
        files: BTreeMap<PathBuf, StoredFile>,
        output: &std::process::Output,
        measurement: Option<&Measurement>,
        trial: Option<&mut Claim<'_>>,
    ) -> CargoResult<Verdict> {
        let Some((stdout, stderr)) = self.generalize(written, output) else {
            return Ok(Verdict::Local);
        };
        let manifest = Manifest {
            evidence: conditions,
            result: RunResult::Finished {
                stdout,
                stderr,
                tree,
            },
            folder: Some(folder),
            files,
        };
        let (entry, status) = self.publish(&manifest, measurement, trial)?;
        Ok(match self.resolve(entry, manifest)? {
            Match::Finished(run) => Verdict::Shared(run, status),
            Match::RequiresFolder(_) | Match::Local | Match::Directory(_) => Verdict::Local,
        })
    }

    fn publish(
        &self,
        manifest: &Manifest,
        measurement: Option<&Measurement>,
        trial: Option<&mut Claim<'_>>,
    ) -> CargoResult<(ContentHash, PublicationStatus)> {
        let cache = &self.recipe.surroundings.cache;
        let domain = match &manifest.result {
            RunResult::Finished { .. } => SCRIPT_FINISHED_DOMAIN,
            RunResult::BuildDirectory { .. } => SCRIPT_DIRECTORY_DOMAIN,
            RunResult::RequiresFolder {} => SCRIPT_REQUIRES_FOLDER_DOMAIN,
            RunResult::Local {} => SCRIPT_LOCAL_DOMAIN,
        };
        let (entry, _pin) = cache.store.write_manifest(manifest)?;
        let publication = Publication {
            local_turn: None,
            local_registry: false,
            validation: None,
            cache: cache.clone(),
            key: self.recipe.key,
            candidate: Candidate {
                request: Some(manifest.evidence.digest(domain)?),
                files: Vec::new(),
                env: Vec::new(),
                entry,
            },
        };
        // Keep the exclusive trial claim disposable through every fallible
        // preparation step. Once publication starts, even an index error can
        // leave a pending upload, so never discard the sealed folder.
        if let Some(claim) = trial {
            claim.seal()?;
        }
        Ok((entry, publication.publish(measurement, None)))
    }
}

enum Match {
    Finished(Finished),
    Directory(Box<directory::Saved>),
    RequiresFolder(Conditions),
    Local,
}

/// Ordered by how far a candidate got. Script inputs live in the manifest,
/// and checking for new variables can require scanning programs after files.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum FailedCheck {
    Index,
    Manifest,
    /// The private directory cannot be installed here. We don't yet know
    /// whether the request would match.
    Destination,
    Request,
    Environment,
    Inputs,
    NewVariable,
    Output,
}

impl FailedCheck {
    fn reason(self) -> Miss {
        match self {
            Self::Index => Miss::EmptyIndex,
            Self::Manifest => Miss::ManifestUnavailable,
            Self::Destination => Miss::NoMatch,
            Self::Request => Miss::RequestMismatch,
            Self::Environment | Self::NewVariable => Miss::EnvironmentMismatch,
            Self::Inputs => Miss::ChangedInputs,
            Self::Output => Miss::StageError,
        }
    }
}

/// Whether a name from a manifest stays inside of the folder.
fn is_plain(name: &Path) -> bool {
    within_root(name)
        && (name.components()).all(|part| matches!(part, std::path::Component::Normal(_)))
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Observation is not available, so no result contains a link.
#[cfg(not(unix))]
fn symlink(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_storage::store::{OutputDigest, encode_manifest};

    #[test]
    fn generated_records_cannot_drop_duplicate_or_ineligible_inputs() {
        let input = Some((
            OsString::from("/out/private.rs"),
            ContentHash::of_bytes(b""),
        ));
        assert!(generated_files([input.clone(), input.clone()].into_iter()).is_none());
        assert!(generated_files([input, None].into_iter()).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installed_script_files_must_match_the_flat_manifest() -> CargoResult<()> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let out = temp.path().join("out");
        fs::create_dir(&out)?;
        let path = out.join("empty");
        fs::write(&path, b"")?;
        let hash = ContentHash::of_bytes(b"");
        let run = ScriptOutput {
            stdout: String::new(),
            stderr: String::new(),
            out: out.clone(),
            folder: FolderName::new(hash, "member", "1"),
            files: BTreeMap::from([(
                PathBuf::from("empty"),
                StoredFile {
                    hash,
                    mode: Some(0o644),
                },
            )]),
            tree: Tree::default(),
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
        let verify = |expected: Option<&ScriptOutput>| -> CargoResult<_> {
            fs::set_permissions(&out, fs::Permissions::from_mode(0o555))?;
            let digest = verified_script_files(
                &out,
                expected.map_or(ScriptFiles::Recorded, ScriptFiles::Produced),
            );
            fs::set_permissions(&out, fs::Permissions::from_mode(0o755))?;
            Ok(digest)
        };
        let proof = verify(Some(&run))?.unwrap();
        assert_eq!(verify(None)?, Some(proof));
        fs::set_permissions(&out, fs::Permissions::from_mode(0o555))?;
        assert_eq!(
            verified_script_files(&out, ScriptFiles::Restored(&run)),
            Some(proof)
        );
        fs::set_permissions(&out, fs::Permissions::from_mode(0o755))?;
        let extra = out.join("extra");
        fs::write(&extra, b"")?;
        fs::set_permissions(&extra, fs::Permissions::from_mode(0o444))?;
        assert_eq!(verify(Some(&run))?, None);
        assert_ne!(verify(None)?, Some(proof));
        fs::remove_file(extra)?;
        fs::remove_file(&path)?;
        assert_eq!(verify(Some(&run))?, None);
        fs::write(&path, b"changed")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
        assert_eq!(verify(Some(&run))?, None);
        assert_ne!(verify(None)?, Some(proof));
        fs::hard_link(&path, temp.path().join("alias"))?;
        assert_eq!(verify(None)?, None);
        fs::remove_file(&path)?;
        symlink(&temp.path().join("alias"), &path)?;
        assert_eq!(verify(None)?, None);
        Ok(())
    }

    #[test]
    fn script_output_digests_are_independent_across_files() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let large = vec![0xa5; 64 * 1024 + 17];
        let entries: [(&str, &[u8]); 3] = [("large", &large), ("short", b"abc"), ("empty", b"")];
        for (name, bytes) in entries {
            fs::write(dir.path().join(name), bytes)?;
        }
        let (_, files) = Request::collect_files(dir.path(), |path, hash| {
            Ok(StoredFile::new(hash, &path.metadata()?))
        })?;
        assert_eq!(files.len(), entries.len());
        for (name, bytes) in entries {
            assert_eq!(files[Path::new(name)].hash, ContentHash::of_bytes(bytes));
            assert_eq!(fs::read(dir.path().join(name))?, bytes);
        }
        Ok(())
    }

    #[test]
    fn permanent_output_limits_do_not_mask_storage_failures() {
        use crate::shared_storage::store::{MAX_MANIFEST, decode_manifest};

        let bytes = vec![0; MAX_MANIFEST as usize + 1];
        let limit = decode_manifest::<()>(&bytes).unwrap_err();
        assert!(!Verdict::retryable(&Err(limit.context("publish"))));
        assert!(!Verdict::retryable(
            &Err(UnsupportedOutput::FileType.into())
        ));
        let storage = std::io::Error::other("oversized manifest");
        assert!(Verdict::retryable(&Err(storage.into())));
    }

    #[test]
    fn script_misses_follow_lookup_order() {
        let checks = [
            (FailedCheck::Index, "empty-index"),
            (FailedCheck::Manifest, "manifest-unavailable"),
            (FailedCheck::Destination, "no-match"),
            (FailedCheck::Request, "request-mismatch"),
            (FailedCheck::Environment, "environment-mismatch"),
            (FailedCheck::Inputs, "changed-inputs"),
            (FailedCheck::NewVariable, "environment-mismatch"),
            (FailedCheck::Output, "stage-error"),
        ];
        assert!(checks.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for (check, label) in checks {
            assert_eq!(serde_json::to_value(check.reason()).unwrap(), label);
        }
    }

    #[test]
    fn independent_fixed_folders_survive_provider_merge() -> CargoResult<()> {
        use crate::shared_storage::store::Index;

        let producer = |location: &[u8]| -> CargoResult<Index> {
            let entry = ContentHash::of_bytes(location);
            let conditions = Conditions {
                request: ContentHash::of_bytes(b"same request"),
                initial: Some(FolderName::new(entry, "native", "1.0.0").with_parent()),
                parents: Parents::default(),
                inputs: Vec::new(),
                env: Vec::new(),
                programs: Vec::new(),
                unused: BTreeSet::new(),
                missing_programs: BTreeSet::new(),
            };
            Ok(Index::new(vec![Candidate {
                request: Some(conditions.digest(SCRIPT_FINISHED_DOMAIN)?),
                ..Candidate::unconditional(entry)
            }]))
        };
        let merged = producer(b"one")?.merge_newer_with_limit(producer(b"two")?, 8, &mut |_| {
            panic!("distinct input paths must not trigger an output conflict")
        })?;
        assert_eq!(merged.candidates.len(), 2);
        Ok(())
    }

    #[test]
    fn messages_do_not_change_the_output() -> CargoResult<()> {
        let hash = ContentHash::of_bytes(b"contents");
        let output = |stdout: &str, stderr: &str, file: &str| {
            let tree = Tree::default();
            let file_of_script = StoredFile { hash, mode: None };
            OutputDigest::of_manifest(&encode_manifest(&Manifest {
                evidence: Conditions {
                    request: hash,
                    initial: None,
                    parents: Parents::default(),
                    inputs: Vec::new(),
                    env: Vec::new(),
                    programs: Vec::new(),
                    unused: BTreeSet::new(),
                    missing_programs: BTreeSet::new(),
                },
                result: RunResult::Finished {
                    stdout: stdout.to_owned(),
                    stderr: stderr.to_owned(),
                    tree,
                },
                folder: Some(FolderName::new(hash, "member", "0.1.0")),
                files: BTreeMap::from([(file.into(), file_of_script)]),
            })?)
        };
        let expected = output("cargo:rustc-cfg=a\ncargo:key=value\n", "", "stderr")?;
        for (stdout, stderr) in [
            ("took 1 s\ncargo:rustc-cfg=a\ncargo:key=value\n", ""),
            ("cargo:rustc-cfg=a\ncargo:key=value\n", "took 1 s"),
            (
                "cargo::warning=took 1 s\ncargo:warning=x\ncargo:rustc-cfg=a\ncargo:key=value",
                "",
            ),
        ] {
            assert_eq!(output(stdout, stderr, "stderr")?, expected);
        }
        // A file can have the name of a stream.
        assert_ne!(
            output("cargo:rustc-cfg=a\ncargo:key=value\n", "", "stdout")?,
            expected
        );
        assert_ne!(output("cargo:rustc-cfg=a\n", "", "stderr")?, expected);
        assert_ne!(
            output("cargo:rustc-cfg=a\ncargo:key=other\n", "", "stderr")?,
            expected
        );
        Ok(())
    }
}
