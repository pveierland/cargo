//! Observe what a build script uses and what it changes.
//!
//! A build script can read any file, start any program and write anywhere. The
//! directives it prints only tell Cargo when to run it again. Observe each run
//! instead and derive the inputs that have to be the same for another worktree
//! to get the same result. A run stays local if it changes anything besides
//! its output, or if its output contains the location of the worktree.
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

use super::macros::{Kind, Location, Program, UncoveredInput, Withheld};
use super::{
    BuildRunner, CandidateFile, ContentHash, InputDigest, KeyHasher, RootedPath, Unit, UnitCache,
    file_digest, sharing,
};
use crate::CargoResult;
use crate::shared_storage::keys::EntryKind;
use crate::workspace::BuildCacheSharing;

const DIRECTORY_LISTING_DOMAIN: &str = "directory-listing-v1";

/// More inputs would take longer to compare than most scripts run.
const MAX_INPUTS: usize = 16 * 1024;

/// The directories that a script knows.
pub(crate) struct Surroundings {
    cache: Arc<UnitCache>,
    package: PathBuf,
    source: Source,
    workspace: PathBuf,
    build: PathBuf,
    out: PathBuf,
}

/// Whether the files of a package can change.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The package identity covers all files.
    Immutable,
    Editable,
}

/// A run of a script that is being observed.
pub(crate) struct Watch {
    surroundings: Surroundings,
    recorder: AccessRecorder,
    /// The directory for temporary files, so that they are not mistaken for
    /// changes that matter to other programs.
    temporary: tempfile::TempDir,
}

/// What a run read from an input.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Aspect {
    Existence,
    Contents,
    Names,
}

