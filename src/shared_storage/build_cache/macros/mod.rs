//! Decide whether a compilation that expanded procedural macros may be shared.
//!
//! A macro is a program that runs inside the compiler. It can read inputs that
//! neither the request nor dep-info mentions. Observe such a compilation and
//! keep its result local unless the request already covers everything it used.

mod observations;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use cargo_util::collections::HashSet;
use cargo_util::{Access, AccessRecorder, Observation, ProcessBuilder, Scope, paths};
use serde::{Deserialize, Serialize};

use super::searches::{self, Searches};
use super::{ContentHash, Recipe, Request, RootedPath};
use crate::shared_storage::analysis::MacroBinary;
use crate::workspace::PackageId;

/// The macro libraries that a compilation can load.
#[derive(Default)]
pub(super) struct Macros {
    packages: BTreeSet<PackageId>,
    // None keeps ambiguous paths visible to the usual checks but prevents
    // assigning a binary to the wrong package in the history.
    libraries: BTreeMap<PathBuf, Option<PackageId>>,
}

impl Macros {
    pub(super) fn names(&self) -> Vec<String> {
        self.packages
            .iter()
            .map(|id| format!("{}@{}", id.name(), id.version()))
            .collect()
    }

    pub(super) fn libraries(&self) -> impl Iterator<Item = &Path> {
        self.libraries.keys().map(PathBuf::as_path)
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.libraries.contains_key(path)
    }

    pub(super) fn package(&self, path: &Path) -> Option<PackageId> {
        self.libraries.get(path).copied().flatten()
    }

    pub(super) fn inventory(&self, inputs: &[(PackageId, ContentHash)]) -> Vec<MacroBinary> {
        // Each artifact path occurs once in the snapshot. An absent or
        // ambiguous owner means we cannot provide a complete inventory.
        if inputs.len() != self.libraries.len() {
            return Vec::new();
        }
        let mut binaries: Vec<_> = inputs
            .iter()
            .map(|(id, digest)| MacroBinary {
                package: format!("{}@{}", id.name(), id.version()),
                blake3: *digest,
            })
            .collect();
        binaries.sort_unstable();
        binaries.dedup();
        binaries
    }

    pub(super) fn insert(&mut self, package: PackageId, library: PathBuf) {
        self.packages.insert(package);
        self.libraries
            .entry(library)
            .and_modify(|owner| {
                if *owner != Some(package) {
                    *owner = None;
                }
            })
            .or_insert(Some(package));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.libraries.is_empty()
    }
}

/// Why a native build directory could not be shared. Keep script output
/// and paths out of both diagnostics and the build history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum NativeOutput {
    Destination,
    Location,
    Permissions,
    Temporary,
    Streams,
    Changed,
    Tree,
    Size,
}

