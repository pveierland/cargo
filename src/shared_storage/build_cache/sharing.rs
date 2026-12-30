//! Apply the workspace and user sharing policies together.

use std::collections::BTreeSet;

use super::{BuildRunner, Unit};
use crate::CargoResult;
use crate::workspace::{BuildCacheSharing, PackageId, PackageIdSpecQuery};

/// Either policy may keep an output private. Resolve the package specs
/// against the same graph used for prefetch, admission and execution.
pub(super) fn local_packages(runner: &BuildRunner<'_, '_>) -> CargoResult<BTreeSet<PackageId>> {
    let bcx = runner.bcx;
    let specs = super::super::tier::local_packages(bcx.gctx)?;
    let mut local = BTreeSet::new();
    if bcx.ws.has_local_build_cache_packages() || !specs.is_empty() {
        for unit in bcx.unit_graph.keys() {
            let id = unit.pkg.package_id();
            if bcx.ws.build_cache_sharing(id.name().as_str()) == BuildCacheSharing::Local
                || specs.iter().any(|spec| spec.matches(id))
            {
                local.insert(id);
            }
        }
    }
    Ok(local)
}

/// Decide whether the policy keeps the result of a unit in this worktree.
///
/// A package that is not shared affects its own results. If a macro contains
/// it, the policy extends to every compilation that can expand the macro.
/// Other consumers identify the package by the contents of its library.
pub(super) fn policy(runner: &BuildRunner<'_, '_>, unit: &Unit) -> BuildCacheSharing {
    // Without a package override, no path through a procedural macro can
    // change the answer. Avoid walking the same dependencies for every
    // prefetch, lease probe and compilation.
    let Some(cache) = &runner.unit_cache else {
        return BuildCacheSharing::Local;
    };
    if cache.local_packages.is_empty() {
        return BuildCacheSharing::Shared;
    }
    let local = |unit: &Unit| cache.local_packages.contains(&unit.pkg.package_id());
    if local(unit) {
        return BuildCacheSharing::Local;
    }
    let mut seen = BTreeSet::new();
    let mut pending = vec![(unit, Reached::Directly)];
    while let Some((parent, reached)) = pending.pop() {
        for dep in runner.unit_deps(parent).iter().map(|edge| &edge.unit) {
            let reached = if dep.target.proc_macro() {
                Reached::ThroughMacro
            } else {
                reached
            };
            if reached == Reached::ThroughMacro && local(dep) {
                return BuildCacheSharing::Local;
            }
            // The request contains the output of a build script.
            if reached == Reached::Directly && dep.mode.is_run_custom_build() {
                continue;
            }
            if seen.insert((runner.bcx.unit_to_index[dep], reached)) {
                pending.push((dep, reached));
            }
        }
    }
    BuildCacheSharing::Shared
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reached {
    Directly,
    ThroughMacro,
}
