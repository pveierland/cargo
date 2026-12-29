//! Local admission feedback. A sample can change whether a future check is
//! a private leaf, never which session or result is compatible with a request.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::ensure;
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::{BuildRunner, Unit, eligible, read_small, regular, store};
use crate::CargoResult;
use crate::util::hash_u64;

pub(super) const FILE: &str = "usage.json";
pub(super) const BYTES: u64 = 16 * 1024;
const MAX_SAMPLES: usize = 64;
const UNUSED_LIMIT: usize = 4;
const WINDOW: u64 = 24 * 60 * 60;
const FOLLOW_UP: u64 = 10 * 60;

/// The same library may later be a dependency, with different metadata,
/// arguments and fingerprints. Correlate only costs across those identities.
pub(super) fn family(runner: &BuildRunner<'_, '_>, unit: &Unit) -> u64 {
    let key = hash_u64((
        unit.pkg
            .package_id()
            .stable_hash(runner.bcx.ws.root(), false),
        unit.target.name(),
        unit.kind.fingerprint_hash(),
        &unit.profile,
        &unit.features,
        &unit.rustflags,
        &runner.bcx.rustc().verbose_version,
    ));
    if !super::codegen(unit) {
        key
    } else {
        hash_u64((key, unit.mode, unit.target.kind()))
    }
}

pub(super) fn checkout(runner: &BuildRunner<'_, '_>) -> Option<u64> {
    // Virtual paths look identical across checkouts. The directory backing
    // them, shared by the leaf and its ordinary build, is local to one build.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let build = runner.bcx.ws.build_dir();
        let path = build.as_path_unlocked();
        let meta = path.metadata().ok()?;
        Some(hash_u64((
            meta.dev(),
            meta.ino(),
            runner.bcx.gctx.host_path(path),
        )))
    }
    #[cfg(not(unix))]
    {
        let _ = runner;
        None
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Serialize, Deserialize)]
enum Cost {
    Capture {
        capture_us: u64,
        // An abandoned compression attempt is only a hint for later
        // packing. It is not a published seed or an unused capture.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overflow_permille: Option<u16>,
    },
    Edit {
        checkout: Option<u64>,
        cold_us: u64,
        restore_us: u64,
        edit_us: u64,
        downstream_us: Option<u64>,
    },
}

#[derive(Serialize, Deserialize)]
struct Sample {
    #[serde(default, rename = "g")]
    codegen: bool,
    family: u64,
    time: u64,
    cost: Cost,
    // For a run of captures, keep up to three earlier (age in seconds
    // relative to time, cost in microseconds) pairs. Each expires separately.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<(u64, u64)>,
}

impl Cost {
    fn overflow(&self) -> bool {
        matches!(
            self,
            Cost::Capture {
                overflow_permille: Some(_),
                ..
            }
        )
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct History(Vec<Sample>);

impl History {
    pub(super) fn read(store: &Path) -> Self {
        let read = || -> CargoResult<Self> {
            store::check_private(store)?;
            let (file, _) = regular(&store.join(FILE))?;
            let mut history: Self = serde_json::from_slice(&read_small(&file, BYTES)?)?;
            ensure!(history.0.len() <= MAX_SAMPLES);
            let now = now();
            history.0.retain(|s| s.time <= now && now - s.time < WINDOW);
            for sample in &mut history.0 {
                ensure!(sample.earlier.len() < UNUSED_LIMIT);
                ensure!(
                    sample.earlier.is_empty()
                        || matches!(
                            sample.cost,
                            Cost::Capture {
                                overflow_permille: None,
                                ..
                            }
                        )
                );
                sample.earlier.retain(|&(age, _)| {
                    sample
                        .time
                        .checked_sub(age)
                        .is_some_and(|t| now - t < WINDOW)
                });
            }
            Ok(history)
        };
        read().unwrap_or_default()
    }

    /// Under the store lock. The atomic replace lets planning read one
    /// bounded file without probing all the generation directories.
    fn save(&self, store: &Path) -> CargoResult<()> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() as u64 <= BYTES);
        let mut file = tempfile::Builder::new()
            .prefix(store::UPDATE)
            .tempfile_in(store)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.persist(store.join(FILE))?;
        Ok(())
    }

