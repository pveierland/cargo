//! Try checking against already built libraries.
//!
//! Change units, never paths or fingerprints. Check consumers get new identities
//! through the ordinary recursive metadata calculation. Keep the original graph
//! intact until every substituted producer and its prerequisites prove fresh.

use cargo_util::collections::{HashMap, HashSet};
use cargo_util_schemas::core::CrateType;
use itertools::Itertools as _;

use crate::compiler::unit_graph::UnitGraph;
use crate::compiler::{
    BuildContext, BuildRunner, Compilation, CompileKind, CompileMode, Unit, UnitIndex, UnitInterner,
};
use crate::util::CargoResult;
use crate::workspace::{PackageId, TargetKind};

pub(super) struct RawGraph {
    pub(super) graph: UnitGraph,
    pub(super) roots: Vec<Unit>,
    pub(super) to_host: CompileKind,
}

pub(super) fn compile<'gctx>(
    bcx: &mut BuildContext<'_, 'gctx>,
    interner: &UnitInterner,
    mut raw: RawGraph,
) -> CargoResult<Compilation<'gctx>> {
    // Rebuild from the resolved graph before host and target sharing.
    // Only exclusions survive a release of the locks. Each layout can
    // exclude missing packages once. Independently, a workspace attempt
    // can drop members or a cache attempt can drop scripts, in either order.
    let mut selection = Selection {
        members: bcx.can_reuse_workspace(),
        scripts: bcx.can_reuse_observed_scripts(),
        missing: HashSet::default(),
    };
    let mut fallback = None;
    loop {
        let can_filter = selection.missing.is_empty();
        let may_retry = can_filter || selection.scripts || selection.members;
        if let Some(candidate) = Candidate::new(bcx, interner, &mut raw, &selection, may_retry) {
            selection.members = candidate.has_members;
            selection.scripts = candidate.has_scripts;
            let original_graph = std::mem::replace(&mut bcx.unit_graph, candidate.graph);
            let original_indices = std::mem::replace(&mut bcx.unit_to_index, candidate.indices);
            let original_roots = std::mem::replace(&mut bcx.roots, candidate.roots);
            let result = BuildRunner::try_reuse_build(bcx, &candidate.producers, fallback);
            bcx.unit_graph = original_graph;
            bcx.unit_to_index = original_indices;
            bcx.roots = original_roots;
            match result? {
                Ok(compilation) => return Ok(compilation),
                Err(mut previous) => {
                    let missing = std::mem::take(&mut previous.missing_inputs);
                    fallback = Some(previous);
                    if can_filter && !missing.is_empty() {
                        selection.missing = missing;
                        continue;
                    }
                }
            }
        }
        if selection.members {
            selection.members = false;
        } else if selection.scripts {
            selection.scripts = false;
        } else {
            break;
        }
    }
    match fallback {
        Some(previous) => previous.compile(bcx),
        None => {
            tracing::debug!(target: "cargo::check_reuse", "no compatible registry graph");
            BuildRunner::new(bcx)?.compile_default()
        }
    }
}

struct Selection {
    members: bool,
    scripts: bool,
    missing: HashSet<PackageId>,
}

struct Candidate {
    has_members: bool,
    has_scripts: bool,
    graph: UnitGraph,
    indices: HashMap<Unit, UnitIndex>,
    roots: Vec<Unit>,
    producers: HashSet<Unit>,
}

