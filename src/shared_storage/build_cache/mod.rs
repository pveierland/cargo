//! Input identities for rustc invocations. The index key is deliberately
//! computable without constructing a command. Only the full request and the
//! predicates from the compiler's dep-info can authorize reuse.

mod admission;
pub(crate) use admission::EditHint;
#[cfg(target_os = "linux")]
mod authorship;
#[cfg(target_os = "linux")]
pub(crate) mod compiler_probe;
mod components;
#[cfg(target_os = "linux")]
mod compressed;
mod dependencies;
mod diagnostics;
pub(crate) use diagnostics::silent_build_report;
mod dwo;
mod effects;
pub(crate) mod environment;
mod external;
#[cfg(target_os = "linux")]
mod file_identity;
mod immutable;
pub(crate) mod lease;
mod links;
mod macro_contract;
pub(crate) mod macros;
#[cfg(target_os = "linux")]
mod memo;
mod native;
mod options;
mod pipeline;
mod prefetch;
#[cfg(target_os = "linux")]
mod program_mentions;
mod relocation;
pub(crate) mod report;
#[cfg(target_os = "linux")]
mod retained;
pub(crate) mod runs;
pub(crate) mod script;
mod searches;
mod sharing;
pub(crate) use sharing::local_packages;
mod stage;
pub(crate) use stage::RestoredReceipt;
mod toolchain;
mod verify;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::compiler::{BuildScriptOutputs, BuildScripts, DiagnosticWidth};
use cargo_util::collections::HashMap;
use cargo_util::{Observation, ProcessBuilder, paths};
use cargo_util_schemas::core::CrateType;
use cargo_util_schemas::manifest::TomlTrimPaths;
use serde::{Deserialize, Serialize};

use self::diagnostics::Diagnostics;
use self::report::{Miss, PublicationStatus};
use self::searches::Searches;
use super::folders::Folders;
use super::keys::{ContentHash, InputDigest, LookupKey, MacroInput, RootedPath};
use super::store::{Candidate, CandidateEnv, CandidateFile, LoadedManifest, Store, StoredFile};
use super::tier::Persistence;
use crate::compiler::build_environment::{BuildEnvironment, Recipient};
use crate::compiler::{BuildRunner, CompileMode, Unit, UnitIndex, fingerprint};
use crate::workspace::BuildCacheSharing;
use crate::{CargoResult, GlobalContext};

const GIT_LIBRARY_DOMAIN: &str = "cargo-git-library-v1";
const MACRO_PATHS: &str = "macro-observed-paths";
const MACRO_PATH_POLICY: &[u8] = b"read-only-sources";
const PATH_LIBRARY_DOMAIN: &str = "cargo-path-library-v1";
const REGISTRY_LIBRARY_DOMAIN: &str = "cargo-registry-library-v1";
const RUSTC_GENERATED_INPUTS_DOMAIN: &str = "rustc-generated-inputs-v1";
const RUSTC_REQUEST_DOMAIN: &str = "rustc-request-v1";
const WORKSPACE_LIBRARY_DOMAIN: &str = "cargo-workspace-library-v1";

/// Count decisions only when the worker installs a result or commits to
/// running the command. Speculative lookups and lease probes do neither.
#[derive(Default)]
pub(crate) struct Outcomes {
    hits: AtomicUsize,
    misses: AtomicUsize,
}

/// Correlate speculative I/O with command admission without exposing command
/// arguments, paths or environment values. One lookup can serve several jobs.
pub(crate) struct Admission<'a> {
    key: LookupKey,
    outcomes: &'a Outcomes,
}

impl Admission<'_> {
    pub(crate) fn hit(self, report: Option<&report::Measurement>) {
        if let Some(report) = report {
            report.decide(report::Decision::Installed);
        }
        self.outcomes.hits.fetch_add(1, Ordering::Relaxed);
        tracing::trace!(key = %self.key, "build cache installed");
    }

    pub(crate) fn miss(self, report: Option<&report::Measurement>, reason: report::Miss) {
        if let Some(report) = report {
            report.decide(report::Decision::Miss(reason));
        }
        self.outcomes.misses.fetch_add(1, Ordering::Relaxed);
        tracing::trace!(key = %self.key, "build cache executing");
    }
}

/// Policy for work spent sharing the results of `cargo check`.
/// This never changes what rustc is asked to compile.
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum CheckScope {
    #[default]
    All,
    Metadata,
    Dependencies,
}

#[derive(Default)]
struct CheckPolicy {
    scope: CheckScope,
    skip_runs: bool,
    minimum: std::time::Duration,
}

impl CheckPolicy {
    fn for_build(runner: &BuildRunner<'_, '_>) -> CargoResult<Self> {
        let bcx = runner.bcx;
        if !matches!(
            bcx.build_config.intent,
            crate::compiler::UserIntent::Check { .. }
        ) {
            return Ok(Self::default());
        }
        let scope = bcx
            .gctx
            .get::<Option<CheckScope>>(["build-cache", "check-scope"])?;
        let runs = bcx
            .gctx
            .get::<Option<bool>>(["build-cache", "check-script-runs"])?;
        let ms = bcx
            .gctx
            .get::<Option<u64>>(["build-cache", "check-min-ms"])?;
        Ok(Self {
            scope: scope.unwrap_or_default(),
            skip_runs: runs == Some(false),
            minimum: std::time::Duration::from_millis(ms.unwrap_or_default()),
        })
    }

    fn includes(&self, runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
        // Script runs and compilations have different costs. Preserving
        // reusable runs also keeps generated OUT_DIR inputs at their
        // recorded locations for consumers of metadata.
        if unit.mode.is_run_custom_build() {
            return !self.skip_runs;
        }
        match self.scope {
            CheckScope::All => true,
            CheckScope::Metadata => unit.mode.is_check(),
            CheckScope::Dependencies => unit.mode.is_check() && !runner.is_primary_package(unit),
        }
    }
}

pub(crate) struct UnitCache {
    check: CheckPolicy,
    history: bool,
    report: Option<Arc<report::Report>>,
    host_link_id: Option<String>,
    observe_links: bool,
    native_folders: super::tier::NativeFolders,
    immutable: immutable::ImmutableRoots,
    folders: Folders,
    virtual_paths: Option<Arc<crate::context::VirtualPaths>>,
    #[cfg(target_os = "linux")]
    physical_scanner: OnceLock<Arc<ArtifactScanner>>,
    compilations: Outcomes,
    scripts: Outcomes,
    persistence: Option<Persistence>,
    local_archives: bool,
    checksum_freshness: bool,
    /// Non-root units for which all local consumers use separate metadata.
    metadata_only: BTreeSet<UnitIndex>,
    /// Terminal development targets whose edits can stay in this build directory.
    edit_roots: Option<OnceLock<BTreeSet<UnitIndex>>>,
    publish_edits: Option<bool>,
    publication_wait: Option<std::time::Duration>,
    lookups: OnceLock<BTreeMap<UnitIndex, prefetch::Planned>>,
    store: Arc<Store>,
    toolchains: toolchain::Toolchains,
    /// Metadata readiness does not imply that all objects have been published.
    admission: std::sync::RwLock<pipeline::Attempt>,
    pipeline: Mutex<pipeline::Pipeline>,
    artifacts: dependencies::Artifacts,
    mentions: environment::Mentions,
    /// The variables that a compiler inherits from Cargo.
    environment: Arc<BuildEnvironment>,
    /// The variables that the `[env]` table adds.
    configured: Arc<HashMap<String, OsString>>,
    /// Exact command inputs for macros, including settings overridden by the caller.
    macro_environment: BTreeSet<String>,
    macro_contracts: macro_contract::Contracts,
    /// Variables configured as relative paths, excluding literals and inherited overrides.
    relative_environment: BTreeSet<String>,
    verification: Option<Arc<verify::Verification>>,
}

impl Drop for UnitCache {
    fn drop(&mut self) {
        tracing::debug!(
            compiler_hits = self.compilations.hits.load(Ordering::Relaxed),
            compiler_misses = self.compilations.misses.load(Ordering::Relaxed),
            script_hits = self.scripts.hits.load(Ordering::Relaxed),
            script_misses = self.scripts.misses.load(Ordering::Relaxed),
            "build cache summary"
        );
    }
}

impl UnitCache {
    pub(crate) fn includes_check_unit(&self, runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
        self.check.includes(runner, unit)
    }

    pub(crate) fn new(runner: &BuildRunner<'_, '_>) -> CargoResult<Option<Self>> {
        let gctx = runner.bcx.gctx;
        let publication_wait = super::tier::publication_wait(gctx)?;
        let Some(store) = gctx.shared_store().cloned() else {
            anyhow::ensure!(
                publication_wait.is_none(),
                "build cache unavailable for publication"
            );
            return Ok(None);
        };
        let check = CheckPolicy::for_build(runner)?;
        let folders = Folders::of_user(gctx);
        let native_folders = super::tier::native_folders(gctx)?;
        let persistence = Persistence::start(gctx, store.clone())?;
        let host_link_id = super::tier::host_link_id(gctx)?;
        let observe_links = super::tier::observe_links(gctx)?;
        let publish_edits = gctx.get(["build-cache", "publish-edits"])?;
        // Without a provider, recording a local result is the default even
        // after an edit. An offline or failed provider can also leave us
        // without a worker, so check the destination before opting in.
        let edit_roots = if persistence.is_some()
            || (publish_edits == Some(false)
                && observe_links
                && host_link_id.is_none()
                && super::tier::Destination::configured(gctx)?.is_none())
        {
            Some(OnceLock::new())
        } else {
            None
        };
        let local_archives = persistence.is_none()
            && gctx
                .get::<Option<bool>>(["build-cache", "local-archives"])?
                .unwrap_or(false)
            // A configured provider can be offline. It expects whole objects.
            && super::tier::Destination::configured(gctx)?.is_none();
        let configured = runner.compilation.guarded_env_config(false)?;
        let mut relative_environment = BTreeSet::new();
        // guarded_env_config includes the active output guard but omits
        // non-forced settings when an inherited value takes precedence.
        let mut macro_environment: BTreeSet<_> = configured.keys().cloned().collect();
        for (name, value) in gctx.get::<crate::context::EnvConfig>(["env"])? {
            if value.is_relative() && configured.contains_key(&name) {
                relative_environment.insert(name.clone());
            }
            macro_environment.insert(name);
        }
        if gctx.maps_output_env() && !gctx.build_environment()?.is_closed() {
            macro_environment.extend(
                [
                    "CARGO_TARGET_DIR",
                    "CARGO_BUILD_TARGET_DIR",
                    "CARGO_BUILD_BUILD_DIR",
                ]
                .map(String::from),
            );
        }
        Ok(Some(Self {
            check,
            macro_contracts: macro_contract::Contracts::load(gctx)?,
            history: gctx.cache_observer().is_some(),
            report: report::Report::enabled(gctx),
            host_link_id,
            observe_links,
            immutable: immutable::ImmutableRoots::configured(
                gctx,
                &folders,
                native_folders.enabled(),
            )?,
            native_folders,
            folders,
            virtual_paths: gctx.virtual_paths.clone(),
            #[cfg(target_os = "linux")]
            physical_scanner: OnceLock::new(),
            compilations: Outcomes::default(),
            scripts: Outcomes::default(),
            lookups: OnceLock::new(),
            publication_wait,
            edit_roots,
            persistence,
            local_archives,
            checksum_freshness: gctx.cli_unstable().checksum_freshness
                && gctx.build_config()?.fingerprint
                    == Some(crate::context::FingerprintMethod::Content),
            metadata_only: Self::metadata_only_dependencies(runner)?,
            publish_edits,
            store,
            toolchains: toolchain::Toolchains::default(),
            admission: Default::default(),
            pipeline: Mutex::default(),
            artifacts: dependencies::Artifacts::default(),
            mentions: environment::Mentions::default(),
            environment: gctx.build_environment()?.clone(),
            configured,
            macro_environment,
            relative_environment,
            verification: verify::Verification::new(gctx)?.map(Arc::new),
        }))
    }

    /// Unit indices can change while selecting an alternate Check graph.
    /// Do not bind edit policy until the graph is final. Exclusive retries
    /// keep the same indices.
    pub(crate) fn bind_edit_roots(&self, runner: &BuildRunner<'_, '_>) {
        if let Some(roots) = &self.edit_roots {
            roots.get_or_init(|| Self::edit_roots(runner));
        }
    }

    /// Restrict the entire graph, including transitive consumers. A direct
    /// metadata edge alone says nothing about a later final link. A local
    /// miss must be able to compile with exactly the same selection.
    fn metadata_only_dependencies(
        runner: &BuildRunner<'_, '_>,
    ) -> CargoResult<BTreeSet<UnitIndex>> {
        let bcx = runner.bcx;
        let config = &bcx.build_config;
        let unstable = bcx.gctx.cli_unstable();
        if bcx.gctx.virtual_paths.is_none()
            || !bcx
                .gctx
                .get::<Option<bool>>(["build-cache", "metadata-only-dependencies"])?
                .unwrap_or(false)
            || !matches!(config.intent, crate::compiler::UserIntent::Build)
            || config.emit_json()
            || config.export_dir.is_some()
            || config.primary_unit_rustc.is_some()
            || config.force_rebuild
            || config.compile_time_deps_only
            || config.sbom
            || unstable.shared_object_storage
            || unstable.binary_dep_depinfo
            || unstable.checksum_freshness
            || bcx.rustc().wrapper.is_some()
            || bcx.rustc().workspace_wrapper.is_some()
        {
            return Ok(BTreeSet::new());
        }
        let mut selected = BTreeSet::new();
        for (unit, deps) in bcx.unit_graph.iter() {
            if !matches!(Product::classify(runner, unit), Ok(Product::Library))
                || unit.is_std
                || unit.artifact.is_true()
                || unit.profile.codegen_backend.is_some()
                || !unit.profile.rustflags.is_empty()
                || !unit.rustflags.is_empty()
                || runner.compilation.target_linker(unit.kind).is_some()
                || bcx.extra_args_for(unit).is_some()
                || !deps
                    .iter()
                    .all(|edge| runner.only_requires_rmeta(unit, &edge.unit))
            {
                return Ok(BTreeSet::new());
            }
            if !bcx.roots.contains(unit) {
                selected.insert(bcx.unit_to_index[unit]);
            }
        }
        Ok(selected)
    }

    fn metadata_only(&self, unit: UnitIndex) -> bool {
        self.verification.is_none() && self.metadata_only.contains(&unit)
    }

    pub(crate) fn verifying(&self) -> bool {
        self.verification.is_some()
    }

    /// Report the comparisons of a build, including one that failed.
    pub(crate) fn report_verification(&self, gctx: &GlobalContext) -> CargoResult<()> {
        match &self.verification {
            Some(verification) => verification.summarize(gctx),
            None => Ok(()),
        }
    }

    pub(crate) fn finish(&self, gctx: &GlobalContext) -> CargoResult<()> {
        if let Some(wait) = self.publication_wait {
            let tier = self.persistence.as_ref().ok_or_else(|| {
                anyhow::anyhow!("storage.build-cache-wait requires an enabled storage destination")
            })?;
            gctx.with_publication_budget(wait, |remaining| {
                let started = std::time::Instant::now();
                if let Some(source) = gctx.active_source_cache() {
                    source.schedule(remaining);
                }
                tier.finish(remaining.saturating_sub(started.elapsed()))
            })?;
        }
        Ok(())
    }

    pub(crate) fn completed(&self, index: UnitIndex) {
        let first = self.complete_producer(index);
        if first
            && let Some(tier) = &self.persistence
            && let Some(plan) = self.lookups.get().and_then(|keys| keys.get(&index))
        {
            tier.completed(plan.key);
        }
    }

