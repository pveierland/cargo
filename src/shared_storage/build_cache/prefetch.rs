//! Order speculative reads and reject provably stale inputs.
//! A stale crate root can rule out a transfer, never authorize a restore.
//! Read only the path selected by Cargo, never a provider-supplied path.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;

use cargo_util::collections::{HashMap, HashSet};
use cargo_util::paths;

use super::{BuildRunner, CandidateFile, ContentHash, InputDigest, LookupKey, RootedPath, Unit};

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
}
