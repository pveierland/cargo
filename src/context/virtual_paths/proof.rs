//! Local receipts for silent checks of a closed library graph.
//! A receipt is never imported, published, or inferred from existing products.
//! Ineligible commands take the usual Cargo path, including run/test/bench.
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal as _, Read as _, Seek as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use cargo_util::paths;

use super::{LibraryInputs, launch};
use crate::shared_storage::{locking, snapshot, user_root};
use crate::{CargoResult, GlobalContext};

#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    Package,
    Workspace { source_id: &'a str },
}

impl<'a> Scope<'a> {
    pub(super) fn from_args(args: &[OsString], source_id: &'a str) -> Option<Self> {
        if args == ["--lib", "--quiet", "--frozen"] {
            Some(Self::Package)
        } else if args == ["--workspace", "--lib", "--quiet", "--frozen"] {
            Some(Self::Workspace { source_id })
        } else {
            None
        }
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
    if !meta.is_file() || meta.len() > 1024 * 1024 {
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

fn isolated(source: &Path) -> Option<()> {
    let manifest = small(&source.join("Cargo.toml"))?;
    let manifest = std::str::from_utf8(&manifest)
        .ok()?
        .parse::<toml::Table>()
        .ok()?;
    let package = manifest.get("package")?.as_table()?;
    if manifest.len() != 2
        || !manifest.get("workspace")?.as_table()?.is_empty()
        || !package
            .keys()
            .all(|key| matches!(key.as_str(), "name" | "version" | "edition"))
        || !absent(&source.join("build.rs"))
        || LibraryInputs::frozen(source).is_none()
    {
        return None;
    }
    Some(())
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
        let domain = match scope {
            Scope::Package => {
                isolated(source)?;
                "cargo.virtual-check.v1"
            }
            Scope::Workspace { source_id } => {
                // Verify the restricted dependency closure against the
                // actual manifest, including when the graph came from a peer.
                let files = super::selection::workspace_files(source)?;
                snapshot::check_selected_files(gctx, source_id, &files).ok()?;
                "cargo.virtual-check.workspace.v1"
            }
        };
        if io::stdout().is_terminal()
            || io::stderr().is_terminal()
            || std::env::split_paths(gctx.get_env_os("PATH")?).any(|dir| !dir.is_absolute())
            || !absent(root)
            || !unconfigured(gctx.cargo_home().as_path_unlocked())
            || !source
                .ancestors()
                .all(|dir| unconfigured(&dir.join(".cargo")))
            || !target.is_absolute()
            || target.starts_with(source)
            || source.starts_with(target)
        {
            return None;
        }
        let mut h = blake3::Hasher::new_derive_key(domain);
        h.update(graph.as_bytes());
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
        let cargo = std::env::current_exe().ok()?;
        field(&mut h, cargo.as_os_str());
        if !immutable(&cargo) {
            let mut binary = blake3::Hasher::new();
            binary
                .update_reader(fs::File::open("/proc/self/exe").ok()?)
                .ok()?;
            h.update(binary.finalize().as_bytes());
        }
        let mut environment = std::env::vars_os().collect::<Vec<_>>();
        environment.sort();
        for (name, value) in environment {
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
            field(&mut h, &name);
            field(&mut h, &value);
        }
        // Bound retention to one replaceable, local record per output path.
        let record = user_root(gctx).join(snapshot::CHECKS).join(
            blake3::hash(target.as_os_str().as_encoded_bytes())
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

    fn receipt(&self) -> Option<String> {
        // Do not let a broad target turn a no-op into a multi-GiB scan.
        // Coordinate with Cargo's build writers. Plain checks do not request an artifact directory.
        if self.target.canonicalize().ok()? != self.target {
            return None;
        }
        let debug = self.target.join("debug");
        if !debug.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let mut locks = Vec::new();
        for name in [".cargo-build-lock", ".cargo-lock"] {
            let path = debug.join(name);
            if !path.symlink_metadata().ok()?.is_file() {
                return None;
            }
            locks.push(locking::try_lock_exclusive(&path).ok()??);
        }
        let mut left = 32_u64 << 20;
        let mut product = false;
        let mut stamp = blake3::Hasher::new();
        for (n, entry) in walkdir::WalkDir::new(self.target)
            .sort_by_file_name()
            .into_iter()
            .enumerate()
        {
            let entry = entry.ok()?;
            let meta = entry.metadata().ok()?;
            if n >= 1024 || !(meta.is_dir() || (meta.is_file() && meta.nlink() == 1)) {
                return None;
            }
            left = left.checked_sub(meta.len())?;
            if meta.is_file()
                && meta.len() > 0
                && entry.path().extension() == Some(OsStr::new("rmeta"))
            {
                product = true;
            }
            field(&mut stamp, entry.path().as_os_str());
            stamp.update(&meta.mtime().to_le_bytes());
            stamp.update(&meta.mtime_nsec().to_le_bytes());
        }
        if !product {
            return None;
        }
        let products = snapshot::describe(self.target, &[]).ok()?;
        Some(format!("v1 {} {} {}", self.key, stamp.finalize(), products))
    }

    pub(super) fn hit(&self) -> bool {
        let Some(prior) = small(&self.record) else {
            return false;
        };
        let hit = self
            .receipt()
            .is_some_and(|receipt| receipt.as_bytes() == prior);
        tracing::debug!(hit, "checked virtual command receipt");
        hit
    }

    pub(super) fn run(&self, cmd: &mut Command, source_id: &str) -> CargoResult<ExitStatus> {
        // Only certify a real cold compilation. An existing target may
        // itself have been populated using incomplete freshness evidence.
        if !absent(self.target) && !fs::read_dir(self.target).is_ok_and(|mut d| d.next().is_none())
        {
            return launch::supervise(cmd);
        }
        let (Ok(mut stdout), Ok(mut stderr)) = (tempfile::tempfile(), tempfile::tempfile()) else {
            return launch::supervise(cmd);
        };
        cmd.stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
        let status = launch::supervise(cmd)?;
        stdout.rewind()?;
        stderr.rewind()?;
        let out = io::copy(&mut stdout, &mut io::stdout())?;
        let err = io::copy(&mut stderr, &mut io::stderr())?;
        if status.success()
            && out == 0
            && err == 0
            && snapshot::describe(self.source, &[]).is_ok_and(|id| id == source_id)
            && Self::plan(
                self.gctx,
                self.graph,
                self.source,
                self.target,
                self.root,
                self.scope,
            )
            .is_some_and(|after| after.key == self.key)
            && let Some(receipt) = self.receipt()
            && let Some(dir) = self.record.parent()
            && fs::create_dir_all(dir).is_ok()
            && paths::write_atomic(&self.record, receipt).is_ok()
        {
            tracing::debug!("recorded virtual command receipt");
        }
        Ok(status)
    }
}