impl Surroundings {
    pub(crate) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let cache = runner.unit_cache.clone()?;
        if sharing::policy(runner, unit) == BuildCacheSharing::Local {
            return None;
        }
        let source = unit.pkg.package_id().source_id();
        Some(Self {
            cache,
            package: unit.pkg.root().to_owned(),
            source: if source.is_registry() || source.is_git() {
                Source::Immutable
            } else {
                Source::Editable
            },
            workspace: runner.bcx.ws.root().to_owned(),
            build: runner.bcx.ws.build_dir().into_path_unlocked(),
            out: runner.files().out_dir(unit),
        })
    }

    /// Observe the next run of `cmd`.
    pub(crate) fn watch(self, cmd: &mut ProcessBuilder) -> CargoResult<Watch> {
        // A script can create a project here, which must not become a member
        // of the workspace that contains the build directory.
        let temporary = tempfile::Builder::new().prefix("cargo-script").tempdir()?;
        let recorder = AccessRecorder::new().scope(Scope::Changes);
        cmd.record_accesses(&recorder)
            .env("TMPDIR", temporary.path());
        Ok(Watch {
            surroundings: self,
            recorder,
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

    /// Describe a path so that it can be found from another worktree.
    fn rooted(&self, path: &Path) -> Option<RootedPath> {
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
        private: &[&Path],
        started: FileTime,
    ) -> Result<Vec<CandidateFile>, UncoveredInput> {
        let private: Vec<_> = (private.iter())
            .map(|directory| Location::of(directory).path)
            .collect();
        let mut seen = HashSet::default();
        let mut used = BTreeSet::new();
        for access in accesses {
            if !seen.insert(access.clone()) {
                continue;
            }
            let (path, aspect) = match access {
                Access::Socket => return Err(UncoveredInput::Socket),
                Access::Modify(path) => {
                    let real = Location::of(&path).path;
                    if !is_device(&path)
                        && !is_descriptor(&path)
                        && !private.iter().any(|root| real.starts_with(root))
                    {
                        return Err(UncoveredInput::Change(path));
                    }
                    continue;
                }
                Access::Replace(path) => {
                    let parent = path.parent().map(|parent| Location::of(parent).path);
                    let is_private =
                        parent.is_some_and(|dir| private.iter().any(|root| dir.starts_with(root)));
                    // Creating a directory often starts with its parents,
                    // which fails without an effect if they exist.
                    if !is_private && !self.leads_to_known(&path, &private) {
                        return Err(UncoveredInput::Change(path));
                    }
                    continue;
                }
                Access::Inspect(path) => (path, Aspect::Existence),
                Access::List(path) => (path, Aspect::Names),
                Access::Open(path) | Access::Execute(path) => (path, Aspect::Contents),
            };
            used.insert((path, aspect));
        }
        let mut inputs = BTreeMap::new();
        for (path, aspect) in &used {
            let location = Location::of(path);
            if is_device(path)
                || is_descriptor(path)
                || is_process_state(path)
                || private.iter().any(|root| location.path.starts_with(root))
                || self.covers(path, &location)
                || (*aspect != Aspect::Names && self.leads_to_known(path, &private))
            {
                continue;
            }
            if let Some(name) = self.search_above(path, &used) {
                return Err(UncoveredInput::Search(name));
            }
            let uncovered = || UncoveredInput::File(path.clone());
            for input in self
                .describe(path, *aspect, started)
                .ok_or_else(uncovered)?
            {
                inputs.insert((input.path.clone(), Slot::of(&input.digest)), input);
            }
            if inputs.len() > MAX_INPUTS {
                return Err(UncoveredInput::Excessive);
            }
        }
        Ok(inputs.into_values().collect())
    }

    /// Whether the identity of the package determines what is at a path.
    fn covers(&self, path: &Path, location: &Location) -> bool {
        self.source == Source::Immutable
            && location.kind != Kind::Unknown
            && path.starts_with(&self.package)
            && location.path.starts_with(Location::of(&self.package).path)
    }

    /// Whether a program resolves this path on the way to a known directory.
    fn leads_to_known(&self, path: &Path, private: &[PathBuf]) -> bool {
        self.locations()
            .chain([self.package.as_path(), &self.out])
            .chain(private.iter().map(PathBuf::as_path))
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
                    let aspects = [Aspect::Existence, Aspect::Contents, Aspect::Names];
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
        started: FileTime,
    ) -> Option<Vec<CandidateFile>> {
        if let Some(location) = self.cache.immutable.locate(path) {
            return Some(vec![CandidateFile {
                path: RootedPath::Absolute(paths::path2bytes(&location.path).ok()?.to_vec()),
                digest: InputDigest::Immutable(paths::path2bytes(&location.target).ok()?.to_vec()),
            }]);
        }
        let mut states = vec![self.state(path, aspect)?];
        // An edit during the run can have happened before or after the read.
        if matches!(states[0], InputDigest::Blake3(_))
            && !is_kernel_state(path)
            && paths::mtime(path).ok()? >= started
        {
            return None;
        }
        if aspect == Aspect::Existence
            && let Ok(target) = std::fs::read_link(path)
        {
            states.push(InputDigest::Link(paths::path2bytes(&target).ok()?.to_vec()));
        }
        let path = self.rooted(path)?;
        let input = |digest| CandidateFile {
            path: path.clone(),
            digest,
        };
        Some(states.into_iter().map(input).collect())
    }

    fn state(&self, path: &Path, aspect: Aspect) -> Option<InputDigest> {
        let metadata = match path.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                use std::io::ErrorKind::{NotADirectory, NotFound};
                return matches!(error.kind(), NotFound | NotADirectory)
                    .then_some(InputDigest::Absent);
            }
        };
        Some(if metadata.is_dir() {
            match aspect {
                Aspect::Names => InputDigest::Listing(listing(path)?),
                Aspect::Existence | Aspect::Contents => InputDigest::Kind(EntryKind::Directory),
            }
        } else if !metadata.is_file() {
            return None;
        } else if aspect == Aspect::Existence {
            InputDigest::Kind(EntryKind::File)
        } else if is_kernel_state(path) {
            // The metadata of these files does not reflect their contents.
            InputDigest::Blake3(file_digest(path)?)
        } else {
            let storage = &self.cache.store.layout.root;
            InputDigest::Blake3(self.cache.artifacts.digest(path, storage)?)
        })
    }
}

