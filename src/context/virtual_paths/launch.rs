//! The original process owns private staging directories until the last
//! command (including cargo run or vfs -- PROGRAM) exits. Cargo re-enters in a
//! mount namespace. Descendants see the same read-only layout descriptor.
use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context as _, ensure};
use cargo_util::paths;

use super::{Role, VirtualPaths, inputs};
use crate::shared_storage::{folders, snapshot, tier};
use crate::workspace::Workspace;
use crate::{CargoResult, GlobalContext};

const PREFIX: &str = "__CARGO_VIRTUAL_ROOT";
const DESCRIPTOR: &str = ".layout.json";

impl GlobalContext {
    /// Mount a build layout, or adopt an existing view after checking it.
    pub fn enter_virtual_paths(
        &mut self,
        manifest: &Path,
        original_cwd: &Path,
        command: &str,
    ) -> CargoResult<()> {
        let start = Instant::now();
        let options = inputs::Options::load(self)?;
        if command != "vfs"
            && options
                .commands
                .as_ref()
                .is_some_and(|cmds| !cmds.iter().any(|c| c == command))
        {
            return Ok(());
        }
        let mut layout = VirtualPaths::new(&options)?;
        let parent = self
            .get_env_os(PREFIX)
            .map(Path::new)
            .map(VirtualPaths::read)
            .transpose()?;
        let host = |path: &Path| -> PathBuf {
            parent
                .as_ref()
                .map_or_else(|| path.to_owned(), |p| p.host(path).into_owned())
        };
        let physical = host(manifest);
        let ws = Workspace::locate(&physical, self)?;
        let workspace = match &self.cli_unstable().root_dir {
            Some(root) => host(&paths::normalize_path(&self.cwd().join(root))),
            None => ws.root().to_owned(),
        };
        ensure!(
            workspace.parent().is_some()
                && ws.root().starts_with(&workspace)
                && physical.starts_with(&workspace),
            "-Zvirtual-paths requires a source directory containing the workspace and selected package"
        );
        ensure!(
            !ws.root_maybe().is_embedded(),
            "-Zvirtual-paths requires a Cargo.toml workspace"
        );
        let build = host(ws.build_dir().as_path_unlocked());
        let target = host(ws.target_dir().as_path_unlocked());
        if let Some(existing) = &parent {
            if existing.options_hash == layout.options_hash
                && existing.root == layout.root
                && existing.find(Role::Source).unwrap().host == workspace
                && existing.host(existing.build()).as_ref() == build
                && existing.host(existing.target()).as_ref() == target
                && existing.host(existing.registry()).as_ref()
                    == self.registry_base_path().as_path_unlocked()
            {
                self.virtual_paths = parent.map(Into::into);
                return Ok(());
            }
            ensure!(
                existing.root == layout.root && !existing.restricted,
                "nested Cargo requires the same virtual prefix and a compatible layout"
            );
        } else {
            match layout.root.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
                Ok(_) => anyhow::bail!(
                    "virtual root {} already exists, select a free virtual-paths.root",
                    layout.root.display()
                ),
            }
        }
        let rustc = self.load_global_rustc(Some(&ws))?;
        let mut cmd = rustc.process();
        crate::compiler::apply_env_config(self, &mut cmd)?;
        cmd.arg("--print=sysroot");
        let (stdout, _) = rustc.cached_output(&cmd, 0)?;
        let toolchain = host(Path::new(stdout.trim_end()));
        ensure!(
            toolchain.is_absolute() && toolchain.is_dir(),
            "rustc returned an invalid sysroot"
        );
        // A directory override is selected in the host checkout. A proxy
        // launched from a logical path will no longer match that directory.
        let pin_rustup =
            self.get_env_os("RUSTUP_TOOLCHAIN").is_none() && is_rustup_proxy(&rustc.path);
        drop(rustc);

