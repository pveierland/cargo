//! Optional positive list for host reads. The launcher still trusts Cargo
//! configuration, the toolchain, the cache and programs in the workspace.
//! This reduces ambient input discovery. It is not a security sandbox.
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::ensure;

use super::{HostPolicy, Role, VirtualPaths, inputs};
use crate::{CargoResult, GlobalContext};

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

// Output roots may not exist yet. Resolve their existing ancestors without
// treating a dangling symlink, permission error or loop as a missing name.
fn resolved(path: &Path) -> CargoResult<PathBuf> {
    for base in path.ancestors() {
        match base.symlink_metadata() {
            Ok(_) => return Ok(base.canonicalize()?.join(path.strip_prefix(base)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("cannot resolve restricted path {}", path.display())
}

fn permitted(path: &Path) -> bool {
    path.is_absolute()
        && path.parent().is_some()
        && !["/proc", "/dev", "/sys"]
            .iter()
            .any(|p| path.starts_with(p))
        && cargo_util::paths::normalize_path(path).as_os_str() == path.as_os_str()
}

impl HostPolicy {
    pub(super) fn from_options(options: &inputs::Options) -> CargoResult<Option<Self>> {
        let Some(roots) = &options.host_inputs else {
            ensure!(
                !options.clean_home,
                "virtual-paths.clean-home requires host-inputs"
            );
            ensure!(
                options.pass_env.is_empty(),
                "virtual-paths.pass-env requires host-inputs"
            );
            return Ok(None);
        };
        ensure!(
            options.restricted,
            "virtual-paths.host-inputs requires restricted=true"
        );
        for path in roots {
            ensure!(
                permitted(path),
                "invalid restricted host input {}",
                path.display()
            );
        }
        for name in &options.pass_env {
            ensure!(
                !name.is_empty()
                    && !name.contains(['=', '\0'])
                    && !name.starts_with("__CARGO_VIRTUAL"),
                "invalid restricted environment name"
            );
        }
        Ok(Some(Self {
            clean_home: options.clean_home,
            inputs: roots.clone(),
            pass_env: options.pass_env.clone(),
        }))
    }

    pub(super) fn configure(
        &self,
        gctx: &GlobalContext,
        layout: &VirtualPaths,
        cmd: &mut Command,
    ) -> CargoResult<()> {
        let source = &layout.find(Role::Source).unwrap().host;
        let home = gctx.cargo_home().as_path_unlocked();
        let build = layout.host(layout.build());
        let target = layout.host(layout.target());
        let outputs = [build.as_ref(), target.as_ref()];
        let managed = [source.as_path(), home, outputs[0], outputs[1]];
        let real = managed
            .map(resolved)
            .into_iter()
            .collect::<CargoResult<Vec<_>>>()?;
        ensure!(
            !managed[1..].iter().any(|path| overlaps(path, source))
                && !real[1..].iter().any(|path| overlaps(path, &real[0])),
            "restricted host inputs require Cargo home, target and build directories outside the source"
        );
        if self.clean_home {
            ensure!(
                !outputs.iter().any(|path| overlaps(path, home))
                    && !real[2..].iter().any(|path| overlaps(path, &real[1])),
                "a clean Cargo home must be separate from build and target directories"
            );
        }
        cmd.args([
            "--unshare-ipc",
            "--unshare-uts",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--dir",
            "/tmp",
        ]);
        cmd.env_clear();
        // Keep the scheduling hint without exposing the parent's output
        // path. Plain Cargo under `vfs --writable` cannot read the hint
        // from a layout descriptor, as it must not adopt the overlay.
        if gctx.avoid_script_wait() {
            cmd.env(super::NESTED_SCRIPT, "1");
        }
        for name in ["PATH", "HOME", "USER", "LANG", "TERM"]
            .into_iter()
            .chain(self.pass_env.iter().map(String::as_str))
        {
            if let Some(value) = gctx.get_env_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.env("CARGO_HOME", home).env("TMPDIR", "/tmp");
        // The child must select the exact output locations even when the
        // parent got them from an environment override.
        cmd.env("CARGO_TARGET_DIR", layout.host(layout.target()).as_ref());
        cmd.env(
            "CARGO_BUILD_BUILD_DIR",
            layout.host(layout.build()).as_ref(),
        );
        for path in &self.inputs {
            let resolved = path.canonicalize()?;
            ensure!(
                permitted(&resolved)
                    && !overlaps(path, &layout.root)
                    && !overlaps(&resolved, &layout.root)
                    && !managed.iter().any(|other| overlaps(path, other))
                    && !real.iter().any(|other| overlaps(&resolved, other)),
                "restricted host input overlaps a managed mount or reserved path"
            );
            let meta = path.metadata()?;
            ensure!(
                meta.is_file() || meta.is_dir(),
                "expected a file or directory for a restricted host input"
            );
            cmd.arg("--ro-bind").arg(path).arg(path);
        }
        let cargo = std::env::current_exe()?;
        let toolchain = layout.find(Role::Toolchain).unwrap().source();
        for path in [cargo.as_path(), toolchain] {
            if !self.inputs.iter().any(|dir| path.starts_with(dir)) {
                cmd.arg("--ro-bind").arg(path).arg(path);
            }
        }
        Ok(())
    }
}
