//! Decide whether a compilation that expanded procedural macros may be shared.
//!
//! A macro is a program that runs inside the compiler. It can read inputs that
//! neither the request nor dep-info mentions. Observe such a compilation and
//! keep its result local unless the request already covers everything it used.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use cargo_util::collections::HashSet;
use cargo_util::{Access, AccessRecorder, Observation, ProcessBuilder, Scope, paths};
use serde::{Deserialize, Serialize};

use super::searches::{self, Searches};
use super::{Recipe, Request, RootedPath};
use crate::workspace::PackageId;

/// The macro libraries that a compilation can load.
#[derive(Default)]
pub(super) struct Macros {
    packages: BTreeSet<PackageId>,
    libraries: BTreeSet<PathBuf>,
}

impl Macros {
    pub(super) fn names(&self) -> Vec<String> {
        self.packages
            .iter()
            .map(|id| format!("{}@{}", id.name(), id.version()))
            .collect()
    }

    pub(super) fn libraries(&self) -> impl Iterator<Item = &Path> {
        self.libraries.iter().map(PathBuf::as_path)
    }

    pub(super) fn insert(&mut self, package: PackageId, library: PathBuf) {
        self.packages.insert(package);
        self.libraries.insert(library);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.libraries.is_empty()
    }
}

/// An input of an expansion that the request does not cover.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum UncoveredInput {
    File(PathBuf),
    Program(PathBuf),
    Socket,
    /// A change that another worktree would not see.
    Change(PathBuf),
    /// A search from the worktree up to the root directory, which can find
    /// something else for another location.
    Search(PathBuf),
    /// The output contains this directory, which is only valid locally.
    Location(PathBuf),
    /// Too many inputs to compare.
    Excessive,
    /// Nothing is known about the inputs.
    Unobserved,
}

impl fmt::Display for UncoveredInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(f, "used `{}`", path.display()),
            Self::Program(path) => write!(f, "ran `{}`", path.display()),
            Self::Socket => write!(f, "opened a socket"),
            Self::Change(path) => write!(f, "changed `{}`", path.display()),
            Self::Search(path) => {
                write!(f, "searched above the worktree for `{}`", path.display())
            }
            Self::Location(path) => write!(f, "wrote the location `{}`", path.display()),
            Self::Excessive => write!(f, "used too many files"),
            Self::Unobserved => write!(f, "could not be observed"),
        }
    }
}

/// The program that used an input.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Program {
    /// The macros the compilation could have expanded. The operating system
    /// cannot tell which of them used the input.
    Macros(Vec<String>),
    BuildScript {},
}

impl fmt::Display for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Macros(macros) = self else {
            return write!(f, "its build script");
        };
        let subject = match macros.as_slice() {
            [_] => "its macro",
            _ => "one of its macros",
        };
        write!(f, "{subject} ({})", macros.join(", "))
    }
}

/// Explains why the result of a compilation or a build script stays local.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Withheld {
    #[serde(flatten)]
    pub(crate) program: Program,
    pub(crate) input: UncoveredInput,
}

impl fmt::Display for Withheld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.program, self.input)
    }
}

impl Request {
    fn check_generator_outputs(&self) -> bool {
        self.recipe.product == super::Product::BuildScript && !self.recipe.excluded.is_empty()
    }

