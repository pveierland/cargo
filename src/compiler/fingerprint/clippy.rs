//! Clippy's dep-info can name the file it loaded, but a nearer config or
//! a second spelling in the same directory can change its diagnostics.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use cargo_util::ProcessBuilder;
use cargo_util::collections::HashMap;
use serde::{Deserialize, Serialize};

use super::{BuildRunner, Fingerprint, LocalFingerprint, PreviousRun, Unit};
use crate::util::{self, StableHasher, path_args};

pub(in crate::compiler) fn enabled(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    let bcx = runner.bcx;
    let driver = Some(OsStr::new("clippy-driver"));
    if bcx
        .rustc()
        .workspace_wrapper
        .as_deref()
        .and_then(Path::file_stem)
        != driver
        || !bcx.ws.is_member(&unit.pkg)
        || unit.mode.is_doc()
        || unit.mode.is_doc_scrape()
    {
        return false;
    }
    // The fix proxy forwards the workspace wrapper from the environment.
    if runner.is_primary_package(unit) && bcx.build_config.primary_unit_rustc.is_some() {
        return bcx
            .gctx
            .get_env_os("RUSTC_WORKSPACE_WRAPPER")
            .and_then(|wrapper| Path::new(wrapper).file_stem())
            == driver;
    }
    true
}

pub(super) enum Phase {
    Planning,
    Admission,
}

/// Inspection and publication failures must never validate one another.
#[derive(Clone, Debug, Deserialize, Serialize, Hash, PartialEq, Eq)]
pub(super) enum Discovery {
    Known {
        digest: u64,
        selected: Option<String>,
    },
    Unverified,
    Unavailable,
}

impl Discovery {
    pub(super) fn changed_path(&self, previous: &Self) -> Option<String> {
        match (self, previous) {
            (Self::Known { selected, .. }, Self::Known { selected: old, .. }) => {
                selected.as_ref().or(old.as_ref()).cloned()
            }
            _ => None,
        }
    }
}

/// Like the mtime cache, share observations while planning, before any
/// jobs start. Only ordinary workspace commands share a wrapper
/// environment. The manifest directory and relative cwd remain per unit.
pub(in crate::compiler) struct Planning {
    configured: Option<OsString>,
    workspace: PathBuf,
    /// Completed searches starting at canonical directories, including
    /// searches that reached the filesystem root without finding a file.
    directories: HashMap<PathBuf, Selection>,
}

#[derive(Clone, Default)]
struct Selection {
    digest: u64,
    selected: Option<String>,
}

pub(super) fn plan(runner: &mut BuildRunner<'_, '_>, unit: &Unit) -> Option<Discovery> {
    if runner.bcx.build_config.primary_unit_rustc.is_some()
        || runner.find_build_script_units(unit).is_some()
    {
        return inspect(runner, unit, Phase::Planning);
    }
    let workspace = runner.bcx.ws.root();
    if runner.clippy_plan.is_none() {
        let cmd = runner
            .compilation
            .rustc_process(unit, runner.is_primary_package(unit), true)
            .ok()?;
        runner.clippy_plan = Some(Box::new(Planning {
            configured: cmd.get_env("CLIPPY_CONF_DIR"),
            workspace: workspace.canonicalize().ok()?,
            directories: HashMap::default(),
        }));
    }
    let plan = runner.clippy_plan.as_mut()?;
    // Compilation::fill_env supplies the package root for CARGO_MANIFEST_DIR.
    // path_args can choose a different cwd even within a single workspace.
    let start = search_start(
        &path_args(runner.bcx.ws, unit).1,
        plan.configured.as_deref(),
        Some(unit.pkg.root().as_os_str()),
    )?;
    search(
        &start,
        workspace,
        &plan.workspace,
        Some(&mut plan.directories),
    )
}

/// During initial inspection we have the previous directives. At admission
/// under a new lock, only the finished dependencies' outputs are authoritative.
pub(super) fn inspect(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    phase: Phase,
) -> Option<Discovery> {
    let mut cmd = runner
        .compilation
        .rustc_process(unit, runner.is_primary_package(unit), true)
        .ok()?;
    cmd.cwd(path_args(runner.bcx.ws, unit).1);
    if let Some(scripts) = runner.find_build_script_units(unit) {
        let outputs = runner.build_script_outputs.lock().unwrap();
        for script in scripts {
            let output = match (&phase, runner.previous_runs.get(&script)) {
                (Phase::Planning, Some(PreviousRun::Observed(Ok(output)))) => output,
                (Phase::Planning, Some(PreviousRun::Overridden)) | (Phase::Admission, _) => {
                    outputs.get(runner.get_run_build_script_metadata(&script))?
                }
                _ => return None,
            };
            for (key, value) in &output.env {
                if matches!(key.as_str(), "CLIPPY_CONF_DIR" | "CARGO_MANIFEST_DIR") {
                    cmd.env(key, value);
                }
            }
        }
    }
    discover(&cmd, runner.bcx.ws.root())
}