    pub(super) fn remove(store: &Path) -> CargoResult<()> {
        let path = store.join(FILE);
        if path.symlink_metadata().is_ok() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    fn append(&mut self, codegen: bool, family: u64, cost: Cost) {
        let time = now();
        // A wide workspace can fill the history before any family reaches
        // the unused limit. Keep each short run in one slot. Packing hints
        // don't count as captures, and an intervening edit ends the run.
        let mut earlier = Vec::new();
        if matches!(
            cost,
            Cost::Capture {
                overflow_permille: None,
                ..
            }
        ) && let Some(i) = self
            .0
            .iter()
            .rposition(|s| s.family == family && !s.cost.overflow())
            && self.0[i].codegen == codegen
            && let Cost::Capture { capture_us, .. } = self.0[i].cost
            && self.0[i].earlier.len() + 1 < UNUSED_LIMIT
            && let Some(age) = time.checked_sub(self.0[i].time)
            && age < WINDOW
        {
            earlier = self.0.remove(i).earlier;
            earlier.retain_mut(|(offset, _)| {
                *offset += age;
                *offset < WINDOW
            });
            earlier.push((age, capture_us));
        }
        if self.0.len() == MAX_SAMPLES {
            // Checks and codegen may borrow each other's unused capacity.
            // When both are active, retain half for each.
            let same = self.0.iter().filter(|s| s.codegen == codegen).count();
            let evict = if same >= MAX_SAMPLES / 2 {
                codegen
            } else {
                !codegen
            };
            let oldest = self.0.iter().position(|s| s.codegen == evict).unwrap();
            self.0.remove(oldest);
        }
        self.0.push(Sample {
            codegen,
            family,
            time,
            cost,
            earlier,
        });
    }

    pub(super) fn captured(plan: &super::Plan, capture_us: u64, overflow_permille: Option<u16>) {
        let mut history = Self::read(&plan.store);
        history.append(
            plan.codegen,
            plan.family,
            Cost::Capture {
                capture_us,
                overflow_permille,
            },
        );
        if let Err(error) = history.save(&plan.store) {
            debug!(%error, "skipping incremental seed capture feedback");
        }
    }

    /// Do not pay for the same failed attempt on every cold compilation.
    /// Require 2.5 percentage points more room to retry, so that small
    /// changes in the files do not defeat the backoff. Notes expire with history.
    pub(super) fn can_pack(&self, family: u64, offer: u16) -> bool {
        !self.0.iter().any(|s| {
            s.family == family
                && matches!(
                    s.cost,
                    Cost::Capture { overflow_permille: Some(limit), .. } if limit.saturating_add(25) > offer
                )
        })
    }

    pub(super) fn overflow(plan: &super::Plan, elapsed: Duration, offer: u16) {
        if plan.budget >= BYTES * 2
            && let Ok(_guard) = store::lock_store(&plan.store)
        {
            Self::captured(plan, super::analysis::micros(elapsed), Some(offer));
        }
    }

    pub(super) fn edited(
        plan: &super::Plan,
        cold_us: u64,
        restore_us: u64,
        elapsed: Duration,
    ) -> CargoResult<()> {
        let _guard = store::lock_store(&plan.store)?;
        let mut history = Self::read(&plan.store);
        let edit_us = elapsed.as_micros().try_into()?;
        history.append(
            plan.codegen,
            plan.family,
            Cost::Edit {
                checkout: plan.checkout,
                cold_us,
                restore_us,
                edit_us,
                downstream_us: None,
            },
        );
        history.save(&plan.store)?;
        debug!(
            cold_us,
            restore_us, edit_us, "measured first incremental seed edit"
        );
        Ok(())
    }

    /// A short window lets the decision adapt when a previously useful
    /// leaf starts getting built as a dependency (or vice versa). Keep the
    /// longer checkout history for warm-session and revert protection.
    fn recent(&self, family: u64) -> Recent {
        let mut recent = Recent::default();
        let published = self
            .0
            .iter()
            .rev()
            .filter(|s| s.family == family && !s.cost.overflow());
        let mut remaining = 8;
        for sample in published {
            if remaining == 0 {
                break;
            }
            match sample.cost {
                Cost::Capture { capture_us, .. } => {
                    let captures = std::iter::once(capture_us)
                        .chain(sample.earlier.iter().rev().map(|&(_, cost)| cost));
                    for cost in captures.take(remaining) {
                        remaining -= 1;
                        if recent.edits == 0 {
                            recent.unused += 1;
                        }
                        recent.savings -= i128::from(cost);
                    }
                }
                Cost::Edit {
                    cold_us,
                    restore_us,
                    edit_us,
                    downstream_us,
                    ..
                } => {
                    remaining -= 1;
                    recent.edits += 1;
                    recent.savings += i128::from(cold_us)
                        - i128::from(restore_us)
                        - i128::from(edit_us)
                        - i128::from(downstream_us.unwrap_or_default());
                }
            }
        }
        recent
    }

    pub(super) fn admit(&self, family: u64, current: Option<u64>) -> bool {
        if current.is_some()
            && self.0.iter().any(|s| {
                s.family == family
                    && matches!(s.cost, Cost::Edit { checkout, .. } if checkout == current)
            })
        {
            return true;
        }
        let recent = self.recent(family);
        if recent.unprofitable() {
            debug!(captures = recent.unused, edits = recent.edits, savings_us = %recent.savings, "skipping unprofitable incremental seed");
            return false;
        }
        true
    }

    /// Use the producer command as a proxy for a cold edit. Once there is
    /// evidence from several edits, cap the optimistic transfer-only savings
    /// at the observed net savings per edit, including subsequent rebuilds.
    pub(super) fn savings(&self, family: u64, estimate: u64) -> u64 {
        let recent = self.recent(family);
        if recent.unprofitable() {
            0
        } else if recent.edits >= 2 {
            estimate.min((recent.savings / i128::from(recent.edits)) as u64)
        } else {
            estimate
        }
    }
}

#[derive(Default)]
struct Recent {
    unused: usize,
    edits: u32,
    savings: i128,
}

impl Recent {
    fn unprofitable(&self) -> bool {
        self.unused >= UNUSED_LIMIT || (self.edits >= 2 && self.savings <= 0)
    }
}

/// Measure the extra compilation of the library when subsequently requested
/// by a consumer. Hits return before rustc runs and incur no compiler charge.
pub(in crate::compiler) struct Downstream {
    observer: Option<super::analysis::Sink>,
    store: PathBuf,
    family: u64,
    checkout: u64,
}

impl Downstream {
    pub(in crate::compiler) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let bcx = runner.bcx;
        let budget = bcx.gctx.virtual_paths.as_ref()?.seed_budget()?;
        if budget < BYTES * 2
            || runner.unit_cache.is_none()
            || runner.files().leaf_incremental_dir(unit).is_some()
            || !eligible(runner, unit)
            || (bcx.roots.contains(unit)
                && !bcx.unit_graph.values().flatten().any(|d| d.unit == *unit))
        {
            return None;
        }
        let store = super::directory(runner);
        if !store.join(FILE).is_file() {
            return None;
        }
        Some(Self {
            store,
            observer: bcx.gctx.cache_observer().cloned(),
            family: family(runner, unit),
            checkout: checkout(runner)?,
        })
    }