    /// Observe the compiler if it can load macros or starts a linker.
    pub(crate) fn observer(&self, cmd: &ProcessBuilder) -> Option<AccessRecorder> {
        let is_observed = self.recipe.searches() == Searches::Observed;
        let recorder = AccessRecorder::new();
        if self.check_generator_outputs() {
            // rustc can reopen its freshly linked executable. Avoid
            // attributing pre-existing files to this invocation.
            if !matches!(self.recipe.output.try_exists(), Ok(false))
                && self.recipe.output.read_dir().ok()?.next().is_some()
            {
                return None;
            }
        } else if self.recipe.dependencies.macros().is_empty() && !self.recipe.observes_link() {
            return is_observed.then(|| recorder.scope(Scope::Searches));
        }
        // Either collect evidence for the native driver and its children
        // or rely on the user's link identity for their inputs.
        let linker = (self.recipe.product.is_linked())
            .then(|| super::find_program(cmd, "cc"))
            .flatten();
        Some(match linker {
            Some(linker) if self.recipe.observes_link() => {
                let recorder = recorder.track(linker);
                if self.build_alias.is_some() {
                    // Physical seeds launch rustc through a trusted mount wrapper.
                    recorder.setup_wrapper(cmd.get_program().into())
                } else {
                    recorder
                }
            }
            Some(linker) if is_observed => {
                (recorder.delegate(linker)).search(searches::directories(cmd))
            }
            Some(linker) => recorder.delegate(linker),
            None => recorder,
        })
    }

    /// A build script is compiled separately from its execution. The
    /// compiler may inspect files or missing names not listed in dep-info.
    /// Only share the binary if no such lookup used an excluded package
    /// directory. The actual linker remains covered by the host link ID.
    fn review_generator_outputs(&self, observation: &Observation) -> Result<(), Withheld> {
        let withheld = |input| Withheld {
            program: Program::BuildScript {},
            input,
        };
        let Observation::Complete(accesses) = observation else {
            return Err(withheld(UncoveredInput::Unobserved));
        };
        let layout = self
            .recipe
            .cache
            .virtual_paths
            .as_ref()
            .ok_or_else(|| withheld(UncoveredInput::Unobserved))?;
        let mut seen = HashSet::default();
        for access in accesses {
            if !seen.insert(access) {
                continue;
            }
            let path = match access {
                Access::Open(path)
                | Access::List(path)
                | Access::Inspect(path)
                | Access::Execute(path)
                | Access::Modify(path)
                | Access::Replace(path) => path,
                Access::Socket | Access::MissingSocket(_) => {
                    return Err(withheld(UncoveredInput::Socket));
                }
                Access::Delegated(_) => continue,
            };
            let location = Location::of(path);
            let below = |dir: &Path| path.starts_with(dir) || location.path.starts_with(dir);
            // The same files also have a spelling in the output mounts.
            // rustc creates and inspects its own outputs, but an actual
            // input file there (including a prior incremental cache) might
            // hide a source read that did not appear in dep-info.
            let output = &self.recipe.output;
            let incremental = self.recipe.incremental.as_deref();
            let own_output = location.path.starts_with(output)
                || match access {
                    Access::Inspect(_) => {
                        output.starts_with(&location.path)
                            || incremental.is_some_and(|dir| {
                                dir.starts_with(&location.path) || location.path.starts_with(dir)
                            })
                    }
                    Access::Modify(_) | Access::Replace(_) => {
                        incremental.is_some_and(|dir| location.path.starts_with(dir))
                    }
                    Access::Open(_) | Access::List(_) => {
                        // rustc searches the crate directory for prior
                        // sessions even on the first build. Never allow a
                        // read of a session file.
                        location.kind == Kind::Directory
                            && incremental.is_some_and(|dir| location.path.parent() == Some(dir))
                    }
                    _ => false,
                };
            if location.kind == Kind::Unknown
                || self.recipe.excluded.iter().any(|dir| below(dir))
                || ((below(layout.build()) || below(layout.target())) && !own_output)
            {
                tracing::trace!(?access, "uncovered generator input");
                return Err(withheld(UncoveredInput::File(path.clone())));
            }
        }
        Ok(())
    }

