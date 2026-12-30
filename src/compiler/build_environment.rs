//! The variables that compilers and build scripts inherit.
//!
//! By default they inherit every variable of the user. A program can read any
//! of them without Cargo noticing, and most of them differ between shells
//! without a reason. The user can select the variables that matter instead.
//! Compilers and build scripts then see nothing else, so the build cache can
//! compare everything that they see. Alternatively, the user can declare
//! additional inputs without changing what processes inherit.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use cargo_util::collections::HashMap;
use cargo_util::{ProcessBuilder, paths};
use cargo_util_terminal::report::{Group, Level};
use regex::Regex;

use super::{BuildContext, Compilation, CompileKind};
use crate::config::Env;
use crate::shared_storage::build_cache::environment::{
    COMPILER_ENVIRONMENT, SEARCH_PATH, STANDARD_LIBRARY, TEMPORARY_DIRECTORY,
};
use crate::shared_storage::build_cache::valid_env_name;
use crate::shared_storage::tier::{
    ClosedSelection, EnvironmentSelection, OpenSelection, environment_selection,
};
use crate::{CargoResult, GlobalContext};

/// Variables that locate the tools of the user or control their messages.
const TOOLS: [&str; 5] = [
    "CARGO_HOME",
    "HOME",
    "RUSTC_LOG",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
];

/// Bash asks a service for the login shell if this variable is missing. The
/// shell of the user should not matter to a program either.
const SHELL: (&str, &str) = ("SHELL", "/bin/sh");

/// `cargo clippy` configures its compiler through variables with this prefix.
const CLIPPY: &str = "CLIPPY_";

#[derive(Debug)]
pub(crate) enum BuildEnvironment {
    /// Processes see every variable of the user.
    Open {
        user: Arc<Env>,
        selection: OpenSelection,
    },
    Closed(Closed),
}

#[derive(Debug)]
pub(crate) struct Closed {
    user: Arc<Env>,
    compiler: Selected,
    workspace_wrapper: Selected,
    build_script: Selected,
    script_disable_io_uring: bool,
    requested: Mutex<Requested>,
}

/// What crates and build scripts asked for although it is hidden, and who did.
#[derive(Debug, Default)]
struct Requested {
    variables: BTreeMap<String, BTreeSet<String>>,
    programs: BTreeMap<String, BTreeSet<String>>,
}

/// The variables that a process inherits.
#[derive(Debug)]
struct Selected {
    lookup: Arc<Env>,
    variables: Arc<BTreeMap<OsString, OsString>>,
}

/// A process that inherits variables.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recipient {
    Compiler,
    /// The program that replaces the compiler for members of the workspace.
    WorkspaceWrapper,
    /// This sees everything that a compiler sees.
    BuildScript,
}

/// Prevent descendants of an active compiler or script from waiting on
/// its own parent's output locks, even when starting plain Cargo.
pub(crate) const ACTIVE_OUTPUTS: &str = "__CARGO_VIRTUAL_ACTIVE_OUTPUTS";

pub(super) const OUTPUT_VARIABLES: [&str; 3] = [
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
];

impl GlobalContext {
    pub(super) fn inherited_output_dirs(&self) -> CargoResult<BTreeSet<PathBuf>> {
        self.get_env_os(ACTIVE_OUTPUTS)
            .into_iter()
            .flat_map(std::env::split_paths)
            .map(|path| {
                if let Some(bytes) = path.to_str().and_then(|s| s.strip_prefix("hex-")) {
                    return Ok(paths::bytes2path(&hex::decode(bytes)?)?);
                }
                Ok(path)
            })
            .collect()
    }

    pub(crate) fn maps_output_env(&self) -> bool {
        self.virtual_paths
            .as_ref()
            .is_some_and(|layout| layout.output_env)
    }
}

