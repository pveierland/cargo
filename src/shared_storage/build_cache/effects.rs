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

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cargo_util::collections::HashSet;
use cargo_util::{Access, AccessRecorder, Observation, ProcessBuilder, Scope, paths};
use filetime::FileTime;
use memchr::memmem::Finder;
use serde::{Deserialize, Serialize};

use super::environment::TEMPORARY_DIRECTORY;
use super::macros::{Kind, Location, Program, UncoveredInput, Withheld, is_native_code};
use super::relocation::{Relocation, Role};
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
    source: Source,
    workspace: PathBuf,
    build: PathBuf,
}

/// Whether the files of a package can change.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The package identity covers all files.
    Immutable,
    Editable,
}

/// A run of a script that is being observed.
pub(crate) struct Watch<'a> {
    surroundings: &'a Surroundings,
    recorder: AccessRecorder,
    /// The directories in which the script finds programs.
    search: BTreeSet<PathBuf>,
    out: PathBuf,
    /// The directory for temporary files, so that they are not mistaken for
    /// changes that matter to other programs.
    temporary: tempfile::TempDir,
}

/// Older readers reject extra fields on their `CandidateFile`. Preserve
/// the original encoding for observations that need no extra evidence.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObservedInput {
    path: RootedPath,
    digest: InputDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe: Option<Probe>,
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
    /// The programs and libraries that could read the environment.
    pub(super) programs: BTreeSet<PathBuf>,
    pub(super) missing_programs: BTreeSet<String>,
    pub(super) placement: Placement,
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

