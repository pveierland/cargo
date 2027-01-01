//! Local integrity evidence for checking against an installed build.
//!
//! Write the evidence in the detailed fingerprint, before publishing the
//! ordinary short hash. A rebuild with the feature off replaces both files,
//! so it cannot accidentally renew evidence from an earlier build.

use std::hash::Hasher;
use std::io::{self, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context as _, ensure};
use cargo_util::collections::{HashMap, HashSet};
use itertools::Itertools as _;
use serde::{Deserialize, Serialize};

use super::dep_info::{DepInfoPathType, EncodedDepInfo, confined_file};
use super::{BuildRunner, Fingerprint, Unit, UnitRead, dep_info_loc};
use crate::compiler::custom_build::BuildScriptRunFiles;
use crate::compiler::{BuildContext, CompileMode, UnitIndex};
use crate::shared_storage::folders::Folders;
use crate::shared_storage::{build_cache, open_regular_with_len};
use crate::util::{CargoResult, StableHasher};
use crate::workspace::PackageId;

mod member;
pub(in crate::compiler) use member::MemberInputs;

const LOCAL_SCRIPT: &[u8] = b"local-script-v1";
const EVIDENCE_DOMAIN: &[u8] = b"cargo-check-reuse-build-v1";

/// Package selection and the caller's library search path can affect
/// rustc even when the ordinary local fingerprint is fresh.
pub(super) fn invocation_env() -> [&'static str; 2] {
    [
        "CARGO_PRIMARY_PACKAGE",
        cargo_util::paths::dylib_path_envvar(),
    ]
}

pub(in crate::compiler) enum LocalProduct {
    Compiler,
    /// Snapshot taken just before this compiler actually ran.
    Member(blake3::Hash),
    /// The original local Build receipt, bound to this exact cache entry.
    Restored(build_cache::RestoredReceipt),
    Script(Box<ScriptProduct>),
}

pub(in crate::compiler) struct ScriptProduct {
    out: PathBuf,
    digest: blake3::Hash,
    pub(super) receipt: Option<build_cache::runs::Receipt>,
}

impl LocalProduct {
    pub(in crate::compiler) fn script(
        (digest, out): (blake3::Hash, PathBuf),
        receipt: Option<build_cache::runs::Receipt>,
    ) -> Self {
        Self::Script(Box::new(ScriptProduct {
            out,
            digest,
            receipt,
        }))
    }
}

#[derive(Debug)]
pub(super) struct BuildProof {
    // Only a verified script run can authorize files under this directory.
    out: Option<PathBuf>,
    pub(super) digest: blake3::Hash,
    // Only a restored run can require an exact match in compiler dep-info.
    generated: Option<build_cache::runs::Generated>,
}

type Proof = Arc<OnceLock<BuildProof>>;

/// Only complete links and script runs consume proofs. Never pass them
/// along a pipelined rlib edge or across attempts.
#[derive(Default)]
pub(in crate::compiler) struct CheckProofs {
    slots: Mutex<HashMap<UnitIndex, Proof>>,
    helpers: HashSet<UnitIndex>,
}

impl CheckProofs {
    fn slot(&self, index: UnitIndex) -> Proof {
        self.slots.lock().unwrap().entry(index).or_default().clone()
    }

    /// Index shared units, not package names. A target library and a host
    /// dependency may share a unit or require distinct compiler products.
    pub(in crate::compiler) fn plan_helpers<'a>(
        &mut self,
        bcx: &BuildContext<'_, '_>,
        hosts: impl Iterator<Item = &'a Unit>,
    ) {
        self.helpers = hosts
            .filter(|host| host.target.is_custom_build())
            .filter_map(|host| {
                let edge = bcx.check_script_inputs(&bcx.unit_graph, host)?.first()?;
                Some(bcx.unit_to_index[&edge.unit])
            })
            .collect();
    }

    pub(in crate::compiler) fn is_helper(&self, index: UnitIndex) -> bool {
        self.helpers.contains(&index)
    }
}

enum Output {
    Library(Vec<LocalRun>),
    Host(PathBuf, Option<crate::util::interning::InternedString>),
    Run(Box<Run>),
}

struct LocalRun {
    files: BuildScriptRunFiles,
    out: PathBuf,
}

