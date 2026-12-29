//! Observe what a build script uses and what it changes.
//!
//! A build script can read any file, start any program and write anywhere. The
//! directives it prints only tell Cargo when to run it again. Observe each run
//! instead and derive the inputs that have to be the same for another worktree
//! to get the same result. A run stays local if it changes anything besides
//! its output, or if its files contain the location of the worktree.
//!
//! Observation does not reveal the time, randomness or features of the
//! processor. A script with such inputs has different results in the same
//! worktree as well.
//!
//! Observation records the name a script used. A PATH probe or immutable
//! file can also be reached by walking up from the package, and a workspace
//! read can start at OUT_DIR. Check the different interpretations when the
//! roots can move independently. In particular the real cwd of a linked
//! package can reach the old link by name even when the new link resolves
//! to the same file. Unless a lookup was relative to the initial cwd, a
//! script may also have written out the original checkout name literally.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cargo_util::collections::HashSet;
use cargo_util::{Access, AccessRecorder, Observation, ProcessBuilder, ReadOrigin, Scope, paths};
use filetime::FileTime;
use memchr::memmem::Finder;
use serde::{Deserialize, Serialize};

use super::environment::TEMPORARY_DIRECTORY;
use super::immutable::PendingEntry;
use super::macros::{Kind, Location, Program, UncoveredInput, Withheld, is_native_code};
use super::relocation::{Parents, Relocation, Role};
use super::{
    BuildRunner, ContentHash, InputDigest, KeyHasher, RootedPath, Unit, UnitCache, file_digest,
    sharing,
};
use crate::CargoResult;
use crate::shared_storage::keys::{EntryKind, Execution};
use crate::workspace::BuildCacheSharing;

const DIRECTORY_LISTING_DOMAIN: &str = "directory-listing-v1";

/// More inputs would take longer to compare than most scripts run.
const MAX_INPUTS: usize = 16 * 1024;

/// The directories that a script knows.
pub(super) struct Surroundings {
    pub(super) cache: Arc<UnitCache>,
    name: String,
    package: PathBuf,
    /// Registry and Git packages anchor parent lookups even when supplied
    /// by a directory source. Keep the resolved cwd as well as the name.
    package_anchor: Option<PathBuf>,
    /// Only a registry archive covers existing files throughout the package.
    from_archive: bool,
    workspace: PathBuf,
    build: PathBuf,
}

/// A run of a script that is being observed.
pub(crate) struct Watch<'a> {
    surroundings: &'a Surroundings,
    recorder: AccessRecorder,
    program: PathBuf,
    /// The directories in which the script finds programs.
    search: BTreeSet<PathBuf>,
    out: PathBuf,
    /// The directory for temporary files, so that they are not mistaken for
    /// changes that matter to other programs.
    temporary: tempfile::TempDir,
}

/// Older readers reject extra fields on their `CandidateFile`. Preserve
/// the original encoding for observations that need no extra evidence.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObservedInput {
    path: RootedPath,
    digest: InputDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe: Option<Probe>,
    /// A readlink-only directory inspection or the open paired with a
    /// listing. Child creation can advance ctime without changing either
    /// observation. An explicit metadata read must never set this flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    directory_probe: bool,
}

/// Stat, lstat and readlink all appear as inspections. Remember even a
/// negative link result, including when the followed path was absent.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    symlink: bool,
    /// Length and hard link count of a regular file.
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<(u64, u64)>,
}

type State = (InputDigest, Option<u32>, Option<Probe>);

impl ObservedInput {
    fn matches(&self, actual: Option<State>) -> bool {
        // Missing evidence in a legacy manifest is not a wildcard.
        actual.is_some_and(|(digest, mode, probe)| {
            digest == self.digest && mode == self.mode && probe == self.probe
        })
    }
}

/// What another worktree needs to know about a run.
pub(super) struct Evidence {
    pub(super) inputs: Vec<ObservedInput>,
    pub(super) parents: Parents,
    /// The programs and libraries that could read the environment.
    pub(super) programs: BTreeSet<PathBuf>,
    pub(super) missing_programs: BTreeSet<String>,
    pub(super) placement: Placement,
}

type Inputs = (Vec<ObservedInput>, BTreeSet<PathBuf>, Parents);

/// Preserve the strongest requirements across all accesses to a name.
#[derive(Default)]
struct Usage {
    literal: bool,
    beyond_readlink: bool,
}

type Uses<'a> = BTreeMap<(&'a Path, Aspect, bool), Usage>;

/// A permanent refusal takes precedence over a race on the launcher, an
/// observed file or an alias. Remember the first change and keep looking.
fn defer_change<T>(
    result: Result<T, UncoveredInput>,
    changed: &mut Option<UncoveredInput>,
) -> Result<Option<T>, UncoveredInput> {
    match result {
        Err(reason @ UncoveredInput::InputChanged(_)) => {
            changed.get_or_insert(reason);
            Ok(None)
        }
        other => other.map(Some),
    }
}

/// A run that another worktree cannot reuse.
pub(super) struct Unshared {
    pub(super) reason: Withheld,
    /// The files can still have a permanent place, if they are valid there.
    pub(super) placement: Option<Placement>,
}

/// Where the files of a run are valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Placement {
    Anywhere,
    /// The files contain the path of `OUT_DIR` or its private temporary directory.
    Fixed,
    /// A permanent folder for this script cannot pin another script's output.
    Dependency,
}

/// The directories that belong to a single run, with and without links.
struct Private(Vec<PathBuf>);

impl Private {
    fn new(out: &Path, temporary: &Path) -> Self {
        let own = [out, temporary];
        let real = own.map(|directory| Location::of(directory).path);
        Self(own.map(Path::to_owned).into_iter().chain(real).collect())
    }

    fn contains(&self, real: &Path) -> bool {
        self.0.iter().any(|directory| real.starts_with(directory))
    }

    fn has_ancestor(&self, path: &Path) -> bool {
        self.0.iter().any(|directory| directory.starts_with(path))
    }
}

fn temporary_name(out: &Path) -> String {
    format!("cargo-script-{}", crate::util::short_hash(&out))
}

/// What a run read from an input.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Aspect {
    Existence,
    Contents,
    Execution,
    Names,
    Socket,
}

/// A search can inspect, open, list or connect to the same name at each
/// level. The keys for one path are contiguous, from the first aspect
/// through the last, with both trailing-directory flags for each.
fn searched(used: &Uses<'_>, path: &Path) -> bool {
    used.range((path, Aspect::Existence, false)..=(path, Aspect::Socket, true))
        .any(|((_, aspect, _), _)| *aspect != Aspect::Execution)
}

#[test]
fn search_checks_all_aspects_of_only_the_requested_path() {
    let path = Path::new("dir/name");
    let mut used = Uses::new();
    used.insert((Path::new("dir/a"), Aspect::Socket, true), Usage::default());
    used.insert(
        (Path::new("dir/name/child"), Aspect::Existence, false),
        Usage::default(),
    );
    used.insert((path, Aspect::Execution, false), Usage::default());
    used.insert((path, Aspect::Execution, true), Usage::default());
    assert!(!searched(&used, path));
    for aspect in [
        Aspect::Existence,
        Aspect::Contents,
        Aspect::Names,
        Aspect::Socket,
    ] {
        for follow in [false, true] {
            let key = (Path::new("dir/./name"), aspect, follow);
            used.insert(key, Usage::default());
            assert!(searched(&used, path));
            used.remove(&key);
        }
    }
}

/// A trailing slash or dot requires a directory and follows the last link,
/// even for lstat. Path comparison and strip_prefix erase that distinction.
fn follows_directory(path: &Path) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    raw.ends_with(b"/") || raw.ends_with(b"/.")
}

fn relative_bytes(path: &Path, relative: &Path) -> Option<Vec<u8>> {
    let mut bytes = paths::path2bytes(relative).ok()?.to_vec();
    if follows_directory(path) {
        if !bytes.is_empty() {
            bytes.push(b'/');
        }
        bytes.push(b'.');
    }
    Some(bytes)
}

