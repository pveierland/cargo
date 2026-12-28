//! Plan input trees on the host before entering the namespace. A mount's
//! name is part of compiler identity. Its snapshot ID is only a content key.
use super::{InputPolicy, Mount, Role, VirtualPaths};
use crate::shared_storage::snapshot;
use crate::workspace::Workspace;
use crate::{CargoResult, GlobalContext};
use anyhow::{Context as _, ensure};
use cargo_util::paths;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[derive(Default, Deserialize, Hash)]
#[serde(default, rename_all = "kebab-case")]
pub(super) struct Options {
    pub root: Option<PathBuf>,
    pub commands: Option<Vec<String>>,
    pub seed_budget: Option<u64>,
    pub restricted: bool,
    pub snapshot: bool,
    pub ephemeral: bool,
    memory_budget: u64,
    source_id: Option<String>,
    pub discover: Option<bool>,
    inputs: BTreeMap<String, PathBuf>,
    live: BTreeMap<String, PathBuf>,
    immutable: BTreeMap<String, PathBuf>,
    exclude: Vec<PathBuf>,
    snapshots: BTreeMap<String, String>,
}

impl Options {
    pub fn load(gctx: &GlobalContext) -> CargoResult<Self> {
        let mut options = gctx
            .get::<Option<Self>>(["virtual-paths"])?
            .unwrap_or_default();
        if options.source_id.is_some() {
            // Graph replay supplies pins in place of the producer's local
            // paths, including those in a captured .cargo/config.toml.
            options.snapshot = true;
            options.discover = Some(false);
            options.inputs.clear();
            options.live.clear();
            options.immutable.clear();
            options.exclude.clear();
            options.commands = None;
        }
        ensure!(
            !options.restricted || options.live.is_empty(),
            "restricted virtual builds cannot use live external inputs"
        );
        for item in &options.exclude {
            ensure!(
                item.file_name().is_some()
                    && item.components().all(|c| matches!(c, Component::Normal(_))),
                "virtual-paths.exclude must contain relative paths without parent traversal"
            );
        }
        Ok(options)
    }

    pub(super) fn exclusions(&self, source: &Path) -> impl Iterator<Item = PathBuf> {
        self.exclude.iter().map(|item| source.join(item))
    }
}

#[derive(Default)]
pub(super) struct Leases {
    projections: Vec<snapshot::Projection>,
    stages: Vec<super::launch::Stage>,
}

/// Charge the entire tree, allowing for a partial page and metadata per
/// entry. Require headroom for other users. This is an admission budget,
/// not an OS memory limit. A concurrent allocation can still force retry.
#[allow(clippy::unnecessary_cast, reason = "statvfs fields vary by target")]
fn memory_stage(tree: &snapshot::Captured, budget: u64) -> Option<(super::launch::Stage, u64)> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::PermissionsExt as _;

    if budget == 0 || tree.bytes > budget {
        return None;
    }
    let dir = tempfile::Builder::new()
        .prefix("cargo-vfs-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/dev/shm")
        .ok()?;
    let fd = std::fs::File::open(dir.path()).ok()?;
    let mut info = std::mem::MaybeUninit::uninit();
    let mut mount = std::mem::MaybeUninit::uninit();
    // SAFETY: fd stays open. Both calls initialize their output on success.
    let (info, mount) = unsafe {
        if libc::fstatfs(fd.as_raw_fd(), info.as_mut_ptr()) != 0
            || libc::fstatvfs(fd.as_raw_fd(), mount.as_mut_ptr()) != 0
        {
            return None;
        }
        (info.assume_init(), mount.assume_init())
    };
    if info.f_type as u32 != libc::TMPFS_MAGIC as u32 || mount.f_flag & libc::ST_NOEXEC != 0 {
        return None;
    }
    let pages = (mount.f_frsize as u64).max(4096);
    let cost = tree
        .bytes
        .checked_add((tree.entries as u64 + 2).checked_mul(pages + 4096)?)?;
    let free = (mount.f_bavail as u64).saturating_mul(mount.f_frsize as u64);
    (cost <= budget && cost <= free / 2 && (mount.f_favail as u64) / 2 > tree.entries as u64)
        .then_some((super::launch::Stage(dir), cost))
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub(super) fn excluded(gctx: &GlobalContext, source: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = [".git", ".jj", ".work", ".worktrees", "target"]
        .into_iter()
        .map(|name| source.join(name))
        .collect();
    paths.push(gctx.cargo_home().as_path_unlocked().to_owned());
    paths
}