struct Run {
    files: BuildScriptRunFiles,
    folders: Folders,
}

enum Source {
    Registry(String),
    Member(Box<MemberInputs>),
}

pub(super) struct Evidence {
    cache: bool,
    layout: Option<u64>,
    source: Source,
    build: PathBuf,
    workspace: PathBuf,
    package: PathBuf,
    dep_info: PathBuf,
    messages: PathBuf,
    output: Output,
    input: Option<Proof>,
    provided: Option<Proof>,
}

/// Check cannot substitute a library whose ordinary dependencies reach
/// a procedural macro. That chain is part of the recursive fingerprint,
/// even if a later Check selects different roots. A script run stops
/// propagation, so macros used only by build scripts do not count.
pub(in crate::compiler) fn record_build_metadata(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> bool {
    runner.record_build_metadata
        && !(unit.target.is_lib()
            && runner
                .fingerprints
                .get(unit)
                .is_some_and(|fp| fp.macros == super::Macros::Reachable))
}

impl Evidence {
    pub(super) fn for_build(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Box<Self>> {
        if !record_build_metadata(runner, unit) {
            return None;
        }
        Some(Box::new(Self::paths(runner, unit)?))
    }

    fn paths(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let gctx = runner.bcx.gctx;
        let build = super::build_root(runner);
        let source = if unit.pkg.package_id().source_id().is_registry() {
            Source::Registry(unit.pkg.summary().checksum()?.to_owned())
        } else if member_library(runner, unit) {
            // Only prepare the expected command here. Imports may be in
            // flight until the job can actually run.
            let (cmd, _) = crate::compiler::prepare_rustc(runner, unit).ok()?;
            Source::Member(Box::new(MemberInputs::new(&cmd, &build)?))
        } else {
            return None;
        };
        let cache = gctx.cli_unstable().build_cache;
        let proof = |unit: &Unit| runner.check_proofs.slot(runner.bcx.unit_to_index[unit]);
        let (output, input, provided) = if matches!(source, Source::Member(_)) {
            (Output::Library(Vec::new()), None, None)
        } else if eligible(unit) {
            let runs = runner
                .unit_deps(unit)
                .iter()
                .map(|edge| &edge.unit)
                .filter(|dep| dep.mode.is_run_custom_build());
            let (script, local) = if cache {
                (runs.at_most_one().ok()?.map(proof), Vec::new())
            } else {
                let local = runs
                    .map(|run| LocalRun {
                        files: BuildScriptRunFiles::for_unit(runner, run),
                        out: runner.files().out_dir(run),
                    })
                    .collect();
                (None, local)
            };
            let helper = runner
                .check_proofs
                .is_helper(runner.bcx.unit_to_index[unit])
                .then(|| proof(unit));
            (Output::Library(local), script, helper)
        } else if runner.bcx.can_reuse_observed_scripts()
            && runner.unit_cache.is_some()
            && unit.target.is_custom_build()
            && unit.pkg.manifest().links().is_none()
        {
            if unit.mode.is_run_custom_build() {
                let [host] = runner.unit_deps(unit) else {
                    return None;
                };
                if host.unit.pkg != unit.pkg
                    || host.unit.target != unit.target
                    || host.unit.mode != CompileMode::Build
                    || runner
                        .bcx
                        .check_script_inputs(&runner.bcx.unit_graph, &host.unit)
                        .is_none()
                    || runner.planned_scripts.contains_key(unit)
                {
                    return None;
                }
                let files = BuildScriptRunFiles::for_unit(runner, unit);
                (
                    Output::Run(Box::new(Run {
                        files,
                        folders: Folders::of_user(gctx),
                    })),
                    Some(proof(&host.unit)),
                    Some(proof(unit)),
                )
            } else {
                let helper = runner
                    .bcx
                    .check_script_inputs(&runner.bcx.unit_graph, unit)?
                    .first();
                let path = runner
                    .files()
                    .build_script_dir(unit)
                    .join(unit.target.crate_name());
                (
                    Output::Host(path, helper.map(|edge| edge.extern_crate_name)),
                    helper.map(|edge| proof(&edge.unit)),
                    Some(proof(unit)),
                )
            }
        } else {
            return None;
        };
        Some(Self {
            cache,
            output,
            input,
            provided,
            layout: gctx.virtual_paths.as_ref().map(|paths| {
                let mut hash = StableHasher::new();
                paths.hash_layout(&mut hash);
                Hasher::finish(&hash)
            }),
            source,
            build,
            workspace: runner.bcx.ws.root().to_owned(),
            package: unit.pkg.root().to_owned(),
            dep_info: dep_info_loc(runner, unit),
            messages: runner.files().message_cache_path(unit),
        })
    }

    pub(super) fn transferable(&self) -> bool {
        // A scripted library additionally needs the proof of its own run,
        // which in turn requires its host. See the input check in digest.
        self.cache && matches!(self.output, Output::Library(_) | Output::Host(..))
    }

    pub(super) fn digest(
        &self,
        fingerprint: &Fingerprint,
        product: Option<&LocalProduct>,
    ) -> Option<BuildProof> {
        let mut hash = BufWriter::with_capacity(64 * 1024, blake3::Hasher::new());
        self.digest_into(fingerprint, product, &mut hash)
    }

    fn verification_digest(
        &self,
        fingerprint: &Fingerprint,
        hash: &mut BufWriter<blake3::Hasher>,
    ) -> Option<BuildProof> {
        // Success flushed the entire previous frame. An early return
        // aborts the traversal, so never accept a writer with pending bytes.
        if !hash.buffer().is_empty() {
            return None;
        }
        hash.get_mut().reset();
        self.digest_into(fingerprint, None, hash)
    }

    /// A missing product is used for the read-only Check probe.
    fn digest_into(
        &self,
        fingerprint: &Fingerprint,
        product: Option<&LocalProduct>,
        hash: &mut BufWriter<blake3::Hasher>,
    ) -> Option<BuildProof> {
        // Only the original compiler can supply new evidence. A cache hit
        // must reproduce it, including both installed files, the receiving
        // fingerprint, diagnostics and regenerated dep-info.
        let expected = match product {
            Some(LocalProduct::Restored(receipt)) if self.transferable() => {
                let files = self
                    .input
                    .as_ref()
                    .and_then(|proof| proof.get()?.generated.as_ref());
                Some(receipt.expected(files)?)
            }
            Some(LocalProduct::Restored(_)) => return None,
            Some(LocalProduct::Script(script)) => script
                .receipt
                .as_ref()
                .and_then(|receipt| receipt.expected()),
            _ => None,
        };
        // Buffer headers and file contents together so BLAKE3 usually
        // receives large, aligned updates.
        match &self.source {
            Source::Registry(_) => {
                if matches!(product, Some(LocalProduct::Member(_))) {
                    return None;
                }
                hash.write_all(EVIDENCE_DOMAIN).ok()?;
            }
            Source::Member(inputs) => {
                let current = inputs.digest_with(&self.package, hash)?;
                match product {
                    None => {}
                    Some(LocalProduct::Member(before)) if *before == current => {}
                    _ => return None,
                }
                hash.write_all(b"cargo-check-workspace-member-v1").ok()?;
                hash.write_all(current.as_bytes()).ok()?;
            }
        }
        // Bind the input policy so an earlier producer that did not check
        // these names cannot supply evidence for a new invocation.
        for name in invocation_env() {
            hash.write_all(name.as_bytes()).ok()?;
            hash.write_all(&[0]).ok()?;
        }
        if self.cache || self.layout.is_some() {
            hash.write_all(b"shared-or-virtual").ok()?;
            hash.write_all(&[self.cache as u8, self.layout.is_some() as u8])
                .ok()?;
            hash.write_all(&self.layout.unwrap_or_default().to_le_bytes())
                .ok()?;
        }
        if let Source::Registry(checksum) = &self.source {
            hash.write_all(&(checksum.len() as u64).to_le_bytes())
                .ok()?;
            hash.write_all(checksum.as_bytes()).ok()?;
        }
        hash.write_all(&fingerprint.hash_u64().to_le_bytes()).ok()?;
        if let Some(input) = &self.input {
            hash.write_all(b"script-input").ok()?;
            // Only a complete compiler restore supplied the dep-info map
            // checked above. Avoid certifying a new compilation by accident.
            let proof = input.get()?;
            if proof.generated.is_some() && matches!(product, Some(LocalProduct::Compiler)) {
                return None;
            }
            hash.write_all(proof.digest.as_bytes()).ok()?;
        }
        let mut out = None;
        match (&self.output, product) {
            (
                Output::Library(local),
                None
                | Some(LocalProduct::Compiler | LocalProduct::Member(_) | LocalProduct::Restored(_)),
            ) => {
                for run in local {
                    let digest = run.files.local_script_digest(&run.out)?;
                    hash.write_all(LOCAL_SCRIPT).ok()?;
                    hash.write_all(digest.as_bytes()).ok()?;
                }
                let [a, b] = fingerprint.outputs.as_slice() else {
                    return None;
                };
                let (metadata, archive) = if a.extension()? == "rmeta" {
                    (a, b)
                } else {
                    (b, a)
                };
                if metadata.extension()? != "rmeta" || archive.extension()? != "rlib" {
                    return None;
                }
                digest_file(hash, metadata)?;
                digest_file(hash, archive)?;
                self.compiler_inputs(hash)?;
            }
            (
                Output::Host(program, helper),
                None | Some(LocalProduct::Compiler | LocalProduct::Restored(_)),
            ) => {
                let [executable] = fingerprint.outputs.as_slice() else {
                    return None;
                };
                if executable != program {
                    return None;
                }
                hash.write_all(b"script-host").ok()?;
                if let Some(name) = helper {
                    // The digest above covers the helper's archive and metadata.
                    // Also bind the exact --extern name consumed by this link.
                    hash.write_all(b"helper-v1").ok()?;
                    hash.write_all(&(name.len() as u64).to_le_bytes()).ok()?;
                    hash.write_all(name.as_bytes()).ok()?;
                }
                digest_file(hash, executable)?;
                self.compiler_inputs(hash)?;
            }
            (Output::Run(run), product) => {
                let (digest, directory) = match product {
                    Some(LocalProduct::Script(script)) => (script.digest, script.out.clone()),
                    None => run
                        .files
                        .script_digest(&run.folders, build_cache::runs::ScriptFiles::Recorded)?,
                    _ => return None,
                };
                out = Some(directory);
                hash.write_all(b"script-run").ok()?;
                hash.write_all(digest.as_bytes()).ok()?;
            }
            _ => return None,
        }
        hash.flush().ok()?;
        let actual = hash.get_ref().finalize();
        if expected.is_some_and(|digest| digest != actual) {
            tracing::debug!(target: "cargo::check_reuse", "restored build receipt changed");
            return None;
        }
        Some(BuildProof {
            digest: actual,
            out,
            generated: None,
        })
    }

    /// Expose the proof to the next job only after the publication marker
    /// was written, or the recorded evidence was checked successfully.
    pub(super) fn provide(
        &self,
        mut proof: BuildProof,
        generated: Option<build_cache::runs::Generated>,
    ) {
        if let Some(provided) = &self.provided {
            proof.generated = generated;
            provided.set(proof).expect("script unit visited twice");
        }
    }

    fn compiler_inputs(&self, hash: &mut BufWriter<blake3::Hasher>) -> Option<()> {
        // Even an unscripted library can include an external file. Bind
        // the count on every compiler receipt, including zero, so evidence
        // predating the checks on original paths cannot match.
        let (file, len) = open_regular_with_len(&self.dep_info).ok()?;
        if len > 4 << 20 {
            return None;
        }
        let mut bytes = Vec::with_capacity(len as usize);
        if file.take(len + 1).read_to_end(&mut bytes).ok()? as u64 != len {
            return None;
        }
        digest_header(hash, &self.dep_info, len)?;
        hash.write_all(&bytes).ok()?;
        let files = EncodedDepInfo::parse(&bytes)?.files;
        hash.write_all(&(files.len() as u64).to_le_bytes()).ok()?;
        let member = matches!(self.source, Source::Member(_));
        if member && files.is_empty() {
            return None;
        }
        for (kind, relative, _) in files {
            if member {
                // The full snapshot covers only files below this package.
                if kind != DepInfoPathType::PackageRootRelative
                    || confined_file(&self.package, &relative)?.as_os_str() != relative.as_os_str()
                {
                    return None;
                }
                continue;
            }
            let path = match kind {
                DepInfoPathType::BuildRootRelative => self.build.join(&relative),
                DepInfoPathType::WorkspaceRootRelative if !relative.is_absolute() => {
                    self.workspace.join(&relative)
                }
                _ => return None,
            };
            // A shared run digest covers all regular top-level files. Its
            // proof must belong to this unit and match the exact spelling.
            if let Some(out) = self
                .input
                .as_ref()
                .and_then(|proof| proof.get()?.out.as_ref())
                && out.join(path.file_name()?).as_os_str() == path.as_os_str()
            {
                continue;
            }
            if kind != DepInfoPathType::BuildRootRelative {
                return None;
            }
            // Registry files normally disappear during translation. They
            // remain build-relative when CARGO_HOME is under the build root.
            let package = self.package.starts_with(&self.build) && path.starts_with(&self.package);
            let generated = matches!(&self.output, Output::Library(local)
                if local.iter().any(|run| path.starts_with(&run.out)));
            if relative.is_absolute() || !(package || generated) {
                return None;
            }
            let resolved = confined_file(&self.build, &relative)?;
            if !(package && self.build.join(&resolved).starts_with(&self.package))
                && resolved.as_os_str() != relative.as_os_str()
            {
                return None;
            }
            // An empty include_bytes! input is valid.
            digest_regular(hash, &path)?;
        }
        match self.messages.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(meta) if meta.is_file() => {
                // Cargo also requests a silent unused-extern report for
                // workspace packages. Preserve those bytes on replay.
                let report = build_cache::silent_build_report(&self.messages)?;
                digest_header(hash, &self.messages, report.len() as u64)?;
                hash.write_all(report.as_bytes()).ok()?;
            }
            _ => return None,
        }
        Some(())
    }
}

pub(in crate::compiler) fn member_library(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    unit.mode == CompileMode::Build
        && runner.bcx.check_member(unit)
        && !runner.is_primary_package(unit)
}

pub(in crate::compiler) fn eligible(unit: &Unit) -> bool {
    unit.mode == CompileMode::Build
        && unit.pkg.package_id().source_id().is_registry()
        && unit.target.is_lib()
        && !unit.target.proc_macro()
        && !unit.profile.incremental
}

fn digest_file(hash: &mut BufWriter<blake3::Hasher>, path: &Path) -> Option<()> {
    (digest_regular(hash, path)? != 0).then_some(())
}

fn digest_regular(hash: &mut BufWriter<blake3::Hasher>, path: &Path) -> Option<u64> {
    let (file, len) = open_regular_with_len(path).ok()?;
    digest_header(hash, path, len)?;
    (io::copy(&mut file.take(len.checked_add(1)?), hash).ok()? == len).then_some(len)
}

fn digest_header(hash: &mut BufWriter<blake3::Hasher>, path: &Path, len: u64) -> Option<()> {
    let name = path.file_name()?.as_encoded_bytes();
    hash.write_all(&(name.len() as u64).to_le_bytes()).ok()?;
    hash.write_all(name).ok()?;
    hash.write_all(&len.to_le_bytes()).ok()
}

pub(super) fn serialize(
    fingerprint: &Fingerprint,
    digest: blake3::Hash,
) -> serde_json::Result<String> {
    #[derive(Serialize)]
    struct WithEvidence<'a> {
        #[serde(flatten)]
        fingerprint: &'a Fingerprint,
        check_reuse_build_v1: &'a str,
    }
    serde_json::to_string(&WithEvidence {
        fingerprint,
        check_reuse_build_v1: digest.to_hex().as_str(),
    })
}

