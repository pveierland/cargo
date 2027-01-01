//! [`BuildContext`] is a (mostly) static information about a build task.

use cargo_util::collections::{HashMap, HashSet};

use crate::compiler::BuildConfig;
use crate::compiler::CompileKind;
use crate::compiler::Unit;
use crate::compiler::UnitIndex;
use crate::compiler::unit_graph::{UnitDep, UnitGraph};
use crate::context::GlobalContext;
use crate::util::Rustc;
use crate::util::errors::CargoResult;
use crate::util::interning::InternedString;
use crate::util::logger::BuildLogger;
use crate::workspace::PackageSet;
use crate::workspace::Workspace;
use crate::workspace::dependency::DepKind;
use crate::workspace::profiles::Profiles;

mod target_info;
pub use self::target_info::FileFlavor;
pub use self::target_info::FileType;
pub use self::target_info::RustcTargetData;
pub use self::target_info::TargetInfo;

/// The build context, containing complete information needed for a build task
/// before it gets started.
///
/// It is intended that this is mostly static information. Stuff that mutates
/// during the build can be found in the parent [`BuildRunner`]. (I say mostly,
/// because this has internal caching, but nothing that should be observable
/// or require &mut.)
///
/// As a result, almost every field on `BuildContext` is public, including
///
/// * a resolved [`UnitGraph`] of your dependencies,
/// * a [`Profiles`] containing compiler flags presets,
/// * a [`RustcTargetData`] containing host and target platform information,
/// * and a [`PackageSet`] for further package downloads,
///
/// just to name a few. Learn more on each own documentation.
///
/// # How to use
///
/// To prepare a build task, you may not want to use [`BuildContext::new`] directly,
/// since it is often too lower-level.
/// Instead, [`ops::create_bcx`] is usually what you are looking for.
///
/// After a `BuildContext` is built, the next stage of building is handled in [`BuildRunner`].
///
/// [`BuildRunner`]: crate::compiler::BuildRunner
/// [`ops::create_bcx`]: crate::ops::create_bcx
pub struct BuildContext<'a, 'gctx> {
    /// The workspace the build is for.
    pub ws: &'a Workspace<'gctx>,

    /// The cargo context.
    pub gctx: &'gctx GlobalContext,

    /// Build logger for `-Zbuild-analysis`.
    pub logger: Option<&'a BuildLogger>,

    /// This contains a collection of compiler flags presets.
    pub profiles: Profiles,

    /// Configuration information for a rustc build.
    pub build_config: &'a BuildConfig,

    /// Associated [`DepKind`]s for root targets
    pub selected_dep_kinds: DepKindSet,

    /// Extra compiler args for either `rustc` or `rustdoc`.
    pub extra_compiler_args: HashMap<Unit, Vec<String>>,

    /// Package downloader.
    ///
    /// This holds ownership of the `Package` objects.
    pub packages: PackageSet<'gctx>,

    /// Information about rustc and the target platform.
    pub target_data: RustcTargetData<'gctx>,

    /// The root units of `unit_graph` (units requested on the command-line).
    pub roots: Vec<Unit>,

    /// The dependency graph of units to compile.
    pub unit_graph: UnitGraph,

    /// A map from unit to index.
    pub unit_to_index: HashMap<Unit, UnitIndex>,

    /// Reverse-dependencies of documented units, used by the `rustdoc --scrape-examples` flag.
    pub scrape_units: Vec<Unit>,

    /// The list of all kinds that are involved in this build
    pub all_kinds: HashSet<CompileKind>,
}

impl<'a, 'gctx> BuildContext<'a, 'gctx> {
    pub fn new(
        ws: &'a Workspace<'gctx>,
        logger: Option<&'a BuildLogger>,
        packages: PackageSet<'gctx>,
        build_config: &'a BuildConfig,
        selected_dep_kinds: DepKindSet,
        profiles: Profiles,
        extra_compiler_args: HashMap<Unit, Vec<String>>,
        target_data: RustcTargetData<'gctx>,
        roots: Vec<Unit>,
        unit_graph: UnitGraph,
        unit_to_index: HashMap<Unit, UnitIndex>,
        scrape_units: Vec<Unit>,
    ) -> CargoResult<BuildContext<'a, 'gctx>> {
        let all_kinds = unit_graph
            .keys()
            .map(|u| u.kind)
            .chain(build_config.requested_kinds.iter().copied())
            .chain(std::iter::once(CompileKind::Host))
            .collect();

        Ok(BuildContext {
            ws,
            gctx: ws.gctx(),
            logger,
            profiles,
            build_config,
            selected_dep_kinds,
            extra_compiler_args,
            packages,
            target_data,
            roots,
            unit_graph,
            unit_to_index,
            scrape_units,
            all_kinds,
        })
    }

    /// Shared and virtual layouts can contain installed host binaries or
    /// generated files. Require a local proof for the whole dependency tree.
    pub(crate) fn may_have_installed_inputs(&self) -> bool {
        self.gctx.cli_unstable().build_cache || self.gctx.virtual_paths.is_some()
    }

    /// Mutable members need a source proof produced and consumed locally.
    pub(crate) fn can_reuse_workspace(&self) -> bool {
        let flags = self.gctx.cli_unstable();
        flags.check_reuse_workspace
            && cfg!(target_os = "linux")
            && !self.may_have_installed_inputs()
            && !flags.shared_object_storage
            && !flags.binary_dep_depinfo
    }

