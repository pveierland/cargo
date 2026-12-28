//! Present one set of paths to Cargo's build graph and all its descendants.
//!
//! Discover configuration, the workspace and output directories on the host.
//! Re-execute the CLI once with additional mounts, keeping the original cwd
//! for config discovery, aliases, -C and relative command-line arguments.
//! Work with paths, never substitutions in arbitrary arguments or user data.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::{CargoResult, GlobalContext};

#[derive(Debug)]
pub(crate) struct VirtualPaths {
    workspace: PathBuf,
    build: PathBuf,
    target: PathBuf,
    registry: PathBuf,
    git: PathBuf,
    generated: PathBuf,
    toolchain: PathBuf,
}

impl VirtualPaths {
    pub(crate) fn target(&self) -> &'static str {
        if self.build == self.target {
            "/build"
        } else {
            "/target"
        }
    }

    pub(crate) fn mounts(&self) -> impl Iterator<Item = (&'static str, &Path)> {
        [
            ("/workspace", self.workspace.as_path()),
            ("/build", &self.build),
            ("/registry", &self.registry),
            ("/git-checkouts", &self.git),
            ("/generated", &self.generated),
            ("/toolchain", &self.toolchain),
        ]
        .into_iter()
        .chain((self.build != self.target).then_some(("/target", self.target.as_path())))
    }

    /// Keep an explicit sysroot supplied by the user (for example an SDK).
    pub(crate) fn use_toolchain(cmd: &mut cargo_util::ProcessBuilder) {
        if !cmd
            .get_args()
            .any(|arg| arg == "--sysroot" || arg.as_encoded_bytes().starts_with(b"--sysroot="))
        {
            cmd.arg("--sysroot=/toolchain");
        }
    }

    /// Recover a path that can be used outside the namespace.
    pub(crate) fn host<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        for (mount, source) in self.mounts() {
            if let Ok(rest) = path.strip_prefix(mount) {
                return Cow::Owned(if rest.as_os_str().is_empty() {
                    source.to_owned()
                } else {
                    source.join(rest)
                });
            }
        }
        Cow::Borrowed(path)
    }

    fn workspace_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        match path.strip_prefix(&self.workspace) {
            Ok(rest) if rest.as_os_str().is_empty() => Cow::Borrowed(Path::new("/workspace")),
            Ok(rest) => Cow::Owned(Path::new("/workspace").join(rest)),
            Err(_) => Cow::Borrowed(path),
        }
    }
}

impl GlobalContext {
    pub(crate) fn workspace_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        self.virtual_paths
            .as_ref()
            .map_or(Cow::Borrowed(path), |p| p.workspace_path(path))
    }

    pub(crate) fn host_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        self.virtual_paths
            .as_ref()
            .map_or(Cow::Borrowed(path), |p| p.host(path))
    }

    /// Enter a build namespace, or adopt the verified mounts after exec.
    /// Only the Cargo CLI can replace the process.
    #[cfg(target_os = "linux")]
    pub fn enter_virtual_paths(&mut self, manifest: &Path, original_cwd: &Path) -> CargoResult<()> {
        use crate::workspace::Workspace;
        use anyhow::{Context as _, ensure};
        use cargo_util::paths;

        let ws = Workspace::locate(manifest, self)?;
        let workspace = match &self.cli_unstable().root_dir {
            Some(root) => paths::normalize_path(&self.cwd().join(root)),
            None => ws.root().to_owned(),
        };
        ensure!(
            workspace.parent().is_some()
                && ws.root().starts_with(&workspace)
                && manifest.starts_with(&workspace),
            "-Zvirtual-paths requires a source directory containing the workspace and selected package"
        );
        ensure!(
            !ws.root_maybe().is_embedded(),
            "-Zvirtual-paths requires a Cargo.toml workspace"
        );
        let rustc = self.load_global_rustc(Some(&ws))?;
        let mut cmd = rustc.process();
        crate::compiler::apply_env_config(self, &mut cmd)?;
        cmd.arg("--print=sysroot");
        let (stdout, _) = rustc.cached_output(&cmd, 0)?;
        let toolchain = PathBuf::from(stdout.trim_end());
        ensure!(
            toolchain.is_absolute() && toolchain.is_dir(),
            "rustc returned an invalid sysroot"
        );
        let layout = VirtualPaths {
            workspace,
            build: ws.build_dir().into_path_unlocked(),
            target: ws.target_dir().into_path_unlocked(),
            registry: self.registry_base_path().into_path_unlocked(),
            git: self.git_checkouts_path().into_path_unlocked(),
            generated: crate::shared_storage::user_root(self).join("out"),
            toolchain,
        };
        drop(rustc);
        drop(ws);

        if !layout.mounted()? {
            return layout.launch(self, original_cwd).context(
                "failed to enter -Zvirtual-paths (requires bubblewrap and Linux user namespaces)",
            );
        }
        self.virtual_paths = Some(layout.into());
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn enter_virtual_paths(&mut self, _: &Path, _: &Path) -> CargoResult<()> {
        anyhow::bail!("-Zvirtual-paths requires Linux mount namespaces")
    }
}

