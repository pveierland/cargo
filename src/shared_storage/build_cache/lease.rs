//! Advisory local coordination. A lease can delay a command, but it never
//! authorizes a hit. The worker reconstructs the full request and validates
//! every candidate after admission, even if the lease was uncontended.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cargo_util::{ProcessBuilder, paths};

use super::{
    Candidate, CandidateFile, ContentHash, InputDigest, KeyHasher, Recipe, RootedPath, env_digest,
    valid_env_name,
};
use crate::compiler::{BuildRunner, Unit};
use crate::shared_storage::{check_directory, locking, open_regular};
use crate::util::flock;

const RUSTC_LEASE_DOMAIN: &str = "cargo-rustc-lease-v1";
const SCRIPT_LEASE_DOMAIN: &str = "cargo-script-lease-v1";
const UNPACKED_LEASE_DOMAIN: &str = "cargo-local-unpacked-lease-v1";

pub(crate) enum Probe {
    Proceed,
    Owner(locking::StorageLock),
    Busy(Hint),
}

fn bounded_digest(path: &Path, budget: &mut u64) -> Option<ContentHash> {
    bounded_file(open_regular(path).ok()?, budget)
}

fn bounded_file(file: fs::File, budget: &mut u64) -> Option<ContentHash> {
    let mut source = file.take(*budget + 1);
    let mut hash = blake3::Hasher::new();
    *budget = budget.checked_sub(io::copy(&mut source, &mut hash).ok()?)?;
    Some(hash.finalize().into())
}

/// Hash variables that have appeared in recorded conditions. Never
/// use a value reported by another process as evidence of our own inputs.
fn hash_environment(
    key: &mut KeyHasher,
    candidates: &[Candidate],
    digest: impl Fn(&str) -> Option<ContentHash>,
) {
    let names: BTreeSet<_> = candidates
        .iter()
        .flat_map(|candidate| &candidate.env)
        .map(|env| &env.name)
        .filter(|name| valid_env_name(name))
        .collect();
    for name in names {
        match digest(name) {
            Some(hash) => key.hash_field("env", name.as_bytes(), hash),
            None => key.str_field("absent", name),
        }
    }
}

