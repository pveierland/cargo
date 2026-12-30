//! Aggregate one invocation at a time. Keep command lines private. Only
//! explicitly requested unredacted JSON can include macro binary digests.
mod dashboard;
mod estimates;
mod model;
mod totals;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use anyhow::{bail, ensure};
use jiff::Timestamp;
use serde::Serialize;

use self::totals::Totals;
use crate::shared_storage::analysis::{self, Dependency, Event, MacroMove, UnitRecord};
use crate::shared_storage::build_cache::macros::{Program, UncoveredInput, Withheld};
use crate::shared_storage::build_cache::report::{Decision, PublicationStatus};
use crate::shared_storage::keys::ContentHash;
use crate::shared_storage::{StorageInventory, health::Health};
use crate::workspace::Workspace;
use crate::{CargoResult, GlobalContext};

pub struct ReportCacheOptions {
    pub estimates: CacheDetail,
    pub health: CacheDetail,
    pub macro_inputs: CacheDetail,
    pub storage: CacheDetail,
    pub days: u32,
    pub scope: CacheScope,
    pub group_by: CacheGrouping,
    pub labels: CacheLabels,
    pub format: CacheFormat,
}

#[derive(PartialEq)]
pub enum CacheDetail {
    Omit,
    Include,
}

pub enum CacheScope {
    Current,
    Project(String),
    All,
}
pub enum CacheLabels {
    Original,
    Redacted,
}
pub enum CacheFormat {
    Summary,
    Misses,
    Json,
    Html,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheGrouping {
    Package,
    Mode,
    Project,
    Worktree,
    Day,
    Command,
}

#[derive(Default)]
struct Run {
    timestamp_ms: i64,
    command: String,
    project: Option<String>,
    worktree: Option<String>,
    virtual_paths: Option<analysis::LayoutStats>,
    cleanup_us: Option<u64>,
    seeds: Vec<analysis::SeedObservation>,
    jobs: u32,
    graphs: usize,
    machine: String,
    units: Vec<UnitRecord>,
    edges: BTreeMap<u64, Vec<Dependency>>,
    imports: BTreeSet<ContentHash>,
    success: bool,
    elapsed_us: u64,
    dropped: u64,
    activity: Totals,
    health: Option<Box<Health>>,
}

impl Run {
    fn read(path: &Path, time: i64) -> CargoResult<Self> {
        let mut run = Self::default();
        let mut complete = false;
        let mut file = BufReader::new(fs::File::open(path)?);
        let mut line = Vec::new();
        loop {
            line.clear();
            if file
                .by_ref()
                .take(8 * 1024 * 1024)
                .read_until(b'\n', &mut line)?
                == 0
            {
                break;
            }
            ensure!(!complete && line.ends_with(b"\n"), "invalid cache record");
            match serde_json::from_slice(&line)? {
                Event::Start {
                    timestamp_ms,
                    schema,
                    project,
                    command,
                    machine,
                } => {
                    ensure!(
                        run.command.is_empty()
                            && analysis::supported(&command)
                            && time == timestamp_ms
                            && schema == analysis::SCHEMA,
                        "unexpected cache history header"
                    );
                    run.timestamp_ms = timestamp_ms;
                    run.command = command;
                    run.project = project;
                    run.machine = machine;
                }
                _ if run.command.is_empty() => bail!("missing cache history header"),
                Event::Graph {
                    worktree,
                    jobs,
                    skipped,
                    virtual_paths,
                } => {
                    run.activity.skipped_prerequisites = skipped;
                    run.graphs += 1;
                    if run.graphs == 1 {
                        run.worktree = Some(worktree);
                        run.jobs = jobs;
                        // Retries reuse the same mount namespace.
                        run.virtual_paths = virtual_paths;
                    } else if run.worktree.as_ref() != Some(&worktree) {
                        // Multiple workspaces in one command cannot be separated.
                        run.worktree = None;
                    }
                }
                Event::Edges { unit, dependencies } => {
                    run.edges.insert(unit, dependencies);
                }
                Event::Seed { observation } => run.seeds.push(observation),
                Event::Unit(unit) => run.units.push(*unit),
                Event::Imported { entry } => {
                    run.imports.insert(entry);
                }
                Event::Source { bytes: Some(bytes) } => {
                    run.activity.source_hits += 1;
                    run.activity.source_bytes += u128::from(bytes);
                }
                Event::Source { bytes: None } => run.activity.source_misses += 1,
                Event::Capture { bytes: Some(bytes) } => {
                    run.activity.source_captures += 1;
                    run.activity.captured_bytes += u128::from(bytes);
                }
                Event::Capture { bytes: None } => run.activity.capture_failures += 1,
                Event::Transfer {
                    totals,
                    pending,
                    unqueued,
                    flush_us,
                } => {
                    run.activity.transfer(totals, pending, unqueued, flush_us);
                }
                Event::End {
                    health,
                    success,
                    elapsed_us,
                    dropped,
                } => {
                    run.health = health;
                    run.success = success;
                    run.elapsed_us = elapsed_us;
                    run.dropped = dropped;
                    complete = true;
                }
            }
        }
        ensure!(complete, "incomplete cache history");
        if let Some(layout) = &run.virtual_paths
            && let Some(file) = &layout.lifecycle_file
        {
            run.cleanup_us = crate::shared_storage::layout_history::cleanup_us(path, file);
        }
        Ok(run)
    }
}

#[derive(Serialize)]
struct Row {
    name: String,
    totals: Totals,
}

/// A compilation or build script whose result could not be shared.
#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct WithheldPackage {
    package: String,
    #[serde(flatten)]
    withheld: Withheld,
}