    pub(crate) fn cancel_prefetch(&self) {
        if let Some(tier) = &self.persistence {
            tier.cancel_prefetch();
        }
    }

    pub(crate) fn reset_attempt(&self) {
        self.cancel_prefetch();
        *self.pipeline.lock().unwrap() = pipeline::Pipeline::default();
        *self.admission.write().unwrap() = pipeline::Attempt::Active;
        self.artifacts.clear();
    }

    pub(crate) fn has_provider(&self) -> bool {
        self.persistence.is_some()
    }

    pub(crate) fn reading(&self, index: UnitIndex) -> Option<super::tier::ReadPhase> {
        let plan = self.lookups.get()?.get(&index)?;
        self.persistence.as_ref()?.reading(plan.key)
    }

    pub(crate) fn limit_library_waits(&self, until: Option<std::time::Instant>) {
        if let Some(tier) = &self.persistence {
            tier.limit_library_waits(until);
        }
    }

    pub(crate) fn runnable(&self, index: UnitIndex) {
        if let Some(tier) = &self.persistence
            && let Some(plan) = self.lookups.get().and_then(|keys| keys.get(&index))
        {
            tracing::trace!(?index, key = %plan.key, "build cache runnable");
            tier.prioritize(plan.key, plan.cost);
        }
    }

    pub(crate) fn prefetch(
        &self,
        runner: &BuildRunner<'_, '_>,
        units: &[Unit],
        priority: impl Fn(&Unit) -> usize,
    ) {
        if let Some(tier) = &self.persistence {
            // Inspection visits consumers first. A limited prefetch budget
            // is more useful to commands that can start immediately. Use
            // stable discovery order for equally expensive ready units.
            let costs = prefetch::priorities(runner, units, priority, self.virtual_paths.is_some());
            let (mut ready, mut waiting): (Vec<_>, Vec<_>) = units.iter().partition(|unit| {
                runner
                    .scheduled_deps(unit)
                    .iter()
                    .all(|dep| !costs.contains_key(&dep.unit))
            });
            for group in [&mut ready, &mut waiting] {
                group.sort_by_cached_key(|unit| {
                    // Code generation and linking are more expensive than
                    // metadata alone. Break dependency-cost ties only.
                    let work = if unit.mode.is_check() {
                        0
                    } else if unit.target.proc_macro() || unit.target.is_custom_build() {
                        2
                    } else {
                        1
                    };
                    std::cmp::Reverse((costs[*unit], work))
                });
            }
            let mut lookups = BTreeMap::new();
            let mut hints = BTreeMap::new();
            let mut archives = BTreeMap::new();
            let mut manifests = BTreeMap::new();
            let mut plan = |unit: &Unit| {
                let key = if let Ok(lookup) = lookup(runner, unit) {
                    if unit.profile.incremental && dwo::supported(unit, lookup.product) {
                        return None;
                    }
                    if lookup.product == Product::Executable
                        && self.virtual_paths.is_none()
                        && let Some(paths) = prefetch::ManifestPaths::new(runner, unit)
                    {
                        manifests.insert(lookup.key, paths);
                    }
                    if let Some(hint) = prefetch::Source::new(unit) {
                        hints.insert(lookup.key, hint);
                    }
                    lookup.key
                } else if let Some(recipe) = script::Recipe::prepare(runner, unit) {
                    recipe.lookup_key()
                } else {
                    let key = runs::Recipe::prepare(runner, unit)?.lookup_key();
                    if let Some(archive) =
                        super::tier::RegistryArchive::new(runner.bcx.gctx, &unit.pkg)
                    {
                        archives.insert(key, archive);
                    }
                    key
                };
                let cost = costs[unit]
                    .saturating_mul(2)
                    .saturating_add(if unit.mode.is_check() { 1 } else { 2 });
                lookups.insert(
                    runner.bcx.unit_to_index[unit],
                    prefetch::Planned { key, cost },
                );
                Some(key)
            };
            // Keep units without a lookup in the graph. A dirty prerequisite
            // can itself depend on a cacheable library.
            let ready_len = ready.len();
            let mut queue: Vec<_> = ready
                .into_iter()
                .chain(waiting)
                .map(|unit| (unit, plan(unit)))
                .collect();
            let (ready, waiting) = queue.split_at_mut(ready_len);
            if Persistence::fills_foreground(ready.iter().filter_map(|(_, key)| *key)) {
                prefetch::prioritize_native(runner, waiting);
            }
            let keys = queue.into_iter().filter_map(|(unit, key)| {
                let key = key?;
                tracing::trace!(target = %unit.target.name(), %key, "build cache lookup");
                Some(key)
            });
            let jobs = runner.bcx.build_config.jobs;
            // Apply the same user overrides as command preparation. A build
            // script could supply its own values, so leave those graphs to
            // the final command check. Windows names are case insensitive.
            let inherited = self.environment.variables(Recipient::Compiler).clone();
            // A single prefetch filter cannot represent two different
            // configurations. Let the actual command validate these jobs.
            let distinct_tests = self.environment.test_only().is_some();
            let overrides = runner
                .compilation
                .compiler_env_config(false)
                .ok()
                .filter(|values| {
                    (!cfg!(windows) || values.is_empty())
                        && !runner.bcx.unit_graph.keys().any(|unit| {
                            unit.mode.is_run_custom_build()
                                || distinct_tests && unit.mode.is_rustc_test()
                        })
                });
            // If a lookup key has several consumers, one full consumer
            // takes precedence over all the metadata-only ones.
            let mut metadata = BTreeSet::new();
            if !self.metadata_only.is_empty() {
                metadata.extend(lookups.values().map(|plan| plan.key));
                for (&index, plan) in &lookups {
                    if !self.metadata_only(index) {
                        metadata.remove(&plan.key);
                    }
                }
            }
            // Account for every consumer, including ones without path hints.
            if !manifests.is_empty() {
                for plan in lookups.values() {
                    if let Some(paths) = manifests.get_mut(&plan.key) {
                        paths.consumers += 1;
                    }
                }
            }
            let scripts = Arc::downgrade(&runner.build_script_outputs);
            tier.prefetch_matching(
                &self.store,
                keys,
                jobs,
                metadata,
                archives,
                move |key, candidate| {
                    overrides.as_ref().is_none_or(|values| {
                        matches_inherited_env(candidate, |name| {
                            values
                                .get(name)
                                .map(|value| value.as_os_str())
                                .or_else(|| inherited.get_env_os(name))
                                .map(|value| ContentHash::of_bytes(value.as_encoded_bytes()))
                        })
                    }) && hints
                        .get(&key)
                        .is_none_or(|source| source.matches(&candidate.files))
                        && manifests
                            .get(&key)
                            .is_none_or(|paths| paths.matches(&candidate.env, &scripts))
                },
            );
            let _ = self.lookups.set(lookups);
        }
    }
}

/// The first rule that excludes a unit. Avoid logging the command,
/// source paths or inherited environment when explaining a bypass.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Bypass {
    CacheDisabled,
    CheckScope,
    CheckScriptRuns,
    AuxiliaryOutput,
    ScriptPolicy,
    RequestRejected,
    UnsupportedCommand,
    /// Records of older clients name the setting that this one replaces.
    #[serde(alias = "excluded-package")]
    SharingPolicy,
    ExecutableLinkInputs,
    TargetKind,
    Primary,
    Dependencies,
    NativeLinks,
    HostLinkIdentity,
    UnverifiedLinker,
    HostPlatform,
    HostOutputLayout,
    HostDependency,
    OutputLayout,
    Wrapper,
    CompilerOptions,
    Incremental,
    Fingerprinting,
    RegistryChecksum,
    GitRevision,
    SourceUrl,
    UntrimmedPaths,
    PackageLayout,
    SourceKind,
}

struct Lookup {
    key: LookupKey,
    product: Product,
    linker: options::LinkerSelection,
    excluded: Vec<PathBuf>,
}