    /// Return the inputs that neither the request nor the `external` files in
    /// dep-info cover. The result is only valid for the same inputs.
    ///
    /// The error names the first input that nothing covers.
    pub(super) fn review(
        &self,
        observation: Observation,
        projection: Option<&Path>,
        external: &BTreeSet<RootedPath>,
    ) -> Result<Reviewed, Withheld> {
        let mut reviewed = Reviewed::default();
        if self.check_generator_outputs() {
            self.review_generator_outputs(&observation)?;
        }
        let macros = self.recipe.dependencies.macros();
        if macros.is_empty() {
            return Ok(reviewed);
        }
        let withheld = |input| Withheld {
            program: Program::Macros(macros.names()),
            input,
        };
        let accesses = match observation {
            Observation::Complete(accesses) => accesses,
            Observation::Unavailable(reason) => {
                tracing::debug!(?reason, "macro inputs unknown");
                return Err(withheld(UncoveredInput::Unobserved));
            }
        };
        let known = Known::new(self, projection, external);
        // No macro can run before the compiler opens its library. Earlier
        // requests belong to the compiler, which can already have expanded a
        // macro that a dependency declares.
        let loaded = (accesses.iter())
            .position(|access| match access {
                Access::Open(path) => known.libraries.contains(&Location::of(path).path),
                _ => false,
            })
            .unwrap_or(accesses.len());
        let mut accesses = accesses.into_iter();
        for access in accesses.by_ref().take(loaded) {
            if let Some(UncoveredInput::File(path)) = known.uncovered(access) {
                reviewed.files.extend(known.dependency_file(&path));
            }
        }
        let mut seen = HashSet::default();
        let mut uncovered = accesses
            .filter(|access| seen.insert(access.clone()))
            .filter_map(|access| {
                let input = known.uncovered(access.clone())?;
                if let UncoveredInput::File(path) = &input {
                    if let Some(file) = known.dependency_file(path) {
                        reviewed.files.insert(file);
                        return None;
                    }
                    if let Some(location) = known.immutable(&access) {
                        reviewed.immutable.insert(location);
                        return None;
                    }
                }
                Some(input)
            });
        match uncovered.next() {
            None => {
                drop(uncovered);
                Ok(reviewed)
            }
            Some(UncoveredInput::Program(first)) => {
                // A search through `PATH` can try several directories.
                let program = uncovered
                    .map_while(|input| match input {
                        UncoveredInput::Program(path) => Some(path),
                        _ => None,
                    })
                    .take_while(|path| path.file_name() == first.file_name())
                    .last();
                Err(withheld(UncoveredInput::Program(program.unwrap_or(first))))
            }
            Some(input) => Err(withheld(input)),
        }
    }
}

/// Inputs of a compilation with macros that must be the same for its reuse.
#[derive(Default)]
pub(super) struct Reviewed {
    /// Files of dependencies, which can change.
    pub(super) files: BTreeSet<RootedPath>,
    pub(super) immutable: BTreeSet<Immutable>,
}

/// A path to a location that never changes.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Immutable {
    pub(super) path: RootedPath,
    pub(super) target: Vec<u8>,
}

/// Where a path leads once symbolic links are followed.
pub(super) struct Location {
    pub(super) path: PathBuf,
    pub(super) kind: Kind,
}

#[derive(PartialEq, Eq)]
pub(super) enum Kind {
    Directory,
    File,
    Missing,
    /// The path cannot be resolved, for example below an unreadable directory.
    Unknown,
}