fn search_start(
    cwd: &Path,
    configured: Option<&OsStr>,
    manifest: Option<&OsStr>,
) -> Option<PathBuf> {
    Some(cwd.join(configured.or(manifest)?))
}

fn discover(cmd: &ProcessBuilder, workspace: &Path) -> Option<Discovery> {
    let start = search_start(
        cmd.get_cwd()?,
        cmd.get_env("CLIPPY_CONF_DIR").as_deref(),
        cmd.get_env("CARGO_MANIFEST_DIR").as_deref(),
    )?;
    search(&start, workspace, &workspace.canonicalize().ok()?, None)
}

fn relative<'a>(path: &'a Path, workspace: &Path) -> &'a Path {
    path.strip_prefix(workspace).unwrap_or(path)
}

fn search(
    start: &Path,
    workspace: &Path,
    real_workspace: &Path,
    directories: Option<&mut HashMap<PathBuf, Selection>>,
) -> Option<Discovery> {
    // Resolve before ascending, including relative paths through symlinks.
    // Use the compiler's namespace even when virtual paths are active.
    let root = start.canonicalize().ok()?;
    let mut hash = StableHasher::new();
    relative(start, workspace).hash(&mut hash);
    relative(&root, real_workspace).hash(&mut hash);
    let mut remember = Vec::new();
    let mut selection = Selection::default();
    let sibling_root = root.parent();
    for parent in root.ancestors() {
        if let Some(cached) = directories.as_ref().and_then(|map| map.get(parent)) {
            selection = cached.clone();
            break;
        }
        selection = inspect_directory(parent, real_workspace)?;
        // Save the result at common starting points. Retaining every
        // empty prefix would cost quadratic space for a deep directory.
        if directories.is_some()
            && (parent == root
                || Some(parent) == sibling_root
                || parent == real_workspace
                || selection.selected.is_some())
        {
            remember.push(parent);
        }
        if selection.selected.is_some() {
            break;
        }
    }
    // Only a completed search can establish absence for a whole chain.
    if let Some(map) = directories {
        for parent in remember {
            map.insert(parent.to_owned(), selection.clone());
        }
    }
    if selection.selected.is_some() {
        selection.digest.hash(&mut hash);
    }
    Some(Discovery::Known {
        digest: Hasher::finish(&hash),
        selected: selection.selected,
    })
}

fn inspect_directory(parent: &Path, real_workspace: &Path) -> Option<Selection> {
    let mut hash = StableHasher::new();
    let mut selected = None;
    for name in [".clippy.toml", "clippy.toml"] {
        let path = parent.join(name);
        match fs::metadata(&path) {
            // A canonical CLIPPY_CONF_DIR can itself be a file. Clippy
            // skips its nonexistent children and continues at its parent.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                continue;
            }
            Ok(meta) if meta.is_dir() => continue,
            Ok(meta) if meta.is_file() || selected.is_some() => {}
            _ => return None,
        }
        let location = relative(&path, real_workspace);
        location.hash(&mut hash);
        let target = path.canonicalize().ok()?;
        relative(&target, real_workspace).hash(&mut hash);
        // Only the first config supplies contents. The other name can
        // change Clippy's warning, including the resolved target.
        if selected.is_some() {
            continue;
        }
        // A retargeted link or a newly readable file can have an old mtime.
        let file = open_config(&target)?;
        util::hex::hash_u64_file(&file).ok()?.hash(&mut hash);
        selected = Some(if location.is_absolute() {
            format!("(outside workspace)/{name}")
        } else {
            location
                .to_str()
                .filter(|s| !s.chars().any(char::is_control))
                .unwrap_or(name)
                .to_owned()
        });
    }
    Some(Selection {
        digest: Hasher::finish(&hash),
        selected,
    })
}