/// A coarse lookup needs no source reads or dependency observations.
fn lookup(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Result<Lookup, Bypass> {
    if runner
        .unit_cache
        .as_ref()
        .is_some_and(|cache| !cache.check.includes(runner, unit))
    {
        return Err(Bypass::CheckScope);
    }
    if sharing::policy(runner, unit) == BuildCacheSharing::Local {
        return Err(Bypass::SharingPolicy);
    }
    let bcx = runner.bcx;
    let compiler = bcx.rustc();
    let id = unit.pkg.package_id();
    let product = Product::classify(runner, unit)?;
    if unit.pkg.manifest().metabuild().is_some() || unit.artifact.is_true() || unit.is_std {
        return Err(Bypass::TargetKind);
    }
    // A mandatory root invocation or primary compiler override (such
    // as the fix proxy) can have effects beyond the compiler outputs.
    let primary = runner.is_primary_package(unit);
    let root = bcx.roots.contains(unit);
    if (primary && bcx.build_config.primary_unit_rustc.is_some())
        || (root && bcx.build_config.force_rebuild)
        || ((primary || root) && !bcx.ws.is_member(&unit.pkg))
    {
        return Err(Bypass::Primary);
    }
    let mut loads_macros = false;
    for dep in dependencies::producers(runner, unit).ok_or(Bypass::Dependencies)? {
        loads_macros |= dep.target.proc_macro();
        // Reject native links and custom code generation throughout the graph.
        // Script directives and generated files are checked at request time.
        if product.is_linked()
            && ((dep.mode != CompileMode::Build && !dep.mode.is_run_custom_build())
                || options::classify(dep).is_none()
                || dep.profile.codegen_backend.is_some()
                || (dep.profile.debuginfo.is_turned_on()
                    && dep
                        .profile
                        .split_debuginfo
                        .is_some_and(|mode| mode.as_str() != "off"))
                || (dep.profile.debuginfo.is_turned_on()
                    && !matches!(dep.profile.trim_paths, TomlTrimPaths::All)
                    && !virtual_source(runner, dep))
                || runner.bcx.extra_args_for(dep).is_some())
        {
            return Err(Bypass::HostDependency);
        }
    }
    // Cargo runs the workspace wrapper for members only. Clippy uses it, and
    // its dependencies are ordinary compilations.
    if compiler.wrapper.is_some()
        || (compiler.workspace_wrapper.is_some() && bcx.ws.is_member(&unit.pkg))
    {
        return Err(Bypass::Wrapper);
    }
    let linker = options::classify(unit).ok_or(Bypass::CompilerOptions)?;
    if unit.profile.codegen_backend.is_some() || bcx.extra_args_for(unit).is_some() {
        return Err(Bypass::CompilerOptions);
    }
    if bcx.gctx.cli_unstable().binary_dep_depinfo {
        return Err(Bypass::Fingerprinting);
    }
    let mut excluded = Vec::new();
    let mut key = if id.source_id().is_registry() {
        super::source::identity(&id.source_id()).ok_or(Bypass::SourceUrl)?;
        let mut key = KeyHasher::new(REGISTRY_LIBRARY_DOMAIN);
        key.str_field("package", &id.to_string());
        key.str_field("source", id.source_id().url().as_str());
        key.str_field(
            "checksum",
            unit.pkg
                .summary()
                .checksum()
                .ok_or(Bypass::RegistryChecksum)?,
        );
        key
    } else if id.source_id().is_git()
        && (matches!(unit.profile.trim_paths, TomlTrimPaths::All) || virtual_source(runner, unit))
    {
        // The checkout name and remapped paths use abbreviated object IDs.
        // Always key the full revision resolved for this package.
        let revision = id
            .source_id()
            .precise_git_fragment()
            .ok_or(Bypass::GitRevision)?;
        if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Bypass::GitRevision);
        }
        let source = id.source_id();
        let remote = super::source::identity(&source).ok_or(Bypass::SourceUrl)?;
        let mut key = KeyHasher::new(GIT_LIBRARY_DOMAIN);
        key.str_field("source", remote);
        key.str_field("revision", revision);
        key.str_field("name", &id.name());
        key.str_field("version", &id.version().to_string());
        key
    } else if id.source_id().is_path() {
        // With object-only trimming rustc can retain absolute paths in
        // metadata and debug sections. Bind both the package and the
        // working directory even if the source argument is relative.
        match unit.profile.trim_paths {
            TomlTrimPaths::All => {}
            TomlTrimPaths::Object => {}
            TomlTrimPaths::None if virtual_source(runner, unit) => {}
            _ => return Err(Bypass::UntrimmedPaths),
        }
        let root = unit.pkg.root();
        let member = root.strip_prefix(bcx.ws.root()).ok();
        // Only omit actual output directories, never a common ancestor.
        // A compiler read below one cannot be published because dep-info
        // must resolve every file to a digest in the package snapshot.
        for path in [bcx.ws.build_dir(), bcx.ws.target_dir()] {
            // A bind mount does not remove the original directory from
            // the package tree. Exclude that spelling just as on the host.
            let path = path.into_path_unlocked();
            let path = bcx.gctx.host_path(&path);
            let path = bcx.gctx.workspace_path(&path);
            if path.starts_with(root) {
                // Snapshot capture excluded the active output directories.
                // There is no alias for this output in the package tree.
                if bcx
                    .gctx
                    .virtual_paths
                    .as_ref()
                    .is_some_and(|layout| layout.immutable_source(root))
                    && matches!(path.try_exists(), Ok(false))
                {
                    continue;
                }
                if path.parent() != Some(root) {
                    return Err(Bypass::PackageLayout);
                }
                // For a standalone build script in a virtual workspace the
                // compiler writes to /cargo/build, distinct from this alias
                // under /cargo/source. Require an observation of compiler
                // reads through the omitted alias before sharing the binary.
                if product.is_host_tool()
                    && !(product == Product::BuildScript
                        && member.is_some()
                        && virtual_source(runner, unit)
                        && runner.unit_deps(unit).is_empty())
                {
                    return Err(Bypass::PackageLayout);
                }
                excluded.push(path.into_owned());
            }
        }
        let mut key = if member.is_some() {
            KeyHasher::new(WORKSPACE_LIBRARY_DOMAIN)
        } else {
            // Another workspace can build the package in its own directory.
            for path in cache_directories(root).ok_or(Bypass::PackageLayout)? {
                if product.is_host_tool() {
                    return Err(Bypass::PackageLayout);
                }
                if !excluded.contains(&path) {
                    excluded.push(path);
                }
            }
            KeyHasher::new(PATH_LIBRARY_DOMAIN)
        };
        key.str_field("name", &id.name());
        key.str_field("version", &id.version().to_string());
        // Cargo identifies a package outside by its name and version alone.
        if let Some(relative) = member {
            key.field("package", relative.as_os_str().as_encoded_bytes());
        }
        if product == Product::BuildScript && !excluded.is_empty() {
            key.field("observed-generator-outputs-v1", b"");
        }
        for path in &excluded {
            key.field("excluded", path.file_name().unwrap().as_encoded_bytes());
        }
        key
    } else {
        return Err(Bypass::SourceKind);
    };
    if product.is_linked() {
        // Neither the rustc command nor dep-info describes the full link.
        // A tool digest cannot identify startup objects, linker scripts or
        // the libraries of the system.
        let cache = runner.unit_cache.as_ref().ok_or(Bypass::HostLinkIdentity)?;
        if let Some(id) = &cache.host_link_id {
            key.str_field("host-link-id", id);
        } else if cache.observe_links {
            key.field("tracked-link-inputs-v1", b"");
        } else {
            return Err(Bypass::HostLinkIdentity);
        }
    }
    match product {
        Product::Library | Product::Metadata => {}
        Product::BuildScript => key.str_field("product", "build-script"),
        Product::Executable => key.str_field("product", "executable"),
        Product::ProcMacro => key.str_field("product", "proc-macro"),
    }
    key.str_field("version", &compiler.verbose_version);
    if unit.profile.incremental && dwo::supported(unit, product) {
        // A separate local index must never merge with a remote generation.
        key.field("local-unpacked-v1", b"");
    }
    if loads_macros {
        // Older clients cannot decode a MacroPath predicate. Keep those
        // entries out of their indexes as well as their request domain.
        key.field(MACRO_PATHS, MACRO_PATH_POLICY);
    }
    key.str_field("unit", &runner.files().metadata(unit).unit_id().to_string());
    Ok(Lookup {
        key: key.finish_key(),
        product,
        linker,
        excluded,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Product {
    Library,
    Metadata,
    BuildScript,
    ProcMacro,
    /// An application, an example, a test or a benchmark.
    Executable,
}

/// These package names and build paths are part of the unit identity even
/// without trim-paths. An arbitrary external path still needs trimming.
fn virtual_source(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    runner
        .bcx
        .gctx
        .virtual_paths
        .as_ref()
        .is_some_and(|layout| layout.mapped_source(unit.pkg.root()))
}

impl Product {
    /// Whether Cargo runs or loads the result while it builds other units.
    fn is_host_tool(self) -> bool {
        matches!(self, Self::BuildScript | Self::ProcMacro)
    }

    /// Whether the compiler runs a linker.
    fn is_linked(self) -> bool {
        self.is_host_tool() || self == Self::Executable
    }

    fn classify(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Result<Self, Bypass> {
        // Check emits only metadata and dep-info for every crate type, even
        // for a test harness or executable. The full request distinguishes
        // --test and crate types.
        if unit.mode.is_check() {
            return Ok(Self::Metadata);
        }
        if unit.mode == CompileMode::Build
            && unit.target.is_lib()
            && matches!(
                unit.target.rustc_crate_types().as_slice(),
                [CrateType::Lib | CrateType::Rlib]
            )
        {
            // DWARF skeletons can reference loose .dwo files next to an
            // rlib even when rustc includes copies in the archive. Apple
            // targets instead use object files in the archive directly.
            if unit.profile.debuginfo.is_turned_on()
                && let Some(split) = unit.profile.split_debuginfo
                && split.as_str() == "unpacked"
                && runner
                    .bcx
                    .target_data
                    .info(unit.kind)
                    .supports_debuginfo_split(split)
                && !cargo_platform::CfgExpr::matches_key(
                    r#"cfg(target_vendor = "apple")"#,
                    runner.bcx.target_data.cfg(unit.kind),
                )
            {
                return Err(Bypass::HostOutputLayout);
            }
            return Ok(Self::Library);
        }
        let product = if unit.target.is_custom_build() {
            Self::BuildScript
        } else if unit.target.proc_macro()
            && matches!(
                unit.target.rustc_crate_types().as_slice(),
                [CrateType::ProcMacro]
            )
        {
            Self::ProcMacro
        } else if unit.mode.is_rustc_test() || unit.target.is_executable() {
            if !runner
                .unit_cache
                .as_ref()
                .is_some_and(|cache| cache.observe_links || cache.host_link_id.is_some())
            {
                return Err(Bypass::ExecutableLinkInputs);
            }
            Self::Executable
        } else {
            return Err(Bypass::TargetKind);
        };
        // The link identity describes the native libraries of the host.
        const SUPPORTED: &str = "x86_64-unknown-linux-gnu";
        let host = runner.bcx.rustc().host.as_str();
        let is_native = if product.is_host_tool() {
            unit.mode == CompileMode::Build && unit.kind.is_host()
        } else {
            runner.bcx.target_data.short_name(&unit.kind) == host
        };
        if !is_native || host != SUPPORTED {
            return Err(Bypass::HostPlatform);
        }
        // Only a trimmed executable can carry a checked set of loose GNU
        // split DWARF files. Its dependencies must not need such companions.
        if unit.profile.rpath
            || (unit.profile.debuginfo.is_turned_on()
                && unit
                    .profile
                    .split_debuginfo
                    .is_some_and(|mode| mode.as_str() != "off")
                && !dwo::supported(unit, product))
        {
            return Err(Bypass::HostOutputLayout);
        }
        if !matches!(unit.profile.trim_paths, TomlTrimPaths::All) && !virtual_source(runner, unit) {
            return Err(Bypass::UntrimmedPaths);
        }
        Ok(product)
    }

    fn accepts(self, unit: &Unit, name: &Path) -> bool {
        match self {
            Self::Metadata => name.extension().is_some_and(|ext| ext == "rmeta"),
            Self::Library => matches!(
                name.extension().and_then(|ext| ext.to_str()),
                Some("rlib" | "rmeta")
            ),
            Self::ProcMacro => name.extension().is_some_and(|ext| ext == "so"),
            Self::BuildScript => name == Path::new(unit.target.crate_name().as_str()),
            Self::Executable => name.extension().is_none(),
        }
    }
}

pub(crate) struct Recipe {
    unit: UnitIndex,
    /// A storage choice only. Never changes the compiler request or output.
    local_archive: bool,
    isolated: Option<Arc<crate::context::LibraryInputs>>,
    excluded: Vec<PathBuf>,
    product: Product,
    linker: options::LinkerSelection,
    cache: Arc<UnitCache>,
    key: LookupKey,
    package: PathBuf,
    /// The location of the package without links, which rustc can record.
    resolved_package: PathBuf,
    registry: bool,
    links: Option<SourceLinks>,
    /// The workspace, or the package itself if it is outside.
    cwd: PathBuf,
    /// The invoking workspace, including when rustc runs in a dependency.
    workspace: PathBuf,
    /// Set when hashing the effective environment, after script overrides.
    relocated_workspace: bool,
    /// Common to every macro in the verified dependency snapshot.
    macro_contract: Option<Box<macro_contract::Contract>>,
    dependencies: dependencies::Inputs,
    /// Rustc's private incremental state never enters the cached outputs.
    incremental: Option<PathBuf>,
    source: PathBuf,
    build: PathBuf,
    output: PathBuf,
    outputs: BTreeSet<PathBuf>,
    unpacked: bool,
    sysroot: PathBuf,
    target_libdir: PathBuf,
    trim: TomlTrimPaths,
    messages: PathBuf,
    diagnostic_width: Option<DiagnosticWidth>,
}

impl Recipe {
    /// The message cache lives in the unit's fingerprint directory. Cargo
    /// creates it before running the unit and keeps it separate from rustc's
    /// output and incremental directories. Creating a temporary directory
    /// directly in the build root would change its ctime under scripts
    /// resolving OUT_DIR, preventing them from sharing their result.
    fn scratch_parent(&self) -> &Path {
        self.messages.parent().expect("unit fingerprint directory")
    }

    /// An immutable registry package may embed its own source path, e.g.
    /// via C's __FILE__ or Rust's env!("CARGO_MANIFEST_DIR"). Keep such
    /// results in a separate local index for this exact pair of spellings.
    /// A relocated workspace must still be absent from every output.
    fn local_registry_key(&self) -> Option<LookupKey> {
        if !self.registry
            || self.cache.virtual_paths.is_some()
            || self.cwd != self.package
            || !matches!(self.trim, TomlTrimPaths::All)
        {
            return None;
        }
        let mut hash = KeyHasher::new("local-registry-index-v1");
        hash.hash_field("index", b"", self.key.as_hash());
        hash.field("package", self.package.as_os_str().as_encoded_bytes());
        hash.field(
            "resolved",
            self.resolved_package.as_os_str().as_encoded_bytes(),
        );
        Some(hash.finish_key())
    }

    pub(crate) fn prepare(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Result<Self, Bypass> {
        let cache = runner.unit_cache.clone().ok_or_else(|| {
            if runner.bcx.gctx.cli_unstable().build_cache {
                Bypass::UnsupportedCommand
            } else {
                Bypass::CacheDisabled
            }
        })?;
        let lookup = lookup(runner, unit).and_then(|lookup| {
            Self::from_lookup(runner, unit, cache, lookup).ok_or(Bypass::OutputLayout)
        });
        match lookup {
            Ok(recipe) => {
                tracing::trace!(key = %recipe.key, package = %unit.pkg.name(), target = %unit.target.name(), mode = ?unit.mode, kind = ?unit.target.kind(), "build cache eligible");
                Ok(recipe)
            }
            Err(reason) => {
                tracing::trace!(?reason, package = %unit.pkg.name(), target = %unit.target.name(), mode = ?unit.mode, kind = ?unit.target.kind(), "build cache bypass");
                Err(reason)
            }
        }
    }

    fn from_lookup(
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        cache: Arc<UnitCache>,
        lookup: Lookup,
    ) -> Option<Self> {
        let Lookup {
            key,
            product,
            linker,
            mut excluded,
        } = lookup;
        let output = runner.files().output_dir(unit);
        let mut outputs = BTreeSet::new();
        for file in &*runner.outputs(unit).ok()? {
            // Cargo writes these independently from the current path mappings.
            if file.flavor == crate::compiler::FileFlavor::Unremap {
                continue;
            }
            // The target description lists a possible .dwp companion
            // even with split debuginfo disabled.
            if product.is_linked() && file.flavor == crate::compiler::FileFlavor::DebugInfo {
                continue;
            }
            let name = file.path.strip_prefix(&output).ok()?;
            if name.components().count() != 1 || !product.accepts(unit, name) {
                return None;
            }
            outputs.insert(name.to_owned());
        }
        if outputs.is_empty() {
            return None;
        }
        let (source, cwd) = crate::util::path_args(runner.bcx.ws, unit);
        let workspace = runner.bcx.ws.root();
        let base = if unit.pkg.root().starts_with(workspace) {
            workspace
        } else {
            unit.pkg.root()
        };
        if unit.is_local() && cwd != base {
            return None;
        }
        // A Git package may be nested below the checkout. Resolve
        // relative links against the repository, not the package root.
        let links = if unit.pkg.package_id().source_id().is_git() {
            let base = runner.bcx.gctx.git_checkouts_path().into_path_unlocked();
            let mut parts = unit.pkg.root().strip_prefix(&base).ok()?.iter();
            Some(SourceLinks::Git(
                base.join(parts.next()?).join(parts.next()?),
            ))
        } else if cfg!(unix) && unit.is_local() && unit.pkg.root().starts_with(workspace) {
            let gctx = runner.bcx.gctx;
            let source_path =
                |path: PathBuf| gctx.workspace_path(&gctx.host_path(&path)).into_owned();
            // Keep the link in the package snapshot but omit the actual Cargo
            // output directory. Both names must pass the same input checks.
            let mut outputs = BTreeMap::new();
            if !product.is_host_tool() && cache.virtual_paths.is_none() {
                for path in &excluded {
                    if path.is_symlink() {
                        let target = output_sibling(unit.pkg.root(), &path.read_link().ok()?)?;
                        outputs.insert(path.clone(), target);
                    }
                }
                for target in outputs.values() {
                    if !excluded.contains(target) {
                        excluded.push(target.clone());
                    }
                }
            }
            Some(SourceLinks::Workspace {
                outputs,
                root: workspace.to_owned(),
                build: source_path(runner.bcx.ws.build_dir().into_path_unlocked()),
                target: source_path(runner.bcx.ws.target_dir().into_path_unlocked()),
            })
        } else {
            None
        };
        Some(Self {
            unit: runner.bcx.unit_to_index[unit],
            isolated: cache
                .virtual_paths
                .as_ref()
                .and_then(|paths| paths.isolated_check(runner, unit)),
            links,
            incremental: unit
                .profile
                .incremental
                .then(|| runner.files().incremental_dir(unit).to_owned()),
            product,
            linker,
            excluded,
            dependencies: dependencies::Inputs::prepare(runner, unit, product)?,
            cwd,
            workspace: workspace.to_owned(),
            relocated_workspace: false,
            macro_contract: None,
            // Retain the virtual layout's existing coverage. On physical
            // paths focus on edited members, where several large archives
            // can share codegen objects between revisions.
            local_archive: cache.local_archives
                && product == Product::Library
                && (cache.virtual_paths.is_some() || runner.bcx.ws.is_member(&unit.pkg)),
            cache,
            outputs,
            unpacked: dwo::supported(unit, product),
            key,
            package: unit.pkg.root().to_owned(),
            resolved_package: unit.pkg.root().canonicalize().ok()?,
            registry: unit.pkg.package_id().source_id().is_registry(),
            source,
            build: runner.bcx.ws.build_dir().into_path_unlocked(),
            output,
            sysroot: runner.bcx.target_data.info(unit.kind).sysroot.clone(),
            target_libdir: runner
                .bcx
                .target_data
                .info(unit.kind)
                .sysroot_target_libdir
                .clone(),
            trim: unit.profile.trim_paths.clone(),
            diagnostic_width: None,
            messages: runner.files().message_cache_path(unit),
        })
    }

    /// Cover the search paths that build scripts add to the command.
    pub(crate) fn add_search_paths(
        &mut self,
        build_scripts: &BuildScripts,
        outputs: &BuildScriptOutputs,
    ) -> Result<(), Bypass> {
        let locations = self.dependencies.native_locations(outputs);
        for (_, metadata) in &build_scripts.to_link {
            let output = outputs.get(*metadata).ok_or(Bypass::NativeLinks)?;
            for path in &output.library_paths {
                (self.dependencies.native).insert(
                    path,
                    self.product,
                    &self.build,
                    &self.cache.immutable,
                    &self.cache.folders,
                    &locations,
                )?;
            }
        }
        Ok(())
    }

    /// A retained test can commit to a private rebuild before there is
    /// a complete request. Report this miss here and return `Ok(None)`.
    pub(crate) fn request(
        mut self,
        cmd: &ProcessBuilder,
        width: Option<DiagnosticWidth>,
        has_seed_plan: bool,
        mode: CompileMode,
        measurement: Option<&report::Measurement>,
    ) -> Result<Option<Request>, Bypass> {
        // Reverts may find every original companion still in place. Keep
        // seed validation and virtual layouts on their existing paths.
        let retained_debug = !has_seed_plan && self.occupied_debug_output();
        if retained_debug
            && (!mode.is_rustc_test()
                || self.incremental.is_none()
                || self.cache.virtual_paths.is_some())
        {
            return Err(Bypass::HostOutputLayout);
        }
        self.diagnostic_width = width;
        let key = self.key;
        let request = self.prepare_request(cmd, retained_debug, measurement);
        if let Err(reason) = &request {
            tracing::trace!(%key, ?reason, "build cache request rejected");
        }
        request
    }

    fn metadata_only(&self) -> bool {
        self.cache.metadata_only(self.unit)
            && self
                .outputs
                .iter()
                .any(|p| p.extension() == Some(OsStr::new("rlib")))
            && self.product == Product::Library
            && self
                .outputs
                .iter()
                .any(|p| p.extension() == Some(OsStr::new("rmeta")))
    }

    fn storage(&self) -> &Path {
        &self.cache.store.layout.root
    }

    fn hash_compiler_environment(
        &self,
        hash: &mut KeyHasher,
        cmd: &ProcessBuilder,
    ) -> Option<bool> {
        // Other environment reads are reported in dep-info by env!/option_env!.
        for key in environment::COMPILER_ENVIRONMENT {
            let value = cmd.get_env(key);
            hash.opt_str_field(
                "env",
                key,
                match &value {
                    Some(v) => Some(v.to_str()?),
                    None => None,
                },
            );
        }
        self.hash_visible_environment(hash, cmd)
    }

    fn occupied_debug_output(&self) -> bool {
        self.unpacked
            && match fs::read_dir(&self.output) {
                Ok(mut entries) => entries.next().is_some(),
                Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            }
    }

    fn prepare_request(
        mut self,
        cmd: &ProcessBuilder,
        retained_debug: bool,
        measurement: Option<&report::Measurement>,
    ) -> Result<Option<Request>, Bypass> {
        let rejected = Bypass::RequestRejected;
        if cmd.get_cwd().ok_or(rejected)? != self.cwd
            || self.output.to_str().ok_or(rejected)?.contains(['\n', '\r'])
            || self
                .package
                .to_str()
                .ok_or(rejected)?
                .contains(['\n', '\r', '='])
        {
            return Err(rejected);
        }
        // A retained incremental test can only restore from its local
        // index. Use it to rule out edits, never to admit a hit. A
        // plausible revert reads the live index again after preparation.
        let mut snapshot = None;
        if retained_debug && !self.registry && self.isolated.is_none() {
            let candidates = self.cache.store.read_index(self.key).candidates;
            if !candidates.is_empty() {
                let sources = package_snapshot(&self.package, &self.excluded, self.links.as_ref())
                    .ok_or(rejected)?;
                if dwo::sources_changed(&sources, &candidates) {
                    // A bad observed linker is a configuration bypass even
                    // when a source edit independently prevents reuse.
                    if self.observes_link() {
                        tracing::trace!(key = %self.key, "verifying linker before rejecting retained debug candidate");
                        hash_linker(&mut KeyHasher::new(RUSTC_REQUEST_DOMAIN), cmd, &self)
                            .ok_or(Bypass::UnverifiedLinker)?;
                    }
                    tracing::trace!(key = %self.key, "early retained debug miss");
                    Admission {
                        key: self.key,
                        outcomes: &self.cache.compilations,
                    }
                    .miss(measurement, Miss::SourceMismatch);
                    if let Some(report) = measurement {
                        report
                            .publication
                            .set(Some(PublicationStatus::OutputLayout));
                    }
                    return Ok(None);
                }
                snapshot = Some(sources);
            }
        }
        self.dependencies.resolve_private(&self.cache);
        let Some(mut dependencies) = self.dependencies.snapshot(&self.cache) else {
            tracing::trace!("build cache bypass: dependency inputs not ready");
            return Err(rejected);
        };
        let compiler = self
            .cache
            .toolchains
            .digest(
                cmd,
                &self.sysroot,
                &self.target_libdir,
                &self.cache.store.layout.root,
            )
            .ok_or(rejected)?;
        let mut hash = KeyHasher::new(RUSTC_REQUEST_DOMAIN);
        if self.unpacked {
            hash.field(
                "unpacked-output-v1",
                self.output
                    .strip_prefix(&self.build)
                    .map_err(|_| rejected)?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        }
        hash.hash_field("index", b"", self.key.as_hash());
        hash.hash_field("compiler", b"", compiler);
        if !self.dependencies.is_empty() {
            hash.hash_field("dependencies", b"", dependencies.digest);
        }
        let dependency_key = hash.checkpoint();
        hash_arguments(&mut hash, cmd, &self).ok_or(rejected)?;
        let arguments = hash.checkpoint();
        if self.product.is_linked() {
            hash_linker(&mut hash, cmd, &self).ok_or(if self.observes_link() {
                Bypass::UnverifiedLinker
            } else {
                rejected
            })?;
        }
        let linker = hash.checkpoint();
        if self.accepts_contracts() {
            self.macro_contract = dependencies.macro_contract.take();
        }
        self.relocated_workspace = self
            .hash_compiler_environment(&mut hash, cmd)
            .ok_or(rejected)?;
        let environment = hash.checkpoint();
        for name in &self.outputs {
            hash.field("output", name.as_os_str().as_encoded_bytes());
        }
        let sources = if let Some(observed) = &self.isolated
            && let Some(entry) = &observed.frozen_root
        {
            if !unambiguous_modules(&self.excluded)
                || self.excluded.iter().any(|dir| {
                    observed
                        .files
                        .keys()
                        .any(|file| self.package.join(file).starts_with(dir))
                })
            {
                return Err(rejected);
            }
            hash.field(
                "virtual-check-closure-v4",
                entry.as_os_str().as_encoded_bytes(),
            );
            PackageSources {
                files: observed.files.clone(),
                frozen_root: Some(entry.clone()),
                ..Default::default()
            }
        } else {
            let sources = snapshot
                .or_else(|| package_snapshot(&self.package, &self.excluded, self.links.as_ref()))
                .ok_or(rejected)?;
            if let Some(observed) = &self.isolated {
                for (path, digest) in &observed.files {
                    if sources.files.get(path) != Some(digest) || sources.links.contains_key(path) {
                        return Err(rejected);
                    }
                    hash.hash_field(
                        "virtual-library-source-v3",
                        path.as_os_str().as_encoded_bytes(),
                        *digest,
                    );
                }
            } else if let Some(layout) = &self.cache.virtual_paths {
                for (path, digest) in layout.snapshots() {
                    hash.field("snapshot", path.as_os_str().as_encoded_bytes());
                    hash.str_field("digest", digest);
                }
            }
            sources
        };
        for (path, target) in &sources.links {
            hash.field("symlink", path.as_os_str().as_encoded_bytes());
            hash.field("target", target.as_encoded_bytes());
        }
        for (path, alias) in &sources.directory_links {
            hash.field("directory-link", path.as_os_str().as_encoded_bytes());
            hash.field("target", alias.target.as_encoded_bytes());
            if let Some(missing) = &alias.missing {
                hash.field("first-missing", missing.as_os_str().as_encoded_bytes());
            }
        }
        for (path, digest) in &sources.files {
            hash.hash_field("source", path.as_os_str().as_encoded_bytes(), *digest);
        }
        let digest = hash.finish_hash();
        // rustc randomizes part of the companion name for incremental
        // codegen. Independent producers would withdraw each other's
        // executable, even when all inputs match. Keep one local writer
        // from lookup to index publication, even when a local source tree
        // exceeds the scheduler's advisory evidence budget.
        let local_turn = if self.unpacked && self.incremental.is_some() && !retained_debug {
            lease::try_unpacked(&self.cache.store.layout.leases, digest)
        } else {
            None
        };
        Ok(Some(Request {
            retained_debug,
            local_turn,
            build_alias: None,
            components: components::Components {
                compiler,
                dependencies: dependency_key,
                arguments,
                linker,
                environment,
                sources: digest,
            },
            dependencies,
            recipe: self,
            digest,
            sources,
        }))
    }
}

// Normalize only complete arguments in positions controlled by Cargo. Literal
// user strings cannot collide with a path by spelling a replacement token.
fn identity_arguments<'a>(
    cmd: &'a ProcessBuilder,
    recipe: &'a Recipe,
) -> impl Iterator<Item = &'a std::ffi::OsString> {
    // The width only affects how the compiler wraps its messages. A replay
    // within a worktree does not depend on it either.
    cmd.get_args().enumerate().filter_map(|(position, arg)| {
        (!recipe
            .diagnostic_width
            .as_ref()
            .is_some_and(|width| width.matches(position, arg)))
        .then_some(arg)
    })
}

fn hash_arguments(hash: &mut KeyHasher, cmd: &ProcessBuilder, recipe: &Recipe) -> Option<()> {
    let mut args = identity_arguments(cmd, recipe).peekable();
    let macro_linker = !recipe.product.is_linked() && !recipe.dependencies.macros().is_empty();
    if macro_linker {
        // Older requests omitted the linker even when present. Separate
        // those entries from today's requests without a configured linker.
        hash.field("macro-linker-argument-v1", b"");
    }
    // The names that replace the locations of the package in the outputs.
    let mut mapped = BTreeSet::new();
    let mut aliases = BTreeSet::new();
    let mut incremental = recipe.incremental.as_deref();
    while let Some(arg) = args.next() {
        let value = arg.to_str()?;
        if value == "--cfg" {
            // A literal cfg such as `linker="foo"` must not be treated as
            // a linker selection or normalized as a source path.
            let cfg = args.next()?.to_str()?;
            if cfg.starts_with('@') {
                return None;
            }
            hash.str_field("arg", value);
            hash.str_field("arg", cfg);
        } else if value == "-C"
            && !recipe.product.is_linked()
            && let Some(option) = args.next_if(|option| selects_linker(option))
        {
            // rustc writes metadata and archives without invoking a linker,
            // but a procedural macro can read its exact argument from argv.
            if macro_linker {
                hash.field("linker-argument", option.as_encoded_bytes());
            }
        } else if let Some(dir) = value.strip_prefix("incremental=") {
            // Only the exact directory chosen by Cargo may vary. The
            // compiler will validate its own session on the next local edit.
            if Path::new(dir) != incremental.take()? {
                return None;
            }
            hash.field("incremental", b"");
        } else if value == "--out-dir" {
            if Path::new(args.next()?) != recipe.output {
                return None;
            }
            hash.field("out-dir", b"");
        } else if value == "--extern" {
            let value = args.next()?.to_str()?;
            // Cargo injects this sysroot crate for a macro package.
            if value == "proc_macro" {
                hash.str_field("sysroot-extern", value);
                continue;
            }
            let (name, path) = value.split_once('=')?;
            let path = Path::new(path);
            if !recipe.dependencies.contains(path) {
                return None;
            }
            hash.str_field("extern", name);
            hash.field(
                "artifact",
                path.strip_prefix(&recipe.build)
                    .ok()?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if value == "-L" {
            let path = args.next()?.to_str()?;
            if let Some(path) = path.strip_prefix("native=") {
                let identity = recipe.dependencies.native.identity(Path::new(path))?;
                hash.field("native", identity.as_os_str().as_encoded_bytes());
                continue;
            }
            let path = Path::new(path.strip_prefix("dependency=")?);
            hash.field(
                "dependency",
                path.strip_prefix(&recipe.build)
                    .ok()?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if Path::new(arg) == recipe.source {
            let source = recipe.cwd.join(&recipe.source);
            hash.field(
                "input",
                source
                    .strip_prefix(&recipe.package)
                    .ok()?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if let Some(rule) = value.strip_prefix("--remap-path-prefix=") {
            let (from, to) = rule.rsplit_once('=')?;
            let from = Path::new(from);
            let is_portable = |package: &Path| {
                to.starts_with("/cargo/registry/")
                    || to.starts_with("/cargo/git/")
                    || (from == package && to.starts_with("/cargo/deps/"))
                    || (from == recipe.cwd && to == ".")
            };
            if let Ok(suffix) = recipe.package.strip_prefix(from)
                && is_portable(&recipe.package)
                && matches!(recipe.trim, TomlTrimPaths::All)
            {
                hash.field("registry", suffix.as_os_str().as_encoded_bytes());
                hash.str_field("mapped", to);
                mapped.insert(to);
            } else if recipe.resolved_package.starts_with(from)
                && is_portable(&recipe.resolved_package)
                && matches!(recipe.trim, TomlTrimPaths::All)
            {
                // Links on the way to the package do not matter if both of its
                // locations map to the same name.
                aliases.insert(to);
            } else if from == recipe.build {
                hash.str_field("mapped-build", to);
            } else if let Some(SourceLinks::Workspace { outputs, .. }) = &recipe.links
                && outputs.get(&recipe.build).is_some_and(|dir| dir == from)
                && to == "/cargo/build-dir"
            {
                // Cargo remaps both spellings of a linked build directory.
                // The source digest also includes the link and its payload.
                hash.str_field("mapped-build-sibling", to);
            } else if from == recipe.cache.folders.root()
                || from == recipe.cache.folders.native_root()
            {
                hash.str_field("mapped-out", to);
            } else {
                hash.str_field("arg", value);
            }
        } else if let Some(driver) = value.strip_prefix("linker=")
            && recipe.product.is_linked()
        {
            // Only accept an explicit selection of the same GNU driver
            // we fingerprint below. Preserve its spelling in the request.
            if driver != "cc" && Path::new(driver) != find_program(cmd, "cc")? {
                return None;
            }
            hash.str_field("host-linker", driver);
        } else if value == "-l" {
            // The search directories cover its file, which an rlib can contain.
            // A link also finds libraries that the link identity covers.
            let library = args.next()?.to_str()?;
            if library.contains(std::path::is_separator) {
                return None;
            }
            hash.str_field("library", library);
        } else if value.starts_with('@') || selects_linker(arg) || value.ends_with(".json") {
            return None;
        } else {
            hash.str_field("arg", value);
        }
    }
    if incremental.is_some() {
        return None;
    }
    if !aliases.is_subset(&mapped) {
        return None;
    }
    // Even an empty rlib can embed absolute source paths in metadata.
    if mapped.is_empty() {
        hash.field("cwd", recipe.package.as_os_str().as_encoded_bytes());
        if matches!(recipe.trim, TomlTrimPaths::Object) {
            hash.field("workspace", recipe.cwd.as_os_str().as_encoded_bytes());
        }
    }
    Some(())
}

/// Whether a code generation option chooses the program that links.
fn selects_linker(option: &std::ffi::OsStr) -> bool {
    option.as_encoded_bytes().starts_with(b"linker=")
}

/// Keep rustc's spelling in dep-info, but look up the bytes by the name
/// visited during the tree walk. In particular, a/../b requires a real,
/// searchable directory a. A lexical pop alone would accept a missing
/// directory or change the meaning of a symlink.
fn verified_input<'a>(
    root: &Path,
    relative: &Path,
    files: &'a BTreeMap<PathBuf, ContentHash>,
) -> Option<&'a ContentHash> {
    if relative.to_str()?.contains(['\r', '\n', '\0']) {
        return None;
    }
    if let Some(digest) = files.get(relative) {
        return Some(digest);
    }
    files.get(&fingerprint::confined_file(root, relative)?)
}

/// Only the owning script's tree can be relocated, even when the
/// compiler also has evidence for a sibling producer in the build root.
fn within_root(relative: &Path) -> bool {
    relative_depth(relative).is_some_and(|depth| depth > 0)
}

/// A directory observation can name the root itself. A file cannot.
fn relative_depth(relative: &Path) -> Option<usize> {
    let mut depth = 0usize;
    for component in relative.components() {
        match component {
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if depth != 0 => depth -= 1,
            _ => return None,
        }
    }
    Some(depth)
}

fn file_digest(path: &Path) -> Option<ContentHash> {
    digest_with_buffer(fs::File::open(path).ok()?, &mut [0; 64 * 1024])
}

fn digest_with_buffer(file: impl io::Read, buffer: &mut [u8]) -> Option<ContentHash> {
    Some(hash_input(file, buffer)?.finalize().into())
}

fn hash_input(file: impl io::Read, buffer: &mut [u8]) -> Option<blake3::Hasher> {
    let started = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
    let hasher = super::store::copy_and_hash(file, io::sink(), buffer).ok()?;
    if let Some(started) = started {
        tracing::trace!(bytes = hasher.count(), elapsed = ?started.elapsed(), "build cache input hashed");
    }
    Some(hasher)
}

// Restrict host linking to the verified default driver and tool search path.
// As for rustc itself, require a stable installation during the build.
fn hash_linker(hash: &mut KeyHasher, cmd: &ProcessBuilder, recipe: &Recipe) -> Option<()> {
    if recipe.observes_link() && !recipe.empty_macro_output() {
        return None;
    }
    let sysroot = &recipe.sysroot;
    let selection = recipe.linker;
    let searches = recipe.searches();
    // The compiler can run in a different working directory. Only resolve
    // the inherited search path when every entry is absolute.
    let path = cmd.get_env("PATH")?;
    if cmd.get_envs().contains_key("PATH")
        || std::env::split_paths(&path).any(|entry| !entry.is_absolute())
    {
        return None;
    }
    // A custom search path can select tools or archives outside the
    // installation we verified, even for a dependency-free crate.
    for name in [
        "COMPILER_PATH",
        "GCC_EXEC_PREFIX",
        "LIBRARY_PATH",
        "LD_RUN_PATH",
        "LD_PRELOAD",
    ] {
        if cmd.get_env(name).is_some() {
            return None;
        }
    }
    if searches == Searches::Unobserved {
        hash.field("link-path", path.as_encoded_bytes());
    }
    if recipe.observes_link() {
        // Cargo adds its own output directories to the dynamic library
        // search path. Relocate those only, and keep the exact order.
        for dir in cmd
            .get_env(paths::dylib_path_envvar())
            .filter(|value| !value.is_empty())
            .iter()
            .flat_map(std::env::split_paths)
        {
            if !dir.is_absolute()
                || dir
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return None;
            }
            match dir.strip_prefix(&recipe.build) {
                Ok(relative) => {
                    hash.field("build-library", relative.as_os_str().as_encoded_bytes())
                }
                Err(_) => hash.field("system-library", dir.as_os_str().as_encoded_bytes()),
            }
        }
    }
    // On GNU hosts rustc can prepend its own driver shim to the
    // linker's search path. Fingerprint both the shim and rust-lld.
    let bin = sysroot.join("lib/rustlib/x86_64-unknown-linux-gnu/bin");
    // The user-supplied native identity must also cover any implicit
    // driver search paths, wrappers, startup objects and libraries. Never
    // run a discovered tool to ask it which linker it would invoke.
    let selected = match selection {
        options::LinkerSelection::Default => None,
        options::LinkerSelection::Mold => Some("ld.mold"),
        options::LinkerSelection::Lld => Some("ld.lld"),
        options::LinkerSelection::Bfd => Some("ld.bfd"),
    };
    let selected = selected
        .map(|name| find_program(cmd, name).ok_or(()))
        .transpose()
        .ok()?;
    for tool in [
        find_program(cmd, "cc")?,
        find_program(cmd, "ld")?,
        bin.join("gcc-ld/ld.lld"),
        bin.join("rust-lld"),
    ]
    .into_iter()
    .chain(selected)
    {
        #[cfg(target_os = "linux")]
        if !can_execute(&tool) {
            return None;
        }
        if recipe.observes_link() {
            // Record the backing store entry as well as the command
            // spelling. The virtual sysroot alone is stable across upgrades.
            let real = recipe.cache.immutable.recorded(&tool)?;
            hash.field("linker", tool.as_os_str().as_encoded_bytes());
            hash.field("immutable-linker", real.as_os_str().as_encoded_bytes());
        } else {
            #[cfg(unix)]
            let digest = recipe.cache.immutable.linker_digest(&tool)?;
            #[cfg(not(unix))]
            let digest = file_digest(&tool)?;
            hash.hash_field("linker", tool.as_os_str().as_encoded_bytes(), digest);
        }
    }
    Some(())
}

/// Find a program that `cmd` can start.
fn find_program(cmd: &ProcessBuilder, name: &str) -> Option<PathBuf> {
    paths::resolve_executable_in(Path::new(name), &cmd.get_env("PATH")?).ok()
}

/// A driver can skip a PATH candidate that the current user cannot run.
/// Checking mode bits alone ignores ownership, ACLs and noexec mounts.
#[cfg(target_os = "linux")]
fn can_execute(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: the NUL-terminated path stays alive for the duration of the call.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

#[derive(Debug, Default)]
pub(crate) struct PackageSources {
    frozen_root: Option<PathBuf>,
    files: BTreeMap<PathBuf, ContentHash>,
    large_files: BTreeMap<PathBuf, u64>,
    links: BTreeMap<PathBuf, OsString>,
    directory_links: BTreeMap<PathBuf, DirectoryAlias>,
}

/// Capture the entire unpacked package before invoking rustc. This covers
/// newly discovered reads, deletions and changes to shadowing module paths.
fn package_snapshot(
    root: &Path,
    excluded: &[PathBuf],
    link_root: Option<&SourceLinks>,
) -> Option<PackageSources> {
    // The checkout's administrative files contain machine-local data. A
    // compiler read there cannot be recorded because it won't have a digest.
    if !unambiguous_modules(excluded) {
        return None;
    }
    let mut sources = PackageSources::default();
    let (_, directory_links) = visit_inputs(
        root,
        link_root,
        Some(excluded),
        |relative, file, link, buffer| {
            if let Some(link) = link {
                sources.links.insert(relative.to_owned(), link.to_owned());
            }
            let hasher = hash_input(file, buffer)?;
            if hasher.count() >= 64 * 1024 {
                sources
                    .large_files
                    .insert(relative.to_owned(), hasher.count());
            }
            sources
                .files
                .insert(relative.to_owned(), hasher.finalize().into());
            Some(())
        },
    )?;
    sources.directory_links = directory_links;
    Some(sources)
}

// A sibling foo.rs may be the only input in dep-info. Adding foo/mod.rs
// under an omitted output directory makes that module ambiguous to rustc.
// Check both before reuse and after compilation, including read errors.
fn unambiguous_modules(excluded: &[PathBuf]) -> bool {
    excluded.iter().all(|dir| {
        matches!(dir.join("mod.rs").try_exists(), Ok(false))
            && matches!(dir.with_added_extension("rs").try_exists(), Ok(false))
    })
}

/// Find the directories at the root of a package that a tool has marked as a
/// cache, such as the build directory of another workspace.
fn cache_directories(root: &Path) -> Option<Vec<PathBuf>> {
    let mut directories = Vec::new();
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        if entry.file_type().ok()?.is_dir()
            && (entry.path().join("CACHEDIR.TAG").try_exists()).ok()?
        {
            directories.push(entry.path());
        }
    }
    directories.sort();
    Some(directories)
}

fn package_entry(entry: &walkdir::DirEntry, excluded: &[PathBuf]) -> bool {
    entry.depth() != 1
        || (entry.file_name() != ".git"
            && !(entry.file_type().is_dir() && excluded.iter().any(|path| entry.path() == path)))
}

fn snapshot(root: &Path) -> Option<BTreeMap<PathBuf, ContentHash>> {
    let mut sources = BTreeMap::new();
    visit_inputs(root, None, None, |relative, file, _, buffer| {
        let digest = digest_with_buffer(file, buffer)?;
        sources.insert(relative.to_owned(), digest);
        Some(())
    })?;
    Some(sources)
}

/// Re-read the tree without allocating a second map. Stop on the first
/// addition or changed input. The final count also catches deletions.
fn unchanged_inputs(
    root: &Path,
    excluded: &[PathBuf],
    link_root: Option<&SourceLinks>,
    expected: &PackageSources,
) -> bool {
    if !unambiguous_modules(excluded) {
        return false;
    }
    if let Some(entry) = &expected.frozen_root {
        return crate::context::LibraryInputs::check(root, entry)
            .is_some_and(|closure| closure.files == expected.files);
    }
    visit_inputs(
        root,
        link_root,
        Some(excluded),
        |relative, file, link, buffer| {
            if expected.links.get(relative).map(OsString::as_os_str) != link {
                return None;
            }
            let digest = expected.files.get(relative)?;
            // Reject a resized large input before rereading it. Metadata alone
            // cannot prove equality. A writer with an existing writable mapping
            // can change bytes without another timestamp update.
            if let Some(&size) = expected.large_files.get(relative)
                && file.metadata().ok()?.len() != size
            {
                tracing::trace!("build cache input size changed");
                return None;
            }
            (*digest == digest_with_buffer(file, buffer)?).then_some(())
        },
    )
    .is_some_and(|(files, links)| {
        files == expected.files.len() && links == expected.directory_links
    })
}

/// Keep the raw target and the exact point at which resolution stops.
/// A dangling link can become usable without any regular file changing.
#[derive(Debug, Eq, PartialEq)]
struct DirectoryAlias {
    target: OsString,
    missing: Option<PathBuf>,
    /// Empty directories needed by a verification copy, including those
    /// traversed before `..`. Each path is confined and link-free.
    directories: BTreeSet<PathBuf>,
}

/// Walk relative to the real parent of the link. Do not lexically collapse
/// `..` across a symlink, missing component, or an excluded subtree.
fn directory_alias(
    root: &Path,
    relative: &Path,
    target: PathBuf,
    excluded: &[PathBuf],
) -> Option<DirectoryAlias> {
    use std::path::Component;

    if !cfg!(unix) || target.as_os_str().is_empty() || excluded.contains(&root.join(relative)) {
        return None;
    }
    let mut path = relative.parent()?.to_owned();
    let mut directories = BTreeSet::from([path.clone()]);
    let mut missing = None;
    for component in target.components() {
        match component {
            Component::Normal(name) => path.push(name),
            Component::CurDir => continue,
            Component::ParentDir if missing.is_none() && path.pop() => continue,
            _ => return None,
        }
        if path.starts_with(".git") || excluded.contains(&root.join(&path)) {
            return None;
        }
        if missing.is_some() {
            continue;
        }
        match root.join(&path).symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => {
                directories.insert(path.clone());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing = Some(path.clone());
            }
            _ => return None,
        }
    }
    if relative.starts_with(&path) {
        return None;
    }
    Some(DirectoryAlias {
        target: target.into_os_string(),
        missing,
        directories,
    })
}

/// Only a direct relative link to an ordinary sibling directory can
/// remove that directory from the package walk. A chain, parent component
/// or absolute path can change the meaning of other source paths.
fn output_sibling(root: &Path, target: &Path) -> Option<PathBuf> {
    if target.file_name()? != target.as_os_str() || target == Path::new(".git") {
        return None;
    }
    let dir = root.join(target);
    dir.symlink_metadata().ok()?.is_dir().then_some(dir)
}

enum SourceLinks {
    Git(PathBuf),
    Workspace {
        /// Logical output paths and the direct siblings they name.
        outputs: BTreeMap<PathBuf, PathBuf>,
        root: PathBuf,
        build: PathBuf,
        target: PathBuf,
    },
}

impl SourceLinks {
    /// Accept a relative link to a plain workspace file. Validate the whole
    /// walk including parents of the package, so neither side can redirect
    /// through another link. Hash the raw link and file bytes independently.
    fn workspace_file(
        &self,
        link: &Path,
        payload: &Path,
        excluded: &[PathBuf],
    ) -> Option<fs::File> {
        use std::path::Component;
        let Self::Workspace {
            root,
            build,
            target,
            ..
        } = self
        else {
            return None;
        };
        if excluded.iter().any(|p| p == link)
            || payload.as_os_str().as_encoded_bytes().ends_with(b"/")
        {
            return None;
        }
        // The private verification copy only stages the target's ancestors.
        // Do not require it to recreate e.g. a missing `scratch/../data`.
        if payload
            .components()
            .skip_while(|part| matches!(part, Component::CurDir | Component::ParentDir))
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return None;
        }
        let mut path = root.clone();
        let mut parts = link
            .parent()?
            .strip_prefix(root)
            .ok()?
            .components()
            .chain(payload.components())
            .peekable();
        while let Some(part) = parts.next() {
            match part {
                Component::Normal(name) if name != ".git" => path.push(name),
                Component::ParentDir if path != *root && path.pop() => continue,
                Component::CurDir => continue,
                _ => return None,
            }
            if path == *build || path == *target || excluded.contains(&path) {
                return None;
            }
            let meta = path.symlink_metadata().ok()?;
            if parts.peek().is_none() {
                if !meta.is_file() || link.canonicalize().ok()? != path.canonicalize().ok()? {
                    return None;
                }
                let mut open = fs::OpenOptions::new();
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::custom_flags(
                    &mut open,
                    libc::O_NOFOLLOW | libc::O_NONBLOCK,
                );
                let file = open.read(true).open(path).ok()?;
                return file.metadata().ok()?.is_file().then_some(file);
            }
            if !meta.is_dir() || path.join("CACHEDIR.TAG").try_exists().ok()? {
                return None;
            }
        }
        None
    }
}

fn input_relative<'a>(root: &Path, entry: &'a walkdir::DirEntry) -> Option<&'a Path> {
    let path = entry.path();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;

        // WalkDir appends actual child names, so a literal prefix followed by
        // a separator gives the same suffix without parsing every ancestor.
        let prefix = root.as_os_str().as_bytes();
        if let Some(rest) = path.as_os_str().as_bytes().strip_prefix(prefix)
            && let Some(child) = rest.strip_prefix(b"/")
        {
            return Some(Path::new(OsStr::from_bytes(child)));
        }
    }
    path.strip_prefix(root).ok()
}

fn visit_inputs(
    root: &Path,
    link_root: Option<&SourceLinks>,
    package_exclusions: Option<&[PathBuf]>,
    mut visit: impl FnMut(&Path, fs::File, Option<&OsStr>, &mut [u8]) -> Option<()>,
) -> Option<(usize, BTreeMap<PathBuf, DirectoryAlias>)> {
    // Avoid clearing a large buffer for each file in packages with many
    // small modules.
    let mut buffer = vec![0; 64 * 1024];
    let mut count = 0;
    let mut directory_links = BTreeMap::new();
    let output_links = match link_root {
        Some(SourceLinks::Workspace { outputs, .. }) => Some(outputs),
        _ => None,
    };
    let links = std::cell::OnceCell::new();
    // A link that is part of a checkout has to stay inside. Any other link to
    // the package is only a part of its location.
    let follow_root = !matches!(link_root, Some(SourceLinks::Git(_)));
    for entry in walkdir::WalkDir::new(root)
        .follow_root_links(follow_root)
        .into_iter()
        .filter_entry(|entry| package_exclusions.is_none_or(|dirs| package_entry(entry, dirs)))
    {
        let entry = entry.ok()?;
        if entry.file_type().is_dir() || (entry.depth() == 0 && follow_root) {
            continue;
        }
        if count + directory_links.len() >= 4096 {
            return None;
        }
        let relative = input_relative(root, &entry)?;
        if relative.to_str()?.contains(['\n', '\r']) {
            return None;
        }
        if entry.file_type().is_file() {
            visit(
                relative,
                fs::File::open(entry.path()).ok()?,
                None,
                &mut buffer,
            )?;
        } else if entry.file_type().is_symlink() {
            let target = fs::read_link(entry.path()).ok()?;
            let file = match link_root {
                Some(SourceLinks::Git(checkout)) => {
                    let links =
                        links.get_or_init(|| crate::sources::git::CheckoutLinks::new(checkout));
                    links.as_ref()?.open(entry.path(), &target)?
                }
                _ => {
                    let excluded = package_exclusions?;
                    if let Some(dir) = output_links.and_then(|links| links.get(entry.path())) {
                        if output_sibling(root, &target)? != *dir {
                            return None;
                        }
                        directory_links.insert(
                            relative.to_owned(),
                            DirectoryAlias {
                                directories: BTreeSet::from([target.clone()]),
                                target: target.into_os_string(),
                                missing: None,
                            },
                        );
                        continue;
                    }
                    if let Some(alias) = directory_alias(root, relative, target.clone(), excluded) {
                        directory_links.insert(relative.to_owned(), alias);
                        continue;
                    }
                    link_root?.workspace_file(entry.path(), &target, excluded)?
                }
            };
            visit(relative, file, Some(target.as_os_str()), &mut buffer)?;
        } else {
            return None;
        }
        count += 1;
    }
    // A removed link or a replacement with an ordinary directory would
    // otherwise leave an unrelated sibling out of the source snapshot.
    if let Some(outputs) = output_links {
        for path in outputs.keys() {
            directory_links.get(path.strip_prefix(root).ok()?)?;
        }
    }
    Some((count, directory_links))
}

pub(crate) enum Restore<T> {
    Staged(T),
    Miss(Miss),
}

pub(crate) enum Capture {
    Prepared(Publication),
    Rejected(PublicationStatus),
    Withheld(macros::Withheld),
}

pub(crate) struct Request {
    /// Lookup only. Never capture a directory with earlier rustc outputs.
    pub(crate) retained_debug: bool,
    local_turn: Option<super::locking::StorageLock>,
    pub(crate) build_alias: Option<PathBuf>,
    components: components::Components,
    recipe: Recipe,
    dependencies: dependencies::Snapshot,
    digest: ContentHash,
    sources: PackageSources,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    diagnostics: Diagnostics,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    local_rlib_v1: BTreeMap<PathBuf, super::archive::Archive>,
    files: BTreeMap<PathBuf, StoredFile>,
    request: ContentHash,
    inputs: Vec<CandidateFile>,
    env: Vec<CandidateEnv>,
}

pub(crate) fn valid_env_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Avoid downloading other variants of the same request. Cargo synthesizes
/// some variables for the compiler, so their values are unknown here.
fn matches_inherited_env(
    candidate: &Candidate,
    digest: impl Fn(&str) -> Option<ContentHash>,
) -> bool {
    candidate.env.iter().all(|env| {
        let name = env.name.as_str();
        if !valid_env_name(name) {
            return false;
        }
        if name.starts_with("CARGO")
            || name.starts_with("RUST")
            || name == "OUT_DIR"
            || name == paths::dylib_path_envvar()
        {
            return true;
        }
        env.value_hash == digest(name)
    })
}

fn env_digest(cmd: &ProcessBuilder, name: &str) -> Option<ContentHash> {
    cmd.get_env(name)
        .map(|v| ContentHash::of_bytes(v.as_encoded_bytes()))
}

/// Dep-info cannot distinguish a literal build path from one derived
/// from OUT_DIR. Either binds the result independently of macro observations.
fn bind_generated_inputs(
    located: external::Located,
    build: &Path,
    inputs: &[CandidateFile],
) -> external::Located {
    if !(inputs.iter()).any(|input| matches!(input.path, RootedPath::Build(_))) {
        return located;
    }
    let mut hash = KeyHasher::new(RUSTC_GENERATED_INPUTS_DOMAIN);
    hash.hash_field("request", b"", located.digest);
    hash.field("build", build.as_os_str().as_encoded_bytes());
    external::Located {
        digest: hash.finish_hash(),
        before_build: None,
    }
}

impl Request {
    /// A local edit must preserve the previous loose companions.
    pub(crate) fn has_debug_companions(&self) -> bool {
        self.recipe.occupied_debug_output()
    }

    /// The verified dependency digest already includes script directives.
    /// Generated source files require the ordinary build path remap.
    pub(crate) fn empty_script_outputs(
        &self,
        cmd: &ProcessBuilder,
        scripts: &[(String, crate::compiler::UnitHash)],
    ) -> bool {
        !scripts.is_empty()
            && scripts.iter().all(|(name, unit)| {
                cmd.get_env(name).is_some_and(|dir| {
                    self.recipe
                        .dependencies
                        .empty_script_output(*unit, Path::new(&dir))
                })
            })
    }

    /// Use the live compiler/dependency/argument/environment prefix before
    /// hashing sources. Require the exact unprojected command as well, even
    /// for arguments that are relocatable in finished cache entries.
    pub(crate) fn incremental_context(&self, cmd: &ProcessBuilder) -> ContentHash {
        if self.recipe.cache.virtual_paths.is_none() {
            // hash_arguments has already checked the exact paths chosen
            // by Cargo. The private compiler view stabilizes their remaps.
            let mut key = KeyHasher::new("physical-incremental-context-v1");
            key.hash_field("inputs", b"", self.components.environment);
            key.field("program", cmd.get_program().as_encoded_bytes());
            return key.finish_hash();
        }
        let mut key = KeyHasher::new("virtual-check-context-v1");
        key.hash_field("inputs", b"", self.components.environment);
        key.field("cwd", self.recipe.cwd.as_os_str().as_encoded_bytes());
        key.field("program", cmd.get_program().as_encoded_bytes());
        for arg in identity_arguments(cmd, &self.recipe) {
            key.field("arg", arg.as_encoded_bytes());
        }
        key.finish_hash()
    }

    pub(crate) fn minimum_duration(&self) -> std::time::Duration {
        if self.recipe.product == Product::Metadata {
            self.recipe.cache.check.minimum
        } else {
            std::time::Duration::ZERO
        }
    }

    pub(crate) fn outcomes(&self) -> Admission<'_> {
        Admission {
            key: self.recipe.key,
            outcomes: &self.recipe.cache.compilations,
        }
    }

    pub(crate) fn project(
        &self,
        cmd: &ProcessBuilder,
    ) -> io::Result<Option<dependencies::Projection>> {
        self.recipe
            .dependencies
            .project(cmd, self.recipe.scratch_parent())
    }

    fn request_digest(&self, inputs: &[CandidateFile]) -> external::Located {
        let located = self.recipe.hash_locations(self.digest, inputs);
        bind_generated_inputs(located, &self.recipe.build, inputs)
    }

    fn unchanged(&self) -> bool {
        if self.recipe.registry
            && self.recipe.package.canonicalize().ok().as_ref()
                != Some(&self.recipe.resolved_package)
        {
            return false;
        }
        self.recipe
            .dependencies
            .snapshot(&self.recipe.cache)
            .is_some_and(|current| current.digest == self.dependencies.digest)
            && unchanged_inputs(
                &self.recipe.package,
                &self.recipe.excluded,
                self.recipe.links.as_ref(),
                &self.sources,
            )
    }

    /// Report one demonstrably different compiler input in the compared
    /// candidate. A path must come from the local package map. Never open
    /// a pathname from the store or assume a missing name proves deletion.
    fn changed_source(&self, request: ContentHash, entry: ContentHash) -> Option<String> {
        let LoadedManifest::Found(_pin, manifest) =
            self.recipe.cache.store.load_manifest::<Manifest>(entry)
        else {
            return None;
        };
        if manifest.request != request {
            return None;
        }
        manifest.inputs.iter().find_map(|input| {
            let (RootedPath::Pkg(bytes), InputDigest::Blake3(previous)) =
                (&input.path, &input.digest)
            else {
                return None;
            };
            let relative = paths::bytes2path(bytes).ok()?;
            let (local, current) = self.sources.files.get_key_value(&relative)?;
            let name = local.to_str()?;
            (current != previous && name.len() <= 1024 && !name.contains(char::is_control))
                .then(|| name.to_owned())
        })
    }

    fn lookup(
        &self,
        cmd: &ProcessBuilder,
        measurement: Option<&report::Measurement>,
    ) -> Result<Matched, Miss> {
        let mut reason = Miss::EmptyIndex;
        let mut compare = None;
        let store = &self.recipe.cache.store;
        let index = if self.recipe.metadata_only()
            && let Some(tier) = &self.recipe.cache.persistence
        {
            tier.metadata_index(store, self.recipe.key)
                .map_err(|_| Miss::ManifestUnavailable)?
        } else {
            store.read_index(self.recipe.key)
        };
        // Try portable results first, including provider downloads. Do not
        // fetch the fallback index or offer its contents to a provider.
        let portable = index.candidates.into_iter().map(|item| (None, item));
        let local = self
            .recipe
            .local_registry_key()
            .into_iter()
            .flat_map(|key| {
                store
                    .read_index(key)
                    .candidates
                    .into_iter()
                    .map(move |item| (Some(key), item))
            });
        for (local_key, candidate) in portable.chain(local) {
            let located = self.request_digest(&candidate.files);
            let digest = registry_request(located.digest, local_key);
            if candidate.request != Some(digest) {
                if matches!(reason, Miss::EmptyIndex) {
                    reason = Miss::RequestMismatch;
                    let prefix = located
                        .before_build
                        .map(|hash| registry_request(hash, local_key));
                    compare = candidate
                        .request
                        .map(|request| (request, candidate.entry, prefix));
                }
                continue;
            }
            if candidate.env.iter().any(|env| {
                !valid_env_name(&env.name) || env.value_hash != env_digest(cmd, &env.name)
            }) {
                if !matches!(reason, Miss::ManifestUnavailable) {
                    reason = Miss::EnvironmentMismatch;
                }
                continue;
            }
            if !(candidate.files.iter()).all(|file| self.recipe.matches_recorded_file(file, cmd)) {
                if !matches!(reason, Miss::ManifestUnavailable) {
                    reason = Miss::SourceMismatch;
                }
                continue;
            }
            reason = Miss::ManifestUnavailable;
            if let LoadedManifest::Found(_pin, manifest) =
                store.load_manifest::<Manifest>(candidate.entry)
                // Metadata-only consumers skip the archive. A full consumer
                // with a provider needs a transferable, whole library.
                && (manifest.local_rlib_v1.is_empty()
                    || self.recipe.cache.persistence.is_none()
                    || self.recipe.metadata_only())
                && manifest.request == digest
                && manifest.inputs == candidate.files
                && manifest.env == candidate.env
            {
                return Ok(Matched {
                    key: local_key.unwrap_or(self.recipe.key),
                    entry: candidate.entry,
                    manifest,
                });
            }
        }
        // Defer diagnostic I/O until all candidates have been tried.
        if matches!(reason, Miss::RequestMismatch)
            && let Some((request, entry, prefix)) = compare
            && let Some(previous) = components::Components::previous(store, request)
        {
            let detail = self.components.mismatch(&previous);
            if matches!(detail, Miss::SourceMismatch)
                && self.recipe.cache.virtual_paths.is_some()
                && let Some(measurement) = measurement
            {
                measurement.source_difference(|| self.changed_source(request, entry));
            }
            if let Some(measurement) = measurement {
                measurement.macro_difference(|| match detail {
                    Miss::EnvironmentMismatch => previous.workspace_move(self, cmd),
                    Miss::GeneratedPathMismatch => previous.build_move(self, prefix),
                    _ => None,
                });
            }
            reason = detail;
        }
        tracing::trace!(key = %self.recipe.key, ?reason, "build cache miss");
        Err(reason)
    }

    pub(crate) fn record(
        mut self,
        cmd: &ProcessBuilder,
        dep_info: &Path,
        started: filetime::FileTime,
        mut observation: Observation,
        projection: Option<&dependencies::Projection>,
    ) -> CargoResult<Capture> {
        let recipe = &self.recipe;
        let Some(diagnostics) = (recipe.message_locations())
            .and_then(|locations| Diagnostics::read(&recipe.messages, &locations))
        else {
            return Ok(Capture::Rejected(PublicationStatus::Diagnostics));
        };
        let dep = fingerprint::parse_rustc_dep_info(dep_info)?;
        if recipe.cache.checksum_freshness && dep.conflicting_checksums {
            return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
        }
        let mut inputs = Vec::new();
        let mut external = BTreeSet::new();
        let mut external_checksums = BTreeMap::new();
        for (reported, checksum) in &dep.files {
            // A source may have changed during compilation, even if an editor
            // restored its mtime. Never attach a snapshot to different bytes.
            let expected = if recipe.cache.checksum_freshness {
                let Some(hash) = checksum.and_then(|(_, sum)| sum.blake3()) else {
                    return Ok(Capture::Rejected(PublicationStatus::UnverifiedInput));
                };
                Some(ContentHash::from(hash))
            } else {
                None
            };
            let path = recipe.cwd.join(reported);
            if paths::mtime(&path)? >= started {
                return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
            }
            // OUT_DIR can be nested in the package. Prefer the verified
            // build tree when validating generated files.
            let (path, digest) = if let Ok(relative) = path.strip_prefix(&recipe.build)
                && let Some(digest) = self.dependencies.generated_input(&recipe.build, relative)
            {
                (
                    RootedPath::Build(paths::path2bytes(relative)?.to_vec()),
                    digest,
                )
            } else if let Ok(relative) = path.strip_prefix(&recipe.package)
                && let Some(digest) = verified_input(&recipe.package, relative, &self.sources.files)
            {
                (
                    RootedPath::Pkg(paths::path2bytes(relative)?.to_vec()),
                    digest,
                )
            } else if let Some(path) = recipe.external_file(reported) {
                // Distinct compiler spellings can collapse to the same path.
                // Never let a later read hide a different earlier checksum.
                if let Some(expected) = expected
                    && external_checksums
                        .insert(path.clone(), expected)
                        .is_some_and(|previous| previous != expected)
                {
                    return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
                }
                external.insert(path);
                continue;
            } else {
                return Ok(Capture::Rejected(PublicationStatus::UnverifiedInput));
            };
            if expected.is_some_and(|expected| expected != *digest) {
                return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
            }
            inputs.push(CandidateFile {
                path,
                digest: InputDigest::Blake3(*digest),
            });
        }
        if inputs.is_empty() {
            return Ok(Capture::Rejected(PublicationStatus::MissingInputs));
        }
        if recipe.observes_link() {
            let Some(link) = recipe.link_inputs(cmd, &mut observation, self.build_alias.as_deref())
            else {
                return Ok(Capture::Rejected(PublicationStatus::UnverifiedLinker));
            };
            inputs.extend(link);
        }
        inputs.extend(recipe.record_searches(&observation, cmd)?);
        let projection = projection.map(dependencies::Projection::directory);
        let reviewed = match self.review(observation, projection, &external) {
            Ok(inputs) => inputs,
            Err(withheld) => return Ok(Capture::Withheld(withheld)),
        };
        // Observe readiness *before* the final snapshot. A producer may
        // finish during this check or while objects are being captured.
        let provisional = !recipe
            .dependencies
            .producers
            .is_subset(&recipe.cache.pipeline.lock().unwrap().completed);
        if recipe.unpacked && recipe.incremental.is_some() {
            if self.local_turn.is_none() {
                return Ok(Capture::Rejected(PublicationStatus::WriterUnavailable));
            }
            if provisional {
                return Ok(Capture::Rejected(PublicationStatus::PipelineInputs));
            }
        }
        if !self.unchanged() {
            return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
        }
        for path in recipe
            .dependencies
            .trimmed_sources
            .union(&reviewed.remap_probes)
        {
            if !recipe.missing_remap_prefix(path, Some(started)) {
                return Ok(Capture::Withheld(macros::Withheld {
                    program: macros::Program::Macros(Vec::new()),
                    input: macros::UncoveredInput::File(path.clone()),
                }));
            }
            inputs.push(CandidateFile {
                path: RootedPath::Absolute(paths::path2bytes(path)?.to_vec()),
                digest: InputDigest::Absent,
            });
        }
        for macros::Immutable { path, target } in reviewed.immutable {
            inputs.push(CandidateFile {
                path,
                digest: InputDigest::Immutable(target),
            });
        }
        let extra_reads = !external.is_empty() || !reviewed.files.is_empty();
        for path in external.into_iter().chain(reviewed.files) {
            let Some(location) = recipe.recorded_path(&path) else {
                return Ok(Capture::Rejected(PublicationStatus::UnverifiedInput));
            };
            // Check the time last, so that an edit during the read counts.
            let Some(digest) = (recipe.cache.artifacts)
                .digest(&location, recipe.storage())
                .filter(|_| {
                    // These inputs were discovered after rustc started, with
                    // no pre-build digest to compare. An editor may have
                    // restored an older mtime while we were compiling.
                    #[cfg(unix)]
                    if !recipe
                        .cache
                        .virtual_paths
                        .as_ref()
                        .is_some_and(|layout| layout.immutable_source(&location))
                    {
                        return fingerprint::source_timestamp(&location)
                            .is_ok_and(|time| time < started);
                    }
                    paths::mtime(&location).is_ok_and(|mtime| mtime < started)
                })
            else {
                return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
            };
            if external_checksums
                .get(&path)
                .is_some_and(|expected| *expected != digest)
            {
                return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
            }
            inputs.push(CandidateFile {
                path,
                digest: InputDigest::Blake3(digest),
            });
        }
        if !links::merge_inputs(&mut inputs) {
            return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
        }
        if !recipe.unambiguous_external_modules(&inputs) {
            return Ok(Capture::Rejected(PublicationStatus::UnverifiedInput));
        }
        if recipe
            .record_macro_paths(&mut inputs, reviewed.paths, started)
            .is_none()
        {
            return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
        }
        let located = self.request_digest(&inputs);
        let request = located.digest;
        let mut env = Vec::new();
        for (name, value) in dep.env {
            if !valid_env_name(&name)
                || cmd.get_env(&name).as_deref() != value.as_deref().map(std::ffi::OsStr::new)
            {
                return Ok(Capture::Rejected(PublicationStatus::EnvironmentMismatch));
            }
            env.push(CandidateEnv {
                value_hash: env_digest(cmd, &name),
                name,
            });
        }
        env.sort_by(|a, b| a.name.cmp(&b.name));
        let store = &recipe.cache.store;
        if self.local_turn.is_some() && !dwo::can_publish(recipe, request, &inputs, &env)? {
            return Ok(Capture::Rejected(PublicationStatus::CandidateRetained));
        }
        let mut files = BTreeMap::new();
        let mut local_rlib_v1 = BTreeMap::new();
        let scanner = artifact_scanner(recipe, self.build_alias.as_ref());
        let mut local_key = None;
        let companions = if recipe.unpacked {
            dwo::collect(recipe)?
        } else {
            BTreeSet::new()
        };
        for name in recipe.outputs.iter().chain(&companions) {
            let path = recipe.output.join(name);
            if !path.symlink_metadata()?.is_file() {
                return Ok(Capture::Rejected(PublicationStatus::OutputLayout));
            }
            let hash = if let Some(hash) = artifact_digest(&path, &scanner)? {
                hash
            } else {
                // Never relax the build/output path checks. Preserve the
                // usual pipeline validation for unfinished dependencies.
                let Some(key) = recipe
                    .local_registry_key()
                    .filter(|_| self.build_alias.is_none())
                else {
                    if !extra_reads && let Err(error) = self.remember_embedded(cmd, &inputs) {
                        tracing::debug!(%error, "could not remember a local resource");
                    }
                    return Ok(Capture::Rejected(PublicationStatus::EmbeddedPath));
                };
                let local = output_scanner(
                    &recipe.build,
                    &recipe.output,
                    &recipe.dependencies.native,
                    recipe.relocated_workspace.then_some(&recipe.workspace),
                );
                let Some(hash) = artifact_digest(&path, &local)? else {
                    return Ok(Capture::Rejected(PublicationStatus::EmbeddedPath));
                };
                local_key = Some(key);
                hash
            };
            if recipe.local_archive
                && path.extension() == Some(OsStr::new("rlib"))
                && let Some((file, archive)) = super::archive::Archive::capture(store, &path, hash)?
            {
                local_rlib_v1.insert(name.clone(), archive);
                files.insert(name.clone(), file);
            } else {
                let object = store.store_object(&path, hash)?;
                files.insert(name.clone(), object.file);
            }
        }
        if !recipe.unambiguous_external_modules(&inputs)
            || !inputs
                .iter()
                .all(|input| recipe.macro_path_matches(input, Some(started)))
        {
            return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
        }
        let manifest = Manifest {
            diagnostics,
            local_rlib_v1,
            files,
            request: registry_request(request, local_key),
            inputs,
            env,
        };
        let (entry, _pin) = store.write_manifest(&manifest)?;
        let prefix = located
            .before_build
            .map(|hash| registry_request(hash, local_key));
        let _ = self
            .components
            .remember(recipe, cmd, manifest.request, prefix);
        Ok(Capture::Prepared(Publication {
            local_turn: self.local_turn.take(),
            local_registry: local_key.is_some(),
            cache: recipe.cache.clone(),
            key: local_key.unwrap_or(recipe.key),
            validation: provisional.then(|| pipeline::Validation::capture(self)),
            candidate: Candidate {
                request: Some(manifest.request),
                entry,
                files: manifest.inputs,
                env: manifest.env,
            },
        }))
    }
}