    /// Apply the same restrictions before graph sharing and when reading or
    /// writing evidence. A library next to a requested binary is primary too.
    pub(crate) fn check_member(&self, unit: &Unit) -> bool {
        self.can_reuse_workspace()
            && unit.is_local()
            && unit.pkg.package_id().source_id().is_path()
            && unit.target.is_lib()
            && !unit.target.proc_macro()
            && !unit.pkg.has_custom_build()
            && unit.pkg.manifest().links().is_none()
            && unit.profile.codegen_backend.is_none()
            && self.ws.is_member(&unit.pkg)
            && unit.pkg.root() != self.ws.root()
            && unit.pkg.root().starts_with(self.ws.root())
            && self.roots.iter().all(|root| root.pkg != unit.pkg)
    }

    /// Only platforms with script observation can prove local script output.
    pub(crate) fn can_reuse_observed_scripts(&self) -> bool {
        cfg!(all(target_os = "linux", target_arch = "x86_64"))
            && self.gctx.cli_unstable().build_cache
    }

    /// Script prerequisites that the Check proof can cover. Apply the same
    /// rule before graph sharing and to the actual units after sharing.
    /// Only a complete host link can consume the helper's final archive.
    pub(crate) fn check_script_inputs<'g>(
        &self,
        graph: &'g UnitGraph,
        host: &Unit,
    ) -> Option<&'g [UnitDep]> {
        use crate::compiler::CompileMode;
        use crate::workspace::TargetKind;
        use cargo_util_schemas::core::CrateType;

        if !self.can_reuse_observed_scripts()
            || !host.kind.is_host()
            || host.mode != CompileMode::Build
            || !host.target.is_custom_build()
            || host.pkg.manifest().links().is_some()
            || !host.pkg.package_id().source_id().is_registry()
        {
            return None;
        }
        let deps = graph.get(host)?.as_slice();
        let edge = match deps {
            [] => return Some(deps),
            [edge] => edge,
            _ => return None,
        };
        let helper = &edge.unit;
        let source = helper.pkg.package_id().source_id();
        (helper.kind.is_host()
            && helper.mode == CompileMode::Build
            && matches!(helper.target.kind(), TargetKind::Lib(types)
                if matches!(types.as_slice(), [CrateType::Lib | CrateType::Rlib]))
            && !helper.profile.incremental
            && !helper.pkg.has_custom_build()
            && helper.pkg.manifest().links().is_none()
            && graph.get(helper)?.is_empty()
            && source.is_registry()
            && helper.pkg.summary().checksum().is_some()
            && self
                .packages
                .sources()
                .get(source)?
                .replaced_source_id()
                .is_registry())
        .then_some(deps)
    }

    /// Shared restrictions for recording Build products and consuming them on Check.
    pub(crate) fn can_reuse_build(&self) -> bool {
        let config = self.build_config;
        let unstable = self.gctx.cli_unstable();
        let installed = self.may_have_installed_inputs();
        !(config.dry_run
            || config.unit_graph
            || config.requested_profile.as_str() != "dev"
            || config.requested_kinds != [CompileKind::Host]
            || config.force_rebuild
            || config.compile_time_deps_only
            || config.future_incompat_report
            || config.timing_report
            || config.sbom
            || config.export_dir.is_some()
            || config.primary_unit_rustc.is_some()
            || config.rustfix_diagnostic_server.borrow().is_some()
            || self.logger.is_some()
            || !self.extra_compiler_args.is_empty()
            || self.rustc().wrapper.is_some()
            || self.rustc().workspace_wrapper.is_some()
            || self.gctx.extra_verbose()
            || (installed && unstable.shared_object_storage)
            || (unstable.build_cache
                && unstable
                    .build_cache_script
                    .as_ref()
                    .is_some_and(|script| script.generator.is_some()))
            || self
                .gctx
                .virtual_paths
                .as_ref()
                .is_some_and(|paths| paths.seed_budget().is_some())
            || (unstable.build_cache
                && self.gctx.virtual_paths.is_none()
                && !matches!(
                    crate::shared_storage::tier::seed_budget(self.gctx),
                    Ok(None)
                ))
            || unstable.fine_grain_locking
            || self.unit_graph.keys().any(|unit| {
                unit.artifact.is_true()
                    || unit.is_std
                    || (installed && unit.profile.codegen_backend.is_some())
                    || !unit.rustflags.is_empty()
                    || !unit.profile.rustflags.is_empty()
                    || !unit.links_overrides.is_empty()
                    || unit.pkg.manifest().metabuild().is_some()
                    || unit.mode.is_any_test()
            }))
    }

    /// Information of the `rustc` this build task will use.
    pub fn rustc(&self) -> &Rustc {
        &self.target_data.rustc
    }

    /// Gets the host architecture tuple.
    ///
    /// For example, `x86_64-unknown-linux-gnu`, would be
    /// - machine: `x86_64`,
    /// - hardware-platform: `unknown`,
    /// - operating system: `linux-gnu`.
    pub fn host_triple(&self) -> InternedString {
        self.target_data.rustc.host
    }

    /// Gets the number of jobs specified for this build.
    pub fn jobs(&self) -> u32 {
        self.build_config.jobs
    }

    /// Extra compiler args for either `rustc` or `rustdoc`.
    ///
    /// As of now, these flags come from the trailing args of either
    /// `cargo rustc` or `cargo rustdoc`.
    pub fn extra_args_for(&self, unit: &Unit) -> Option<&Vec<String>> {
        self.extra_compiler_args.get(unit)
    }

    /// Whether the build logger needs process resource usage.
    pub fn capture_rusage(&self) -> bool {
        self.logger.is_some()
    }
}

#[derive(Copy, Clone, Default, Debug)]
pub struct DepKindSet {
    pub build: bool,
    pub normal: bool,
    pub dev: bool,
}

impl DepKindSet {
    pub fn contains(&self, kind: DepKind) -> bool {
        match kind {
            DepKind::Build => self.build,
            DepKind::Normal => self.normal,
            DepKind::Development => self.dev,
        }
    }
}