impl Location {
    pub(super) fn of(path: &Path) -> Self {
        // Resolve the deepest part that exists. Without links or parent
        // components, the remaining names are then literal.
        let mut existing = path;
        loop {
            match existing.canonicalize() {
                Ok(real) => {
                    let rest = path.strip_prefix(existing).unwrap();
                    let kind = if !rest.as_os_str().is_empty() {
                        if rest.components().all(|c| matches!(c, Component::Normal(_))) {
                            Kind::Missing
                        } else {
                            Kind::Unknown
                        }
                    } else if real.is_dir() {
                        Kind::Directory
                    } else {
                        Kind::File
                    };
                    return Self {
                        path: real.join(rest),
                        kind,
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {}
                Err(_) => break,
            }
            let Some(parent) = existing.parent() else {
                break;
            };
            existing = parent;
        }
        Self {
            path: path.to_owned(),
            kind: Kind::Unknown,
        }
    }
}

/// The part of the file system that a request covers. Paths are resolved
/// unless noted otherwise.
struct Known<'a> {
    request: &'a Request,
    /// The library directories of the toolchain, as given. Links in them can
    /// lead to other immutable locations.
    toolchain: Vec<PathBuf>,
    /// The spelling of the other locations, which can contain links.
    unresolved: Vec<PathBuf>,
    package: PathBuf,
    excluded: Vec<PathBuf>,
    /// Trees that are immutable, private to this compilation or recorded in
    /// the request together with their file names.
    trees: Vec<PathBuf>,
    /// Outputs of producers. The compiler searches the directories they are in.
    artifacts: BTreeSet<PathBuf>,
    search: BTreeSet<PathBuf>,
    libraries: BTreeSet<PathBuf>,
    /// Files outside the package that are recorded with the result.
    external: BTreeSet<PathBuf>,
}

impl<'a> Known<'a> {
    fn new(
        request: &'a Request,
        projection: Option<&Path>,
        external: &BTreeSet<RootedPath>,
    ) -> Self {
        let real = |path: &Path| Location::of(path).path;
        let recipe: &Recipe = &request.recipe;
        let artifacts: BTreeSet<_> = recipe.dependencies.artifacts().map(real).collect();
        // The compiler probes for the library directory of the sysroot.
        let toolchain: Vec<_> = ["lib/rustlib", "lib64/rustlib"]
            .map(|dir| recipe.sysroot.join(dir))
            .into_iter()
            .chain([recipe.target_libdir.clone()])
            .collect();
        let locations: Vec<_> = [recipe.output.as_path()]
            .into_iter()
            .chain(recipe.incremental.as_deref())
            .chain(projection)
            .chain(recipe.dependencies.immutable_sources())
            .chain(recipe.dependencies.generated_trees())
            .collect();
        let trees = (locations.iter().copied())
            .chain(toolchain.iter().map(PathBuf::as_path))
            .map(real)
            // A packaged toolchain can link each library into the sysroot.
            .chain(toolchain_storage(&recipe.target_libdir))
            .collect();
        let mut external: Vec<_> = (external.iter())
            .filter_map(|path| recipe.recorded_path(path))
            .collect();
        if matches!(recipe.links, Some(super::SourceLinks::Workspace { .. })) {
            // Each target is a plain file validated by the source walk.
            // A macro can resolve the link and then read the target under
            // its own name. Cover that path and inspections of its parents.
            external.extend(request.sources.links.iter().map(|(link, payload)| {
                paths::normalize_path(&recipe.package.join(link).parent().unwrap().join(payload))
            }));
        }
        let mut unresolved: Vec<_> = (locations.into_iter())
            .chain(recipe.dependencies.artifacts().filter_map(Path::parent))
            .chain([recipe.package.as_path()])
            .chain(external.iter().map(PathBuf::as_path))
            .map(Path::to_owned)
            .collect();
        if let Some(alias) = &request.build_alias {
            for path in std::iter::once(&recipe.output).chain(&recipe.incremental) {
                if let Ok(relative) = path.strip_prefix(&recipe.build) {
                    unresolved.push(alias.join(relative));
                }
            }
        }
        Self {
            request,
            toolchain,
            unresolved,
            package: real(&recipe.package),
            excluded: recipe.excluded.iter().map(|path| real(path)).collect(),
            trees,
            search: artifacts
                .iter()
                .filter_map(|path| path.parent().map(Path::to_owned))
                .collect(),
            artifacts,
            libraries: recipe.dependencies.macros().libraries().map(real).collect(),
            external: external.iter().map(|path| real(path)).collect(),
        }
    }