impl Candidate {
    fn new(
        bcx: &BuildContext<'_, '_>,
        interner: &UnitInterner,
        raw: &mut RawGraph,
        selection: &Selection,
        may_retry: bool,
    ) -> Option<Self> {
        let to_host = raw.to_host;
        if !bcx.can_reuse_build()
            || bcx.gctx.cli_unstable().dual_proc_macros
            || raw.roots.iter().any(|root| {
                !root.mode.is_check()
                    || !root.is_local()
                    || !(root.target.is_bin() || plain_library(root))
            })
        {
            tracing::debug!(target: "cargo::check_reuse", "unsupported check configuration or targets");
            return None;
        }

        // Before sharing, a normal runtime library still has an explicit
        // target kind, while its build-dependency twin is a host unit.
        let mut replacements = HashMap::default();
        let mut eligible = HashMap::default();
        let mut has_members = false;
        let mut has_scripts = false;
        for unit in raw.graph.keys() {
            let source = unit.pkg.package_id().source_id();
            if !unit.mode.is_check() {
                continue;
            }
            // A procedural macro can observe rustc's --emit and expand
            // differently in Check, even with fresh local Build outputs.
            if !eligible_closure(bcx, &raw.graph, unit, selection, &mut eligible) {
                continue;
            }
            if unit.kind != to_host {
                return None;
            }
            if !source.is_registry() {
                has_members = true;
            } else if unit.pkg.summary().checksum().is_none()
                || !bcx
                    .packages
                    .sources()
                    .get(source)?
                    .replaced_source_id()
                    .is_registry()
            {
                tracing::debug!(target: "cargo::check_reuse", "unsupported registry dependency {}", unit.pkg);
                return None;
            }
            if selection.scripts
                && raw.graph[unit]
                    .iter()
                    .any(|edge| edge.unit.mode.is_run_custom_build())
            {
                has_scripts = true;
            }
            let built = interner.intern(
                &unit.pkg,
                &unit.target,
                unit.profile.clone(),
                unit.kind,
                CompileMode::Build,
                unit.features.clone(),
                unit.rustflags.clone(),
                unit.rustdocflags.clone(),
                unit.links_overrides.clone(),
                unit.is_std,
                unit.dep_hash,
                unit.artifact,
                unit.artifact_target_for_features,
                unit.skip_non_compile_time_dep,
            );
            replacements.insert(unit.clone(), built);
        }
        if replacements.is_empty() {
            return None;
        }

        // The final attempt can consume the graph.
        let graph = if may_retry {
            raw.graph.clone()
        } else {
            std::mem::take(&mut raw.graph)
        };
        let mut alternate = UnitGraph::default();
        for (unit, mut deps) in graph {
            for dep in &mut deps {
                if let Some(built) = replacements.get(&dep.unit) {
                    dep.unit = built.clone();
                }
            }
            let mapped = replacements.get(&unit).cloned().unwrap_or(unit);
            if (!mapped.mode.is_check() && deps.iter().any(|d| d.unit.mode.is_check()))
                || !deps.is_sorted()
                || alternate.insert(mapped, deps).is_some()
            {
                // Only Cargo's sharing pass may coalesce units. Preserve
                // original edge order, declining unusual sort policies.
                return None;
            }
        }

        let (roots, mapping, graph) =
            super::rebuild_unit_graph_shared(interner, alternate, &raw.roots, Some(to_host), false);
        let producers = replacements
            .values()
            .map(|unit| mapping.get(unit).cloned())
            .collect::<Option<HashSet<_>>>()?;
        let indices = graph
            .keys()
            .sorted()
            .enumerate()
            .map(|(i, unit)| (unit.clone(), UnitIndex(i as u64)))
            .collect();
        Some(Self {
            has_members,
            has_scripts,
            graph,
            indices,
            roots,
            producers,
        })
    }
}

// Only ordinary libraries are substituted. A script is a
// prerequisite to verify, never a replacement or a reason to run a Build.
fn eligible_closure(
    bcx: &BuildContext<'_, '_>,
    graph: &UnitGraph,
    unit: &Unit,
    selection: &Selection,
    memo: &mut HashMap<Unit, bool>,
) -> bool {
    if let Some(&eligible) = memo.get(unit) {
        return eligible;
    }
    let installed = bcx.may_have_installed_inputs();
    // Exclude all variants and all consumers of any unproved package.
    let eligible = !selection.missing.contains(&unit.pkg.package_id())
        && unit.mode.is_check()
        && (unit.pkg.package_id().source_id().is_registry()
            || (selection.members && bcx.check_member(unit)))
        && plain_library(unit)
        // An installed library receipt binds at most one run.
        && (!installed || graph[unit]
            .iter()
            .filter(|edge| edge.unit.mode.is_run_custom_build())
            .at_most_one()
            .is_ok())
        && graph[unit].iter().all(|edge| {
            let dep = &edge.unit;
            if dep.mode.is_run_custom_build() {
                // A local retry already excludes owners affected by missing
                // script dependencies in the original Build graph.
                // Installed inputs also need a verified script receipt.
                !installed || (selection.scripts && own_script(bcx, graph, unit, dep, selection))
            } else {
                eligible_closure(bcx, graph, dep, selection, memo)
            }
        });
    memo.insert(unit.clone(), eligible);
    eligible
}

// A run without an executable can be overridden. Additional edges can
// supply native metadata, artifacts, macros or other unverified inputs.
fn own_script(
    bcx: &BuildContext<'_, '_>,
    graph: &UnitGraph,
    owner: &Unit,
    run: &Unit,
    selection: &Selection,
) -> bool {
    let [edge] = graph[run].as_slice() else {
        return false;
    };
    let host = &edge.unit;
    run.pkg == owner.pkg
        && run.kind == owner.kind
        && run.features == owner.features
        && run.target.is_custom_build()
        && host.pkg == run.pkg
        && host.target == run.target
        && host.features == run.features
        && bcx.check_script_inputs(graph, host).is_some_and(|deps| {
            deps.iter()
                .all(|edge| !selection.missing.contains(&edge.unit.pkg.package_id()))
        })
}

fn plain_library(unit: &Unit) -> bool {
    matches!(unit.target.kind(), TargetKind::Lib(types)
        if matches!(types.as_slice(), [CrateType::Lib | CrateType::Rlib]))
}
