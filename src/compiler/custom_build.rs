//! How to execute a build script and parse its output.
//!
//! ## Preparing a build script run
//!
//! A [build script] is an optional Rust script Cargo will run before building
//! your package. As of this writing, two kinds of special [`Unit`]s will be
//! constructed when there is a build script in a package.
//!
//! * Build script compilation --- This unit is generally the same as units
//!   that would compile other Cargo targets. It will recursively creates units
//!   of its dependencies. One biggest difference is that the [`Unit`] of
//!   compiling a build script is flagged as [`TargetKind::CustomBuild`].
//! * Build script execution --- During the construction of the [`UnitGraph`],
//!   Cargo inserts a [`Unit`] with [`CompileMode::RunCustomBuild`]. This unit
//!   depends on the unit of compiling the associated build script, to ensure
//!   the executable is available before running. The [`Work`] of running the
//!   build script is prepared in the function [`prepare`].
//!
//! ## Running a build script
//!
//! When running a build script, Cargo is aware of the progress and the result
//! of a build script. Standard output is the chosen interprocess communication
//! between Cargo and build script processes. A set of strings is defined for
//! that purpose. These strings, a.k.a. instructions, are interpreted by
//! [`BuildOutput::parse`] and stored in [`BuildRunner::build_script_outputs`].
//! The entire execution work is constructed by [`build_work`].
//!
//! [build script]: https://doc.rust-lang.org/nightly/cargo/reference/build-scripts.html
//! [`TargetKind::CustomBuild`]: crate::workspace::manifest::TargetKind::CustomBuild
//! [`UnitGraph`]: super::unit_graph::UnitGraph
//! [`CompileMode::RunCustomBuild`]: crate::compiler::CompileMode::RunCustomBuild
//! [instructions]: https://doc.rust-lang.org/cargo/reference/build-scripts.html#outputs-of-the-build-script

use std::collections::BTreeSet;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::str;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, bail};
use cargo_platform::Cfg;
use cargo_util::collections::HashMap;
use cargo_util::collections::HashSet;
use cargo_util::paths;
use cargo_util_schemas::manifest::RustVersion;
use cargo_util_terminal::Verbosity;

use super::{BuildRunner, Job, Unit, Work, fingerprint, get_dynamic_search_path};
use crate::compiler::CompileMode;
use crate::compiler::artifact;
use crate::compiler::build_environment::Recipient;
use crate::compiler::build_runner::UnitHash;
use crate::compiler::fingerprint::{BuildWork, PreparedUnit, UnitPreparation};
use crate::compiler::inspection::UnitRead;
use crate::compiler::job_queue::JobState;
use crate::shared_storage::folders::Folders;
use crate::util::errors::CargoResult;
use crate::util::internal;
use crate::util::machine_message::{self, Message};
use crate::workspace::{PackageId, Target, profiles::ProfileRoot};

/// A build script instruction that tells Cargo to display an error after the
/// build script has finished running. Read [the doc] for more.
///
/// [the doc]: https://doc.rust-lang.org/nightly/cargo/reference/build-scripts.html#cargo-error
const CARGO_ERROR_SYNTAX: &str = "cargo::error=";
/// Deprecated: A build script instruction that tells Cargo to display a warning after the
/// build script has finished running. Read [the doc] for more.
///
/// [the doc]: https://doc.rust-lang.org/nightly/cargo/reference/build-scripts.html#cargo-warning
const OLD_CARGO_WARNING_SYNTAX: &str = "cargo:warning=";
/// A build script instruction that tells Cargo to display a warning after the
/// build script has finished running. Read [the doc] for more.
///
/// [the doc]: https://doc.rust-lang.org/nightly/cargo/reference/build-scripts.html#cargo-warning
const NEW_CARGO_WARNING_SYNTAX: &str = "cargo::warning=";

#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

pub type LogMessage = (Severity, String);

/// Represents a path added to the library search path.
///
/// We need to keep track of requests to add search paths within the cargo build directory
/// separately from paths outside of Cargo. The reason is that we want to give precedence to linking
/// against libraries within the Cargo build directory even if a similar library exists in the
/// system (e.g. crate A adds `/usr/lib` to the search path and then a later build of crate B adds
/// `target/debug/...` to satisfy its request to link against the library B that it built, but B is
/// also found in `/usr/lib`).
///
/// There's some nuance here because we want to preserve relative order of paths of the same type.
/// For example, if the build process would in declaration order emit the following linker line:
/// ```bash
/// -L/usr/lib -Ltarget/debug/build/crate1/libs -L/lib -Ltarget/debug/build/crate2/libs)
/// ```
///
/// we want the linker to actually receive:
/// ```bash
/// -Ltarget/debug/build/crate1/libs -Ltarget/debug/build/crate2/libs) -L/usr/lib -L/lib
/// ```
///
/// so that the library search paths within the crate artifacts directory come first but retain
/// relative ordering while the system library paths come after while still retaining relative
/// ordering among them; ordering is the order they are emitted within the build process,
/// not lexicographic order.
///
/// WARNING: Even though this type implements PartialOrd + Ord, this is a lexicographic ordering.
/// The linker line will require an explicit sorting algorithm. PartialOrd + Ord is derived because
/// BuildOutput requires it but that ordering is different from the one for the linker search path,
/// at least today. It may be worth reconsidering & perhaps it's ok if BuildOutput doesn't have
/// a lexicographic ordering for the library_paths? I'm not sure the consequence of that.
#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum LibraryPath {
    /// The path is pointing within the output folder of the crate and takes priority over
    /// external paths when passed to the linker.
    CargoArtifact(PathBuf),
    /// The path is pointing outside of the crate's build location. The linker will always
    /// receive such paths after `CargoArtifact`.
    External(PathBuf),
}

impl LibraryPath {
    fn new(p: PathBuf, script_out_dir: &Path) -> Self {
        let search_path = get_dynamic_search_path(&p);
        if search_path.starts_with(script_out_dir) {
            Self::CargoArtifact(p)
        } else {
            Self::External(p)
        }
    }

    pub fn into_path_buf(self) -> PathBuf {
        match self {
            LibraryPath::CargoArtifact(p) | LibraryPath::External(p) => p,
        }
    }
}

impl AsRef<PathBuf> for LibraryPath {
    fn as_ref(&self) -> &PathBuf {
        match self {
            LibraryPath::CargoArtifact(p) | LibraryPath::External(p) => p,
        }
    }
}

/// Contains the parsed output of a custom build script.
#[derive(Clone, Debug, Hash, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct BuildOutput {
    /// Paths to pass to rustc with the `-L` flag.
    pub library_paths: Vec<LibraryPath>,
    /// Names and link kinds of libraries, suitable for the `-l` flag.
    pub library_links: Vec<String>,
    /// Linker arguments suitable to be passed to `-C link-arg=<args>`
    pub linker_args: Vec<(LinkArgTarget, String)>,
    /// Various `--cfg` flags to pass to the compiler.
    pub cfgs: Vec<String>,
    /// Various `--check-cfg` flags to pass to the compiler.
    pub check_cfgs: Vec<String>,
    /// Additional environment variables to run the compiler with.
    pub env: Vec<(String, String)>,
    /// Metadata to pass to the immediate dependencies.
    pub metadata: Vec<(String, String)>,
    /// Paths to trigger a rerun of this build script.
    /// May be absolute or relative paths (relative to package root).
    pub rerun_if_changed: Vec<PathBuf>,
    /// Environment variables which, when changed, will cause a rebuild.
    pub rerun_if_env_changed: Vec<String>,
    /// Errors and warnings generated by this build.
    ///
    /// These are only displayed if this is a "local" package, `-vv` is used, or
    /// there is a build error for any target in this package. Note that any log
    /// message of severity `Error` will by itself cause a build error, and will
    /// cause all log messages to be displayed.
    pub log_messages: Vec<LogMessage>,
    /// The permanent folder with the generated files, if the result is shared
    /// between build directories. Otherwise, they are in the build directory.
    pub shared_out_dir: Option<PathBuf>,
}

/// Map of packages to build script output.
///
/// This initially starts out as empty. Overridden build scripts get
/// inserted during `build_map`. The rest of the entries are added
/// immediately after each build script runs.
///
/// The [`UnitHash`] is the unique metadata hash for the `RunCustomBuild` Unit of
/// the package. It needs a unique key, since the build script can be run
/// multiple times with different profiles or features. We can't embed a
/// `Unit` because this structure needs to be shareable between threads.
#[derive(Default)]
pub struct BuildScriptOutputs {
    outputs: HashMap<UnitHash, BuildOutput>,
}

/// Linking information for a `Unit`.
///
/// See [`build_map`] for more details.
#[derive(Default)]
pub struct BuildScripts {
    /// A dependency can supply an output in the native storage root.
    pub(super) native_input: bool,
    /// List of build script outputs this Unit needs to include for linking. Each
    /// element is an index into `BuildScriptOutputs`.
    ///
    /// Cargo will use this `to_link` vector to add `-L` flags to compiles as we
    /// propagate them upwards towards the final build. Note, however, that we
    /// need to preserve the ordering of `to_link` to be topologically sorted.
    /// This will ensure that build scripts which print their paths properly will
    /// correctly pick up the files they generated (if there are duplicates
    /// elsewhere).
    ///
    /// To preserve this ordering, the (id, metadata) is stored in two places, once
    /// in the `Vec` and once in `seen_to_link` for a fast lookup. We maintain
    /// this as we're building interactively below to ensure that the memory
    /// usage here doesn't blow up too much.
    ///
    /// For more information, see #2354.
    pub to_link: Vec<(PackageId, UnitHash)>,
    /// This is only used while constructing `to_link` to avoid duplicates.
    seen_to_link: HashSet<(PackageId, UnitHash)>,
    /// Host-only dependencies that have build scripts. Each element is an
    /// index into `BuildScriptOutputs`.
    ///
    /// This is the set of transitive dependencies that are host-only
    /// (proc-macro, plugin, build-dependency) that contain a build script.
    /// Any `BuildOutput::library_paths` path relative to `target` will be
    /// added to `LD_LIBRARY_PATH` so that the compiler can find any dynamic
    /// libraries a build script may have generated.
    pub plugins: BTreeSet<(PackageId, UnitHash)>,
}

/// Dependency information as declared by a build script that might trigger
/// a recompile of itself.
#[derive(Debug)]
pub struct BuildDeps {
    /// The actual scan when planning reused an older, equivalent package state.
    /// A dirty dependency can still force this script to run.
    pub(super) scanned_package: Option<String>,
    /// Absolute path to the file in the target directory that stores the
    /// output of the build script.
    pub build_script_output: PathBuf,
    /// Files that trigger a rebuild if they change.
    pub rerun_if_changed: Vec<PathBuf>,
    /// Environment variables that trigger a rebuild if they change.
    pub rerun_if_env_changed: Vec<String>,
    /// The permanent folder that the run depends on.
    pub shared_out_dir: Option<PathBuf>,
}