impl Compilation<'_> {
    /// Plan the guard once per build, before the unit cache is created.
    /// Even a cross build acquires the host layout. Plain nested builds
    /// keep their ancestors' locks and add their own, even in a closed
    /// environment. Sort targets to give each command a stable identity.
    pub(super) fn active_output_paths(bcx: &BuildContext<'_, '_>) -> CargoResult<Option<OsString>> {
        let inherited = bcx.gctx.get_env_os(ACTIVE_OUTPUTS);
        if inherited.is_none() && !bcx.gctx.maps_output_env() {
            return Ok(None);
        }
        let mut active = bcx.gctx.inherited_output_dirs()?;
        let dest = bcx.profiles.get_dir_name();
        for kind in std::iter::once(&CompileKind::Host).chain(&bcx.all_kinds) {
            let target = match kind {
                CompileKind::Host => None,
                CompileKind::Target(target) => Some(*target),
            };
            let (artifacts, build) = super::layout::profile_roots(bcx.ws, target);
            for root in [artifacts, build] {
                active.insert(root.join(&*dest).into_path_unlocked());
            }
        }
        let mut paths = Vec::with_capacity(active.len());
        for path in active {
            // A plain nested command can choose any absolute output path,
            // including a Unix path containing the list separator.
            if std::env::join_paths([&path]).is_err() {
                paths.push(format!("hex-{}", hex::encode(paths::path2bytes(&path)?)).into());
            } else {
                paths.push(path);
            }
        }
        Ok(Some(std::env::join_paths(paths)?))
    }

    pub(super) fn mark_active_outputs(&self, cmd: &mut ProcessBuilder) {
        if let Some(paths) = &self.active_outputs {
            cmd.env(ACTIVE_OUTPUTS, paths);
        }
    }

    /// A closed compiler can enumerate all the names Cargo supplies, even
    /// the lock guard. Keep the guard in shared and local comparisons.
    pub(crate) fn guarded_env_config(
        &self,
        test: bool,
    ) -> CargoResult<Arc<HashMap<String, OsString>>> {
        let mut configured = Arc::clone(self.gctx.compiler_config(test)?);
        if let Some(paths) = &self.active_outputs {
            Arc::make_mut(&mut configured).insert(ACTIVE_OUTPUTS.into(), paths.clone());
        }
        Ok(configured)
    }

    /// Keep the selected compiler variables in dep-info and compare the same
    /// values during local freshness checks and speculative cache lookup.
    pub(crate) fn compiler_env_config(
        &self,
        test: bool,
    ) -> CargoResult<Arc<HashMap<String, OsString>>> {
        let mut configured = self.guarded_env_config(test)?;
        for (key, path) in self.gctx.build_environment()?.output_mounts(self.gctx)? {
            Arc::make_mut(&mut configured).insert(key.to_owned(), path.into());
        }
        Ok(configured)
    }
}

impl OpenSelection {
    /// A user can opt in from Cargo home. Leave unrelated projects alone.
    /// Read the setting before force and inheritance decide its final value.
    fn select_roots(&mut self, gctx: &GlobalContext) -> CargoResult<()> {
        if self.program_only.is_empty() && self.test_only.is_empty() {
            return Ok(());
        }
        let env = gctx.get::<crate::context::EnvConfig>(["env"])?;
        for names in [&mut self.program_only, &mut self.test_only] {
            names.retain(|name| env.contains_key(name));
            for name in names.iter() {
                anyhow::ensure!(
                    !reserved_setting(name),
                    "cannot scope tool or build environment variable `{name}`"
                );
                anyhow::ensure!(
                    env[name].is_config_root(),
                    "scoping `{name}` requires a relative `[env]` setting for the configuration root"
                );
            }
            // Excluding a forced setting can reveal an inherited value.
            // Track that value, including absence, for computed macro reads.
            self.tracked.extend(names.iter().cloned());
        }
        self.tracked.sort_unstable();
        self.tracked.dedup();
        Ok(())
    }
}

