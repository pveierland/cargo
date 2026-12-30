//! One decision per dispatched job. Speculative reads and lease probes are
//! deliberately outside this measurement.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::super::{
    analysis::{Event, MacroMove, Sink, UnitRecord, micros},
    keys::ContentHash,
};
use cargo_util::ExecStats;
use serde::{Deserialize, Serialize};

use super::macros::{Program, UncoveredInput, Withheld};
use super::{BuildRunner, Bypass, Unit, UnitIndex};

const SUMMARY_RECORD: &str = "build-cache-summary-v1";
const UNIT_RECORD: &str = "build-cache-unit-v1";

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "kebab-case")]
pub(crate) enum Decision {
    Fresh,
    Bypass(Bypass),
    Miss(Miss),
    Installed,
    Undecided,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Miss {
    Pipelined,
    NoMatch,
    EmptyIndex,
    RequestMismatch,
    ToolchainMismatch,
    DependencyMismatch,
    ArgumentMismatch,
    LinkerMismatch,
    SourceMismatch,
    GeneratedPathMismatch,
    EnvironmentMismatch,
    ManifestUnavailable,
    ChangedInputs,
    /// The macros of a restored result expand differently in a rebuild.
    RebuildDiffers,
    /// A rebuild could not verify a restored macro result.
    RebuildUnavailable,
    /// Compare a restored macro result with the ordinary consumer compilation.
    VerifyConsumer,
    /// A local incremental output cannot safely use the stored executable.
    RetainedDebug,
    StageError,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PublicationStatus {
    BelowThreshold,
    Diagnostics,
    ChangedInputs,
    UnverifiedInput,
    UnverifiedLinker,
    MissingInputs,
    EnvironmentMismatch,
    OutputLayout,
    EmbeddedPath,
    PreviouslyEmbeddedPath,
    PrivateEdit,
    MacroInputs,
    UnsupportedScript,
    PipelineInputs,
    WriterUnavailable,
    CandidateRetained,
    Deferred,
    Abandoned,
    RecordError,
    IndexError,
    Local,
    Submitted,
    QueueError,
}

#[derive(Default, Serialize)]
pub(crate) struct Timings {
    pub(crate) request_us: Cell<u128>,
    pub(crate) restore_us: Cell<u128>,
    pub(crate) command_us: Cell<u128>,
    pub(crate) record_us: Cell<u128>,
}

pub(crate) fn timer(counter: &Cell<u128>) -> impl Drop + '_ {
    let start = Instant::now();
    std::mem::DropGuard::new((), move |()| counter.set(start.elapsed().as_micros()))
}

#[derive(Default, Serialize)]
struct Totals {
    jobs: usize,
    job_us: u128,
    decision_us: u128,
}

pub(super) struct Report {
    cli: bool,
    totals: Mutex<BTreeMap<&'static str, Totals>>,
}

impl Report {
    pub(super) fn enabled(gctx: &crate::GlobalContext) -> Option<Arc<Self>> {
        let cli = gctx.cli_unstable().build_cache_report;
        if cli {
            super::super::write_cache_report(
                "build-cache-layout-v1",
                serde_json::json!({ "virtual_paths": gctx.virtual_paths.is_some() }),
            );
        } else if !tracing::enabled!(target: "cargo::build_cache_report", tracing::Level::DEBUG) {
            return None;
        }
        Some(Arc::new(Self {
            cli,
            totals: Mutex::default(),
        }))
    }