/// Represents one of the instructions from `cargo::rustc-link-arg-*` build
/// script instruction family.
///
/// In other words, indicates targets that custom linker arguments applies to.
///
/// See the [build script documentation][1] for more.
///
/// [1]: https://doc.rust-lang.org/nightly/cargo/reference/build-scripts.html#cargorustc-link-argflag
#[derive(Clone, Hash, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkArgTarget {
    /// Represents `cargo::rustc-link-arg=FLAG`.
    All,
    /// Represents `cargo::rustc-cdylib-link-arg=FLAG`.
    Cdylib,
    /// Represents `cargo::rustc-link-arg-bins=FLAG`.
    Bin,
    /// Represents `cargo::rustc-link-arg-bin=BIN=FLAG`.
    SingleBin(String),
    /// Represents `cargo::rustc-link-arg-tests=FLAG`.
    Test,
    /// Represents `cargo::rustc-link-arg-benches=FLAG`.
    Bench,
    /// Represents `cargo::rustc-link-arg-examples=FLAG`.
    Example,
}

impl LinkArgTarget {
    /// Checks if this link type applies to a given [`Target`].
    pub fn applies_to(&self, target: &Target, mode: CompileMode) -> bool {
        let is_test = mode.is_any_test();
        match self {
            LinkArgTarget::All => true,
            LinkArgTarget::Cdylib => !is_test && target.is_cdylib(),
            LinkArgTarget::Bin => target.is_bin(),
            LinkArgTarget::SingleBin(name) => target.is_bin() && target.name() == name,
            LinkArgTarget::Test => target.is_test(),
            LinkArgTarget::Bench => target.is_bench(),
            LinkArgTarget::Example => target.is_exe_example(),
        }
    }
}

/// A busy run has unknown directives. Only a protected read can establish
/// that a real script has no previous directives.
pub(super) enum PreviousRun {
    Unavailable,
    Overridden,
    Observed(CargoResult<BuildOutput>),
}

/// Prepares a job for a build script run.
#[tracing::instrument(skip_all)]
pub fn prepare(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
    observation: fingerprint::UnitObservation,
) -> CargoResult<Job> {
    let previous = build_runner.previous_runs.remove(unit).unwrap();
    let index = build_runner.bcx.unit_to_index[unit];
    let overridden = matches!(previous, PreviousRun::Overridden);
    if !overridden && let Some(deps) = unit.pkg.manifest().metabuild() {
        prepare_metabuild(build_runner, build_script_unit(build_runner, unit), deps)?;
    }
    let fresh = replay(build_runner, unit, previous);
    let prepared = fingerprint::prepare_unit(
        build_runner,
        unit,
        observation,
        UnitPreparation::BuildScriptRun,
    )?;
    match prepared {
        PreparedUnit::Fresh => Ok(Job::reuse(
            build_runner,
            index,
            fresh.expect("cannot reuse an unobserved script"),
            None,
        )),
        PreparedUnit::Dirty { unit: dirty } if overridden => {
            Ok(Job::build(dirty, BuildWork::command_only(Work::noop())))
        }
        PreparedUnit::Dirty { unit: dirty } if build_runner.can_defer_command(index) => Ok(
            Job::build_deferred(dirty, super::DeferredCommand::RunScript),
        ),
        PreparedUnit::Dirty { unit: dirty } => {
            let work = build_work(build_runner, unit)?;
            Ok(Job::build(dirty, BuildWork::command_only(work)))
        }
    }
}

/// Emits the output of a build script as a [`machine_message::BuildScript`]
/// JSON string to standard output.
fn emit_build_output(
    state: &JobState<'_, '_>,
    output: &BuildOutput,
    local_out_dir: &Path,
    package_id: PackageId,
) -> CargoResult<()> {
    let library_paths = output
        .library_paths
        .iter()
        .map(|l| {
            let path = l.as_ref().display().to_string();
            match &state.paths {
                Some(layout) => layout.host_search_path(&path),
                None => path,
            }
        })
        .collect::<Vec<_>>();

    let out = output.shared_out_dir.as_deref().unwrap_or(local_out_dir);
    let host = state.paths.as_ref().map(|paths| paths.host(out));
    let msg = machine_message::BuildScript {
        package_id: state.package_spec(package_id),
        linked_libs: &output.library_links,
        linked_paths: &library_paths,
        cfgs: &output.cfgs,
        env: &output.env,
        out_dir: host.as_deref().unwrap_or(out),
    }
    .to_json_string();
    state.stdout(msg)?;
    Ok(())
}

fn build_script_unit<'a>(build_runner: &'a BuildRunner<'_, '_>, unit: &Unit) -> &'a Unit {
    build_runner
        .unit_deps(unit)
        .iter()
        .find(|d| !d.unit.mode.is_run_custom_build() && d.unit.target.is_custom_build())
        .map(|d| &d.unit)
        .expect("running a script not depending on an actual script")
}

/// The worker lost the evidence used to omit a generator. Drain this
/// attempt and plan the complete graph before executing an ordinary script.
#[derive(Debug)]
pub(super) struct GeneratorChanged;

impl std::fmt::Display for GeneratorChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cached generator inputs or outputs changed")
    }
}

impl std::error::Error for GeneratorChanged {}

pub(super) fn plan_generators(runner: &mut BuildRunner<'_, '_>) -> usize {
    let bcx = runner.bcx;
    if runner.unit_cache.is_none()
        || bcx.build_config.force_rebuild
        || bcx.build_config.compile_time_deps_only
        || bcx
            .gctx
            .cli_unstable()
            .build_cache_script
            .as_ref()
            .is_none_or(|t| t.generator.is_none())
        || !runner.collisions.is_empty()
    {
        return 0;
    }
    let mut seen = HashSet::default();
    let mut stack: Vec<_> = bcx.roots.iter().collect();
    while let Some(unit) = stack.pop() {
        if !seen.insert(bcx.unit_to_index[unit]) {
            continue;
        }
        if unit.mode.is_run_custom_build()
            && !runner.is_busy(unit)
            && let Some(recipe) =
                crate::shared_storage::build_cache::script::Recipe::prepare(runner, unit)
            // Keep the ordinary fingerprint graph in a local tree that
            // already built the executable. Changing that edge would
            // needlessly invalidate a fresh script and force a retry.
            && let executable = build_script_unit(runner, unit)
            && !runner.is_busy(executable)
            && let Ok(cmd) = script_command(runner, unit)
            && matches!(std::path::Path::new(cmd.get_program()).try_exists(), Ok(false))
            && let Some(entry) = recipe.planned_entry(&cmd)
        {
            runner.planned_scripts.insert(unit.clone(), entry);
            continue;
        }
        stack.extend(bcx.unit_graph[unit].iter().map(|dep| &dep.unit));
    }
    // Multiple generators can share dependencies. Scheduled units will
    // report for themselves, and each skipped unit must report only once.
    let reports: HashMap<_, _> = runner
        .planned_scripts
        .values_mut()
        .flat_map(|plan| plan.reports.drain(..))
        .collect();
    if !reports.is_empty() {
        for (unit, index) in &bcx.unit_to_index {
            if !seen.contains(index)
                && let Some(names) = reports.get(index)
            {
                runner.unused_dep_state.record_unused_externs_for_unit(
                    unit,
                    names
                        .iter()
                        .map(|name| crate::util::interning::InternedString::new(name))
                        .collect(),
                );
            }
        }
    }
    let skipped = bcx.unit_graph.len().saturating_sub(seen.len());
    tracing::debug!(skipped, "planned generator prerequisites");
    skipped
}

