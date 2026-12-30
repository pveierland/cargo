//! Resolve an explicit destination before scheduling any provider work.
//!
//! Cargo merges config lists across files. Check the origin of every
//! argument, even when the executable and provider name are trusted.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};

use crate::config::{Definition, Scope, Value};
use crate::workspace::{PackageId, PackageIdSpec, PackageIdSpecQuery};
use crate::{CargoResult, GlobalContext};

pub(crate) enum Destination {
    Directory(PathBuf),
    Service {
        endpoint: PathBuf,
        command: Option<Command>,
    },
}

fn trusted(gctx: &GlobalContext, definition: &Definition) -> bool {
    match definition.scope() {
        Scope::Environment | Scope::Cli => true,
        Scope::Path => definition.origin().as_path().is_some_and(|path| {
            path.parent() == Some(gctx.cargo_home().as_path_unlocked())
                && matches!(
                    path.file_name().and_then(|s| s.to_str()),
                    Some("config" | "config.toml")
                )
        }),
        _ => false,
    }
}

fn setting(gctx: &GlobalContext, key: &[&str]) -> CargoResult<Option<String>> {
    let Some(value) = gctx.get_string(key)? else {
        return Ok(None);
    };
    ensure!(
        trusted(gctx, &value.definition),
        "{} must be configured by the user",
        key.join(".")
    );
    Ok(Some(value.val))
}

/// A script or macro may link native inputs that rustc does not list in
/// dep-info. Only the user can vouch for their immutable environment.
pub(crate) fn host_link_id(gctx: &GlobalContext) -> CargoResult<Option<String>> {
    identity(gctx, "build-cache-host-link-id")
}

/// A project cannot opt into moving the native build tree into a layout.
#[cfg(target_os = "linux")]
pub(crate) fn check_native_mount(gctx: &GlobalContext) -> CargoResult<()> {
    let setting = gctx.get::<Value<bool>>(["virtual-paths", "native-folders"])?;
    ensure!(
        setting.val && trusted(gctx, &setting.definition),
        "virtual-paths.native-folders must be configured by the user"
    );
    Ok(())
}

/// Which eligible native producers may start in permanent output folders.
#[derive(Default)]
pub(crate) enum NativeFolders {
    #[default]
    Disabled,
    All,
    Packages(Vec<PackageIdSpec>),
}

impl NativeFolders {
    pub(crate) fn enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub(crate) fn selects(&self, id: PackageId) -> bool {
        match self {
            Self::Disabled => false,
            Self::All => true,
            Self::Packages(specs) => specs.iter().any(|spec| spec.matches(id)),
        }
    }
}

/// Parse user selections once. Cargo merges lists, so check the origin
/// of the list itself (even when empty) and of every individual entry.
fn user_packages(gctx: &GlobalContext, key: &str) -> CargoResult<Option<Vec<PackageIdSpec>>> {
    let Some(packages) = gctx.get::<Option<Value<Vec<Value<String>>>>>(["storage", key])? else {
        return Ok(None);
    };
    ensure!(
        trusted(gctx, &packages.definition)
            && packages.val.iter().all(|v| trusted(gctx, &v.definition)),
        "storage.{key} must be configured by the user"
    );
    let mut specs = Vec::with_capacity(packages.val.len());
    for entry in packages.val {
        let spec = entry.val;
        specs.push(PackageIdSpec::parse(&spec).with_context(|| {
            format!("invalid package ID specification `{spec}` in storage.{key}")
        })?);
    }
    Ok(Some(specs))
}

/// Packages the user keeps private in addition to workspace exclusions.
pub(crate) fn local_packages(gctx: &GlobalContext) -> CargoResult<Vec<PackageIdSpec>> {
    Ok(user_packages(gctx, "build-cache-local-packages")?.unwrap_or_default())
}

