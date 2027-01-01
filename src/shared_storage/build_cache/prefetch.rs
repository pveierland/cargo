//! Order speculative reads and reject provably stale inputs.
//! A stale crate root can rule out a transfer, never authorize a restore.
//! Read only the path selected by Cargo, never a provider-supplied path.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, Weak};

use cargo_util::collections::{HashMap, HashSet};
use cargo_util::paths;

use super::{
    BuildRunner, BuildScriptOutputs, CandidateEnv, CandidateFile, CompileMode, ContentHash,
    InputDigest, LookupKey, RootedPath, Unit,
};
use crate::compiler::{BuildOutput, UnitHash, UserIntent};

pub(super) struct Planned {
    pub key: LookupKey,
    pub cost: usize,
}

/// Rank reads independently of compiler dispatch. Count the longest chain
/// of dirty consumers before breaking ties by total downstream work. A
/// broad fan-out alone need not delay the only input to a long serial chain.
pub(super) fn priorities<'a>(
    runner: &BuildRunner<'_, '_>,
    units: &'a [Unit],
    downstream: impl Fn(&Unit) -> usize,
    critical: bool,
) -> HashMap<&'a Unit, usize> {
    let mut costs: HashMap<_, _> = units.iter().map(|u| (u, downstream(u))).collect();
    if !critical || units.len() < 2 {
        return costs;
    }
    // Visit consumers before producers and disregard unscheduled edges.
    // Each producer adds at least one unit cost. The check scheduler keeps
    // the leaf bonus below that cost and propagates the larger integration
    // bonus to every prerequisite, preserving strict priority along edges.
    let mut order = units.iter().collect::<Vec<_>>();
    order.sort_unstable_by_key(|u| costs[*u]);
    let stride = costs[order.last().unwrap()].saturating_add(1);
    let mut depths = HashMap::default();
    for unit in order {
        let depth = depths.get(unit).copied().unwrap_or(0usize);
        for edge in runner.scheduled_deps(unit) {
            if costs.contains_key(&edge.unit) {
                let n = depths.entry(&edge.unit).or_insert(0);
                *n = (*n).max(depth + 1);
            }
        }
        let cost = costs.get_mut(unit).unwrap();
        *cost = cost.saturating_add(stride.saturating_mul(depth));
    }
    costs
}

/// A native script may need to transfer a whole output tree before
/// another script can use it. Among background reads that are still
/// waiting, favor these runs together with their dirty prerequisites.
pub(super) fn prioritize_native(
    runner: &BuildRunner<'_, '_>,
    waiting: &mut [(&Unit, Option<LookupKey>)],
) {
    // The caller sorted the waiting units by decreasing cost. Walk
    // them backwards to propagate the hint from consumers to producers.
    let mut needed = HashSet::default();
    for &(unit, key) in waiting.iter().rev() {
        if (key.is_some() && super::runs::native_output_candidate(unit)) || needed.contains(unit) {
            needed.insert(unit);
            needed.extend(runner.scheduled_deps(unit).iter().map(|dep| &dep.unit));
        }
    }
    if !needed.is_empty() {
        // Stable partition preserves the ordering along each chain.
        waiting.sort_by_key(|(unit, _)| !needed.contains(*unit));
    }
}

const MAX_SOURCE: u64 = 256 * 1024;

pub(super) struct Source {
    path: PathBuf,
    relative: RootedPath,
    digest: OnceLock<Option<ContentHash>>,
}

impl Source {
    pub(super) fn new(unit: &Unit) -> Option<Self> {
        let path = unit.target.src_path().path()?;
        let relative = path.strip_prefix(unit.pkg.root()).ok()?;
        Some(Self {
            path: path.to_owned(),
            relative: RootedPath::Pkg(paths::path2bytes(relative).ok()?.to_vec()),
            digest: OnceLock::new(),
        })
    }

    fn read(&self) -> Option<ContentHash> {
        let meta = self.path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_SOURCE {
            return None;
        }
        let mut hasher = blake3::Hasher::new();
        hasher
            .update_reader(fs::File::open(&self.path).ok()?.take(MAX_SOURCE + 1))
            .ok()?;
        (hasher.count() == meta.len()).then(|| hasher.finalize().into())
    }

    pub(super) fn matches(&self, files: &[CandidateFile]) -> bool {
        files.iter().all(|file| {
            if file.path == self.relative
                && let InputDigest::Blake3(expected) = file.digest
                && let Some(actual) = self.digest.get_or_init(|| self.read())
            {
                return *actual == expected;
            }
            true
        })
    }
}

/// A physical binary can record its own package location in dep-info.
/// This hint can only save a transfer. Request::lookup still compares every
/// recorded variable against the actual compiler command.
pub(super) struct ManifestPaths {
    pub consumers: usize,
    directory: ContentHash,
    manifest: ContentHash,
    scripts: Vec<UnitHash>,
}