    fn emit(&self, marker: &str, value: serde_json::Value) {
        if self.cli {
            super::super::write_cache_report(marker, value);
        } else {
            tracing::debug!(target: "cargo::build_cache_report", "{marker} {value}");
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        let totals = serde_json::json!(self.totals.get_mut().unwrap());
        self.emit(SUMMARY_RECORD, totals);
    }
}

/// The worker and the scheduler can finish in either order. Keep the
/// worker's original timings and send a single final history record when
/// both have released their handles. Dropping a failed attempt abandons it.
pub(super) struct Deferred {
    unit: UnitIndex,
    record: OnceLock<(Sink, Box<UnitRecord>)>,
    // Keep the CLI summary alive until the last unit can report a final status.
    cli_record: OnceLock<(Arc<Report>, serde_json::Value)>,
    status: OnceLock<PublicationStatus>,
}

impl Deferred {
    pub(super) fn resolve(&self, status: PublicationStatus) {
        let _ = self.status.set(status);
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        let status = self.status.take().unwrap_or(PublicationStatus::Abandoned);
        tracing::debug!(target: "cargo::build_cache_report", unit = self.unit.0, ?status,
            "completed deferred publication");
        if let Some((sink, mut record)) = self.record.take() {
            record.publication = Some(status);
            sink.send(Event::Unit(record));
        }
        if let Some((report, mut record)) = self.cli_record.take() {
            record["publication"] = serde_json::json!(status);
            report.emit(UNIT_RECORD, record);
        }
    }
}

pub(crate) struct Measurement {
    deferred: Cell<Option<Arc<Deferred>>>,
    report: Option<Arc<Report>>,
    observer: Option<Sink>,
    pub(crate) stats: Cell<ExecStats>,
    pub(crate) entry: Cell<Option<ContentHash>>,
    pub(crate) restored_bytes: Cell<u64>,
    pub(crate) metadata: Cell<Option<Duration>>,
    lease_wait: Duration,
    /// How long the worker waited for another build while it looked for a result.
    worker_wait: Cell<Duration>,
    unit: u64,
    package: crate::workspace::PackageId,
    mode: crate::compiler::CompileMode,
    identity: Option<serde_json::Value>,
    start: Instant,
    decision: Cell<Option<(Decision, Duration)>>,
    pub(crate) timings: Timings,
    pub(crate) publication: Cell<Option<PublicationStatus>>,
    withheld: Cell<Option<Withheld>>,
    changed_source: Cell<Option<String>>,
    macro_move: Cell<Option<MacroMove>>,
}

impl Measurement {
    pub(super) fn defer(&self) -> Arc<Deferred> {
        let deferred = Arc::new(Deferred {
            unit: UnitIndex(self.unit),
            record: OnceLock::new(),
            cli_record: OnceLock::new(),
            status: OnceLock::new(),
        });
        self.deferred.set(Some(deferred.clone()));
        deferred
    }

    pub(crate) fn start(
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        lease_start: Option<Instant>,
    ) -> Option<Box<Self>> {
        let report = runner
            .unit_cache
            .as_ref()
            .and_then(|cache| cache.report.clone());
        let observer = runner.bcx.gctx.cache_observer().cloned();
        if report.is_none() && observer.is_none() {
            return None;
        }

        Some(Box::new(Self {
            deferred: Cell::default(),
            unit: runner.bcx.unit_to_index[unit].0,
            package: unit.pkg.package_id(),
            mode: unit.mode,
            observer,
            stats: Cell::default(),
            entry: Cell::default(),
            restored_bytes: Cell::default(),
            metadata: Cell::default(),
            lease_wait: lease_start.map_or(Duration::ZERO, |s| s.elapsed()),
            worker_wait: Cell::default(),
            identity: report.as_ref().map(|_| {
                serde_json::json!({
                    "unit": runner.bcx.unit_to_index[unit].0,
                    "package": unit.pkg.name().as_str(),
                    "version": unit.pkg.version(),
                    "target": unit.target.name(),
                    "kind": unit.target.kind(),
                    "mode": unit.mode,
                    "test": unit.mode.is_rustc_test(),
                })
            }),
            report,
            start: Instant::now(),
            decision: Cell::new(None),
            timings: Timings::default(),
            publication: Cell::new(None),
            withheld: Cell::new(None),
            changed_source: Cell::new(None),
            macro_move: Cell::new(None),
        }))
    }

    pub(super) fn source_difference(&self, compare: impl FnOnce() -> Option<String>) {
        if self.observer.is_some() {
            self.changed_source.set(compare());
        }
    }

    pub(super) fn macro_difference(&self, compare: impl FnOnce() -> Option<MacroMove>) {
        if self.observer.is_some() {
            self.macro_move.set(compare());
        }
    }

