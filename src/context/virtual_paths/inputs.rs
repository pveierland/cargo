//! Plan input trees on the host before entering the namespace. A mount's
//! name is part of compiler identity. Its snapshot ID is only a content key.
use super::{Mount, Role, VirtualPaths};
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
    source_id: Option<String>,
    pub discover: Option<bool>,
    inputs: BTreeMap<String, PathBuf>,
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
            options.commands = None;
        }
        Ok(options)
    }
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
            options_hash: crate::util::short_hash(options),
            host_locations: Default::default(),
        })
    }

    pub(super) fn add(&mut self, role: Role, host: PathBuf) {
        self.entries.push(Mount {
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
    ) -> CargoResult<()> {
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
            let mut skip = excluded(gctx, &m.host);
            skip.extend(outputs.iter().cloned());
            skip.push(staging.to_owned());
            let id = match &m.snapshot {
                Some(id) => id.clone(),
                None => snapshot::capture(gctx, &m.host, &skip, false)
                    .with_context(|| format!("capturing virtual input {}", m.host.display()))?,
            };
            if m.role == Role::Source
                && let Some(expected) = &options.source_id
            {
                ensure!(&id == expected, "replayed source differs from its snapshot");
            }
            if m.snapshot.is_some() {
                snapshot::materialize_cached(gctx, &id, &m.host)?;
            } else {
                let dest = staging.join(format!("tree-{i}"));
                snapshot::materialize(gctx, &id, &dest)?;
                m.backing = Some(dest);
            }
            m.snapshot = Some(id);
        }
        Ok(())
    }

    pub(super) fn plan_inputs(&mut self, ws: &Workspace<'_>, options: &Options) -> CargoResult<()> {
        let mut external = BTreeMap::new();
        let source = self.find(Role::Source).unwrap().host.clone();
        for (name, path) in &options.inputs {
            ensure!(valid_name(name), "invalid virtual input name {name:?}");
            let path = paths::normalize_path(&ws.root().join(path));
            ensure!(
                !source.starts_with(&path),
                "input {} contains the workspace",
                path.display()
            );
            external.insert(name.clone(), path);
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
            self.entries.push(Mount {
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
            let host = ws.build_dir().into_path_unlocked().join(".virtual-inputs");
            ensure!(
                id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid virtual input snapshot ID"
            );
            self.entries.push(Mount {
                role: Role::Input,
                logical,
                host: host.join(id),
                origin: Some(source.parent().unwrap().join(name)),
                snapshot: Some(id.clone()),
                backing: None,
            });
        }
        Ok(())
    }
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
    while let Some(dep) = pending.pop() {
        if dep.starts_with(source)
            || pinned.iter().any(|root| dep.starts_with(root))
            || !seen.insert(dep.clone())
        {
            continue;
        }
        ensure!(seen.len() <= 256, "too many external virtual dependencies");
        let ext = Workspace::new(&dep.join("Cargo.toml"), ws.gctx())?;
        pending.extend(paths(&ext));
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