        layout.add(Role::Source, workspace);
        if build != target {
            layout.add(Role::Target, target);
        }
        layout.add(Role::Build, build);
        layout.add(
            Role::Registry,
            self.registry_base_path().into_path_unlocked(),
        );
        layout.add(Role::Git, self.git_checkouts_path().into_path_unlocked());
        layout.add(
            Role::Generated,
            crate::shared_storage::user_root(self).join("out"),
        );
        layout.add(Role::Toolchain, toolchain);
        if layout.restricted {
            ensure!(
                self.offline_flag().is_some() && self.locked_flag().is_some(),
                "restricted virtual builds require --frozen or --locked --offline"
            );
        }
        if command != "vfs" && parent.is_none() {
            tier::prepare_virtual_paths(self)?;
        }
        // Nested layouts replace the whole prefix, including the parent TMPDIR.
        let temporary = host(&env::temp_dir());
        let stage = Stage(
            tempfile::Builder::new()
                .prefix("cargo-vfs-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(temporary)?,
        );
        let dir = stage.0.path();
        layout.add(Role::Temporary, dir.join("tmp"));
        let ws = if options.discover.unwrap_or(true) {
            ws.load_members()?
        } else {
            ws
        };
        layout.prepare_inputs(&ws, &options, dir)?;
        drop(ws);
        let cwd = host(original_cwd);
        layout.setup_us = start.elapsed().as_micros() as u64;
        let status = layout.launch(self, &cwd, dir, pin_rustup).context(
            "failed to enter -Zvirtual-paths (requires bubblewrap and Linux user namespaces)",
        )?;
        drop(stage);
        std::process::exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
        )
    }

    /// Explicitly capture a file or directory. Ordinary builds never request
    /// publication of source trees or newly discovered external inputs.
    pub fn capture_virtual_input(&self, path: &Path, publish: bool) -> CargoResult<String> {
        let path = paths::normalize_path(&self.cwd().join(path));
        snapshot::capture(self, &path, &inputs::excluded(self, &path), publish)
    }

    /// Restore by manifest digest, without requiring a Cargo workspace.
    pub fn restore_virtual_input(&self, id: &str, path: &Path) -> CargoResult<()> {
        let path = self.cwd().join(path);
        ensure!(
            !path.try_exists()?,
            "virtual input destination already exists"
        );
        snapshot::materialize(self, id, &path)
    }

    /// Logical prefixes and their host counterparts for editor and debugger integration.
    pub fn virtual_source_mappings(&self) -> CargoResult<impl Iterator<Item = (&Path, &Path)>> {
        Ok(self
            .virtual_paths
            .as_ref()
            .context("missing virtual layout")?
            .mounts())
    }

    /// Print paths as local JSON or run an existing program in this view.
    pub fn use_virtual_layout(
        &self,
        args: &[OsString],
        expected: Option<&Path>,
    ) -> CargoResult<()> {
        let layout = self
            .virtual_paths
            .as_ref()
            .context("missing virtual layout")?;
        if let Some(expected) = expected {
            // Compare against the plan we built ourselves. Never accept mount
            // instructions or staging paths from a user-supplied JSON file.
            let saved: VirtualPaths =
                serde_json::from_slice(&fs::read(self.cwd().join(expected))?)?;
            ensure!(
                saved.root == layout.root
                    && saved.restricted == layout.restricted
                    && saved.mounts().eq(layout.mounts())
                    && saved.snapshots().eq(layout.snapshots()),
                "the virtual layout or its immutable inputs have changed"
            );
        }
        if let Some((program, rest)) = args.split_first() {
            let cwd = self.workspace_path(self.cwd());
            let mut cmd = Command::new(program);
            cmd.args(rest)
                .current_dir(&cwd)
                .env("PWD", cwd.as_ref())
                .env("TMPDIR", layout.temporary());
            if let Some(client) = self.jobserver_from_env() {
                client.configure(&mut cmd);
            }
            return Err(cmd.exec().into());
        }
        crate::drop_println!(self, "{}", serde_json::to_string_pretty(layout.as_ref())?);
        Ok(())
    }
}

fn is_rustup_proxy(rustc: &Path) -> bool {
    let (Ok(rustc), Ok(rustup)) = (
        paths::resolve_executable(rustc),
        paths::resolve_executable(Path::new("rustup")),
    ) else {
        return false;
    };
    same_file::is_same_file(rustc, rustup).unwrap_or(false)
}

struct Stage(tempfile::TempDir);

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = folders::unseal(self.0.path());
    }
}