#[derive(Serialize)]
struct WithheldRow {
    #[serde(flatten)]
    withheld: WithheldPackage,
    jobs: usize,
}

#[derive(Default, Serialize)]
struct SeedTotals {
    captures: usize,
    captured_bytes: u128,
    capture_us: u128,
    edits: usize,
    cold_reference_us: u128,
    restore_us: u128,
    edit_us: u128,
    downstream_rebuilds: usize,
    downstream_us: u128,
}

impl SeedTotals {
    fn record(&mut self, event: analysis::SeedObservation) {
        use analysis::SeedObservation::*;
        match event {
            Captured { bytes, capture_us } => {
                self.captures += 1;
                self.captured_bytes += u128::from(bytes);
                self.capture_us += u128::from(capture_us);
            }
            Edited {
                cold_us,
                restore_us,
                edit_us,
            } => {
                self.edits += 1;
                self.cold_reference_us += u128::from(cold_us);
                self.restore_us += u128::from(restore_us);
                self.edit_us += u128::from(edit_us);
            }
            Downstream { recompile_us } => {
                self.downstream_rebuilds += 1;
                self.downstream_us += u128::from(recompile_us);
            }
        }
    }
}

/// Setup runs before cache history starts. Keep it separate from elapsed_us.
#[derive(Default, Serialize)]
struct VirtualPathsSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    seeds: Option<SeedTotals>,
    modes: BTreeMap<analysis::LayoutMode, usize>,
    work: analysis::SnapshotWork,
    runs: usize,
    session_runs: usize,
    setup_us: u128,
    entry_us: u128,
    cleanup_us: u128,
    cleanup_runs: usize,
    /// Reason, package and compilation mode. No paths or input IDs.
    affected: BTreeMap<String, BTreeMap<String, BTreeMap<String, usize>>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    changed_sources: BTreeMap<String, BTreeMap<String, usize>>,
    snapshots: u128,
    capture_us: u128,
    projection_us: u128,
    reused: u128,
    files: u128,
    bytes: u128,
    installed: usize,
    misses: usize,
}

#[derive(Serialize)]
struct MacroMoveRow {
    package: String,
    #[serde(flatten)]
    evidence: MacroMove,
    jobs: usize,
    command_us: u128,
}

#[derive(Serialize)]
struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    virtual_paths: Option<VirtualPathsSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimates: Option<model::Summary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    health: Option<Health>,
    health_runs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<StorageInventory>,
    schema: u32,
    days: u32,
    group_by: CacheGrouping,
    skipped: usize,
    totals: Totals,
    groups: Vec<Row>,
    daily: Vec<Row>,
    misses: Vec<Row>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    workspace_moves: Vec<MacroMoveRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    build_directory_moves: Vec<MacroMoveRow>,
    reuse: Vec<Row>,
    withheld: Vec<WithheldRow>,
}

#[derive(Default)]
struct Aggregate {
    virtual_paths: Option<VirtualPathsSummary>,
    model: model::Model,
    health: Health,
    health_runs: usize,
    skipped: usize,
    totals: Totals,
    groups: BTreeMap<String, Totals>,
    daily: BTreeMap<String, Totals>,
    misses: BTreeMap<String, Totals>,
    macro_moves: BTreeMap<(String, MacroMove), (usize, u128)>,
    reuse: BTreeMap<String, Totals>,
    withheld: BTreeMap<WithheldPackage, usize>,
    published: BTreeMap<ContentHash, String>,
    aliases: BTreeMap<String, usize>,
    launches: BTreeSet<String>,
}

