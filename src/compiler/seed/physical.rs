//! Keep rustc's remap arguments stable across physical worktrees. Only the
//! compiler sees the additional mount, and every invocation binds its own
//! build directory there. The checkout and current directory never move.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cargo_util::ProcessBuilder;
use cargo_util_schemas::manifest::TomlTrimPaths;

use super::{BuildRunner, CargoResult, Seed, Unit, directory};
use crate::shared_storage::tier;

pub(in crate::compiler) struct Physical {
    pub(super) budget: u64,
    tool: PathBuf,
    build: PathBuf,
    alias: PathBuf,
}

impl Physical {
    pub(in crate::compiler) fn new(runner: &BuildRunner<'_, '_>) -> CargoResult<Option<Arc<Self>>> {
        let bcx = runner.bcx;
        if !cfg!(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_env = "gnu"
        )) || runner
            .unit_cache
            .as_ref()
            .is_none_or(|cache| cache.verifying())
            || bcx.gctx.virtual_paths.is_some()
            || bcx.build_config.export_dir.is_some()
            || bcx.build_config.force_rebuild
            || bcx.build_config.primary_unit_rustc.is_some()
            || bcx.rustc().wrapper.is_some()
            || bcx.rustc().workspace_wrapper.is_some()
            || !crate::workspace::features::is_nightly_toolchain(&bcx.rustc().version)
            || (bcx.rustc().version.major, bcx.rustc().version.minor) < (1, 102)
        {
            return Ok(None);
        }
        let Some(budget) = tier::seed_budget(bcx.gctx)? else {
            return Ok(None);
        };
        let root = bcx.ws.root();
        if root.canonicalize().as_deref().ok() != Some(root) || root.to_str().is_none() {
            tracing::debug!(
                ?root,
                "private incremental sessions require a canonical UTF-8 workspace root"
            );
            return Ok(None);
        }
        if bcx.gctx.get_env_os("OUT_DIR").is_some()
            || bcx.gctx.env_config()?.contains_key("OUT_DIR")
            || bcx.gctx.env_config()?.contains_key("PWD")
        {
            tracing::debug!(
                ?root,
                "private incremental sessions disabled by OUT_DIR or PWD override"
            );
            return Ok(None);
        }
        if bcx.gctx.cli_unstable().root_dir.is_some()
            || bcx
                .gctx
                .get_env(crate::compiler::trim_paths::WS_REMAP_ENV)
                .is_ok_and(|s| !s.is_empty())
        {
            tracing::debug!(
                ?root,
                "private incremental sessions disabled by -Zroot-dir or a workspace remap override"
            );
            return Ok(None);
        }
        if !bcx.unit_graph.keys().any(|unit| eligible(runner, unit)) {
            return Ok(None);
        }
        let Some(tool) = tool() else {
            tracing::debug!(
                "physical incremental sessions require a trusted bubblewrap executable"
            );
            return Ok(None);
        };
        let build = bcx.ws.build_dir().into_path_unlocked();
        let alias = directory(runner).join("mount");
        if !build.is_absolute()
            || !alias.is_absolute()
            || alias.starts_with(root)
            || alias.starts_with(&build)
            || build.starts_with(&alias)
            || [&build, &alias].iter().any(|p| {
                // Require identical spellings in JSON strings and text so
                // diagnostic paths can be translated before caching.
                p.to_str().is_none_or(|s| {
                    s.contains(['=', ':', ' ', '\\', '"']) || s.contains(char::is_control)
                })
            })
        {
            tracing::debug!(
                ?build,
                ?alias,
                "private incremental sessions require separate absolute paths suitable for remapping"
            );
            return Ok(None);
        }
        let view = Self {
            budget,
            tool,
            build,
            alias,
        };
        // Choose the ordinary metadata and incremental directory up front
        // when namespaces are unavailable, preserving cache admission.
        match view.probe() {
            Ok(()) => Ok(Some(Arc::new(view))),
            Err(error) => {
                tracing::debug!(%error, build = ?view.build, alias = ?view.alias, "physical incremental sessions unavailable");
                Ok(None)
            }
        }
    }

    fn arguments(&self) -> Vec<OsString> {
        vec![
            "--unshare-user".into(),
            "--die-with-parent".into(),
            "--dev-bind".into(),
            "/".into(),
            "/".into(),
            "--bind".into(),
            self.build.clone().into(),
            self.alias.clone().into(),
            "--".into(),
        ]
    }

    fn probe(&self) -> CargoResult<()> {
        use super::store;
        let root = self.alias.parent().unwrap();
        // Never let contention with another checkout's collection or
        // admission change the metadata hash of this invocation.
        store::create_private(root)?;
        store::create_private(&self.alias)?;
        anyhow::ensure!(
            self.alias.canonicalize()? == self.alias && self.build.canonicalize()? == self.build
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            anyhow::ensure!(
                self.tool.metadata()?.mode() & 0o6000 == 0,
                "set-id bubblewrap is unsupported"
            );
        }
        let output = std::process::Command::new(&self.tool)
            .args(self.arguments())
            .arg(&self.tool)
            .arg("--version")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "bubblewrap probe exited with {}",
            output.status
        );
        Ok(())
    }

    fn command(&self, cmd: &ProcessBuilder) -> Option<(ProcessBuilder, PathBuf)> {
        let cwd = cmd.get_cwd()?;
        if !cwd.is_absolute()
            || cwd.canonicalize().ok()? != cwd
            || cmd.get_arg0().is_some()
            || cmd.get_env("PWD").as_deref() != Some(cwd.as_os_str())
        {
            return None;
        }
        let mut args = Vec::new();
        let mut source = false;
        let mut target = false;
        let mut output = false;
        let mut incremental = false;
        let mut originals = cmd.get_args();
        while let Some(arg) = originals.next() {
            if arg == "--out-dir" {
                let relative = Path::new(originals.next()?)
                    .strip_prefix(&self.build)
                    .ok()?;
                args.extend([arg.clone(), self.alias.join(relative).into()]);
                output = true;
            } else if arg == "-C" {
                args.push(arg.clone());
                let value = originals.next()?;
                let Some(dir) = value.to_str()?.strip_prefix("incremental=") else {
                    args.push(value.clone());
                    continue;
                };
                // rustc hard-links codegen products between these trees.
                // Even bind mounts of the same filesystem return EXDEV
                // when only the output uses the private mount.
                let relative = Path::new(dir).strip_prefix(&self.build).ok()?;
                let path = self.alias.join(relative);
                args.push(format!("incremental={}", path.to_str()?).into());
                incremental = true;
            } else if let Some(rule) = arg.to_str()?.strip_prefix("--remap-path-prefix=") {
                let (from, to) = rule.rsplit_once('=')?;
                if Path::new(from) == cwd && to == "." {
                    args.push("-Zremap-cwd-prefix=.".into());
                    source = true;
                } else if Path::new(from) == self.build && to == "/cargo/build-dir" {
                    args.push(format!("--remap-path-prefix={}={to}", self.alias.to_str()?).into());
                    target = true;
                } else {
                    args.push(arg.clone());
                }
            } else {
                args.push(arg.clone());
            }
        }
        if !(source && target && output && incremental) {
            return None;
        }
        // Keep only rustc arguments in the argument-file retry. Resolve
        // the compiler as ProcessBuilder would before adding the wrapper.
        let mut private = cmd.clone();
        private
            .program(cmd.build_command().get_program())
            .args_replace(&args);
        for arg in self.arguments().into_iter().rev() {
            private = private.wrapped(Some(arg));
        }
        private = private.wrapped(Some(&self.tool));
        Some((private, self.alias.clone()))
    }
}