/// An input or output that the request does not cover.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum UncoveredInput {
    File(PathBuf),
    Program(PathBuf),
    Socket,
    /// A change that another worktree would not see.
    Change(PathBuf),
    /// The script may have read an older version of an input.
    /// Only the local verbose diagnostic needs the path. Keep the report's
    /// unit variant so that unrelated paths share a single reason.
    InputChanged(#[serde(skip)] PathBuf),
    /// A search from the worktree up to the root directory, which can find
    /// something else for another location.
    Search(PathBuf),
    /// The output contains this directory, which is only valid locally.
    Location(PathBuf),
    NativeOutput(NativeOutput),
    /// Too many inputs to compare.
    Excessive,
    /// Observation completed, but reading the output failed.
    UnreadableOutput,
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
            Self::InputChanged(path) if path.as_os_str().is_empty() => {
                write!(f, "observed an input that may have changed during the run")
            }
            Self::InputChanged(path) => {
                write!(
                    f,
                    "observed an input that may have changed during the run: {path:?}"
                )
            }
            Self::Search(path) => {
                write!(f, "searched above the worktree for `{}`", path.display())
            }
            Self::Location(path) => write!(f, "wrote the location `{}`", path.display()),
            Self::NativeOutput(reason) => f.write_str(match reason {
                NativeOutput::Destination => {
                    "did not start with verified empty output and run directories"
                }
                NativeOutput::Location => {
                    "could not verify the location of its output and run directories"
                }
                NativeOutput::Permissions => "had incompatible output or run directory permissions",
                NativeOutput::Temporary => "could not use the fixed temporary directory",
                NativeOutput::Streams => "wrote stdout or stderr that cannot be replayed safely",
                NativeOutput::Changed => {
                    "ran with a changed or unverifiable program or output directory"
                }
                NativeOutput::Tree => {
                    "produced an unsupported native output tree (check permissions, links and size)"
                }
                NativeOutput::Size => "exceeded the native output manifest size limit",
            }),
            Self::Excessive => write!(f, "used too many files"),
            Self::UnreadableOutput => write!(f, "produced output that Cargo could not read"),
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

impl Withheld {
    pub(crate) fn retryable(&self) -> bool {
        matches!(
            self.input,
            UncoveredInput::InputChanged(_) | UncoveredInput::UnreadableOutput
        )
    }

    pub(crate) fn unobserved(&self) -> bool {
        matches!(self.input, UncoveredInput::Unobserved)
    }

    pub(crate) fn is_native_output(&self) -> bool {
        matches!(self.input, UncoveredInput::NativeOutput(_))
    }
}

impl fmt::Display for Withheld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Program::Macros(names) = &self.program
            && names.is_empty()
            && let UncoveredInput::File(path) = &self.input
        {
            return write!(
                f,
                "the remapped source prefix `{}` could not be verified as absent",
                path.display()
            );
        }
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
                | Access::Replace(path)
                | Access::CreateDirectory(path) => path,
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
                    Access::Modify(_) | Access::Replace(_) | Access::CreateDirectory(_) => {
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
                Access::Open(path) => opens_library(path, &known.libraries),
                _ => false,
            })
            .unwrap_or(accesses.len());
        let deps = &self.recipe.dependencies;
        let roots = DependencyRoots::new(deps.script_outputs().chain(deps.mutable_sources()));
        let mut accesses = accesses.into_iter();
        for access in accesses.by_ref().take(loaded) {
            if self
                .recipe
                .remap_probe(&access, &mut reviewed)
                .map_err(withheld)?
            {
                continue;
            }
            // Before a macro loads, only dependency_file can add evidence
            // for these compiler reads. It requires a literal prefix even
            // when the rest of the path follows links. Check remap probes
            // above first, since a missing prefix is itself an input.
            if let Access::Open(path) | Access::Inspect(path) = &access
                && !roots.contains(path)
            {
                continue;
            }
            if let Some(UncoveredInput::File(path)) = known.uncovered(access) {
                reviewed.files.extend(known.dependency_file(&path));
            }
        }
        let mut budget = 256 * 1024;
        let mut uncovered = macro_accesses(accesses.as_slice()).filter_map(|access| {
            // Check the literal spelling first. A symlink through
            // the remap prefix can resolve into an immutable tree.
            match self.recipe.remap_probe(access, &mut reviewed) {
                Ok(true) => return None,
                Ok(false) => {}
                Err(input) => return Some(input),
            }
            let Some(input) = known.uncovered(access.clone()) else {
                return known.observe(access, &mut reviewed, &mut budget).err();
            };
            if let UncoveredInput::File(path) = &input {
                if let Some(file) = known.dependency_file(path) {
                    if !matches!(access, Access::Open(_) | Access::Inspect(_)) {
                        return Some(input);
                    }
                    if let Err(reason) =
                        reviewed.observe(file.clone(), path.as_os_str().len(), &mut budget)
                    {
                        return Some(reason);
                    }
                    reviewed.files.insert(file);
                    return None;
                }
                if let Some(location) = known.immutable(access) {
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

/// Keep the first spelling of each access after a macro library opens.
/// Borrow the remaining events so even duplicates need no path copies.
fn macro_accesses(accesses: &[Access]) -> impl Iterator<Item = &Access> {
    let mut seen = HashSet::default();
    accesses.iter().filter(move |&access| {
        let follows = match access {
            // Link inputs and program searches have already been checked.
            // A delegated access never contributes to macro evidence.
            Access::Delegated(_) => return false,
            // Path equality ignores a trailing slash, but readlink and
            // lstat follow a directory link with that spelling.
            Access::Open(path) | Access::Inspect(path) | Access::List(path) => {
                let raw = path.as_os_str().as_encoded_bytes();
                raw.ends_with(b"/") || raw.ends_with(b"/.")
            }
            _ => false,
        };
        seen.insert((access, follows))
    })
}

/// Inputs of a compilation with macros that must be the same for its reuse.
#[derive(Default)]
pub(super) struct Reviewed {
    pub(super) paths: BTreeSet<RootedPath>,
    /// Files of dependencies, which can change.
    pub(super) files: BTreeSet<RootedPath>,
    pub(super) remap_probes: BTreeSet<PathBuf>,
    pub(super) immutable: BTreeSet<Immutable>,
}

impl Recipe {
    /// rustc looks for the remapped source when expanding format strings.
    /// The registry and Git mounts contain real sources at other names.
    /// Only the absence of the first remapped component covers these reads.
    fn remap_probe(
        &self,
        access: &Access,
        reviewed: &mut Reviewed,
    ) -> Result<bool, UncoveredInput> {
        let (Access::Open(path) | Access::Inspect(path)) = access else {
            return Ok(false);
        };
        if self.cache.virtual_paths.is_some()
            && let Some(root) = remap_prefix(path)
        {
            if !reviewed.remap_probes.contains(&root) {
                if !self.missing_remap_prefix(&root, None) {
                    return Err(UncoveredInput::File(path.clone()));
                }
                reviewed.remap_probes.insert(root);
            }
            return Ok(true);
        }
        // Physical builds also probe trimmed names. A present root might
        // be a real mount, so leave those accesses to ordinary review.
        if let Some(root) = remap_root(path) {
            if reviewed.remap_probes.contains(root) {
                return Ok(true);
            }
            if self.missing_remap_prefix(root, None) {
                reviewed.remap_probes.insert(root.to_owned());
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn missing_remap_prefix(
        &self,
        path: &Path,
        started: Option<filetime::FileTime>,
    ) -> bool {
        if !is_remap_prefix(path) {
            return false;
        }
        // A custom virtual root does not change rustc's remap target.
        // Check the literal path from the top down, rejecting links and
        // requiring the directory containing the missing name to be stable.
        let mut parent = Path::new("/");
        let ancestors: Vec<_> = path.ancestors().collect();
        for part in ancestors.into_iter().rev().skip(1) {
            match part.symlink_metadata() {
                Ok(meta) if meta.is_dir() => parent = part,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return started.is_none_or(|time| paths::mtime(parent).is_ok_and(|m| m < time));
                }
                _ => return false,
            }
        }
        false
    }
}

fn is_hash(name: &std::ffi::OsStr) -> bool {
    let hash = name.as_encoded_bytes();
    hash.len() == 16 && hash.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn is_remap_prefix(path: &Path) -> bool {
    remap_root(path).is_some_and(|root| root.as_os_str() == path.as_os_str())
        || remap_prefix(path).is_some_and(|prefix| prefix.as_os_str() == path.as_os_str())
}

pub(super) fn remap_prefix(path: &Path) -> Option<PathBuf> {
    // Preserve the kernel's component order. Even a subsequent ".."
    // cannot be followed if the hash component does not exist.
    let deps = Path::new("/cargo/deps");
    for root in [Path::new("/cargo/registry"), Path::new("/cargo/git"), deps] {
        if let Ok(tail) = path.strip_prefix(root)
            && let Some(Component::Normal(name)) = tail.components().next()
            && (root == deps || is_hash(name))
        {
            return Some(root.join(name));
        }
    }
    None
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

/// Only a final symlink can change the last ordinary component of an
/// existing Linux path. A missing suffix also keeps its literal name in
/// `Location::of`. Check each open independently, since the same spelling
/// can designate different files during compilation.
fn opens_library(path: &Path, libraries: &BTreeSet<PathBuf>) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(name) = path.file_name()
        && path
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_encoded_bytes())
        && !libraries.iter().any(|lib| lib.file_name() == Some(name))
    {
        match path.symlink_metadata() {
            Ok(meta) if !meta.is_symlink() => return false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            _ => {}
        }
    }
    libraries.contains(&Location::of(path).path)
}

/// Literal prefixes that can supply a dependency file before a macro loads.
/// Only membership matters here. Keep the original script order and nested
/// package roots in `dependency_file` when recording the actual input.
struct DependencyRoots<'a>(Vec<&'a Path>);

impl<'a> DependencyRoots<'a> {
    fn new(roots: impl Iterator<Item = &'a Path>) -> Self {
        let mut roots: Vec<_> = roots.collect();
        roots.sort_unstable();
        // Path components order a directory immediately before its subtree.
        // Discard nested prefixes so one predecessor lookup is sufficient.
        roots.dedup_by(|child, parent| child.starts_with(*parent));
        Self(roots)
    }

    fn contains(&self, path: &Path) -> bool {
        let end = self.0.partition_point(|root| *root <= path);
        self.0[..end]
            .last()
            .is_some_and(|root| path.starts_with(root))
    }
}

/// The declared package roots and their resolved names for this review.
/// Dependencies arrive in path order. Links can change that order or give
/// several declared roots the same location.
struct SourceRoots<'a> {
    roots: Vec<(&'a Path, PathBuf)>,
    disjoint: bool,
}

impl<'a> SourceRoots<'a> {
    fn new(roots: impl Iterator<Item = (&'a Path, PathBuf)>) -> Self {
        let roots: Vec<_> = roots.collect();
        let disjoint = roots.windows(2).all(|pair| {
            let (a, first) = &pair[0];
            let (b, second) = &pair[1];
            a < b && first < second && !second.starts_with(first)
        });
        Self { roots, disjoint }
    }

    /// In component order a directory and all its descendants are contiguous.
    /// For sorted disjoint roots only the immediate predecessor can contain
    /// this name. Keep the original order for aliases and nested packages.
    fn candidates(&self, real: &Path) -> &[(&'a Path, PathBuf)] {
        if !self.disjoint {
            return &self.roots;
        }
        let end = self
            .roots
            .partition_point(|(_, root)| root.as_path() <= real);
        &self.roots[end.saturating_sub(1)..end]
    }

    fn is_ancestor(&self, path: &Path) -> bool {
        if !self.disjoint {
            return self
                .roots
                .iter()
                .any(|(root, real)| root.starts_with(path) || real.starts_with(path));
        }
        let declared = self.roots.partition_point(|(root, _)| *root < path);
        let resolved = self
            .roots
            .partition_point(|(_, real)| real.as_path() < path);
        self.roots
            .get(declared)
            .is_some_and(|(root, _)| root.starts_with(path))
            || self
                .roots
                .get(resolved)
                .is_some_and(|(_, real)| real.starts_with(path))
    }
}

/// The part of the file system that a request covers. Paths are resolved
/// unless noted otherwise.
struct Known<'a> {
    request: &'a Request,
    /// The library directories of the toolchain, as given. Links in them can
    /// lead to other immutable locations.
    toolchain: Vec<PathBuf>,
    /// Declared spellings in component order, including unresolved links.
    unresolved: Vec<PathBuf>,
    package: PathBuf,
    cwd: PathBuf,
    excluded: Vec<PathBuf>,
    /// Trees that are immutable, private to this compilation or recorded in
    /// the request together with their file names.
    trees: Vec<(PathBuf, PathBuf)>,
    /// Cargo's private search view contains links to the selected artifacts.
    projection: Option<PathBuf>,
    /// Resolved registry and Git roots. The dependency identity pins
    /// contents within these trees but cannot pin links leading to them.
    sources: SourceRoots<'a>,
    /// Outputs of producers. The compiler searches the directories they are in.
    artifacts: BTreeSet<PathBuf>,
    search: BTreeSet<PathBuf>,
    libraries: BTreeSet<PathBuf>,
    /// Only the spelling recorded by dep-info is checked on restoration.
    external: BTreeSet<PathBuf>,
    /// Only these dep-info paths have ancestors above the compiler cwd.
    absolute: BTreeSet<PathBuf>,
}

impl<'a> Known<'a> {
    fn new(
        request: &'a Request,
        projection: Option<&Path>,
        recorded: &BTreeSet<RootedPath>,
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
        let sources = SourceRoots::new(
            recipe
                .dependencies
                .immutable_sources()
                .map(|dir| (dir, real(dir))),
        );
        let locations: Vec<_> = [recipe.output.as_path()]
            .into_iter()
            .chain(recipe.incremental.as_deref())
            .chain(projection)
            .chain(recipe.dependencies.generated_trees())
            .collect();
        let trees = (locations.iter().copied())
            .chain(toolchain.iter().map(PathBuf::as_path))
            .map(|dir| (dir.to_owned(), real(dir)))
            // A packaged toolchain can link each library into the sysroot.
            .chain(
                toolchain_storage(&recipe.target_libdir)
                    .into_iter()
                    .map(|p| (p.clone(), p)),
            )
            .collect();
        let mut external = BTreeSet::new();
        let mut absolute = BTreeSet::new();
        for file in recorded {
            if let Some(path) = recipe.recorded_path(file) {
                if matches!(file, RootedPath::Absolute(_)) {
                    absolute.insert(path.clone());
                }
                // The recorder expands a relative access from /proc/<pid>/cwd.
                // Resolve the working directory alone, keeping every link and
                // parent component of the reported name intact.
                if matches!(file, RootedPath::Cwd(_))
                    && let Ok(relative) = path.strip_prefix(&recipe.cwd)
                {
                    external.insert(real(&recipe.cwd).join(relative));
                }
                external.insert(path);
            }
        }
        if let Some(super::SourceLinks::Workspace { root, .. }) = &recipe.links
            && !request.sources.links.is_empty()
        {
            // workspace_file checked that all components below the
            // workspace are plain except the final link. Resolve only
            // the workspace so relative reads retain that exact name.
            let resolved = root.canonicalize().ok();
            // The source walk verifies the payload and the plain target.
            // Both exact names cover reads, without authorizing other links
            // that happen to resolve to the same file.
            for (link, payload) in &request.sources.links {
                let link = recipe.package.join(link);
                let target = paths::normalize_path(&link.parent().unwrap().join(payload));
                for name in [link, target] {
                    if let Some(resolved) = &resolved
                        && resolved != root
                        && let Ok(relative) = name.strip_prefix(root)
                    {
                        external.insert(resolved.join(relative));
                    }
                    external.insert(name);
                }
            }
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
        unresolved.sort_unstable();
        unresolved.dedup();
        Self {
            request,
            toolchain,
            unresolved,
            package: real(&recipe.package),
            cwd: real(&recipe.cwd),
            excluded: recipe
                .excluded
                .iter()
                .map(|path| real(path))
                .chain([real(&recipe.package).join(".git")])
                .collect(),
            trees,
            projection: projection.map(Path::to_owned),
            sources,
            search: artifacts
                .iter()
                .filter_map(|path| path.parent().map(Path::to_owned))
                .collect(),
            artifacts,
            libraries: recipe.dependencies.macros().libraries().map(real).collect(),
            absolute,
            external,
        }
    }

    fn uncovered(&self, access: Access) -> Option<UncoveredInput> {
        match access {
            Access::Open(path)
            | Access::List(path)
            | Access::Modify(path)
            | Access::Replace(path)
            | Access::CreateDirectory(path) => {
                (!self.covers(&path)).then_some(UncoveredInput::File(path))
            }
            // An ancestor inspection is covered without resolving the name.
            // Explicit macro observations are still recorded by review.
            Access::Inspect(path) => (!self.is_ancestor(&path) && !self.covers(&path))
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
        if is_neutral_device(path) {
            return true;
        }
        let Location { path: real, kind } = Location::of(path);
        if kind == Kind::Unknown {
            return false;
        }
        let literal = !path.components().any(|part| part == Component::ParentDir);
        // A second alias can retarget independently of the recorded name.
        if self.external.contains(path) {
            return true;
        }
        // A package with its own build script can appear in both lists.
        // Its canonical spelling still goes through the package snapshot.
        if !(path == real && real.starts_with(&self.package)) {
            let sources = self.sources.candidates(&real);
            if sources.iter().any(|(_, root)| real.starts_with(root)) {
                return sources.iter().any(|(root, resolved)| {
                    real.starts_with(resolved)
                        && source_path(root, resolved, path, &self.excluded).as_deref()
                            == Some(real.as_path())
                });
            }
        }
        if literal && self.toolchain.iter().any(|dir| path.starts_with(dir)) {
            return true;
        }
        let covered = |root: &Path, resolved: &Path, excluded: &[PathBuf]| {
            real.starts_with(resolved)
                && (path == real
                    || source_path(root, resolved, path, excluded).as_ref() == Some(&real)
                    || (root != resolved
                        && source_path(resolved, resolved, path, excluded).as_ref() == Some(&real)))
        };
        if self
            .trees
            .iter()
            .any(|(root, resolved)| covered(root, resolved, &[]))
        {
            return true;
        }
        let dependencies = &self.request.recipe.dependencies;
        if self.artifacts.contains(&real) {
            return path == real
                || dependencies.contains(path)
                || (literal
                    && self
                        .projection
                        .as_ref()
                        .is_some_and(|view| path.starts_with(view)));
        }
        let search = if kind == Kind::Missing {
            path.parent()
        } else {
            Some(path)
        };
        if search.is_some_and(|dir| {
            self.search.contains(dir) || dependencies.artifacts().any(|p| p.parent() == Some(dir))
        }) {
            return true;
        }
        // Only links below the declared package root are in the snapshot.
        // An outside alias can retarget between two unchanged files.
        if !covered(&self.request.recipe.package, &self.package, &self.excluded) {
            return false;
        }
        let Ok(relative) = real.strip_prefix(&self.package) else {
            return false;
        };
        if self.excluded.iter().any(|path| real.starts_with(path)) {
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
            | Access::CreateDirectory(_)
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
        use std::ops::Bound::{Included, Unbounded};

        self.sources.is_ancestor(path)
            || has_descendant(&self.unresolved, path)
            || self
                .toolchain
                .iter()
                .chain(self.trees.iter().map(|(_, tree)| tree))
                .chain([&self.package])
                .map(PathBuf::as_path)
                .chain(self.request.recipe.cache.immutable.roots())
                .any(|known| known.starts_with(path))
            || self
                .search
                .range::<Path, _>((Included(path), Unbounded))
                .next()
                .is_some_and(|known| known.starts_with(path))
    }
}

// A path and its descendants are contiguous in component order. As with
// the resolved search directories, only the first name >= path can matter.
fn has_descendant(sorted: &[PathBuf], path: &Path) -> bool {
    let first = sorted.partition_point(|known| known.as_path() < path);
    sorted
        .get(first)
        .is_some_and(|known| known.starts_with(path))
}

/// A source identity covers a path starting at the declared package root,
/// including an internally linked file or an include such as src/../data.
/// Resolve each link in order: checking just the final canonical path would
/// also accept a detour through a mutable directory outside the package.
fn source_path(root: &Path, resolved: &Path, path: &Path, excluded: &[PathBuf]) -> Option<PathBuf> {
    let mut tail = path.strip_prefix(root).ok()?.to_owned();
    let mut current = resolved.to_owned();
    // Linux follows at most 40 links in a single path lookup.
    'links: for _ in 0..=40 {
        let mut parts = tail.components();
        while let Some(part) = parts.next() {
            match part {
                Component::CurDir => continue,
                Component::ParentDir if current != resolved => {
                    current.pop();
                    continue;
                }
                // A Git revision does not pin the checkout's administrative
                // files, including links pointing back to tracked contents.
                Component::Normal(name) if name != ".git" => current.push(name),
                _ => return None,
            }
            // The package snapshot omits links inside output directories.
            if excluded.contains(&current) {
                return None;
            }
            match current.symlink_metadata() {
                Ok(meta) if meta.is_symlink() => {
                    let target = current.read_link().ok()?;
                    current.pop();
                    // An absolute link resets resolution to the filesystem
                    // root. Even a target inside this checkout can become
                    // external when the package moves to another cache.
                    if target.is_absolute() {
                        return None;
                    }
                    tail = target.join(parts.as_path());
                    continue 'links;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let rest = parts.as_path();
                    return rest
                        .components()
                        .all(|p| matches!(p, Component::Normal(_)))
                        .then(|| current.join(rest));
                }
                Err(_) => return None,
            }
        }
        return Some(current);
    }
    None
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

/// Literal compiler remap destinations that may be absent in either layout.
fn remap_root(path: &Path) -> Option<&'static Path> {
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
    .find(|root| path.starts_with(root))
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

    #[test]
    fn inventory_requires_unambiguous_owners_for_every_library() {
        let root = tempfile::tempdir().unwrap();
        let source = crate::workspace::SourceId::for_path(root.path()).unwrap();
        let package =
            |name: &'static str| PackageId::new(name.into(), semver::Version::new(1, 0, 0), source);
        let a = package("alpha");
        let b = package("beta");
        let mut macros = Macros::default();
        let first = Path::new("a.so");
        let last = Path::new("z.so");
        macros.insert(b, first.into());
        macros.insert(a, last.into());
        macros.insert(a, last.into());
        let digests = |macros: &Macros| {
            macros
                .libraries()
                .filter_map(|p| {
                    Some((
                        macros.package(p)?,
                        ContentHash::of_bytes(p.as_os_str().as_encoded_bytes()),
                    ))
                })
                .collect::<Vec<_>>()
        };
        let inputs = digests(&macros);
        assert!(macros.inventory(&inputs[..1]).is_empty());
        let rows = macros.inventory(&inputs);
        assert_eq!(rows[0].package, "alpha@1.0.0");
        assert_eq!(rows[0].blake3, ContentHash::of_bytes(b"z.so"));
        assert_eq!(rows[1].package, "beta@1.0.0");
        assert_eq!(rows[1].blake3, ContentHash::of_bytes(b"a.so"));
        macros.insert(a, first.into());
        macros.insert(b, first.into());
        assert!(macros.contains(first));
        assert_eq!(macros.libraries().count(), 2);
        assert!(macros.inventory(&digests(&macros)).is_empty());
    }

    #[test]
    fn macro_accesses_keep_first_spelling_and_direct_event_order() {
        let inspect = |path: &str| Access::Inspect(path.into());
        let events = [
            Access::Delegated(Box::new(inspect("dir/file"))),
            inspect("dir//file"),
            Access::Execute("first/tool".into()),
            inspect("dir/file"),
            Access::Delegated(Box::new(Access::Socket)),
            inspect("dir/file/"),
            inspect("dir/file/."),
            Access::Open("dir/file".into()),
            Access::Execute("second/tool".into()),
            Access::Socket,
        ];
        let mut actual = macro_accesses(&events);
        for index in [1, 2, 5, 7, 8, 9] {
            assert!(std::ptr::eq(actual.next().unwrap(), &events[index]));
        }
        assert!(actual.next().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn library_opens_match_resolved_paths() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let lib = root.join("real/macro.so");
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::write(&lib, b"").unwrap();
        std::fs::write(root.join("real/data"), b"").unwrap();
        std::fs::hard_link(&lib, root.join("hard")).unwrap();
        symlink("real", root.join("dir")).unwrap();
        symlink("dir/macro.so", root.join("alias")).unwrap();
        symlink("alias", root.join("chain")).unwrap();
        symlink("missing", root.join("broken")).unwrap();
        symlink("loop", root.join("loop")).unwrap();
        let libraries = BTreeSet::from([lib.canonicalize().unwrap()]);
        for name in [
            "real/macro.so",
            "dir/macro.so",
            "dir/../chain",
            "real/../alias",
            "real/data",
            "dir/data",
            "real/absent",
            "absent/macro.so",
            "alias",
            "alias/",
            "chain/.",
            "hard",
            "loop",
            "broken",
            "real/macro.so/child",
            "real/macro.so/.",
            "dir/..",
            "dir/",
        ] {
            let path = root.join(name);
            assert_eq!(
                opens_library(&path, &libraries),
                libraries.contains(&Location::of(&path).path),
                "{name}"
            );
        }
        let path = root.join("real/data");
        assert!(!opens_library(&path, &libraries));
        std::fs::remove_file(&path).unwrap();
        symlink("macro.so", &path).unwrap();
        assert!(opens_library(&path, &libraries));
    }

    #[test]
    fn ancestor_lookup_matches_component_prefixes() {
        let mut names = [
            "pkg/ab",
            "pkg/a/./nested",
            "pkg/a/nested/",
            "/out/lib",
            "pkg/link/../dir",
        ]
        .map(PathBuf::from)
        .to_vec();
        let ordered: BTreeSet<_> = names.iter().cloned().collect();
        names.sort_unstable();
        names.dedup();
        for name in [
            "",
            ".",
            "/",
            "/out",
            "/out/lib/",
            "pkg",
            "pkg/a",
            "pkg/a/n",
            "pkg/a/./nested",
            "pkg/a/nested/file",
            "pkg/ab",
            "pkg/link/..",
            "pkg/dir",
            "z",
        ] {
            let path = Path::new(name);
            let expected = ordered.iter().any(|known| known.starts_with(path));
            assert_eq!(has_descendant(&names, path), expected, "{name}");
            assert!(!has_descendant(&[], path));
        }
    }

    #[test]
    fn source_roots_match_linear_search_including_aliases() {
        for (names, disjoint) in [
            (vec![], true),
            (vec![("a", "pkg/a"), ("b", "pkg/ab"), ("c", "pkg/z")], true),
            (vec![("a", "pkg/a"), ("b", "pkg/a/sub")], false),
            (vec![("a", "pkg/a"), ("b", "pkg/a")], false),
            (vec![("a", "pkg/z"), ("b", "pkg/a")], false),
            (vec![("b", "pkg/a"), ("a", "pkg/z")], false),
        ] {
            let roots = SourceRoots::new(
                names
                    .into_iter()
                    .map(|(a, b)| (Path::new(a), PathBuf::from(b))),
            );
            assert_eq!(roots.disjoint, disjoint);
            for query in [
                "",
                "a",
                "b",
                "c",
                "missing",
                "pkg",
                "pkg/a",
                "pkg/a/sub",
                "pkg/a/sub/file",
                "pkg/a/./file",
                "pkg/a/../ab",
                "pkg/aa",
                "pkg/ab",
                "pkg/z/file",
            ] {
                let path = Path::new(query);
                let contains = |(_, real): &&(&Path, PathBuf)| path.starts_with(real);
                assert_eq!(
                    roots
                        .candidates(path)
                        .iter()
                        .filter(contains)
                        .collect::<Vec<_>>(),
                    roots.roots.iter().filter(contains).collect::<Vec<_>>(),
                    "{query}"
                );
                assert_eq!(
                    roots.is_ancestor(path),
                    roots
                        .roots
                        .iter()
                        .any(|(a, b)| a.starts_with(path) || b.starts_with(path)),
                    "{query}"
                );
            }
        }
    }

    #[test]
    fn dependency_roots_preserve_literal_prefixes() {
        let outputs = ["target/other", "target/out", "target/out/./", "dep/out"];
        let packages = ["dep/nested", "dep", "dep/another", "dependency", "pkg"];
        let roots = outputs.into_iter().chain(packages).map(Path::new);
        let index = DependencyRoots::new(roots.clone());
        for name in [
            "",
            "dep",
            "dep/another/src",
            "dep/lib.rs",
            "dep/z",
            "dep/../x",
            "dep2",
            "dependency",
            "pkg/./src",
            "target",
            "target/out/rules.rs",
            "target/other/../out",
            "target/output",
            "target/z",
        ] {
            let path = Path::new(name);
            assert_eq!(
                index.contains(path),
                roots.clone().any(|root| path.starts_with(root)),
                "{name}"
            );
        }
        assert!(!DependencyRoots::new(std::iter::empty()).contains(Path::new("dep")));
    }

    #[test]
    fn changed_input_reports_keep_the_path_local() {
        let input = UncoveredInput::InputChanged("private-input".into());
        assert!(input.to_string().contains("private-input"));
        let json = serde_json::to_string(&input).unwrap();
        assert_eq!(json, r#""input-changed""#);
        let recorded: UncoveredInput = serde_json::from_str(&json).unwrap();
        assert_eq!(recorded, UncoveredInput::InputChanged(PathBuf::new()));
    }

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

    #[cfg(unix)]
    #[test]
    fn pinned_sources_follow_internal_links_and_bounded_parents() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pkg");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("data/item"), "value").unwrap();
        let declared = dir.path().join("linked-home");
        symlink(&root, &declared).unwrap();
        symlink("../data", root.join("src/link")).unwrap();
        symlink("src/link", root.join("nested")).unwrap();
        symlink(root.join("data"), root.join("absolute")).unwrap();
        symlink("pkg/data", dir.path().join("outside")).unwrap();
        symlink("../outside", root.join("detour")).unwrap();
        symlink("loop", root.join("loop")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref").unwrap();
        symlink("../data", root.join(".git/alias")).unwrap();
        symlink(".git/alias", root.join("admin")).unwrap();
        let resolved = root.canonicalize().unwrap();
        let locate = |path: &Path| source_path(&declared, &resolved, path, &[]);
        for tail in ["src/../data/item", "src/link/item", "nested/item"] {
            assert_eq!(
                locate(&declared.join(tail)),
                Some(resolved.join("data/item")),
                "{tail}"
            );
        }
        for tail in [
            "../pkg/data/item",
            "detour/item",
            "absolute/item",
            "nested/../../pkg/data/item",
            "loop",
            "missing/../data/item",
            ".git/HEAD",
            ".git/alias/item",
            "admin/item",
        ] {
            assert_eq!(locate(&declared.join(tail)), None, "{tail}");
        }
        assert_eq!(locate(&dir.path().join("outside/item")), None);
        assert_eq!(
            source_path(
                &declared,
                &resolved,
                &declared.join("nested/item"),
                &[resolved.join("src")]
            ),
            None
        );
    }

    #[test]
    fn registry_remaps_are_one_fixed_width_hash_below_the_mount() {
        let base = Path::new("/cargo/registry");
        let prefix = base.join("0123456789abcdef");
        for tail in ["a/src/lib.rs", "a/src/../x.rs", "../other"] {
            assert_eq!(remap_prefix(&prefix.join(tail)), Some(prefix.clone()));
        }
        for path in [
            "src/index/a",
            "123",
            "0123456789abcdef0",
            "0123456789abcdeF",
            "0123456789abcdeg",
            "/cargo/other/0123456789abcdef",
        ] {
            assert_eq!(remap_prefix(&base.join(path)), None, "{path}");
        }
    }

    #[test]
    fn virtual_sources() {
        for root in [
            "/cargo/build-dir",
            "/cargo/deps",
            "/cargo/git",
            "/cargo/native-out",
            "/cargo/out",
            "/cargo/registry",
            "/rustc",
        ] {
            let root = Path::new(root);
            assert!(is_remap_prefix(root));
            let child = root.join("a/src/../data/b");
            assert_eq!(remap_root(&child), Some(root));
            assert!(!is_remap_prefix(&child));
        }
        assert_eq!(remap_root(Path::new("/cargo/outside")), None);
    }
}
