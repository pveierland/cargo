//! Local receipts for quiet checks of a closed local graph.
//! A receipt is never imported, published, or inferred from existing products.
//! Ineligible commands take the usual Cargo path, including run/test/bench.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal as _, Read as _, Seek as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use cargo_util::paths;

use super::{
    launch,
    selection::{self, Dependencies},
};
use crate::shared_storage::{locking, snapshot, user_root};
use crate::{CargoResult, GlobalContext};

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    args: &'a [OsString],
    workspace: &'a Path,
    json: bool,
    private: Option<u64>,
    profile: &'static str,
    library_only: bool,
    binary: Option<&'a str>,
}

impl<'a> Scope<'a> {
    pub(super) fn from_args(
        args: &'a [OsString],
        private: Option<u64>,
        workspace: &'a Path,
    ) -> Option<Self> {
        // This is an allowlist, not a command normalizer. Cargo must still
        // accept the exact argument vector before we can remember it.
        let (mut quiet, mut json, mut library_only) = (false, false, false);
        let mut profile = "debug";
        let mut binary = None;
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match arg.to_str()? {
                "--lib" => library_only = true,
                // Only the quiet flag, --frozen, --bin and its literal name.
                "--bin" if args.len() == 4 && args.iter().any(|arg| arg == "--frozen") => {
                    let name = rest.next()?.to_str()?;
                    if !selection::simple_name(name) {
                        return None;
                    }
                    binary = Some(name);
                }
                "--quiet" | "-q" => quiet = true,
                "--offline" | "--frozen" => {}
                "--message-format=json" => json = true,
                "--message-format" if rest.next()? == "json" => json = true,
                "--release" | "-r" => profile = "release",
                "--all-features" | "--no-default-features" | "--workspace" => {}
                "-p" | "--package" | "--exclude" | "-F" | "--features" => {
                    let value = rest.next()?.to_str()?;
                    if value.is_empty()
                        || value.starts_with('-')
                        || !value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-.,/ ".contains(&b))
                    {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        quiet.then_some(Self {
            args,
            workspace,
            json,
            private,
            profile,
            library_only,
            binary,
        })
    }
}

pub(super) struct Check<'a> {
    scope: Scope<'a>,
    gctx: &'a GlobalContext,
    graph: &'a str,
    source: &'a Path,
    target: &'a Path,
    root: &'a Path,
    key: blake3::Hash,
    record: PathBuf,
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn small(path: &Path) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 || meta.len() > 1024 * 1024
    {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(meta.len() + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 == meta.len()).then_some(bytes)
}

// Include absent config probes. Decline even a well-formed config instead
// of trying to duplicate Cargo's include, alias or environment semantics.
fn unconfigured(dir: &Path) -> bool {
    absent(&dir.join("config.toml")) && absent(&dir.join("config"))
}

fn field(h: &mut blake3::Hasher, s: &OsStr) {
    let bytes = s.as_encoded_bytes();
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn immutable(path: &Path) -> bool {
    path.starts_with("/nix/store")
        && path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().readonly())
}

fn running_image(gctx: &GlobalContext) -> Option<blake3::Hash> {
    let file = fs::File::open("/proc/self/exe").ok()?;
    let before = file.metadata().ok()?;
    if !before.is_file() || before.len() == 0 {
        return None;
    }
    // Stay within the caller's slot when running under a jobserver.
    let workers = if before.len() < 4 * 1024 * 1024 || gctx.jobserver_from_env().is_some() {
        snapshot::Workers::serial()
    } else {
        snapshot::Workers::with_default(gctx, 4).unwrap_or_else(|_| snapshot::Workers::serial())
    };
    let digest = image_digest(&file, before.len(), workers)?;
    let after = file.metadata().ok()?;
    (before.len() == after.len()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec())
    .then_some(digest)
}

// Twelve fixed ranges divide evenly over two, three or four workers.
// The split and ordered digest are independent of the available CPUs.
fn image_digest(file: &fs::File, len: u64, workers: snapshot::Workers<'_>) -> Option<blake3::Hash> {
    use std::os::unix::fs::FileExt as _;

    const PARTS: usize = 12;
    let width = len / PARTS as u64;
    let mut parts = [None; PARTS];
    workers
        .run(
            "verify Cargo image",
            parts.iter_mut().enumerate(),
            |(index, slot), buffer: &mut Vec<u8>| {
                buffer.resize(64 * 1024, 0);
                let mut offset = index as u64 * width;
                let end = if index == PARTS - 1 {
                    len
                } else {
                    offset + width
                };
                let size = end - offset;
                let mut hasher = blake3::Hasher::new();
                while offset < end {
                    let n = (end - offset).min(buffer.len() as u64) as usize;
                    file.read_exact_at(&mut buffer[..n], offset)?;
                    hasher.update(&buffer[..n]);
                    offset += n as u64;
                }
                *slot = Some((size, hasher.finalize()));
                Ok(())
            },
        )
        .ok()?;
    if file.read_at(&mut [0], len).ok()? != 0 {
        return None;
    }
    let mut image = blake3::Hasher::new_derive_key("cargo.virtual-check.image.v1");
    image.update(&len.to_le_bytes());
    for part in parts {
        let (size, digest) = part?;
        image.update(&size.to_le_bytes());
        image.update(digest.as_bytes());
    }
    Some(image.finalize())
}

impl<'a> Check<'a> {
    #[allow(
        clippy::disallowed_methods,
        reason = "include non-UTF-8 child environment in the local digest"
    )]
    pub(super) fn plan(
        gctx: &'a GlobalContext,
        graph: &'a str,
        source: &'a Path,
        target: &'a Path,
        root: &'a Path,
        scope: Scope<'a>,
    ) -> Option<Self> {
        if io::stdout().is_terminal()
            || io::stderr().is_terminal()
            || std::env::split_paths(gctx.get_env_os("PATH")?).any(|dir| !dir.is_absolute())
            || !absent(root)
            || !unconfigured(gctx.cargo_home().as_path_unlocked())
            || !scope
                .workspace
                .ancestors()
                .all(|dir| unconfigured(&dir.join(".cargo")))
            || !target.is_absolute()
            || (scope.binary.is_some() && scope.workspace != source)
            || target.starts_with(source)
            || source.starts_with(target)
        {
            return None;
        }
        let mut h = blake3::Hasher::new_derive_key("cargo.virtual-check.v2");
        field(&mut h, graph.as_ref());
        field(
            &mut h,
            OsStr::new(if scope.private.is_some() {
                "private"
            } else {
                "cached"
            }),
        );
        h.update(&scope.private.unwrap_or_default().to_le_bytes());
        for arg in scope.args {
            field(&mut h, arg);
        }
        field(&mut h, OsStr::new(""));
        for path in [gctx.cwd(), source, target, root] {
            field(&mut h, path.as_os_str());
        }
        // Restrict tool selection to the standard host toolchain in the
        // immutable store. A proxy, wrapper or custom sysroot isn't covered.
        for tool in ["rustc", option_env!("CFG_BWRAP").unwrap_or("bwrap")] {
            let path = paths::resolve_executable(Path::new(tool))
                .ok()?
                .canonicalize()
                .ok()?;
            if !immutable(&path) {
                return None;
            }
            if tool == "rustc" {
                let mut magic = [0_u8; 4];
                fs::File::open(&path).ok()?.read_exact(&mut magic).ok()?;
                if &magic != b"\x7fELF"
                    || path.file_name()? != "rustc"
                    || !path.parent()?.parent()?.join("lib/rustlib").is_dir()
                {
                    return None;
                }
            }
            field(&mut h, path.as_os_str());
        }
        // Reject unsupported inputs before reading the running image.
        let mut environment = std::env::vars_os().collect::<Vec<_>>();
        for (name, _) in &environment {
            let key = name.to_str()?;
            if (key.starts_with("CARGO_")
                && !matches!(
                    key,
                    "CARGO_HOME" | "CARGO_TARGET_DIR" | "CARGO_INCREMENTAL" | "CARGO_LOG"
                ))
                || key.starts_with("RUSTC")
                || key.starts_with("LD_")
                || key.starts_with("__CARGO_VIRTUAL")
                || matches!(key, "RUSTFLAGS" | "RUSTUP_TOOLCHAIN" | "RUST_TARGET_PATH")
            {
                return None;
            }
        }
        let cargo = std::env::current_exe().ok()?;
        field(&mut h, cargo.as_os_str());
        if !immutable(&cargo) {
            h.update(running_image(gctx)?.as_bytes());
        }
        environment.sort();
        for (name, value) in environment {
            field(&mut h, &name);
            field(&mut h, &value);
        }
        // Bound retention to one replaceable, local record per output path.
        let record = user_root(gctx).join(snapshot::CHECKS).join(
            blake3::hash(target.join(scope.profile).as_os_str().as_encoded_bytes())
                .to_hex()
                .as_str(),
        );
        Some(Self {
            scope,
            gctx,
            graph,
            source,
            target,
            root,
            key: h.finalize(),
            record,
        })
    }

    // A sealed graph has already been verified by materialize_cached and
    // stays leased through replay. Check language and dependency closure
    // before issuing evidence, never infer eligibility from the graph ID.
    fn resolution(&self) -> Option<Dependencies> {
        let (files, mut dependencies) =
            selection::workspace(self.scope.workspace, self.scope.binary)?;
        // Without --lib, check also selects any auto-discovered binaries.
        if !self.scope.library_only && self.scope.binary.is_none() {
            for manifest in files.keys().filter(|p| p.ends_with("Cargo.toml")) {
                let dir = self.scope.workspace.join(manifest.parent()?);
                if !absent(&dir.join("src/main.rs")) || !absent(&dir.join("src/bin")) {
                    return None;
                }
            }
        }
        // A literal -p or the root binary selects its transitive closure.
        // Keep the overestimate for implicit/default members and --exclude.
        let args = self.scope.args;
        if !args.iter().any(|a| a == "--workspace") {
            let mut pending: Vec<_> = args
                .windows(2)
                .filter(|w| w[0] == "-p" || w[0] == "--package")
                .map(|w| w[1].to_str())
                .collect::<Option<_>>()?;
            pending.extend(self.scope.binary);
            if !pending.is_empty() {
                let mut reachable = BTreeSet::new();
                while let Some(name) = pending.pop() {
                    if reachable.insert(name.to_owned()) {
                        pending.extend(dependencies.get(name)?.iter().map(String::as_str));
                    }
                }
                if self.scope.binary.is_some()
                    && (reachable.len() < 2 || reachable.len() != dependencies.len())
                {
                    return None;
                }
                dependencies.retain(|name, _| reachable.contains(name));
            }
        }
        Some(dependencies)
    }

    fn products(&self, selected: Option<&Receipt>) -> Option<Products> {
        let profile = self.target.join(self.scope.profile);
        if profile.canonicalize().ok()? != profile {
            return None;
        }
        let mut locks = Vec::new();
        for name in [".cargo-build-lock", ".cargo-lock"] {
            let path = profile.join(name);
            if !path.symlink_metadata().ok()?.is_file() {
                return None;
            }
            locks.push(locking::try_lock_exclusive(&path).ok()??);
        }
        Products::observe(&profile, selected, self.scope.binary)
    }

    fn index(&self) -> Option<Index> {
        let bytes = small(&self.record)?;
        let (digest, payload) = bytes.split_at_checked(32)?;
        if blake3::hash(payload).as_bytes() != digest {
            return None;
        }
        let prior: Index = serde_json::from_slice(payload).ok()?;
        (prior.version == 2 && prior.commands.len() <= 8).then_some(prior)
    }

    // Supervisors for the same profile must observe consecutive transitions.
    // Keep this separate from Cargo's own locks, which the child acquires.
    fn lock(&self) -> Option<locking::StorageLock> {
        let dir = self.record.parent()?;
        fs::create_dir_all(dir).ok()?;
        if !dir.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        locking::lock(
            &self.record.with_extension("lock"),
            crate::util::flock::lock_exclusive,
        )
        .ok()
    }

    fn hit(&self) -> CargoResult<bool> {
        let Some(index) = self.index() else {
            return Ok(false);
        };
        let receipt = index.commands.iter().find(|r| r.matches(self.key));
        if let Some(receipt) = receipt
            && !receipt.units.is_empty()
            && self
                .products(Some(receipt))
                .is_some_and(|p| p.units == receipt.units)
        {
            tracing::debug!(
                hit = true,
                units = receipt.units.len(),
                "checked virtual command receipt"
            );
            io::stdout().write_all(receipt.messages.as_bytes())?;
            io::stderr().write_all(receipt.diagnostics.as_bytes())?;
            return Ok(true);
        }
        tracing::debug!(hit = false, "checked virtual command receipt");
        Ok(false)
    }

    // Retain Cargo's exact serialization and paths. The trailing fresh
    // field is the one deliberate change relative to the cold transcript.
    // Reject any new or execution-specific message kind.
    fn messages(&self, stdout: &mut fs::File, units: &BTreeMap<PathBuf, String>) -> Option<String> {
        if !self.scope.json {
            return Some(String::new());
        }
        let build = self.target.join(self.scope.profile).join("build");
        let mut text = String::new();
        stdout.rewind().ok()?;
        stdout.read_to_string(&mut text).ok()?;
        let mut replay = String::new();
        let mut artifact = false;
        let mut finished = false;
        for line in text.lines() {
            if finished {
                return None;
            }
            let msg: serde_json::Value = serde_json::from_str(line).ok()?;
            let reason = msg.get("reason")?.as_str()?;
            if reason == "build-finished" {
                finished = msg.get("success")?.as_bool()?;
                if !finished {
                    return None;
                }
                replay.push_str(line);
            } else {
                for name in [
                    msg["manifest_path"].as_str()?,
                    msg["target"]["src_path"].as_str()?,
                ] {
                    if !Path::new(name).starts_with(self.scope.workspace) {
                        return None;
                    }
                }
                match reason {
                    "compiler-message" => replay.push_str(line),
                    "compiler-artifact" => {
                        let files = msg["filenames"].as_array()?;
                        if files.is_empty() || !msg.get("executable")?.is_null() {
                            return None;
                        }
                        for file in files {
                            let path = Path::new(file.as_str()?);
                            let dir = path.strip_prefix(&build).ok()?.parent()?;
                            if !dir.ends_with("out")
                                || !units.contains_key(dir.parent()?)
                                || !path.is_file()
                            {
                                return None;
                            }
                        }
                        artifact = true;
                        if msg.get("fresh")?.as_bool()? {
                            replay.push_str(line);
                        } else {
                            replay.push_str(line.strip_suffix(r#""fresh":false}"#)?);
                            replay.push_str(r#""fresh":true}"#);
                        }
                    }
                    _ => return None,
                }
            }
            replay.push('\n');
        }
        (finished && artifact).then_some(replay)
    }

    fn receipt(
        &self,
        mut products: Products,
        dependencies: Dependencies,
        diagnostics: String,
        stdout: &mut fs::File,
    ) -> Option<Receipt> {
        if self.scope.binary.is_some() {
            // Exactly one unit per package. An unrelated library or a
            // second unit for the root cannot stand in for a dependency.
            if !products
                .units
                .keys()
                .map(|unit| unit.parent().and_then(Path::to_str))
                .eq(dependencies.keys().map(|name| Some(name.as_str())))
            {
                return None;
            }
        }
        products.units.retain(|unit, _| {
            unit.parent()
                .and_then(Path::to_str)
                .is_some_and(|name| dependencies.contains_key(name))
        });
        if !products.product || products.units.is_empty() {
            return None;
        }
        let mut receipt = Receipt {
            binding: String::new(),
            dependencies,
            messages: self.messages(stdout, &products.units)?,
            units: products.units,
            diagnostics,
        };
        receipt.binding = receipt.binding(self.key)?;
        Some(receipt)
    }

    fn save(&self, mut index: Index, receipt: Option<Receipt>) -> Option<bool> {
        let recorded = receipt.is_some_and(|receipt| index.insert(receipt));
        let payload = loop {
            let payload = serde_json::to_vec(&index).ok()?;
            if payload.len() + 32 <= 1024 * 1024 {
                break payload;
            }
            index.commands.pop()?;
        };
        let mut bytes = blake3::hash(&payload).as_bytes().to_vec();
        bytes.extend_from_slice(&payload);
        // Diagnostics can contain source excerpts. Keep mode 0600 on
        // replacement and never follow a symlink at the receipt path.
        let dir = self.record.parent()?;
        fs::create_dir_all(dir).ok()?;
        if !dir.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir).ok()?;
        tmp.write_all(&bytes).ok()?;
        tmp.persist(&self.record).ok()?;
        Some(recorded)
    }

    pub(super) fn run(&self, cmd: &mut Command, source_id: &str) -> CargoResult<ExitStatus> {
        let Some(guard) = self.lock() else {
            return launch::supervise(cmd);
        };
        if self.hit()? {
            return Ok(ExitStatus::from_raw(0));
        }
        // A changed command or source must go through Cargo, which can
        // retain individual fresh units. Only extend a generation whose
        // entire previous profile still matches local evidence.
        let Some(dependencies) = self.resolution() else {
            // Arbitrary builds may invoke Cargo recursively.
            drop(guard);
            return launch::supervise(cmd);
        };
        let profile = self.target.join(self.scope.profile);
        let mut index =
            if absent(&profile) || fs::read_dir(&profile).is_ok_and(|mut d| d.next().is_none()) {
                Index {
                    version: 2,
                    generation: blake3::hash(&[]).to_hex().to_string(),
                    commands: Vec::new(),
                }
            } else if self.scope.binary.is_none()
                && let Some(prior) = self.index()
            {
                // Only library checks may extend a generation. Binary
                // evidence starts with the locked empty-profile digest.
                prior
            } else {
                return launch::supervise(cmd);
            };
        let Ok(channel) = tempfile::Builder::new()
            .prefix("cargo-check-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
        else {
            return launch::supervise(cmd);
        };
        let (Ok(mut stdout), Ok(mut stderr)) = (tempfile::tempfile(), tempfile::tempfile()) else {
            return launch::supervise(cmd);
        };
        cmd.env(CHANNEL, channel.path())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        let status = launch::supervise(cmd)?;
        stdout.rewind()?;
        stderr.rewind()?;
        let out = io::copy(&mut stdout, &mut io::stdout())?;
        let err = io::copy(&mut stderr, &mut io::stderr())?;
        // Require evidence on both sides of Cargo's *actual* build lock.
        // Acquiring our own lock only after the child exits cannot establish
        // which build produced the files we now see.
        if let Some(bytes) = small(&channel.path().join("generation"))
            && let Ok(transition) = serde_json::from_slice::<Transition>(&bytes)
            && transition.before == index.generation
            && snapshot::describe(self.source, &[]).is_ok_and(|id| id == source_id)
            && Self::plan(
                self.gctx,
                self.graph,
                self.source,
                self.target,
                self.root,
                self.scope,
            )
            .is_some_and(|current| current.key == self.key)
            && let Some(products) = self.products(None)
            && products.generation == transition.after
        {
            index.generation = transition.after;
            index.commands.retain(|r| !r.matches(self.key));
            let mut diagnostics = String::new();
            let receipt = if status.success()
                && (out == 0 || (self.scope.json && out <= 512 * 1024))
                && err <= 256 * 1024
                && stderr.rewind().is_ok()
                && stderr.read_to_string(&mut diagnostics).is_ok()
                && (diagnostics.is_empty() || diagnostics.starts_with("warning: "))
            {
                self.receipt(products, dependencies, diagnostics, &mut stdout)
            } else {
                // Compilation errors and uncached output can change state.
                // Preserve continuity, never certify those invocations.
                None
            };
            if self.save(index, receipt) == Some(true) {
                tracing::debug!("recorded virtual command receipt");
            }
        }
        Ok(status)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u8,
    generation: String,
    commands: Vec<Receipt>,
}

impl Index {
    fn insert(&mut self, receipt: Receipt) -> bool {
        // JSON escaping can expand a bounded diagnostic beyond the entire
        // budget. Don't evict any earlier records for an entry we can't save.
        let previous = std::mem::replace(&mut self.commands, vec![receipt]);
        if !serde_json::to_vec(self).is_ok_and(|payload| payload.len() + 32 <= 1024 * 1024) {
            self.commands = previous;
            return false;
        }
        self.commands.extend(previous.into_iter().take(7));
        true
    }
}

struct Products {
    product: bool,
    generation: String,
    units: BTreeMap<PathBuf, String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    binding: String,
    dependencies: Dependencies,
    units: BTreeMap<PathBuf, String>,
    diagnostics: String,
    messages: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Transition {
    before: String,
    after: String,
}

const CHANNEL: &str = "__CARGO_VIRTUAL_CHECK_GENERATION";

impl GlobalContext {
    /// Called exclusively inside BuildRunner's exclusive layout guard.
    /// The supervising process supplies a fresh private directory outside
    /// the target. Neither streams nor child-supplied paths enter the key.
    pub(crate) fn check_generation(&self, build: &Path) -> Option<impl FnOnce() + use<>> {
        use std::os::unix::fs::OpenOptionsExt as _;
        self.virtual_paths.as_ref()?;
        let dir = Path::new(self.get_env_os(CHANNEL)?);
        if !dir.is_absolute()
            || !dir.file_name()?.to_str()?.starts_with("cargo-check-")
            || dir.symlink_metadata().ok()?.mode() & 0o777 != 0o700
            || dir.canonicalize().ok()? != dir
        {
            return None;
        }
        let mut evidence = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join("generation"))
            .ok()?;
        let profile = build.parent()?.to_owned();
        let before = Products::observe(&profile, None, None)?.generation;
        Some(move || {
            if let Some(after) = Products::observe(&profile, None, None) {
                let _ = serde_json::to_writer(
                    &mut evidence,
                    &Transition {
                        before,
                        after: after.generation,
                    },
                );
            }
        })
    }
}

impl Products {
    // Hash paths relative to the profile so the child in the namespace and
    // parent on the host can compare the same locked files.
    fn observe(profile: &Path, selected: Option<&Receipt>, binary: Option<&str>) -> Option<Self> {
        let build = profile.join("build");
        let root = if selected.is_some() {
            build.as_path()
        } else {
            profile
        };
        if !root.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let mut links = BTreeMap::new();
        let mut left = 128_u64 << 20;
        let mut product = false;
        let mut stamp = blake3::Hasher::new();
        let mut units = BTreeMap::<PathBuf, blake3::Hasher>::new();
        let mut fingerprints = BTreeSet::new();
        let mut metadata = BTreeSet::new();
        for (n, entry) in walkdir::WalkDir::new(root)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                selected.is_none_or(|receipt| match e.depth() {
                    1 => e
                        .file_name()
                        .to_str()
                        .is_some_and(|name| receipt.dependencies.contains_key(name)),
                    2 => e
                        .path()
                        .strip_prefix(root)
                        .is_ok_and(|unit| receipt.units.contains_key(unit)),
                    _ => true,
                })
            })
            .enumerate()
        {
            let entry = entry.ok()?;
            if entry.depth() == 0
                || (selected.is_none()
                    && entry.depth() == 1
                    && matches!(
                        entry.file_name().to_str(),
                        Some(".cargo-build-lock" | ".cargo-lock")
                    ))
            {
                continue;
            }
            let meta = entry.metadata().ok()?;
            if n >= 8192 || !(meta.is_dir() || meta.is_file()) {
                return None;
            }
            let path = entry.path();
            let mut member = blake3::Hasher::new();
            field(&mut member, path.strip_prefix(profile).ok()?.as_os_str());
            member.update(&meta.mode().to_le_bytes());
            member.update(&meta.mtime().to_le_bytes());
            member.update(&meta.mtime_nsec().to_le_bytes());
            member.update(&meta.len().to_le_bytes());
            if meta.is_file() {
                if meta.nlink() > 1 {
                    let remaining = links
                        .entry((meta.dev(), meta.ino()))
                        .or_insert(meta.nlink());
                    *remaining = remaining.checked_sub(1)?;
                }
                left = left.checked_sub(meta.len())?;
                let mut reader = fs::File::open(path).ok()?.take(meta.len() + 1);
                member.update_reader(&mut reader).ok()?;
                if reader.limit() != 1 {
                    return None;
                }
            }
            let digest = member.finalize();
            stamp.update(digest.as_bytes());
            if let Ok(relative) = path.strip_prefix(&build)
                && relative.components().count() >= 2
            {
                let unit = relative.components().take(2).collect::<PathBuf>();
                if let Some(bin) = binary
                    && meta.is_file()
                {
                    let package = unit.parent()?.to_str()?;
                    let file = relative.strip_prefix(&unit).ok()?;
                    let kind = if package == bin { "bin" } else { "lib" };
                    if file.parent()? == Path::new("fingerprint")
                        && file.file_name()?.to_str()? == format!("{kind}-{package}")
                        && meta.len() > 0
                    {
                        fingerprints.insert(unit.clone());
                    }
                    // rustc may emit an empty metadata file for a binary.
                    // Every library must still have its own positive product.
                    if file.parent()? == Path::new("out")
                        && file.extension() == Some(OsStr::new("rmeta"))
                        && ((package != bin && meta.len() == 0) || !metadata.insert(unit.clone()))
                    {
                        return None;
                    }
                }
                units.entry(unit).or_default().update(digest.as_bytes());
                product |= meta.is_file()
                    && meta.len() > 0
                    && path.extension() == Some(OsStr::new("rmeta"))
                    && path.parent()?.ends_with("out");
            }
        }
        if binary.is_some() && (fingerprints.len() != units.len() || metadata.len() != units.len())
        {
            return None;
        }
        // Incremental rustc hard-links out/*.rmeta to metadata.rmeta.
        // On a hit account for those aliases by inode, without reading
        // incremental payloads. Never accept an unaccounted external link.
        if selected.is_some() && links.values().any(|n| *n != 0) {
            let incremental = profile.join("incremental");
            if !incremental.symlink_metadata().ok()?.is_dir() {
                return None;
            }
            for (n, entry) in walkdir::WalkDir::new(incremental).into_iter().enumerate() {
                if n >= 8192 {
                    return None;
                }
                let entry = entry.ok()?;
                if entry.file_type().is_file() {
                    let meta = entry.metadata().ok()?;
                    if let Some(remaining) = links.get_mut(&(meta.dev(), meta.ino())) {
                        *remaining = remaining.checked_sub(1)?;
                    }
                }
            }
        }
        if links.values().any(|n| *n != 0) {
            return None;
        }
        (product || selected.is_none()).then(|| Products {
            product,
            generation: stamp.finalize().to_hex().to_string(),
            units: units
                .into_iter()
                .map(|(unit, h)| (unit, h.finalize().to_hex().to_string()))
                .collect(),
        })
    }
}

impl Receipt {
    // Bind the graph, unit observations and both streams to this exact
    // invocation. The outer checksum alone cannot prevent swapping a
    // diagnostic stream or a smaller dependency set between valid entries.
    // Like the rest of Cargo home, the local writer must still be trusted.
    fn binding(&self, key: blake3::Hash) -> Option<String> {
        let payload = serde_json::to_vec(&(
            key.as_bytes(),
            &self.dependencies,
            &self.units,
            &self.diagnostics,
            &self.messages,
        ))
        .ok()?;
        Some(blake3::hash(&payload).to_hex().to_string())
    }

    fn matches(&self, key: blake3::Hash) -> bool {
        self.binding(key).is_some_and(|id| id == self.binding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_observation_detects_replacement_and_external_hard_links() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("debug");
        let out = profile.join("build/base/123/out");
        let session = profile.join("incremental/base/session");
        fs::create_dir_all(&out).unwrap();
        fs::create_dir_all(&session).unwrap();
        let product = out.join("libbase.rmeta");
        fs::write(&product, "one").unwrap();
        fs::hard_link(&product, session.join("metadata.rmeta")).unwrap();
        let child = Products::observe(&profile, None, None).unwrap();
        let receipt = Receipt {
            binding: String::new(),
            dependencies: Dependencies::from([("base".into(), BTreeSet::new())]),
            units: child.units,
            diagnostics: String::new(),
            messages: String::new(),
        };
        assert_eq!(
            Products::observe(&profile, Some(&receipt), None)
                .unwrap()
                .units,
            receipt.units
        );
        let external = tmp.path().join("alias");
        fs::hard_link(&product, &external).unwrap();
        assert!(Products::observe(&profile, None, None).is_none());
        assert!(Products::observe(&profile, Some(&receipt), None).is_none());
        fs::remove_file(external).unwrap();

        // A different writer can finish between the compile attempt and
        // parent observation, even with the same layout and timestamps.
        let stamp = product.metadata().unwrap().modified().unwrap();
        fs::write(&product, "two").unwrap();
        fs::File::open(product)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let parent = Products::observe(&profile, None, None).unwrap();
        assert_ne!(parent.generation, child.generation);
        assert_ne!(parent.units, receipt.units);
    }

    #[test]
    fn image_digest_covers_ordered_ranges_independently_of_workers() {
        let width = 64 * 1024 + 1;
        let bytes: Vec<u8> = (0..12 * width + 11).map(|i| (i % 251) as u8).collect();
        let len = bytes.len() as u64;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        // Independent whole-slice reference, including a partial final read
        // in every range and a remainder in the last.
        let mut expected = blake3::Hasher::new_derive_key("cargo.virtual-check.image.v1");
        expected.update(&len.to_le_bytes());
        for i in 0..12 {
            let end = if i == 11 {
                bytes.len()
            } else {
                (i + 1) * width
            };
            let part = &bytes[i * width..end];
            expected.update(&(part.len() as u64).to_le_bytes());
            expected.update(blake3::hash(part).as_bytes());
        }
        let expected = expected.finalize();
        for workers in 1..=4 {
            assert_eq!(
                image_digest(&file, len, snapshot::Workers::for_test(workers)),
                Some(expected)
            );
            assert_eq!(file.stream_position().unwrap(), len);
        }
        file.rewind().unwrap();
        file.write_all(&[bytes[0] ^ 1]).unwrap();
        assert_ne!(
            image_digest(&file, len, snapshot::Workers::for_test(2)).unwrap(),
            expected
        );
    }

    #[test]
    fn image_digest_requires_exact_length_and_readable_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        let mut writer = fs::File::create(&path).unwrap();
        writer.write_all(&[42; 100]).unwrap();
        assert!(image_digest(&writer, 100, snapshot::Workers::for_test(2)).is_none());
        let file = fs::File::open(&path).unwrap();
        assert!(image_digest(&file, 99, snapshot::Workers::for_test(2)).is_none());
        assert!(image_digest(&file, 101, snapshot::Workers::for_test(2)).is_none());
        assert!(image_digest(&file, 100, snapshot::Workers::for_test(2)).is_some());
    }

    #[test]
    fn oversized_escaped_messages_do_not_evict_receipts() {
        let entry = |messages: String| Receipt {
            binding: String::new(),
            dependencies: Dependencies::new(),
            units: BTreeMap::new(),
            diagnostics: String::new(),
            messages,
        };
        let mut index = Index {
            version: 2,
            generation: String::new(),
            commands: vec![entry("keep".into())],
        };
        assert!(!index.insert(entry("\\".repeat(512 * 1024))));
        assert_eq!(index.commands.len(), 1);
        assert_eq!(index.commands[0].messages, "keep");
    }

    #[test]
    fn proof_binds_both_streams_dependencies_and_products() {
        let key = blake3::hash(b"check app");
        let mut receipt = Receipt {
            binding: String::new(),
            dependencies: Dependencies::from([("app".into(), BTreeSet::from(["base".into()]))]),
            units: BTreeMap::from([(PathBuf::from("base/123"), "product".into())]),
            diagnostics: "warning: unused".into(),
            messages: "artifact".into(),
        };
        receipt.binding = receipt.binding(key).unwrap();
        assert!(receipt.matches(key));
        assert!(!receipt.matches(blake3::hash(b"check base")));
        for name in ["dependencies", "units", "diagnostics", "messages"] {
            let mut forged = serde_json::to_value(&receipt).unwrap();
            forged[name] = if forged[name].is_object() {
                serde_json::json!({})
            } else {
                serde_json::json!("changed")
            };
            let forged: Receipt = serde_json::from_value(forged).unwrap();
            assert!(!forged.matches(key), "{name}");
        }
    }

    #[test]
    fn binary_sources_require_a_single_root_target_and_direct_library_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("base/src")).unwrap();
        let manifest = "[workspace]\nmembers=['base']\n[package]\nname='app'\n[dependencies]\nbase={path='base'}";
        fs::write(root.join("Cargo.lock"), "").unwrap();
        fs::write(root.join("Cargo.toml"), manifest).unwrap();
        fs::write(root.join("src/main.rs"), "mod sub; fn main(){}").unwrap();
        fs::write(root.join("src/sub.rs"), "").unwrap();
        fs::write(root.join("base/Cargo.toml"), "[package]\nname='base'").unwrap();
        fs::write(root.join("base/src/lib.rs"), "").unwrap();
        let inspect = || selection::workspace(&root, Some("app"));
        let (files, _) = inspect().unwrap();
        assert!(files.contains_key(Path::new("src/sub.rs")));
        assert!(selection::workspace(&root, None).is_none());
        assert!(selection::workspace(&root, Some("other")).is_none());
        for path in ["src/lib.rs", "base/src/main.rs", "src/bin", "build.rs"] {
            let path = root.join(path);
            fs::write(&path, "").unwrap();
            assert!(inspect().is_none(), "{}", path.display());
            fs::remove_file(path).unwrap();
        }
        fs::write(
            root.join("Cargo.toml"),
            manifest.replace("path='base'", "path='./base'"),
        )
        .unwrap();
        assert!(inspect().is_none());
        fs::write(root.join("Cargo.toml"), manifest).unwrap();
        fs::remove_file(root.join("src/sub.rs")).unwrap();
        assert!(inspect().is_none());
    }

    #[test]
    fn binary_receipt_needs_one_unit_for_each_reachable_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let args = ["-q", "--frozen", "--bin", "app"].map(OsString::from);
        let check = Check {
            scope: Scope::from_args(&args, None, &root).unwrap(),
            gctx: &GlobalContext::new(
                cargo_util_terminal::Shell::new(),
                root.clone(),
                root.join("home"),
            ),
            graph: "graph",
            source: &root,
            target: &root.join("target"),
            root: Path::new("/cargo/source"),
            key: blake3::hash(b"check app"),
            record: root.join("receipt"),
        };
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("Cargo.lock"), "").unwrap();
        let manifest = root.join("Cargo.toml");
        let app = "[package]\nname='app'\n[workspace]";
        fs::write(&manifest, app).unwrap();
        assert!(check.resolution().is_none());

