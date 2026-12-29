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

use super::{Role, VirtualPaths, VirtualSession, inputs};
use crate::shared_storage::{folders, layout_history, snapshot, tier};
use crate::workspace::Workspace;
use crate::{CargoResult, GlobalContext};

const PREFIX: &str = "__CARGO_VIRTUAL_ROOT";
const PRIVATE: &str = "__CARGO_VIRTUAL_PRIVATE";
const SESSION: &str = "__CARGO_VIRTUAL_SESSION";
const DESCRIPTOR: &str = ".layout.json";

impl GlobalContext {
    /// Mount a build layout, or adopt an existing view after checking it.
    pub fn enter_virtual_paths(
        &mut self,
        manifest: &Path,
        original_cwd: &Path,
        command: &str,
        session: Option<VirtualSession>,
    ) -> CargoResult<()> {
        let start = Instant::now();
        let options = inputs::Options::load(self)?;
        // Use Cargo's ordinary path and fingerprint machinery from the
        // start. Changing only the launched process would leave compile-time
        // env! paths and generated files pointing into a vanished layout.
        if options.runtime == inputs::Runtime::Host {
            ensure!(
                command != "vfs",
                "cargo vfs needs a virtual layout, select virtual-paths.runtime = 'layout'"
            );
            ensure!(
                self.get_env_os(PREFIX).is_none(),
                "virtual-paths.runtime = 'host' requires a top-level build outside a virtual layout"
            );
            tracing::debug!("building on the host for physical runtime paths");
            return Ok(());
        }
        let excluded = command != "vfs"
            && options
                .commands
                .as_ref()
                .is_some_and(|cmds| !cmds.iter().any(|c| c == command));
        if excluded && self.get_env_os(PREFIX).is_none() {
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
        let session_source = parent
            .as_ref()
            .filter(|_| self.get_env_os(SESSION).is_some())
            .and_then(|p| p.find(Role::Source))
            .map(|m| m.host.as_path());
        let in_session = session_source.is_some();
        let physical = host(manifest);
        let frozen = parent
            .as_ref()
            .filter(|p| p.find(Role::Source).unwrap().snapshot.is_some());
        let output_fixture =
            frozen.is_some_and(|p| p.excluded_output(&physical, p.find(Role::Source).unwrap()));
        let located = frozen
            .filter(|_| !output_fixture)
            .map(|p| p.workspace_path(&physical));
        // A live parent can supply a logical cwd while discovery still
        // reads physical manifests. Keep command resolution unchanged.
        self.manifest_cwd = parent
            .as_ref()
            .filter(|_| located.is_none())
            .map(|p| p.host(self.cwd()).into_owned());
        let ws = Workspace::locate(located.as_deref().unwrap_or(&physical), self)?;
        let ws_root = host(ws.root());
        let workspace = match &self.cli_unstable().root_dir {
            Some(root) => host(&paths::normalize_path(&self.cwd().join(root))),
            None => session_source
                .filter(|source| !output_fixture && ws_root.starts_with(source))
                .unwrap_or(&ws_root)
                .to_owned(),
        };
        ensure!(
            workspace.parent().is_some()
                && ws_root.starts_with(&workspace)
                && physical.starts_with(&workspace),
            "-Zvirtual-paths requires a source directory containing the workspace and selected package"
        );
        ensure!(
            !ws.root_maybe().is_embedded(),
            "-Zvirtual-paths requires a Cargo.toml workspace"
        );
        // Build directory templates (notably {workspace-path-hash}) must
        // be expanded with exactly the same host spelling in both processes.
        let target = host(ws.target_dir().as_path_unlocked());
        let build = if located.is_some() {
            self.build_dir(&host(ws.root_manifest()))?
                .map_or_else(|| target.clone(), |dir| host(dir.as_path_unlocked()))
        } else {
            host(ws.build_dir().as_path_unlocked())
        };
        let mut reuse_inputs = false;
        if let Some(existing) = &parent {
            // A session's CLI overrides do not appear on the nested
            // command line. With no new layout options, inherit the
            // validated mount plan without recapturing the checkout.
            let mut defaults = inputs::Options::default();
            let default_options = layout.options_hash == defaults.layout_hash();
            let no_input_overrides = default_options
                || options.commands.is_some() && {
                    defaults.commands.clone_from(&options.commands);
                    layout.options_hash == defaults.layout_hash()
                };
            let inherit = in_session && default_options;
            let same_workspace = existing.find(Role::Source).unwrap().host == workspace;
            // Only a session inherits an omitted output setting. Explicit
            // choices, including an opt-out, must agree with the parent.
            let outputs_match = match options.output_env {
                Some(enabled) => enabled == existing.output_env,
                None => in_session || !existing.output_env,
            };
            if outputs_match
                && (inherit
                    || (existing.options_hash == layout.options_hash
                        && existing.root == layout.root))
                && same_workspace
                && existing.host(existing.build()).as_ref() == build
                && existing.host(existing.target()).as_ref() == target
                && existing.host(existing.registry()).as_ref()
                    == self.registry_base_path().as_path_unlocked()
                && existing.host(existing.git()).as_ref()
                    == self.git_checkouts_path().as_path_unlocked()
                && existing.host(existing.generated()).as_ref()
                    == crate::shared_storage::user_root(self).join("out")
            {
                if in_session {
                    existing.check_session(self, &physical)?;
                }
                let mut adopted = parent.unwrap();
                if in_session {
                    ensure!(
                        !adopted.restricted
                            || (self.offline_flag().is_some() && self.locked_flag().is_some()),
                        "restricted virtual builds require --frozen or --locked --offline"
                    );
                    // Setup and file work were paid by the session owner.
                    adopted.setup_us = 0;
                    adopted.preparation = Default::default();
                    adopted.session_reused = true;
                    adopted.launch = None;
                } else if let Some(launch) = &adopted.launch {
                    adopted.entry_us = layout_history::monotonic_us()
                        .and_then(|now| now.checked_sub(launch.start_us))
                        .unwrap_or(0);
                }
                tracing::debug!(
                    in_session,
                    adoption_us = start.elapsed().as_micros(),
                    "adopted virtual layout"
                );
                self.virtual_paths = Some(adopted.into());
                return Ok(());
            }
            // Ordinary nested Cargo may need a separate target to avoid
            // the parent's locks. Rebind its exact captured inputs, never
            // recapture the checkout. A session has a fixed output contract.
            reuse_inputs = !in_session
                && same_workspace
                && existing.find(Role::Source).unwrap().snapshot.is_some()
                && existing.bundle.is_none()
                && (existing.options_hash == layout.options_hash || no_input_overrides)
                && (existing.host(existing.build()).as_ref() != build
                    || existing.host(existing.target()).as_ref() != target);
            let overlaps_frozen = existing
                .entries
                .iter()
                .any(|m| m.snapshot.is_some() && existing.overlaps_input(&workspace, m));
            ensure!(
                reuse_inputs || !overlaps_frozen,
                "nested command would replace a frozen virtual session, use matching layout and output settings"
            );
            if excluded && !reuse_inputs {
                // The command keeps both its logical cwd and its logical
                // manifest. Host discovery is over.
                self.manifest_cwd = None;
                return Ok(());
            }
            ensure!(
                !(existing.output_env && excluded && reuse_inputs),
                "an excluded command needs a remount to preserve the frozen workspace with separate outputs; disable virtual-paths.output-env on the outer command"
            );
            // Output variables use the parent's logical paths. Replaying
            // arguments or configuration in a replacement namespace could
            // silently redirect those paths, or trigger repeated re-entry.
            ensure!(
                !existing.output_env,
                "virtual-paths.output-env requires a fixed layout; match the workspace, output directories and virtual-paths settings, run plain Cargo without -Zvirtual-paths with a separate profile or separate target and build directories, or disable virtual-paths.output-env on the outer command"
            );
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
        let private = match options.private_budget.filter(|_| !reuse_inputs) {
            Some(limit) => Some(self.private_mount(limit)?),
            None => None,
        };
        let toolchain_start = Instant::now();
        // A portable bundle checks the actual invocation, independently of
        // any cached rustc probe in a pre-existing target directory.
        let shared =
            layout.cache_probes() && parent.as_ref().is_none_or(VirtualPaths::cache_probes);
        let rustc = self.load_global_rustc_for_build_dir(
            options.bundle_id.is_none().then_some(&build),
            shared,
        )?;
        let mut cmd = rustc.process();
        crate::compiler::apply_env_config(self, &mut cmd)?;
        cmd.arg("--print=sysroot");
        let (stdout, _) = rustc.cached_target_output(&cmd, 0, Some(self))?;
        let toolchain = host(Path::new(stdout.trim_end()));
        ensure!(
            toolchain.is_absolute() && toolchain.is_dir(),
            "rustc returned an invalid sysroot"
        );
        // A directory override is selected in the host checkout. A proxy
        // launched from a logical path will no longer match that directory.
        let pin_rustup =
            self.get_env_os("RUSTUP_TOOLCHAIN").is_none() && is_rustup_proxy(&rustc.path);
        if let Some(expected) = &options.bundle_id {
            super::bundle::verify_tools(
                self,
                &rustc,
                &toolchain,
                expected,
                options.bundle_sdk.as_deref().unwrap(),
            )?;
        }
        drop(rustc);
        let toolchain_us = toolchain_start.elapsed().as_micros();

        if reuse_inputs {
            let existing = parent.as_ref().unwrap();
            layout
                .entries
                .extend(existing.entries.iter().filter(|m| m.is_source()).cloned());
            layout.relative = existing.relative.clone();
            layout.discover = existing.discover;
        } else {
            layout.add(Role::Source, workspace);
        }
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
        // A remount can point at paths visible only through the enclosing
        // namespace. Use ordinary placement there. Same-layout adoption
        // already returned above and keeps the outer native mount.
        // A user-wide placement preference must not block one-off
        // snapshots or other layouts with additional isolation.
        if options.native_folders
            && parent.is_none()
            && !layout.restricted
            && !options.snapshot
            && layout.host_policy.is_none()
            && layout.bundle.is_none()
            && !VirtualPaths::may_be_mounted()
        {
            crate::shared_storage::tier::check_native_mount(self)?;
            layout.add(
                Role::Native,
                crate::shared_storage::user_root(self).join("native-out"),
            );
        }
        if layout.restricted {
            ensure!(
                self.offline_flag().is_some() && self.locked_flag().is_some(),
                "restricted virtual builds require --frozen or --locked --offline"
            );
        }
        let provider_start = Instant::now();
        if (command != "vfs" || session.is_some()) && parent.is_none() {
            tier::prepare_virtual_paths(self)?;
        }
        let provider_us = provider_start.elapsed().as_micros();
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
        let discovery_start = Instant::now();
        let ws = if !reuse_inputs && options.discover.unwrap_or(true) {
            let live_command = matches!(command, "check" | "build" | "test" | "run" | "bench")
                && parent.is_none()
                && !options.snapshot
                && !options.restricted;
            if live_command
                && manifest == ws.root_manifest()
                && inputs::members_are_local(&ws).is_some()
            {
                tracing::debug!("deferred local member loading to the virtual workspace");
                ws
            } else if live_command {
                ws.discover_members()?
            } else {
                ws.load_members()?
            }
        } else {
            ws
        };
        let members_us = discovery_start.elapsed().as_micros();
        let input_start = Instant::now();
        let leases = if reuse_inputs {
            // The outer launcher still owns all leases and private stages.
            inputs::Leases::default()
        } else {
            layout.prepare_inputs(&ws, &options, dir, private.as_deref())?
        };
        if let Some(parent) = &parent
            && !reuse_inputs
        {
            for input in parent.entries.iter().filter(|m| m.snapshot.is_some()) {
                ensure!(
                    !layout.entries.iter().any(|m| m.is_source()
                        && parent.overlaps_input(m.origin(), input)
                        && (input.origin() != m.origin() || input.snapshot != m.snapshot)),
                    "nested command would replace a frozen virtual input"
                );
            }
        }
        if let Some(root) = &private
            && session.is_some()
        {
            layout.prepare_library_evidence(root, &ws);
        }
        tracing::debug!(
            toolchain_us,
            provider_us,
            members_us,
            inputs_us = input_start.elapsed().as_micros(),
            capture_us = layout.preparation.capture_us,
            projection_us = layout.preparation.projection_us,
            "prepared virtual inputs"
        );
        drop(ws);
        // A plain outer live session has no remaining Cargo action. Give
        // Bubblewrap the parsed argv without loading Cargo a second time.
        // Nested Cargo still validates every mount against the descriptor.
        let program = match &session {
            Some(VirtualSession::Program(argv))
                if parent.is_none()
                    && !layout.restricted
                    && layout.snapshots().next().is_none()
                    && self
                        .cwd()
                        .starts_with(layout.find(Role::Source).unwrap().source()) =>
            {
                Some(argv.as_slice())
            }
            _ => None,
        };
        let cwd = host(original_cwd);
        layout.setup_us = start.elapsed().as_micros() as u64;
        let history = if layout.host_policy.as_ref().is_some_and(|p| p.clean_home) {
            None
        } else {
            layout_history::Supervisor::start(self, command)
        }
        .map(|(handle, launch)| {
            layout.launch = Some(launch);
            handle
        });
        let status = layout
            .launch(self, &cwd, dir, pin_rustup, private.as_deref(), program)
            .context(
                "failed to enter -Zvirtual-paths (requires bubblewrap and Linux user namespaces)",
            )?;
        let cleanup = Instant::now();
        leases.finish(status.success());
        drop(stage);
        let elapsed = cleanup.elapsed();
        if let Some(history) = history {
            history.finish(elapsed);
        }
        tracing::debug!(
            setup_us = layout.setup_us,
            cleanup_us = elapsed.as_micros(),
            "virtual layout lifecycle"
        );
        std::process::exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
        )
    }

    /// Populate snapshots only after entering an anonymous, size-limited
    /// tmpfs. The host sees an empty mount point. The second namespace
    /// mounts the whole volume read-only before any build program runs.
    fn private_mount(&self, limit: u64) -> CargoResult<PathBuf> {
        if let Some(root) = self.get_env_os(PRIVATE) {
            let root = Path::new(root);
            use std::os::unix::fs::MetadataExt as _;
            let parent = root.parent().context("missing private mount parent")?;
            let meta = root.symlink_metadata()?;
            ensure!(
                root.is_absolute()
                    && root.canonicalize()? == root
                    && meta.is_dir()
                    && super::generation::private_volume(root, false)
                    && meta.dev() != parent.metadata()?.dev()
                    && meta.mode() & 0o777 == 0o700
                    && root.read_dir()?.next().is_none(),
                "expected an empty private virtual mount"
            );
            return Ok(root.to_owned());
        }
        let mount = tempfile::Builder::new()
            .prefix("cargo-vfs-private-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let mut cmd = Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"));
        cmd.args([
            "--unshare-user",
            "--unshare-pid",
            "--die-with-parent",
            "--dev-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--perms",
            "0700",
            "--size",
        ])
        .arg(limit.to_string())
        .arg("--tmpfs")
        .arg(mount.path())
        .arg("--setenv")
        .arg(PRIVATE)
        .arg(mount.path())
        .arg("--")
        .arg(env::current_exe()?)
        .args(env::args_os().skip(1));
        if let Some(client) = self.jobserver_from_env() {
            client.configure(&mut cmd);
        }
        let status = supervise(&mut cmd)?;
        drop(mount);
        std::process::exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
        )
    }

    /// Explicitly capture a file or directory. Ordinary builds never request
    /// publication of source trees or newly discovered external inputs.
    pub fn capture_virtual_input(
        &self,
        path: &Path,
        publish: bool,
        stream: bool,
        directories: bool,
        expected: Option<&str>,
        selection: super::VirtualSelection<'_>,
    ) -> CargoResult<String> {
        let path = paths::normalize_path(&self.cwd().join(path));
        let selected = selection.resolve(&path, publish, expected)?;
        let tree = snapshot::capture_format(
            self,
            &path,
            &inputs::excluded(self, &path),
            stream,
            &selected.paths,
            directories,
        )?;
        selected.verify(self, &path, Some(&tree.id))?;
        snapshot::check_expected(&tree.id, expected)?;
        if publish {
            snapshot::publish_set(self, [tree.id.as_str()])?;
        }
        Ok(tree.id)
    }

    /// Show exactly the input an explicit capture would publish.
    pub fn preview_virtual_input(
        &self,
        path: &Path,
        selection: super::VirtualSelection<'_>,
        from: Option<&str>,
        directories: bool,
    ) -> CargoResult<String> {
        let path = paths::normalize_path(&self.cwd().join(path));
        let selected = selection.resolve(&path, false, None)?;
        let description = snapshot::preview(
            self,
            &path,
            &inputs::excluded(self, &path),
            &selected.paths,
            from,
            directories,
        )?;
        selected.verify(self, &path, None)?;
        Ok(description)
    }

    /// Read a snapshot's metadata without fetching its file contents.
    pub fn inspect_virtual_input(&self, id: &str, from: Option<&str>) -> CargoResult<String> {
        snapshot::inspect(self, id, from)
    }

    /// Apply an explicit set of disjoint updates to an immutable baseline.
    pub fn derive_virtual_input(
        &self,
        from: &str,
        put: &[OsString],
        remove: &[PathBuf],
        expected: Option<&str>,
    ) -> CargoResult<String> {
        snapshot::derive(self, from, put, remove, expected)
    }

    /// Restore by manifest digest, without requiring a Cargo workspace.
    pub fn restore_virtual_input(
        &self,
        id: &str,
        path: &Path,
        subtree: Option<&Path>,
    ) -> CargoResult<()> {
        let path = self.cwd().join(path);
        ensure!(
            !path.try_exists()?,
            "virtual input destination already exists"
        );
        if let Some(prefix) = subtree {
            snapshot::materialize_subtree(self, id, &path, prefix)
        } else {
            snapshot::materialize(self, id, &path).map(drop)
        }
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
        artifact_map: Option<&Path>,
        session: bool,
        writable: bool,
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
                    && saved.host_policy == layout.host_policy
                    && saved.relative == layout.relative
                    && saved.mounts().eq(layout.mounts())
                    && saved.snapshots().eq(layout.snapshots()),
                "the virtual layout or its immutable inputs have changed"
            );
        }
        if let Some((program, rest)) = args.split_first() {
            let cwd = self.workspace_path(self.cwd());
            let _verified;
            let mut cmd = if let Some(map) = artifact_map {
                let (cmd, file) =
                    layout.checked_program(Path::new(program), &self.cwd().join(map))?;
                _verified = file;
                cmd
            } else if writable {
                ensure!(
                    layout
                        .find(Role::Source)
                        .is_some_and(|m| m.snapshot.is_some()),
                    "--writable requires virtual-paths.snapshot=true"
                );
                // Only the requested program sees the upper layer. It must
                // never be adopted as the verified generation by Cargo.
                let mut cmd = Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"));
                cmd.args([
                    "--unshare-user",
                    "--unshare-pid",
                    "--die-with-parent",
                    "--dev-bind",
                    "/",
                    "/",
                    "--proc",
                    "/proc",
                    "--overlay-src",
                ])
                .arg(layout.source())
                .arg("--tmp-overlay")
                .arg(layout.source())
                .arg("--chdir")
                .arg(cwd.as_ref())
                .arg("--")
                .arg(program)
                .env_remove(PREFIX)
                .env_remove(SESSION);
                cmd
            } else {
                Command::new(program)
            };
            cmd.args(rest)
                .current_dir(&cwd)
                .env("PWD", cwd.as_ref())
                .env("TMPDIR", layout.temporary());
            if session {
                configure_session(&mut cmd)?;
            }
            if let Some(client) = self.jobserver_from_env() {
                client.configure(&mut cmd);
            }
            return Err(cmd.exec().into());
        }
        crate::drop_println!(self, "{}", serde_json::to_string_pretty(layout.as_ref())?);
        Ok(())
    }
}

