//! Reuse the runs of build scripts.
//!
//! Cargo observes each run. If it had no effect besides its output, the result
//! is valid wherever its inputs are the same: the program, the variables that
//! Cargo sets, and the files and inherited variables that the script used.
//!
//! The files get a permanent folder that every worktree uses as `OUT_DIR`, see
//! [`folders`](crate::shared_storage::folders). Usually Cargo moves them there
//! after the first run. This is not possible if they contain the path of
//! `OUT_DIR`. The next worktree then runs the script in the permanent folder,
//! whose name follows from the inputs of the first run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context as _, ensure};
use cargo_util::{ProcessBuilder, paths};
use filetime::FileTime;
use serde::{Deserialize, Serialize};

use super::effects::{Evidence, Placement, Surroundings, Unshared, Watch};
use super::environment::SEARCH_PATH;
use super::lease::Turn;
use super::macros::Withheld;
use super::relocation::Relocation;
use super::report::{Measurement, PublicationStatus};
use super::{
    Admission, BuildRunner, Candidate, CandidateEnv, CandidateFile, ContentHash, KeyHasher,
    LookupKey, Publication, RootedPath, StoredFile, Unit, valid_env_name, within_root,
};
use crate::CargoResult;
use crate::compiler::BuildOutput;
use crate::compiler::build_environment::Recipient;
use crate::shared_storage::folders::{FolderName, Folders};
use crate::shared_storage::locking::StorageLock;
use crate::shared_storage::store::LoadedManifest;

const SCRIPT_FINISHED_DOMAIN: &str = "script-finished-v1";
const SCRIPT_FOLDER_CONTENTS_DOMAIN: &str = "script-folder-contents-v1";
const SCRIPT_FOLDER_INPUTS_DOMAIN: &str = "script-folder-inputs-v1";
const SCRIPT_LOCAL_DOMAIN: &str = "script-local-v1";
const SCRIPT_REQUIRES_FOLDER_DOMAIN: &str = "script-requires-folder-v1";
const SCRIPT_RUN_DOMAIN: &str = "cargo-script-run-v1";
const SCRIPT_RUN_REQUEST_DOMAIN: &str = "script-run-request-v1";
const SCRIPT_TURN_DOMAIN: &str = "script-turn-v1";

/// Variables that Cargo sets for a single run. None of them changes the
/// result, or observation covers what the script does with it.
const VOLATILE: [&str; 3] = ["CARGO_MAKEFLAGS", "NUM_JOBS", "OUT_DIR"];