/// Compiler discovery and wrapper planning are shared across ordinary and
/// test units. Keep tool selection, loader inputs and Cargo's output paths
/// uniform. Only the caller can identify a custom wrapper's private inputs.
pub(crate) fn reserved_setting(name: &str) -> bool {
    TOOLS.contains(&name)
        || OUTPUT_VARIABLES.contains(&name)
        || COMPILER_ENVIRONMENT.contains(&name)
        || STANDARD_LIBRARY.contains(&name)
        || TEMPORARY_DIRECTORY.contains(&name)
        || name == paths::dylib_path_envvar()
        || matches!(
            name,
            SEARCH_PATH
                | "CARGO"
                | "PWD"
                | "OUT_DIR"
                | "RUSTC"
                | "RUSTDOC"
                | "RUSTFLAGS"
                | "RUSTDOCFLAGS"
                | "RUST_TARGET_PATH"
                | "CARGO_ENCODED_RUSTFLAGS"
                | "CARGO_ENCODED_RUSTDOCFLAGS"
                | "COMPILER_PATH"
                | "LIBRARY_PATH"
                | "GCC_EXEC_PREFIX"
                | "MAKEFLAGS"
                | "MFLAGS"
                | "CARGO_MAKEFLAGS"
                | ACTIVE_OUTPUTS
        )
        || [
            CLIPPY,
            "RUSTC_",
            "RUSTDOC_",
            "RUSTUP_",
            "CARGO_BUILD_",
            "CARGO_TARGET_",
            "LD_",
            "DYLD_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

impl BuildEnvironment {
    pub(crate) fn new(gctx: &GlobalContext) -> CargoResult<Self> {
        let user = gctx.env_snapshot();
        let selection = if gctx.cli_unstable().build_cache {
            environment_selection(gctx)?
        } else {
            EnvironmentSelection::Open(Default::default())
        };
        Ok(match selection {
            EnvironmentSelection::Closed(selection) => Self::Closed(Closed::new(user, &selection)),
            EnvironmentSelection::Open(mut selection) => {
                selection.select_roots(gctx)?;
                Self::Open { user, selection }
            }
        })
    }

    /// Give build programs the selected output mounts, just as PWD names
    /// the logical package. Only translate exact inherited host spellings.
    /// An explicit [env] setting, a hidden variable or a different path
    /// (e.g. the caller's default overridden by --target-dir) stays intact.
    pub(crate) fn output_mounts<'a>(
        &self,
        gctx: &'a GlobalContext,
    ) -> CargoResult<Vec<(&'static str, &'a Path)>> {
        let Some(layout) = gctx.virtual_paths.as_ref().filter(|p| p.output_env) else {
            return Ok(Vec::new());
        };
        if self.is_closed() {
            return Ok(Vec::new());
        }
        let configured = gctx.env_config()?;
        let mut outputs = Vec::new();
        for key in OUTPUT_VARIABLES {
            if !configured.contains_key(key)
                && let Some(logical) = self.output_mount(layout, key)
            {
                outputs.push((key, logical));
            }
        }
        Ok(outputs)
    }

    pub(crate) fn output_mount<'a>(
        &self,
        layout: &'a crate::context::VirtualPaths,
        key: &str,
    ) -> Option<&'a Path> {
        let Self::Open { user, .. } = self else {
            return None;
        };
        if !layout.output_env {
            return None;
        }
        let logical = match key {
            "CARGO_TARGET_DIR" | "CARGO_BUILD_TARGET_DIR" => layout.target(),
            "CARGO_BUILD_BUILD_DIR" => layout.build(),
            _ => return None,
        };
        let value = user.get_env_os(key)?;
        // A nested command can already see this layout's logical spelling.
        (value == logical.as_os_str() || value == layout.host(logical).as_os_str())
            .then_some(logical)
    }

    pub(crate) fn has_scoped_settings(&self) -> bool {
        matches!(self, Self::Open { selection, .. }
            if !selection.program_only.is_empty() || !selection.test_only.is_empty())
    }

    /// Names whose configured values may differ for a test compilation.
    pub(crate) fn test_only(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Open { selection, .. } if !selection.test_only.is_empty() => {
                Some(&selection.test_only)
            }
            _ => None,
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        matches!(self, Self::Closed(_))
    }

    /// Extra caller inputs declared for the open environment, in name order.
    pub(crate) fn tracked(&self) -> &[String] {
        match self {
            Self::Open { selection, .. } => &selection.tracked,
            Self::Closed(_) => &[],
        }
    }

    pub(crate) fn tracks(&self, name: &str) -> bool {
        self.tracked()
            .binary_search_by(|s| s.as_str().cmp(name))
            .is_ok()
    }

    pub(crate) fn script_disable_io_uring(&self) -> bool {
        matches!(self, Self::Closed(closed) if closed.script_disable_io_uring)
    }

    /// The variables that a process can inherit.
    pub(crate) fn variables(&self, recipient: Recipient) -> &Arc<Env> {
        match self {
            Self::Open { user, .. } => user,
            Self::Closed(closed) => &closed.selected(recipient).lookup,
        }
    }

    /// Return the directories in which the dynamic linker looks for libraries.
    pub(crate) fn dylib_path(&self, recipient: Recipient) -> Vec<PathBuf> {
        match self {
            Self::Open { .. } => paths::dylib_path(),
            Self::Closed(closed) => (closed.selected(recipient).lookup)
                .get_env_os(paths::dylib_path_envvar())
                .iter()
                .flat_map(std::env::split_paths)
                .collect(),
        }
    }

    pub(crate) fn apply(&self, cmd: &mut ProcessBuilder, recipient: Recipient) {
        if let Self::Closed(closed) = self {
            cmd.inherit_only(&closed.selected(recipient).variables);
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if recipient == Recipient::BuildScript && closed.script_disable_io_uring {
                cmd.disable_io_uring();
            }
        }
    }

    /// Remember which of the variables that a package depends on are hidden.
    pub(crate) fn request<'a>(
        &self,
        recipient: Recipient,
        package: &str,
        names: impl IntoIterator<Item = &'a str>,
    ) {
        let Self::Closed(closed) = self else {
            return;
        };
        let selected = &closed.selected(recipient).variables;
        let user = match recipient {
            Recipient::Compiler | Recipient::WorkspaceWrapper => package.to_owned(),
            Recipient::BuildScript => script_of(package),
        };
        for name in names {
            if closed.user.get_env_os(name).is_some() && !selected.contains_key(OsStr::new(name)) {
                let mut requested = closed.requested.lock().unwrap();
                let users = requested.variables.entry(name.to_owned()).or_default();
                users.insert(user.clone());
            }
        }
    }

    /// Find the variable that a compiler message is about. A compilation that
    /// fails does not list the variables that it depends on.
    pub(crate) fn request_undefined(&self, package: &str, message: &str) {
        static UNDEFINED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("environment variable `([^`]+)` not defined at compile time").unwrap()
        });
        if let Self::Closed(_) = self
            && let Some(name) = UNDEFINED.captures(message).and_then(|found| found.get(1))
        {
            self.request(Recipient::WorkspaceWrapper, package, [name.as_str()]);
        }
    }

    /// Remember which of the programs that a build script did not find would
    /// have been available to it in the shell of the user.
    pub(crate) fn request_programs(&self, package: &str, missing: &BTreeSet<String>) {
        let Self::Closed(closed) = self else {
            return;
        };
        let Some(path) = closed.user.get_env_os(SEARCH_PATH) else {
            return;
        };
        for name in missing {
            if paths::resolve_executable_in(Path::new(name), path).is_ok() {
                let mut requested = closed.requested.lock().unwrap();
                let users = requested.programs.entry(name.clone()).or_default();
                users.insert(script_of(package));
            }
        }
    }

    /// Tell the user about hidden variables and programs that packages asked for.
    pub(crate) fn report(&self, gctx: &GlobalContext) -> CargoResult<()> {
        let Self::Closed(closed) = self else {
            return Ok(());
        };
        let requested = std::mem::take(&mut *closed.requested.lock().unwrap());
        for (title, names, help) in [
            (
                "environment variables that packages use are hidden",
                requested.variables,
                "add them to `storage.build-cache-environment.pass` if they matter, \
                 or to `script-pass` if only build scripts use them",
            ),
            (
                "programs that packages look for are hidden",
                requested.programs,
                "add their directories to \
                 `storage.build-cache-environment.script-path` if they matter",
            ),
        ] {
            if names.is_empty() {
                continue;
            }
            let report = Group::with_title(Level::WARNING.primary_title(title))
                .elements(
                    (names.iter()).map(|(name, users)| Level::NOTE.message(usage(name, users))),
                )
                .element(Level::HELP.message(help));
            gctx.shell().print_report(&[report], false)?;
        }
        Ok(())
    }
}