impl Aggregate {
    fn label(&mut self, labels: &CacheLabels, kind: &str, name: &str) -> String {
        match labels {
            CacheLabels::Original => name.chars().filter(|c| !c.is_control()).collect(),
            CacheLabels::Redacted => {
                let next = self.aliases.len() + 1;
                let id = self.aliases.entry(format!("{kind}/{name}")).or_insert(next);
                format!("{kind}-{id}")
            }
        }
    }

    fn label_withheld(&mut self, labels: &CacheLabels, withheld: &Withheld) -> Withheld {
        let mut path = |path: &Path| self.label(labels, "input", &path.to_string_lossy()).into();
        let input = match &withheld.input {
            UncoveredInput::File(file) => UncoveredInput::File(path(file)),
            UncoveredInput::Program(program) => UncoveredInput::Program(path(program)),
            UncoveredInput::Change(file) => UncoveredInput::Change(path(file)),
            UncoveredInput::InputChanged(_) => UncoveredInput::InputChanged(Default::default()),
            UncoveredInput::Search(file) => UncoveredInput::Search(path(file)),
            UncoveredInput::Location(directory) => UncoveredInput::Location(path(directory)),
            UncoveredInput::NativeOutput(reason) => UncoveredInput::NativeOutput(*reason),
            UncoveredInput::Socket => UncoveredInput::Socket,
            UncoveredInput::Excessive => UncoveredInput::Excessive,
            UncoveredInput::UnreadableOutput => UncoveredInput::UnreadableOutput,
            UncoveredInput::Unobserved => UncoveredInput::Unobserved,
        };
        Withheld {
            program: match &withheld.program {
                Program::Macros(macros) => Program::Macros(
                    (macros.iter())
                        .map(|package| self.label(labels, "package", package))
                        .collect(),
                ),
                Program::BuildScript {} => Program::BuildScript {},
            },
            input,
        }
    }

    fn macro_move(
        &mut self,
        opts: &ReportCacheOptions,
        package: &str,
        evidence: &MacroMove,
        command_us: u64,
    ) {
        // Count the command once, even with several variables and macros.
        // Reachability does not identify which macro, if any, read an input.
        let labels = &opts.labels;
        let package = self.label(labels, "package", package);
        let evidence = MacroMove {
            variables: evidence
                .variables
                .iter()
                .map(|name| self.label(labels, "variable", name))
                .collect(),
            macros: evidence
                .macros
                .iter()
                .map(|name| self.label(labels, "package", name))
                .collect(),
            // Drop binary identities before grouping so ordinary reports
            // neither reveal distinct builds nor split legacy rows.
            macro_inputs: if opts.macro_inputs == CacheDetail::Include {
                evidence.macro_inputs.clone()
            } else {
                Vec::new()
            },
        };
        let (jobs, time) = self.macro_moves.entry((package, evidence)).or_default();
        *jobs += 1;
        *time += u128::from(command_us);
    }

