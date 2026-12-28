//! A portable set of content pins for a workspace and its sibling inputs.
//! No command lines, host prefixes, writable paths or build results are
//! serialized. A local check receipt is independent of the portable graph.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};

use super::{Role, VirtualPaths, inputs};
use crate::shared_storage::snapshot;
use crate::workspace::Workspace;
use crate::{CargoResult, GlobalContext};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Graph {
    version: u8,
    root: PathBuf,
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<PathBuf>,
    siblings: BTreeMap<String, String>,
}

impl Graph {
    fn load(gctx: &GlobalContext, id: &str) -> CargoResult<Self> {
        let graph: Self = serde_json::from_slice(&snapshot::read_file(gctx, id, 256 * 1024)?)?;
        graph.validate()?;
        Ok(graph)
    }

    fn validate(&self) -> CargoResult<()> {
        ensure!(
            matches!((self.version, &self.workspace), (1, None) | (2, Some(_))),
            "unsupported virtual source graph version"
        );
        if let Some(path) = &self.workspace {
            ensure!(
                path.file_name().is_some()
                    && path
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_))),
                "invalid workspace location in virtual source graph"
            );
        }
        inputs::validate_root(&self.root)?;
        ensure!(
            self.siblings.len() <= 256 && self.siblings.keys().all(|name| inputs::valid_name(name)),
            "invalid virtual source graph input"
        );
        for id in self.siblings.values().chain([&self.source]) {
            ensure!(
                id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid virtual source graph digest"
            );
        }
        Ok(())
    }
}

impl GlobalContext {
    /// Inspect a graph as data, without loading or executing its workspace.
    pub fn inspect_virtual_graph(&self, id: &str) -> CargoResult<String> {
        Ok(serde_json::to_string_pretty(&Graph::load(self, id)?)?)
    }

    /// Export an immutable source graph without persisting host paths.
    pub fn export_virtual_graph(
        &self,
        manifest: &Path,
        publish: bool,
        expected: Option<&str>,
        include: &[PathBuf],
    ) -> CargoResult<String> {
        let ws = Workspace::new(manifest, self)?;
        let options = inputs::Options::load(self)?;
        let mut layout = VirtualPaths::new(&options)?;
        let source = self.cli_unstable().root_dir.as_ref().map_or_else(
            || ws.root().to_owned(),
            |path| cargo_util::paths::normalize_path(&self.cwd().join(path)),
        );
        ensure!(
            source.parent().is_some()
                && ws.root().starts_with(&source)
                && !ws.root_maybe().is_embedded(),
            "export requires a source directory containing a Cargo.toml workspace"
        );
        let workspace =
            (source != ws.root()).then(|| ws.root().strip_prefix(&source).unwrap().to_owned());
        ensure!(
            ws.root().join("Cargo.lock").is_file(),
            "source graph replay requires a lockfile, run cargo generate-lockfile first"
        );
        layout.add(Role::Source, source.clone());
        layout.plan_inputs(&ws, &options)?;
        // Validate every relationship before publishing any source data.
        for input in layout.entries.iter().filter(|m| m.role == Role::Input) {
            ensure!(
                input.origin().parent() == source.parent()
                    && input.origin().file_name() == input.logical.file_name(),
                "portable graphs require sibling inputs named after their directory or file"
            );
        }
        let mut graph = Graph {
            version: if workspace.is_some() { 2 } else { 1 },
            workspace,
            root: layout.root.clone(),
            source: String::new(),
            siblings: BTreeMap::new(),
        };
        let temp = tempfile::tempdir()?;
        // Keep all captures local until the complete graph has passed
        // validation. In particular, an invalid later sibling must never
        // cause an earlier workspace snapshot to be announced.
        let mut captured = Vec::new();
        for m in &layout.entries {
            let id = if let Some(id) = &m.snapshot {
                id.clone()
            } else {
                let mut skip = inputs::excluded(self, &m.host);
                if m.role == Role::Source {
                    skip.extend(options.exclusions(&m.host));
                }
                skip.extend([
                    ws.build_dir().into_path_unlocked(),
                    ws.target_dir().into_path_unlocked(),
                    temp.path().to_owned(),
                ]);
                if m.role == Role::Source {
                    let lock = ws.root().join("Cargo.lock");
                    for path in [ws.root_manifest(), &lock]
                        .into_iter()
                        .chain(ws.members().map(|p| p.manifest_path()))
                        .filter(|p| p.starts_with(&source))
                    {
                        ensure!(
                            !skip.iter().any(|ignored| path.starts_with(ignored))
                                && (include.is_empty()
                                    || include
                                        .iter()
                                        .any(|part| path.starts_with(source.join(part)))),
                            "source graph cannot exclude required file `{}`",
                            path.display()
                        );
                    }
                }
                let selected = if m.role == Role::Source { include } else { &[] };
                let id = snapshot::capture_selected(self, &m.host, &skip, false, selected)?.id;
                captured.push((&m.host, skip, selected, id.clone()));
                id
            };
            if m.role == Role::Source {
                graph.source = id;
            } else {
                graph.siblings.insert(
                    m.logical.file_name().unwrap().to_str().unwrap().to_owned(),
                    id,
                );
            }
        }
        graph.validate()?;
        let file = temp.path().join("graph.json");
        fs::write(&file, serde_json::to_vec(&graph)?)?;
        let graph_id = snapshot::capture(self, &file, &[], false)?;
        snapshot::check_expected(&graph_id, expected)?;

        // A later root may have changed an earlier one. Recheck across
        // the entire input set, including names, modes and link targets.
        // This detects observed drift, not an atomic host snapshot.
        for (path, excluded, selected, id) in captured {
            ensure!(
                snapshot::describe_selected(path, &excluded, selected)? == id,
                "virtual input {} changed during graph export",
                path.display()
            );
        }
        if publish {
            for input in &layout.entries {
                if let Some(id) = &input.snapshot {
                    let _lease = snapshot::materialize_cached(self, id, &input.host)?;
                    ensure!(
                        snapshot::capture(self, &input.host, &[], false)? == *id,
                        "pinned input changed during export"
                    );
                }
            }
            // Flush children before announcing their parent. Once validated
            // only the named objects can be uploaded, never a live pathname.
            snapshot::publish_set(
                self,
                graph
                    .siblings
                    .values()
                    .chain([&graph.source])
                    .map(String::as_str),
            )?;
            snapshot::publish_set(self, [graph_id.as_str()])?;
        }
        Ok(graph_id)
    }