impl Surroundings {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let cache = runner.unit_cache.clone()?;
        if !cache.check.includes(runner, unit)
            || sharing::policy(runner, unit) == BuildCacheSharing::Local
        {
            return None;
        }
        // Observation gives each script a private temporary directory.
        // A caller that declares one of these names needs the original
        // value (or absence), so keep the run local and do not rewrite it.
        if TEMPORARY_DIRECTORY
            .iter()
            .any(|name| cache.environment.tracks(name))
        {
            return None;
        }
        let source = unit.pkg.package_id().source_id();
        Some(Self {
            cache,
            name: unit.pkg.name().to_string(),
            package: unit.pkg.root().to_owned(),
            package_anchor: if source.is_registry() || source.is_git() {
                Some(unit.pkg.root().canonicalize().ok()?)
            } else {
                None
            },
            // A directory replacement keeps the original registry ID, but
            // its checksum list may omit files and never includes modes.
            from_archive: source.is_registry()
                && runner
                    .bcx
                    .packages
                    .sources()
                    .get(source)
                    .is_some_and(|actual| actual.replaced_source_id().is_registry()),
            workspace: runner.bcx.ws.root().to_owned(),
            build: runner.bcx.ws.build_dir().into_path_unlocked(),
        })
    }

    /// Observe the next run of `cmd`, which writes to `out`.
    pub(super) fn watch(&self, cmd: &mut ProcessBuilder, out: &Path) -> CargoResult<Watch<'_>> {
        // A script can create a project here, which must not become a member
        // of the workspace that contains the build directory.
        let temporary = if let Some(layout) = &self.cache.virtual_paths {
            // Each invocation owns its temporary mount. Concurrent scripts
            // have distinct OUT_DIRs, and a retained or busy directory must
            // never be inherited as an input of the next run.
            let name = temporary_name(out);
            tempfile::Builder::new()
                .prefix(&name)
                .rand_bytes(0)
                .tempdir_in(layout.temporary())
                .or_else(|e| match e.kind() {
                    std::io::ErrorKind::AlreadyExists => tempfile::Builder::new()
                        .prefix("cargo-script")
                        .tempdir_in(layout.temporary()),
                    _ => Err(e),
                })?
        } else {
            tempfile::Builder::new().prefix("cargo-script").tempdir()?
        };
        // inputs already merges identical link inspections and missing
        // program diagnostics use a set. A stat of the same path still
        // needs its own evidence.
        let recorder = AccessRecorder::new()
            .scope(Scope::Changes)
            .compact_link_targets();
        let recorder = if self.fixed_locations() {
            recorder.track_link_targets()
        } else {
            recorder.track_read_origins()
        };
        cmd.record_accesses(&recorder);
        for name in TEMPORARY_DIRECTORY {
            cmd.env(name, temporary.path());
        }
        let search = (cmd.get_env("PATH").iter())
            .flat_map(std::env::split_paths)
            .collect();
        Ok(Watch {
            surroundings: self,
            recorder,
            program: cmd.get_program().into(),
            search,
            out: out.to_owned(),
            temporary,
        })
    }

    /// The directories that differ between worktrees.
    fn locations(&self) -> impl Iterator<Item = &Path> {
        let package = self
            .package_anchor
            .is_none()
            .then_some(self.package.as_path());
        [self.build.as_path(), &self.workspace]
            .into_iter()
            .chain(package)
    }

    /// Bind ancestor searches to their original starting points. With these
    /// names fixed, the same absolute lookup (including absence) can be
    /// compared in another mount namespace. Physical roots can still move.
    pub(super) fn fixed_locations(&self) -> bool {
        self.cache.virtual_paths.as_ref().is_some_and(|layout| {
            layout.mapped_source(&self.workspace)
                && layout.mapped_source(&self.package)
                && self.build == layout.build()
        })
    }

    pub(super) fn logical_temporary(&self, out: &Path) -> Option<PathBuf> {
        let layout = self.cache.virtual_paths.as_ref()?;
        Some(layout.temporary().join(temporary_name(out)))
    }

    pub(super) fn hash_locations(&self, key: &mut KeyHasher) {
        if self.fixed_locations() {
            for location in [&self.package, &self.workspace, &self.build] {
                key.field("logical-root", location.as_os_str().as_encoded_bytes());
            }
        }
        if self.package_anchor.is_some() {
            // Invalidate records that shortcut unverified package reads
            // or omitted listings, including those in fixed namespaces.
            key.field(
                "package-inputs",
                if self.from_archive {
                    b"archive-with-listings"
                } else {
                    b"observed"
                },
            );
        }
        // CARGO_MANIFEST_DIR already binds the logical name. A vendored
        // package can have the same checksum and name but a different
        // real cwd. Its parent is then a different source of inputs.
        if let Some(real) = &self.package_anchor
            && real != &self.package
        {
            let workspace = self.workspace.canonicalize().ok();
            let name = workspace
                .as_ref()
                .and_then(|base| real.strip_prefix(base).ok())
                .unwrap_or(real);
            // A link to the workspace alone does not move the package
            // within it. A separate vendor link can do so.
            if self.package.strip_prefix(&self.workspace).ok() != Some(name) {
                key.field("resolved-package", name.as_os_str().as_encoded_bytes());
            }
        }
    }

    /// Replace the locations that differ between worktrees.
    pub(super) fn relocation(&self, out: Option<&Path>) -> Relocation {
        let package = self
            .package_anchor
            .is_none()
            .then_some((Role::Package, &self.package));
        let known = [
            (Role::Build, &self.build),
            (Role::Workspace, &self.workspace),
        ];
        let mut relocation = Relocation::new(
            (out.map(|out| (Role::Out, out.to_owned())).into_iter())
                .chain((package.into_iter().chain(known)).map(|(role, path)| (role, path.clone()))),
        );
        if let Some(real) = &self.package_anchor {
            relocation.anchor_package(&self.package, real);
        }
        relocation
    }

    /// Find an input that another worktree recorded.
    pub(super) fn locate(&self, path: &RootedPath) -> Option<PathBuf> {
        let below = |root: &Path, relative: &[u8]| {
            let relative = paths::bytes2path(relative).ok()?;
            relative.is_relative().then(|| {
                if relative.as_os_str().is_empty() {
                    root.to_owned()
                } else {
                    root.join(relative)
                }
            })
        };
        match path {
            RootedPath::Pkg(relative) => below(&self.package, relative),
            RootedPath::Build(relative) => below(&self.build, relative),
            RootedPath::Ws(relative) => below(&self.workspace, relative),
            RootedPath::Absolute(path) => {
                (paths::bytes2path(path).ok()).filter(|path| path.is_absolute())
            }
            RootedPath::BuildScriptOut { .. }
            | RootedPath::Cwd(_)
            | RootedPath::Program(_)
            | RootedPath::SearchPath => None,
        }
    }

    /// Whether an input has the state that another worktree recorded.
    pub(super) fn has_state(
        &self,
        input: &ObservedInput,
        intermediate: &[(PathBuf, PathBuf)],
        staging: Option<&tempfile::TempDir>,
        started: Option<FileTime>,
        out: &Path,
    ) -> bool {
        let Some(path) = self.locate(&input.path) else {
            return false;
        };
        let matches = |p: &Path| self.matches_at(p, input, staging, started, out);
        if !matches(&path) {
            return false;
        }
        if matches!(input.path, RootedPath::Absolute(_)) {
            for (old, new) in intermediate {
                if let Ok(relative) = path.strip_prefix(old) {
                    let mut other = new.clone();
                    if !relative.as_os_str().is_empty() {
                        other.push(relative);
                    }
                    if follows_directory(&path) {
                        other.push(".");
                    }
                    if !matches(&other) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn matches_at(
        &self,
        path: &Path,
        input: &ObservedInput,
        staging: Option<&tempfile::TempDir>,
        started: Option<FileTime>,
        out: &Path,
    ) -> bool {
        let started = started.filter(|_| !is_kernel_state(path));
        let state = |aspect| {
            self.state(path, aspect, staging, started, input.directory_probe)
                .ok()
        };
        let actual = match &input.digest {
            InputDigest::Absent | InputDigest::Kind(_) => state(Aspect::Existence),
            InputDigest::Blake3(_) => state(Aspect::Contents),
            InputDigest::Execution(_) => state(Aspect::Execution),
            InputDigest::Listing(_) => {
                let started = started.filter(|_| {
                    // The temporary child is private. Only its parent and
                    // higher ancestors can have recorded listings.
                    let temp = self
                        .cache
                        .virtual_paths
                        .as_ref()
                        .map_or_else(std::env::temp_dir, |layout| layout.temporary().to_owned());
                    let relocation = self.relocation(None);
                    let root = relocation.is_root(path);
                    self.guard_listing(path, root, &relocation, &Private::new(out, &temp))
                });
                self.state(path, Aspect::Names, staging, started, false)
                    .ok()
            }
            InputDigest::Link(_) => link(path).map(|digest| (digest, None, None)),
            InputDigest::Immutable(_) => (self.cache.immutable.recorded(path))
                .and_then(|target| Some(paths::path2bytes(&target).ok()?.to_vec()))
                .map(|target| (InputDigest::Immutable(target), None, None)),
            InputDigest::MissingSocket => state(Aspect::Socket),
            InputDigest::DirTree(_) | InputDigest::MacroPath { .. } => None,
        };
        input.matches(actual)
    }

    /// Describe a path so that it can be found from another worktree.
    pub(super) fn rooted(&self, path: &Path) -> Option<RootedPath> {
        Some(if let Ok(relative) = path.strip_prefix(&self.package) {
            RootedPath::Pkg(relative_bytes(path, relative)?)
        } else if let Ok(relative) = path.strip_prefix(&self.build) {
            RootedPath::Build(relative_bytes(path, relative)?)
        } else if let Ok(relative) = path.strip_prefix(&self.workspace) {
            RootedPath::Ws(relative_bytes(path, relative)?)
        } else {
            RootedPath::Absolute(paths::path2bytes(path).ok()?.to_vec())
        })
    }

    /// Derive the inputs of a run from everything it asked for.
    fn inputs<'a>(
        &self,
        accesses: &'a [Access],
        origins: &[ReadOrigin],
        watch: &Watch<'_>,
        private: &Private,
        relocation: &Relocation,
        started: FileTime,
    ) -> Result<Inputs, UncoveredInput> {
        let mut changes = HashSet::default();
        let mut reads = HashSet::default();
        let mut used = Uses::new();
        let mut programs = BTreeSet::new();
        let mut inputs = BTreeMap::new();
        let mut changed = None;
        let mut launcher = watch.program.strip_prefix(&self.build).ok();
        for (index, access) in accesses.iter().enumerate() {
            let origin = origins.get(index).copied().unwrap_or_default();
            // Native tools repeatedly probe the same names. Only skip an
            // identical contribution to the ordered map, after checking
            // the individual request. Keep raw spellings and origins apart.
            let mut first_read = |path: &'a Path| {
                if reads.len() == MAX_INPUTS {
                    reads.clear();
                }
                reads.insert((
                    path.as_os_str(),
                    std::mem::discriminant(access),
                    std::mem::discriminant(&origin),
                ))
            };
            // A relative and an absolute open can resolve to the same path
            // only in this worktree. Preserve both regardless of their order.
            let mut record = |path: &'a Path, aspect| {
                let key = (path, aspect, follows_directory(path));
                let usage = used.entry(key).or_default();
                usage.literal |= origin != ReadOrigin::InitialDirectory;
                usage.beyond_readlink |= origin != ReadOrigin::LinkTarget;
            };
            let (path, aspect) = match access {
                Access::MissingSocket(path) => (path, Aspect::Socket),
                Access::Socket => return Err(UncoveredInput::Socket),
                // A script has no delegates.
                Access::Delegated(_) => continue,
                Access::Modify(path) | Access::Replace(path) | Access::CreateDirectory(path)
                    if !changes.insert((std::mem::discriminant(access), path.as_os_str())) =>
                {
                    continue;
                }
                Access::Modify(path) => {
                    let real = Location::of(path).path;
                    if !is_device(path) && !is_descriptor(path) && !private.contains(&real) {
                        return Err(UncoveredInput::Change(path.clone()));
                    }
                    continue;
                }
                Access::Replace(path) | Access::CreateDirectory(path) => {
                    let parent = path.parent().map(|parent| Location::of(parent).path);
                    let is_private = parent.is_some_and(|parent| private.contains(&parent));
                    // Creating a directory often starts with its parents,
                    // which fails without an effect if they exist.
                    if !is_private && !self.leads_to_known(path, private) {
                        return Err(UncoveredInput::Change(path.clone()));
                    }
                    continue;
                }
                Access::Inspect(path) => {
                    // The loader tests whether it can omit later probes in
                    // a missing directory. When present, all file lookups
                    // are already recorded. A script's own stat of this
                    // same name must still be checked independently.
                    if origin == ReadOrigin::LibrarySearch && path.is_dir() {
                        continue;
                    }
                    if !first_read(path) {
                        continue;
                    }
                    // A shell looks for a program without trying to run it.
                    if path
                        .parent()
                        .is_some_and(|parent| watch.search.contains(parent))
                    {
                        record(path, Aspect::Execution);
                    }
                    (path, Aspect::Existence)
                }
                Access::List(path) => (path, Aspect::Names),
                Access::Open(path) => {
                    // Cargo compares all variables of a closed environment.
                    let is_compared = self.cache.environment.is_closed() && is_process_state(path);
                    if reveals_environment(path) && !is_compared {
                        return Err(UncoveredInput::File(path.clone()));
                    }
                    if !first_read(path) {
                        continue;
                    }
                    (path, Aspect::Contents)
                }
                // Cargo supplied this exact spelling for the initial exec.
                // Request::mentioned always scans it. Later execs and reads
                // (even of this file) can come from a literal package path.
                Access::Execute(path) => {
                    if let Some(relative) = launcher.take()
                        && path.as_os_str() == watch.program.as_os_str()
                    {
                        let bytes = relative_bytes(path, relative)
                            .ok_or_else(|| UncoveredInput::File(path.to_owned()))?;
                        for aspect in [Aspect::Execution, Aspect::Contents] {
                            let result = self.describe(path, aspect, Some(started), false, None);
                            let Some(observed) = defer_change(result, &mut changed)? else {
                                continue;
                            };
                            for mut input in observed {
                                if !matches!(input.digest, InputDigest::Immutable(_)) {
                                    input.path = RootedPath::Build(bytes.clone());
                                }
                                let key = (input.path.clone(), Slot::of(&input.digest));
                                inputs.insert(key, input);
                            }
                        }
                        continue;
                    }
                    programs.insert(path.clone());
                    record(path, Aspect::Execution);
                    (path, Aspect::Contents)
                }
            };
            record(path, aspect);
        }
        let fixed = self.fixed_locations();
        let mut parents = Parents::default();
        let mut observations = inputs.len();
        for (&(path, aspect, follow), usage) in &used {
            let (location, pending) = if aspect != Aspect::Socket
                && let Some((location, pending)) = self.cache.immutable.direct_script_input(path)
            {
                (location, Some(pending))
            } else {
                (Location::of(path), None)
            };
            // Scripts can inspect the mutable roots themselves, for example
            // to copy the permissions of CARGO_MANIFEST_DIR. A probe of a
            // root is not a search for a file above some other root.
            let root = relocation.is_root(path) || relocation.is_root(&location.path);
            let intermediate = !root && self.between_roots(path, relocation);
            let movable = !fixed
                && usage.literal
                && relocation.spellings().any(|(_, dir)| path.starts_with(dir));
            // A relative stat can name the same directory as an absolute
            // read_dir or readlink. Never let the ancestor shortcut drop
            // that stronger observation, including a trailing slash.
            let explicit_stat = aspect == Aspect::Existence
                && usage.beyond_readlink
                && ((!fixed && relocation.spellings().any(|(_, dir)| path.starts_with(dir)))
                    || [false, true]
                        .into_iter()
                        .any(|f| used.contains_key(&(path, Aspect::Names, f))));
            if is_device(path)
                || is_descriptor(path)
                || is_process_state(path)
                || private.contains(&location.path)
                || (aspect != Aspect::Names && !movable && self.covers(path, &location, relocation))
                || (!root
                    && !intermediate
                    && !movable
                    && !explicit_stat
                    && aspect != Aspect::Names
                    && self.leads_to_known(path, private))
            {
                continue;
            }
            if !intermediate
                && (!root || !self.locations().any(|dir| dir.starts_with(path)))
                && (!fixed || aspect == Aspect::Names)
                && let Some(name) = self.search_above(path, &used)
            {
                return Err(UncoveredInput::Search(name));
            }
            if aspect == Aspect::Contents && is_native_code(path) {
                programs.insert(path.to_owned());
            }
            // canonicalize uses readlink on every ancestor. Linking a
            // sibling into the profile can change directory ctime without
            // affecting that lookup. A listing opens the directory first.
            // Keep the link, mode and names, and guard every explicit stat.
            let guard_listing = || self.guard_listing(path, root, relocation, private);
            let directory_probe = match aspect {
                Aspect::Existence => !usage.beyond_readlink && private.has_ancestor(path),
                Aspect::Contents => {
                    used.contains_key(&(path, Aspect::Names, follow))
                        && !guard_listing()
                        && ![false, true].into_iter().any(|f| {
                            used.get(&(path, Aspect::Existence, f))
                                .is_some_and(|inspect| inspect.beyond_readlink)
                        })
                }
                _ => false,
            };
            let check_time = aspect != Aspect::Names || guard_listing();
            let result = self
                .describe(
                    path,
                    aspect,
                    check_time.then_some(started),
                    directory_probe,
                    pending,
                )
                .and_then(|mut observed| {
                    let raw = observed.len();
                    let original = !fixed && parents.observe(path, relocation, usage.literal);
                    self.record_aliases(
                        path,
                        &location,
                        fixed,
                        original,
                        relocation,
                        &mut observed,
                    )?;
                    Ok((raw, observed))
                });
            if let Some((raw, observed)) = defer_change(result, &mut changed)? {
                // Count only the original evidence. Many immutable reads share
                // one protected ancestor, and aliases add no new observations.
                for (index, mut input) in observed.into_iter().enumerate() {
                    let key = (input.path.clone(), Slot::of(&input.digest));
                    // A stat and a directory open can share a slot, as can
                    // different aliases. Preserve the strictest requirement.
                    input.directory_probe = directory_probe
                        && input.digest == InputDigest::Kind(EntryKind::Directory)
                        && input.probe.is_some_and(|p| !p.symlink);
                    match inputs.entry(key) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(input);
                            if index < raw {
                                observations += 1;
                            }
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            input.directory_probe &= entry.get().directory_probe;
                            entry.insert(input);
                        }
                    }
                }
            } else {
                observations += 1;
            }
            if observations > MAX_INPUTS {
                return Err(UncoveredInput::Excessive);
            }
        }
        if let Some(reason) = changed {
            return Err(reason);
        }
        if let Some(real) = &self.package_anchor
            && self.package.canonicalize().ok().as_ref() != Some(real)
        {
            return Err(UncoveredInput::InputChanged(self.package.clone()));
        }
        // A search for a program tries paths that do not exist.
        programs.retain(|path| path.is_file() && !private.contains(&Location::of(path).path));
        Ok((inputs.into_values().collect(), programs, parents))
    }

    fn is_in_build(&self, path: &Path) -> bool {
        path.starts_with(&self.build)
            || (Location::of(path).path).starts_with(Location::of(&self.build).path)
    }

    /// Whether the identity of the package determines what is at a path.
    /// Callers must still observe listings, since a vendor checksum does
    /// not exclude extra files that were never listed in the manifest.
    fn covers(&self, path: &Path, location: &Location, relocation: &Relocation) -> bool {
        if !self.from_archive {
            return false;
        }
        let Some(real) = &self.package_anchor else {
            return false;
        };
        // The observer resolves cwd-relative reads from the real directory.
        // Require an existing entry with the same suffix there. An absent
        // path may hide a dangling link, and a link or parent traversal can
        // make a lookup depend on files outside the package. The package
        // checksum covers the resolved file. A link to a package at a
        // fixed location, such as a symlinked CARGO_HOME, has both names
        // bound by the request. A movable link needs its own evidence.
        let Ok(relative) = location.path.strip_prefix(real) else {
            return false;
        };
        matches!(location.kind, Kind::File | Kind::Directory)
            && !relative.as_os_str().is_empty()
            && (path.strip_prefix(real).ok() == Some(relative)
                || (path.strip_prefix(&self.package).ok() == Some(relative)
                    && relocation.fixed_package()))
    }

    /// A script can inspect a directory between the workspace and the
    /// package or build root. Its mode and links are independent inputs.
    fn between_roots(&self, path: &Path, relocation: &Relocation) -> bool {
        relocation
            .spellings()
            .any(|(role, dir)| role == Role::Workspace && path.starts_with(dir))
            && (self.package.starts_with(path)
                || self
                    .package_anchor
                    .as_ref()
                    .is_some_and(|real| real.starts_with(path))
                || relocation.spellings().any(|(role, dir)| {
                    matches!(role, Role::Package | Role::Build) && dir.starts_with(path)
                }))
    }

    /// Creating a private directory changes the ctime of its parent.
    /// Still compare that directory's mode and listing on every check.
    fn guard_listing(
        &self,
        path: &Path,
        root: bool,
        relocation: &Relocation,
        private: &Private,
    ) -> bool {
        root || self.between_roots(path, relocation) || !self.leads_to_known(path, private)
    }

    /// Whether a program resolves this path on the way to a known directory.
    fn leads_to_known(&self, path: &Path, private: &Private) -> bool {
        self.locations()
            .chain([self.package.as_path()])
            .chain(private.0.iter().map(PathBuf::as_path))
            .chain(self.cache.immutable.roots())
            .any(|known| known.starts_with(path))
    }

    /// Recognize a search for a name in each directory above the worktree.
    /// Another worktree has other directories above it.
    fn search_above(&self, path: &Path, used: &Uses<'_>) -> Option<PathBuf> {
        self.locations().find_map(|location| {
            if path.starts_with(location) {
                return None;
            }
            if location.starts_with(path) {
                return Some(path.to_owned());
            }
            let mut below = location;
            for above in location.ancestors().skip(1) {
                if let Ok(name) = path.strip_prefix(above) {
                    return searched(used, &below.join(name)).then(|| name.to_owned());
                }
                below = above;
            }
            None
        })
    }

    /// A raw package lookup and a name derived from OUT_DIR can coincide.
    /// Retain the raw evidence and also check the independently movable names.
    fn record_aliases(
        &self,
        path: &Path,
        location: &Location,
        fixed: bool,
        original: bool,
        relocation: &Relocation,
        inputs: &mut Vec<ObservedInput>,
    ) -> Result<(), UncoveredInput> {
        let count = inputs.len();
        let protected = if matches!(inputs[0].digest, InputDigest::Immutable(_)) {
            self.locate(&inputs[0].path)
        } else {
            None
        };
        if original && !matches!(inputs[0].path, RootedPath::Absolute(_)) {
            let original = protected.as_deref().unwrap_or(path);
            let bytes = paths::path2bytes(original).map_err(|_| UncoveredInput::Unobserved)?;
            for index in 0..count {
                inputs.push(ObservedInput {
                    path: RootedPath::Absolute(bytes.to_vec()),
                    ..inputs[index].clone()
                });
            }
        }
        for (role, dir) in relocation.spellings() {
            let (logical, name): (&Path, fn(Vec<u8>) -> RootedPath) = match role {
                Role::Build => (&self.build, RootedPath::Build),
                Role::Package => (&self.package, RootedPath::Pkg),
                Role::Workspace => (&self.workspace, RootedPath::Ws),
                Role::Out => continue,
            };
            // The run key already binds an editable member's workspace
            // spelling. A canonical path outside that member is independent.
            if role == Role::Workspace
                && dir == logical
                && self.package_anchor.is_none()
                && self.package.starts_with(dir)
                && path.starts_with(&self.package)
                && (dir != location.path || self.package == self.workspace)
            {
                continue;
            }
            // In a physical layout any of the roots may enclose another.
            // Fixed virtual mounts need only the real cwd and link aliases.
            if fixed && dir == logical && protected.is_none() {
                continue;
            }
            if dir == location.path && path != logical && location.kind == Kind::Directory {
                // A canonical spelling or a parent traversal read the
                // directory, not the link at the logical root. A trailing
                // dot follows that root even for symlink_metadata.
                let mut followed = self.alias(path, &inputs[0], name(b".".to_vec()))?;
                if let Some(probe) = &mut followed.probe {
                    probe.symlink = false;
                }
                inputs.push(followed);
            }
            if !path.starts_with(dir) {
                continue;
            }
            // A protected ancestor covers the suffix in either spelling.
            // Keep the alias at or below its own root even if the protected
            // entry encloses the whole package.
            let path = match protected.as_deref() {
                Some(entry) if dir.starts_with(entry) => dir,
                Some(entry) => entry,
                None => path,
            };
            let relative = path
                .strip_prefix(dir)
                .map_err(|_| UncoveredInput::Unobserved)?;
            if dir != logical && relative.as_os_str().is_empty() && protected.is_none() {
                continue;
            }
            let bytes = relative_bytes(path, relative)
                .ok_or_else(|| UncoveredInput::File(path.to_owned()))?;
            let alias = name(bytes);
            if alias != inputs[0].path {
                for i in 0..count {
                    inputs.push(self.alias(path, &inputs[i], alias.clone())?);
                }
            }
        }
        Ok(())
    }

    fn alias(
        &self,
        path: &Path,
        input: &ObservedInput,
        alias: RootedPath,
    ) -> Result<ObservedInput, UncoveredInput> {
        let mut copy = input.clone();
        copy.path = alias;
        if matches!(input.digest, InputDigest::Immutable(_)) {
            // The raw evidence can stop at a store entry above the
            // movable root. A lookup of the alias resolves its full name.
            let uncovered = || UncoveredInput::File(path.to_owned());
            let actual = self.locate(&copy.path).ok_or_else(uncovered)?;
            let roots = &self.cache.immutable;
            let target = roots.recorded(&actual).ok_or_else(uncovered)?;
            if roots.recorded(path).as_ref() != Some(&target) {
                return Err(UncoveredInput::InputChanged(path.to_owned()));
            }
            copy.digest = InputDigest::Immutable(
                paths::path2bytes(&target)
                    .map_err(|_| uncovered())?
                    .to_vec(),
            );
        } else if input.digest == InputDigest::MissingSocket
            && !self
                .locate(&copy.path)
                .is_some_and(|p| Access::missing_socket(&p))
        {
            // An otherwise ordinary missing name can acquire a symlink
            // prefix in this spelling. Keep the socket guard intact.
            return Err(UncoveredInput::Socket);
        }
        Ok(copy)
    }

    /// Record the state of an input. A link has a state of its own.
    fn describe(
        &self,
        path: &Path,
        aspect: Aspect,
        started: Option<FileTime>,
        directory_probe: bool,
        pending: Option<PendingEntry>,
    ) -> Result<Vec<ObservedInput>, UncoveredInput> {
        let uncovered = || UncoveredInput::File(path.to_owned());
        if aspect != Aspect::Socket
            && let Some(location) = self.cache.immutable.script_location(path, pending)
        {
            let bytes = |path: &Path| {
                paths::path2bytes(path)
                    .map(|b| b.to_vec())
                    .map_err(|_| uncovered())
            };
            return Ok(vec![ObservedInput {
                path: self.rooted(&location.path).ok_or_else(uncovered)?,
                digest: InputDigest::Immutable(bytes(&location.target)?),
                mode: None,
                probe: None,
                directory_probe: false,
            }]);
        }
        let started = started.filter(|_| !is_kernel_state(path));
        let (digest, mode, probe) = self.state(path, aspect, None, started, directory_probe)?;
        let mut inputs = vec![ObservedInput {
            path: self.rooted(path).ok_or_else(uncovered)?,
            digest,
            mode,
            probe,
            directory_probe: false,
        }];
        if aspect == Aspect::Existence && probe.is_some_and(|probe| probe.symlink) {
            inputs.push(ObservedInput {
                path: inputs[0].path.clone(),
                digest: link(path).ok_or_else(uncovered)?,
                mode: None,
                probe: None,
                directory_probe: false,
            });
        }
        Ok(inputs)
    }

    fn state(
        &self,
        path: &Path,
        aspect: Aspect,
        staging: Option<&tempfile::TempDir>,
        started: Option<FileTime>,
        directory_probe: bool,
    ) -> Result<State, UncoveredInput> {
        if aspect == Aspect::Socket {
            return Access::missing_socket(path)
                .then_some((InputDigest::MissingSocket, None, None))
                .ok_or(UncoveredInput::Socket);
        }
        let uncovered = || UncoveredInput::File(path.to_owned());
        // Failed opens and inspections share the existence slot. Give
        // them identical evidence regardless of which is recorded last.
        let mut probe = Probe {
            symlink: false,
            file: None,
        };
        let metadata = match path.symlink_metadata() {
            Ok(entry) if entry.is_symlink() => {
                observed_mode(path, &entry, started)?;
                probe.symlink = true;
                path.metadata()
            }
            other => other,
        };
        let metadata = match metadata {
            Ok(metadata) => metadata,
            Err(error) => {
                use std::io::ErrorKind::{NotADirectory, NotFound};
                return matches!(error.kind(), NotFound | NotADirectory)
                    .then_some((InputDigest::Absent, None, Some(probe)))
                    .ok_or_else(uncovered);
            }
        };
        let started = started.filter(|_| !directory_probe || !metadata.is_dir() || probe.symlink);
        let mode = observed_mode(path, &metadata, started)?;
        let digest = if metadata.is_dir() {
            match aspect {
                Aspect::Names => {
                    InputDigest::Listing(listing(path, staging).ok_or_else(uncovered)?)
                }
                Aspect::Socket => return Err(UncoveredInput::Socket),
                Aspect::Existence | Aspect::Contents | Aspect::Execution => {
                    InputDigest::Kind(EntryKind::Directory)
                }
            }
        } else if !metadata.is_file() || aspect == Aspect::Names {
            return Err(uncovered());
        } else if aspect == Aspect::Execution {
            InputDigest::Execution(execution(path).ok_or_else(uncovered)?)
        } else if aspect == Aspect::Existence {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                probe.file = Some((metadata.len(), metadata.nlink()));
            }
            InputDigest::Kind(EntryKind::File)
        } else if is_kernel_state(path) {
            // The metadata of these files does not reflect their contents.
            InputDigest::Blake3(file_digest(path).ok_or_else(uncovered)?)
        } else {
            let storage = &self.cache.store.layout.root;
            let digest = self.cache.artifacts.digest(path, storage);
            // The digest itself may be unavailable if the file changed
            // during hashing. Check the timestamp before rejecting it.
            if let Some(started) = started
                && observed_since(path, started).map_err(|_| uncovered())?
            {
                return Err(UncoveredInput::InputChanged(path.to_owned()));
            }
            InputDigest::Blake3(digest.ok_or_else(uncovered)?)
        };
        let probe = matches!(digest, InputDigest::Kind(_)).then_some(probe);
        Ok((digest, Some(mode), probe))
    }
}