    fn include(&mut self, run: Run, opts: &ReportCacheOptions) -> CargoResult<()> {
        if opts.estimates == CacheDetail::Include {
            self.model.observe(&run);
        }
        let day = Timestamp::from_millisecond(run.timestamp_ms)?
            .strftime("%F")
            .to_string();
        let worktree = run
            .worktree
            .as_deref()
            .map(|w| self.label(&opts.labels, "worktree", w));
        let session_group = match opts.group_by {
            CacheGrouping::Project => Some(match &run.project {
                Some(p) => self.label(&opts.labels, "project", p),
                None => "(unassigned)".to_owned(),
            }),
            CacheGrouping::Command => {
                Some(run.command.chars().filter(|c| !c.is_control()).collect())
            }
            CacheGrouping::Worktree => Some(
                worktree
                    .clone()
                    .unwrap_or_else(|| "(unassigned)".to_owned()),
            ),
            CacheGrouping::Day => Some(day.clone()),
            CacheGrouping::Package | CacheGrouping::Mode => None,
        };
        if let Some(health) = run.health {
            self.health.add(&health);
            self.health_runs += 1;
        }
        let mut totals = run.activity;
        totals.runs = 1;
        totals.failed_runs = usize::from(!run.success);
        totals.dropped = u128::from(run.dropped);
        totals.elapsed_us = u128::from(run.elapsed_us);
        for unit in &run.units {
            let mut job = Totals::unit(unit);
            if let Some(cpu) = self.model.last_cpu_us(unit.unit) {
                job.matched_cpu_jobs = 1;
                job.estimated_gross_cpu_us = u128::from(cpu);
            }
            if let Decision::Installed = unit.decision
                && let Some(entry) = unit.entry
            {
                if run.imports.contains(&entry) {
                    job.imported = 1;
                }
                if let (Some(from), Some(to)) = (self.published.get(&entry), &worktree)
                    && from != to
                {
                    job.other_worktree = 1;
                    self.reuse
                        .entry(format!("{from} → {to}"))
                        .or_default()
                        .add(&job);
                }
            }
            if let Some(withheld) = &unit.withheld {
                let withheld = WithheldPackage {
                    package: self.label(&opts.labels, "package", &unit.package),
                    withheld: self.label_withheld(&opts.labels, withheld),
                };
                *self.withheld.entry(withheld).or_default() += 1;
            }
            if session_group.is_none() {
                let name = match opts.group_by {
                    CacheGrouping::Mode => label(unit.mode),
                    _ => self.label(&opts.labels, "package", &unit.package),
                };
                self.groups.entry(name).or_default().add(&job);
            }
            if let Some(evidence) = &unit.macro_move
                && evidence.applies_to(unit.decision)
            {
                self.macro_move(opts, &unit.package, evidence, unit.command_us);
            }
            let reason = match unit.decision {
                Decision::Miss(reason) => Some(format!("miss/{}", label(reason))),
                Decision::Bypass(reason) => Some(format!("bypass/{}", label(reason))),
                _ => None,
            };
            if let Some(reason) = reason {
                if run.virtual_paths.is_some() {
                    let package = self.label(&opts.labels, "package", &unit.package);
                    if let Some(source) = &unit.changed_source {
                        let label = self.label(&opts.labels, "input", source);
                        *self
                            .virtual_paths
                            .get_or_insert_default()
                            .changed_sources
                            .entry(package.clone())
                            .or_default()
                            .entry(label)
                            .or_default() += 1;
                    }
                    *self
                        .virtual_paths
                        .get_or_insert_default()
                        .affected
                        .entry(reason.clone())
                        .or_default()
                        .entry(package)
                        .or_default()
                        .entry(label(unit.mode))
                        .or_default() += 1;
                }
                self.misses.entry(reason).or_default().add(&job);
            }
            totals.add(&job);
        }
        // This is evidence of a matching earlier publication, not proof
        // of which writer supplied bytes shared by several workspaces.
        if let Some(tree) = worktree {
            for unit in &run.units {
                if unit.success
                    && let Some(entry) = unit.entry
                    && matches!(
                        unit.publication,
                        Some(
                            PublicationStatus::Local
                                | PublicationStatus::Submitted
                                | PublicationStatus::QueueError
                        )
                    )
                {
                    self.published.insert(entry, tree.clone());
                }
            }
        }
        if let Some(name) = session_group {
            self.groups.entry(name).or_default().add(&totals);
        }
        if let Some(layout) = run.virtual_paths {
            let summary = self.virtual_paths.get_or_insert_default();
            summary.runs += 1;
            if let Some(mode) = layout.mode {
                *summary.modes.entry(mode).or_default() += 1;
            }
            for observation in run.seeds {
                summary.seeds.get_or_insert_default().record(observation);
            }
            let first = layout
                .lifecycle_file
                .is_none_or(|name| self.launches.insert(name));
            if first {
                summary.work += layout.work;
                summary.snapshots += layout.snapshots as u128;
                summary.capture_us += u128::from(layout.capture_us);
                summary.projection_us += u128::from(layout.projection_us);
                summary.reused += layout.reused as u128;
                summary.files += layout.files as u128;
                summary.bytes += u128::from(layout.bytes);
                summary.setup_us += u128::from(layout.setup_us);
                summary.entry_us += u128::from(layout.entry_us);
                if let Some(us) = run.cleanup_us {
                    summary.cleanup_us += u128::from(us);
                    summary.cleanup_runs += 1;
                }
            }
            summary.session_runs += usize::from(layout.session_reused);
            summary.installed += totals.installed;
            summary.misses += totals.misses;
        }
        self.totals.add(&totals);
        self.daily.entry(day).or_default().add(&totals);
        Ok(())
    }