    fn charge(&self, history: &mut History, elapsed: Duration) -> CargoResult<()> {
        let now = now();
        for sample in history.0.iter_mut().rev() {
            if sample.family == self.family
                && now.saturating_sub(sample.time) < FOLLOW_UP
                && let Cost::Edit {
                    checkout,
                    downstream_us,
                    ..
                } = &mut sample.cost
                && *checkout == Some(self.checkout)
            {
                if downstream_us.is_none() {
                    let us = elapsed.as_micros().try_into()?;
                    *downstream_us = Some(us);
                    history.save(&self.store)?;
                    if let Some(sink) = &self.observer {
                        sink.send(super::Event::Seed {
                            observation: super::SeedObservation::Downstream { recompile_us: us },
                        });
                    }
                    debug!(
                        downstream_us = us,
                        "measured downstream incremental seed rebuild"
                    );
                }
                break;
            }
        }
        Ok(())
    }

    pub(in crate::compiler) fn succeeded(&self, elapsed: Duration) {
        let update = || -> CargoResult<()> {
            let _guard = store::lock_store(&self.store)?;
            self.charge(&mut History::read(&self.store), elapsed)
        };
        if let Err(error) = update() {
            debug!(%error, "skipping downstream incremental seed feedback");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(checkout: u64) -> Cost {
        Cost::Edit {
            checkout: Some(checkout),
            cold_us: 100_000,
            restore_us: 10_000,
            edit_us: 50_000,
            downstream_us: None,
        }
    }

    fn capture(capture_us: u64) -> Cost {
        Cost::Capture {
            capture_us,
            overflow_permille: None,
        }
    }

    #[test]
    fn unused_captures_back_off_across_wide_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let _lock = store::lock_store(&root).unwrap();
        let mut history = History::default();
        // A full rotation of check and codegen families in each round.
        for _ in 0..4 {
            for i in 0..MAX_SAMPLES {
                let family = u64::MAX - i as u64;
                assert!(history.admit(family, None));
                history.append(i % 2 == 0, family, capture(u64::MAX));
            }
            history.save(&root).unwrap();
            history = History::read(&root);
        }
        assert_eq!(history.0.len(), MAX_SAMPLES);
        for i in 0..MAX_SAMPLES {
            let family = u64::MAX - i as u64;
            assert!(!history.admit(family, None));
            assert_eq!(history.savings(family, 42), 0);
        }
    }

    #[test]
    fn recent_window_counts_individual_captures_across_edits() {
        let mut history = History::default();
        for cost in [100_000, 1, 2, 3] {
            history.append(false, 1, capture(cost));
        }
        history.append(false, 1, edit(1));
        history.append(false, 1, edit(2));
        history.append(false, 1, capture(4));
        history.append(
            false,
            1,
            Cost::Capture {
                capture_us: 100_000,
                overflow_permille: Some(500),
            },
        );
        history.append(false, 1, capture(5));
        history.append(false, 1, capture(6));
        // Only the oldest capture is outside the eight published events.
        assert_eq!(history.recent(1).unused, 3);
        assert_eq!(history.recent(1).savings, 80_000 - 21);
        assert!(history.admit(1, None));
        assert!(!history.can_pack(1, 500));
        history.append(false, 1, capture(7));
        assert!(!history.admit(1, None));
        assert!(history.admit(1, Some(1)));
    }

    #[test]
    fn legacy_capture_expires_separately_from_its_successors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let _lock = store::lock_store(&root).unwrap();
        let mut history: History = serde_json::from_value(serde_json::json!([
            {"family": 1, "time": now() - 7200, "cost": {"Capture": {"capture_us": 99}}}
        ]))
        .unwrap();
        for cost in 1..=3 {
            history.append(false, 1, capture(cost));
        }
        assert!(!history.admit(1, None));
        assert_eq!(history.0.len(), 1);
        history.0[0].time -= WINDOW - 3600;
        history.save(&root).unwrap();
        let history = History::read(&root);
        assert!(history.admit(1, None));
        assert_eq!(history.recent(1).unused, 3);
        assert_eq!(history.recent(1).savings, -6);
    }