impl VirtualPaths {
    fn read(root: &Path) -> CargoResult<Self> {
        inputs::validate_root(root)?;
        let data = fs::read(root.join(DESCRIPTOR)).context("missing virtual layout descriptor")?;
        let layout: Self = serde_json::from_slice(&data)?;
        ensure!(layout.root == root, "virtual layout root mismatch");
        for role in [
            Role::Source,
            Role::Build,
            Role::Registry,
            Role::Git,
            Role::Generated,
            Role::Toolchain,
            Role::Temporary,
        ] {
            ensure!(layout.find(role).is_some(), "incomplete virtual layout");
        }
        for m in &layout.entries {
            let expected = root.join(m.role.directory());
            let valid = if m.role == Role::Input {
                m.logical.parent() == Some(expected.as_path()) && m.logical.file_name().is_some()
            } else {
                m.logical == expected
                    && layout
                        .entries
                        .iter()
                        .filter(|other| other.role == m.role)
                        .count()
                        == 1
            };
            ensure!(
                valid
                    && m.host.is_absolute()
                    && m.source().is_absolute()
                    && same_file::is_same_file(m.source(), &m.logical).unwrap_or(false),
                "virtual mount {} no longer matches its source",
                m.logical.display()
            );
        }
        Ok(layout)
    }

    fn launch(
        &self,
        gctx: &GlobalContext,
        cwd: &Path,
        dir: &Path,
        pin_rustup: bool,
    ) -> CargoResult<std::process::ExitStatus> {
        let mut cmd = Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"));
        cmd.args(["--unshare-user", "--unshare-pid", "--die-with-parent"]);
        if self.restricted {
            cmd.arg("--unshare-net");
        }
        // Binding / directly would require creating the mount point on the
        // host. Keep root symlinks, devices and submounts including Nix.
        for entry in fs::read_dir("/")? {
            let entry = entry?;
            let path = entry.path();
            if path == self.root {
                continue;
            }
            if path == Path::new("/proc") {
                cmd.arg("--proc").arg(&path);
            } else if entry.file_type()?.is_symlink() {
                cmd.arg("--symlink").arg(fs::read_link(&path)?).arg(path);
            } else {
                let bind = if self.restricted && path != Path::new("/dev") {
                    "--ro-bind"
                } else {
                    "--dev-bind"
                };
                cmd.arg(bind).arg(&path).arg(path);
            }
        }
        if self.restricted {
            let home = gctx.cargo_home();
            let home = home.as_path_unlocked();
            cmd.arg("--bind").arg(home).arg(home);
        }
        cmd.arg("--dir").arg(&self.root);
        let mut aliases = Vec::new();
        for m in &self.entries {
            match m.role {
                Role::Build | Role::Target | Role::Registry => {
                    paths::create_dir_all_excluded_from_backups_atomic(&m.host)?;
                    if self.restricted && matches!(m.role, Role::Build | Role::Target) {
                        cmd.arg("--bind").arg(&m.host).arg(&m.host);
                    }
                }
                Role::Git | Role::Generated | Role::Temporary => paths::create_dir_all(&m.host)?,
                Role::Input => {
                    // Preserve direct sibling paths used by include!, native
                    // compilers and scripts without exposing the parent tree.
                    if let Some(alias) = self.sibling(m) {
                        ensure!(
                            alias != self.root.join(DESCRIPTOR)
                                && alias != self.root.join("dependencies")
                                && alias != self.root.join(".vcs")
                                && !self.entries.iter().any(|p| p.logical == alias),
                            "virtual sibling {} conflicts with a reserved directory",
                            alias.display()
                        );
                        aliases.push((alias, &m.logical));
                    }
                }
                _ => {}
            }
            if m.snapshot.is_some() {
                cmd.arg("--ro-bind").arg(m.source()).arg(m.source());
            }
            let bind = if m.snapshot.is_some() || m.role == Role::Toolchain {
                "--ro-bind"
            } else {
                "--bind"
            };
            cmd.arg(bind).arg(m.source()).arg(&m.logical);
        }
        for (alias, target) in aliases {
            cmd.arg("--symlink").arg(target).arg(alias);
        }
        self.repository_metadata(&mut cmd, dir)?;
        if pin_rustup {
            cmd.args(["--setenv", "RUSTUP_TOOLCHAIN"])
                .arg(self.path(Role::Toolchain));
        }
        let descriptor = dir.join(DESCRIPTOR);
        fs::write(&descriptor, serde_json::to_vec(self)?)?;
        cmd.arg("--ro-bind")
            .arg(descriptor)
            .arg(self.root.join(DESCRIPTOR))
            .arg("--setenv")
            .arg(PREFIX)
            .arg(&self.root)
            .arg("--chdir")
            .arg(cwd)
            .arg("--")
            .arg(env::current_exe()?)
            .args(env::args_os().skip(1));
        if let Some(client) = gctx.jobserver_from_env() {
            client.configure(&mut cmd);
        }
        let mut child = cmd.spawn()?;
        forward_signals(child.id());
        Ok(child.wait()?)
    }
}