pub(super) fn validate_root(root: &Path) -> CargoResult<()> {
    ensure!(
        root.parent() == Some(Path::new("/"))
            && matches!(root.components().next_back(), Some(Component::Normal(_)))
            && root
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(valid_name)
            && root.as_os_str() == Path::new("/").join(root.file_name().unwrap()),
        "virtual-paths.root must be a single absolute directory such as /cargo"
    );
    Ok(())
}

impl VirtualPaths {
    pub(super) fn new(options: &Options) -> CargoResult<Self> {
        let root = options.root.clone().unwrap_or_else(|| "/cargo".into());
        validate_root(&root)?;
        Ok(Self {
            root,
            entries: Vec::new(),
            seed_budget: options.seed_budget.filter(|n| *n > 0),
            restricted: options.restricted,
            setup_us: 0,
            session_reused: false,
            preparation: Default::default(),
            options_hash: crate::util::short_hash(options),
            host_locations: Default::default(),
        })
    }

    pub(super) fn add(&mut self, role: Role, host: PathBuf) {
        self.entries.push(Mount {
            policy: InputPolicy::Snapshot,
            role,
            logical: self.root.join(role.directory()),
            host,
            origin: None,
            backing: None,
            snapshot: None,
        });
    }

    pub(super) fn prepare_inputs(
        &mut self,
        ws: &Workspace<'_>,
        options: &Options,
        staging: &Path,
    ) -> CargoResult<Leases> {
        let mut leases = Leases::default();
        let mut budget = options.memory_budget;
        self.plan_inputs(ws, options)?;
        let gctx = ws.gctx();
        let outputs = [
            ws.build_dir().into_path_unlocked(),
            ws.target_dir().into_path_unlocked(),
        ];
        for (i, m) in self.entries.iter_mut().enumerate() {
            if m.role != Role::Input
                && !(m.role == Role::Source && (options.snapshot || options.restricted))
            {
                continue;
            }
            match m.policy {
                InputPolicy::Live => continue,
                InputPolicy::Immutable => {
                    m.snapshot = Some(immutable_identity(gctx, &m.host)?);
                    continue;
                }
                InputPolicy::Snapshot => {}
            }
            let mut skip = excluded(gctx, &m.host);
            if m.role == Role::Source {
                skip.extend(options.exclusions(&m.host));
            }
            skip.extend(outputs.iter().cloned());
            skip.push(staging.to_owned());
            let replay = m.role == Role::Source && options.source_id.is_some();
            let current = if replay {
                options.source_id.as_ref()
            } else {
                m.snapshot.as_ref()
            };
            let mut captured = None;
            let id = match current {
                Some(id) => id.clone(),
                None => {
                    let start = std::time::Instant::now();
                    let id = if options.ephemeral {
                        snapshot::capture_with_options(gctx, &m.host, &skip, false, false).map(
                            |tree| {
                                let id = tree.id.clone();
                                captured = Some(tree);
                                id
                            },
                        )
                    } else {
                        snapshot::describe(&m.host, &skip)
                    }
                    .with_context(|| format!("capturing virtual input {}", m.host.display()))?;
                    self.preparation.capture_us += start.elapsed().as_micros() as u64;
                    id
                }
            };
            let start = std::time::Instant::now();
            if let Some(tree) = captured {
                self.preparation.files += tree.files;
                self.preparation.bytes += tree.bytes;
                let memory = memory_stage(&tree, budget).and_then(|(stage, cost)| {
                    let dest = stage.0.path().join("input");
                    snapshot::materialize(gctx, &id, &dest).ok()?;
                    Some((stage, cost, dest))
                });
                if let Some((stage, cost, dest)) = memory {
                    tracing::debug!(cost, "staged virtual input in tmpfs");
                    budget -= cost;
                    leases.stages.push(stage);
                    m.backing = Some(dest);
                } else {
                    let dest = staging.join(format!("tree-{i}"));
                    snapshot::materialize(gctx, &id, &dest)?;
                    m.backing = Some(dest);
                }
            } else {
                let dest = snapshot::projection_path(gctx, &id);
                if current.is_some() {
                    ensure!(m.host == dest, "replayed source differs from its snapshot");
                } else {
                    m.backing = Some(dest.clone());
                }
                let projection = if current.is_some() {
                    snapshot::materialize_cached(gctx, &id, &dest)?
                } else {
                    snapshot::project(gctx, &id, &dest, &m.host, &skip)?
                };
                self.preparation.reused += usize::from(projection.reused);
                self.preparation.files += projection.files;
                self.preparation.bytes += projection.bytes;
                leases.projections.push(projection);
            }
            self.preparation.projection_us += start.elapsed().as_micros() as u64;
            m.snapshot = Some(id);
        }
        Ok(leases)
    }