/// Only the user can move a script's first run outside the build tree.
pub(crate) fn native_folders(gctx: &GlobalContext) -> CargoResult<NativeFolders> {
    let enabled = gctx.get::<Option<Value<bool>>>(["storage", "build-cache-native-folders"])?;
    if let Some(value) = &enabled {
        ensure!(
            trusted(gctx, &value.definition),
            "storage.build-cache-native-folders must be configured by the user"
        );
        if !value.val {
            return Ok(NativeFolders::Disabled);
        }
    }
    let selection = match user_packages(gctx, "build-cache-native-packages")? {
        Some(specs) if specs.is_empty() => return Ok(NativeFolders::Disabled),
        Some(specs) => NativeFolders::Packages(specs),
        None if enabled.is_some() => NativeFolders::All,
        None => return Ok(NativeFolders::Disabled),
    };
    // A nested Cargo can inherit the namespace without adopting its
    // layout. Its apparent record path cannot pin host storage.
    #[cfg(target_os = "linux")]
    if gctx
        .virtual_paths
        .as_ref()
        .is_none_or(|p| p.native().is_none())
        && (super::in_virtual_paths(gctx) || crate::context::VirtualPaths::may_be_mounted())
    {
        return Ok(NativeFolders::Disabled);
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok(selection)
    } else {
        Ok(NativeFolders::Disabled)
    }
}

/// A project must not be able to certify its own procedural macros, or
/// extend a trusted selection with entries from a merged list.
pub(crate) fn macro_contracts(gctx: &GlobalContext) -> CargoResult<Vec<String>> {
    let key = "build-cache-macro-contracts";
    let Some(entries) = gctx.get::<Option<Value<Vec<Value<String>>>>>(["storage", key])? else {
        return Ok(Vec::new());
    };
    ensure!(
        trusted(gctx, &entries.definition)
            && entries
                .val
                .iter()
                .all(|entry| trusted(gctx, &entry.definition)),
        "storage.{key} must be configured by the user"
    );
    Ok(entries.val.into_iter().map(|entry| entry.val).collect())
}

/// Selecting the trust model for native tools is a user decision.
pub(crate) fn observe_links(gctx: &GlobalContext) -> CargoResult<bool> {
    let key = "build-cache-observe-links";
    let enabled = match gctx.get::<Option<Value<bool>>>(["storage", key])? {
        Some(value) => {
            ensure!(
                trusted(gctx, &value.definition),
                "storage.{key} must be configured by the user"
            );
            value.val
        }
        // A launcher default must not override a user's configuration.
        None => gctx.get_env("__CARGO_CASITA_OBSERVE_LINKS").ok() == Some("1"),
    };
    Ok(enabled && cfg!(all(target_os = "linux", target_arch = "x86_64")))
}

/// The budget also opts into executing eligible compilers in a private
/// mount namespace. A project cannot enable this for its users.
pub(crate) fn seed_budget(gctx: &GlobalContext) -> CargoResult<Option<u64>> {
    let Some(value) = gctx.get::<Option<Value<u64>>>(["storage", "build-cache-seed-bytes"])? else {
        return Ok(None);
    };
    ensure!(
        trusted(gctx, &value.definition),
        "storage.build-cache-seed-bytes must be configured by the user"
    );
    Ok((value.val > 0).then_some(value.val))
}

/// The variables that compilers and build scripts can see.
pub(crate) enum EnvironmentSelection {
    /// Inherit the caller's environment and additionally compare these names.
    Open(OpenSelection),
    Closed(ClosedSelection),
}

#[derive(Debug, Default)]
pub(crate) struct OpenSelection {
    pub(crate) tracked: Vec<String>,
    pub(crate) program_only: BTreeSet<String>,
    pub(crate) test_only: BTreeSet<String>,
}

pub(crate) struct ClosedSelection {
    pub(crate) path: OsString,
    pub(crate) pass: Vec<EnvironmentPattern>,
    /// Starts with the directories in `path`.
    pub(crate) script_path: OsString,
    /// What scripts see in addition to `pass`.
    pub(crate) script_pass: Vec<EnvironmentPattern>,
    /// Request normal, observable system calls from native build tools.
    pub(crate) script_disable_io_uring: bool,
}

/// The name of a variable, or the start of several names.
pub(crate) enum EnvironmentPattern {
    Name(String),
    Prefix(String),
}

