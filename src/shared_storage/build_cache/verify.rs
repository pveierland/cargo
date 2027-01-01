//! Compare restored macro expansions with a private rebuild.
//!
//! Observation cannot reveal every input of a macro. Check a private copy
//! with a reduced environment and the actual consumer compilation. Virtual
//! layouts can reproduce the original paths using separate writable mounts,
//! so they can run both checks privately.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cargo_util::{ProcessBuilder, paths};
use cargo_util_terminal::report::{Group, Level};
use serde::Deserialize;

use super::super::store::file_hash;
use super::environment::COMPILER_ENVIRONMENT;
use super::report::Measurement;
use super::stage::Staged;
use super::{ContentHash, Miss, Recipe, Recipient, Request, RootedPath};
use crate::workspace::PackageId;
use crate::{CargoResult, GlobalContext};

/// The restored results that `build-cache.verify` selects.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Selection {
    /// Results of compilations that can expand a procedural macro.
    Macros,
}

/// The relation between a restored result and its rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comparison {
    Equal,
    Different,
    /// The rebuild failed, or its outputs differ even for equal inputs.
    Unavailable,
}

/// The inherited variables of a rebuild.
#[derive(Clone, Copy, Debug)]
enum Environment {
    /// Those of this build.
    Actual,
    /// Only those that the restored result depends on.
    Reduced,
}

/// Verification during one build.
pub(super) struct Verification {
    selection: Selection,
    equal: AtomicUsize,
    unavailable: AtomicUsize,
    problems: Mutex<Vec<Problem>>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Problem {
    package: PackageId,
    macros: Vec<String>,
    reason: Reason,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Different { declared: bool },
    UncheckedDeclaration,
}

impl Verification {
    pub(super) fn new(gctx: &GlobalContext) -> CargoResult<Option<Self>> {
        let selection = gctx.get::<Option<Selection>>(["build-cache", "verify"])?;
        Ok(selection.map(|selection| Self {
            selection,
            equal: AtomicUsize::new(0),
            unavailable: AtomicUsize::new(0),
            problems: Mutex::default(),
        }))
    }