    pub(crate) fn withhold(&self, withheld: Withheld) {
        self.publication
            .set(Some(match (&withheld.program, &withheld.input) {
                (Program::Macros(_), _) => PublicationStatus::MacroInputs,
                (_, UncoveredInput::InputChanged(_)) => PublicationStatus::ChangedInputs,
                (_, UncoveredInput::UnreadableOutput) => PublicationStatus::RecordError,
                (Program::BuildScript {}, _) => PublicationStatus::UnsupportedScript,
            }));
        self.withheld.set(Some(withheld));
    }

    pub(super) fn waited(&self, duration: Duration) {
        self.worker_wait.set(self.worker_wait.get() + duration);
    }

    pub(crate) fn metadata_ready(&self) {
        self.metadata.set(Some(self.start.elapsed()));
    }

    pub(crate) fn decide(&self, decision: Decision) {
        self.decision.set(Some((decision, self.start.elapsed())));
    }

    /// The decision to compile preceded rustc. Keep its original timestamp.
    pub(super) fn verification_failed(&self, reason: Miss) {
        if let Some((Decision::Miss(Miss::VerifyConsumer), elapsed)) = self.decision.get() {
            self.decision.set(Some((Decision::Miss(reason), elapsed)));
        }
    }

    pub(crate) fn finish(&self, success: bool) {
        let elapsed = self.start.elapsed().as_micros();
        let deferred = self.deferred.take();
        let (decision, duration) = self
            .decision
            .get()
            .unwrap_or((Decision::Undecided, Duration::ZERO));
        if let Some(sink) = &self.observer {
            let stats = self.stats.get();
            let record = Box::new(UnitRecord {
                unit: self.unit,
                package: format!("{}@{}", self.package.name(), self.package.version()),
                mode: self.mode,
                decision,
                publication: self.publication.get(),
                withheld: self.withheld.take(),
                changed_source: self.changed_source.take(),
                macro_move: self.macro_move.take().filter(|m| m.applies_to(decision)),
                entry: self.entry.get(),
                restored_bytes: self.restored_bytes.get(),
                success,
                start_us: sink.offset(self.start),
                job_us: elapsed as u64,
                metadata_us: self.metadata.get().map(micros),
                decision_us: micros(duration),
                lease_wait_us: micros(self.lease_wait + self.worker_wait.get()),
                request_us: self.timings.request_us.get() as u64,
                restore_us: (self.timings.restore_us.get() as u64)
                    .saturating_sub(micros(self.worker_wait.get())),
                command_us: self.timings.command_us.get() as u64,
                record_us: self.timings.record_us.get() as u64,
                peak_rss: stats.peak_rss,
                cpu_user_us: stats.cpu.map(|cpu| micros(cpu.user)),
                cpu_system_us: stats.cpu.map(|cpu| micros(cpu.system)),
            });
            if let Some(deferred) = &deferred {
                let _ = deferred.record.set((sink.clone(), record));
            } else {
                sink.send(Event::Unit(record));
            }
        }
        let Some(report) = &self.report else { return };
        let outcome = match decision {
            Decision::Fresh => "fresh",
            Decision::Bypass(_) => "bypass",
            Decision::Miss(_) => "miss",
            Decision::Installed => "installed",
            Decision::Undecided => "undecided",
        };
        {
            let mut report = report.totals.lock().unwrap();
            let totals = report.entry(outcome).or_default();
            totals.jobs += 1;
            totals.job_us += elapsed;
            totals.decision_us += duration.as_micros();
        }
        let stats = self.stats.get();
        let record = serde_json::json!({
            "identity": self.identity,
            "decision": decision,
            "timings": self.timings,
            "publication": self.publication.get(),
            "job_us": elapsed,
            "decision_us": duration.as_micros(),
            "success": success,
            "peak_rss": stats.peak_rss,
            "cpu_user_us": stats.cpu.map(|cpu|cpu.user.as_micros()),
            "cpu_system_us": stats.cpu.map(|cpu|cpu.system.as_micros()),
        });
        if report.cli
            && let Some(deferred) = deferred
        {
            let _ = deferred.cli_record.set((report.clone(), record));
        } else {
            report.emit(UNIT_RECORD, record);
        }
    }
}