/// Compile the physical aliases once for the whole output set. Keep the
/// cheap substring search for small sets or if the automaton is too large.
struct ArtifactScanner {
    patterns: Vec<memchr::memmem::Finder<'static>>,
    many: Option<aho_corasick::AhoCorasick>,
    path_filter: Option<aho_corasick::packed::Searcher>,
    overlap: usize,
    #[cfg(target_os = "linux")]
    inspect_elf: bool,
}

impl ArtifactScanner {
    fn new(patterns: impl IntoIterator<Item = Vec<u8>>) -> Self {
        let mut patterns = patterns.into_iter().collect::<Vec<_>>();
        patterns.sort();
        // A match on a shorter prefix is already sufficient to reject.
        patterns.dedup_by(|next, previous| next.starts_with(previous));
        let overlap = patterns
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .saturating_sub(1);
        let many = if patterns.len() > 4 {
            aho_corasick::AhoCorasick::new(&patterns).ok()
        } else {
            None
        };
        let path_filter = many.as_ref().and_then(|_| Self::path_filter(&patterns));
        let patterns = if many.is_some() {
            Vec::new()
        } else {
            patterns
                .into_iter()
                .map(|p| memchr::memmem::Finder::new(&p).into_owned())
                .collect()
        };
        Self {
            patterns,
            many,
            path_filter,
            overlap,
            #[cfg(target_os = "linux")]
            inspect_elf: false,
        }
    }