/// Each Check traversal has its own writer. Only reuse the allocation,
/// never the hash state or a proof from a previous attempt.
fn verification_buffer() -> BufWriter<blake3::Hasher> {
    BufWriter::with_capacity(256 * 1024, blake3::Hasher::new())
}

/// Called only after the ordinary freshness check, under the same lock.
pub(in crate::compiler) fn reuse_build_metadata(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<()> {
    let expected = read_receipt(runner, unit)?.context("missing local build evidence")?;
    let mut hash = BufWriter::with_capacity(64 * 1024, blake3::Hasher::new());
    verify(runner, unit, expected, &mut hash)
}

/// Local scripts are covered by the producer's own evidence. Read every
/// receipt before deciding which products need verification under this lock.
pub(in crate::compiler) fn verify_local_inputs<'a>(
    runner: &BuildRunner<'_, '_>,
    producers: &HashSet<Unit>,
    inputs: impl Iterator<Item = &'a Unit>,
) -> CargoResult<HashSet<PackageId>> {
    let mut missing = HashSet::default();
    let mut receipts = Vec::with_capacity(producers.len());
    for unit in producers {
        match read_receipt(runner, unit)
            .with_context(|| format!("reading build evidence for {}", unit.pkg))?
        {
            Some(expected) => receipts.push((unit, expected)),
            None => {
                missing.insert(unit.pkg.package_id());
            }
        }
    }
    if !missing.is_empty() {
        // Exclude whole packages, crossing script and host edges too.
        // Dropping a runtime producer can change its shared host profile
        // and hence the identity of every script that depends on it.
        let mut consumers: HashMap<PackageId, Vec<PackageId>> = HashMap::default();
        for unit in inputs {
            let owner = unit.pkg.package_id();
            for dep in runner.unit_deps(unit) {
                let input = dep.unit.pkg.package_id();
                if input != owner {
                    consumers.entry(input).or_default().push(owner);
                }
            }
        }
        let mut pending: Vec<_> = missing.iter().copied().collect();
        while let Some(input) = pending.pop() {
            if let Some(owners) = consumers.get(&input) {
                pending.extend(
                    owners
                        .iter()
                        .copied()
                        .filter(|owner| missing.insert(*owner)),
                );
            }
        }
        // The retry verifies survivors under new locks. Still reject a
        // damaged dependent that would disappear from the smaller graph.
        receipts.retain(|(unit, _)| missing.contains(&unit.pkg.package_id()));
    }
    let mut hash = verification_buffer();
    for (unit, expected) in receipts {
        verify(runner, unit, expected, &mut hash)
            .with_context(|| format!("checking build evidence for {}", unit.pkg))?;
    }
    Ok(missing)
}