fn configure_session(cmd: &mut Command) -> CargoResult<()> {
    cmd.env(SESSION, "1")
        .env("CARGO", env::current_exe()?)
        .env("CARGO_UNSTABLE_VIRTUAL_PATHS", "true")
        .env("CARGO_VIRTUAL_PATHS_RUNTIME", "layout");
    Ok(())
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

pub(super) struct Stage(pub(super) tempfile::TempDir);

impl Drop for Stage {
    fn drop(&mut self) {
        // Fall back to TempDir cleanup if the one-pass traversal fails.
        if folders::remove(self.0.path()).is_ok() {
            self.0.disable_cleanup(true);
        } else {
            let _ = folders::unseal(self.0.path());
        }
    }
}

impl VirtualPaths {
    /// An inherited namespace can outlive the environment marker, e.g.
    /// inside a closed build script or a writable vfs command. Every layout
    /// binds a read-only descriptor, independent of the configured prefix.
    pub(crate) fn may_be_mounted() -> bool {
        let Ok(table) = fs::read("/proc/self/mountinfo") else {
            return true;
        };
        table.split(|&b| b == b'\n').any(|line| {
            let mount = line.split(|&b| b == b' ').nth(4);
            mount.is_some_and(|path| {
                path.strip_suffix(DESCRIPTOR.as_bytes())
                    .is_some_and(|prefix| prefix.ends_with(b"/"))
            })
        })
    }

    // Output trees were explicitly omitted when capturing this source.
    // A fixture under an output is independent, unless it follows a link
    // outside that directory. Pinned and immutable trees have no such gaps.
    fn excluded_output(&self, path: &Path, input: &super::Mount) -> bool {
        input.origin.is_none()
            && input.policy == super::InputPolicy::Snapshot
            && [self.build(), self.target()].into_iter().any(|logical| {
                let output = self.host(logical);
                let (Ok(base), Ok(root), Ok(actual)) = (
                    input.host.canonicalize(),
                    output.canonicalize(),
                    path.canonicalize(),
                ) else {
                    return false;
                };
                // The launcher can use a symlinked checkout while the
                // child's working directory has the physical spelling.
                let Ok(relative) = root.strip_prefix(base) else {
                    return false;
                };
                !relative.as_os_str().is_empty()
                    && (path.starts_with(&output) || path.starts_with(&root))
                    && actual.starts_with(&root)
                    && input
                        .logical
                        .join(relative)
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
    }

    fn overlaps_input(&self, path: &Path, input: &super::Mount) -> bool {
        let overlaps = |base: &Path, candidate: &Path| {
            candidate.starts_with(base) || base.starts_with(candidate)
        };
        // An independent child's live input may alias the captured tree.
        let overlap = overlaps(&input.host, path)
            || overlaps(input.origin(), path)
            || path.canonicalize().is_ok_and(|actual| {
                overlaps(input.origin(), &actual)
                    || overlaps(&input.host, &actual)
                    || input
                        .host
                        .canonicalize()
                        .is_ok_and(|base| overlaps(&base, &actual))
            });
        overlap && !self.excluded_output(path, input)
    }

    fn check_session(&self, gctx: &GlobalContext, manifest: &Path) -> CargoResult<()> {
        // ws.build_dir() before adoption may point inside a read-only
        // source snapshot. Use the validated writable mount instead.
        // During session validation the layout is not adopted yet. Apply
        // its opt-out before the initial version query as well.
        let rustc =
            gctx.load_global_rustc_for_build_dir(Some(self.build()), self.cache_probes())?;
        let mut cmd = rustc.process();
        crate::compiler::apply_env_config(gctx, &mut cmd)?;
        cmd.arg("--print=sysroot");
        let (stdout, _) = rustc.cached_target_output(&cmd, 0, Some(gctx))?;
        ensure!(
            same_file::is_same_file(stdout.trim_end(), self.path(Role::Toolchain)).unwrap_or(false),
            "the compiler sysroot changed, start a new virtual session"
        );

        let source = self.find(Role::Source).unwrap();
        if source.snapshot.is_some() {
            // A frozen session intentionally keeps every captured input.
            return Ok(());
        }
        let mut covered = std::collections::BTreeMap::new();
        let mut pinned = std::collections::BTreeSet::new();
        for m in self.entries.iter().filter(|m| m.role == Role::Input) {
            if m.origin.is_some() {
                pinned.insert(m.origin().to_owned());
                continue;
            }
            if let Some(id) = &m.snapshot
                && m.policy == super::InputPolicy::Snapshot
            {
                let mut excluded = inputs::excluded(gctx, &m.host);
                excluded.extend([
                    self.host(self.build()).into_owned(),
                    self.host(self.target()).into_owned(),
                ]);
                ensure!(
                    snapshot::describe(&m.host, &excluded)? == *id,
                    "external virtual input {} changed, start a new virtual session",
                    m.host.display()
                );
            }
            covered.insert(m.host.display().to_string(), m.host.clone());
        }
        // A live manifest edit can add a dependency even when the original
        // mount list was empty. New roots need a new namespace.
        if self.discover {
            let ws = Workspace::new(manifest, gctx)?;
            let original = covered.len();
            inputs::discover(&ws, &source.host, &mut covered, &pinned)?;
            ensure!(
                covered.len() == original,
                "external dependencies changed, start a new virtual session"
            );
        }
        Ok(())
    }

    fn read(root: &Path) -> CargoResult<Self> {
        inputs::validate_root(root)?;
        let data = fs::read(root.join(DESCRIPTOR)).context("missing virtual layout descriptor")?;
        let mut layout: Self = serde_json::from_slice(&data)?;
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
        layout.validate_relative()?;
        for m in &layout.entries {
            let expected = root.join(m.role.directory());
            let valid = if layout.relative.is_some() && m.is_source() {
                layout
                    .sibling(m)
                    .is_none_or(|alias| same_file::is_same_file(alias, &m.logical).unwrap_or(false))
            } else if m.role == Role::Input {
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
        layout.adopt_generation();
        Ok(layout)
    }

    fn launch(
        &self,
        gctx: &GlobalContext,
        cwd: &Path,
        dir: &Path,
        pin_rustup: bool,
        private: Option<&Path>,
        program: Option<&[OsString]>,
    ) -> CargoResult<std::process::ExitStatus> {
        let start = Instant::now();
        let mut cmd = Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"));
        cmd.env_remove(SESSION).env_remove(PRIVATE).args([
            "--unshare-user",
            "--unshare-pid",
            "--die-with-parent",
        ]);
        if self.restricted {
            cmd.arg("--unshare-net");
        }
        if let Some(policy) = &self.host_policy {
            policy.configure(gctx, self, &mut cmd)?;
        } else {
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
        }
        // Bind an empty home and its submounts from the same private stage.
        // Keep the paths stable for nested Cargo and never expose the host's
        // credentials, package cache or generated files through aliases.
        let clean_home = self
            .host_policy
            .as_ref()
            .is_some_and(|p| p.clean_home)
            .then(|| dir.join("home"));
        let home = gctx.cargo_home().as_path_unlocked();
        if self.restricted {
            let backing = clean_home.as_deref().unwrap_or(home);
            paths::create_dir_all(backing)?;
            cmd.arg("--bind").arg(backing).arg(home);
        }
        if let Some(private) = private {
            cmd.arg("--ro-bind").arg(private).arg(private);
        }
        cmd.arg("--dir").arg(&self.root);
        let mut aliases = Vec::new();
        for m in &self.entries {
            if let Some(root) = &clean_home
                && matches!(m.role, Role::Registry | Role::Git | Role::Generated)
            {
                let path = root.join(m.host.strip_prefix(home).context(
                    "a clean Cargo home requires standard registry, Git and storage roots",
                )?);
                paths::create_dir_all(&path)?;
                cmd.arg("--bind").arg(&path).arg(&m.logical);
                continue;
            }
            match m.role {
                Role::Build | Role::Target | Role::Registry => {
                    paths::create_dir_all_excluded_from_backups_atomic(&m.host)?;
                    if self.restricted && matches!(m.role, Role::Build | Role::Target) {
                        cmd.arg("--bind").arg(&m.host).arg(&m.host);
                    }
                }
                Role::Git | Role::Generated | Role::Native | Role::Temporary => {
                    paths::create_dir_all(&m.host)?;
                    if self.host_policy.is_some() && m.role == Role::Temporary {
                        cmd.arg("--bind").arg(&m.host).arg(&m.host);
                    }
                }
                Role::Input => {
                    // Keep a direct sibling alias in the flat layout. With
                    // relative roots the alias is the declared input name.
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
            if let Some(id) = &m.snapshot {
                cmd.arg("--ro-bind").arg(m.source()).arg(m.source());
                if self.host_policy.is_some() && m.host != m.source()
                    || private.is_some()
                        && m.backing.is_some()
                        && (m.origin.is_some() || m.host == snapshot::projection_path(gctx, id))
                {
                    cmd.arg("--ro-bind").arg(m.source()).arg(&m.host);
                }
            }
            let bind = if m.snapshot.is_some() || matches!(m.role, Role::Toolchain | Role::Input) {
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
            .arg(&self.root);
        if let Some(argv) = program {
            let cwd = self.workspace_path(gctx.cwd());
            configure_session(&mut cmd)?;
            cmd.args(["--setenv", "TMPDIR"])
                .arg(self.temporary())
                .args(["--setenv", "PWD"])
                .arg(cwd.as_ref())
                .arg("--chdir")
                .arg(cwd.as_ref())
                .arg("--")
                .args(argv);
            tracing::debug!("launching live virtual session directly");
        } else {
            cmd.arg("--chdir")
                .arg(cwd)
                .arg("--")
                .arg(env::current_exe()?)
                .args(env::args_os().skip(1));
        }
        if let Some(client) = gctx.jobserver_from_env() {
            client.configure(&mut cmd);
        }
        tracing::debug!(
            mount_plan_us = start.elapsed().as_micros(),
            "prepared virtual mounts"
        );
        supervise(&mut cmd)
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

/// Keep the owner's leases alive across both replay and namespace entry.
pub(super) fn supervise(cmd: &mut Command) -> CargoResult<std::process::ExitStatus> {
    let mut child = cmd.spawn()?;
    forward_signals(child.id());
    Ok(child.wait()?)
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
