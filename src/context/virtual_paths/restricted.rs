//! Optional positive list for host reads. The launcher still trusts Cargo
//! configuration, the toolchain, the cache and programs in the workspace.
//! This reduces ambient input discovery. It is not a security sandbox.
use std::process::Command;

use anyhow::ensure;

use super::{HostPolicy, Role, VirtualPaths, inputs};
use crate::{CargoResult, GlobalContext};

impl HostPolicy {
    pub(super) fn from_options(options: &inputs::Options) -> CargoResult<Option<Self>> {
        let Some(roots) = &options.host_inputs else {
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
                path.is_absolute()
                    && path.parent().is_some()
                    && !["/proc", "/dev", "/sys"]
                        .iter()
                        .any(|p| path.starts_with(p))
                    && cargo_util::paths::normalize_path(path).as_os_str() == path.as_os_str(),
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
        for path in [
            home,
            layout.host(layout.build()).as_ref(),
            layout.host(layout.target()).as_ref(),
        ] {
            ensure!(
                !path.starts_with(source),
                "restricted host inputs require Cargo home, target and build directories outside the source"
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
            ensure!(
                !path.starts_with(&layout.root)
                    && !source.starts_with(path)
                    && !path.starts_with(source)
                    && !home.starts_with(path)
                    && !path.starts_with(home),
                "restricted host input overlaps a managed mount"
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