    fn uncovered(&self, access: Access) -> Option<UncoveredInput> {
        match access {
            Access::Open(path)
            | Access::List(path)
            | Access::Modify(path)
            | Access::Replace(path) => (!self.covers(&path)).then_some(UncoveredInput::File(path)),
            Access::Inspect(path) => (!self.covers(&path) && !self.is_ancestor(&path))
                .then_some(UncoveredInput::File(path)),
            Access::Execute(path) => Some(UncoveredInput::Program(path)),
            Access::Socket | Access::MissingSocket(_) => Some(UncoveredInput::Socket),
            Access::Delegated(_) => None,
        }
    }

    fn covers(&self, path: &Path) -> bool {
        // Resolve an observed name from the compiler's mount namespace
        // using this invocation's output and incremental trees, including
        // any links in them. No other alias is an authorized input.
        let output;
        let path = if let Some(alias) = self.request.build_alias.as_deref()
            && let Ok(relative) = path.strip_prefix(alias)
        {
            if relative
                .components()
                .any(|part| part == Component::ParentDir)
            {
                return false;
            }
            let recipe = &self.request.recipe;
            output = recipe.build.join(relative);
            if !output.starts_with(&recipe.output)
                && !recipe
                    .incremental
                    .as_ref()
                    .is_some_and(|root| output.starts_with(root))
            {
                return false;
            }
            output.as_path()
        } else {
            path
        };
        if is_virtual(path) || is_neutral_device(path) {
            return true;
        }
        let Location { path: real, kind } = Location::of(path);
        if kind == Kind::Unknown {
            return false;
        }
        let literal = !path.components().any(|part| part == Component::ParentDir);
        if (literal && self.toolchain.iter().any(|dir| path.starts_with(dir)))
            || self.artifacts.contains(&real)
            || self.external.contains(&real)
            || self.search.contains(&real)
            || (kind == Kind::Missing
                && real
                    .parent()
                    .is_some_and(|parent| self.search.contains(parent)))
            || self.trees.iter().any(|tree| real.starts_with(tree))
        {
            return true;
        }
        let Ok(relative) = real.strip_prefix(&self.package) else {
            return false;
        };
        if self.excluded.iter().any(|path| real.starts_with(path)) || relative.starts_with(".git") {
            return false;
        }
        match kind {
            Kind::File => self.request.sources.files.contains_key(relative),
            // The request lists every file, so it also covers absent names.
            Kind::Directory | Kind::Missing => true,
            Kind::Unknown => false,
        }
    }

    /// Identify a source file or a generated file of a dependency.
    ///
    /// The compiler reads the source of a `macro_rules!` macro that expands to
    /// a format string. It does not list this file in dep-info, and its output
    /// depends on whether the file still matches the metadata.
    fn dependency_file(&self, path: &Path) -> Option<RootedPath> {
        let recipe = &self.request.recipe;
        let dependencies = &recipe.dependencies;
        for (index, dir) in dependencies.script_outputs().enumerate() {
            if let Some(relative) = direct_file(dir, path) {
                let rel = paths::path2bytes(relative).ok()?.to_vec();
                return Some(RootedPath::BuildScriptOut { index, rel });
            }
        }
        // The build directory is often inside the workspace.
        if path.starts_with(&recipe.build)
            || !(dependencies.mutable_sources()).any(|package| path.starts_with(package))
        {
            return None;
        }
        let relative = direct_file(&recipe.cwd, path)?;
        Some(RootedPath::Ws(paths::path2bytes(relative).ok()?.to_vec()))
    }

    /// Identify a location below an immutable root.
    fn immutable(&self, access: &Access) -> Option<Immutable> {
        let path = match access {
            Access::Open(path) => {
                // Native code can use environment variables that no other
                // part of the request mentions.
                if is_native_code(path) {
                    return None;
                }
                path
            }
            Access::Inspect(path) | Access::List(path) => path,
            Access::Modify(_)
            | Access::Replace(_)
            | Access::Execute(_)
            | Access::Socket
            | Access::MissingSocket(_)
            | Access::Delegated(_) => return None,
        };
        let location = self.request.recipe.cache.immutable.locate(path)?;
        Some(Immutable {
            path: RootedPath::Absolute(paths::path2bytes(&location.path).ok()?.to_vec()),
            target: paths::path2bytes(&location.target).ok()?.to_vec(),
        })
    }