impl EnvironmentPattern {
    fn parse(text: &str) -> Option<Self> {
        let is_name =
            |name: &str| (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        match text.strip_suffix('*') {
            Some(prefix) if is_name(prefix) => Some(Self::Prefix(prefix.to_owned())),
            None if !text.is_empty() && is_name(text) => Some(Self::Name(text.to_owned())),
            _ => None,
        }
    }

    pub(crate) fn matches(&self, name: &str) -> bool {
        match self {
            Self::Name(expected) => name == expected,
            Self::Prefix(prefix) => name.starts_with(prefix),
        }
    }
}

/// A project cannot hide the variables of the user or select other programs.
pub(crate) fn environment_selection(gctx: &GlobalContext) -> CargoResult<EnvironmentSelection> {
    const TABLE: &str = "build-cache-environment";
    let path = |key| -> CargoResult<Option<String>> {
        let path = setting(gctx, &["storage", TABLE, key])?;
        ensure!(
            (path.iter())
                .flat_map(std::env::split_paths)
                .all(|directory| directory.is_absolute()),
            "storage.{TABLE}.{key} needs absolute directories"
        );
        Ok(path)
    };
    let pass = |key| -> CargoResult<Option<Vec<EnvironmentPattern>>> {
        let names = gctx.get::<Option<Vec<Value<String>>>>(["storage", TABLE, key].as_slice())?;
        let parse = |name: Value<String>| {
            ensure!(
                trusted(gctx, &name.definition),
                "storage.{TABLE}.{key} must be configured by the user"
            );
            EnvironmentPattern::parse(&name.val).ok_or_else(|| {
                anyhow::format_err!("invalid name `{}` in storage.{TABLE}.{key}", name.val)
            })
        };
        names
            .map(|names| names.into_iter().map(parse).collect())
            .transpose()
    };
    let exact = |key| -> CargoResult<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for pattern in pass(key)?.unwrap_or_default() {
            match pattern {
                EnvironmentPattern::Name(name) => {
                    names.insert(name);
                }
                EnvironmentPattern::Prefix(prefix) => {
                    anyhow::bail!("invalid name `{prefix}*` in storage.{TABLE}.{key}")
                }
            }
        }
        ensure!(
            names.is_empty() || cfg!(unix),
            "storage.{TABLE}.{key} is not supported on this platform"
        );
        Ok(names)
    };
    let tracked = exact("track")?;
    let program_only = exact("program-only")?;
    let test_only = exact("test-only")?;
    if let Some(name) = program_only.intersection(&test_only).next() {
        bail!("`{name}` cannot be both program-only and test-only in storage.{TABLE}");
    }
    let programs = path("path")?;
    let script_programs = path("script-path")?;
    let variables = pass("pass")?;
    let script_variables = pass("script-pass")?;
    let disable =
        gctx.get::<Option<Value<bool>>>(["storage", TABLE, "script-disable-io-uring"].as_slice())?;
    if let Some(value) = &disable {
        ensure!(
            trusted(gctx, &value.definition),
            "storage.{TABLE}.script-disable-io-uring must be configured by the user"
        );
        ensure!(
            !value.val || cfg!(all(target_os = "linux", target_arch = "x86_64")),
            "storage.{TABLE}.script-disable-io-uring requires x86-64 Linux"
        );
    }
    let Some(programs) = programs else {
        for (key, is_set) in [
            ("pass", variables.is_some()),
            ("script-path", script_programs.is_some()),
            ("script-pass", script_variables.is_some()),
            ("script-disable-io-uring", disable.is_some()),
        ] {
            ensure!(!is_set, "storage.{TABLE}.{key} needs a `path` for programs");
        }
        return Ok(EnvironmentSelection::Open(OpenSelection {
            tracked: tracked.into_iter().collect(),
            program_only,
            test_only,
        }));
    };
    ensure!(
        program_only.is_empty() && test_only.is_empty(),
        "storage.{TABLE}.program-only and test-only cannot be combined with `path`"
    );
    ensure!(
        tracked.is_empty(),
        "storage.{TABLE}.track cannot be combined with `path`"
    );
    ensure!(
        cfg!(unix),
        "storage.{TABLE} is not supported on this platform"
    );
    let directories = [Some(&programs), script_programs.as_ref()];
    let script_path = std::env::join_paths(
        (directories.iter())
            .flatten()
            .flat_map(std::env::split_paths),
    )?;
    Ok(EnvironmentSelection::Closed(ClosedSelection {
        path: programs.into(),
        pass: variables.unwrap_or_default(),
        script_path,
        script_pass: script_variables.unwrap_or_default(),
        script_disable_io_uring: disable.is_some_and(|value| value.val),
    }))
}