/// Use exact command inputs even on the first miss. Other environment
/// values may relocate between worktrees and must not split this lease.
fn hash_command_inputs(
    key: &mut KeyHasher,
    names: &BTreeSet<String>,
    cmd: &ProcessBuilder,
    approved: impl for<'a> Fn(&str, &'a std::ffi::OsStr) -> Option<&'a [u8]>,
) {
    for name in names {
        if let Some(value) = cmd.get_env(name) {
            key.str_field("macro-env", name);
            if let Some(suffix) = approved(name, &value) {
                key.field("macro-independent-of-workspace-env-v1", suffix);
            } else {
                key.field("value", value.as_encoded_bytes());
            }
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Evidence {
    files: BTreeMap<PathBuf, ContentHash>,
    links: BTreeMap<PathBuf, ContentHash>,
}

/// Charge the worker's full workspace walk to the same budget as the
/// package traversal, including repeated visits through different links.
fn linked_file(
    path: &Path,
    links: &super::SourceLinks,
    entries: &mut usize,
    bytes: &mut u64,
) -> Option<(ContentHash, ContentHash)> {
    let super::SourceLinks::Workspace { root, .. } = links else {
        return None;
    };
    let parent = path.parent()?.strip_prefix(root).ok()?;
    *entries = entries.checked_sub(parent.components().count())?;
    // Charge the readlink and both canonicalizations in addition to the
    // path components. Shallow links can otherwise dominate scheduler time.
    *entries = entries.checked_sub(3)?;
    let target = fs::read_link(path).ok()?;
    let raw = target.as_os_str().as_encoded_bytes();
    *bytes = bytes.checked_sub(u64::try_from(raw.len()).ok()?)?;
    *entries = entries.checked_sub(target.components().count())?;
    // Only recipes without excluded directories enable this probe.
    let file = links.workspace_file(path, &target, &[])?;
    Some((ContentHash::of_bytes(raw), bounded_file(file, bytes)?))
}

/// Bound the scheduler's work even on the first build, when no dep-info is
/// available. Discard partial evidence. Never open a path from the index.
fn source_evidence<'a>(
    root: &Path,
    workspace: impl FnOnce() -> Option<&'a super::SourceLinks>,
) -> Option<Evidence> {
    const LIMIT: u64 = 256 * 1024;
    let workspace = std::cell::LazyCell::new(workspace);
    let mut bytes = LIMIT;
    let mut entries = 128usize;
    let mut sources = Evidence::default();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        check_directory(&dir).ok()?;
        for entry in fs::read_dir(dir).ok()? {
            entries = entries.checked_sub(1)?;
            let entry = entry.ok()?;
            let path = entry.path();
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            let relative = path.strip_prefix(root).ok()?.to_owned();
            let digest = if kind.is_symlink() {
                let (payload, digest) =
                    linked_file(&path, (*workspace)?, &mut entries, &mut bytes)?;
                if sources.links.insert(relative.clone(), payload).is_some() {
                    return None;
                }
                digest
            } else {
                bounded_digest(&path, &mut bytes)?
            };
            sources.files.insert(relative, digest);
        }
    }
    tracing::trace!(bytes = LIMIT - bytes, "build cache lease inputs hashed");
    Some(sources)
}

/// Check for plausible local hits before waiting. The full request digest
/// also requires the compiler, dependencies and final command. Leave those
/// to the worker. A false positive here only permits duplicate work.
fn rustc_miss(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<ContentHash> {
    // Coordination probes must not report another compiler eligibility decision.
    let cache = runner.unit_cache.clone()?;
    // A cheap metadata result may never be published. Queuing worktrees
    // behind each such check could serialize them without a possible hit.
    if unit.mode.is_check() && !cache.check.minimum.is_zero() {
        return None;
    }
    let mut recipe = Recipe::from_lookup(runner, unit, cache, super::lookup(runner, unit).ok()?)?;
    // Predict what prepare_out_dir will preserve. The worker still checks
    // the entire directory after cleanup, including unexpected new files.
    if recipe.unpacked && unit.profile.incremental && has_retained_debug_files(&recipe.output) {
        return None;
    }
    let index = recipe.cache.store.current_index(recipe.key).ok()?;
    let mut key = KeyHasher::new(RUSTC_LEASE_DOMAIN);
    key.hash_field("unit", b"", recipe.key.as_hash());
    if recipe.runs_programs() {
        recipe.cache.hash_tracked_for_lease(&mut key);
    }
    if let Some(local) = recipe.local_registry_key() {
        // Only the final command can rule out a local candidate. Avoid
        // delaying a potential hit, even if the portable index is empty.
        if !recipe
            .cache
            .store
            .current_index(local)
            .ok()?
            .candidates
            .is_empty()
        {
            return None;
        }
        key.hash_field("local-registry", b"", local.as_hash());
    }
    // Registry lookup already binds the package, source URL and archive
    // checksum. Coordinate misses without scanning the unpacked tree.
    // Lease ownership only schedules work. Both the owner and contenders
    // still validate their complete request in the worker.
    let registry = unit.pkg.package_id().source_id().is_registry();
    let sources = if registry {
        BTreeMap::new()
    } else {
        let sources = source_evidence(&recipe.package, || {
            // Only extend coordination for cold local incremental libraries.
            // Keep possible hits, provider transfers and private sessions on
            // their existing paths. No extra configuration reads without links.
            let bcx = runner.bcx;
            if !index.candidates.is_empty()
                || index.has_records()
                || recipe.product != super::Product::Library
                || recipe.incremental.is_none()
                || !recipe.excluded.is_empty()
                || recipe.cache.virtual_paths.is_some()
                || recipe.cache.verifying()
                || recipe.cache.persistence.is_some()
                || !unit.pkg.package_id().source_id().is_path()
                || !bcx.ws.is_member(&unit.pkg)
                || super::super::tier::seed_budget(bcx.gctx).ok()?.is_some()
                || super::super::tier::Destination::configured(bcx.gctx)
                    .ok()?
                    .is_some()
            {
                return None;
            }
            recipe.links.as_ref()
        })?;
        for (path, digest) in &sources.links {
            key.hash_field(
                "workspace-link",
                path.as_os_str().as_encoded_bytes(),
                *digest,
            );
        }
        for (path, digest) in &sources.files {
            key.hash_field("source", path.as_os_str().as_encoded_bytes(), *digest);
        }
        sources.files
    };
    // A macro can compute a name without leaving dep-info. Even without
    // macros, a test linker can see test-only settings that the ordinary
    // caller map in hash_tracked_for_lease does not contain.
    let exact_inputs = if !recipe.dependencies.macros().is_empty() {
        let names = &recipe.cache.macro_environment;
        (!names.is_empty()).then_some(names)
    } else if unit.mode.is_rustc_test() && recipe.runs_programs() {
        recipe.cache.environment.test_only()
    } else {
        None
    };
    if !index.candidates.is_empty() {
        // Resolve the same script output locations as the full request
        // before checking evidence from the previous compilation.
        recipe.dependencies.resolve_private(&recipe.cache);
    }
    if exact_inputs.is_some() || !index.candidates.is_empty() {
        let mut cmd = runner
            .compilation
            .rustc_process(
                unit,
                runner.is_primary_package(unit),
                runner.bcx.ws.is_member(&unit.pkg),
            )
            .ok()?;
        if let Some(names) = exact_inputs {
            // A script can replace distinct caller values with the same
            // rustc-env directive, or distinguish otherwise identical inputs.
            crate::compiler::apply_script_outputs_for_lease(&mut cmd, runner, unit).ok()?;
            hash_command_inputs(&mut key, names, &cmd, |name, value| {
                recipe.lease_workspace_env(name, value)
            });
        }
        let file_matches = |file: &CandidateFile| {
            if registry && matches!(file.path, RootedPath::Pkg(_)) {
                return true;
            }
            if !matches!(file.path, RootedPath::Build(_) | RootedPath::Pkg(_)) {
                return recipe.matches_recorded_file(file, &cmd);
            }
            let (RootedPath::Pkg(path), InputDigest::Blake3(hash)) = (&file.path, &file.digest)
            else {
                return false;
            };
            paths::bytes2path(path).is_ok_and(|path| {
                super::verified_input(&recipe.package, &path, &sources) == Some(hash)
            })
        };
        let moved = |request| {
            super::components::may_move(&recipe)
                && super::components::Components::previous(&recipe.cache.store, request)
                    .is_some_and(|previous| previous.moved_for_lease(&recipe, &cmd))
        };
        if plausible_hit(&index.candidates, &cmd, file_matches, moved) {
            return None;
        }
        hash_environment(&mut key, &index.candidates, |name| env_digest(&cmd, name));
    }
    Some(key.finish_hash())
}

/// A macro can read a configured workspace root without a dep-info
/// entry. Only consult local hints for otherwise plausible candidates.
/// The index already bounds their number. Missing evidence keeps the
/// optimistic fast path, including for records from earlier versions.
fn plausible_hit(
    candidates: &[Candidate],
    cmd: &ProcessBuilder,
    file_matches: impl Fn(&CandidateFile) -> bool,
    workspace_moved: impl Fn(ContentHash) -> bool,
) -> bool {
    candidates.iter().any(|candidate| {
        candidate.files.iter().all(&file_matches)
            && candidate.env.iter().all(|env| {
                valid_env_name(&env.name) && env.value_hash == env_digest(cmd, &env.name)
            })
            && !candidate.request.is_some_and(&workspace_moved)
    })
}

fn has_retained_debug_files(output: &Path) -> bool {
    match output.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => return false,
        Err(error) => return error.kind() != io::ErrorKind::NotFound,
        Ok(_) => {}
    }
    let Ok(mut entries) = output.read_dir() else {
        return true;
    };
    entries.any(|entry| match entry {
        Ok(entry) => {
            super::dwo::companion(&entry.path())
                && entry.file_type().ok().is_none_or(|kind| kind.is_file())
        }
        Err(_) => true,
    })
}

/// The script command and the effects declared by stdout are only available
/// in the worker. Group trusted scripts by the same package and executable
/// digest that goes into that command, plus known environment reads.
fn script_key(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<ContentHash> {
    // Declared generator inputs can include thousands of files. Keep
    // these scans in the worker, outside the scheduler's critical path.
    let trust = runner.bcx.gctx.cli_unstable().build_cache_script.as_ref()?;
    if !trust.inputs.is_empty() {
        return None;
    }
    let recipe = super::script::Recipe::prepare(runner, unit)?;
    let cache = runner.unit_cache.as_ref()?;
    let index = cache.store.current_index(recipe.lookup_key()).ok()?;
    // Include the executable, which may have debug information. Avoid
    // unbounded reads on the scheduler even for an opted-in package.
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut budget = LIMIT;
    let inputs = recipe.input_digest_with(|path| bounded_digest(path, &mut budget))?;
    tracing::trace!(bytes = LIMIT - budget, "build cache lease inputs hashed");
    let mut key = KeyHasher::new(SCRIPT_LEASE_DOMAIN);
    key.hash_field("inputs", b"", inputs);
    cache.hash_tracked_for_lease(&mut key);
    hash_environment(&mut key, &index.candidates, |name| {
        runner
            .bcx
            .gctx
            .get_env_os(name)
            .map(|value| ContentHash::of_bytes(value.as_encoded_bytes()))
    });
    Some(key.finish_hash())
}

/// A hint may defer a pending command while a lease is busy. Refresh it
/// periodically so changed inputs can stop waiting for an unrelated owner.
#[derive(Clone, Copy)]
pub(crate) struct Hint {
    key: ContentHash,
    observed: Instant,
}

pub(crate) fn probe(runner: &BuildRunner<'_, '_>, unit: &Unit, hint: Option<Hint>) -> Probe {
    let Some(cache) = &runner.unit_cache else {
        return Probe::Proceed;
    };
    let leases = &cache.store.layout.leases;
    if !is_supported(leases) {
        return Probe::Proceed;
    }
    let registry =
        !unit.mode.is_run_custom_build() && unit.pkg.package_id().source_id().is_registry();
    let probe = probe_key(leases, hint, Instant::now(), registry, || {
        if unit.mode.is_run_custom_build() {
            script_key(runner, unit)
        } else {
            rustc_miss(runner, unit)
        }
    });
    match probe {
        Probe::Busy(_)
            if unit.mode.is_run_custom_build() && runner.bcx.gctx.avoid_script_wait() =>
        {
            tracing::debug!("skipping a busy build script lease");
            Probe::Proceed
        }
        other => other,
    }
}

fn probe_key(
    leases: &Path,
    previous: Option<Hint>,
    now: Instant,
    registry: bool,
    observe: impl Fn() -> Option<ContentHash>,
) -> Probe {
    const MAX_AGE: Duration = Duration::from_millis(500);
    let recent = previous.filter(|hint| now.duration_since(hint.observed) < MAX_AGE);
    let hint = if let Some(hint) = recent {
        hint
    } else if let Some(key) = observe() {
        Hint { key, observed: now }
    } else {
        return Probe::Proceed;
    };
    match try_acquire(leases, hint.key) {
        // A registry waiter should not become the next owner of the
        // same key after a futile run. A refresh can identify a different
        // environment variant, which still benefits from coalescing.
        Ok(Some(_)) if registry && previous.is_some_and(|old| old.key == hint.key) => {
            Probe::Proceed
        }
        // Recheck both the current index and the inputs before assigning
        // ownership. Changed inputs can proceed without coordinating.
        Ok(Some(_)) if recent.is_some() && observe() != Some(hint.key) => Probe::Proceed,
        Ok(Some(lease)) => Probe::Owner(lease),
        Ok(None) => Probe::Busy(hint),
        Err(err) => {
            tracing::debug!(?err, "skipping build cache lease");
            Probe::Proceed
        }
    }
}

fn is_supported(leases: &Path) -> bool {
    !cfg!(target_os = "solaris") && !flock::is_on_nfs_mount(leases.parent().unwrap())
}

fn try_acquire(leases: &Path, key: ContentHash) -> io::Result<Option<locking::StorageLock>> {
    locking::try_lock_exclusive(&prepare(leases, key)?)
}

/// A contending compiler can still run, but it cannot publish an independent
/// generation of incremental split DWARF under the same local request.
pub(super) fn try_unpacked(leases: &Path, request: ContentHash) -> Option<locking::StorageLock> {
    if !is_supported(leases) {
        tracing::debug!("local split DWARF leases unavailable on this filesystem");
        return None;
    }
    let mut key = KeyHasher::new(UNPACKED_LEASE_DOMAIN);
    key.hash_field("request", b"", request);
    match try_acquire(leases, key.finish_hash()) {
        Ok(turn) => turn,
        Err(error) => {
            tracing::debug!(%error, "could not acquire local split DWARF lease");
            None
        }
    }
}

/// Return the path of a lease after creating its directory.
fn prepare(leases: &Path, key: ContentHash) -> io::Result<PathBuf> {
    check_directory(leases.parent().unwrap())?;
    let path = key.partitioned_path_with_ext(leases, ".lock");
    for dir in [leases, path.parent().unwrap()] {
        match std::fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => check_directory(dir)?,
            Err(e) => return Err(e),
        }
    }
    Ok(path)
}

/// The right to run a build script while other builds wait for its result.
///
/// The worker waits, unlike for a compilation. Only the worker knows all inputs,
/// and the script would occupy it for as long. A script can take many minutes,
/// so a top-level worker waits without a timeout. Nested workers never
/// wait for a contended script. The lease ends with its owner process.
pub(crate) struct Turn {
    lock: locking::StorageLock,
    path: PathBuf,
}

impl Turn {
    /// Take a turn, calling `notify` before a blocking wait. Return
    /// `None` for a nested build if another build holds this turn.
    pub(super) fn acquire(
        leases: &Path,
        key: ContentHash,
        may_wait: bool,
        notify: impl FnOnce(),
    ) -> io::Result<Option<Self>> {
        if !is_supported(leases) {
            return Ok(None);
        }
        let path = prepare(leases, key)?;
        // Wait on the descriptor we actually found busy. If a producer
        // or GC retires it, retry lookup rather than joining a new round.
        let mut notify = Some(notify);
        let Some(lock) = locking::try_lock(&path, |file| {
            let Some(notify) = notify.take() else {
                return Ok(false);
            };
            match flock::try_lock_exclusive(file) {
                Ok(()) => return Ok(true),
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
                Err(std::fs::TryLockError::WouldBlock) => {}
            }
            if !may_wait {
                tracing::debug!("running recursive build script without waiting for a busy turn");
                return Ok(false);
            }
            // A holder may only be reading a previous forgo marker.
            // The caller still checks for a result before running.
            if file.metadata()?.len() != 0 {
                return Ok(false);
            }
            notify();
            flock::lock_exclusive(file)?;
            Ok(true)
        })?
        else {
            return Ok(None);
        };
        tracing::debug!("acquired a build script turn");
        if lock.file().metadata()?.len() != 0 {
            return Ok(None);
        }
        Ok(Some(Self { lock, path }))
    }

    /// Only permanent refusals should suppress future coordination. The
    /// turn key cannot include every file the script will read.
    pub(crate) fn forgo(self, transient: bool) -> io::Result<()> {
        if transient {
            // Retire this inode under the exclusive lock. Existing waiters
            // detect a stale descriptor. Later arrivals get a new turn.
            // Removal failure leaves ordinary serialization in place.
            if locking::is_current(self.lock.file(), &self.path)? {
                fs::remove_file(&self.path)?;
            }
            Ok(())
        } else {
            self.lock.file().write_all(b"The result was not shared.\n")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    #[test]
    fn any_remaining_workspace_variant_can_avoid_a_lease() {
        let cmd = ProcessBuilder::new("rustc");
        let mut variants: Vec<_> = (0..crate::shared_storage::store::MAX_CANDIDATES)
            .map(|i| {
                let digest = ContentHash::from(blake3::hash(&i.to_le_bytes()));
                Candidate {
                    request: Some(digest),
                    ..Candidate::unconditional(digest)
                }
            })
            .collect();
        let last = variants.last_mut().unwrap();
        let current = last.request.take().unwrap();
        let possible = |variants: &[Candidate]| {
            plausible_hit(variants, &cmd, |_| true, |request| request != current)
        };
        assert!(possible(&variants)); // one legacy candidate without evidence
        variants.last_mut().unwrap().request = Some(current);
        assert!(possible(&variants)); // last entry belongs to this workspace
        assert!(!plausible_hit(&variants, &cmd, |_| true, |_| true));
    }

    #[test]
    fn macro_lease_uses_only_exact_inputs_before_the_first_publication() {
        let names = BTreeSet::from(["DIR".to_owned()]);
        let lease = |dir: Option<&str>, root: &str| {
            let mut cmd = ProcessBuilder::new("rustc");
            cmd.env("CARGO_MANIFEST_DIR", root);
            if let Some(dir) = dir {
                cmd.env("DIR", dir);
            } else {
                cmd.env_remove("DIR");
            }
            let mut key = KeyHasher::new(RUSTC_LEASE_DOMAIN);
            hash_command_inputs(&mut key, &names, &cmd, |_, _| None);
            key.finish_hash()
        };
        let first = lease(Some("/a/x"), "/a");
        assert_ne!(first, lease(Some("/b/x"), "/b"));
        assert_ne!(first, lease(Some("/a/x/."), "/a"));
        assert_eq!(first, lease(Some("/a/x"), "/b"));
        assert_ne!(lease(None, "/a"), lease(Some(""), "/a"));
    }

    #[test]
    fn macro_lease_retains_spelling_of_an_approved_workspace_setting() {
        let names = BTreeSet::from(["DIR".to_owned()]);
        let lease = |root: &str, suffix: &str, approved: bool| {
            let mut cmd = ProcessBuilder::new("rustc");
            cmd.env("DIR", format!("{root}{suffix}"));
            let mut key = KeyHasher::new(RUSTC_LEASE_DOMAIN);
            hash_command_inputs(&mut key, &names, &cmd, |_, value| {
                approved.then_some(&value.as_encoded_bytes()[root.len()..])
            });
            key.finish_hash()
        };
        let first = lease("/one", "/", true);
        assert_eq!(first, lease("/second", "/", true));
        assert_ne!(first, lease("/second", "/.", true));
        assert_ne!(first, lease("/one", "/", false));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn incremental_cleanup_only_retains_regular_companions() {
        let output = tempfile::tempdir().unwrap();
        let root = output.path();
        fs::write(root.join(".trim-paths.json"), "stale").unwrap();
        fs::create_dir(root.join("dir.dwo")).unwrap();
        std::os::unix::fs::symlink(".trim-paths.json", root.join("link.dwo")).unwrap();
        assert!(!has_retained_debug_files(root));
        fs::write(root.join("unit.dwo"), "live").unwrap();
        assert!(has_retained_debug_files(root));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn exclusive_unpacked_writer() {
        let root = tempfile::tempdir().unwrap();
        if !flock::test_support::locking_supported(root.path()) {
            return;
        }
        let leases = root.path().join("leases");
        let key = ContentHash::of_bytes(b"one request");
        let owner = try_unpacked(&leases, key).unwrap();
        assert!(try_unpacked(&leases, key).is_none());
        assert!(try_unpacked(&leases, ContentHash::of_bytes(b"another request")).is_some());
        drop(owner);
        assert!(try_unpacked(&leases, key).is_some());
    }

    #[test]
    fn source_evidence_requires_a_complete_bounded_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "mod other;").unwrap();
        let module = root.join("src/other.rs");
        fs::write(&module, "pub const N: u8 = 1;").unwrap();
        let first = source_evidence(root, || None).unwrap();
        fs::write(&module, "pub const N: u8 = 2;").unwrap();
        assert_ne!(first, source_evidence(root, || None).unwrap());
        fs::write(&module, vec![0; 256 * 1024]).unwrap();
        assert!(source_evidence(root, || None).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_link_evidence_binds_spelling_and_contents() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let package = root.join("crates/lib");
        fs::create_dir_all(&package).unwrap();
        let links = super::super::SourceLinks::Workspace {
            root: root.to_owned(),
            build: root.join("build"),
            target: root.join("target"),
            outputs: BTreeMap::new(),
        };
        let observe = || source_evidence(&package, || Some(&links));
        fs::create_dir(package.join("inner")).unwrap();
        let link = package.join("inner/notice");
        let replace = |target: &str| {
            fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
        };
        fs::create_dir(root.join("templates")).unwrap();
        let file = root.join("templates/data");
        fs::write(&file, "one").unwrap();
        symlink("../../../templates/data", &link).unwrap();
        assert!(source_evidence(&package, || None).is_none());
        let first = observe().unwrap();
        fs::write(&file, "two").unwrap();
        let changed = observe().unwrap();
        assert_eq!(first.links, changed.links);
        assert_ne!(first.files, changed.files);
        // Both spellings resolve to the same file.
        replace("../../../templates/./data");
        let moved = observe().unwrap();
        assert_eq!(changed.files, moved.files);
        assert_ne!(changed.links, moved.links);

        symlink("templates/data", root.join("chain")).unwrap();
        symlink("templates", root.join("alias")).unwrap();
        for dir in ["target", "build", ".git", "cache"] {
            fs::create_dir(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("data"), "two").unwrap();
        }
        fs::write(root.join("cache/CACHEDIR.TAG"), "").unwrap();
        for target in [
            "../../../chain",
            "../../../alias/data",
            "../../../target/data",
            "../../../build/data",
            "../../../.git/data",
            "../../../cache/data",
            "../../../../templates/data",
            "../../../templates",
            "../../../templates/../templates/data",
            "../../../missing",
        ] {
            replace(target);
            assert!(observe().is_none(), "{target}");
        }
        fs::remove_file(&link).unwrap();
        symlink(&file, &link).unwrap();
        assert!(observe().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_links_share_the_source_budget() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let package = root.join("lib");
        fs::create_dir(&package).unwrap();
        let links = super::super::SourceLinks::Workspace {
            root: root.to_owned(),
            build: root.join("build"),
            target: root.join("target"),
            outputs: BTreeMap::new(),
        };
        let observe = || source_evidence(&package, || Some(&links));
        let payload = "../a";
        fs::write(root.join("a"), vec![0; 256 * 1024 - payload.len()]).unwrap();
        symlink(payload, package.join("notice")).unwrap();
        assert!(observe().is_some());
        fs::write(package.join("src"), "x").unwrap();
        assert!(observe().is_none());
        fs::remove_file(package.join("src")).unwrap();
        // Two links consume the same file and payload budget twice.
        symlink(payload, package.join("second")).unwrap();
        let half = 128 * 1024 - payload.len();
        fs::write(root.join("a"), vec![0; half + 1]).unwrap();
        assert!(observe().is_none());
        fs::write(root.join("a"), vec![0; half]).unwrap();
        assert!(observe().is_some());

        // Each link uses four entries for discovery and path components
        // plus three for reading and resolving it. Two files fill the budget.
        fs::write(root.join("a"), "x").unwrap();
        fs::write(package.join("one"), "1").unwrap();
        fs::write(package.join("two"), "2").unwrap();
        for i in 3..=18 {
            symlink(payload, package.join(i.to_string())).unwrap();
        }
        assert!(observe().is_some());
        fs::write(package.join("extra"), "3").unwrap();
        assert!(observe().is_none());
    }

    #[cfg(all(unix, not(target_os = "solaris")))]
    #[test]
    fn busy_polling_rechecks_inputs_before_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let leases = &dir.path().join("leases");
        let first = ContentHash::of_bytes(b"first");
        let second = ContentHash::of_bytes(b"second");
        let owner = try_acquire(leases, first).unwrap().unwrap();
        let now = Instant::now();
        let Probe::Busy(hint) = probe_key(leases, None, now, false, || Some(first)) else {
            panic!("expected contention");
        };
        assert!(matches!(
            probe_key(leases, Some(hint), now, false, || panic!(
                "unexpected rehash"
            )),
            Probe::Busy(_)
        ));
        let later = now + Duration::from_secs(1);
        assert!(matches!(
            probe_key(leases, Some(hint), later, true, || Some(second)),
            Probe::Owner(_)
        ));
        drop(owner);
        assert!(matches!(
            probe_key(leases, Some(hint), later, true, || Some(first)),
            Probe::Proceed
        ));
        assert!(matches!(
            probe_key(leases, Some(hint), now, false, || Some(second)),
            Probe::Proceed
        ));
        assert!(matches!(
            probe_key(leases, Some(hint), now, false, || Some(first)),
            Probe::Owner(_)
        ));
    }

    #[cfg(all(unix, not(target_os = "solaris")))]
    #[test]
    fn builds_take_turns_until_one_forgoes_its_turn() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let leases = &dir.path().join("leases");
        let key = ContentHash::of_bytes(b"script");
        let waiting = &AtomicUsize::new(0);
        let take = || {
            let notify = || {
                waiting.fetch_add(1, Ordering::SeqCst);
            };
            Turn::acquire(leases, key, true, notify).unwrap()
        };
        let first = take().unwrap();
        let nested = || Turn::acquire(leases, key, false, || panic!("nested wait")).unwrap();
        assert!(nested().is_none());
        std::thread::scope(|scope| {
            let others = [0, 1].map(|_| scope.spawn(take));
            while waiting.load(Ordering::SeqCst) != 2 {
                std::thread::yield_now();
            }
            assert!(others.iter().all(|other| !other.is_finished()));
            first.forgo(false).unwrap();
            for other in others {
                assert!(other.join().unwrap().is_none());
            }
        });
        assert!(take().is_none());
        assert_eq!(waiting.load(Ordering::SeqCst), 2);
        // Another build may still hold the lock while it reads the
        // marker. There is no result to wait for in this case either.
        let path = prepare(leases, key).unwrap();
        let _reader = locking::try_lock_exclusive(&path).unwrap().unwrap();
        let turn = Turn::acquire(leases, key, true, || panic!("waiting for a local result"));
        assert!(turn.unwrap().is_none());

        let other = ContentHash::of_bytes(b"other");
        let turn = || Turn::acquire(leases, other, true, || panic!("unexpected wait")).unwrap();
        // A shared result ends the turn without a trace.
        drop(turn().unwrap());
        assert!(turn().is_some());
    }

    #[cfg(all(unix, not(target_os = "solaris")))]
    #[test]
    fn failed_publication_does_not_queue_waiters_or_disable_future_turns() {
        let dir = tempfile::tempdir().unwrap();
        let leases = &dir.path().join("leases");
        let key = ContentHash::of_bytes(b"script");
        let take = || Turn::acquire(leases, key, true, || panic!("unexpected wait")).unwrap();
        let first = take().unwrap();
        let timeout = Duration::from_secs(30);
        let (progress, events) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            // Hold contenders just after detecting contention. Let a new
            // owner acquire the replacement before either resumes.
            let waiters = [0, 1].map(|_| {
                let (resume, paused) = std::sync::mpsc::channel();
                let progress = progress.clone();
                let worker = scope.spawn(move || {
                    let turn = Turn::acquire(leases, key, true, || {
                        progress.send(()).unwrap();
                        paused.recv_timeout(timeout).unwrap();
                    })
                    .unwrap();
                    progress.send(()).unwrap();
                    turn
                });
                (resume, worker)
            });
            for _ in &waiters {
                events.recv_timeout(timeout).unwrap();
            }
            first.forgo(true).unwrap();
            let next = take().unwrap();
            for (resume, _) in &waiters {
                resume.send(()).unwrap();
            }
            for _ in &waiters {
                events.recv_timeout(timeout).unwrap();
            }
            for (_, waiter) in waiters {
                assert!(waiter.join().unwrap().is_none());
            }
            assert!(
                Turn::acquire(leases, key, false, || panic!("nested wait"))
                    .unwrap()
                    .is_none()
            );
            drop(next);
        });
        // A success or cancellation keeps the lock current. A waiter can
        // still coordinate a different set of inputs after checking again.
        let owner = take().unwrap();
        assert!(
            Turn::acquire(leases, key, true, || drop(owner))
                .unwrap()
                .is_some()
        );
    }

    #[cfg(all(unix, not(target_os = "solaris")))]
    #[test]
    fn a_reclaimed_lease_uses_the_current_file() {
        let dir = tempfile::tempdir().unwrap();
        let leases = &dir.path().join("leases");
        let key = ContentHash::of_bytes(b"request");
        let path = key.partitioned_path_with_ext(leases, ".lock");
        let owner = try_acquire(leases, key).unwrap().unwrap();
        assert!(try_acquire(leases, key).unwrap().is_none());
        drop(owner);
        let old = File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let new = try_acquire(leases, key).unwrap().unwrap();
        assert!(!locking::is_current(&old, &path).unwrap());
        assert!(locking::is_current(new.file(), &path).unwrap());
        assert!(try_acquire(leases, key).unwrap().is_none());
    }
}