/// A coarse timestamp may be the start of a tick containing the sample.
/// Within one second, allow for the coarsest decimal precision consistent
/// with the recorded time (including timestamps rounded to whole seconds).
fn possibly_changed(time: FileTime, started: FileTime) -> bool {
    if time.unix_seconds() != started.unix_seconds() {
        return time > started;
    }
    let mut tick = 1_000_000_000;
    while !time.nanoseconds().is_multiple_of(tick) {
        tick /= 10;
    }
    time.nanoseconds() >= started.nanoseconds() / tick * tick
}

/// A chmod updates ctime even when the bytes and mtime stay the same.
/// For a directory only check the observed entry, never walk its contents.
#[cfg(unix)]
pub(super) fn observed_mode(
    path: &Path,
    metadata: &std::fs::Metadata,
    started: Option<FileTime>,
) -> Result<u32, UncoveredInput> {
    use std::os::unix::fs::MetadataExt;
    if let Some(started) = started {
        let nanos = metadata
            .ctime_nsec()
            .try_into()
            .map_err(|_| UncoveredInput::Unobserved)?;
        let changed = FileTime::from_unix_time(metadata.ctime(), nanos);
        // A sibling publication can hide an earlier chmod or creation by
        // advancing both timestamps. Equal ctime and mtime prove neither.
        if possibly_changed(changed, started) {
            return Err(UncoveredInput::InputChanged(path.to_owned()));
        }
    }
    Ok(metadata.mode() & 0o7777)
}