fn script_of(package: &str) -> String {
    format!("the build script of {package}")
}

fn usage(name: &str, users: &BTreeSet<String>) -> String {
    const NAMED: usize = 3;
    let named: Vec<_> = users.iter().take(NAMED).map(String::as_str).collect();
    let mut text = format!("`{name}` is used by {}", named.join(", "));
    if let others @ 1.. = users.len().saturating_sub(NAMED) {
        text.push_str(&format!(" and {others} more"));
    }
    text
}

impl Closed {
    fn new(user: Arc<Env>, selection: &ClosedSelection) -> Self {
        let select = |path: &OsStr, is_visible: &dyn Fn(&str) -> bool| {
            let mut variables: BTreeMap<OsString, OsString> = (user.keys_str())
                .filter(|name| valid_env_name(name) && is_visible(name))
                .filter_map(|name| Some((name.into(), user.get_env_os(name)?.to_owned())))
                .collect();
            variables.insert(SEARCH_PATH.into(), path.to_owned());
            let (name, value) = SHELL;
            variables.entry(name.into()).or_insert_with(|| value.into());
            Selected {
                lookup: Arc::new(Env::from_map_os(variables.clone().into_iter().collect())),
                variables: Arc::new(variables),
            }
        };
        let is_visible = |name: &str| {
            [
                &TOOLS[..],
                &COMPILER_ENVIRONMENT,
                &STANDARD_LIBRARY,
                &TEMPORARY_DIRECTORY,
            ]
            .iter()
            .any(|names| names.contains(&name))
                || selection.pass.iter().any(|pattern| pattern.matches(name))
        };
        Self {
            compiler: select(&selection.path, &is_visible),
            workspace_wrapper: select(&selection.path, &|name| {
                is_visible(name) || name.starts_with(CLIPPY)
            }),
            build_script: select(&selection.script_path, &|name| {
                is_visible(name) || (selection.script_pass.iter()).any(|p| p.matches(name))
            }),
            script_disable_io_uring: selection.script_disable_io_uring,
            requested: Mutex::default(),
            user,
        }
    }

    fn selected(&self, recipient: Recipient) -> &Selected {
        match recipient {
            Recipient::Compiler => &self.compiler,
            Recipient::WorkspaceWrapper => &self.workspace_wrapper,
            Recipient::BuildScript => &self.build_script,
        }
    }
}