    fn finish(self, opts: &ReportCacheOptions) -> Report {
        fn rows(map: BTreeMap<String, Totals>) -> Vec<Row> {
            map.into_iter()
                .map(|(name, totals)| Row { name, totals })
                .collect()
        }
        let mut groups = rows(self.groups);
        if !matches!(opts.group_by, CacheGrouping::Day) {
            groups.sort_by_key(|r| std::cmp::Reverse(r.totals.command_us));
        }
        let mut misses = rows(self.misses);
        misses.sort_by_key(|r| std::cmp::Reverse(r.totals.command_us));
        let mut macro_moves: Vec<_> = self
            .macro_moves
            .into_iter()
            .map(|((package, evidence), (jobs, command_us))| MacroMoveRow {
                package,
                evidence,
                jobs,
                command_us,
            })
            .collect();
        macro_moves.sort_by_key(|row| std::cmp::Reverse(row.command_us));
        let (build_directory_moves, workspace_moves) = macro_moves
            .into_iter()
            .partition(|row| row.evidence.variables.is_empty());
        Report {
            virtual_paths: self.virtual_paths,
            estimates: (opts.estimates == CacheDetail::Include).then_some(self.model.summary),
            health: (opts.health == CacheDetail::Include).then_some(self.health),
            health_runs: self.health_runs,
            storage: None,
            schema: 1,
            days: opts.days,
            group_by: opts.group_by,
            skipped: self.skipped,
            totals: self.totals,
            groups,
            daily: rows(self.daily),
            misses,
            workspace_moves,
            build_directory_moves,
            reuse: rows(self.reuse),
            withheld: (self.withheld.into_iter())
                .map(|(withheld, jobs)| WithheldRow { withheld, jobs })
                .collect(),
        }
    }
}

fn label(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "other".to_owned())
}