    pub(super) fn plan_inputs(&mut self, ws: &Workspace<'_>, options: &Options) -> CargoResult<()> {
        let mut external = BTreeMap::new();
        let source = self.find(Role::Source).unwrap().host.clone();
        for (name, path) in options
            .inputs
            .iter()
            .chain(&options.live)
            .chain(&options.immutable)
        {
            ensure!(valid_name(name), "invalid virtual input name {name:?}");
            let path = paths::normalize_path(&ws.root().join(path));
            ensure!(
                !source.starts_with(&path),
                "input {} contains the workspace",
                path.display()
            );
            ensure!(
                external.insert(name.clone(), path).is_none(),
                "duplicate virtual input {name:?}"
            );
        }
        let mut pinned = BTreeSet::new();
        for name in options.snapshots.keys() {
            ensure!(
                valid_name(name) && name.as_str() != source.file_name().unwrap(),
                "invalid virtual input name {name:?}"
            );
            pinned.insert(source.parent().unwrap().join(name));
        }
        if options.discover.unwrap_or(true) {
            discover(ws, &source, &mut external, &pinned)?;
        }
        let mut roots = pinned;
        for (name, host) in external {
            ensure!(
                !options.snapshots.contains_key(&name) && roots.insert(host.clone()),
                "duplicate virtual input {name:?}"
            );
            let policy = if options.live.contains_key(&name) {
                InputPolicy::Live
            } else if options.immutable.contains_key(&name) {
                InputPolicy::Immutable
            } else {
                InputPolicy::Snapshot
            };
            self.entries.push(Mount {
                policy,
                role: Role::Input,
                logical: self.root.join(Role::Input.directory()).join(name),
                host,
                origin: None,
                snapshot: None,
                backing: None,
            });
        }
        for (name, id) in &options.snapshots {
            let logical = self.root.join(Role::Input.directory()).join(name);
            // An imported object has no checkout. Give editor-facing paths a
            // persistent, verified destination outside the ephemeral namespace.
            ensure!(
                id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid virtual input snapshot ID"
            );
            self.entries.push(Mount {
                policy: InputPolicy::Snapshot,
                role: Role::Input,
                logical,
                host: snapshot::projection_path(ws.gctx(), id),
                origin: Some(source.parent().unwrap().join(name)),
                snapshot: Some(id.clone()),
                backing: None,
            });
        }
        Ok(())
    }
}