    /// Check path spellings also used by generated resources, URIs and
    /// JSON documents. Preserve the raw bytes of non-Unicode Unix paths.
    #[cfg(target_os = "linux")]
    fn physical(roots: &[PathBuf]) -> Self {
        let mut patterns = Vec::new();
        for path in roots {
            let raw = path.as_os_str().as_encoded_bytes();
            patterns.push(raw.to_vec());
            if let Ok(url) = url::Url::from_file_path(path)
                && url.path().as_bytes() != raw
            {
                patterns.push(url.path().as_bytes().to_vec());
            }
            if let Some(text) = path.to_str() {
                patterns.push(text.encode_utf16().flat_map(u16::to_le_bytes).collect());
                patterns.push(text.encode_utf16().flat_map(u16::to_be_bytes).collect());
                if let Ok(json) = serde_json::to_vec(text)
                    && json.len() > raw.len() + 2
                {
                    patterns.push(json[1..json.len() - 1].to_vec());
                }
            }
        }
        let mut scanner = Self::new(patterns);
        scanner.inspect_elf = true;
        scanner
    }

    /// Big-endian UTF-16 paths start with a NUL. Searching for them
    /// alongside the other spellings makes almost every zero in a binary
    /// a candidate. Remove just that leading byte for the packed search
    /// so all needles start with '/'. Every original match still contains
    /// a needle, but a needle alone is insufficient to reject an artifact.
    fn path_filter(patterns: &[Vec<u8>]) -> Option<aho_corasick::packed::Searcher> {
        if !patterns.first()?.starts_with(&[0]) || patterns.last()?.starts_with(&[0]) {
            return None;
        }
        let mut needles = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            let needle = pattern.strip_prefix(&[0]).unwrap_or(pattern);
            if needle.len() < 4 || !needle.starts_with(b"/") {
                return None;
            }
            needles.push(needle);
        }
        needles.sort_unstable();
        needles.dedup_by(|next, previous| next.starts_with(previous));
        aho_corasick::packed::Searcher::new(needles)
    }

    /// Plain text and short buffers rarely benefit from a second matcher.
    /// Sample three windows so a single patch of padding won't switch it on.
    /// This chooses the search algorithm only, never which bytes to scan.
    fn looks_binary(data: &[u8]) -> bool {
        if data.len() < 4096 {
            return false;
        }
        let mid = data.len() / 2;
        let first = memchr::memchr(0, &data[..128]).is_some();
        let middle = memchr::memchr(0, &data[mid - 64..mid + 64]).is_some();
        if first == middle {
            return first;
        }
        memchr::memchr(0, &data[data.len() - 128..]).is_some()
    }

    fn contains(&self, data: &[u8]) -> bool {
        if let Some(filter) = &self.path_filter
            && Self::looks_binary(data)
            && filter.find(data).is_none()
        {
            return false;
        }
        match &self.many {
            Some(many) => many.is_match(data),
            None => self.patterns.iter().any(|p| p.find(data).is_some()),
        }
    }
}