#[cfg(not(unix))]
pub(super) fn observed_mode(
    _: &Path,
    _: &std::fs::Metadata,
    _: Option<FileTime>,
) -> Result<u32, UncoveredInput> {
    Err(UncoveredInput::Unobserved)
}

/// Timestamp the observed file after hashing. A writer can restore mtime
/// during the script, leaving the old output paired with the new digest.
/// This is a publication guard, separate from rerun-if-changed freshness.
fn observed_since(path: &Path, started: FileTime) -> CargoResult<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Check each stamp separately. A finer mtime can hide a rounded
        // ctime if we only consider the maximum.
        let changed = |meta: &std::fs::Metadata| -> CargoResult<bool> {
            let ctime = FileTime::from_unix_time(meta.ctime(), meta.ctime_nsec().try_into()?);
            Ok(possibly_changed(ctime, started)
                || possibly_changed(FileTime::from_last_modification_time(meta), started))
        };
        let mut entry = path.symlink_metadata()?;
        if entry.is_symlink() {
            if changed(&entry)? {
                return Ok(true);
            }
            entry = path.metadata()?;
        }
        Ok(!entry.is_file() || changed(&entry)?)
    }
    #[cfg(not(unix))]
    {
        Ok(possibly_changed(paths::mtime(path)?, started))
    }
}