/// A restored build or an unsupported script can lack local evidence. Keep
/// absence distinct from a malformed receipt. Never carry positive evidence
/// into a smaller graph, which must acquire its own locks and recheck every
/// surviving unit.
pub(in crate::compiler) fn verify_shared_inputs<'a>(
    runner: &BuildRunner<'_, '_>,
    inputs: impl Iterator<Item = &'a Unit>,
) -> CargoResult<HashSet<PackageId>> {
    let mut missing = HashSet::default();
    let mut helpers = Vec::new();
    let mut hosts = Vec::new();
    let mut runs = Vec::new();
    let mut libraries = Vec::new();
    for unit in inputs {
        let Some(expected) = read_receipt(runner, unit)
            .with_context(|| format!("reading build evidence for {}", unit.pkg))?
        else {
            missing.insert(unit.pkg.package_id());
            continue;
        };
        if runner
            .check_proofs
            .is_helper(runner.bcx.unit_to_index[unit])
        {
            helpers.push((unit, expected));
        } else if !unit.target.is_custom_build() {
            libraries.push((unit, expected));
        } else if unit.mode.is_run_custom_build() {
            runs.push((unit, expected));
        } else {
            hosts.push((unit, expected));
        }
    }
    if !missing.is_empty() {
        // The retry will verify surviving inputs under its own locks. Still
        // check a host with an unproved run if its helper has a receipt.
        hosts.retain(|(unit, _)| {
            missing.contains(&unit.pkg.package_id())
                && !runner
                    .unit_deps(unit)
                    .iter()
                    .any(|edge| missing.contains(&edge.unit.pkg.package_id()))
        });
        let required: HashSet<_> = hosts
            .iter()
            .flat_map(|(host, _)| runner.unit_deps(host))
            .map(|edge| &edge.unit)
            .collect();
        helpers.retain(|(unit, _)| required.contains(unit));
    }
    // A single helper can serve several hosts and also be an ordinary
    // producer. The traversal includes it only once.
    let mut hash = verification_buffer();
    for (unit, expected) in helpers {
        verify(runner, unit, expected, &mut hash)
            .with_context(|| format!("checking build dependency evidence for {}", unit.pkg))?;
    }
    for (unit, expected) in hosts {
        verify(runner, unit, expected, &mut hash)
            .with_context(|| format!("checking host evidence for {}", unit.pkg))?;
    }
    if missing.is_empty() {
        // Libraries consume the proofs of their own script runs.
        for (unit, expected) in runs.into_iter().chain(libraries) {
            verify(runner, unit, expected, &mut hash)
                .with_context(|| format!("checking build evidence for {}", unit.pkg))?;
        }
    }
    Ok(missing)
}