    #[test]
    fn overflow_backoff_only_affects_packing_with_the_same_or_less_space() {
        let mut history = History::default();
        for _ in 0..4 {
            history.append(
                false,
                1,
                Cost::Capture {
                    capture_us: 50_000,
                    overflow_permille: Some(470),
                },
            );
        }
        assert!(history.admit(1, None));
        assert_eq!(history.savings(1, 42), 42);
        assert!(history.can_pack(2, 460));
        assert!(!history.can_pack(1, 460));
        assert!(!history.can_pack(1, 470));
        assert!(!history.can_pack(1, 471));
        assert!(history.can_pack(1, 495));
    }

    #[test]
    fn capture_cost_and_unused_producers_can_suppress_admission() {
        let mut history = History::default();
        for _ in 0..4 {
            assert!(history.admit(1, None));
            history.append(
                false,
                1,
                Cost::Capture {
                    capture_us: 25_000,
                    overflow_permille: None,
                },
            );
        }
        assert!(!history.admit(1, None));
        assert!(history.admit(2, None));
        history.append(false, 1, edit(10));
        assert!(history.admit(1, None));
        history.append(false, 1, edit(11));
        // Two edits save 80 ms but the four captures cost 100 ms.
        assert!(!history.admit(1, None));
        assert!(history.admit(1, Some(10)));
        history.append(false, 1, edit(12));
        assert!(history.admit(1, None));
    }