#[test]
fn publication_checks_the_entire_input_tick() {
    let time = |nanos| FileTime::from_unix_time(1235, nanos);
    let started = time(123_456_789);
    for nanos in [0, 120_000_000, 123_456_700, 123_456_789, 123_456_790] {
        assert!(possibly_changed(time(nanos), started));
    }
    for nanos in [110_000_000, 123_456_600, 123_456_788] {
        assert!(!possibly_changed(time(nanos), started));
    }
    assert!(!possibly_changed(
        FileTime::from_unix_time(1234, 0),
        started
    ));
}

#[cfg(all(test, unix))]
#[test]
fn publication_detects_preserved_mtime_input_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input");
    std::fs::write(&path, "after").unwrap();
    let before = FileTime::from_unix_time(1234, 0);
    let started = FileTime::from_unix_time(1235, 0);
    filetime::set_file_mtime(&path, before).unwrap();
    assert!(observed_since(&path, started).unwrap());
    assert_eq!(
        observed_mode(&path, &path.metadata().unwrap(), Some(started)),
        Err(UncoveredInput::InputChanged(path.clone()))
    );
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn a_sibling_publication_can_mask_an_earlier_chmod() -> CargoResult<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let started = Some(FileTime::from_unix_time(1235, 0));
    let mode = path.metadata()?.mode() & 0o7777;
    assert_eq!(observed_mode(path, &path.metadata()?, None), Ok(mode));
    // A newly created directory can have equal ctime and mtime, too.
    assert_eq!(
        observed_mode(path, &path.metadata()?, started),
        Err(UncoveredInput::InputChanged(path.to_owned()))
    );
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode ^ 0o010))?;
    std::fs::write(path.join("unrelated.rlib"), b"")?;
    assert_eq!(
        observed_mode(path, &path.metadata()?, started),
        Err(UncoveredInput::InputChanged(path.to_owned()))
    );
    Ok(())
}