#[cfg(target_os = "linux")]
impl UnitCache {
    fn physical_scanner(&self) -> Option<&Arc<ArtifactScanner>> {
        let paths = self.virtual_paths.as_ref()?;
        Some(
            self.physical_scanner
                .get_or_init(|| Arc::new(ArtifactScanner::physical(paths.host_locations()))),
        )
    }
}

/// A registry-local result may retain its exact source paths. Build paths,
/// private native directory names and any relocated workspace must be absent.
fn output_scanner(
    build: &Path,
    output: &Path,
    native: &native::Directories,
    relocated_workspace: Option<&Path>,
) -> ArtifactScanner {
    let roots = [build, output]
        .into_iter()
        .chain(relocated_workspace)
        .chain(native.private_names().map(PathBuf::as_path));
    #[cfg(target_os = "linux")]
    if relocated_workspace.is_some() {
        return ArtifactScanner::physical(&roots.map(Path::to_owned).collect::<Vec<_>>());
    }
    ArtifactScanner::new(roots.map(|path| path.as_os_str().as_encoded_bytes().to_vec()))
}

fn artifact_scanner(recipe: &Recipe, build_alias: Option<&PathBuf>) -> Arc<ArtifactScanner> {
    let mut roots = vec![&recipe.build, &recipe.output];
    roots.extend(build_alias);
    if recipe.relocated_workspace {
        roots.push(&recipe.workspace);
    }
    roots.extend(recipe.dependencies.native.private_names());
    if recipe.cache.virtual_paths.is_some() || matches!(recipe.trim, TomlTrimPaths::All) {
        roots.push(&recipe.cwd);
        roots.push(&recipe.package);
        roots.push(&recipe.resolved_package);
    }
    // Inside a namespace the logical paths are stable and part of the
    // request. Still withhold a product that leaked their physical names.
    #[cfg(not(target_os = "linux"))]
    let physical;
    #[cfg(target_os = "linux")]
    if build_alias.is_some() {
        return Arc::new(ArtifactScanner::physical(
            &roots.into_iter().cloned().collect::<Vec<_>>(),
        ));
    }
    if let Some(paths) = &recipe.cache.virtual_paths {
        let aliases = paths.host_locations();
        let mut extra = roots
            .iter()
            .map(|path| paths.host(path).into_owned())
            .filter(|path| !aliases.iter().any(|alias| path.starts_with(alias)))
            .collect::<Vec<_>>();
        #[cfg(target_os = "linux")]
        if extra.is_empty()
            && let Some(scanner) = recipe.cache.physical_scanner()
        {
            return scanner.clone();
        }
        extra.extend_from_slice(aliases);
        #[cfg(target_os = "linux")]
        return Arc::new(ArtifactScanner::physical(&extra));
        #[cfg(not(target_os = "linux"))]
        {
            physical = extra;
            roots = physical.iter().collect();
        }
    }
    Arc::new(ArtifactScanner::new(
        roots
            .iter()
            .map(|p| p.as_os_str().as_encoded_bytes().to_vec()),
    ))
}