/// An input can have one state of each sort.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    Contents,
    Existence,
    Link,
    Names,
}

impl Slot {
    fn of(digest: &InputDigest) -> Self {
        match digest {
            InputDigest::Blake3(_) | InputDigest::Immutable(_) => Self::Contents,
            InputDigest::Absent | InputDigest::Kind(_) => Self::Existence,
            InputDigest::Link(_) => Self::Link,
            InputDigest::Listing(_) | InputDigest::DirTree(_) => Self::Names,
        }
    }
}

impl Watch {
    /// Return the inputs of the finished run, or the reason why its result is
    /// only valid in this worktree.
    pub(crate) fn finish(
        self,
        stdout: &[u8],
        stderr: &[u8],
        started: FileTime,
    ) -> Result<Vec<CandidateFile>, Withheld> {
        let withheld = |input| Withheld {
            program: Program::BuildScript {},
            input,
        };
        let accesses = match self.recorder.finish() {
            Observation::Complete(accesses) => accesses,
            Observation::Unavailable(reason) => {
                tracing::debug!(?reason, "script inputs unknown");
                return Err(withheld(UncoveredInput::Unobserved));
            }
        };
        let surroundings = &self.surroundings;
        let private = [surroundings.out.as_path(), self.temporary.path()];
        let inputs = surroundings
            .inputs(accesses, &private, started)
            .map_err(withheld)?;
        match self.embedded_location(stdout, stderr) {
            Ok(None) => Ok(inputs),
            Ok(Some(location)) => Err(withheld(UncoveredInput::Location(location))),
            Err(error) => {
                tracing::debug!(%error, "script output unreadable");
                Err(withheld(UncoveredInput::Unobserved))
            }
        }
    }

    /// Find a location in the output that another worktree does not have.
    fn embedded_location(&self, stdout: &[u8], stderr: &[u8]) -> CargoResult<Option<PathBuf>> {
        let surroundings = &self.surroundings;
        let mut patterns = Vec::new();
        // The first match is the most specific one.
        for location in [surroundings.out.as_path(), self.temporary.path()]
            .into_iter()
            .chain(surroundings.locations())
        {
            let real = Location::of(location).path;
            let spellings = [location.to_owned(), real];
            for spelling in &spellings[..if spellings[0] == spellings[1] { 1 } else { 2 }] {
                let bytes = spelling.as_os_str().as_encoded_bytes();
                patterns.push((Finder::new(bytes).into_owned(), location));
            }
        }
        let find = |bytes: &[u8]| {
            (patterns.iter())
                .find(|(pattern, _)| pattern.find(bytes).is_some())
                .map(|(_, location)| location.to_path_buf())
        };
        if let Some(location) = find(stdout).or_else(|| find(stderr)) {
            return Ok(Some(location));
        }
        let mut bytes = Vec::new();
        for entry in walkdir::WalkDir::new(&surroundings.out) {
            let entry = entry?;
            let found = if entry.path_is_symlink() {
                let target = std::fs::read_link(entry.path())?;
                find(target.as_os_str().as_encoded_bytes())
            } else if entry.file_type().is_file() {
                bytes.clear();
                std::fs::File::open(entry.path())?.read_to_end(&mut bytes)?;
                find(&bytes)
            } else {
                None
            };
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }
}

/// Hash the names and types in a directory.
fn listing(directory: &Path) -> Option<ContentHash> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(directory).ok()? {
        let entry = entry.ok()?;
        let kind = entry.file_type().ok()?;
        let kind = if kind.is_dir() {
            "directory"
        } else if kind.is_symlink() {
            "link"
        } else {
            "file"
        };
        entries.push((entry.file_name(), kind));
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

fn is_kernel_state(path: &Path) -> bool {
    path.starts_with("/proc") || path.starts_with("/sys")
}