impl Report {
    fn text(&self, format: &CacheFormat) -> String {
        let t = &self.totals;
        let mut out = String::new();
        let seconds = |us: u128| us as f64 / 1e6;
        let rate = |n: usize| {
            if n == 0 {
                "n/a".to_owned()
            } else {
                format!("{:.1}%", 100.0 * t.installed as f64 / n as f64)
            }
        };
        writeln!(
            out,
            "Cache history over {} days · {} runs ({} failed)",
            self.days, t.runs, t.failed_runs
        )
        .unwrap();
        writeln!(
            out,
            "{} files skipped, {} events dropped",
            self.skipped, t.dropped
        )
        .unwrap();
        writeln!(
            out,
            "{} fresh, {} installed, {} misses, {} bypassed, {} undecided",
            t.fresh, t.installed, t.misses, t.bypassed, t.undecided
        )
        .unwrap();
        if t.skipped_prerequisites != 0 {
            writeln!(
                out,
                "{} generator prerequisites skipped",
                t.skipped_prerequisites
            )
            .unwrap();
        }
        let eligible = t.installed + t.misses;
        writeln!(
            out,
            "Eligible hit rate {} · reuse across non-fresh jobs {}",
            rate(eligible),
            rate(eligible + t.bypassed + t.undecided)
        )
        .unwrap();
        writeln!(
            out,
            "{} installs matched imports, {} matched another worktree · {} bytes restored",
            t.imported, t.other_worktree, t.restored_bytes
        )
        .unwrap();
        writeln!(
            out,
            "Run time {:.3}s · child CPU {:.3}s ({} samples) · peak child RSS {} bytes",
            seconds(t.elapsed_us),
            seconds(t.cpu_us),
            t.cpu_samples,
            t.peak_rss
        )
        .unwrap();
        if let Some(v) = &self.virtual_paths {
            writeln!(
                out,
                "Virtual paths · runs {}, host setup {:.3}s, input snapshots {}, installed {}, misses {}",
                v.runs, seconds(v.setup_us), v.snapshots, v.installed, v.misses
            )
            .unwrap();
            if v.entry_us > 0 || v.cleanup_runs > 0 {
                writeln!(out, "Namespace entry and Cargo startup {:.3}s, cleanup {:.3}s across {} completed launches",
                    seconds(v.entry_us), seconds(v.cleanup_us), v.cleanup_runs).unwrap();
            }
            if let Some(s) = &v.seeds {
                writeln!(out, "Private seeds · {} captures in {:.3}s, {} first edits in {:.3}s plus {:.3}s restore (cold reference {:.3}s), {} downstream rebuilds in {:.3}s",
                    s.captures,seconds(s.capture_us),s.edits,seconds(s.edit_us),seconds(s.restore_us),
                    seconds(s.cold_reference_us),s.downstream_rebuilds,seconds(s.downstream_us)).unwrap();
            }
            let work = &v.work;
            if work.missing_projections != 0 || work.verified_files != 0 || work.filled_by_peer != 0
            {
                writeln!(out, "Retained views · {} missing, {} filled concurrently, {} files verified on reuse",
                    work.missing_projections, work.filled_by_peer, work.verified_files).unwrap();
            }
            if work.streamed_files != 0 || work.kernel_files != 0 {
                writeln!(out, "Created files · {} streamed ({} bytes), {} kernel copies ({} bytes), {} repaired trees",
                    work.streamed_files, work.streamed_bytes, work.kernel_files, work.kernel_bytes, work.repaired).unwrap();
            }
            if work.provider_requests != 0 {
                writeln!(out, "Snapshot transfers · {} requests, {} batches in {:.3}s, {} useful bytes of {} received",
                    work.provider_requests, work.provider_batches, seconds(work.provider_us.into()), work.useful_bytes, work.received_bytes).unwrap();
            }
            if v.session_runs != 0 {
                writeln!(
                    out,
                    "Commands reusing an active session · {}",
                    v.session_runs
                )
                .unwrap();
            }
            if v.snapshots != 0 {
                writeln!(out, "Snapshot work · capture {:.3}s, projection {:.3}s, reused {} trees, {} projected files ({} bytes)",
                    seconds(v.capture_us), seconds(v.projection_us), v.reused, v.files, v.bytes).unwrap();
            }
        }
        writeln!(
            out,
            "Job totals · commands {:.3}s, restores {:.3}s, recording {:.3}s, lease waits {:.3}s",
            seconds(t.command_us),
            seconds(t.restore_us),
            seconds(t.record_us),
            seconds(t.lease_wait_us)
        )
        .unwrap();
        writeln!(
            out,
            "Source lookups · {} hits, {} misses",
            t.source_hits, t.source_misses
        )
        .unwrap();
        writeln!(
            out,
            "Transfers · {} bytes read, {} written, {} retries, {} incomplete summaries",
            t.bytes_read, t.bytes_written, t.retries, t.incomplete_flushes
        )
        .unwrap();
        let (name, rows) = match format {
            CacheFormat::Misses => ("reason".to_owned(), &self.misses),
            _ => (label(self.group_by), &self.groups),
        };
        writeln!(
            out,
            "\n{:>8} {:>8} {:>8} {:>8} {:>10}  {name}",
            "fresh", "installs", "misses", "bypasses", "command s"
        )
        .unwrap();
        for row in rows {
            let t = &row.totals;
            writeln!(
                out,
                "{:8} {:8} {:8} {:8} {:10.3}  {}",
                t.fresh,
                t.installed,
                t.misses,
                t.bypassed,
                seconds(t.command_us),
                row.name
            )
            .unwrap();
        }
        if let Some(layout) = &self.virtual_paths
            && matches!(format, CacheFormat::Misses)
            && !layout.affected.is_empty()
        {
            writeln!(out, "\nVirtual path jobs by reason, package and mode").unwrap();
            for (reason, packages) in &layout.affected {
                for (package, modes) in packages {
                    for (mode, count) in modes {
                        writeln!(out, "{count:8}  {reason}  {package}  {mode}").unwrap();
                    }
                }
            }
            if !layout.changed_sources.is_empty() {
                writeln!(
                    out,
                    "\nChanged compiler inputs compared with cached candidates"
                )
                .unwrap();
                for (package, sources) in &layout.changed_sources {
                    for (source, count) in sources {
                        writeln!(out, "{count:8}  {package}  {source}").unwrap();
                    }
                }
            }
        }
        if matches!(format, CacheFormat::Misses) && !self.workspace_moves.is_empty() {
            writeln!(out, "\nEnvironment misses with changed workspace paths").unwrap();
            writeln!(
                out,
                "{:>8} {:>10}  package  changed [env] variables  reachable procedural macros",
                "jobs", "command s"
            )
            .unwrap();
            for row in &self.workspace_moves {
                writeln!(
                    out,
                    "{:8} {:10.3}  {}  {}  {}",
                    row.jobs,
                    seconds(row.command_us),
                    row.package,
                    row.evidence.variables.join(", "),
                    row.evidence.macros.join(", ")
                )
                .unwrap();
            }
        }
        if matches!(format, CacheFormat::Misses) && !self.build_directory_moves.is_empty() {
            writeln!(
                out,
                "\nRegistry source observations bound to a changed build directory"
            )
            .unwrap();
            writeln!(
                out,
                "{:>8} {:>10}  package  reachable procedural macros",
                "jobs", "command s"
            )
            .unwrap();
            for row in &self.build_directory_moves {
                writeln!(
                    out,
                    "{:8} {:10.3}  {}  {}",
                    row.jobs,
                    seconds(row.command_us),
                    row.package,
                    row.evidence.macros.join(", ")
                )
                .unwrap();
            }
        }
        if !self.withheld.is_empty() {
            if self
                .withheld
                .iter()
                .any(|row| matches!(row.withheld.withheld.program, Program::BuildScript {}))
            {
                writeln!(out, "\nResults kept local").unwrap();
            } else {
                writeln!(out, "\nNot shared because of a macro").unwrap();
            }
            for row in &self.withheld {
                let WithheldPackage { package, withheld } = &row.withheld;
                writeln!(out, "{:8}  {package}: {withheld}", row.jobs).unwrap();
            }
        }
        if let Some(summary) = &self.estimates {
            writeln!(out, "\n{}", summary.text()).unwrap();
        }
        if let Some(h) = &self.health {
            writeln!(
                out,
                "\nLocal storage observations in {} runs",
                self.health_runs
            )
            .unwrap();
            writeln!(
                out,
                "Objects · {} corrupt, {} repairs, {} missing",
                h.object_corruptions, h.object_repairs, h.missing_objects
            )
            .unwrap();
            writeln!(
                out,
                "Manifests · {} corrupt, {} repairs, {} missing",
                h.manifest_corruptions, h.manifest_repairs, h.missing_manifests
            )
            .unwrap();
            writeln!(
                out,
                "{} invalid indexes, {} read failures, {} write failures",
                h.invalid_indexes, h.read_failures, h.write_failures
            )
            .unwrap();
            writeln!(
                out,
                "Collections · {} started, {} busy, {} failed, {} roots evicted",
                h.gc_runs, h.gc_skipped_busy, h.gc_failures, h.evicted_roots
            )
            .unwrap();
            writeln!(
                out,
                "Removed {} records ({} content bytes)",
                h.removed_records, h.removed_content_bytes
            )
            .unwrap();
            writeln!(
                out,
                "Transfers · {} pending, {} unqueued, {} failed reads, {} deadlines",
                t.pending,
                t.unqueued,
                t.transfers.get("failed_reads").copied().unwrap_or_default(),
                t.transfers.get("deadlines").copied().unwrap_or_default()
            )
            .unwrap();
        }
        if let Some(storage) = &self.storage {
            let local = &storage.storage;
            writeln!(
                out,
                "\nCurrent Cargo home · {} objects, {} manifests, {} content bytes",
                local.objects, local.manifests, local.content_bytes
            )
            .unwrap();
            if let Some(bytes) = storage.allocated_content_bytes {
                writeln!(out, "Allocated content · {bytes} bytes").unwrap();
            }
            writeln!(
                out,
                "References · {} bytes, {} unique bytes, {} missing records",
                storage.referenced_content_bytes,
                storage.unique_referenced_content_bytes,
                storage.missing_records
            )
            .unwrap();
            writeln!(out, "{} pending uploads", local.pending_uploads).unwrap();
        }
        out
    }
}