    /// Reconstruct a pinned workspace on a machine with no original checkout.
    /// The user supplies the Cargo command. A manifest cannot supply one.
    pub fn replay_virtual_graph(
        &self,
        id: &str,
        args: &[OsString],
        reuse_check: bool,
    ) -> CargoResult<()> {
        let (command, args) = args.split_first().context("missing replay command")?;
        ensure!(
            matches!(
                command.to_str(),
                Some(
                    "build"
                        | "check"
                        | "test"
                        | "bench"
                        | "run"
                        | "doc"
                        | "rustc"
                        | "rustdoc"
                        | "vfs"
                )
            ),
            "expected a Cargo build, check, test, bench, run, doc, rustc, rustdoc or vfs command"
        );
        let graph = Graph::load(self, id)?;
        let target = self
            .target_dir()?
            .map(|p| p.into_path_unlocked())
            .unwrap_or_else(|| self.cwd().join("target"));
        let source = snapshot::projection_path(self, &graph.source);
        let _lease = snapshot::materialize_cached(self, &graph.source, &source)?;
        let workspace = graph
            .workspace
            .as_ref()
            .map_or_else(|| source.clone(), |p| source.join(p));
        ensure!(
            workspace.join("Cargo.toml").symlink_metadata()?.is_file(),
            "missing source manifest"
        );
        let private = self.get::<Option<u64>>(["virtual-paths", "private-budget"])?;
        let proof = (reuse_check
            && private.is_none()
            && command == "check"
            && args == ["--lib", "--quiet", "--frozen"]
            && graph.workspace.is_none()
            && graph.siblings.is_empty())
        .then(|| super::proof::Check::plan(self, id, &source, &target, &graph.root))
        .flatten();
        if proof.as_ref().is_some_and(|proof| proof.hit()) {
            return Ok(());
        }
        let mut cargo = Command::new(std::env::current_exe()?);
        cargo.current_dir(&workspace).env("PWD", &workspace);
        // Do not promote workspace aliases or relative CLI configuration
        // from the exporting invocation to trusted flags in a new checkout.
        if self.offline_flag().is_some() {
            cargo.arg("--offline");
        }
        cargo
            .arg(command)
            .args(["-Zvirtual-paths", "--locked", "--target-dir"])
            .arg(&target)
            .arg("--config")
            .arg(format!("virtual-paths.root='{}'", graph.root.display()))
            .arg("--config")
            .arg(format!("virtual-paths.source-id='{}'", graph.source));
        if let Some(limit) = private {
            cargo
                .arg("--config")
                .arg(format!("virtual-paths.private-budget={limit}"));
        }
        if graph.workspace.is_some() {
            cargo.arg(format!(
                "-Zroot-dir={}",
                source.to_str().context("non-UTF-8 source root")?
            ));
        }
        for (name, digest) in graph.siblings {
            cargo
                .arg("--config")
                .arg(format!("virtual-paths.snapshots.'{name}'='{digest}'"));
        }
        if let Some(client) = self.jobserver_from_env() {
            client.configure(&mut cargo);
        }
        // exec would drop the projection's close-on-exec locks before
        // the launcher could acquire its own, racing storage collection.
        cargo.args(args);
        let status = match proof {
            Some(proof) => proof.run(&mut cargo, &graph.source)?,
            None => super::launch::supervise(&mut cargo)?,
        };
        std::process::exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
        )
    }
}