#[cfg(target_os = "linux")]
impl VirtualPaths {
    /// Never hide an existing host path or silently continue with a partial
    /// layout. In particular, a nested Cargo must see the right worktree.
    fn mounted(&self) -> CargoResult<bool> {
        use anyhow::ensure;
        let mut mounted = false;
        for (mount, source) in self.mounts() {
            match Path::new(mount).symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
                Ok(meta) => ensure!(
                    meta.is_dir() && same_file::is_same_file(source, mount).unwrap_or(false),
                    "cannot use -Zvirtual-paths: `{mount}` already exists and does not mount `{}`",
                    source.display()
                ),
            }
            mounted = true;
        }
        if mounted {
            for (mount, _) in self.mounts() {
                ensure!(
                    Path::new(mount).is_dir(),
                    "incomplete -Zvirtual-paths layout: missing `{mount}`"
                );
            }
        }
        Ok(mounted)
    }

    fn launch(&self, gctx: &GlobalContext, original_cwd: &Path) -> CargoResult<()> {
        use cargo_util::paths;
        use std::{env, fs, os::unix::process::CommandExt, process::Command};

        // Bubblewrap builds a temporary root. Binding / directly would require
        // creating the mount points on the host. Preserve root symlinks and
        // submounts, including devices, /proc, /tmp and the Nix store.
        let mut cmd = Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"));
        cmd.arg("--unshare-user");
        for entry in fs::read_dir("/")? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_symlink() {
                cmd.arg("--symlink").arg(fs::read_link(&path)?).arg(path);
            } else {
                cmd.arg("--dev-bind").arg(&path).arg(&path);
            }
        }
        for (mount, source) in self.mounts() {
            match mount {
                "/build" | "/target" | "/registry" => {
                    paths::create_dir_all_excluded_from_backups_atomic(source)?
                }
                "/git-checkouts" | "/generated" => paths::create_dir_all(source)?,
                _ => {}
            }
            cmd.arg("--bind").arg(source).arg(mount);
        }
        cmd.arg("--chdir")
            .arg(original_cwd)
            .arg("--")
            .arg(env::current_exe()?)
            .args(env::args_os().skip(1));
        if let Some(client) = gctx.jobserver_from_env() {
            client.configure(&mut cmd);
        }
        Err(cmd.exec().into())
    }
}

impl VirtualPaths {
    pub(crate) fn host_target(&self, target: &mut crate::workspace::Target) {
        use crate::workspace::manifest::TargetSourcePath;
        if let TargetSourcePath::Path(src) = target.src_path() {
            target.set_src_path(TargetSourcePath::Path(self.host(src).into_owned()));
        }
    }

    pub(crate) fn host_search_path(&self, value: &str) -> String {
        let (prefix, path) = match value.split_once('=') {
            Some((kind, path))
                if matches!(
                    kind,
                    "native" | "dependency" | "crate" | "framework" | "all"
                ) =>
            {
                (&value[..=kind.len()], path)
            }
            _ => ("", value),
        };
        format!("{}{}", prefix, self.host(Path::new(path)).display())
    }

    /// Only rewrite filenames. Diagnostic text, suggested replacements and
    /// quoted source may themselves contain intentional virtual path literals.
    pub(crate) fn host_spans(&self, raw: &mut Box<serde_json::value::RawValue>) {
        use serde_json::Value;
        // Very deeply nested macro diagnostics can exceed serde's recursion
        // limit. Forward them verbatim as Cargo normally does.
        let Ok(mut message) = serde_json::from_str::<Value>(raw.get()) else {
            return;
        };
        let mut stack = vec![&mut message];
        while let Some(value) = stack.pop() {
            match value {
                Value::Object(obj) => {
                    if let Some(Value::String(name)) = obj.get_mut("file_name")
                        && let Cow::Owned(host) = self.host(Path::new(name))
                    {
                        *name = host.display().to_string();
                    }
                    stack.extend(obj.values_mut());
                }
                Value::Array(values) => stack.extend(values),
                _ => {}
            }
        }
        *raw = serde_json::value::to_raw_value(&message).unwrap();
    }
}