    fn record(
        &self,
        comparison: Comparison,
        declared: bool,
        package: PackageId,
        macros: impl FnOnce() -> Vec<String>,
    ) -> Option<Miss> {
        let (reason, miss) = match comparison {
            Comparison::Equal => {
                self.equal.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Comparison::Unavailable => {
                self.unavailable.fetch_add(1, Ordering::Relaxed);
                if !declared {
                    return Some(Miss::RebuildUnavailable);
                }
                (Reason::UncheckedDeclaration, Miss::RebuildUnavailable)
            }
            Comparison::Different => (Reason::Different { declared }, Miss::RebuildDiffers),
        };
        self.problems.lock().unwrap().push(Problem {
            package,
            macros: macros(),
            reason,
        });
        Some(miss)
    }

    pub(super) fn summarize(&self, gctx: &GlobalContext) -> CargoResult<()> {
        let equal = self.equal.load(Ordering::Relaxed);
        let unavailable = self.unavailable.load(Ordering::Relaxed);
        let problems = self.problems.lock().unwrap();
        let different = problems
            .iter()
            .filter(|p| matches!(p.reason, Reason::Different { .. }))
            .count();
        for Problem {
            package,
            macros,
            reason,
        } in problems.iter().collect::<BTreeSet<_>>()
        {
            if *reason == Reason::UncheckedDeclaration {
                let title = format!("could not verify a cached result of `{package}`");
                let report = Group::with_title(Level::WARNING.primary_title(title))
                    .element(Level::NOTE.message(format!(
                        "Cargo did not install the cached result. Macro dependencies include {}", macros.join(", ")
                    )))
                    .element(Level::HELP.message(
                        "review the declarations in `storage.build-cache-macro-contracts` before building without verification",
                    ));
                gctx.shell().print_report(&[report], false)?;
                continue;
            }
            let title = format!("a cached result of `{package}` differs from a rebuild");
            let note = if matches!(reason, Reason::Different { declared: true }) {
                "check the declared inputs and paths used by these macros"
            } else if gctx.virtual_paths.is_some() {
                "check the environment and inputs of these macros"
            } else {
                "the rebuild used another path and environment, which can affect these macros"
            };
            let mut report = Group::with_title(Level::WARNING.primary_title(title))
                .element(Level::NOTE.message(format!("{note}: {}", macros.join(", "))));
            if matches!(reason, Reason::Different { declared: true }) {
                report = report.element(Level::HELP.message(
                    "remove the affected declarations from `storage.build-cache-macro-contracts` and check the result again",
                ));
            }
            let report = report.element(Level::HELP.message(
                "set `share = false` for the macro in \
                     `[workspace.build-cache.package.<name>]` or list it in \
                     `storage.build-cache-local-packages` in your Cargo home",
            ));
            gctx.shell().print_report(&[report], false)?;
        }
        if equal + unavailable + different == 0 {
            let title = "`build-cache.verify` had no restored macro expansions to compare";
            let report = Group::with_title(Level::WARNING.primary_title(title)).element(
                Level::HELP.message("select an empty `--target-dir` to restore the results again"),
            );
            return gctx.shell().print_report(&[report], false);
        }
        gctx.shell().status(
            "Verified",
            format!(
                "restored macro expansions: {equal} equal, {different} different, \
                 {unavailable} not comparable",
            ),
        )
    }
}

/// Keep the consumer's result private throughout verification.
pub(crate) struct PrivateRebuild {
    pub(crate) reason: Miss,
    pub(crate) check: Option<Box<ConsumerCheck>>,
}

/// Retain only the comparison evidence, not the request or its storage locks.
pub(crate) struct ConsumerCheck {
    verification: Arc<Verification>,
    declared: bool,
    package: PackageId,
    macros: Vec<String>,
    evidence: Evidence,
}

impl ConsumerCheck {
    pub(crate) fn finish(self, output: &Path, success: bool, report: Option<&Measurement>) {
        let comparison = if success {
            self.evidence.compare(output).unwrap_or_else(|error| {
                tracing::debug!(%error, "could not compare the consumer compilation");
                Comparison::Unavailable
            })
        } else {
            Comparison::Unavailable
        };
        if let Some(reason) =
            self.verification
                .record(comparison, self.declared, self.package, || self.macros)
            && let Some(report) = report
        {
            report.verification_failed(reason);
        }
    }
}

impl Request {
    /// Decide whether to install a staged result or run the consumer privately.
    pub(crate) fn verify(
        &self,
        cmd: &ProcessBuilder,
        package: PackageId,
        restored: &Staged<'_>,
    ) -> Option<PrivateRebuild> {
        let verification = self.recipe.cache.verification.as_ref()?;
        match verification.selection {
            Selection::Macros if self.recipe.dependencies.macros().is_empty() => {
                return None;
            }
            Selection::Macros => {}
        }
        let declared = self.recipe.independent_of_build_dir()
            || (self.recipe.relocated_workspace && self.recipe.macro_contract.is_some());
        let macros = || self.recipe.dependencies.macros().names();
        let mut comparison = Comparison::Unavailable;
        if let Some(evidence) = Evidence::select(&self.recipe, restored.dir.path()) {
            // Two temporary paths can both miss a dependency on this exact
            // consumer, even if only the --out-dir argument changed.
            let check_consumer = self.recipe.cache.virtual_paths.is_none();
            let environments: &[_] = if check_consumer {
                &[Environment::Reduced]
            } else {
                &[Environment::Actual, Environment::Reduced]
            };
            for &environment in environments {
                comparison = self
                    .rebuild(cmd, restored, environment, &evidence)
                    .unwrap_or_else(|error| {
                        tracing::debug!(%error, ?environment, "could not rebuild a restored result");
                        Comparison::Unavailable
                    });
                if comparison != Comparison::Equal {
                    break;
                }
            }
            if check_consumer && comparison == Comparison::Equal {
                return Some(PrivateRebuild {
                    reason: Miss::VerifyConsumer,
                    check: Some(Box::new(ConsumerCheck {
                        verification: verification.clone(),
                        declared,
                        package,
                        macros: macros(),
                        evidence,
                    })),
                });
            }
        }
        tracing::debug!(?comparison, key = %self.recipe.key, "build cache verified");
        let reason = verification.record(comparison, declared, package, macros)?;
        Some(PrivateRebuild {
            reason,
            check: None,
        })
    }