/// Trust only the immutable roots selected by the user, just like the
/// compiler cache. Require a complete read-only entry and a closed subtree.
/// A symlink could escape through a different parent in the virtual layout.
fn immutable_identity(gctx: &GlobalContext, path: &Path) -> CargoResult<String> {
    let trusted = crate::shared_storage::tier::immutable_roots(gctx)?;
    let canonical = path.canonicalize()?;
    ensure!(
        path == canonical
            && trusted.iter().any(|root| {
                let Some(root) = root.canonicalize().ok() else {
                    return false;
                };
                let Some(Component::Normal(name)) = canonical
                    .strip_prefix(&root)
                    .ok()
                    .and_then(|p| p.components().next())
                else {
                    return false;
                };
                root.join(name)
                    .symlink_metadata()
                    .is_ok_and(|m| m.permissions().readonly())
            }),
        "virtual immutable inputs require a canonical read-only entry under storage.immutable-roots"
    );
    for entry in walkdir::WalkDir::new(path).follow_root_links(false) {
        let entry = entry?;
        ensure!(
            (entry.file_type().is_file() || entry.file_type().is_dir())
                && entry.metadata()?.permissions().readonly(),
            "virtual immutable inputs require read-only files and directories without symlinks"
        );
    }
    let digest = blake3::hash(canonical.as_os_str().as_encoded_bytes());
    Ok(format!("immutable:{digest}"))
}

/// Start with manifest-declared path dependencies, including the path
/// dependencies of external packages. No arbitrary parent tree is imported.
fn discover(
    ws: &Workspace<'_>,
    source: &Path,
    inputs: &mut BTreeMap<String, PathBuf>,
    pinned: &BTreeSet<PathBuf>,
) -> CargoResult<()> {
    let paths = |ws: &Workspace<'_>| {
        ws.members()
            .flat_map(|p| p.dependencies())
            .filter_map(|d| d.source_id().local_path())
            .collect::<Vec<_>>()
    };
    let mut pending = paths(ws);
    pending.extend(
        ws.root_replace()
            .iter()
            .filter_map(|(_, d)| d.source_id().local_path()),
    );
    pending.extend(
        ws.root_patch()?
            .values()
            .flatten()
            .filter_map(|patch| patch.dep.source_id().local_path()),
    );
    let mut seen = BTreeSet::new();
    let mut covered = BTreeSet::new();
    while let Some(dep) = pending.pop() {
        if dep.starts_with(source)
            || pinned.iter().any(|root| dep.starts_with(root))
            || covered.contains(&dep)
            || !seen.insert(dep.clone())
        {
            continue;
        }
        ensure!(seen.len() <= 256, "too many external virtual dependencies");
        let ext = Workspace::new(&dep.join("Cargo.toml"), ws.gctx())?;
        pending.extend(paths(&ext));
        // All members' dependencies are queued. Avoid reparsing the same
        // external workspace once per selected member.
        covered.extend(
            ext.members()
                .map(|package| package.root())
                .filter(|path| {
                    inputs.values().any(|input| path.starts_with(input))
                        || (!inputs.values().any(|input| dep.starts_with(input))
                            && path.starts_with(ext.root()))
                })
                .map(Path::to_owned),
        );
        if inputs.values().any(|input| dep.starts_with(input)) {
            continue;
        }
        let root = ext.root();
        ensure!(
            !source.starts_with(root) && dep.starts_with(root),
            "external dependency {} needs an explicit virtual-paths.inputs mapping",
            dep.display()
        );
        let name = root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| valid_name(s))
            .context("external path dependency needs an explicit virtual input name")?;
        ensure!(
            !inputs.contains_key(name),
            "ambiguous virtual input {name:?}, choose unique names in [virtual-paths.inputs]"
        );
        inputs.insert(name.to_owned(), root.to_owned());
    }
    Ok(())
}