/// Scan and hash in a single pass, carrying enough bytes between reads
/// to catch paths split across buffer boundaries.
fn artifact_digest(path: &Path, scanner: &ArtifactScanner) -> io::Result<Option<ContentHash>> {
    let mut file = fs::File::open(path)?;
    let mut hash = blake3::Hasher::new();
    if !scan_artifact(&mut file, scanner, Some(&mut hash))? {
        return Ok(None);
    }
    #[cfg(target_os = "linux")]
    if scanner.inspect_elf && !compressed::clean(&file, scanner).unwrap_or(false) {
        return Ok(None);
    }
    Ok(Some(hash.finalize().into()))
}

fn scan_artifact(
    mut file: impl io::Read,
    scanner: &ArtifactScanner,
    mut hash: Option<&mut blake3::Hasher>,
) -> io::Result<bool> {
    const BLOCK: usize = 64 * 1024;
    let overlap = scanner.overlap;
    let mut bytes = vec![0; BLOCK + overlap];
    let mut retained = 0;
    loop {
        // Reserve the overlap even on the first read. Full reads then give
        // BLAKE3 a power of two of fresh bytes on every update.
        let n = file.read(&mut bytes[retained..retained + BLOCK])?;
        if n == 0 {
            break;
        }
        let end = retained + n;
        if scanner.contains(&bytes[..end]) {
            return Ok(false);
        }
        if let Some(hash) = &mut hash {
            hash.update(&bytes[retained..end]);
        }
        retained = overlap.min(end);
        bytes.copy_within(end - retained..end, 0);
    }
    Ok(true)
}

/// The store's shared lock keeps the manifest and its objects alive until
/// the writer publishes the local fingerprint and commits this index update.
pub(crate) struct Publication {
    local_turn: Option<super::locking::StorageLock>,
    local_registry: bool,
    validation: Option<Box<pipeline::Validation>>,
    cache: Arc<UnitCache>,
    key: LookupKey,
    candidate: Candidate,
}

fn registry_request(request: ContentHash, key: Option<LookupKey>) -> ContentHash {
    let Some(key) = key else {
        return request;
    };
    let mut hash = KeyHasher::new("local-registry-request-v1");
    hash.hash_field("location", b"", key.as_hash());
    hash.hash_field("request", b"", request);
    hash.finish_hash()
}

struct Matched {
    key: LookupKey,
    entry: ContentHash,
    manifest: Manifest,
}

impl Publication {
    pub(crate) fn entry(&self) -> ContentHash {
        self.candidate.entry
    }

    /// A private incremental snapshot cannot defer validation to the
    /// scheduler. Skip it if any dependency is still provisional.
    pub(crate) fn finalized_entry(&self) -> Option<ContentHash> {
        self.validation.is_none().then_some(self.entry())
    }

    pub(crate) fn publish(
        self,
        report: Option<&report::Measurement>,
        receipt: Option<blake3::Hash>,
    ) -> PublicationStatus {
        // A retry closes admission before draining the remaining workers.
        // Successful workers can still publish concurrently with one another.
        let attempt = self.cache.admission.read().unwrap();
        if matches!(*attempt, pipeline::Attempt::Abandoned) {
            return PublicationStatus::Abandoned;
        }
        if let Some(_turn) = self.local_turn {
            debug_assert!(self.validation.is_none());
            return match self.cache.store.update_index(self.key, self.candidate) {
                Ok(()) => PublicationStatus::Local,
                Err(error) => {
                    tracing::debug!(%error, "failed to publish local split DWARF");
                    PublicationStatus::IndexError
                }
            };
        }
        if let Some(validation) = self.validation {
            return self.cache.defer(
                self.key,
                self.candidate,
                self.local_registry,
                validation,
                report,
                receipt,
            );
        }
        self.cache
            .publish(self.key, self.candidate, self.local_registry, receipt)
    }
}

impl UnitCache {
    fn publish(
        &self,
        key: LookupKey,
        candidate: Candidate,
        local_registry: bool,
        receipt: Option<blake3::Hash>,
    ) -> PublicationStatus {
        #[cfg(target_os = "linux")]
        let entry = candidate.entry;
        #[cfg(not(target_os = "linux"))]
        let _ = receipt;
        let upload = self
            .persistence
            .as_ref()
            .filter(|_| !local_registry)
            .map(|tier| (tier, tier.announce_build(key, &candidate)));
        if let Err(error) = self.store.update_index(key, candidate) {
            tracing::debug!(%error, "failed to publish cached compilation");
            return PublicationStatus::IndexError;
        }
        // A failed remote upload does not undo the local publication.
        #[cfg(target_os = "linux")]
        if let Some(receipt) = receipt
            && !self.verifying()
        {
            authorship::record(&self.store.layout.root, entry, receipt);
        }
        match upload {
            None => PublicationStatus::Local,
            Some((_, Err(error))) => {
                tracing::debug!(%error, "could not queue storage upload");
                PublicationStatus::QueueError
            }
            Some((tier, Ok(upload))) => {
                tier.submit(upload);
                PublicationStatus::Submitted
            }
        }
    }
}