#[test]
fn legacy_script_inputs_require_evidence_for_the_observed_slot() -> CargoResult<()> {
    use crate::shared_storage::store::CandidateFile;

    let old = |digest| {
        serde_json::to_vec(&CandidateFile {
            path: RootedPath::Build(b"out/data".to_vec()),
            digest,
        })
    };
    let socket = old(InputDigest::MissingSocket)?;
    let input: ObservedInput = serde_json::from_slice(&socket)?;
    assert!(input.matches(Some((InputDigest::MissingSocket, None, None))));
    assert_eq!(serde_json::to_vec(&input)?, socket);

    let probe = Some(Probe {
        symlink: false,
        file: None,
    });
    let mut input: ObservedInput = serde_json::from_slice(&old(InputDigest::Absent)?)?;
    assert!(!input.matches(Some((InputDigest::Absent, None, probe))));
    input.probe = probe;
    assert!(input.matches(Some((InputDigest::Absent, None, probe))));
    assert!(serde_json::from_slice::<CandidateFile>(&serde_json::to_vec(&input)?).is_err());

    let digest = InputDigest::Kind(EntryKind::Directory);
    let mut input: ObservedInput = serde_json::from_slice(&old(digest.clone())?)?;
    input.probe = probe;
    assert!(!input.matches(Some((digest.clone(), Some(0o755), probe))));
    input.probe = None;
    input.mode = Some(0o755);
    assert!(!input.matches(Some((digest.clone(), Some(0o755), probe))));
    assert!(serde_json::from_slice::<CandidateFile>(&serde_json::to_vec(&input)?).is_err());
    input.probe = probe;
    assert!(input.matches(Some((digest.clone(), Some(0o755), probe))));
    assert!(!input.matches(Some((digest, Some(0o700), probe))));
    Ok(())
}

/// An input can have one state of each sort.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    Contents,
    Execution,
    Existence,
    Link,
    Names,
    Socket,
}

impl Slot {
    fn of(digest: &InputDigest) -> Self {
        match digest {
            InputDigest::Blake3(_) | InputDigest::Immutable(_) => Self::Contents,
            InputDigest::Absent | InputDigest::Kind(_) | InputDigest::MacroPath { .. } => {
                Self::Existence
            }
            InputDigest::Execution(_) => Self::Execution,
            InputDigest::MissingSocket => Self::Socket,
            InputDigest::Link(_) => Self::Link,
            InputDigest::Listing(_) | InputDigest::DirTree(_) => Self::Names,
        }
    }
}

/// Sample the build filesystem clock without changing Cargo's invocation
/// timestamp. Use the same file for a second sample so filesystems supporting
/// finer timestamps on a queried inode can distinguish the two writes.
fn publication_start(timestamp: &Path, mut tied: impl FnMut(FileTime) -> bool) -> Option<FileTime> {
    use std::io::Write as _;

    let mut probe = tempfile::tempfile_in(timestamp.parent()?).ok()?;
    let mut sample = || {
        probe.write_all(b".").ok()?;
        Some(FileTime::from_last_modification_time(
            &probe.metadata().ok()?,
        ))
    };
    let mut started = sample()?;
    if tied(started) {
        started = sample()?;
        if tied(started) {
            tracing::debug!("temporary parent and publication probe share a timestamp");
        }
    }
    Some(started)
}