#[cfg(target_os = "linux")]
fn tool() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    if let Some(tool) = option_env!("CFG_BWRAP") {
        return Path::new(tool).is_absolute().then(|| PathBuf::from(tool));
    }
    // PATH is a discovery hint. Never run a workspace-supplied helper.
    let tool = cargo_util::paths::resolve_executable(Path::new("bwrap"))
        .ok()?
        .canonicalize()
        .ok()?;
    if tool.file_name()? != "bwrap"
        || !tool.is_file()
        || !tool.ancestors().all(|p| {
            p.symlink_metadata().is_ok_and(|m| {
                // A root-owned sticky directory (e.g. /nix/store) also
                // protects an existing root-owned child from replacement.
                m.uid() == 0
                    && !m.is_symlink()
                    && (m.mode() & 0o022 == 0 || (m.is_dir() && m.mode() & 0o1000 != 0))
            })
        })
    {
        return None;
    }
    Some(tool)
}

#[cfg(not(target_os = "linux"))]
fn tool() -> Option<PathBuf> {
    None
}

pub(super) fn eligible(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    unit.is_local()
        && unit.profile.incremental
        && unit.profile.opt_level.as_str() == "0"
        && runner.bcx.ws.is_member(&unit.pkg)
        && unit.pkg.root().starts_with(runner.bcx.ws.root())
        && crate::util::path_args(runner.bcx.ws, unit).1 == runner.bcx.ws.root()
        && matches!(unit.profile.trim_paths, TomlTrimPaths::All)
        && super::codegen(unit)
        && (unit.target.is_lib() || unit.target.is_bin())
        && !unit.target.proc_macro()
        && !unit.target.is_custom_build()
        && unit.rustflags.is_empty()
        && unit.profile.rustflags.is_empty()
        && runner.bcx.extra_args_for(unit).is_none()
}

pub(super) fn codegen_file(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(stem, ext)| {
            matches!(ext, "o" | "dwo")
                && !stem.is_empty()
                && stem.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

impl Seed {
    /// Rustc can report files it wrote beside its outputs (long types,
    /// linker errors). Use the physical path before printing and before
    /// Cargo saves messages for local freshness or relocatable reuse.
    pub(in crate::compiler) fn unmap_message(&self, line: &str) -> Option<String> {
        let view = self.plan.physical.as_ref()?;
        let alias = view.alias.to_str()?;
        if !line.contains(alias) {
            return None;
        }
        Some(line.replace(&format!("{alias}/"), &format!("{}/", view.build.display())))
    }

    /// Only compiler-generated makefile targets use the output alias.
    /// Keep every source spelling and env-dep line byte-for-byte intact.
    pub(in crate::compiler) fn unmap_dep_info(&self, path: &Path) -> CargoResult<()> {
        let Some(view) = &self.plan.physical else {
            return Ok(());
        };
        let raw = std::fs::read_to_string(path)?;
        let mut result = String::with_capacity(raw.len());
        for line in raw.split_inclusive('\n') {
            if let Some(rest) = line.strip_prefix(view.alias.to_str().unwrap())
                && rest.starts_with('/')
                && rest.contains(": ")
            {
                result.push_str(view.build.to_str().unwrap());
                result.push_str(rest);
            } else {
                result.push_str(line);
            }
        }
        if result != raw {
            let mut staged = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
            std::io::Write::write_all(&mut staged, result.as_bytes())?;
            staged.persist(path)?;
        }
        Ok(())
    }

    pub(in crate::compiler) fn command(
        &self,
        cmd: &ProcessBuilder,
    ) -> Option<(ProcessBuilder, PathBuf)> {
        self.plan.physical.as_ref()?.command(cmd)
    }

    pub(in crate::compiler) fn physical(&self) -> bool {
        self.plan.physical.is_some()
    }
}
