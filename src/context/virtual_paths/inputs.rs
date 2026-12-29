//! Plan input trees on the host before entering the namespace. A mount's
//! name is part of compiler identity. Its snapshot ID is only a content key.
use super::{InputPolicy, Mount, Role, VirtualPaths};
use crate::shared_storage::snapshot;
use crate::workspace::Workspace;
use crate::{CargoResult, GlobalContext};
use anyhow::{Context as _, ensure};
use cargo_util::paths;
use cargo_util_schemas::manifest::{
    InheritableDependency, PackageName, TomlDependency, TomlManifest, TomlWorkspace,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Default, Deserialize, Hash, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Runtime {
    #[default]
    Layout,
    Host,
}

#[derive(Clone, Default, Deserialize, Hash)]
#[serde(default, rename_all = "kebab-case")]
pub(super) struct Options {
    pub runtime: Runtime,
    pub root: Option<PathBuf>,
    relative_depth: Option<usize>,
    relative_graph: Option<String>,
    pub commands: Option<Vec<String>>,
    pub seed_budget: Option<u64>,
    pub output_env: Option<bool>,
    pub restricted: bool,
    pub host_inputs: Option<Vec<PathBuf>>,
    pub clean_home: bool,
    pub pass_env: Vec<String>,
    pub snapshot: bool,
    pub native_folders: bool,
    pub ephemeral: bool,
    cleanup_budget: Option<u64>,
    pub private_budget: Option<u64>,
    workers: Option<u32>,
    memory_budget: u64,
    source_id: Option<String>,
    pub bundle_id: Option<String>,
    pub bundle_sdk: Option<String>,
    pub discover: Option<bool>,
    inputs: BTreeMap<String, PathBuf>,
    live: BTreeMap<String, PathBuf>,
    immutable: BTreeMap<String, PathBuf>,
    exclude: Vec<PathBuf>,
    snapshots: BTreeMap<String, String>,
}

impl Options {
    /// Compare input settings independently of the outer native mount
    /// and the output policy. Adoption checks that policy separately.
    pub(super) fn layout_hash(&self) -> String {
        if !self.native_folders && self.output_env.is_none() {
            return crate::util::short_hash(self);
        }
        let mut normalized = self.clone();
        normalized.native_folders = false;
        normalized.output_env = None;
        crate::util::short_hash(&normalized)
    }

    pub fn load(gctx: &GlobalContext) -> CargoResult<Self> {
        let mut options = gctx
            .get::<Option<Self>>(["virtual-paths"])?
            .unwrap_or_default();
        if options.runtime == Runtime::Host {
            // Tuning knobs (worker count, budgets, root spelling, etc.)
            // have no effect outside the layout. Never silently discard
            // source selection, input bindings or isolation requirements.
            for (key, active) in [
                ("restricted", options.restricted),
                ("output-env", options.output_env == Some(true)),
                ("host-inputs", options.host_inputs.is_some()),
                ("clean-home", options.clean_home),
                ("pass-env", !options.pass_env.is_empty()),
                ("snapshot", options.snapshot),
                ("private-budget", options.private_budget.is_some()),
                ("source-id", options.source_id.is_some()),
                ("bundle-id", options.bundle_id.is_some()),
                ("bundle-sdk", options.bundle_sdk.is_some()),
                ("relative-depth", options.relative_depth.is_some()),
                ("relative-graph", options.relative_graph.is_some()),
                ("inputs", !options.inputs.is_empty()),
                ("live", !options.live.is_empty()),
                ("immutable", !options.immutable.is_empty()),
                ("exclude", !options.exclude.is_empty()),
                ("snapshots", !options.snapshots.is_empty()),
            ] {
                ensure!(
                    !active,
                    "virtual-paths.runtime = 'host' cannot be combined with virtual-paths.{key}"
                );
            }
        }
        if let Some(limit) = options.private_budget {
            ensure!(
                limit >= 4096 && limit <= i64::MAX as u64,
                "virtual-paths.private-budget requires a positive tmpfs size of at least 4096 bytes"
            );
            ensure!(
                !options.ephemeral && options.memory_budget == 0,
                "private snapshots cannot use ephemeral staging or a separate memory budget"
            );
            options.snapshot = true;
        }
        if options.bundle_id.is_some() || options.bundle_sdk.is_some() {
            ensure!(
                options.source_id.is_some()
                    && options.snapshots.contains_key(super::bundle::VENDOR)
                    && options.bundle_id.is_some()
                    && options.bundle_sdk.is_some()
                    && gctx.locked_flag().is_some()
                    && gctx.offline_flag().is_some(),
                "virtual source bundles require frozen snapshot replay"
            );
        }
        ensure!(
            options.relative_graph.is_none() || options.source_id.is_some(),
            "a relative virtual graph requires a pinned source"
        );
        if options.source_id.is_some() {
            options.relative_depth = None;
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
        ensure!(
            options.private_budget.is_none() || options.live.is_empty(),
            "private snapshots cannot use live external inputs"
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
    cleanup: Option<super::cleanup::Queue>,
}

impl Leases {
    pub(super) fn finish(self, success: bool) {
        if success && let Some(cleanup) = self.cleanup {
            cleanup.retire();
        }
    }
}

mod memory {
    //! Conservative headroom for optional tmpfs staging. An unknown or
    //! inaccessible limit makes the input ineligible for this optimization.

    use std::fs;
    use std::path::{Component, Path};

    pub(super) fn available() -> Option<u64> {
        let info = fs::read_to_string("/proc/meminfo").ok()?;
        let host = host_available(&info)?;
        let groups = fs::read_to_string("/proc/self/cgroup").ok()?;
        let group = groups.lines().find_map(|line| line.strip_prefix("0::/"))?;
        // With a hybrid hierarchy the memory controller may be on v1.
        if groups.lines().any(|line| {
            line.split(':')
                .nth(1)
                .is_some_and(|controllers| controllers.split(',').any(|name| name == "memory"))
        }) {
            return None;
        }
        headroom(host, Path::new("/sys/fs/cgroup"), Path::new(group))
    }

    fn host_available(info: &str) -> Option<u64> {
        let value = info
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))?;
        value
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    }

    /// The kernel charges each ancestor. Throttling starts at memory.high,
    /// which can be below the hard limit. Include charged file cache in usage
    /// even if some of it could be reclaimed.
    fn headroom(mut free: u64, root: &Path, group: &Path) -> Option<u64> {
        if !group
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return None;
        }
        for ancestor in group.ancestors() {
            let dir = root.join(ancestor);
            let usage = match fs::read_to_string(dir.join("memory.current")) {
                Ok(value) => value.trim().parse::<u64>().ok()?,
                // The global hierarchy root has no memory limit. A namespaced
                // root can still have one, so try reading it above first.
                Err(error)
                    if ancestor.as_os_str().is_empty()
                        && error.kind() == std::io::ErrorKind::NotFound
                        && root.join("cgroup.controllers").is_file() =>
                {
                    break;
                }
                Err(_) => return None,
            };
            for name in ["memory.high", "memory.max"] {
                let value = fs::read_to_string(dir.join(name)).ok()?;
                if value.trim() != "max" {
                    let limit = value.trim().parse::<u64>().ok()?;
                    free = free.min(limit.saturating_sub(usage));
                }
            }
        }
        Some(free)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn host_limit_requires_available_bytes() {
            assert_eq!(
                host_available("MemFree: 10 kB\nMemAvailable:  12 kB\n"),
                Some(12288)
            );
            assert_eq!(host_available("MemFree: 123 kB"), None);
            assert_eq!(host_available("MemAvailable: 123"), None);
            assert_eq!(
                host_available("MemAvailable: 18446744073709551615 kB"),
                None
            );
        }

        #[test]
        fn tightest_visible_limit_including_ancestors() -> std::io::Result<()> {
            let root = tempfile::tempdir()?;
            let root = root.path();
            let parent = root.join("parent");
            let leaf = Path::new("parent/leaf");
            let dir = root.join(leaf);
            fs::create_dir_all(&dir)?;
            fs::write(root.join("cgroup.controllers"), "memory")?;
            for path in [&dir, &parent] {
                fs::write(path.join("memory.high"), "max\n")?;
                fs::write(path.join("memory.max"), "max\n")?;
                fs::write(path.join("memory.current"), "40\n")?;
            }
            assert_eq!(headroom(100, root, leaf), Some(100));
            fs::write(dir.join("memory.max"), "115")?;
            assert_eq!(headroom(100, root, leaf), Some(75));
            fs::write(parent.join("memory.high"), "100")?;
            assert_eq!(headroom(100, root, leaf), Some(60));
            fs::write(parent.join("memory.current"), "105")?;
            assert_eq!(headroom(100, root, leaf), Some(0));
            fs::write(parent.join("memory.current"), "invalid")?;
            assert_eq!(headroom(100, root, leaf), None);
            assert_eq!(headroom(100, root, Path::new("..")), None);
            assert_eq!(headroom(100, root, Path::new("missing")), None);
            Ok(())
        }
    }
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
    let entries = (tree.entries as u64).checked_add(2)?;
    let cost = tree
        .bytes
        .checked_add(entries.checked_mul(pages.checked_add(4096)?)?)?;
    let free = (mount.f_bavail as u64).saturating_mul(mount.f_frsize as u64);
    if cost > budget || cost > free / 2 || entries > (mount.f_favail as u64) / 2 {
        return None;
    }
    // A tmpfs mount may be sized for the entire machine even in a small
    // container. Check again for each input after charging earlier stages.
    let available = memory::available()?;
    if cost > available / 2 {
        tracing::debug!(cost, available, "insufficient memory for virtual input");
        return None;
    }
    Some((super::launch::Stage(dir), cost))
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
            relative: None,
            entries: Vec::new(),
            seed_budget: options.seed_budget.filter(|n| *n > 0),
            restricted: options.restricted,
            output_env: options.output_env.unwrap_or(false),
            host_policy: super::HostPolicy::from_options(options)?,
            setup_us: 0,
            launch: None,
            entry_us: 0,
            session_reused: false,
            discover: options.discover.unwrap_or(true),
            preparation: Default::default(),
            options_hash: options.layout_hash(),
            bundle: options.bundle_id.clone(),
            host_locations: Default::default(),
            libraries: Default::default(),
            private_source: false,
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
        private: Option<&Path>,
    ) -> CargoResult<Leases> {
        let mut leases = Leases::default();
        let mut budget = options.memory_budget;
        self.plan_inputs(ws, options)?;
        let gctx = ws.gctx();
        if let Some(budget) = options.cleanup_budget
            && (options.ephemeral || budget == 0)
            && !options.restricted
            && private.is_none()
        {
            leases.cleanup =
                super::cleanup::Queue::start(gctx, budget, options.workers.unwrap_or(1));
        }
        let outputs = [
            self.host(self.build()).into_owned(),
            self.host(self.target()).into_owned(),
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
            skip.extend(private.map(Path::to_owned));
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
                    let id = if options.ephemeral || private.is_some() {
                        snapshot::capture_with_options(gctx, &m.host, &skip, false).map(|tree| {
                            let id = tree.id.clone();
                            captured = Some(tree);
                            id
                        })
                    } else {
                        snapshot::describe(&m.host, &skip)
                    }
                    .with_context(|| format!("capturing virtual input {}", m.host.display()))?;
                    self.preparation.capture_us += start.elapsed().as_micros() as u64;
                    id
                }
            };
            let start = std::time::Instant::now();
            if let Some(root) = private {
                let dest = root.join(format!("tree-{i}"));
                let (files, bytes) = if let Some(tree) = captured {
                    (tree.files, tree.bytes)
                } else {
                    // Keep the host destination available to editors. The
                    // build itself only sees the namespace-private copy.
                    let expected = snapshot::projection_path(gctx, &id);
                    ensure!(
                        m.host == expected,
                        "replayed source differs from its snapshot"
                    );
                    let host = snapshot::materialize_cached(gctx, &id, &expected)?;
                    self.preparation.work += host.work;
                    let counts = (host.files, host.bytes);
                    leases.projections.push(host);
                    counts
                };
                self.preparation.work.private += 1;
                self.preparation.work += snapshot::materialize(gctx, &id, &dest).context(
                    "failed to populate private snapshot, check virtual-paths.private-budget",
                )?;
                self.preparation.files += files;
                self.preparation.bytes += bytes;
                m.backing = Some(dest);
            } else if let Some(tree) = captured {
                self.preparation.files += tree.files;
                self.preparation.bytes += tree.bytes;
                let memory = memory_stage(&tree, budget).and_then(|(stage, cost)| {
                    let dest = stage.0.path().join("input");
                    self.preparation.work += snapshot::materialize(gctx, &id, &dest).ok()?;
                    self.preparation.work.tmpfs += 1;
                    Some((stage, cost, dest))
                });
                if let Some((stage, cost, dest)) = memory {
                    tracing::debug!(cost, "staged virtual input in tmpfs");
                    budget -= cost;
                    leases.stages.push(stage);
                    m.backing = Some(dest);
                } else {
                    let dest = staging.join(format!("tree-{i}"));
                    self.preparation.work += snapshot::materialize(gctx, &id, &dest)?;
                    self.preparation.work.disk += 1;
                    if let Some(cleanup) = &mut leases.cleanup {
                        cleanup.consider(&tree, &dest);
                    }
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
                self.preparation.work += projection.work;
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
            let declared = ws.root().join(path);
            let path = paths::normalize_path(&declared);
            if options.relative_depth.is_some() {
                ensure!(
                    declared.canonicalize()? == path,
                    "relative virtual input {} must be canonical",
                    declared.display()
                );
            }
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
        if let Some(depth) = options.relative_depth {
            super::relative::Relative::capture(self, depth)?.apply(self)?;
        } else if let Some(graph) = &options.relative_graph {
            super::graph::relationships(
                ws.gctx(),
                graph,
                &self.root,
                options.source_id.as_deref().unwrap(),
                &options.snapshots,
            )?
            .apply(self)?;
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
                let entry = root.join(name);
                canonical
                    .ancestors()
                    .take_while(|p| p.starts_with(&entry))
                    .all(|p| {
                        p.symlink_metadata()
                            .is_ok_and(|m| m.permissions().readonly())
                    })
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

/// Can live namespace setup leave the full member load to the inner Cargo?
/// Read current manifests every time. Only defer path edges that provably
/// lead to literal members, directly or through workspace inheritance.
/// The root's patches (including configuration) and replacements still run
/// through `discover` regardless.
pub(super) fn members_are_local(ws: &Workspace<'_>) -> Option<()> {
    let root = ws.root();
    let manifest = ws.root_maybe().original_toml()?;
    if manifest.package().is_some()
        || manifest.cargo_features.is_some()
        || root.to_str()?.contains(['*', '?', '[', ']'])
        || ws.root_manifest().canonicalize().ok()? != ws.root_manifest()
    {
        return None;
    }
    local_members(root, manifest.workspace.as_ref()?)
}

/// Check both ends of every path edge. The inner Cargo still resolves and
/// validates the workspace, including all the dependencies checked here.
fn local_members(root: &Path, workspace: &TomlWorkspace) -> Option<()> {
    let members = workspace.members.as_ref()?;
    if workspace.exclude.is_some()
        || members.is_empty()
        || !members.iter().all(|name| name.split('/').all(valid_name))
    {
        return None;
    }
    let names = members.iter().map(String::as_str).collect::<BTreeSet<_>>();
    // Let normal workspace discovery diagnose unlisted defaults before
    // attempting to mount the root's external patches or replacements.
    for name in workspace.default_members.iter().flatten() {
        names.get(name.as_str())?;
    }
    let inherited = workspace.dependencies.as_ref();
    for dep in inherited.into_iter().flat_map(|deps| deps.values()) {
        // Inherited paths are relative to the root, even for nested members.
        if let TomlDependency::Detailed(dep) = dep
            && (dep.base.is_some()
                || dep.builtin
                || dep.path.as_deref().is_some_and(|p| !names.contains(p)))
        {
            return None;
        }
    }

    let mut checked = BTreeSet::new();
    for &name in &names {
        let parent = name.rsplit_once('/').map(|(parent, _)| parent);
        if let Some(parent) = parent
            && checked.insert(parent)
        {
            let mut dir = root.to_owned();
            for component in parent.split('/') {
                dir.push(component);
                // A closer workspace could supply different inherited inputs.
                if !dir.symlink_metadata().ok()?.is_dir()
                    || !dir
                        .join("Cargo.toml")
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return None;
                }
            }
        }
        let dir = root.join(name);
        let path = dir.join("Cargo.toml");
        if !dir.symlink_metadata().ok()?.is_dir() || !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let text = std::fs::read_to_string(path).ok()?;
        let member: TomlManifest = toml::from_str(&text).ok()?;
        if member.package()?.workspace.is_some()
            || member.workspace.is_some()
            || member.cargo_features.is_some()
            || member.dev_dependencies2.is_some()
            || member.build_dependencies2.is_some()
        {
            return None;
        }

        let check = |tables: [&Option<BTreeMap<PackageName, InheritableDependency>>; 3]| {
            for (key, dep) in tables.into_iter().flatten().flatten() {
                match dep {
                    InheritableDependency::Inherit(d) if d._unused_keys.is_empty() => {
                        inherited?.get(key)?;
                    }
                    InheritableDependency::Value(TomlDependency::Simple(_)) => {}
                    InheritableDependency::Value(TomlDependency::Detailed(d))
                        if d.base.is_none() && !d.builtin =>
                    {
                        if let Some(path) = &d.path {
                            // A direct path is relative to this package. Only
                            // accept one step up, into a checked parent.
                            let sibling = path.strip_prefix("../")?;
                            let listed = match parent {
                                Some(prefix) => {
                                    names.contains(format!("{prefix}/{sibling}").as_str())
                                }
                                None => names.contains(sibling),
                            };
                            if !listed {
                                return None;
                            }
                        }
                    }
                    _ => return None,
                }
            }
            Some(())
        };
        check([
            &member.dependencies,
            &member.dev_dependencies,
            &member.build_dependencies,
        ])?;
        for target in member.target.iter().flat_map(|t| t.values()) {
            if target.dev_dependencies2.is_some() || target.build_dependencies2.is_some() {
                return None;
            }
            check([
                &target.dependencies,
                &target.dev_dependencies,
                &target.build_dependencies,
            ])?;
        }
    }
    Some(())
}

/// Start with manifest-declared path dependencies, including the path
/// dependencies of external packages. No arbitrary parent tree is imported.
pub(super) fn discover(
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

#[cfg(test)]
#[test]
fn nested_members_require_unambiguous_inheritance() -> CargoResult<()> {
    use std::fs;
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    fs::create_dir_all(root.join("crates/app"))?;
    let path = root.join("crates/app/Cargo.toml");
    let package = "[package]\nname='app'\nversion='1.0.0'\nedition='2024'";
    let workspace = |member: &str| {
        toml::from_str::<TomlWorkspace>(&format!("members=['{member}']\n[dependencies]\ndep='1'"))
    };
    let ws = workspace("crates/app")?;
    fs::write(&path, package)?;
    assert!(local_members(&root, &ws).is_some());
    for name in ["crates/*", "crates/../crates/app", "crates//app"] {
        assert!(local_members(&root, &workspace(name)?).is_none());
    }
    symlink("crates", root.join("alias"))?;
    assert!(local_members(&root, &workspace("alias/app")?).is_none());
    for extra in [
        "workspace='../../other'",
        "[dependencies]\ndep.workspace=true\nother={path='../other'}",
        "[target.'cfg(unix)'.dev-dependencies]\nother={path='../other'}",
        "[target.'cfg(unix)'.build-dependencies]\nother={path='../other'}",
        "[target.'cfg(unix)'.build_dependencies]\nother={path='../other'}",
        "[dependencies]\nunknown.workspace=true",
    ] {
        fs::write(&path, format!("{package}\n{extra}"))?;
        assert!(local_members(&root, &ws).is_none(), "{extra}");
    }
    fs::write(&path, format!("cargo-features=[]\n{package}"))?;
    assert!(local_members(&root, &ws).is_none());
    fs::write(
        &path,
        format!("{package}\n[dependencies]\ndep.workspace=true"),
    )?;
    assert!(local_members(&root, &ws).is_some());
    // A nested ../dep must never be confused with a top-level member.
    let mixed = toml::from_str::<TomlWorkspace>("members=['crates/app','dep']")?;
    fs::create_dir(root.join("dep"))?;
    fs::write(root.join("dep/Cargo.toml"), package.replace("app", "dep"))?;
    fs::write(
        &path,
        format!("{package}\n[dependencies]\ndep={{path='../dep'}}"),
    )?;
    assert!(local_members(&root, &mixed).is_none());
    fs::rename(root.join("dep"), root.join("crates/dep"))?;
    let siblings = toml::from_str::<TomlWorkspace>(
        "members=['crates/app','crates/dep']\ndefault-members=['crates/app']",
    )?;
    assert!(local_members(&root, &siblings).is_some());
    fs::write(root.join("crates/Cargo.toml"), "[workspace]")?;
    assert!(local_members(&root, &siblings).is_none());
    Ok(())
}