/// Add native dependency metadata and plugin paths. Planning can use the same
/// command as dispatch when all the required build outputs are available.
fn script_environment(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> impl FnOnce(&mut cargo_util::ProcessBuilder, &BuildScriptOutputs) -> CargoResult<()> + use<> {
    let bcx = build_runner.bcx;
    let dependencies = build_runner.unit_deps(unit);
    let any_build_script_metadata = bcx.gctx.cli_unstable().any_build_script_metadata;

    // Gather the set of native dependencies that this package has along with
    // some other variables to close over.
    //
    // This information will be used at build-time later on to figure out which
    // sorts of variables need to be discovered at that time.
    let lib_deps = dependencies
        .iter()
        .filter_map(|dep| {
            if dep.unit.mode.is_run_custom_build() {
                let dep_metadata = build_runner.get_run_build_script_metadata(&dep.unit);

                let dep_name = dep.dep_name.unwrap_or(dep.unit.pkg.name());

                Some((
                    dep_name,
                    dep.unit
                        .pkg
                        .manifest()
                        .links()
                        .map(|links| links.to_string()),
                    dep.unit.pkg.package_id(),
                    dep_metadata,
                ))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let host_target_root = build_runner.files().host_dest().map(|v| v.to_path_buf());
    let build_scripts = build_runner.build_scripts.get(unit).cloned();
    move |cmd, build_script_outputs| {
        for (name, links, dep_id, dep_metadata) in lib_deps {
            let script_output = build_script_outputs.get(dep_metadata).ok_or_else(|| {
                internal(format!(
                    "failed to locate build state for env vars: {}/{}",
                    dep_id, dep_metadata
                ))
            })?;
            let data = &script_output.metadata;
            for (key, value) in data.iter() {
                if let Some(ref links) = links {
                    cmd.env(
                        &format!("DEP_{}_{}", super::envify(&links), super::envify(key)),
                        value,
                    );
                }
                if any_build_script_metadata {
                    cmd.env(
                        &format!("CARGO_DEP_{}_{}", super::envify(&name), super::envify(key)),
                        value,
                    );
                }
            }
        }
        if let Some(build_scripts) = build_scripts
            && let Some(ref host_target_root) = host_target_root
        {
            super::add_plugin_deps(cmd, build_script_outputs, &build_scripts, host_target_root)?;
        }
        Ok(())
    }
}

/// Reading the executable here requires exclusive build directory access.
fn can_check_silent_run(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    unit.is_local()
        && runner.unit_cache.is_some()
        && runner.locks.keys().is_none()
        && !runner.planned_scripts.contains_key(unit)
        && runner
            .unit_deps(unit)
            .iter()
            .any(|dep| !dep.unit.mode.is_run_custom_build() && dep.unit.target.is_custom_build())
        && crate::shared_storage::build_cache::script::Recipe::prepare(runner, unit).is_none()
}

pub(super) fn matches_silent_run(runner: &BuildRunner<'_, '_>, unit: &Unit, out: &Path) -> bool {
    use crate::shared_storage::build_cache::runs;
    if !can_check_silent_run(runner, unit) {
        return false;
    }
    let Some(recipe) = runs::Recipe::prepare(runner, unit) else {
        return false;
    };
    let Ok(mut cmd) = script_command(runner, unit) else {
        return false;
    };
    // Keep all dependency edges. If any producer changes the normal dirty
    // propagation still runs this script with the updated metadata.
    let mut outputs = BuildScriptOutputs::default();
    let plugins = runner.build_scripts.get(unit);
    for (dep, run) in &runner.previous_runs {
        let id = runner.get_run_build_script_metadata(dep);
        if plugins.is_some_and(|s| s.plugins.contains(&(dep.pkg.package_id(), id)))
            || runner.unit_deps(unit).iter().any(|d| d.unit == *dep)
        {
            let output = match run {
                PreviousRun::Observed(Ok(output)) => Some(output.clone()),
                PreviousRun::Overridden => {
                    runner.build_script_outputs.lock().unwrap().get(id).cloned()
                }
                _ => None,
            };
            if let Some(output) = output {
                outputs.outputs.insert(id, output);
            }
        }
    }
    if script_environment(runner, unit)(&mut cmd, &outputs).is_err() {
        return false;
    }
    recipe
        .request(&cmd, &runner.files().out_dir(unit))
        .is_some_and(|request| request.matches_empty(&cmd, out))
}

fn script_command(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<cargo_util::ProcessBuilder> {
    let bcx = build_runner.bcx;
    let dependencies = build_runner.unit_deps(unit);
    let build_script_unit = build_script_unit(build_runner, unit);
    let script_dir = build_runner.files().build_script_dir(build_script_unit);
    let script_out_dir = build_runner.files().out_dir(unit);

    // Building the command to execute
    let bin_name = unit.target.crate_name();
    let to_exec = script_dir.join(bin_name);

    // Start preparing the process to execute, starting out with some
    // environment variables. Note that the profile-related environment
    // variables are not set with this the build script's profile but rather the
    // package's library profile.
    // NOTE: if you add any profile flags, be sure to update
    // `Profiles::get_profile_run_custom_build` so that those flags get
    // carried over.
    let to_exec = to_exec.into_os_string();
    let mut cmd = build_runner.compilation.host_process(to_exec, &unit.pkg)?;
    let debug = unit.profile.debuginfo.is_turned_on();
    // The scheduling hint belongs to Cargo. The script gets its own
    // OUT_DIR, which identifies any further recursive invocations.
    if cmd.get_env(crate::context::NESTED_SCRIPT).is_some() {
        cmd.env_remove(crate::context::NESTED_SCRIPT);
    }
    cmd.env("OUT_DIR", &script_out_dir)
        .env("CARGO_MANIFEST_DIR", unit.pkg.root())
        .env("CARGO_MANIFEST_PATH", unit.pkg.manifest_path())
        .env("NUM_JOBS", &bcx.jobs().to_string())
        .env("TARGET", bcx.target_data.short_name(&unit.kind))
        .env("DEBUG", debug.to_string())
        .env("OPT_LEVEL", &unit.profile.opt_level)
        .env(
            "PROFILE",
            match unit.profile.root {
                ProfileRoot::Release => "release",
                ProfileRoot::Debug => "debug",
            },
        )
        .env("HOST", &bcx.host_triple())
        .env("RUSTC", &bcx.rustc().path)
        .env("RUSTDOC", &*bcx.gctx.rustdoc()?)
        .inherit_jobserver(&build_runner.jobserver);

    // Find all artifact dependencies and make their file and containing directory discoverable using environment variables.
    for (var, value) in artifact::get_env(build_runner, unit, dependencies)? {
        cmd.env(&var, value);
    }

    if let Some(linker) = &build_runner.compilation.target_linker(unit.kind) {
        cmd.env("RUSTC_LINKER", linker);
    }

    if let Some(links) = unit.pkg.manifest().links() {
        cmd.env("CARGO_MANIFEST_LINKS", links);
    }

    let trim_paths = &unit.profile.trim_paths;
    cmd.env("CARGO_TRIM_PATHS_SCOPE", trim_paths.to_string());
    let pairs = if trim_paths.is_none() {
        Vec::new()
    } else {
        super::trim_paths::trim_paths_remap(build_runner, unit)
    };
    cmd.env(
        "CARGO_TRIM_PATHS_REMAP",
        paths::join_paths(&pairs, "CARGO_TRIM_PATHS_REMAP")?,
    );

    // Be sure to pass along all enabled features for this package, this is the
    // last piece of statically known information that we have.
    for feat in &unit.features {
        cmd.env(&format!("CARGO_FEATURE_{}", super::envify(feat)), "1");
    }

    let mut cfg_map = HashMap::default();
    cfg_map.insert(
        "feature",
        unit.features.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
    );
    // Manually inject debug_assertions based on the profile setting.
    // The cfg query from rustc doesn't include profile settings and would always be true,
    // so we override it with the actual profile setting.
    if unit.profile.debug_assertions {
        cfg_map.insert("debug_assertions", Vec::new());
    }
    for cfg in bcx.target_data.cfg(unit.kind) {
        match *cfg {
            Cfg::Name(ref n) => {
                // Skip debug_assertions from rustc query; we use the profile setting instead
                if n.as_str() == "debug_assertions" {
                    continue;
                }
                cfg_map.insert(n.as_str(), Vec::new());
            }
            Cfg::KeyPair(ref k, ref v) => {
                let values = cfg_map.entry(k.as_str()).or_default();
                values.push(v.as_str());
            }
        }
    }
    for (k, v) in cfg_map {
        // FIXME: We should handle raw-idents somehow instead of pretending they
        // don't exist here
        let k = format!("CARGO_CFG_{}", super::envify(k));
        cmd.env(&k, v.join(","));
    }

    // Also inform the build script of the rustc compiler context.
    if let Some(wrapper) = bcx.rustc().wrapper.as_ref() {
        cmd.env("RUSTC_WRAPPER", wrapper);
    } else {
        cmd.env_remove("RUSTC_WRAPPER");
    }
    cmd.env_remove("RUSTC_WORKSPACE_WRAPPER");
    if build_runner.bcx.ws.is_member(&unit.pkg) {
        if let Some(wrapper) = bcx.rustc().workspace_wrapper.as_ref() {
            cmd.env("RUSTC_WORKSPACE_WRAPPER", wrapper);
        }
    }
    cmd.env("CARGO_ENCODED_RUSTFLAGS", unit.rustflags.join("\x1f"));
    cmd.env_remove("RUSTFLAGS");

    if build_runner.bcx.ws.gctx().extra_verbose() {
        cmd.display_env_vars();
    }

    Ok(cmd)
}

/// Prepares work to run the build script.
pub(super) fn build_work(build_runner: &mut BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<Work> {
    tracing::debug!("preparing build script command for {}", unit.pkg);
    assert!(unit.mode.is_run_custom_build());
    let bcx = &build_runner.bcx;
    use crate::shared_storage::build_cache::{
        Bypass,
        report::{Decision, Miss, PublicationStatus, timer},
        runs::{self, Plan, Verdict},
    };
    let recipe = crate::shared_storage::build_cache::script::Recipe::prepare(build_runner, unit)
        .ok_or_else(|| {
            if build_runner
                .unit_cache
                .as_ref()
                .is_some_and(|cache| !cache.includes_check_unit(build_runner, unit))
            {
                Bypass::CheckScriptRuns
            } else if bcx.gctx.cli_unstable().build_cache {
                Bypass::ScriptPolicy
            } else {
                Bypass::CacheDisabled
            }
        });
    // The user vouches for a script with a recipe of its own.
    let shared_recipe = recipe
        .is_err()
        .then(|| runs::Recipe::prepare(build_runner, unit))
        .flatten();
    let add_environment = script_environment(build_runner, unit);
    let script_out_dir = build_runner.files().out_dir(unit);
    let mut cmd = script_command(build_runner, unit)?;
    let planned = build_runner
        .planned_scripts
        .get(unit)
        .map(|plan| plan.entry);

    let library_name = unit.pkg.library().map(|t| t.crate_name());
    let pkg_descr = unit.pkg.to_string();
    let build_script_outputs = Arc::clone(&build_runner.build_script_outputs);
    let id = unit.pkg.package_id();
    let run_files = BuildScriptRunFiles::for_unit(build_runner, unit);
    let proof_folders = (build_runner.record_build_metadata
        && bcx.can_reuse_observed_scripts()
        && shared_recipe.is_some()
        && unit.pkg.package_id().source_id().is_registry()
        && unit.pkg.manifest().links().is_none())
    .then(|| Folders::of_user(bcx.gctx));
    let native_folders = runs::native_output_candidate(unit).then(|| Folders::of_user(bcx.gctx));
    let timestamp_file = build_runner.files().timestamp_file(unit);
    let json_messages = bcx.build_config.emit_json();
    let extra_verbose = bcx.gctx.extra_verbose();
    let verbosity = bcx.gctx.shell().verbosity();
    let capture_rusage = bcx.capture_rusage();
    let metadata_hash = build_runner.get_run_build_script_metadata(unit);

    let nightly_features_allowed = build_runner.bcx.gctx.nightly_features_allowed;
    let targets: Vec<Target> = unit.pkg.targets().to_vec();
    let msrv = unit.pkg.rust_version().cloned();
    let env_profile_name = unit.profile.name.to_uppercase();
    let environment = Arc::clone(bcx.gctx.build_environment()?);
    let built_with_debuginfo = build_runner
        .bcx
        .unit_graph
        .get(unit)
        .and_then(|deps| deps.iter().find(|dep| dep.unit.target == unit.target))
        .map(|dep| dep.unit.profile.debuginfo.is_turned_on())
        .unwrap_or(false);

    // Prepare the unit of "dirty work" which will actually run the custom build
    // command.
    //
    // Note that this has to do some extra work just before running the command
    // to determine extra environment variables and such.
    let dirty = Work::new(move |state| {
        // The run directory may have been busy during planning.
        paths::create_dir_all(&run_files.root)?;
        // Make sure that OUT_DIR exists.
        //
        // If we have an old build directory, then just move it into place,
        // otherwise create it!
        paths::create_dir_all(&script_out_dir)
            .context("failed to create script output directory for build command")?;

        // For all our native lib dependencies, pick up their metadata to pass
        // along to this custom build command. We're also careful to augment our
        // dynamic library search path in case the build script depended on any
        // native dynamic libraries.
        {
            let build_script_outputs = build_script_outputs.lock().unwrap();
            add_environment(&mut cmd, &build_script_outputs)?;
        }

        // Only the fully assembled command under write admission is authoritative.
        let prepare = state
            .measurement
            .as_ref()
            .map(|r| timer(&r.timings.request_us));
        let shared = shared_recipe.and_then(|recipe| recipe.request(&cmd, &script_out_dir));
        let request = recipe
            .and_then(|recipe| recipe.request(&cmd).ok_or(Bypass::RequestRejected))
            .inspect_err(|&reason| {
                if shared.is_none()
                    && let Some(report) = &state.measurement
                {
                    report.decide(Decision::Bypass(reason));
                }
            })
            .ok();
        drop(prepare);

        let timestamp = paths::set_invocation_time(&timestamp_file)?;
        let prefix = format!("[{} {}] ", id.name(), id.version());
        let parse_in = |bytes: &[u8], out_dir: &Path| {
            BuildOutput::parse(
                bytes,
                library_name.clone(),
                &pkg_descr,
                out_dir,
                out_dir,
                nightly_features_allowed,
                &targets,
                &msrv,
            )
        };
        let parse = |bytes: &[u8]| parse_in(bytes, &script_out_dir);
        let previous = native_folders
            .as_ref()
            .and_then(|folders| folders.previous_private(&run_files.root_output));
        let finish = |parsed: BuildOutput| -> CargoResult<()> {
            if let (Some(folders), Some(name)) = (&native_folders, &previous)
                && let Err(error) = folders.release_private(name, &run_files.root_output)
            {
                tracing::debug!(%error, "failed to remove previous private script output");
            }
            let names = parsed.rerun_if_env_changed.iter().map(String::as_str);
            environment.request(Recipient::BuildScript, &id.name(), names);
            if json_messages {
                emit_build_output(state, &parsed, script_out_dir.as_path(), id)?;
            }
            build_script_outputs
                .lock()
                .unwrap()
                .insert(id, metadata_hash, parsed);
            Ok(())
        };
        let show = |stdout: &str, stderr: &[u8]| -> CargoResult<()> {
            if extra_verbose {
                for line in stdout.lines() {
                    state.stdout(format!("{prefix}{line}"))?;
                }
                for line in String::from_utf8_lossy(stderr).lines() {
                    state.stderr(format!("{prefix}{line}"))?;
                }
            }
            Ok(())
        };
        let install_staged =
            |staged: &crate::shared_storage::build_cache::script::Staged| -> CargoResult<()> {
                BuildScriptRunFiles::new(staged.run_dir()).write(
                    staged.stdout.as_bytes(),
                    &staged.stderr,
                    &script_out_dir,
                    timestamp,
                )?;
                staged.install(&script_out_dir, &run_files.root)?;
                if let Some(report) = &state.measurement {
                    report.entry.set(Some(staged.entry));
                    report.restored_bytes.set(staged.bytes);
                }
                Ok(())
            };
        if let Some(request) = &request {
            let _restore = state
                .measurement
                .as_ref()
                .map(|r| timer(&r.timings.restore_us));
            let miss = match request.stage(&cmd, &run_files.root, parse) {
                Ok(Some(staged)) => {
                    if planned.is_some_and(|expected| expected != staged.entry) {
                        return Err(GeneratorChanged.into());
                    }
                    install_staged(&staged)?;
                    request.outcomes().hit(state.measurement.as_deref());
                    tracing::trace!(%id, "restored cached build script");
                    show(&staged.stdout, &staged.stderr)?;
                    return finish(staged.parsed);
                }
                Ok(None) => Miss::NoMatch,
                Err(error) => {
                    tracing::debug!(%error, "ignoring cached build script");
                    Miss::StageError
                }
            };
            request.outcomes().miss(state.measurement.as_deref(), miss);
        }

        if planned.is_some() {
            return Err(GeneratorChanged.into());
        }
        // Use the permanent folder of a shared result.
        let install = |shared: &runs::Request,
                       run: &runs::ScriptOutput,
                       sealed: Option<runs::Rerun<'_>>|
         -> CargoResult<BuildOutput> {
            let parsed = BuildOutput {
                shared_out_dir: Some(run.out.clone()),
                ..parse_in(run.stdout.as_bytes(), &run.out)?
            };
            let bytes = shared.install(run, sealed, &run_files.root_output, |run| {
                run_files.write(
                    run.stdout.as_bytes(),
                    run.stderr.as_bytes(),
                    &run.out,
                    timestamp,
                )
            })?;
            // Files of a local run would stay behind unused.
            if let Err(error) = paths::remove_dir_all(&script_out_dir) {
                tracing::debug!(%error, "failed to remove unused script output");
            }
            paths::create_dir_all(&script_out_dir)?;
            if let Some(report) = &state.measurement {
                report.restored_bytes.set(bytes);
            }
            Ok(parsed)
        };
        let mut rerun = None;
        let mut initial = None;
        let mut turn = None;
        if let Some(shared) = &shared {
            let _restore = state
                .measurement
                .as_ref()
                .map(|r| timer(&r.timings.restore_us));
            let notify = || {
                if verbosity == Verbosity::Verbose {
                    // The message is only informative.
                    let _ = state.stderr(format!(
                        "note: waiting for another build that runs the build script of `{id}`"
                    ));
                }
            };
            let miss = match shared.plan(&cmd, state.measurement.as_deref(), notify) {
                Plan::Restore(mut run) => {
                    let mut failed = BTreeSet::new();
                    loop {
                        match install(shared, &run.output, None) {
                            Ok(parsed) => {
                                if let Some(report) = &state.measurement {
                                    report.entry.set(Some(run.entry));
                                }
                                shared.outcomes().hit(state.measurement.as_deref());
                                environment.request_programs(&id.name(), &run.missing_programs);
                                tracing::trace!(%id, "reused the run of a build script");
                                show(&run.output.stdout, run.output.stderr.as_bytes())?;
                                // Only the installed candidate can reproduce its producer's
                                // proof. Failure to do so does not invalidate the cache hit.
                                let mut proof = None;
                                if let Some(folders) = &proof_folders
                                    && let Some(receipt) = shared.restored_receipt(&run)
                                    && let Ok(local) = parse(run.output.stdout.as_bytes())
                                    && parsed.preserves_check_inputs(&local)
                                    && let Some(verified) = run_files.script_digest(
                                        folders,
                                        runs::ScriptFiles::Restored(&run.output),
                                    )
                                {
                                    proof = Some(fingerprint::LocalProduct::script(
                                        verified,
                                        Some(receipt),
                                    ));
                                }
                                finish(parsed)?;
                                state.local_product.set(proof);
                                return Ok(());
                            }
                            Err(error) => {
                                tracing::debug!(%error, "ignoring the shared run of a build script");
                                // Independent producers can supply equivalent
                                // native outputs. Retry only while no local record
                                // could have been installed.
                                if run_files
                                    .root_output
                                    .symlink_metadata()
                                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                                    && failed.insert(run.entry)
                                    && let Some(next) = shared.alternative(&cmd, &failed)
                                {
                                    run = next;
                                    continue;
                                }
                                break Miss::StageError;
                            }
                        }
                    }
                }
                Plan::RestoreDirectory(saved) => {
                    let checked = |bytes: &[u8]| {
                        let parsed = parse(bytes)?;
                        anyhow::ensure!(
                            !parsed
                                .log_messages
                                .iter()
                                .any(|(level, _)| *level == Severity::Error),
                            "cached build script reported an error"
                        );
                        Ok(parsed)
                    };
                    match shared.stage_directory(*saved, &cmd, checked) {
                        Ok((staged, missing)) => {
                            // Once installation begins the script must not run
                            // on top of a partially installed result.
                            install_staged(&staged)?;
                            shared.outcomes().hit(state.measurement.as_deref());
                            environment.request_programs(&id.name(), &missing);
                            show(&staged.stdout, &staged.stderr)?;
                            return finish(staged.parsed);
                        }
                        Err(error) => {
                            tracing::debug!(%error, "ignoring cached native build directory");
                            Miss::StageError
                        }
                    }
                }
                Plan::RunInFolder(folder) => {
                    rerun = Some(folder);
                    Miss::NoMatch
                }
                Plan::RunLocally(owned, reason) => {
                    turn = owned;
                    reason
                }
            };
            // A damaged shared object also reaches the local run. Give it
            // the same chance to publish path-embedding output as a miss.
            if rerun.is_none() && request.is_none() {
                initial = shared.initial_folder();
                if let Some(folder) = &initial {
                    cmd.env("OUT_DIR", folder.path());
                }
            }
            shared.outcomes().miss(state.measurement.as_deref(), miss);
        }
        state.running(&cmd);
        // A restore, a rerun in a fixed folder or a trial is never a
        // producer of local evidence for a later Check.
        let proof_folders = proof_folders.filter(|_| {
            initial.is_none()
                && rerun.is_none()
                && request.is_none()
                && script_out_dir
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_dir())
                && script_out_dir
                    .read_dir()
                    .is_ok_and(|mut entries| entries.next().is_none())
        });
        // The files of the first run contained the path of `OUT_DIR`.
        if let Some(shared) = &shared
            && let Some(mut rerun) = rerun
            && let Some((trial, watch, trial_started)) =
                shared.prepare_trial(&rerun, &cmd, &timestamp_file, timestamp)?
        {
            let (stats, output) = trial.exec_with_streaming(
                &mut |_| Ok(()),
                &mut |_| Ok(()),
                true,
                capture_rusage || state.measurement.is_some(),
            );
            state.record_stats(stats);
            // A failed spawn or signal is not a verdict on the folder.
            // A normal exit (including malformed output) can be, provided
            // that observation completed and the known inputs still match.
            let exited = match &output {
                Ok(_) => true,
                Err(error) => error
                    .downcast_ref::<cargo_util::ProcessError>()
                    .is_some_and(|process| process.code.is_some()),
            };
            let execution = output.and_then(|output| {
                let parsed = parse_in(&output.stdout, rerun.path())?;
                Ok((output, parsed))
            });
            let measurement = state.measurement.as_deref();
            let verdict = match execution {
                Ok((output, parsed)) => shared.finish_in(
                    &mut rerun,
                    &watch,
                    &trial,
                    &output,
                    &parsed,
                    trial_started,
                    measurement,
                ),
                Err(error) => {
                    if exited && watch.observed() {
                        tracing::debug!(%error, "a build script failed in its permanent folder");
                        Ok(Verdict::Local)
                    } else {
                        Err(error)
                    }
                }
            };
            match verdict {
                Ok(Verdict::Shared(run, status)) => {
                    if let Some(report) = measurement {
                        report.entry.set(Some(run.entry));
                        report.publication.set(Some(status));
                    }
                    let parsed = install(shared, &run.output, Some(rerun))?;
                    show(&run.output.stdout, run.output.stderr.as_bytes())?;
                    return finish(parsed);
                }
                // Incomplete observation can end a wait, but cannot
                // establish that this permanent folder is unsuitable.
                Ok(Verdict::Withheld { reason, .. }) if reason.unobserved() => {}
                failed => {
                    if let Err(error) = &failed {
                        tracing::debug!(%error, "failed to share a build script trial");
                    }
                    if !Verdict::retryable(&failed) {
                        shared.reject(rerun, &cmd, trial_started, measurement);
                    }
                }
            }
        }
        let written = initial
            .as_ref()
            .map_or(script_out_dir.as_path(), runs::Initial::path);
        let watch = match &shared {
            Some(shared) => shared.watch(&mut cmd, written)?,
            None => None,
        };
        let mut log_messages_in_case_of_panic = Vec::new();
        let span = tracing::debug_span!("build_script", process = cmd.to_string());
        let command = state
            .measurement
            .as_ref()
            .map(|r| timer(&r.timings.command_us));
        let started = watch
            .as_ref()
            .map_or(timestamp, |w| w.start(&timestamp_file, timestamp));
        let (stats, output) = span.in_scope(|| {
            let (stats, result) = cmd.exec_with_streaming(
                &mut |stdout| {
                    if let Some(error) = stdout.strip_prefix(CARGO_ERROR_SYNTAX) {
                        log_messages_in_case_of_panic.push((Severity::Error, error.to_owned()));
                    }
                    if let Some(warning) = stdout
                        .strip_prefix(OLD_CARGO_WARNING_SYNTAX)
                        .or(stdout.strip_prefix(NEW_CARGO_WARNING_SYNTAX))
                    {
                        log_messages_in_case_of_panic.push((Severity::Warning, warning.to_owned()));
                    }
                    if extra_verbose {
                        state.stdout(format!("{}{}", prefix, stdout))?;
                    }
                    Ok(())
                },
                &mut |stderr| {
                    if extra_verbose {
                        state.stderr(format!("{}{}", prefix, stderr))?;
                    }
                    Ok(())
                },
                true,
                capture_rusage || state.measurement.is_some(),
            );
            let result = result.with_context(|| {
                let mut build_error_context =
                    format!("failed to run custom build command for `{}`", pkg_descr);

                // If we're opting into backtraces, mention that build dependencies' backtraces can
                // be improved by requesting debuginfo to be built, if we're not building with
                // debuginfo already.
                #[expect(clippy::disallowed_methods, reason = "consistency with rustc")]
                if let Ok(show_backtraces) = std::env::var("RUST_BACKTRACE") {
                    if !built_with_debuginfo && show_backtraces != "0" {
                        build_error_context.push_str(&format!(
                            "\n\
                            note: To improve backtraces for build dependencies, set the \
                            CARGO_PROFILE_{env_profile_name}_BUILD_OVERRIDE_DEBUG=true environment \
                            variable to enable debug information generation.",
                        ));
                    }
                }

                build_error_context
            });
            (stats, result)
        });

        drop(command);
        state.record_stats(stats);

        // If the build failed
        if let Err(error) = output {
            if let Some(watch) = watch {
                watch.abandon();
            }
            insert_log_messages_in_build_outputs(
                build_script_outputs,
                id,
                metadata_hash,
                log_messages_in_case_of_panic,
            );
            return Err(error);
        }
        // ... or it logged any errors
        else if log_messages_in_case_of_panic
            .iter()
            .any(|(severity, _)| *severity == Severity::Error)
        {
            if let Some(watch) = watch {
                watch.abandon();
            }
            insert_log_messages_in_build_outputs(
                build_script_outputs,
                id,
                metadata_hash,
                log_messages_in_case_of_panic,
            );
            anyhow::bail!("build script logged errors");
        }

        let output = output.unwrap();

        // After the build command has finished running, we need to be sure to
        // remember all of its output so we can later discover precisely what it
        // was, even if we don't run the build command again (due to freshness).
        //
        // This is also the location where we provide feedback into the build
        // state informing what variables were discovered via our script as
        // well.
        run_files.write(&output.stdout, &output.stderr, written, timestamp)?;
        let mut parsed_output = parse_in(&output.stdout, written)?;
        if let Some(initial) = &initial {
            parsed_output.shared_out_dir = Some(initial.path().to_owned());
        }

        let mut proof = None;
        // With previous native files, Cargo can decline sharing without
        // observing the run. Still explain that decision after success.
        if let Some(shared) = &shared
            && (watch.is_some() || shared.previous_native_output())
        {
            let _record = state
                .measurement
                .as_ref()
                .map(|r| timer(&r.timings.record_us));
            let measurement = state.measurement.as_deref();
            let observed = proof_folders.is_some() && watch.is_some();
            let verdict = shared.finish(
                initial.as_mut(),
                watch,
                &cmd,
                &output,
                &parsed_output,
                started,
                measurement,
            );
            // Stop waiting for unobservable runs and unsupported outputs.
            // Input races and I/O failures allow another attempt.
            if let Some(turn) = turn
                && !matches!(verdict, Ok(Verdict::Shared(..) | Verdict::Recorded(..)))
                && let Err(error) = turn.forgo(Verdict::retryable(&verdict))
            {
                tracing::debug!(%error, "failed to release a build script");
            }
            let observed = observed && matches!(verdict, Ok(Verdict::Shared(..)));
            let mut receipt = None;
            let placed = match verdict {
                Ok(Verdict::Shared(run, status)) => {
                    if observed {
                        receipt = shared.pending_receipt(&run, status);
                    }
                    if let Some(report) = &state.measurement {
                        report.entry.set(Some(run.entry));
                        report.publication.set(Some(status));
                    }
                    Some(run.output)
                }
                Ok(Verdict::Recorded(entry, status)) => {
                    if let Some(report) = &state.measurement {
                        report.entry.set(Some(entry));
                        report.publication.set(Some(status));
                    }
                    None
                }
                Ok(Verdict::Local) => {
                    tracing::trace!(%id, "build script not shared yet");
                    None
                }
                Err(error) => {
                    tracing::debug!(%error, "failed to share a build script");
                    None
                }
                Ok(Verdict::Withheld {
                    reason,
                    output: placed,
                }) => {
                    if verbosity == Verbosity::Verbose {
                        let input = &reason.input;
                        let action = if reason.is_native_output()
                            || reason.retryable()
                            || reason.unobserved()
                        {
                            "was not shared"
                        } else {
                            "runs in every worktree"
                        };
                        state.stderr(format!(
                            "note: the build script of `{id}` {action} because it {input}"
                        ))?;
                    }
                    if let Some(report) = &state.measurement {
                        report.withhold(reason);
                    }
                    placed
                }
            };
            // A fixed initial folder is already under lock. Relocatable
            // outputs instead use the ordinary content-based installation.
            if let Some(placed) = placed
                && initial
                    .as_ref()
                    .is_none_or(|folder| folder.path() != placed.out)
            {
                match install(shared, &placed, None) {
                    Ok(parsed) => {
                        if observed
                            && let Some(folders) = &proof_folders
                            && output.stdout == placed.stdout.as_bytes()
                            && output.stderr.is_empty()
                            && placed.stderr.is_empty()
                            && parsed.preserves_check_inputs(&parsed_output)
                            && let Some(verified) = run_files
                                .script_digest(folders, runs::ScriptFiles::Produced(&placed))
                        {
                            proof = Some(fingerprint::LocalProduct::script(verified, receipt));
                        }
                        parsed_output = parsed;
                    }
                    Err(error) => {
                        tracing::debug!(%error, "keeping the local files of a script");
                        let (stdout, stderr) = (&output.stdout, &output.stderr);
                        let out = parsed_output
                            .shared_out_dir
                            .as_deref()
                            .unwrap_or(&script_out_dir);
                        run_files.write(stdout, stderr, out, timestamp)?;
                    }
                }
            }
            if let Some(initial) = &mut initial
                && parsed_output.shared_out_dir.as_deref() == Some(initial.path())
            {
                initial.keep(&run_files.root_output, &output.stdout)?;
            }
        }
        if let Some(request) = request {
            let _record = state
                .measurement
                .as_ref()
                .map(|r| timer(&r.timings.record_us));
            match request.record(&cmd, &output.stdout, &output.stderr, &parsed_output) {
                Ok(Some(publication)) => state.cache_publication.set(Some(Box::new(publication))),
                Ok(None) => {
                    if let Some(report) = &state.measurement {
                        report
                            .publication
                            .set(Some(PublicationStatus::UnsupportedScript));
                    }
                    tracing::trace!("script cache bypass: unsupported effects or changed inputs")
                }
                Err(error) => {
                    if let Some(report) = &state.measurement {
                        report.publication.set(Some(PublicationStatus::RecordError));
                    }
                    tracing::debug!(%error, "failed to cache build script output");
                }
            }
        }
        finish(parsed_output)?;
        if let Some(proof) = proof {
            state.local_product.set(Some(proof));
        }
        Ok(())
    });

    Ok(dirty)
}

pub(super) fn replay(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    previous: PreviousRun,
) -> Option<Work> {
    match previous {
        PreviousRun::Observed(output) => Some(reuse_work(build_runner, unit, output)),
        PreviousRun::Overridden => Some(Work::noop()),
        PreviousRun::Unavailable => None,
    }
}

/// Replay the very output from which we calculated the fingerprint. Preserve
/// any parse error for replay, since a dirty run can replace invalid output.
fn reuse_work(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    output: CargoResult<BuildOutput>,
) -> Work {
    let id = unit.pkg.package_id();
    let metadata_hash = build_runner.get_run_build_script_metadata(unit);
    let json_messages = build_runner.bcx.build_config.emit_json();
    let script_out_dir = build_runner.files().out_dir(unit);
    let build_script_outputs = Arc::clone(&build_runner.build_script_outputs);
    Work::new(move |state| {
        let output = output?;
        if json_messages {
            emit_build_output(state, &output, script_out_dir.as_path(), id)?;
        }

        build_script_outputs
            .lock()
            .unwrap()
            .insert(id, metadata_hash, output);
        Ok(())
    })
}

/// When a build script run fails, store only log messages, and nuke other
/// outputs, as they are likely broken.
fn insert_log_messages_in_build_outputs(
    build_script_outputs: Arc<Mutex<BuildScriptOutputs>>,
    id: PackageId,
    metadata_hash: UnitHash,
    log_messages: Vec<LogMessage>,
) {
    let build_output_with_only_log_messages = BuildOutput {
        log_messages,
        ..BuildOutput::default()
    };
    build_script_outputs.lock().unwrap().insert(
        id,
        metadata_hash,
        build_output_with_only_log_messages,
    );
}

impl BuildOutput {
    /// Allow only cfg and rerun directives, unchanged by installation.
    fn preserves_check_inputs(&self, local: &Self) -> bool {
        self.library_paths.is_empty()
            && self.library_links.is_empty()
            && self.linker_args.is_empty()
            && self.env.is_empty()
            && self.metadata.is_empty()
            && self.log_messages.is_empty()
            && *local
                == Self {
                    shared_out_dir: None,
                    ..self.clone()
                }
    }

    /// Like [`BuildOutput::parse`] but from a file path.
    pub fn parse_file(
        path: &Path,
        library_name: Option<String>,
        pkg_descr: &str,
        script_out_dir_when_generated: &Path,
        script_out_dir: &Path,
        nightly_features_allowed: bool,
        targets: &[Target],
        msrv: &Option<RustVersion>,
    ) -> CargoResult<BuildOutput> {
        let contents = paths::read_bytes(path)?;
        BuildOutput::parse(
            &contents,
            library_name,
            pkg_descr,
            script_out_dir_when_generated,
            script_out_dir,
            nightly_features_allowed,
            targets,
            msrv,
        )
    }

    /// Parses the output instructions of a build script.
    ///
    /// * `pkg_descr` --- for error messages
    /// * `library_name` --- for determining if `RUSTC_BOOTSTRAP` should be allowed
    pub fn parse(
        input: &[u8],
        // Takes String instead of InternedString so passing `unit.pkg.name()` will give a compile error.
        library_name: Option<String>,
        pkg_descr: &str,
        script_out_dir_when_generated: &Path,
        script_out_dir: &Path,
        nightly_features_allowed: bool,
        targets: &[Target],
        msrv: &Option<RustVersion>,
    ) -> CargoResult<BuildOutput> {
        let mut library_paths = Vec::new();
        let mut library_links = Vec::new();
        let mut linker_args = Vec::new();
        let mut cfgs = Vec::new();
        let mut check_cfgs = Vec::new();
        let mut env = Vec::new();
        let mut metadata = Vec::new();
        let mut rerun_if_changed = Vec::new();
        let mut rerun_if_env_changed = Vec::new();
        let mut log_messages = Vec::new();
        let whence = format!("build script of `{}`", pkg_descr);
        // Old syntax:
        //    cargo:rustc-flags=VALUE
        //    cargo:KEY=VALUE (for other unreserved keys)
        // New syntax:
        //    cargo::rustc-flags=VALUE
        //    cargo::metadata=KEY=VALUE (for other unreserved keys)
        // Due to backwards compatibility, no new keys can be added to this old format.
        const RESERVED_PREFIXES: &[&str] = &[
            "rustc-flags=",
            "rustc-link-lib=",
            "rustc-link-search=",
            "rustc-link-arg-cdylib=",
            "rustc-cdylib-link-arg=",
            "rustc-link-arg-bins=",
            "rustc-link-arg-bin=",
            "rustc-link-arg-tests=",
            "rustc-link-arg-benches=",
            "rustc-link-arg-examples=",
            "rustc-link-arg=",
            "rustc-cfg=",
            "rustc-check-cfg=",
            "rustc-env=",
            "warning=",
            "rerun-if-changed=",
            "rerun-if-env-changed=",
        ];
        const DOCS_LINK_SUGGESTION: &str = "See https://doc.rust-lang.org/cargo/reference/build-scripts.html#outputs-of-the-build-script \
                for more information about build script outputs.";

        fn has_reserved_prefix(flag: &str) -> bool {
            RESERVED_PREFIXES
                .iter()
                .any(|reserved_prefix| flag.starts_with(reserved_prefix))
        }

        fn check_minimum_supported_rust_version_for_new_syntax(
            pkg_descr: &str,
            msrv: &Option<RustVersion>,
            flag: &str,
        ) -> CargoResult<()> {
            if let Some(msrv) = msrv {
                let new_syntax_added_in = RustVersion::new(1, 77, 0);
                if !new_syntax_added_in.is_compatible_with(&msrv.to_partial()) {
                    let old_syntax_suggestion = if has_reserved_prefix(flag) {
                        format!(
                            "Switch to the old `cargo:{flag}` syntax (note the single colon).\n"
                        )
                    } else if flag.starts_with("metadata=") {
                        let old_format_flag = flag.strip_prefix("metadata=").unwrap();
                        format!(
                            "Switch to the old `cargo:{old_format_flag}` syntax instead of `cargo::{flag}` (note the single colon).\n"
                        )
                    } else {
                        String::new()
                    };

                    bail!(
                        "the `cargo::` syntax for build script output instructions was added in \
                        Rust 1.77.0, but the minimum supported Rust version of `{pkg_descr}` is {msrv}.\n\
                        {old_syntax_suggestion}\
                        {DOCS_LINK_SUGGESTION}"
                    );
                }
            }

            Ok(())
        }

        fn parse_directive<'a>(
            whence: &str,
            line: &str,
            data: &'a str,
            old_syntax: bool,
        ) -> CargoResult<(&'a str, &'a str)> {
            let mut iter = data.splitn(2, "=");
            let key = iter.next();
            let value = iter.next();
            match (key, value) {
                (Some(a), Some(b)) => Ok((a, b.trim_end())),
                _ => bail!(
                    "invalid output in {whence}: `{line}`\n\
                    Expected a line with `{syntax}KEY=VALUE` with an `=` character, \
                    but none was found.\n\
                    {DOCS_LINK_SUGGESTION}",
                    syntax = if old_syntax { "cargo:" } else { "cargo::" },
                ),
            }
        }

        fn parse_metadata<'a>(
            whence: &str,
            line: &str,
            data: &'a str,
            old_syntax: bool,
        ) -> CargoResult<(&'a str, &'a str)> {
            let mut iter = data.splitn(2, "=");
            let key = iter.next();
            let value = iter.next();
            match (key, value) {
                (Some(a), Some(b)) => Ok((a, b.trim_end())),
                _ => bail!(
                    "invalid output in {whence}: `{line}`\n\
                    Expected a line with `{syntax}KEY=VALUE` with an `=` character, \
                    but none was found.\n\
                    {DOCS_LINK_SUGGESTION}",
                    syntax = if old_syntax {
                        "cargo:"
                    } else {
                        "cargo::metadata="
                    },
                ),
            }
        }

        for line in input.split(|b| *b == b'\n') {
            let line = match str::from_utf8(line) {
                Ok(line) => line.trim(),
                Err(..) => continue,
            };
            let mut old_syntax = false;
            let (key, value) = if let Some(data) = line.strip_prefix("cargo::") {
                check_minimum_supported_rust_version_for_new_syntax(pkg_descr, msrv, data)?;
                // For instance, `cargo::rustc-flags=foo` or `cargo::metadata=foo=bar`.
                parse_directive(whence.as_str(), line, data, old_syntax)?
            } else if let Some(data) = line.strip_prefix("cargo:") {
                old_syntax = true;
                // For instance, `cargo:rustc-flags=foo`.
                if has_reserved_prefix(data) {
                    parse_directive(whence.as_str(), line, data, old_syntax)?
                } else {
                    // For instance, `cargo:foo=bar`.
                    ("metadata", data)
                }
            } else {
                // Skip this line since it doesn't start with "cargo:" or "cargo::".
                continue;
            };
            // This will rewrite paths if the target directory has been moved.
            let value = value.replace(
                script_out_dir_when_generated.to_str().unwrap(),
                script_out_dir.to_str().unwrap(),
            );

            let syntax_prefix = if old_syntax { "cargo:" } else { "cargo::" };
            macro_rules! check_and_add_target {
                ($target_kind: expr, $is_target_kind: expr, $link_type: expr) => {
                    if !targets.iter().any(|target| $is_target_kind(target)) {
                        bail!(
                            "invalid instruction `{}{}` from {}\n\
                                The package {} does not have a {} target.",
                            syntax_prefix,
                            key,
                            whence,
                            pkg_descr,
                            $target_kind
                        );
                    }
                    linker_args.push(($link_type, value));
                };
            }

            // Keep in sync with TargetConfig::parse_links_overrides.
            match key {
                "rustc-flags" => {
                    let (paths, links) = BuildOutput::parse_rustc_flags(&value, &whence)?;
                    library_links.extend(links.into_iter());
                    library_paths.extend(
                        paths
                            .into_iter()
                            .map(|p| LibraryPath::new(p, script_out_dir)),
                    );
                }
                "rustc-link-lib" => library_links.push(value.to_string()),
                "rustc-link-search" => {
                    library_paths.push(LibraryPath::new(PathBuf::from(value), script_out_dir))
                }
                "rustc-link-arg-cdylib" | "rustc-cdylib-link-arg" => {
                    if !targets.iter().any(|target| target.is_cdylib()) {
                        log_messages.push((
                            Severity::Warning,
                            format!(
                                "{}{} was specified in the build script of {}, \
                             but that package does not contain a cdylib target\n\
                             \n\
                             Allowing this was an unintended change in the 1.50 \
                             release, and may become an error in the future. \
                             For more information, see \
                             <https://github.com/rust-lang/cargo/issues/9562>.",
                                syntax_prefix, key, pkg_descr
                            ),
                        ));
                    }
                    linker_args.push((LinkArgTarget::Cdylib, value))
                }
                "rustc-link-arg-bins" => {
                    check_and_add_target!("bin", Target::is_bin, LinkArgTarget::Bin);
                }
                "rustc-link-arg-bin" => {
                    let (bin_name, arg) = value.split_once('=').ok_or_else(|| {
                        anyhow::format_err!(
                            "invalid instruction `{}{}={}` from {}\n\
                                The instruction should have the form {}{}=BIN=ARG",
                            syntax_prefix,
                            key,
                            value,
                            whence,
                            syntax_prefix,
                            key
                        )
                    })?;
                    if !targets
                        .iter()
                        .any(|target| target.is_bin() && target.name() == bin_name)
                    {
                        bail!(
                            "invalid instruction `{}{}` from {}\n\
                                The package {} does not have a bin target with the name `{}`.",
                            syntax_prefix,
                            key,
                            whence,
                            pkg_descr,
                            bin_name
                        );
                    }
                    linker_args.push((
                        LinkArgTarget::SingleBin(bin_name.to_owned()),
                        arg.to_string(),
                    ));
                }
                "rustc-link-arg-tests" => {
                    check_and_add_target!("test", Target::is_test, LinkArgTarget::Test);
                }
                "rustc-link-arg-benches" => {
                    check_and_add_target!("benchmark", Target::is_bench, LinkArgTarget::Bench);
                }
                "rustc-link-arg-examples" => {
                    check_and_add_target!("example", Target::is_example, LinkArgTarget::Example);
                }
                "rustc-link-arg" => {
                    linker_args.push((LinkArgTarget::All, value));
                }
                "rustc-cfg" => cfgs.push(value.to_string()),
                "rustc-check-cfg" => check_cfgs.push(value.to_string()),
                "rustc-env" => {
                    let (key, val) = BuildOutput::parse_rustc_env(&value, &whence)?;
                    // Build scripts aren't allowed to set RUSTC_BOOTSTRAP.
                    // See https://github.com/rust-lang/cargo/issues/7088.
                    if key == "RUSTC_BOOTSTRAP" {
                        // If RUSTC_BOOTSTRAP is already set, the user of Cargo knows about
                        // bootstrap and still wants to override the channel. Give them a way to do
                        // so, but still emit a warning that the current crate shouldn't be trying
                        // to set RUSTC_BOOTSTRAP.
                        // If this is a nightly build, setting RUSTC_BOOTSTRAP wouldn't affect the
                        // behavior, so still only give a warning.
                        // NOTE: cargo only allows nightly features on RUSTC_BOOTSTRAP=1, but we
                        // want setting any value of RUSTC_BOOTSTRAP to downgrade this to a warning
                        // (so that `RUSTC_BOOTSTRAP=library_name` will work)
                        let rustc_bootstrap_allows = |name: Option<&str>| {
                            let name = match name {
                                // as of 2021, no binaries on crates.io use RUSTC_BOOTSTRAP, so
                                // fine-grained opt-outs aren't needed. end-users can always use
                                // RUSTC_BOOTSTRAP=1 from the top-level if it's really a problem.
                                None => return false,
                                Some(n) => n,
                            };
                            #[expect(
                                clippy::disallowed_methods,
                                reason = "consistency with rustc, not specified behavior"
                            )]
                            std::env::var("RUSTC_BOOTSTRAP")
                                .map_or(false, |var| var.split(',').any(|s| s == name))
                        };
                        if nightly_features_allowed
                            || rustc_bootstrap_allows(library_name.as_deref())
                        {
                            log_messages.push((Severity::Warning, format!("cannot set `RUSTC_BOOTSTRAP={}` from {}.\n\
                                note: crates cannot set `RUSTC_BOOTSTRAP` themselves, as doing so would subvert the stability guarantees of Rust for your project.",
                                val, whence
                            )));
                        } else {
                            // Setting RUSTC_BOOTSTRAP would change the behavior of the crate.
                            // Abort with an error.
                            bail!(
                                "cannot set `RUSTC_BOOTSTRAP={}` from {}.\n\
                                note: crates cannot set `RUSTC_BOOTSTRAP` themselves, as doing so would subvert the stability guarantees of Rust for your project.\n\
                                help: If you're sure you want to do this in your project, set the environment variable `RUSTC_BOOTSTRAP={}` before running cargo instead.",
                                val,
                                whence,
                                library_name.as_deref().unwrap_or("1"),
                            );
                        }
                    } else {
                        env.push((key, val));
                    }
                }
                "error" => log_messages.push((Severity::Error, value.to_string())),
                "warning" => log_messages.push((Severity::Warning, value.to_string())),
                "rerun-if-changed" => rerun_if_changed.push(PathBuf::from(value)),
                "rerun-if-env-changed" => rerun_if_env_changed.push(value.to_string()),
                "metadata" => {
                    let (key, value) = parse_metadata(whence.as_str(), line, &value, old_syntax)?;
                    metadata.push((key.to_owned(), value.to_owned()));
                }
                _ => bail!(
                    "invalid output in {whence}: `{line}`\n\
                    Unknown key: `{key}`.\n\
                    {DOCS_LINK_SUGGESTION}",
                ),
            }
        }

        Ok(BuildOutput {
            library_paths,
            library_links,
            linker_args,
            cfgs,
            check_cfgs,
            env,
            metadata,
            rerun_if_changed,
            rerun_if_env_changed,
            log_messages,
            shared_out_dir: None,
        })
    }

    /// Parses [`cargo::rustc-flags`] instruction.
    ///
    /// [`cargo::rustc-flags`]: https://doc.rust-lang.org/nightly/cargo/reference/build-scripts.html#cargorustc-flagsflags
    pub fn parse_rustc_flags(
        value: &str,
        whence: &str,
    ) -> CargoResult<(Vec<PathBuf>, Vec<String>)> {
        let value = value.trim();
        let mut flags_iter = value
            .split(|c: char| c.is_whitespace())
            .filter(|w| w.chars().any(|c| !c.is_whitespace()));
        let (mut library_paths, mut library_links) = (Vec::new(), Vec::new());

        while let Some(flag) = flags_iter.next() {
            if flag.starts_with("-l") || flag.starts_with("-L") {
                // Check if this flag has no space before the value as is
                // common with tools like pkg-config
                // e.g. -L/some/dir/local/lib or -licui18n
                let (flag, mut value) = flag.split_at(2);
                if value.is_empty() {
                    value = match flags_iter.next() {
                        Some(v) => v,
                        None => bail! {
                            "flag in rustc-flags has no value in {}: {}",
                            whence,
                            value
                        },
                    }
                }

                match flag {
                    "-l" => library_links.push(value.to_string()),
                    "-L" => library_paths.push(PathBuf::from(value)),

                    // This was already checked above
                    _ => unreachable!(),
                };
            } else {
                bail!(
                    "only `-l` and `-L` flags are allowed in {}: `{}`",
                    whence,
                    value
                )
            }
        }
        Ok((library_paths, library_links))
    }

    /// Parses [`cargo::rustc-env`] instruction.
    ///
    /// [`cargo::rustc-env`]: https://doc.rust-lang.org/nightly/cargo/reference/build-scripts.html#rustc-env
    pub fn parse_rustc_env(value: &str, whence: &str) -> CargoResult<(String, String)> {
        match value.split_once('=') {
            Some((n, v)) => Ok((n.to_owned(), v.to_owned())),
            _ => bail!("Variable rustc-env has no value in {whence}: {value}"),
        }
    }
}

/// Prepares the Rust script for the unstable feature [metabuild].
///
/// [metabuild]: https://doc.rust-lang.org/nightly/cargo/reference/unstable.html#metabuild
fn prepare_metabuild(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    deps: &[String],
) -> CargoResult<()> {
    let mut output = Vec::new();
    let available_deps = build_runner.unit_deps(unit);
    // Filter out optional dependencies, and look up the actual lib name.
    let meta_deps: Vec<_> = deps
        .iter()
        .filter_map(|name| {
            available_deps
                .iter()
                .find(|d| d.unit.pkg.name().as_str() == name.as_str())
                .map(|d| d.unit.target.crate_name())
        })
        .collect();
    output.push("fn main() {\n".to_string());
    for dep in &meta_deps {
        output.push(format!("    {}::metabuild();\n", dep));
    }
    output.push("}\n".to_string());
    let output = output.join("");
    let path = unit
        .pkg
        .manifest()
        .metabuild_path(build_runner.bcx.ws.build_dir());
    paths::create_dir_all(path.parent().unwrap())?;
    paths::write_if_changed(path, &output)?;
    Ok(())
}

impl BuildDeps {
    /// Creates a build script dependency information from a previous
    /// build script output path and the content.
    pub fn new(output_file: &Path, output: Option<&BuildOutput>) -> BuildDeps {
        BuildDeps {
            scanned_package: None,
            build_script_output: output_file.to_path_buf(),
            rerun_if_changed: output
                .map(|p| &p.rerun_if_changed)
                .cloned()
                .unwrap_or_default(),
            rerun_if_env_changed: output
                .map(|p| &p.rerun_if_env_changed)
                .cloned()
                .unwrap_or_default(),
            shared_out_dir: output.and_then(|p| p.shared_out_dir.clone()),
        }
    }
}

/// Computes several maps in [`BuildRunner`].
///
/// - [`build_scripts`]: A map that tracks which build scripts each package
///   depends on.
/// - [`build_explicit_deps`]: Dependency statements emitted by build scripts
///   from a previous run.
/// - [`build_script_outputs`]: Pre-populates this with any overridden build
///   scripts.
///
/// The important one here is [`build_scripts`], which for each `(package,
/// metadata)` stores a [`BuildScripts`] object which contains a list of
/// dependencies with build scripts that the unit should consider when linking.
/// For example this lists all dependencies' `-L` flags which need to be
/// propagated transitively.
///
/// The given set of units to this function is the initial set of
/// targets/profiles which are being built.
///
/// [`build_scripts`]: BuildRunner::build_scripts
/// [`build_explicit_deps`]: BuildRunner::build_explicit_deps
/// [`build_script_outputs`]: BuildRunner::build_script_outputs
pub fn build_map(build_runner: &mut BuildRunner<'_, '_>) -> CargoResult<()> {
    let mut ret = HashMap::default();
    let mut hidden = HashMap::default();
    for unit in &build_runner.bcx.roots {
        build(&mut ret, &mut hidden, build_runner, unit)?;
    }
    for unit in ret.keys().filter(|unit| unit.mode.is_run_custom_build()) {
        read_previous_run(build_runner, unit);
    }
    build_runner
        .build_scripts
        .extend(ret.into_iter().map(|(k, v)| (k, Arc::new(v))));
    return Ok(());

    // Preflight can prune a generator's implementation, but it must not
    // change its consumers' remaps. Inspect hidden units without scheduling
    // them, reading their previous outputs or populating linker metadata.
    fn hidden_native_input(
        memo: &mut HashMap<Unit, bool>,
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> bool {
        if let Some(&value) = memo.get(unit) {
            return value;
        }
        let value = runner.unit_deps(unit).iter().any(|dep| {
            crate::shared_storage::build_cache::runs::native_output_candidate(&dep.unit)
                || hidden_native_input(memo, runner, &dep.unit)
        });
        memo.insert(unit.clone(), value);
        value
    }

    // Recursive function to build up the map we're constructing. This function
    // memoizes all of its return values as it goes along.
    fn build<'a>(
        out: &'a mut HashMap<Unit, BuildScripts>,
        hidden: &mut HashMap<Unit, bool>,
        build_runner: &mut BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> CargoResult<&'a BuildScripts> {
        // Do a quick pre-flight check to see if we've already calculated the
        // set of dependencies.
        if out.contains_key(unit) {
            return Ok(&out[unit]);
        }

        // If there is a build script override, pre-fill the build output.
        if unit.mode.is_run_custom_build() {
            if let Some(links) = unit.pkg.manifest().links() {
                if let Some(output) = unit.links_overrides.get(links) {
                    let metadata = build_runner.get_run_build_script_metadata(unit);
                    build_runner.build_script_outputs.lock().unwrap().insert(
                        unit.pkg.package_id(),
                        metadata,
                        output.clone(),
                    );
                }
            }
        }

        let mut ret = BuildScripts::default();

        // If a package has a build script, add itself as something to inspect for linking.
        if !unit.target.is_custom_build() && unit.pkg.has_custom_build() {
            let script_metas = build_runner
                .find_build_script_metadatas(unit)
                .expect("has_custom_build should have RunCustomBuild");
            for script_meta in script_metas {
                add_to_link(&mut ret, unit.pkg.package_id(), script_meta);
            }
        }

        // We want to invoke the compiler deterministically to be cache-friendly
        // to rustc invocation caching schemes, so be sure to generate the same
        // set of build script dependency orderings via sorting the targets that
        // come out of the `Context`.
        let mut dependencies: Vec<Unit> = build_runner
            .scheduled_deps(unit)
            .iter()
            .map(|d| d.unit.clone())
            .collect();
        dependencies.sort_by_key(|u| u.pkg.package_id());

        if dependencies.is_empty() && unit.mode.is_run_custom_build() {
            ret.native_input = hidden_native_input(hidden, build_runner, unit);
        }
        for dep_unit in dependencies.iter() {
            let dep_scripts = build(out, hidden, build_runner, dep_unit)?;
            // Include transitive build dependencies and plugins as well as
            // direct -L arguments. A concurrent writer can install a folder
            // after planning, so don't condition this on observed freshness.
            ret.native_input |= dep_scripts.native_input
                || crate::shared_storage::build_cache::runs::native_output_candidate(dep_unit);

            if dep_unit.target.for_host() {
                ret.plugins.extend(dep_scripts.to_link.iter().cloned());
            } else if dep_unit.target.is_linkable() {
                for &(pkg, metadata) in dep_scripts.to_link.iter() {
                    add_to_link(&mut ret, pkg, metadata);
                }
            }
        }

        match out.entry(unit.clone()) {
            Entry::Vacant(entry) => Ok(entry.insert(ret)),
            Entry::Occupied(_) => panic!("cyclic dependencies in `build_map`"),
        }
    }

    // When adding an entry to 'to_link' we only actually push it on if the
    // script hasn't seen it yet (e.g., we don't push on duplicates).
    fn add_to_link(scripts: &mut BuildScripts, pkg: PackageId, metadata: UnitHash) {
        if scripts.seen_to_link.insert((pkg, metadata)) {
            scripts.to_link.push((pkg, metadata));
        }
    }
}

/// Load previous directives and retain the same parsed output for replay.
/// A busy run leaves its directives unknown until admission.
/// An override has no disk inputs. A missing or invalid output supplies no
/// directives and still carries its original error if replay is requested.
pub(super) fn read_previous_run(build_runner: &mut BuildRunner<'_, '_>, unit: &Unit) {
    // A concurrent writer can install a shared folder before admission.
    build_runner.may_use_shared_output |= build_runner.locks.keys().is_some();
    let Some(ScriptSnapshot { previous, deps }) = snapshot(build_runner, unit) else {
        build_runner
            .previous_runs
            .insert(unit.clone(), PreviousRun::Unavailable);
        return;
    };
    build_runner.previous_runs.insert(unit.clone(), previous);
    build_runner.may_use_shared_output |= deps.shared_out_dir.is_some();
    build_runner.build_explicit_deps.insert(unit.clone(), deps);
}

pub(super) struct ScriptSnapshot {
    pub(super) previous: PreviousRun,
    pub(super) deps: BuildDeps,
}

pub(super) fn snapshot(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<ScriptSnapshot> {
    let metadata = build_runner.get_run_build_script_metadata(unit);
    let overridden = build_runner
        .build_script_outputs
        .lock()
        .unwrap()
        .contains_key(metadata);
    if !overridden && build_runner.is_busy(unit) {
        return None;
    }
    let output = (!overridden).then(|| prev_build_output(UnitRead::require(build_runner, unit)));
    let stdout = build_runner
        .files()
        .build_script_run_dir(unit)
        .join("stdout");
    let deps = BuildDeps::new(&stdout, output.as_ref().and_then(|run| run.as_ref().ok()));
    let previous = output.map_or(PreviousRun::Overridden, PreviousRun::Observed);
    Some(ScriptSnapshot { previous, deps })
}

fn prev_build_output(read: UnitRead<'_, '_, '_>) -> CargoResult<BuildOutput> {
    let build_runner = read.runner();
    let unit = read.unit();
    let run_files = BuildScriptRunFiles::for_unit(build_runner, unit);
    let script_out_dir = build_runner.files().out_dir(unit);
    tracing::debug!(
        "reading previous build script output at {}",
        run_files.stdout.display()
    );
    let prev_script_out_dir = paths::read_bytes(&run_files.root_output)
        .and_then(|bytes| paths::bytes2path(&bytes))
        .unwrap_or_else(|_| script_out_dir.clone());

    // Parse exactly the directives we validated for a shared output.
    let stdout = paths::read_bytes(&run_files.stdout)?;
    // A permanent folder never moves with the build directory.
    let folders = Folders::of_user(build_runner.bcx.gctx);
    let shared_out_dir = if let Some(name) = folders.name(&prev_script_out_dir) {
        crate::shared_storage::build_cache::runs::check_previous(
            &folders,
            &name,
            &prev_script_out_dir,
            &run_files.root_output,
            &stdout,
        )?;
        Some(prev_script_out_dir.clone())
    } else {
        None
    };
    let output = BuildOutput::parse(
        &stdout,
        unit.pkg.library().map(|t| t.crate_name()),
        &unit.pkg.to_string(),
        &prev_script_out_dir,
        shared_out_dir.as_ref().unwrap_or(&script_out_dir),
        build_runner.bcx.gctx.nightly_features_allowed,
        unit.pkg.targets(),
        &unit.pkg.rust_version().cloned(),
    )?;
    Ok(BuildOutput {
        shared_out_dir,
        ..output
    })
}

impl BuildScriptOutputs {
    /// Inserts a new entry into the map.
    fn insert(&mut self, pkg_id: PackageId, metadata: UnitHash, parsed_output: BuildOutput) {
        match self.outputs.entry(metadata) {
            Entry::Vacant(entry) => {
                entry.insert(parsed_output);
            }
            Entry::Occupied(entry) => panic!(
                "build script output collision for {}/{}\n\
                old={:?}\nnew={:?}",
                pkg_id,
                metadata,
                entry.get(),
                parsed_output
            ),
        }
    }

    /// Returns `true` if the given key already exists.
    fn contains_key(&self, metadata: UnitHash) -> bool {
        self.outputs.contains_key(&metadata)
    }

    /// Gets the build output for the given key.
    pub fn get(&self, meta: UnitHash) -> Option<&BuildOutput> {
        self.outputs.get(&meta)
    }

    /// Returns an iterator over all entries.
    pub fn iter(&self) -> impl Iterator<Item = (&UnitHash, &BuildOutput)> {
        self.outputs.iter()
    }
}

/// Files with information about a running build script.
pub(super) struct BuildScriptRunFiles {
    /// The directory containing files related to running a build script.
    root: PathBuf,
    /// The stdout produced by the build script
    stdout: PathBuf,
    /// The stderr produced by the build script
    stderr: PathBuf,
    /// A file that contains the path to the `out` dir of the build script.
    /// This is used for detect if the directory was moved since the previous run.
    root_output: PathBuf,
}

impl BuildScriptRunFiles {
    fn read_for_check(path: &Path) -> Option<Vec<u8>> {
        use std::io::Read as _;

        let (file, len) = crate::shared_storage::open_regular_with_len(path).ok()?;
        if len > 4 << 20 {
            return None;
        }
        let mut bytes = Vec::with_capacity(len as usize);
        (file.take(len + 1).read_to_end(&mut bytes).ok()? as u64 == len).then_some(bytes)
    }

    /// The ordinary fresh-script path rewrites old output paths when a
    /// target tree moves. A compiled library can still embed the old value.
    pub(super) fn local_script_digest(&self, out: &Path) -> Option<blake3::Hash> {
        use std::io::{self, Read as _};

        const DOMAIN: &[u8] = b"cargo-check-local-script-v1";
        let recorded = Self::read_for_check(&self.root_output)?;
        if paths::path2bytes(out).ok()? != recorded {
            return None;
        }
        let mut hash = blake3::Hasher::new();
        hash.update(DOMAIN);
        hash.update(&(recorded.len() as u64).to_le_bytes());
        hash.update(&recorded);
        // A local native build can leave large logs. Stream them without
        // imposing the shared run's manifest size limit or buffering them.
        for path in [&self.stdout, &self.stderr] {
            let (file, len) = crate::shared_storage::open_regular_with_len(path).ok()?;
            hash.update(&len.to_le_bytes());
            if io::copy(&mut file.take(len.checked_add(1)?), &mut hash).ok()? != len {
                return None;
            }
        }
        Some(hash.finalize())
    }

    /// Bind the actual streams and directory that the compiler consumed.
    /// A pre-existing sealed folder can be installed without copying it.
    /// At publication compare that folder with the local run's manifest.
    pub(super) fn script_digest(
        &self,
        folders: &Folders,
        source: crate::shared_storage::build_cache::runs::ScriptFiles<'_>,
    ) -> Option<(blake3::Hash, PathBuf)> {
        use crate::shared_storage::build_cache::runs;

        let expected = source.expected();
        let path = Self::read_for_check(&self.root_output)?;
        let out = paths::bytes2path(&path).ok()?;
        let name = folders.name(&out)?;
        if name.has_parent() || !folders.installed(&name).ok()? {
            return None;
        }
        folders.check_user(&name, &self.root_output).ok()?;
        let stdout = Self::read_for_check(&self.stdout)?;
        if !Self::read_for_check(&self.stderr)?.is_empty()
            || expected.is_some_and(|run| run.stdout.as_bytes() != stdout || run.out != out)
        {
            return None;
        }
        let files = runs::verified_script_files(&out, source)?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"cargo-check-script-v1");
        hash.update(&(path.len() as u64).to_le_bytes());
        hash.update(&path);
        hash.update(&(stdout.len() as u64).to_le_bytes());
        hash.update(&stdout);
        hash.update(files.as_bytes());
        Some((hash.finalize(), out))
    }

    pub fn for_unit(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Self {
        Self::new(build_runner.files().build_script_run_dir(unit))
    }

    fn write(
        &self,
        stdout: &[u8],
        stderr: &[u8],
        out: &Path,
        timestamp: filetime::FileTime,
    ) -> CargoResult<()> {
        paths::write(&self.stdout, stdout)?;
        // Preserve detection of source edits made while executing or staging.
        paths::set_file_time_no_err(&self.stdout, timestamp);
        paths::write(&self.stderr, stderr)?;
        // A folder pin must identify this build's own regular record.
        // Never redirect a replacement through a symlink to another build.
        if self.root_output.is_symlink() {
            std::fs::remove_file(&self.root_output)?;
        }
        paths::write(&self.root_output, paths::path2bytes(out)?)?;
        Ok(())
    }

    fn new(root: PathBuf) -> Self {
        let stdout = root.join("stdout");
        let stderr = root.join("stderr");
        let root_output = root.join("root-output");
        Self {
            root,
            stdout,
            stderr,
            root_output,
        }
    }
}