    fn rebuild(
        &self,
        original: &ProcessBuilder,
        restored: &Staged<'_>,
        environment: Environment,
        evidence: &Evidence,
    ) -> CargoResult<Comparison> {
        let recipe = &self.recipe;
        // A declaration covers the macro, not rustc's env! or option_env!.
        // Exercise the claim only if the consumer did not record the value.
        let mut roots = BTreeMap::new();
        if recipe.relocated_workspace && recipe.macro_contract.is_some() {
            for name in &recipe.cache.macro_environment {
                if !restored.environment.contains(name)
                    && let Some(value) = original.get_env(name)
                    && let Some(suffix) = recipe.approved_workspace_env(name, &value)
                {
                    roots.insert(name, std::str::from_utf8(suffix)?.to_owned());
                }
            }
        }
        let exact_inputs = || {
            recipe
                .cache
                .environment
                .tracked()
                .iter()
                .chain(&recipe.cache.macro_environment)
                .filter(|name| !roots.contains_key(*name))
        };
        let mut builder = tempfile::Builder::new();
        builder.prefix("cargo-build-cache-verify");
        let projection = self.project(original)?;
        let mut cmd = projection
            .as_ref()
            .map_or(original, |view| &view.command)
            .clone();
        let dir;
        let output = if let Some(layout) = &recipe.cache.virtual_paths {
            dir = builder.tempdir_in(recipe.scratch_parent())?;
            tracing::trace!(path = %dir.path().display(), "staging virtual verification");
            if matches!(environment, Environment::Reduced) {
                self.reduce_environment(&mut cmd, None, restored)?;
            }
            virtual_rebuild(&mut cmd, recipe, layout, dir.path())?
        } else {
            dir = builder.tempdir()?;
            let copy = Copy::new(recipe, dir.path())?;
            if restored.local_registry {
                // Both the lexical and resolved package paths are part of
                // this key. A macro may embed its cwd or Span::local_file().
                // Use the same registry inputs with private compiler outputs.
                paths::create_dir_all(&copy.cwd)?;
            } else {
                // The verifier must use the private source tree. Neither
                // handing out an original path nor changing an exact input
                // is a valid comparison. This includes inherited values.
                for name in exact_inputs() {
                    if let Some(value) = original.get_env(name)
                        && copy.path(recipe, Path::new(&value)).is_some()
                    {
                        return Ok(Comparison::Unavailable);
                    }
                }
                self.prepare_sources(&copy, restored)?;
            }
            copy.relocate(&mut cmd, recipe, restored.local_registry)?;
            if !roots.is_empty() {
                // The invoking workspace may be unrelated to the package
                // being rebuilt, even with a pinned registry source.
                let workspace = if recipe.workspace == recipe.cwd {
                    copy.cwd.clone()
                } else {
                    let root = dir.path().join("invocation");
                    paths::create_dir_all(&root)?;
                    root
                };
                for (&name, suffix) in &roots {
                    // Joining a path would discard the trailing / or /.
                    let mut value = workspace.as_os_str().to_owned();
                    value.push(suffix);
                    cmd.env(name, value);
                }
            }
            debug_assert!(matches!(environment, Environment::Reduced));
            self.reduce_environment(&mut cmd, Some(&copy), restored)?;
            copy.output
        };
        // Never relax isolation to reproduce a caller input. For example,
        // a physical verifier needs a private TMPDIR. If that changes a
        // declared input, the two results cannot meaningfully be compared.
        for name in exact_inputs() {
            if original.get_env(name) != cmd.get_env(name) {
                return Ok(Comparison::Unavailable);
            }
        }
        cmd.exec_with_output()?;

        evidence.compare(&output)
    }

    fn prepare_sources(&self, copy: &Copy, restored: &Staged<'_>) -> CargoResult<()> {
        let recipe = &self.recipe;
        self.copy_package(copy)?;
        // The compiler reads the source of some macros of a dependency. An
        // incremental compilation can skip this, so don't rely on the files
        // recorded with the result.
        for source in recipe.dependencies.mutable_sources() {
            if let Some(destination) = copy.path(recipe, source) {
                self.link_dependency(source, &destination)?;
            }
        }
        // An absolute path leads to the same file.
        for input in &restored.external {
            let RootedPath::Cwd(relative) = &input.path else {
                continue;
            };
            let relative = paths::bytes2path(relative)?;
            self.stage_external(copy, &relative)?;
        }
        Ok(())
    }