/// The store of Nix, which never changes an entry after creating it.
const NIX_STORE: &str = "/nix/store";

/// Directories whose entries never change. A wrong claim makes Cargo reuse
/// stale results, so a project cannot make it for the user.
pub(crate) fn immutable_roots(gctx: &GlobalContext) -> CargoResult<Vec<PathBuf>> {
    let roots = gctx.get::<Option<Vec<Value<String>>>>(["storage", "immutable-roots"])?;
    let Some(roots) = roots else {
        return Ok(if cfg!(unix) {
            vec![PathBuf::from(NIX_STORE)]
        } else {
            Vec::new()
        });
    };
    (roots.into_iter())
        .map(|root| {
            ensure!(
                trusted(gctx, &root.definition),
                "storage.immutable-roots must be configured by the user"
            );
            let root = PathBuf::from(root.val);
            ensure!(
                root.is_absolute(),
                "storage.immutable-roots needs absolute paths"
            );
            Ok(root)
        })
        .collect()
}

fn identity(gctx: &GlobalContext, key: &str) -> CargoResult<Option<String>> {
    let id = setting(gctx, &["storage", key])?;
    ensure!(
        id.as_ref().is_none_or(|value| !value.trim().is_empty()),
        "storage.{key} cannot be empty"
    );
    Ok(id)
}

fn path(gctx: &GlobalContext, key: &[&str]) -> CargoResult<Option<PathBuf>> {
    let Some(value) = setting(gctx, key)? else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    ensure!(
        path.is_absolute(),
        "{} needs an absolute path",
        key.join(".")
    );
    Ok(Some(path))
}

/// A project cannot redirect pack traffic to another socket.
#[cfg(target_os = "linux")]
pub(super) fn sealed_packs(gctx: &GlobalContext) -> CargoResult<bool> {
    let Some(value) = gctx.get::<Option<Value<bool>>>(["storage", "sealed-packs"])? else {
        return Ok(false);
    };
    ensure!(
        trusted(gctx, &value.definition),
        "storage.sealed-packs must be configured by the user"
    );
    Ok(value.val)
}

/// A project cannot change how long a caller waits for a storage service.
pub(super) fn timeout(
    gctx: &GlobalContext,
    key: &str,
    default: Duration,
    maximum_ms: u32,
) -> CargoResult<Duration> {
    let Some(ms) = gctx.get::<Option<Value<u32>>>(["storage", key])? else {
        return Ok(default);
    };
    ensure!(
        trusted(gctx, &ms.definition),
        "storage.{key} must be configured by the user"
    );
    ensure!(
        (1..=maximum_ms).contains(&ms.val),
        "storage.{key} must be between 1 and {maximum_ms} milliseconds"
    );
    Ok(Duration::from_millis(ms.val.into()))
}

/// A workspace cannot force callers to wait for a remote publication.
pub(crate) fn publication_wait(gctx: &GlobalContext) -> CargoResult<Option<std::time::Duration>> {
    let Some(seconds) = gctx.get::<Option<Value<u32>>>(["storage", "build-cache-wait"])? else {
        return Ok(None);
    };
    ensure!(
        trusted(gctx, &seconds.definition),
        "storage.build-cache-wait must be configured by the user"
    );
    ensure!(
        (1..=300).contains(&seconds.val),
        "storage.build-cache-wait must be between 1 and 300 seconds"
    );
    Ok(Some(std::time::Duration::from_secs(seconds.val.into())))
}

fn command(gctx: &GlobalContext, name: &str) -> CargoResult<Option<Command>> {
    let Some(args) =
        gctx.get::<Option<Vec<Value<String>>>>(["storage", "providers", name, "command"])?
    else {
        return Ok(None);
    };
    ensure!(
        args.iter()
            .all(|arg| trusted(gctx, &arg.definition)
                && arg.definition.scope() != Scope::Environment),
        "storage provider command must be configured by the user in a file or on the command line"
    );
    let Some((program, args)) = args.split_first() else {
        bail!("empty storage provider command")
    };
    let program = PathBuf::from(&program.val);
    ensure!(
        program.is_absolute(),
        "storage provider command needs an absolute path"
    );
    let mut command = Command::new(program);
    command.args(args.iter().map(|arg| &arg.val));
    Ok(Some(command))
}