#[test]
fn publication_probe_preserves_the_invocation_stamp() {
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let timestamp = dir.path().join("invoked.timestamp");
    fs::write(&timestamp, "freshness").unwrap();
    let old = FileTime::from_unix_time(1_000_000_000, 0);
    filetime::set_file_mtime(&timestamp, old).unwrap();
    for (tie, expected) in [(false, 1), (true, 2)] {
        let mut calls = 0;
        let result = publication_start(&timestamp, |_| {
            calls += 1;
            tie
        });
        assert!(result.unwrap() > old);
        assert_eq!(calls, expected);
        assert_eq!(paths::mtime(&timestamp).unwrap(), old);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    assert!(publication_start(&timestamp.join("missing"), |_| false).is_none());
}

impl Watch<'_> {
    /// Measure after creating the temporary directory and before validating
    /// the trial. Its parent might itself be an input. If resampling cannot
    /// resolve a timestamp tie, retain the ordinary conservative check.
    pub(crate) fn start(&self, timestamp: &Path, invocation: FileTime) -> FileTime {
        // TMPDIR may also name the build directory, a path dependency
        // or the resolved spelling of any of the roots a script inspects.
        let parent = self
            .temporary
            .path()
            .parent()
            .and_then(|p| Some((p, p.metadata().ok()?)));
        publication_start(timestamp, |started| {
            parent.as_ref().is_some_and(|(path, info)| {
                matches!(
                    observed_mode(path, info, Some(started)),
                    Err(UncoveredInput::InputChanged(_))
                )
            })
        })
        .unwrap_or(invocation)
    }

    pub(super) fn temporary(&self) -> &Path {
        self.temporary.path()
    }

    pub(super) fn fixed_temporary(&self) -> bool {
        self.surroundings.fixed_locations()
            && self.surroundings.logical_temporary(&self.out).as_deref()
                == Some(self.temporary.path())
    }

    /// A failed trial can only reject its folder if observation completed.
    /// Leave missing-program diagnostics to the ordinary run.
    pub(crate) fn observed(&self) -> bool {
        matches!(self.recorder.finish(), Observation::Complete(_))
    }

    /// Only find out which hidden programs the script looked for. Cargo cannot
    /// share the result, or the script failed, possibly for lack of a program.
    pub(crate) fn abandon(self) {
        if let Observation::Complete(accesses) = self.recorder.finish() {
            self.request_missing_programs(&accesses);
        }
    }

    /// Return the programs that the script looked for in vain in a closed
    /// environment, and warn about those that the shell of the user has.
    fn request_missing_programs(&self, accesses: &[Access]) -> BTreeSet<String> {
        let environment = &self.surroundings.cache.environment;
        if !environment.is_closed() {
            return BTreeSet::new();
        }
        let missing = (accesses.iter())
            .filter_map(|access| match access {
                Access::Execute(path) | Access::Inspect(path) => Some(path),
                _ => None,
            })
            .filter(|path| (path.parent()).is_some_and(|parent| self.search.contains(parent)))
            .filter_map(|path| path.file_name())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|name| !(self.search.iter()).any(|directory| directory.join(name).is_file()))
            .filter_map(|name| name.to_str().map(ToOwned::to_owned))
            .collect();
        environment.request_programs(&self.surroundings.name, &missing);
        missing
    }

    /// Return what another worktree needs to know about the finished run, or
    /// the reason why it has to run the script again.
    pub(super) fn finish(
        &self,
        started: FileTime,
        dependencies: &[PathBuf],
    ) -> Result<Evidence, Unshared> {
        let unshared = |input, placement| Unshared {
            reason: Withheld {
                program: Program::BuildScript {},
                input,
            },
            placement,
        };
        let (observation, origins) = self.recorder.finish_with_read_origins();
        let accesses = match observation {
            Observation::Complete(accesses) => accesses,
            Observation::Unavailable(reason) => {
                tracing::debug!(?reason, "script inputs unknown");
                return Err(unshared(UncoveredInput::Unobserved, None));
            }
        };
        let missing_programs = self.request_missing_programs(&accesses);
        let private = Private::new(&self.out, self.temporary.path());
        let relocation = self.surroundings.relocation(Some(&self.out));
        let inputs =
            self.surroundings
                .inputs(&accesses, &origins, self, &private, &relocation, started);
        // Another file of the build can contain the path of `OUT_DIR`.
        if let Err(UncoveredInput::Change(path)) = &inputs
            && self.surroundings.is_in_build(path)
        {
            return Err(unshared(UncoveredInput::Change(path.clone()), None));
        }
        let placement = self
            .placement(dependencies, &relocation)
            .unwrap_or_else(|error| {
                tracing::debug!(%error, "script output unreadable");
                Err(UncoveredInput::UnreadableOutput)
            });
        match (inputs, placement) {
            (Ok((inputs, programs, parents)), Ok(placement)) => Ok(Evidence {
                inputs,
                parents,
                programs,
                missing_programs,
                placement,
            }),
            // A concurrent edit does not excuse a separate output failure.
            (Ok(_) | Err(UncoveredInput::InputChanged(_)), Err(input)) => {
                Err(unshared(input, None))
            }
            (Err(input), placement) => Err(unshared(input, placement.ok())),
        }
    }

    /// Find out where the files are valid. The error names a location that
    /// another worktree does not have.
    fn placement(
        &self,
        dependencies: &[PathBuf],
        relocation: &Relocation,
    ) -> CargoResult<Result<Placement, UncoveredInput>> {
        let temporary = self.temporary.path();
        let real_temporary = Location::of(temporary).path;
        let out: Vec<_> = (relocation.spellings())
            .filter(|(role, _)| *role == Role::Out)
            .map(|(_, path)| path.as_os_str().as_encoded_bytes())
            .collect();
        // A script can embed a stable package path. The logical spelling
        // is bound to the unit and observed reads are still verified. Keep
        // checking the host spelling, temporary paths and OUT_DIR.
        let layout = self.surroundings.cache.virtual_paths.as_deref();
        // Configure logs can contain the temporary directory. Only its
        // deterministic logical spelling follows OUT_DIR into a permanent
        // folder. A random fallback, host spelling or external symlink must
        // still keep the run local.
        let fixed_temporary = self.fixed_temporary();
        let physical = layout
            .into_iter()
            .flat_map(|p| p.host_locations().iter().map(PathBuf::as_path));
        let logical = relocation
            .spellings()
            .filter(|(role, path)| {
                !matches!(role, Role::Workspace | Role::Package)
                    || !layout.is_some_and(|l| l.mapped_source(path))
            })
            .map(|(_, path)| path);
        let patterns = PlacementPatterns::new(logical, physical, temporary, &real_temporary);
        let parent = self
            .surroundings
            .cache
            .folders
            .parent_digest(&self.out)
            .map(|name| Finder::new(name.as_bytes()));
        let mut placement = Placement::Anywhere;
        let mut check = |bytes: &[u8], host_checked: bool| {
            if parent
                .as_ref()
                .is_some_and(|marker| relocation.references_parent(marker, bytes))
            {
                return Err(UncoveredInput::Location(self.out.clone()));
            }
            for (pattern, path) in patterns.remaining(host_checked) {
                for position in pattern.find_iter(bytes) {
                    // A dependency can forward another script's output
                    // directory in metadata. Only the advertised logical
                    // spelling is bound here. Reads still need input digests.
                    let advertised = *path == self.surroundings.build
                        && dependencies.iter().any(|dep| {
                            bytes[position..]
                                .strip_prefix(dep.as_os_str().as_encoded_bytes())
                                .is_some_and(|rest| {
                                    rest.first().is_none_or(|b| {
                                        b.is_ascii_whitespace() || b"/\\\0:;,\"'".contains(b)
                                    })
                                })
                        });
                    if !advertised
                        && !(fixed_temporary && *path == self.temporary.path())
                        && !out.iter().any(|out| bytes[position..].starts_with(out))
                    {
                        return Err(UncoveredInput::Location(path.to_path_buf()));
                    }
                    if advertised {
                        placement = Placement::Dependency;
                    } else if placement == Placement::Anywhere {
                        placement = Placement::Fixed;
                    }
                }
            }
            Ok(())
        };
        let mut bytes = Vec::new();
        for entry in walkdir::WalkDir::new(&self.out).min_depth(1) {
            let entry = entry?;
            // Parent-reference checks treat line breaks as path
            // boundaries. A real component can contain one on Unix.
            if parent.is_some() && entry.file_name().as_encoded_bytes().contains(&b'\n') {
                return Ok(Err(UncoveredInput::Location(entry.path().to_owned())));
            }
            let checked = if entry.path_is_symlink() {
                let target = std::fs::read_link(entry.path())?;
                let real = Location::of(entry.path()).path;
                let is_inside = real.starts_with(Location::of(&self.out).path);
                if is_inside || self.surroundings.cache.immutable.resolve(&real).is_some() {
                    check(target.as_os_str().as_encoded_bytes(), false)
                } else {
                    Err(UncoveredInput::Location(target))
                }
            } else if entry.file_type().is_file() {
                bytes.clear();
                let mut file = std::fs::File::open(entry.path())?;
                file.read_to_end(&mut bytes)?;
                #[cfg(target_os = "linux")]
                let host_checked = if let Some(scanner) = self.surroundings.cache.physical_scanner()
                {
                    if scanner.contains(&bytes)
                        || !super::compressed::clean(&file, scanner).unwrap_or(false)
                    {
                        return Ok(Err(UncoveredInput::Location(entry.path().to_owned())));
                    }
                    true
                } else {
                    false
                };
                #[cfg(not(target_os = "linux"))]
                let host_checked = false;
                check(&bytes, host_checked)
            } else {
                Ok(())
            };
            if let Err(input) = checked {
                return Ok(Err(input));
            }
        }
        Ok(Ok(placement))
    }
}