    /// Resolving a covered path inspects each directory and link that leads
    /// to it.
    fn is_ancestor(&self, path: &Path) -> bool {
        let real = Location::of(path).path;
        (self.unresolved.iter().chain(&self.toolchain)).any(|known| known.starts_with(path))
            || self
                .trees
                .iter()
                .chain(&self.search)
                .chain(&self.external)
                .chain([&self.package])
                .map(PathBuf::as_path)
                .chain(self.request.recipe.cache.immutable.roots())
                .any(|known| known.starts_with(&real))
    }
}

/// Return the relative path of a file that no link or parent component leads
/// to. Those can have another meaning in the next worktree.
fn direct_file<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    let relative = path.strip_prefix(root).ok()?;
    let literal = (relative.components()).all(|part| matches!(part, Component::Normal(_)));
    if !literal {
        return None;
    }
    let Location { path: real, kind } = Location::of(path);
    (kind == Kind::File && real == Location::of(root).path.join(relative)).then_some(relative)
}

/// Trimmed metadata names the sources of dependencies by paths that do not
/// exist. The compiler still tries to read them.
fn is_virtual(path: &Path) -> bool {
    [
        "/cargo/build-dir",
        "/cargo/deps",
        "/cargo/git",
        "/cargo/native-out",
        "/cargo/out",
        "/cargo/registry",
        "/rustc",
    ]
    .into_iter()
    .map(Path::new)
    .any(|root| !root.exists() && paths::normalize_path(path).starts_with(root))
}

/// A program without input or output often gets the null device. The compiler
/// opens the terminal to choose the width of its messages.
fn is_neutral_device(path: &Path) -> bool {
    ["/dev/null", "/dev/tty"]
        .iter()
        .any(|device| path == Path::new(device))
}

/// Observation is only available on platforms with this format.
pub(super) fn is_native_code(path: &Path) -> bool {
    use std::io::Read as _;

    let mut magic = [0; 4];
    path.is_file()
        && std::fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok_and(|()| &magic == b"\x7fELF")
}

/// Directories that hold the actual files of a linked library directory.
fn toolchain_storage(libraries: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(libraries)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path().canonicalize().ok()?.parent()?.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn direct_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a/b"), "").unwrap();
        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        std::os::unix::fs::symlink(&root, dir.path().join("alias")).unwrap();
        let file = |path: &str| direct_file(&root, &root.join(path)).map(Path::to_owned);
        assert_eq!(file("a/b"), Some("a/b".into()));
        for other in ["a", "a/missing", "a/../a/b", "link/b", "../root/a/b"] {
            assert_eq!(file(other), None, "{other}");
        }
        // The root itself can be reached through a link.
        let alias = dir.path().join("alias");
        assert_eq!(
            direct_file(&alias, &alias.join("a/b")),
            Some(Path::new("a/b"))
        );
    }

    #[test]
    fn virtual_sources() {
        assert!(is_virtual(Path::new(
            "/cargo/registry/1/a-1.0.0/src/lib.rs"
        )));
        assert!(is_virtual(Path::new(
            "/cargo/registry/1/a-1.0.0/src/../data/b"
        )));
        assert!(is_virtual(Path::new("/cargo/build-dir/debug/out/a.rs")));
        assert!(is_virtual(Path::new("/cargo/deps/a-1.0.0/src/lib.rs")));
        assert!(!is_virtual(Path::new("/cargo/registry/../other")));
        assert!(!is_virtual(Path::new("/other")));
    }
}