// Prefer reopening a pinned regular inode on Linux, even if the original
// name is replaced. Some sandboxes do not mount procfs.
#[cfg(target_os = "linux")]
fn open_config(target: &Path) -> Option<File> {
    open_pinned(target, Path::new("/proc/self/fd"))
}

#[cfg(target_os = "linux")]
fn open_pinned(target: &Path, descriptors: &Path) -> Option<File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let pin = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(target)
        .ok()?;
    let pinned = pin.metadata().ok()?;
    if !pinned.is_file() {
        return None;
    }
    let same = |m: &fs::Metadata| m.dev() == pinned.dev() && m.ino() == pinned.ino();
    let file = match File::open(descriptors.join(pin.as_raw_fd().to_string())) {
        Ok(file) => file,
        Err(_) => return open_checked(target, same),
    };
    same(&file.metadata().ok()?).then_some(file)
}

#[cfg(not(target_os = "linux"))]
fn open_config(target: &Path) -> Option<File> {
    open_checked(target, |_| true)
}

// Reject special files before opening and recheck before reading. As with
// other path-based opens a concurrent replacement can race the first check.
fn open_checked(target: &Path, matches: impl Fn(&fs::Metadata) -> bool) -> Option<File> {
    let meta = target.symlink_metadata().ok()?;
    if !meta.is_file() || !matches(&meta) {
        return None;
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        #[cfg(target_os = "linux")]
        let flags = flags | libc::O_NOCTTY;
        options.custom_flags(flags);
    }
    let file = options.open(target).ok()?;
    let opened = file.metadata().ok()?;
    (opened.is_file() && matches(&opened)).then_some(file)
}

pub(super) fn set(local: &mut Vec<LocalFingerprint>, value: Discovery) {
    local.retain(|item| !matches!(item, LocalFingerprint::ClippyConfig(_)));
    local.push(LocalFingerprint::ClippyConfig(value));
}

/// Build scripts can choose a different directory after inspection. Record
/// the actual pre-invocation result before a dependent can use this fingerprint.
/// Unknown discoveries must never match a subsequent inspection.
pub(in crate::compiler) fn record(
    fingerprint: &Fingerprint,
    cmd: &ProcessBuilder,
    workspace: &Path,
) {
    let value = discover(cmd, workspace).unwrap_or(Discovery::Unavailable);
    set(&mut fingerprint.local.lock().unwrap(), value);
    fingerprint.clear_memoized();
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn clippy_config_without_procfs() {
    use std::io::Read;

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("clippy.toml");
    let missing = dir.path().join("missing");
    fs::write(&target, "# config").unwrap();
    let mut contents = String::new();
    open_pinned(&target, &missing)
        .unwrap()
        .read_to_string(&mut contents)
        .unwrap();
    assert_eq!(contents, "# config");
    assert!(open_pinned(Path::new("/dev/null"), &missing).is_none());
}

#[cfg(all(test, unix))]
#[test]
fn clippy_config_planning_observations() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ancestor = dir.path().canonicalize().unwrap();
    let workspace = ancestor.join("workspace");
    let alias = workspace.join("alias");
    let first = workspace.join("nested/empty/ancestors/first");
    let second = workspace.join("second");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir(&second).unwrap();
    fs::write(ancestor.join("clippy.toml"), "").unwrap();
    symlink(&first, &alias).unwrap();
    let mut directories = HashMap::default();
    let lookup = |cache: Option<&mut HashMap<PathBuf, Selection>>| {
        search(&alias, &workspace, &workspace, cache).unwrap()
    };
    let original = lookup(Some(&mut directories));
    assert_eq!(original, lookup(None));
    // The search above an empty workspace is shared without retaining
    // every intermediate prefix of the member's path.
    assert_eq!(directories.len(), 4);
    assert!(directories[&workspace].selected.is_some());
    assert!(directories[first.parent().unwrap()].selected.is_some());
    fs::remove_file(&alias).unwrap();
    symlink(&second, &alias).unwrap();
    let changed = lookup(Some(&mut directories));
    assert_ne!(original, changed);
    assert_eq!(changed, lookup(None));
    assert_eq!(directories.len(), 5);

    // Admission and compiler invocation must see changes after planning,
    // including edits to a shared file and new configs below it.
    fs::write(ancestor.join("clippy.toml"), "# changed").unwrap();
    let edited = lookup(None);
    assert_ne!(changed, edited);
    fs::write(second.join(".clippy.toml"), "").unwrap();
    assert_ne!(edited, lookup(None));
}