    #[test]
    fn rank_by_recent_net_savings_and_protect_old_warm_checkouts() {
        let mut history = History::default();
        history.append(false, 1, edit(1));
        assert_eq!(history.savings(1, 100_000), 100_000);
        history.append(
            false,
            1,
            Cost::Capture {
                capture_us: 10_000,
                overflow_permille: None,
            },
        );
        history.append(false, 1, edit(2));
        assert_eq!(history.savings(1, 100_000), 35_000);
        assert_eq!(history.savings(1, 10_000), 10_000);
        for _ in 0..8 {
            history.append(
                false,
                1,
                Cost::Edit {
                    checkout: Some(3),
                    cold_us: 100,
                    restore_us: 20,
                    edit_us: 70,
                    downstream_us: Some(20),
                },
            );
        }
        assert_eq!(history.savings(1, 100_000), 0);
        assert!(!history.admit(1, Some(4)));
        assert!(history.admit(1, Some(1)));
        assert_eq!(history.savings(2, 100_000), 100_000);
    }

    #[test]
    fn charge_only_one_recent_rebuild_in_the_same_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = History::default();
        let tracker = Downstream {
            observer: None,
            store: dir.path().to_owned(),
            family: 1,
            checkout: 10,
        };
        history.append(false, 1, edit(10));
        history.0[0].time -= FOLLOW_UP;
        history.append(false, 2, edit(10));
        history.append(false, 1, edit(11));
        tracker
            .charge(&mut history, Duration::from_secs(1))
            .unwrap();
        assert!(history.admit(1, None));
        history.append(false, 1, edit(10));
        tracker
            .charge(&mut history, Duration::from_millis(50))
            .unwrap();
        tracker
            .charge(&mut history, Duration::from_secs(1))
            .unwrap();
        assert!(history.admit(1, None));
        history.append(false, 1, edit(10));
        tracker
            .charge(&mut history, Duration::from_secs(1))
            .unwrap();
        assert!(!history.admit(1, None));
        assert!(history.admit(1, Some(10)));
    }

    #[test]
    fn codegen_bursts_preserve_check_feedback() {
        let mut history = History::default();
        for _ in 0..4 {
            history.append(
                false,
                1,
                Cost::Capture {
                    capture_us: 25_000,
                    overflow_permille: None,
                },
            );
        }
        for _ in 0..MAX_SAMPLES * 2 {
            history.append(true, 2, edit(20));
        }
        assert_eq!(history.0.len(), MAX_SAMPLES);
        assert!(!history.admit(1, None));
        for _ in 0..MAX_SAMPLES * 2 {
            history.append(false, 3, edit(30));
        }
        assert_eq!(
            history.0.iter().filter(|s| s.codegen).count(),
            MAX_SAMPLES / 2
        );
    }

    #[test]
    fn bound_and_expire_feedback_and_ignore_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let _lock = store::lock_store(&root).unwrap();
        let mut history = History::default();
        for _ in 0..=MAX_SAMPLES {
            history.append(
                false,
                u64::MAX,
                Cost::Edit {
                    checkout: Some(u64::MAX),
                    cold_us: u64::MAX,
                    restore_us: u64::MAX,
                    edit_us: u64::MAX,
                    downstream_us: Some(u64::MAX),
                },
            );
        }
        history.save(&root).unwrap();
        assert_eq!(History::read(&root).0.len(), MAX_SAMPLES);
        history.0[0].time -= WINDOW;
        history.save(&root).unwrap();
        assert_eq!(History::read(&root).0.len(), MAX_SAMPLES - 1);
        fs::write(root.join(FILE), vec![0; BYTES as usize + 1]).unwrap();
        assert!(History::read(&root).0.is_empty());
    }
}