/// Search in diagnostic order, including the host paths for symlink targets
/// and for files that did not go through the physical artifact scanner.
struct PlacementPatterns<'a> {
    patterns: Vec<(Finder<'a>, &'a Path)>,
    host: std::ops::Range<usize>,
}

impl<'a> PlacementPatterns<'a> {
    fn new(
        logical: impl Iterator<Item = &'a Path>,
        host: impl Iterator<Item = &'a Path>,
        temporary: &'a Path,
        real_temporary: &'a Path,
    ) -> Self {
        let pattern = |path: &'a Path| (Finder::new(path.as_os_str().as_encoded_bytes()), path);
        let mut patterns: Vec<_> = logical.map(pattern).collect();
        let start = patterns.len();
        patterns.extend(host.map(pattern));
        let host = start..patterns.len();
        patterns.push(pattern(temporary));
        if temporary.as_os_str() != real_temporary.as_os_str() {
            patterns.push(pattern(real_temporary));
        }
        Self { patterns, host }
    }

    fn remaining(&self, host_checked: bool) -> impl Iterator<Item = &(Finder<'a>, &'a Path)> {
        // ArtifactScanner::physical includes every raw host spelling. A
        // negative result on these exact bytes rules out even a longer
        // spelling represented by its prefix. Keep both other groups.
        let rest = if host_checked {
            self.host.end
        } else {
            self.host.start
        };
        self.patterns[..self.host.start]
            .iter()
            .chain(&self.patterns[rest..])
    }
}

#[test]
fn placement_keeps_host_patterns_for_symlinks_and_unscreened_files() {
    let build = Path::new("/build");
    let host = [Path::new("/host"), Path::new("/host/root")];
    let temporary = Path::new("/tmp/script");
    let patterns = PlacementPatterns::new(
        std::iter::once(build),
        host.into_iter(),
        temporary,
        temporary,
    );
    // A symlink target is checked as text, even if the resolved target
    // lies inside the script output directory.
    let target = Path::new("/tmp/script/../host/root/build");
    #[cfg(unix)]
    let target = {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(target, &link).unwrap();
        std::fs::read_link(link).unwrap()
    };
    let target = target.as_os_str().as_encoded_bytes();
    let matches = |checked| {
        patterns
            .remaining(checked)
            .filter(|(finder, _)| finder.find(target).is_some())
            .map(|(_, path)| *path)
            .collect::<Vec<_>>()
    };
    assert_eq!(matches(false), [build, host[0], host[1], temporary]);
    assert_eq!(matches(true), [build, temporary]);

    // Path equality ignores redundant separators, byte searches do not.
    let other = Path::new("/tmp//script");
    let aliases = PlacementPatterns::new(std::iter::empty(), std::iter::empty(), temporary, other);
    assert!(
        aliases
            .remaining(true)
            .any(|(finder, _)| finder.find(b"/tmp//script").is_some())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn placement_physical_scanner_covers_raw_host_prefixes() {
    let roots = [
        PathBuf::from("/host"),
        PathBuf::from("/host/root"),
        PathBuf::from("/other"),
    ];
    let scanner = super::ArtifactScanner::physical(&roots);
    for root in roots {
        let mut bytes = vec![0; 8192];
        bytes.extend_from_slice(root.as_os_str().as_encoded_bytes());
        assert!(scanner.contains(&bytes));
    }
}

fn link(path: &Path) -> Option<InputDigest> {
    let target = std::fs::read_link(path).ok()?;
    Some(InputDigest::Link(paths::path2bytes(&target).ok()?.to_vec()))
}

/// Hash the names and types in a directory.
fn listing(directory: &Path, staging: Option<&tempfile::TempDir>) -> Option<ContentHash> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(directory).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let kind = entry.file_type().ok()?;
        // Rechecking a listing after materialization must see the directory
        // the script saw. Exclude only our own live staging directory, even
        // when the script listed its parent through a different spelling.
        if let Some(staging) = staging
            && kind.is_dir()
            && staging.path().file_name() == Some(name.as_os_str())
            && same_file::is_same_file(staging.path(), entry.path()).ok()?
        {
            continue;
        }
        let kind = if kind.is_dir() {
            "directory"
        } else if kind.is_symlink() {
            "link"
        } else {
            "file"
        };
        entries.push((name, kind));
    }
    entries.sort_unstable();
    let mut hash = KeyHasher::new(DIRECTORY_LISTING_DOMAIN);
    for (name, kind) in entries {
        hash.field(kind, name.as_encoded_bytes());
    }
    Some(hash.finish_hash())
}

/// Devices that have no state. A shell opens the terminal whenever it starts.
fn is_device(path: &Path) -> bool {
    const DEVICES: [&str; 6] = ["full", "null", "random", "tty", "urandom", "zero"];
    path.strip_prefix("/dev")
        .is_ok_and(|name| DEVICES.iter().any(|device| name == Path::new(device)))
}

/// Files that the process already holds. An earlier access covers them.
fn is_descriptor(path: &Path) -> bool {
    const STREAMS: [&str; 3] = ["/dev/stderr", "/dev/stdin", "/dev/stdout"];
    let is_number =
        |name: &Path| (name.to_str()).is_some_and(|name| name.parse::<std::ffi::c_uint>().is_ok());
    ["/dev/fd", "/proc/self/fd"]
        .iter()
        .any(|directory| path.strip_prefix(directory).is_ok_and(is_number))
        || STREAMS.iter().any(|stream| path == Path::new(stream))
}

/// Information about the process itself, or about the resources it gets. A
/// program uses it to choose the number of threads or a memory allocator.
fn is_process_state(path: &Path) -> bool {
    const STATE: [&str; 8] = [
        "/proc/meminfo",
        "/proc/self",
        "/proc/stat",
        "/proc/sys/vm",
        "/proc/thread-self",
        "/sys/devices/system/cpu",
        "/sys/fs/cgroup",
        "/sys/kernel/mm",
    ];
    let literal = !path.components().any(|part| part == Component::ParentDir);
    literal && STATE.iter().any(|root| path.starts_with(root))
}

/// Whether a file lists all environment variables of a process.
fn reveals_environment(path: &Path) -> bool {
    path.starts_with("/proc") && path.file_name().is_some_and(|name| name == "environ")
}

fn execution(path: &Path) -> Option<Execution> {
    #[cfg(target_os = "linux")]
    return Some(if super::can_execute(path) {
        Execution::Permitted
    } else {
        Execution::Denied
    });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        None
    }
}

fn is_kernel_state(path: &Path) -> bool {
    path.starts_with("/proc") || path.starts_with("/sys")
}