        for package in ["base", "other"] {
            let dir = root.join(package);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname='{package}'"),
            )
            .unwrap();
        }
        let deps = "[dependencies]\nbase={path='base'}";
        fs::write(
            &manifest,
            format!("{app}\nmembers=['base','other']\n{deps}"),
        )
        .unwrap();
        assert!(check.resolution().is_none());
        fs::write(&manifest, format!("{app}\nmembers=['base']\n{deps}")).unwrap();
        let dependencies = check.resolution().unwrap();
        let accepts = |units: &[&str]| {
            let products = Products {
                product: true,
                generation: String::new(),
                units: units
                    .iter()
                    .map(|&unit| (PathBuf::from(unit), "digest".into()))
                    .collect(),
            };
            check
                .receipt(
                    products,
                    dependencies.clone(),
                    String::new(),
                    &mut tempfile::tempfile().unwrap(),
                )
                .is_some()
        };
        assert!(accepts(&["app/1", "base/2"]));
        assert!(!accepts(&["base/2"]));
        assert!(!accepts(&["app/1"]));
        assert!(!accepts(&["app/1", "base/2", "other/3"]));
        assert!(!accepts(&["app/1", "base/2", "base/3"]));
        assert!(!accepts(&["app/1", "app/2"]));
    }

    #[test]
    fn binary_metadata_may_be_empty_only_with_verified_library_products() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path();
        for (name, marker, data) in [("app", "bin-app", ""), ("base", "lib-base", "data")] {
            let unit = profile.join("build").join(name).join("123");
            fs::create_dir_all(unit.join("out")).unwrap();
            fs::create_dir_all(unit.join("fingerprint")).unwrap();
            fs::write(unit.join("out/lib.rmeta"), data).unwrap();
            fs::write(unit.join("fingerprint").join(marker), "hash").unwrap();
        }
        let observe = || Products::observe(profile, None, Some("app"));
        assert!(observe().unwrap().product);
        let lib = profile.join("build/base/123/out/lib.rmeta");
        fs::write(&lib, "").unwrap();
        assert!(observe().is_none());
        fs::write(lib, "data").unwrap();
        let marker = profile.join("build/app/123/fingerprint/bin-app");
        fs::rename(&marker, marker.with_file_name("lib-app")).unwrap();
        assert!(observe().is_none());
    }

    #[test]
    fn quiet_check_does_not_accept_arbitrary_cargo_options() {
        let args = ["-q", "--frozen", "--bin", "app"].map(OsString::from);
        assert_eq!(
            Scope::from_args(&args, None, Path::new("/src"))
                .unwrap()
                .binary,
            Some("app")
        );
        for flags in [
            "-q --bin app",
            "-q --frozen --bin *",
            "-q --frozen --bin ../app",
            "-q --frozen --bin app --lib",
            "-q --frozen --bin app --release",
            "-q --frozen --bin app --bin other",
            "-p app --lib",
            "-q --bins",
            "-q --all-targets",
            "-q --message-format json-render-diagnostics",
            "-q -F --config",
            "-q --config build.target=custom",
            "-q --target-dir elsewhere",
            "-q --package *",
        ] {
            let args = flags
                .split_whitespace()
                .map(OsString::from)
                .collect::<Vec<_>>();
            assert!(Scope::from_args(&args, None, Path::new("/src")).is_none());
        }
    }
}