fn read_receipt(runner: &BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<Option<blake3::Hash>> {
    // Only an absent field in an otherwise current fingerprint is a gap.
    // In particular, explicit null and malformed digests are errors.
    fn present<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
        String::deserialize(de).map(Some)
    }

    #[derive(Deserialize)]
    struct Recorded {
        #[serde(flatten)]
        fingerprint: Fingerprint,
        #[serde(default, deserialize_with = "present")]
        check_reuse_build_v1: Option<String>,
    }

    let loc = UnitRead::require(runner, unit)
        .marker()
        .with_extension("json");
    let (file, len) = open_regular_with_len(&loc).context("missing build fingerprint")?;
    ensure!(len <= 4 << 20, "oversized build fingerprint");
    let mut bytes = Vec::with_capacity(len as usize);
    let count = file.take(len + 1).read_to_end(&mut bytes)?;
    ensure!(
        count as u64 == len,
        "build fingerprint changed while reading"
    );
    let recorded = serde_json::from_slice::<Recorded>(&bytes)
        .context("missing or invalid evidence from a flagged build")?;
    let fingerprint = runner
        .fingerprints
        .get(unit)
        .context("no current fingerprint")?;
    ensure!(
        recorded.fingerprint.hash_u64() == fingerprint.hash_u64(),
        "build fingerprint changed"
    );
    Ok(recorded
        .check_reuse_build_v1
        .map(blake3::Hash::from_hex)
        .transpose()?)
}