impl Destination {
    pub(crate) fn configured(gctx: &GlobalContext) -> CargoResult<Option<Self>> {
        let dir = path(gctx, &["storage", "dir"])?;
        let endpoint = path(gctx, &["storage", "endpoint"])?;
        let provider = setting(gctx, &["storage", "provider"])?;
        let Some(name) = provider else {
            return Ok(match (dir, endpoint) {
                (Some(_), Some(_)) => {
                    bail!("configure only one of storage.dir and storage.endpoint")
                }
                (Some(dir), None) => Some(Destination::Directory(dir)),
                (None, Some(endpoint)) => Some(Destination::Service {
                    endpoint,
                    command: None,
                }),
                (None, None) => None,
            });
        };
        ensure!(
            dir.is_none() && endpoint.is_none(),
            "storage.provider conflicts with storage.dir and storage.endpoint"
        );
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid storage provider name"
        );
        let dir = path(gctx, &["storage", "providers", &name, "dir"])?;
        let endpoint = path(gctx, &["storage", "providers", &name, "endpoint"])?;
        let command = command(gctx, &name)?;
        match (dir, endpoint, command) {
            (Some(dir), None, None) => Ok(Some(Destination::Directory(dir))),
            (None, Some(endpoint), command) => Ok(Some(Destination::Service { endpoint, command })),
            _ => bail!(
                "storage provider `{name}` needs either a directory or an endpoint with an optional command"
            ),
        }
    }
}

pub(crate) fn history_settings(
    gctx: &GlobalContext,
) -> CargoResult<Option<super::super::analysis::Settings>> {
    let Some(enabled) = gctx.get::<Option<Value<bool>>>(["storage", "history"])? else {
        return Ok(None);
    };
    if !enabled.val {
        return Ok(None);
    }
    ensure!(
        trusted(gctx, &enabled.definition),
        "storage.history must be configured by the user"
    );
    fn limit(gctx: &GlobalContext, key: &str, default: u32) -> CargoResult<u32> {
        let Some(value) = gctx.get::<Option<Value<u32>>>(["storage", key])? else {
            return Ok(default);
        };
        ensure!(
            trusted(gctx, &value.definition) && value.val > 0,
            "storage.{key} must be a positive integer configured by the user"
        );
        Ok(value.val)
    }
    Ok(Some(super::super::analysis::Settings {
        project: history_project(gctx)?,
        days: limit(gctx, "history-max-days", 30)?,
        mib: limit(gctx, "history-max-mib", 128)?,
    }))
}

pub(crate) fn history_project(gctx: &GlobalContext) -> CargoResult<Option<String>> {
    let project = setting(gctx, &["storage", "history-project"])?;
    if let Some(name) = &project {
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
            "storage.history-project must be a short project name"
        );
    }
    Ok(project)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use cargo_util_terminal::Shell;

    #[test]
    fn immutable_roots_default() {
        let roots = |file: Option<&str>, variable: Option<&str>| {
            let home = tempfile::tempdir().unwrap();
            if let Some(contents) = file {
                std::fs::write(home.path().join("config.toml"), contents).unwrap();
            }
            let mut gctx = GlobalContext::new(Shell::new(), home.path().into(), home.path().into());
            gctx.set_search_stop_path(home.path());
            let env = variable.map(|value| ("CARGO_STORAGE_IMMUTABLE_ROOTS".into(), value.into()));
            gctx.set_env(env.into_iter().collect());
            immutable_roots(&gctx).unwrap()
        };
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(roots(None, None), paths(&[NIX_STORE]));
        // Another value replaces the default.
        let disabled = "[storage]\nimmutable-roots = []";
        assert_eq!(roots(Some(disabled), None), paths(&[]));
        assert_eq!(roots(None, Some("")), paths(&[]));
        let other = "[storage]\nimmutable-roots = ['/gnu/store']";
        assert_eq!(roots(Some(other), None), paths(&["/gnu/store"]));
        assert_eq!(roots(None, Some("/a /b")), paths(&["/a", "/b"]));
    }
}