impl Surroundings {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let cache = runner.unit_cache.clone()?;
        if !cache.check.includes(runner, unit)
            || sharing::policy(runner, unit) == BuildCacheSharing::Local
        {
            return None;
        }
        let source = unit.pkg.package_id().source_id();
        Some(Self {
            cache,
            name: unit.pkg.name().to_string(),
            package: unit.pkg.root().to_owned(),
            source: if source.is_registry() || source.is_git() {
                Source::Immutable
            } else {
                Source::Editable
            },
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
        let recorder = AccessRecorder::new().scope(Scope::Changes);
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
            search,
            out: out.to_owned(),
            temporary,
        })
    }

    /// The directories that differ between worktrees.
    fn locations(&self) -> impl Iterator<Item = &Path> {
        let package = (self.source == Source::Editable).then_some(self.package.as_path());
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
    }

    /// Replace the locations that differ between worktrees.
    pub(super) fn relocation(&self, out: Option<&Path>) -> Relocation {
        let package = (self.source == Source::Editable).then_some((Role::Package, &self.package));
        let known = [
            (Role::Build, &self.build),
            (Role::Workspace, &self.workspace),
        ];
        Relocation::new(
            (out.map(|out| (Role::Out, out.to_owned())).into_iter())
                .chain((package.into_iter().chain(known)).map(|(role, path)| (role, path.clone()))),
        )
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
        staging: Option<&tempfile::TempDir>,
        started: Option<FileTime>,
        out: &Path,
    ) -> bool {
        let Some(path) = self.locate(&input.path) else {
            return false;
        };
        let started = started.filter(|_| !is_kernel_state(&path));
        let state = |aspect| self.state(&path, aspect, staging, started).ok();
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
                    let root = self
                        .relocation(None)
                        .spellings()
                        .any(|(_, dir)| dir == path);
                    self.guard_listing(&path, root, &Private::new(out, &temp))
                });
                self.state(&path, Aspect::Names, staging, started).ok()
            }
            InputDigest::Link(_) => link(&path).map(|digest| (digest, None, None)),
            InputDigest::Immutable(_) => (self.cache.immutable.recorded(&path))
                .and_then(|target| Some(paths::path2bytes(&target).ok()?.to_vec()))
                .map(|target| (InputDigest::Immutable(target), None, None)),
            InputDigest::MissingSocket => state(Aspect::Socket),
            InputDigest::DirTree(_) => None,
        };
        input.matches(actual)
    }

    /// Describe a path so that it can be found from another worktree.
    pub(super) fn rooted(&self, path: &Path) -> Option<RootedPath> {
        let bytes = |path| Some(paths::path2bytes(path).ok()?.to_vec());
        Some(if let Ok(relative) = path.strip_prefix(&self.package) {
            RootedPath::Pkg(bytes(relative)?)
        } else if let Ok(relative) = path.strip_prefix(&self.build) {
            RootedPath::Build(bytes(relative)?)
        } else if let Ok(relative) = path.strip_prefix(&self.workspace) {
            RootedPath::Ws(bytes(relative)?)
        } else {
            RootedPath::Absolute(bytes(path)?)
        })
    }

    /// Derive the inputs of a run from everything it asked for.
    fn inputs(
        &self,
        accesses: Vec<Access>,
        search: &BTreeSet<PathBuf>,
        private: &Private,
        started: FileTime,
    ) -> Result<(Vec<ObservedInput>, BTreeSet<PathBuf>), UncoveredInput> {
        let mut seen = HashSet::default();
        let mut used = BTreeSet::new();
        let mut programs = BTreeSet::new();
        let mut inputs = BTreeMap::new();
        for access in accesses {
            if !seen.insert(access.clone()) {
                continue;
            }
            let (path, aspect) = match access {
                Access::MissingSocket(path) => (path, Aspect::Socket),
                Access::Socket => return Err(UncoveredInput::Socket),
                // A script has no delegates.
                Access::Delegated(_) => continue,
                Access::Modify(path) => {
                    let real = Location::of(&path).path;
                    if !is_device(&path) && !is_descriptor(&path) && !private.contains(&real) {
                        return Err(UncoveredInput::Change(path));
                    }
                    continue;
                }
                Access::Replace(path) => {
                    let parent = path.parent().map(|parent| Location::of(parent).path);
                    let is_private = parent.is_some_and(|parent| private.contains(&parent));
                    // Creating a directory often starts with its parents,
                    // which fails without an effect if they exist.
                    if !is_private && !self.leads_to_known(&path, private) {
                        return Err(UncoveredInput::Change(path));
                    }
                    continue;
                }
                Access::Inspect(path) => {
                    // A shell looks for a program without trying to run it.
                    if path.parent().is_some_and(|parent| search.contains(parent)) {
                        used.insert((path.clone(), Aspect::Execution));
                    }
                    (path, Aspect::Existence)
                }
                Access::List(path) => (path, Aspect::Names),
                Access::Open(path) => {
                    // Cargo compares all variables of a closed environment.
                    let is_compared = self.cache.environment.is_closed() && is_process_state(&path);
                    if reveals_environment(&path) && !is_compared {
                        return Err(UncoveredInput::File(path));
                    }
                    (path, Aspect::Contents)
                }
                Access::Execute(path) => {
                    programs.insert(path.clone());
                    used.insert((path.clone(), Aspect::Execution));
                    (path, Aspect::Contents)
                }
            };
            used.insert((path, aspect));
        }
        let fixed = self.fixed_locations();
        let mut changed = None;
        let mut rejected = 0;
        for (path, aspect) in &used {
            let location = Location::of(path);
            // Scripts can inspect the mutable roots themselves, for example
            // to copy the permissions of CARGO_MANIFEST_DIR. A probe of a
            // root is not a search for a file above some other root.
            let root = self.locations().any(|dir| dir == path);
            if is_device(path)
                || is_descriptor(path)
                || is_process_state(path)
                || private.contains(&location.path)
                || self.covers(path, &location)
                || (!root && *aspect != Aspect::Names && self.leads_to_known(path, private))
            {
                continue;
            }
            if !root
                && (!fixed || *aspect == Aspect::Names)
                && let Some(name) = self.search_above(path, &used)
            {
                return Err(UncoveredInput::Search(name));
            }
            if *aspect == Aspect::Contents && is_native_code(path) {
                programs.insert(path.clone());
            }
            let check_time = *aspect != Aspect::Names || self.guard_listing(path, root, private);
            // A later permanent reason takes precedence over a race.
            match self.describe(path, *aspect, check_time.then_some(started)) {
                Err(reason @ UncoveredInput::InputChanged(_)) => {
                    changed.get_or_insert(reason);
                    rejected += 1;
                }
                result => {
                    for input in result? {
                        inputs.insert((input.path.clone(), Slot::of(&input.digest)), input);
                    }
                }
            }
            if inputs.len() + rejected > MAX_INPUTS {
                return Err(UncoveredInput::Excessive);
            }
        }
        if let Some(reason) = changed {
            return Err(reason);
        }
        // A search for a program tries paths that do not exist.
        programs.retain(|path| path.is_file() && !private.contains(&Location::of(path).path));
        Ok((inputs.into_values().collect(), programs))
    }

    fn is_in_build(&self, path: &Path) -> bool {
        path.starts_with(&self.build)
            || (Location::of(path).path).starts_with(Location::of(&self.build).path)
    }

    /// Whether the identity of the package determines what is at a path.
    fn covers(&self, path: &Path, location: &Location) -> bool {
        self.source == Source::Immutable
            && location.kind != Kind::Unknown
            && path.starts_with(&self.package)
            && location.path.starts_with(Location::of(&self.package).path)
    }

    /// Creating a private directory changes the ctime of its parent.
    /// Still compare that directory's mode and listing on every check.
    fn guard_listing(&self, path: &Path, root: bool, private: &Private) -> bool {
        root || !self.leads_to_known(path, private)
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
    fn search_above(&self, path: &Path, used: &BTreeSet<(PathBuf, Aspect)>) -> Option<PathBuf> {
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
                    let previous = below.join(name);
                    let aspects = [
                        Aspect::Existence,
                        Aspect::Contents,
                        Aspect::Names,
                        Aspect::Socket,
                    ];
                    return (aspects.into_iter())
                        .any(|aspect| used.contains(&(previous.clone(), aspect)))
                        .then(|| name.to_owned());
                }
                below = above;
            }
            None
        })
    }

    /// Record the state of an input. A link has a state of its own.
    fn describe(
        &self,
        path: &Path,
        aspect: Aspect,
        started: Option<FileTime>,
    ) -> Result<Vec<ObservedInput>, UncoveredInput> {
        let uncovered = || UncoveredInput::File(path.to_owned());
        if let Some(location) = self.cache.immutable.locate(path) {
            let bytes = |path: &Path| {
                paths::path2bytes(path)
                    .map(|b| b.to_vec())
                    .map_err(|_| uncovered())
            };
            return Ok(vec![ObservedInput {
                path: RootedPath::Absolute(bytes(&location.path)?),
                digest: InputDigest::Immutable(bytes(&location.target)?),
                mode: None,
                probe: None,
            }]);
        }
        let started = started.filter(|_| !is_kernel_state(path));
        let (digest, mode, probe) = self.state(path, aspect, None, started)?;
        let mut inputs = vec![ObservedInput {
            path: self.rooted(path).ok_or_else(uncovered)?,
            digest,
            mode,
            probe,
        }];
        if aspect == Aspect::Existence && probe.is_some_and(|probe| probe.symlink) {
            inputs.push(ObservedInput {
                path: inputs[0].path.clone(),
                digest: link(path).ok_or_else(uncovered)?,
                mode: None,
                probe: None,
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
fn observed_mode(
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
fn observed_mode(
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
            InputDigest::Absent | InputDigest::Kind(_) => Self::Existence,
            InputDigest::Execution(_) => Self::Execution,
            InputDigest::MissingSocket => Self::Socket,
            InputDigest::Link(_) => Self::Link,
            InputDigest::Listing(_) | InputDigest::DirTree(_) => Self::Names,
        }
    }
}

impl Watch<'_> {
    pub(super) fn fixed_temporary(&self) -> bool {
        self.surroundings.fixed_locations()
            && self.surroundings.logical_temporary(&self.out).as_deref()
                == Some(self.temporary.path())
    }

    /// A failed trial can only reject its folder if observation completed.
    /// Leave missing-program diagnostics to the ordinary run.
    pub(crate) fn observed(self) -> bool {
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
        self,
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
        let accesses = match self.recorder.finish() {
            Observation::Complete(accesses) => accesses,
            Observation::Unavailable(reason) => {
                tracing::debug!(?reason, "script inputs unknown");
                return Err(unshared(UncoveredInput::Unobserved, None));
            }
        };
        let missing_programs = self.request_missing_programs(&accesses);
        let private = Private::new(&self.out, self.temporary.path());
        let inputs = (self.surroundings).inputs(accesses, &self.search, &private, started);
        // Another file of the build can contain the path of `OUT_DIR`.
        if let Err(UncoveredInput::Change(path)) = &inputs
            && self.surroundings.is_in_build(path)
        {
            return Err(unshared(UncoveredInput::Change(path.clone()), None));
        }
        let placement = self.placement(dependencies).unwrap_or_else(|error| {
            tracing::debug!(%error, "script output unreadable");
            Err(UncoveredInput::UnreadableOutput)
        });
        match (inputs, placement) {
            (Ok((inputs, programs)), Ok(placement)) => Ok(Evidence {
                inputs,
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
    ) -> CargoResult<Result<Placement, UncoveredInput>> {
        let relocation = self.surroundings.relocation(Some(&self.out));
        let temporary = [
            self.temporary.path().to_owned(),
            Location::of(self.temporary.path()).path,
        ];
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
        let patterns: Vec<_> = relocation
            .spellings()
            .filter(|(role, path)| {
                !matches!(role, Role::Workspace | Role::Package)
                    || !layout.is_some_and(|l| l.mapped_source(path))
            })
            .map(|(_, path)| path)
            .chain(physical)
            .chain(temporary.iter().map(PathBuf::as_path))
            .map(|path| (Finder::new(path.as_os_str().as_encoded_bytes()), path))
            .collect();
        let parent = self
            .surroundings
            .cache
            .folders
            .parent_digest(&self.out)
            .map(|name| Finder::new(name.as_bytes()));
        let mut placement = Placement::Anywhere;
        let mut check = |bytes: &[u8]| {
            if parent
                .as_ref()
                .is_some_and(|marker| relocation.references_parent(marker, bytes))
            {
                return Err(UncoveredInput::Location(self.out.clone()));
            }
            for (pattern, path) in &patterns {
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
                    check(target.as_os_str().as_encoded_bytes())
                } else {
                    Err(UncoveredInput::Location(target))
                }
            } else if entry.file_type().is_file() {
                bytes.clear();
                let mut file = std::fs::File::open(entry.path())?;
                file.read_to_end(&mut bytes)?;
                #[cfg(target_os = "linux")]
                if let Some(scanner) = self.surroundings.cache.physical_scanner()
                    && (scanner.contains(&bytes)
                        || !super::compressed::clean(&file, scanner).unwrap_or(false))
                {
                    return Ok(Err(UncoveredInput::Location(entry.path().to_owned())));
                }
                check(&bytes)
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