impl VirtualPaths {
    /// The checkout can contain relative indirections to administration
    /// directories outside the source root. Give those directories stable
    /// names and overlay only the indirections. Never edit the checkout.
    fn repository_metadata(&self, cmd: &mut Command, dir: &Path) -> CargoResult<()> {
        let source = self.find(Role::Source).unwrap();
        if source.snapshot.is_some() {
            // Repository databases are mutable, private inputs. Snapshots
            // deliberately exclude them.
            return Ok(());
        }
        let overlay =
            |cmd: &mut Command, name: &str, dest: &Path, text: String| -> CargoResult<()> {
                let file = dir.join(name);
                fs::write(&file, text)?;
                cmd.arg("--ro-bind").arg(file).arg(dest);
                Ok(())
            };
        let git = source.host.join(".git");
        if git.symlink_metadata().is_ok_and(|m| m.is_file())
            && let Ok(data) = fs::read_to_string(&git)
            && let Some(pointer) = data.strip_prefix("gitdir: ")
        {
            let admin = source.host.join(pointer.trim_end());
            if admin.is_dir() {
                let root = self.root.join(".vcs/git");
                cmd.arg("--ro-bind").arg(&admin).arg(&root);
                if let Ok(relative) = fs::read_to_string(admin.join("commondir")) {
                    let common = self.root.join(".vcs/common");
                    cmd.arg("--ro-bind")
                        .arg(admin.join(relative.trim_end()))
                        .arg(&common);
                    overlay(
                        cmd,
                        "common",
                        &root.join("commondir"),
                        format!("{}\n", common.display()),
                    )?;
                }
                overlay(
                    cmd,
                    "git",
                    &source.logical.join(".git"),
                    format!("gitdir: {}\n", root.display()),
                )?;
            }
        }
        let jj = source.host.join(".jj/repo");
        if jj.symlink_metadata().is_ok_and(|m| m.is_file())
            && let Ok(pointer) = fs::read_to_string(&jj)
        {
            let repo = source.host.join(".jj").join(pointer.trim_end());
            if repo.is_dir() {
                let root = self.root.join(".vcs/jj");
                cmd.arg("--ro-bind").arg(&repo).arg(&root);
                // In colocated workspaces this is relative to the storage
                // backend, and can leave the repository metadata directory.
                let store = repo.join("store");
                let path = store.join("git_target");
                if path.symlink_metadata().is_ok_and(|m| m.is_file())
                    && let Ok(target) = fs::read_to_string(&path)
                {
                    let database = store.join(target.trim_end());
                    if database.is_dir()
                        && !paths::normalize_path(&database)
                            .starts_with(paths::normalize_path(&repo))
                    {
                        let target = self.root.join(".vcs/jj-git");
                        cmd.arg("--ro-bind").arg(database).arg(&target);
                        overlay(
                            cmd,
                            "jj-git",
                            &root.join("store/git_target"),
                            target.display().to_string(),
                        )?;
                    }
                }
                overlay(
                    cmd,
                    "jj",
                    &source.logical.join(".jj/repo"),
                    root.display().to_string(),
                )?;
            }
        }
        Ok(())
    }
}

/// Forward cancellation directed at Cargo's PID and let the supervisor clean
/// up the staging area. Bubblewrap's PID namespace also collects descendants.
/// The supervisor exits immediately after cleanup. Keep its close-on-exec
/// pidfd open until then so a late signal cannot target a reused PID.
fn forward_signals(pid: u32) {
    use std::sync::atomic::{AtomicI32, Ordering};

    static CHILD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn forward(signal: libc::c_int) {
        let fd = CHILD.load(Ordering::Relaxed);
        // SAFETY: no pointer arguments are dereferenced. The signal handler
        // uses only a lock-free load and a direct Linux syscall.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd,
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }

    // SAFETY: the PID belongs to our unreaped child. On old kernels retain
    // default signals and rely on --die-with-parent for cancellation.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd >= 0 {
        CHILD.store(fd as i32, Ordering::Relaxed);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: forward has the required C ABI and a static lifetime.
            unsafe {
                if libc::signal(signal, forward as *const () as libc::sighandler_t) == libc::SIG_IGN
                {
                    libc::signal(signal, libc::SIG_IGN);
                }
            }
        }
    }
}
