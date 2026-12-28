//! The variables that compilers and build scripts inherit.
//!
//! By default they inherit every variable of the user. A program can read any
//! of them without Cargo noticing, and most of them differ between shells
//! without a reason. The user can select the variables that matter instead.
//! Compilers and build scripts then see nothing else, so the build cache can
//! compare everything that they see.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use cargo_util::{ProcessBuilder, paths};
use cargo_util_terminal::report::{Group, Level};
use regex::Regex;

use crate::config::Env;
use crate::shared_storage::build_cache::environment::{
    COMPILER_ENVIRONMENT, SEARCH_PATH, STANDARD_LIBRARY, TEMPORARY_DIRECTORY,
};
use crate::shared_storage::build_cache::valid_env_name;
use crate::shared_storage::tier::{EnvironmentSelection, environment_selection};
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
    Open(Arc<Env>),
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

impl BuildEnvironment {
    pub(crate) fn new(gctx: &GlobalContext) -> CargoResult<Self> {
        let user = gctx.env_snapshot();
        let selection = if gctx.cli_unstable().build_cache {
            environment_selection(gctx)?
        } else {
            None
        };
        Ok(match selection {
            Some(selection) => Self::Closed(Closed::new(user, &selection)),
            None => Self::Open(user),
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        matches!(self, Self::Closed(_))
    }

    pub(crate) fn script_disable_io_uring(&self) -> bool {
        matches!(self, Self::Closed(closed) if closed.script_disable_io_uring)
    }

    /// The variables that a process can inherit.
    pub(crate) fn variables(&self, recipient: Recipient) -> &Arc<Env> {
        match self {
            Self::Open(user) => user,
            Self::Closed(closed) => &closed.selected(recipient).lookup,
        }
    }

    /// Return the directories in which the dynamic linker looks for libraries.
    pub(crate) fn dylib_path(&self, recipient: Recipient) -> Vec<PathBuf> {
        match self {
            Self::Open(_) => paths::dylib_path(),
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
    fn new(user: Arc<Env>, selection: &EnvironmentSelection) -> Self {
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