impl ManifestPaths {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        if !matches!(runner.bcx.build_config.intent, UserIntent::Build)
            || unit.mode != CompileMode::Build
            || !unit.target.is_bin()
            || !unit.is_local()
            || !runner.bcx.ws.is_member(&unit.pkg)
            || !runner.build_scripts.contains_key(unit)
        {
            return None;
        }
        let scripts = match runner.find_build_script_metadatas(unit) {
            Some(ids) if !ids.is_empty() && unit.pkg.has_custom_build() => ids,
            None if !unit.pkg.has_custom_build() => Vec::new(),
            _ => return None,
        };
        // Match Compilation::fill_env and env_digest, including the original
        // path spelling. Environment configuration cannot replace these.
        Some(Self {
            consumers: 0,
            directory: ContentHash::of_bytes(unit.pkg.root().as_os_str().as_encoded_bytes()),
            manifest: ContentHash::of_bytes(
                unit.pkg.manifest_path().as_os_str().as_encoded_bytes(),
            ),
            scripts,
        })
    }

    pub(super) fn matches(
        &self,
        env: &[CandidateEnv],
        scripts: &Weak<Mutex<BuildScriptOutputs>>,
    ) -> bool {
        if self.consumers != 1
            || !env.iter().any(|var| match var.name.as_str() {
                "CARGO_MANIFEST_DIR" => var.value_hash != Some(self.directory),
                "CARGO_MANIFEST_PATH" => var.value_hash != Some(self.manifest),
                _ => false,
            })
        {
            return true;
        }
        if self.scripts.is_empty() {
            return false;
        }
        // add_custom_flags can replace these defaults. Read only final,
        // insert-once outputs and never block the compiler for a prediction.
        let Some(scripts) = scripts.upgrade() else {
            return true;
        };
        let Ok(outputs) = scripts.try_lock() else {
            return true;
        };
        !defaults_known(self.scripts.iter().map(|id| outputs.get(*id)))
    }
}

fn defaults_known<'a>(mut scripts: impl Iterator<Item = Option<&'a BuildOutput>>) -> bool {
    scripts.all(|output| {
        output.is_some_and(|output| {
            !output.env.iter().any(|(name, _)| {
                matches!(name.as_str(), "CARGO_MANIFEST_DIR" | "CARGO_MANIFEST_PATH")
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_only_known_stale_roots() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lib.rs");
        let source = || Source {
            path: path.clone(),
            relative: RootedPath::Pkg(b"lib.rs".to_vec()),
            digest: OnceLock::new(),
        };
        let input = |path: &str| CandidateFile {
            path: RootedPath::Pkg(path.as_bytes().to_vec()),
            digest: InputDigest::Blake3(ContentHash::of_bytes(b"old")),
        };
        assert!(source().matches(&[input("lib.rs")]));
        fs::write(&path, "old").unwrap();
        assert!(source().matches(&[input("lib.rs")]));
        fs::write(&path, "new").unwrap();
        let hint = source();
        assert!(hint.matches(&[input("../other")]));
        assert!(hint.digest.get().is_none());
        assert!(!hint.matches(&[input("lib.rs")]));
        fs::write(&path, vec![0; MAX_SOURCE as usize + 1]).unwrap();
        assert!(source().matches(&[input("lib.rs")]));
    }

    #[test]
    fn manifest_paths_filter_only_the_stale_variant_of_one_command() {
        let digest = |s: &str| ContentHash::of_bytes(s.as_bytes());
        let mut paths = ManifestPaths {
            consumers: 1,
            directory: digest("root"),
            manifest: digest("root/Cargo.toml"),
            scripts: vec![],
        };
        let var = |name: &str, value: &str| CandidateEnv {
            name: name.into(),
            value_hash: Some(digest(value)),
        };
        let scripts = Weak::new();
        let current = var("CARGO_MANIFEST_DIR", "root");
        let stale = var("CARGO_MANIFEST_PATH", "other/Cargo.toml");
        assert!(paths.matches(&[], &scripts));
        assert!(paths.matches(&[current.clone(), var("CARGO_OTHER", "other")], &scripts));
        assert!(!paths.matches(&[current, stale.clone()], &scripts));
        assert!(!paths.matches(&[var("CARGO_MANIFEST_DIR", "other")], &scripts));
        paths.consumers = 2;
        assert!(paths.matches(&[stale], &scripts));
    }

    #[test]
    fn every_script_must_have_finished_without_overriding_manifest_paths() {
        let mut ordinary = BuildOutput::default();
        ordinary.env.push(("UNRELATED".into(), "ok".into()));
        assert!(defaults_known([Some(&ordinary)].into_iter()));
        assert!(!defaults_known([Some(&ordinary), None].into_iter()));
        for variable in ["CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"] {
            let mut custom = BuildOutput::default();
            custom.env.push((variable.into(), "override".into()));
            assert!(!defaults_known(
                [Some(&ordinary), Some(&custom)].into_iter()
            ));
        }
    }
}