/// Everything about the run of a script that is known before it starts.
pub(crate) struct Recipe {
    surroundings: Surroundings,
    key: LookupKey,
    package: String,
    version: String,
    folders: Folders,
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
        let mut key = KeyHasher::new(SCRIPT_RUN_DOMAIN);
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
            surroundings,
            key: key.finish_key(),
            package: id.name().to_string(),
            version: id.version().to_string(),
            folders,
        })
    }

    pub(crate) fn lookup_key(&self) -> LookupKey {
        self.key
    }

    /// Add what is only known once the dependencies of the script are ready.
    pub(crate) fn request(self, cmd: &ProcessBuilder, out: &Path) -> Option<Request> {
        let program = PathBuf::from(cmd.get_program());
        let relocation = self.surroundings.relocation(None);
        let mut hash = KeyHasher::new(SCRIPT_RUN_REQUEST_DOMAIN);
        hash.hash_field("index", b"", self.key.as_hash());
        hash.hash_field("program", b"", self.digest(&program)?);
        for (name, value) in cmd.get_envs() {
            if VOLATILE.contains(&name.as_str()) || name == paths::dylib_path_envvar() {
                continue;
            }
            hash.str_field("env", name);
            match value {
                Some(value) => {
                    hash.field("value", &relocation.generalize(value.as_encoded_bytes())?);
                }
                None => hash.field("removed", b""),
            }
        }
        let is_empty = fs::read_dir(out).is_ok_and(|mut entries| entries.next().is_none());
        Some(Request {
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
}

/// How to get the result of a script.
pub(crate) enum Plan<'a> {
    Restore(Finished),
    /// Run the script in its permanent folder.
    RunInFolder(Rerun<'a>),
    /// Run the script in the ordinary `OUT_DIR`. Other builds can wait for the
    /// result.
    RunLocally(Option<Turn>),
}

/// Exclusive access to a permanent folder until it is complete.
struct Claim<'a> {
    folders: &'a Folders,
    name: FolderName,
    path: PathBuf,
    state: ClaimState,
    _lock: StorageLock,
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

/// The entries of a folder besides its regular files.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Tree {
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
    inputs: Vec<CandidateFile>,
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
    /// Another worktree has to run the script again.
    Local,
    Withheld {
        reason: Withheld,
        /// The files of a script that has to run in each worktree. If they are
        /// the same everywhere, what is compiled from them is as well.
        output: Option<ScriptOutput>,
    },
}

impl Request {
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
        if let Some(found) = self.find(cmd) {
            return self.follow(found, cmd);
        }
        let started = Instant::now();
        let turn = self.wait_for_turn(cmd, notify);
        if let Some(measurement) = measurement {
            measurement.waited(started.elapsed());
        }
        // Another build can have shared its result in the meantime.
        match self.find(cmd) {
            Some(found) => {
                drop(turn);
                self.follow(found, cmd)
            }
            None => Plan::RunLocally(turn),
        }
    }

    fn follow(&self, found: Match, cmd: &ProcessBuilder) -> Plan<'_> {
        match found {
            Match::Finished(run) => Plan::Restore(run),
            Match::RequiresFolder(conditions) => {
                let claim = (self.fixed_folder(&conditions))
                    .and_then(|name| self.claim(name))
                    .unwrap_or_else(|error| {
                        tracing::debug!(%error, "no permanent folder for a build script");
                        None
                    });
                // Another build can have finished the folder in the meantime.
                match (self.find(cmd), claim) {
                    (Some(Match::Finished(run)), _) => Plan::Restore(run),
                    (Some(Match::RequiresFolder(_)), Some(claim)) => {
                        Plan::RunInFolder(Rerun { claim, conditions })
                    }
                    _ => Plan::RunLocally(None),
                }
            }
            Match::Local => Plan::RunLocally(None),
        }
    }

    fn wait_for_turn(&self, cmd: &ProcessBuilder, notify: impl FnOnce()) -> Option<Turn> {
        let leases = &self.recipe.surroundings.cache.store.layout.leases;
        let turn = Turn::wait(leases, self.turn_key(cmd)?, notify).unwrap_or_else(|error| {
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
        let Some(Match::Finished(run)) = self.find(cmd) else {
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

    fn find(&self, cmd: &ProcessBuilder) -> Option<Match> {
        let store = &self.recipe.surroundings.cache.store;
        let mut requires_folder = None;
        for candidate in store.read_index(self.recipe.key).candidates {
            let LoadedManifest::Found(_pin, manifest) =
                store.load_manifest::<Manifest>(candidate.entry)
            else {
                continue;
            };
            if manifest.evidence.request != self.digest
                || (requires_folder.is_some()
                    && matches!(manifest.result, RunResult::RequiresFolder {}))
                || !self.is_met(&manifest.evidence, cmd)
            {
                continue;
            }
            match self.resolve(candidate.entry, manifest) {
                Ok(Match::RequiresFolder(conditions)) => requires_folder = Some(conditions),
                Ok(run) => {
                    store.touch_index(self.recipe.key);
                    return Some(run);
                }
                Err(error) => tracing::debug!(%error, "invalid result of a build script"),
            }
        }
        requires_folder.map(Match::RequiresFolder)
    }

    fn resolve(&self, entry: ContentHash, manifest: Manifest) -> CargoResult<Match> {
        let (stdout, stderr, tree) = match manifest.result {
            RunResult::Finished {
                stdout,
                stderr,
                tree,
            } => (stdout, stderr, tree),
            RunResult::RequiresFolder {} => return Ok(Match::RequiresFolder(manifest.evidence)),
            RunResult::Local {} => return Ok(Match::Local),
        };
        let folder = manifest.folder.context("missing folder")?;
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
    fn is_met(&self, conditions: &Conditions, cmd: &ProcessBuilder) -> bool {
        let surroundings = &self.recipe.surroundings;
        // The environment is much faster to compare than files.
        (conditions.env.iter())
            .all(|variable| self.value_digest(cmd, &variable.name) == variable.value_hash)
            && conditions
                .inputs
                .iter()
                .all(|input| surroundings.has_state(input))
            && self.uses_no_other_variable(conditions, cmd)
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
        (self.recipe.surroundings.cache.environment)
            .relevant(Recipient::BuildScript)
            .filter(|name| valid_env_name(name) && !cmd.get_envs().contains_key(*name))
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

    /// Return `None` if the folder already exists.
    fn claim(&self, name: FolderName) -> CargoResult<Option<Claim<'_>>> {
        let folders = &self.recipe.folders;
        let lock = folders.lock(&name)?;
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

    /// Observe the next run in the ordinary `OUT_DIR`, either to share its result
    /// or to find out which hidden programs it looks for.
    pub(crate) fn watch(&self, cmd: &mut ProcessBuilder) -> CargoResult<Option<Watch<'_>>> {
        let surroundings = &self.recipe.surroundings;
        match self.previous {
            PreviousFiles::Present if !surroundings.cache.environment.is_closed() => Ok(None),
            PreviousFiles::Absent | PreviousFiles::Present => {
                Ok(Some(surroundings.watch(cmd, &self.out)?))
            }
        }
    }

    /// Observe the next run in a permanent folder.
    pub(crate) fn watch_in(
        &self,
        rerun: &Rerun<'_>,
        cmd: &mut ProcessBuilder,
    ) -> CargoResult<Watch<'_>> {
        cmd.env("OUT_DIR", rerun.path());
        self.recipe.surroundings.watch(cmd, rerun.path())
    }

    /// Prepare the folder of a finished run for this worktree. `write` records
    /// the use of the folder in the given file.
    pub(crate) fn install(
        &self,
        run: &ScriptOutput,
        record: &Path,
        write: impl FnOnce(&ScriptOutput) -> CargoResult<()>,
    ) -> CargoResult<u64> {
        let mut bytes = 0;
        let folders = &self.recipe.folders;
        if let Some(mut claim) = self.claim(run.folder.clone())? {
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
        }
        write(run)?;
        folders.retain(&run.folder, record)?;
        Ok(bytes)
    }

    /// Judge a run in the ordinary `OUT_DIR` and share its result.
    pub(crate) fn finish(
        &self,
        watch: Watch<'_>,
        cmd: &ProcessBuilder,
        output: &std::process::Output,
        parsed: &BuildOutput,
        started: FileTime,
        measurement: Option<&Measurement>,
    ) -> CargoResult<Verdict> {
        if self.previous == PreviousFiles::Present {
            watch.abandon();
            return Ok(Verdict::Local);
        }
        let evidence = match watch.finish(started) {
            Ok(evidence) => evidence,
            Err(Unshared { reason, placement }) => {
                let output = match placement {
                    Some(Placement::Anywhere) => {
                        let (folder, tree, files) = self.store_by_contents()?;
                        (self.generalize(&self.out, output))
                            .map(|(stdout, stderr)| {
                                self.place(folder, tree, files, &stdout, &stderr)
                            })
                            .transpose()?
                    }
                    Some(Placement::Fixed) | None => None,
                };
                return Ok(Verdict::Withheld { reason, output });
            }
        };
        let placement = evidence.placement;
        let Some(conditions) = self.conditions(evidence, cmd, parsed) else {
            return Ok(Verdict::Local);
        };
        if placement == Placement::Fixed {
            let result = RunResult::RequiresFolder {};
            self.publish(&Manifest::without_files(conditions, result), measurement)?;
            return Ok(Verdict::Local);
        }
        let (folder, tree, files) = self.store_by_contents()?;
        self.share(
            conditions,
            &self.out,
            folder,
            tree,
            files,
            output,
            measurement,
        )
    }

    /// Judge a run in a permanent folder and share its result. Return `None`
    /// if the script has to run again in the ordinary `OUT_DIR`.
    pub(crate) fn finish_in(
        &self,
        rerun: &mut Rerun<'_>,
        watch: Watch<'_>,
        cmd: &ProcessBuilder,
        output: &std::process::Output,
        parsed: &BuildOutput,
        started: FileTime,
        measurement: Option<&Measurement>,
    ) -> CargoResult<Option<Verdict>> {
        let evidence = match watch.finish(started) {
            Ok(evidence) => evidence,
            Err(Unshared { reason, .. }) => {
                tracing::debug!(%reason, "discarding the folder of a build script");
                return Ok(None);
            }
        };
        let Some(conditions) = self.conditions(evidence, cmd, parsed) else {
            return Ok(None);
        };
        let claim = &mut rerun.claim;
        let (tree, files) = self.store(&claim.path)?;
        claim.seal()?;
        let (path, name) = (claim.path.clone(), claim.name.clone());
        self.share(conditions, &path, name, tree, files, output, measurement)
            .map(Some)
    }

    /// Remember that running the script in a permanent folder is futile.
    pub(crate) fn reject(&self, rerun: Rerun<'_>, measurement: Option<&Measurement>) {
        let manifest = Manifest::without_files(rerun.conditions, RunResult::Local {});
        if let Err(error) = self.publish(&manifest, measurement) {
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
        let declared = parsed.rerun_if_env_changed.iter();
        let used: BTreeSet<_> = declared.chain(&mentioned).cloned().collect();
        Some(Conditions {
            request: self.digest,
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
    fn store_by_contents(&self) -> CargoResult<(FolderName, Tree, BTreeMap<PathBuf, StoredFile>)> {
        let (tree, files) = self.store(&self.out)?;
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
        let generalize = |text: &[u8]| String::from_utf8(relocation.generalize(text)?).ok();
        let stderr = String::from_utf8_lossy(&output.stderr);
        Some((generalize(&output.stdout)?, generalize(stderr.as_bytes())?))
    }

    /// Copy the files of a run to the storage.
    fn store(&self, directory: &Path) -> CargoResult<(Tree, BTreeMap<PathBuf, StoredFile>)> {
        let store = &self.recipe.surroundings.cache.store;
        let mut tree = Tree::default();
        let mut files = BTreeMap::new();
        for entry in walkdir::WalkDir::new(directory).min_depth(1) {
            let entry = entry?;
            let name = entry.path().strip_prefix(directory)?.to_owned();
            ensure!(name.to_str().is_some(), "invalid name");
            let kind = entry.file_type();
            if kind.is_dir() {
                tree.directories.insert(name);
            } else if kind.is_symlink() {
                tree.links.insert(name, fs::read_link(entry.path())?);
            } else {
                ensure!(kind.is_file(), "unsupported type of file");
                let digest = super::file_digest(entry.path()).context("unreadable file")?;
                let object = store.store_object(entry.path(), digest)?;
                files.insert(name, object.file);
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
        let (entry, status) = self.publish(&manifest, measurement)?;
        Ok(match self.resolve(entry, manifest)? {
            Match::Finished(run) => Verdict::Shared(run, status),
            Match::RequiresFolder(_) | Match::Local => Verdict::Local,
        })
    }

    fn publish(
        &self,
        manifest: &Manifest,
        measurement: Option<&Measurement>,
    ) -> CargoResult<(ContentHash, PublicationStatus)> {
        let cache = &self.recipe.surroundings.cache;
        let domain = match &manifest.result {
            RunResult::Finished { .. } => SCRIPT_FINISHED_DOMAIN,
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
        Ok((entry, publication.publish(measurement)))
    }
}

enum Match {
    Finished(Finished),
    RequiresFolder(Conditions),
    Local,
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
    fn messages_do_not_change_the_output() -> CargoResult<()> {
        let hash = ContentHash::of_bytes(b"contents");
        let output = |stdout: &str, stderr: &str, file: &str| {
            let tree = Tree::default();
            let file_of_script = StoredFile { hash, mode: None };
            OutputDigest::of_manifest(&encode_manifest(&Manifest {
                evidence: Conditions {
                    request: hash,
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