/// Each field is a sequence of length-delimited bytes. Field names define
/// arity and separate normalized paths from literal command arguments.
struct KeyHasher(blake3::Hasher);

impl KeyHasher {
    fn new(domain: &str) -> Self {
        let mut hash = Self(blake3::Hasher::new());
        hash.bytes(domain.as_bytes());
        hash
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    fn field(&mut self, tag: &str, value: &[u8]) {
        self.bytes(tag.as_bytes());
        self.bytes(value);
    }

    fn str_field(&mut self, tag: &str, value: &str) {
        self.field(tag, value.as_bytes());
    }

    fn opt_str_field(&mut self, tag: &str, key: &str, value: Option<&str>) {
        self.str_field(tag, key);
        match value {
            Some(value) => self.str_field("present", value),
            None => self.field("absent", b""),
        }
    }

    fn hash_field(&mut self, tag: &str, name: &[u8], digest: ContentHash) {
        self.field(tag, name);
        self.bytes(digest.to_hex().as_str().as_bytes());
    }

    fn checkpoint(&self) -> ContentHash {
        self.0.finalize().into()
    }

    fn finish_hash(self) -> ContentHash {
        self.0.finalize().into()
    }

    fn finish_key(self) -> LookupKey {
        LookupKey::from_hash(self.finish_hash())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_storage::store::{OutputDigest, encode_manifest};

    #[cfg(target_os = "linux")]
    #[test]
    fn linker_requires_effective_execute_access() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ld.bfd");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!can_execute(&path));
        // Root can execute a file if any execute bit is set.
        if path.metadata().unwrap().uid() != 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o645)).unwrap();
            assert!(!can_execute(&path));
        }
    }

    #[test]
    fn direct_build_input_clears_ancestor_evidence() {
        let prefix = ContentHash::of_bytes(b"same request before build directory");
        let locate = |build: &str, inputs: &[CandidateFile]| {
            let located = external::Located {
                digest: ContentHash::of_bytes(build.as_bytes()),
                before_build: Some(prefix),
            };
            bind_generated_inputs(located, Path::new(build), inputs)
        };
        let mut input = CandidateFile {
            path: RootedPath::Pkg(b"src/lib.rs".to_vec()),
            digest: InputDigest::Blake3(ContentHash::of_bytes(b"same contents")),
        };
        let first = locate("first", std::slice::from_ref(&input));
        let second = locate("second", std::slice::from_ref(&input));
        assert_ne!(first.digest, second.digest);
        assert_eq!(first.before_build, Some(prefix));
        assert_eq!(second.before_build, Some(prefix));

        input.path = RootedPath::Build(b"out/private.rs".to_vec());
        for (path, original) in [("first", first), ("second", second)] {
            let direct = locate(path, std::slice::from_ref(&input));
            assert_ne!(direct.digest, original.digest);
            assert_eq!(direct.before_build, None);
        }
    }

    #[test]
    fn cancelled_directory_must_be_real_and_confined() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("input"), "ok").unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let files = BTreeMap::from([(PathBuf::from("input"), ContentHash::of_bytes(b"ok"))]);
        let accepts = |path: &str| verified_input(root, Path::new(path), &files).is_some();
        assert!(accepts("src/../input"));
        assert!(within_root(Path::new("src/../input")));
        assert!(!within_root(Path::new("../sibling/input")));
        assert!(!within_root(Path::new("src/../../sibling/input")));
        for path in [
            "../input",
            "src/../../input",
            "missing/../input",
            "input/../input",
            "/input",
        ] {
            assert!(!accepts(path), "{path}");
        }
        #[cfg(unix)]
        {
            fs::remove_dir(root.join("src")).unwrap();
            std::os::unix::fs::symlink(root, root.join("src")).unwrap();
            assert!(!accepts("src/../input"));
        }
    }

    #[test]
    fn command_fields_are_ordered_and_unambiguous() {
        let digest = |args: &[&str]| {
            let mut hash = KeyHasher::new("test");
            for arg in args {
                hash.str_field("arg", arg);
            }
            hash.finish_hash()
        };
        assert_ne!(digest(&["a", "bc"]), digest(&["ab", "c"]));
        assert_ne!(digest(&["a", "b"]), digest(&["b", "a"]));
        let mut output = KeyHasher::new("test");
        output.field("out-dir", b"");
        assert_ne!(output.finish_hash(), digest(&["out-dir"]));
    }

    #[test]
    #[cfg(unix)]
    fn input_relative_preserves_walkdir_spelling() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let src = base.join("pkg/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("λ.rs"), "").unwrap();
        symlink("src/λ.rs", base.join("pkg/link")).unwrap();
        symlink("pkg", base.join("alias")).unwrap();
        // Apple filesystems can reject non-UTF-8 filenames.
        #[cfg(not(target_vendor = "apple"))]
        {
            use std::os::unix::ffi::OsStrExt as _;
            fs::write(src.join(OsStr::from_bytes(b"bad-\xff")), "").unwrap();
        }

        for spelling in ["pkg", "pkg/.", "pkg/", "pkg//", "pkg//src/..", "alias"] {
            let root = base.join(spelling);
            for entry in walkdir::WalkDir::new(&root) {
                let entry = entry.unwrap();
                // Path equality would hide changes to separators and dots.
                assert_eq!(
                    input_relative(&root, &entry).unwrap().as_os_str(),
                    entry.path().strip_prefix(&root).unwrap().as_os_str(),
                    "{root:?} {entry:?}"
                );
            }
        }
    }

    #[test]
    fn recheck_complete_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let module = root.join("module.rs");
        let extra = root.join("added.rs");
        let bytes = vec![1; 64 * 1024 + 3];
        fs::write(&module, &bytes).unwrap();
        fs::write(root.join("empty"), "").unwrap();
        let expected = package_snapshot(root, &[], None).unwrap();
        assert_eq!(
            expected.files[Path::new("module.rs")],
            ContentHash::of_bytes(&bytes)
        );
        assert!(unchanged_inputs(root, &[], None, &expected));
        fs::write(&extra, "").unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
        fs::remove_file(extra).unwrap();
        fs::write(&module, vec![2; bytes.len()]).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
        fs::remove_file(module).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
    }

    #[test]
    #[cfg(unix)]
    fn workspace_output_alias_is_bounded_and_rechecked() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let link = root.join("target");
        let dir = root.join("real");
        fs::create_dir(&dir).unwrap();
        symlink("real", &link).unwrap();
        let links = SourceLinks::Workspace {
            outputs: BTreeMap::from([(link.clone(), dir.clone())]),
            root: root.to_owned(),
            build: link.clone(),
            target: link.clone(),
        };
        let excluded = [link.clone(), dir.clone()];
        let snapshot = || package_snapshot(root, &excluded, Some(&links));
        let before = snapshot().unwrap();
        let unchanged = || unchanged_inputs(root, &excluded, Some(&links), &before);
        fs::write(dir.join("artifact"), "generated").unwrap();
        assert!(unchanged());
        for path in [
            "target", "target/.", "./real", "../real", "real/.", "real/", ".git",
        ] {
            assert!(output_sibling(root, Path::new(path)).is_none(), "{path}");
        }
        assert!(output_sibling(root, &dir).is_none());
        fs::write(dir.join("mod.rs"), "").unwrap();
        assert!(!unchanged());
        fs::remove_file(dir.join("mod.rs")).unwrap();
        assert!(unchanged());
        fs::remove_file(&link).unwrap();
        assert!(!unchanged());
        assert!(snapshot().is_none());
        fs::create_dir(&link).unwrap();
        assert!(snapshot().is_none());
        fs::remove_dir(&link).unwrap();
        fs::create_dir(root.join("other")).unwrap();
        symlink("other", &link).unwrap();
        assert!(snapshot().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn directory_aliases_require_a_fully_covered_target() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("pkg/sub");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("data"), "original").unwrap();
        let link = root.join("alias");
        symlink("pkg/sub", &link).unwrap();
        let expected = package_snapshot(root, &[], None).unwrap();
        assert!(unchanged_inputs(root, &[], None, &expected));
        assert!(package_snapshot(root, &[root.join("pkg")], None).is_none());
        assert!(package_snapshot(root, std::slice::from_ref(&link), None).is_none());
        assert!(snapshot(root).is_none());
        fs::write(dir.join("data"), "changed").unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
        fs::write(dir.join("data"), "original").unwrap();
        fs::remove_file(&link).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
        symlink("pkg", &link).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));

        fs::create_dir(root.join(".git")).unwrap();
        symlink("pkg", root.join("other")).unwrap();
        for target in [
            "..",
            ".",
            "missing/../pkg",
            "pkg/sub/data",
            ".git",
            "other/sub",
            "alias",
        ] {
            fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
            assert!(package_snapshot(root, &[], None).is_none(), "{target}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn workspace_file_links_require_plain_components_and_matching_contents() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let package = root.join("member");
        fs::create_dir(&package).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir(root.join("target")).unwrap();
        for name in ["data", "other", ".git/data", "target/data"] {
            fs::write(root.join(name), "before").unwrap();
        }
        symlink("data", root.join("alias")).unwrap();
        let links = SourceLinks::Workspace {
            outputs: BTreeMap::new(),
            root: root.to_owned(),
            build: root.join("build"),
            target: root.join("target"),
        };
        let link = package.join("link");
        symlink("../data", &link).unwrap();
        let snapshot = || package_snapshot(&package, &[], Some(&links));
        let expected = snapshot().unwrap();
        let unchanged = || unchanged_inputs(&package, &[], Some(&links), &expected);
        assert!(unchanged());
        fs::write(root.join("data"), "after").unwrap();
        assert!(!unchanged());
        fs::remove_file(&link).unwrap();
        symlink("../other", &link).unwrap();
        assert!(!unchanged());
        for target in [
            "../alias",
            "../.git/data",
            "../target/data",
            "../../escape",
            "../data/",
        ] {
            fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
            assert!(snapshot().is_none(), "{target}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn nested_links_track_missing_ancestors_without_escaping() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let web = root.join("web/docs");
        fs::create_dir_all(&web).unwrap();
        let link = web.join("book");
        symlink("../../book/html/", &link).unwrap();
        let missing = package_snapshot(root, &[], None).unwrap();
        assert!(unchanged_inputs(root, &[], None, &missing));
        assert!(package_snapshot(root, &[root.join("book")], None).is_none());
        fs::create_dir(root.join("book")).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &missing));
        let partial = package_snapshot(root, &[], None).unwrap();
        fs::create_dir(root.join("book/html")).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &partial));
        let present = package_snapshot(root, &[], None).unwrap();
        assert!(unchanged_inputs(root, &[], None, &present));
        symlink("../book", root.join("web/alias")).unwrap();
        for target in [
            "../../..",
            "../../.git",
            "../alias/html",
            "../docs",
            "/book",
            "../../book/missing/..",
        ] {
            fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
            assert!(package_snapshot(root, &[], None).is_none(), "{target}");
        }
    }

    #[test]
    fn restored_mtime_does_not_hide_large_package_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        fs::write(&path, vec![1; 128 * 1024]).unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let expected = package_snapshot(dir.path(), &[], None).unwrap();
        assert!(unchanged_inputs(dir.path(), &[], None, &expected));
        assert_eq!(expected.large_files[Path::new("input")], 128 * 1024);
        fs::write(&path, vec![2; 256 * 1024]).unwrap();
        assert!(!unchanged_inputs(dir.path(), &[], None, &expected));
        fs::write(&path, vec![2; 128 * 1024]).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(!unchanged_inputs(dir.path(), &[], None, &expected));
    }

    #[test]
    fn changed_package_bytes_change_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let package = tmp.path().join("pkg");
        fs::create_dir(&package).unwrap();
        fs::write(package.join("input"), "one").unwrap();
        let before = package_snapshot(&package, &[], None).unwrap();
        fs::write(package.join("input"), "two").unwrap();
        assert_ne!(
            before.files,
            package_snapshot(&package, &[], None).unwrap().files
        );
    }

    #[test]
    fn compiler_messages_do_not_change_the_output() -> CargoResult<()> {
        let manifest = |diagnostics, name: &str| -> CargoResult<OutputDigest> {
            let file = StoredFile {
                hash: ContentHash::of_bytes(b"contents"),
                mode: None,
            };
            OutputDigest::of_manifest(&encode_manifest(&Manifest {
                diagnostics,
                local_rlib_v1: BTreeMap::new(),
                files: BTreeMap::from([(name.into(), file)]),
                request: ContentHash::of_bytes(b"request"),
                inputs: Vec::new(),
                env: Vec::new(),
            })?)
        };
        let silent = manifest(Diagnostics::Silent, "lib.rlib")?;
        let unused = Diagnostics::UnusedExterns(vec!["dep".to_owned()]);
        assert_eq!(manifest(unused, "lib.rlib")?, silent);
        assert_ne!(manifest(Diagnostics::Silent, "other.rlib")?, silent);
        Ok(())
    }

    #[test]
    fn scan_artifact_across_short_reads() {
        use std::io::Read;

        let scanner = ArtifactScanner::new([b"/path/to/source".to_vec()]);
        let start = b"abc/path";
        let middle = b"/to/";
        let chunks = || start.as_slice().chain(middle.as_slice());
        let leaking = chunks().chain(b"source".as_slice());
        assert!(!scan_artifact(leaking, &scanner, None).unwrap());

        let tail = vec![42; 128 * 1024 + 3];
        let clean = chunks().chain(tail.as_slice());
        let mut hash = blake3::Hasher::new();
        assert!(scan_artifact(clean, &scanner, Some(&mut hash)).unwrap());
        let expected = [start.as_slice(), middle.as_slice(), &tail].concat();
        assert_eq!(hash.finalize(), blake3::hash(&expected));
    }

    #[test]
    fn scan_physical_aliases_across_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("artifact");
        for n in [2, 15] {
            let scanner = ArtifactScanner::new((0..n).map(|i| format!("/{i}/source").into_bytes()));
            let mut bytes = vec![0; 65534];
            bytes.extend_from_slice(b"/1/source");
            fs::write(&path, &bytes).unwrap();
            assert!(artifact_digest(&path, &scanner).unwrap().is_none());
            bytes.pop();
            fs::write(&path, &bytes).unwrap();
            assert_eq!(
                artifact_digest(&path, &scanner).unwrap(),
                Some(ContentHash::of_bytes(&bytes))
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_wide_and_raw_paths_in_binary_artifacts() {
        let roots = [PathBuf::from("/work/one"), PathBuf::from("/work/two")];
        let scanner = ArtifactScanner::physical(&roots);
        let path = roots[0].to_str().unwrap();
        let be: Vec<_> = path.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let le: Vec<_> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for needle in [path.as_bytes(), &be, &le] {
            for split in 0..=needle.len() {
                let mut bytes = vec![0; 65536 - split];
                bytes.extend_from_slice(needle);
                bytes.resize(2 * 65536, 0);
                assert!(!scan_artifact(&bytes[..], &scanner, None).unwrap());
            }
        }

        // A fragment missing the leading BE byte and trailing LE byte
        // matches the filter, but neither spelling occurs in the file.
        let mut bytes = vec![0; 65536];
        bytes[1023] = 1;
        bytes[1024..1024 + be.len() - 1].copy_from_slice(&be[1..]);
        bytes[1024 + be.len() - 1] = 1;
        assert!(!scanner.contains(&bytes));
    }
}