fn verify(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    expected: blake3::Hash,
    hash: &mut BufWriter<blake3::Hasher>,
) -> CargoResult<()> {
    let fingerprint = &runner.fingerprints[unit];
    let files = Evidence::paths(runner, unit).context("unsupported build dependency")?;
    let actual = files
        .verification_digest(fingerprint, hash)
        .context("unavailable build outputs or diagnostics")?;
    ensure!(actual.digest == expected, "build output digest changed");
    files.provide(actual, None);
    Ok(())
}

#[test]
fn verification_buffer_isolates_receipts() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let files = Evidence {
        cache: false,
        layout: None,
        source: Source::Registry("a".repeat(64)),
        build: root.to_owned(),
        workspace: root.to_owned(),
        package: root.to_owned(),
        dep_info: root.join("dep-lib"),
        messages: root.join("output-lib"),
        output: Output::Library(Vec::new()),
        input: None,
        provided: None,
    };
    let mut fingerprint = Fingerprint::new();
    let metadata = root.join("lib.rmeta");
    let archive = root.join("lib.rlib");
    fingerprint.outputs = vec![metadata.clone(), archive.clone()];
    fs::write(
        &files.dep_info,
        EncodedDepInfo::default().serialize().unwrap(),
    )
    .unwrap();
    fs::write(&archive, b"archive").unwrap();

    let mut hash = verification_buffer();
    for size in [1, hash.capacity() + 1, 3] {
        fs::write(&metadata, vec![42; size]).unwrap();
        let expected = files
            .digest(&fingerprint, Some(&LocalProduct::Compiler))
            .unwrap();
        let actual = files.verification_digest(&fingerprint, &mut hash).unwrap();
        assert_eq!(actual.digest, expected.digest);
        assert!(hash.buffer().is_empty());
    }

    // Failure after reading metadata leaves a partial frame. Never roll
    // its bytes into the next receipt, even if the missing file returns.
    fs::remove_file(&archive).unwrap();
    assert!(files.verification_digest(&fingerprint, &mut hash).is_none());
    fs::write(&archive, b"archive").unwrap();
    assert!(files.verification_digest(&fingerprint, &mut hash).is_none());
    assert!(
        files
            .verification_digest(&fingerprint, &mut verification_buffer())
            .is_some()
    );
}