/// Read completed local sessions without contacting a storage destination.
pub fn report_cache(
    gctx: &GlobalContext,
    ws: Option<&Workspace<'_>>,
    opts: ReportCacheOptions,
) -> CargoResult<String> {
    ensure!(
        opts.macro_inputs == CacheDetail::Omit
            || matches!(
                (&opts.format, &opts.labels),
                (CacheFormat::Json, CacheLabels::Original)
            ),
        "--macro-inputs requires --format json without --redact"
    );
    let mut aggregate = Aggregate::default();
    let now = Timestamp::now().as_millisecond();
    let since = now - i64::from(opts.days) * 86_400_000;
    let configured = if matches!(opts.scope, CacheScope::Current) {
        crate::shared_storage::tier::history_project(gctx)?
    } else {
        None
    };
    let current = ws.map(|w| crate::util::short_hash(&w.root()));
    if matches!(opts.scope, CacheScope::Current) && configured.is_none() && current.is_none() {
        bail!("select a workspace, --project NAME or --all-projects");
    }
    let selected = |run: &Run| match &opts.scope {
        CacheScope::Current => match &configured {
            Some(name) => run.project.as_ref() == Some(name),
            None => run.worktree == current,
        },
        CacheScope::All => true,
        CacheScope::Project(name) => run.project.as_ref() == Some(name),
    };
    let dir = analysis::directory(gctx);
    if dir.try_exists()? {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if let Some(time) = analysis::timestamp(&entry.file_name().to_string_lossy())
                && (since..=now).contains(&time)
                && entry.file_type()?.is_file()
            {
                files.push((time, entry.path()));
            }
        }
        files.sort_unstable();
        for (time, path) in files {
            match Run::read(&path, time) {
                Ok(run) if selected(&run) => aggregate.include(run, &opts)?,
                Ok(_) => {}
                Err(_) => aggregate.skipped += 1,
            }
        }
    }
    let mut report = aggregate.finish(&opts);
    if opts.storage == CacheDetail::Include {
        let root = gctx
            .cargo_home()
            .as_path_unlocked()
            .join("storage")
            .join(crate::compiler::shared_storage::VERSION);
        report.storage = Some(crate::shared_storage::inventory(&root)?);
    }
    match opts.format {
        CacheFormat::Html => dashboard::render(&report),
        CacheFormat::Json => Ok(serde_json::to_string(&report)?),
        _ => Ok(report.text(&opts.format)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_moves_count_jobs_once_and_redact_all_names() {
        let mut aggregate = Aggregate::default();
        let opts = ReportCacheOptions {
            macro_inputs: CacheDetail::Omit,
            estimates: CacheDetail::Omit,
            health: CacheDetail::Omit,
            storage: CacheDetail::Omit,
            days: 1,
            scope: CacheScope::All,
            group_by: CacheGrouping::Package,
            labels: CacheLabels::Redacted,
            format: CacheFormat::Json,
        };
        let evidence = MacroMove {
            variables: vec!["ROOT".into(), "DATA".into()],
            macros: vec!["derive@1".into(), "helper@2".into()],
            macro_inputs: vec![
                analysis::MacroBinary {
                    package: "derive@1".into(),
                    blake3: ContentHash::of_bytes(b"one"),
                },
                analysis::MacroBinary {
                    package: "helper@2".into(),
                    blake3: ContentHash::of_bytes(b"two"),
                },
            ],
        };
        let mut other = evidence.clone();
        other.macro_inputs[1].blake3 = ContentHash::of_bytes(b"rebuilt");
        aggregate.macro_move(&opts, "app@1", &evidence, 7000);
        aggregate.macro_move(&opts, "app@1", &other, 9000);
        let observed = MacroMove {
            variables: Vec::new(),
            ..evidence.clone()
        };
        aggregate.macro_move(&opts, "dependency@2", &observed, 123);
        let report = aggregate.finish(&opts);
        assert_eq!(
            serde_json::to_value(&report).unwrap()["build_directory_moves"],
            serde_json::json!([{
                "package": "package-6",
                "macros": ["package-4", "package-5"],
                "jobs": 1,
                "command_us": 123,
            }])
        );
        assert_eq!(
            serde_json::to_value(&report).unwrap()["workspace_moves"],
            serde_json::json!([{
                "package": "package-1",
                "variables": ["variable-2", "variable-3"],
                "macros": ["package-4", "package-5"],
                "jobs": 2,
                "command_us": 16000,
            }])
        );

        let opts = ReportCacheOptions {
            macro_inputs: CacheDetail::Include,
            labels: CacheLabels::Original,
            ..opts
        };
        let mut aggregate = Aggregate::default();
        aggregate.macro_move(&opts, "app@1", &evidence, 7000);
        aggregate.macro_move(&opts, "app@1", &other, 9000);
        let mut legacy = evidence.clone();
        legacy.macro_inputs.clear();
        aggregate.macro_move(&opts, "app@1", &legacy, 1000);
        let report = aggregate.finish(&opts);
        assert_eq!(report.workspace_moves.len(), 3);
        assert_eq!(report.workspace_moves[0].evidence, other);
        assert_eq!(report.workspace_moves[1].evidence, evidence);
        assert_eq!(report.workspace_moves[2].evidence, legacy);
    }
}