    /// Walk the paths that rustc will follow, including parents after
    /// links. A dependency can already point to the real workspace.
    /// Never write through such a link. At the first missing component
    /// make the corresponding source available as for a dependency.
    fn stage_external(&self, copy: &Copy, relative: &Path) -> CargoResult<()> {
        let root = copy.cwd.canonicalize()?;
        let mut destination = root.clone();
        let mut source = self.recipe.cwd.clone();
        for component in relative.components() {
            match component {
                Component::Normal(_) => {}
                Component::CurDir => continue,
                Component::ParentDir if destination != root => {}
                _ => return Ok(()),
            }
            destination.push(component);
            source.push(component);
            match destination.symlink_metadata() {
                Ok(_) => {
                    destination = destination.canonicalize()?;
                    if !destination.starts_with(&root) {
                        return Ok(());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let source = source.canonicalize()?;
                    if source == self.recipe.package.canonicalize()? {
                        // A workspace alias can point back at the package.
                        return paths::link_or_copy(&copy.package, &destination);
                    }
                    return self.link_dependency(&source, &destination);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Recreate exactly the files that the request covers.
    fn copy_package(&self, copy: &Copy) -> CargoResult<()> {
        let destination = &copy.package;
        paths::create_dir_all(destination)?;
        let workspace = matches!(
            self.recipe.links,
            Some(super::SourceLinks::Workspace { .. })
        );
        for file in self.sources.files.keys() {
            let copy = destination.join(file);
            paths::create_dir_all(copy.parent().unwrap())?;
            if !workspace || !self.sources.links.contains_key(file) {
                paths::copy(self.recipe.package.join(file), copy)?;
            }
        }
        #[cfg(unix)]
        {
            if workspace {
                // Stage private files before creating any links. Unlike a
                // dependency, a link target must never share writable bytes
                // with the original workspace, even outside the package.
                let mut staged = BTreeSet::new();
                for (link, target) in &self.sources.links {
                    let path = paths::normalize_path(
                        &destination.join(link).parent().unwrap().join(target),
                    );
                    anyhow::ensure!(
                        path.starts_with(&copy.cwd),
                        "workspace link leaves verification copy"
                    );
                    if !path.starts_with(destination) && staged.insert(path.clone()) {
                        paths::create_dir_all(path.parent().unwrap())?;
                        paths::copy(self.recipe.package.join(link), &path)?;
                    }
                }
                for (link, target) in &self.sources.links {
                    std::os::unix::fs::symlink(target, destination.join(link))?;
                }
            }
            for alias in self.sources.directory_links.values() {
                for dir in &alias.directories {
                    paths::create_dir_all(destination.join(dir))?;
                }
            }
            for (link, alias) in &self.sources.directory_links {
                std::os::unix::fs::symlink(&alias.target, destination.join(link))?;
            }
        }
        Ok(())
    }

    /// Make the files of a dependency available next to the copy.
    fn link_dependency(&self, source: &Path, destination: &Path) -> CargoResult<()> {
        if source == self.recipe.package || source.starts_with(&self.recipe.build) {
            return Ok(());
        }
        // An already staged link can be dangling. Following it would
        // mistake it for a missing entry, and a cross-device copy would
        // then try to read a non-existent target.
        let entry = match destination.symlink_metadata() {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                paths::create_dir_all(destination.parent().unwrap())?;
                #[cfg(unix)]
                if source.symlink_metadata()?.is_symlink() {
                    if !source.exists() {
                        std::os::unix::fs::symlink(source.read_link()?, destination)?;
                        return Ok(());
                    }
                    if source.is_file() {
                        // A relative symlink may lead outside this merged
                        // dependency, to a file we did not need to stage.
                        return paths::link_or_copy(source.canonicalize()?, destination);
                    }
                }
                return paths::link_or_copy(source, destination);
            }
            Err(error) => return Err(error.into()),
        };
        // One package can contain another.
        if entry.is_dir() {
            for entry in std::fs::read_dir(source)? {
                let entry = entry?;
                self.link_dependency(&entry.path(), &destination.join(entry.file_name()))?;
            }
        }
        Ok(())
    }

    /// Remove inherited variables that the restored result does not depend on,
    /// because another worktree can have different values for them.
    fn reduce_environment(
        &self,
        cmd: &mut ProcessBuilder,
        copy: Option<&Copy>,
        restored: &Staged<'_>,
    ) -> CargoResult<()> {
        cmd.env(
            "CARGO_BUILD_CACHE_VERIFICATION",
            copy.map_or(&self.recipe.cwd, |copy| &copy.cwd),
        );
        // Even a linked program whose key covers the linker environment
        // needs private temporary files. The caller checks exact inputs.
        if let Some(copy) = copy {
            cmd.env("TMPDIR", &copy.temporary);
        }
        if self.recipe.product.is_linked() {
            // The host link identity covers the variables of the linker.
            return Ok(());
        }
        // The compiler or a dynamic library can need these to start.
        const KEPT: [&str; 4] = ["HOME", "PATH", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"];
        let compared = (self.recipe.compared_environment(cmd))
            .ok_or_else(|| anyhow::anyhow!("macro libraries changed"))?;
        let environment = &self.recipe.cache.environment;
        let inherited = environment.variables(Recipient::Compiler);
        for name in inherited.keys_str() {
            if KEPT.contains(&name)
                || (copy.is_none() && name == "__CARGO_VIRTUAL_ROOT")
                || COMPILER_ENVIRONMENT.contains(&name)
                || name == paths::dylib_path_envvar()
                || cmd.get_envs().contains_key(name)
                || restored.environment.contains(name)
                || environment.tracks(name)
            {
                continue;
            }
            if !compared.contains(OsStr::new(name)) {
                cmd.env_remove(name);
            } else if let Some(copy) = copy
                && let Some(value) = inherited.get_env_os(name)
                && !(restored.local_registry && Path::new(value).starts_with(&self.recipe.package))
                && let Some(value) = copy.path(&self.recipe, Path::new(value))
            {
                cmd.env(name, value);
            }
        }
        Ok(())
    }
}

/// Keep all input mounts, including sibling sources and the projected
/// dependency symlinks. Overlay only this compiler's write destinations.
/// A failed namespace setup leaves verification unavailable.
fn virtual_rebuild(
    cmd: &mut ProcessBuilder,
    recipe: &Recipe,
    layout: &crate::context::VirtualPaths,
    dir: &Path,
) -> CargoResult<PathBuf> {
    anyhow::ensure!(
        layout.mapped_source(&recipe.cwd)
            && layout.mapped_source(&recipe.package)
            && recipe.output.starts_with(layout.build())
            && recipe.output.is_dir()
            && cmd.get_env("TMPDIR").as_deref() == Some(layout.temporary().as_os_str()),
        "cannot isolate verifier in this layout"
    );
    let compiler = cmd.build_command();
    let bwrap = paths::resolve_executable(Path::new(option_env!("CFG_BWRAP").unwrap_or("bwrap")))?;
    let output = dir.join("output");
    let temporary = dir.join("temporary");
    paths::create_dir_all(&output)?;
    paths::create_dir_all(&temporary)?;
    cmd.args_replace(&[
        "--unshare-user",
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--dev-bind",
        "/dev",
        "/dev",
    ])
    .program(bwrap)
    .retry_with_argfile(false)
    .arg("--bind")
    .arg(&output)
    .arg(&recipe.output)
    .arg("--bind")
    .arg(&temporary)
    .arg(layout.temporary());
    if let Some(incremental) = &recipe.incremental {
        // A leaf's private session directory may not exist until rustc
        // creates it. In that case hide its existing parent.
        let target = if incremental.is_dir() {
            incremental.as_path()
        } else {
            incremental.parent().unwrap()
        };
        anyhow::ensure!(
            target.starts_with(layout.build()) && target != layout.build() && target.is_dir(),
            "cannot isolate incremental directory"
        );
        let private = dir.join("incremental");
        paths::create_dir_all(&private)?;
        cmd.arg("--bind").arg(private).arg(target);
    }
    cmd.arg("--chdir")
        .arg(&recipe.cwd)
        .arg("--")
        .arg(compiler.get_program())
        .args(&compiler.get_args().collect::<Vec<_>>());
    Ok(output)
}

/// Files that show whether two compilations expanded to the same code.
struct Evidence {
    files: Vec<(PathBuf, ContentHash)>,
}

impl Evidence {
    fn select(recipe: &Recipe, staged: &Path) -> Option<Self> {
        // Metadata contains a hash of all code of the crate. It does not
        // depend on the partitioning of an incremental compilation.
        let metadata = |name: &PathBuf| name.extension() == Some(OsStr::new("rmeta"));
        let has_metadata = recipe.outputs.iter().any(metadata);
        if !has_metadata && recipe.incremental.is_some() {
            return None;
        }
        let mut files = Vec::new();
        for name in &recipe.outputs {
            if !has_metadata || metadata(name) {
                files.push((name.clone(), file_hash(&staged.join(name)).ok()?));
            }
        }
        (!files.is_empty()).then_some(Self { files })
    }

    fn compare(&self, output: &Path) -> CargoResult<Comparison> {
        for (name, expected) in &self.files {
            if file_hash(&output.join(name))? != *expected {
                return Ok(Comparison::Different);
            }
        }
        Ok(Comparison::Equal)
    }
}

/// The directories of a rebuild.
struct Copy {
    cwd: PathBuf,
    package: PathBuf,
    output: PathBuf,
    incremental: PathBuf,
    temporary: PathBuf,
}

impl Copy {
    fn new(recipe: &Recipe, dir: &Path) -> CargoResult<Self> {
        let cwd = dir.join("workspace");
        let copy = Self {
            package: paths::normalize_path(&cwd.join(recipe.package.strip_prefix(&recipe.cwd)?)),
            output: dir.join("output"),
            incremental: dir.join("incremental"),
            temporary: dir.join("temporary"),
            cwd,
        };
        paths::create_dir_all(&copy.output)?;
        paths::create_dir_all(&copy.temporary)?;
        Ok(copy)
    }

    /// Return the copy of a path in the package or the working directory.
    fn path(&self, recipe: &Recipe, path: &Path) -> Option<PathBuf> {
        // The build directory is often inside the workspace.
        if path.starts_with(&recipe.build) {
            return None;
        }
        [(&recipe.package, &self.package), (&recipe.cwd, &self.cwd)]
            .into_iter()
            .find_map(|(from, to)| {
                Some(paths::normalize_path(
                    &to.join(path.strip_prefix(from).ok()?),
                ))
            })
    }

    /// Point a command at the copy. This follows the positions of paths that
    /// a request accepts.
    fn relocate(
        &self,
        cmd: &mut ProcessBuilder,
        recipe: &Recipe,
        local_registry: bool,
    ) -> CargoResult<()> {
        let mut args: Vec<OsString> = Vec::new();
        let mut relocated = Vec::new();
        let mut originals = cmd.get_args();
        while let Some(arg) = originals.next() {
            let value = arg.to_str().unwrap_or_default();
            if value == "--out-dir" {
                originals.next();
                args.extend([arg.clone(), self.output.clone().into()]);
            } else if value.starts_with("incremental=") {
                let mut arg = OsString::from("incremental=");
                arg.push(&self.incremental);
                args.push(arg);
            } else if local_registry {
                args.push(arg.clone());
            } else if let Some(rule) = value.strip_prefix("--remap-path-prefix=")
                && let Some((from, to)) = rule.rsplit_once('=')
            {
                // The rule still applies to the sources of dependencies, whose
                // macros can expand in the package.
                args.push(arg.clone());
                let from = Path::new(from);
                if let Some(from) = self.path(recipe, from) {
                    relocated.push(remap(&from, Path::new(to)));
                } else if let Ok(suffix) = recipe.package.strip_prefix(from) {
                    // Such as the directory with all packages of a registry.
                    relocated.push(remap(&self.package, &Path::new(to).join(suffix)));
                }
            } else if Path::new(arg) == recipe.source
                && let Some(source) = self.path(recipe, &recipe.source)
            {
                args.push(source.into());
            } else {
                args.push(arg.clone());
            }
        }
        drop(originals);
        // The last matching rule applies.
        args.append(&mut relocated);
        if recipe.unpacked {
            let mapped =
                Path::new("/cargo/build-dir").join(recipe.output.strip_prefix(&recipe.build)?);
            args.push(remap(&self.output, &mapped));
        }
        cmd.args_replace(&args);
        if local_registry {
            return Ok(());
        }
        let environment: BTreeMap<_, _> = cmd
            .get_envs()
            .iter()
            .filter_map(|(name, value)| {
                let copy = self.path(recipe, Path::new(value.as_ref()?))?;
                Some((name.clone(), copy))
            })
            .collect();
        cmd.cwd(&self.cwd);
        for (name, value) in environment {
            cmd.env(&name, value);
        }
        Ok(())
    }
}

/// Return the argument that makes rustc record `to` in place of `from`.
fn remap(from: &Path, to: &Path) -> OsString {
    let mut arg = OsString::from("--remap-path-prefix=");
    arg.push(from);
    arg.push("=");
    arg.push(to);
    arg
}
