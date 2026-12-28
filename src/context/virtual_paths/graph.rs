//! A portable set of content pins for a workspace and its mapped inputs.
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

use super::{Role, VirtualPaths, bundle, inputs};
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relative: Option<super::relative::Relative>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bundle: Option<bundle::Bundle>,
}

impl Graph {
    fn load(gctx: &GlobalContext, id: &str) -> CargoResult<Self> {
        let bytes = snapshot::read_file(gctx, id, 256 * 1024)?;
        let graph: Self = serde_json::from_slice(&bytes)?;
        graph.validate()?;
        if graph.bundle.is_some() || graph.relative.is_some() {
            ensure!(
                serde_json::to_vec(&graph)? == bytes,
                "noncanonical portable source graph"
            );
        }
        Ok(graph)
    }

    fn validate(&self) -> CargoResult<()> {
        ensure!(
            matches!(
                (self.version, &self.workspace, &self.bundle, &self.relative),
                (1, None, None, None)
                    | (2, Some(_), None, None)
                    | (3, _, Some(_), None)
                    | (4, _, _, Some(_))
            ),
            "unsupported virtual source graph version"
        );
        if let Some(relative) = &self.relative {
            relative.validate()?;
            if self.bundle.is_some() {
                for path in relative.inputs.values().chain([&relative.source]) {
                    for component in path.iter() {
                        bundle::check_name(Path::new(component))?;
                    }
                }
            }
            ensure!(
                relative.inputs.keys().eq(self.siblings.keys()),
                "relative virtual graph input mismatch"
            );
            let mut ids = std::collections::BTreeSet::new();
            ensure!(
                self.siblings
                    .values()
                    .chain([&self.source])
                    .chain(self.bundle.iter().map(|b| &b.vendor))
                    .all(|id| ids.insert(id)),
                "ambiguous relative virtual graph projection"
            );
        }
        if let Some(bundle) = &self.bundle {
            bundle.validate()?;
            ensure!(
                !self.siblings.contains_key(bundle::VENDOR),
                "reserved portable graph vendor name"
            );
        }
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

/// Graph replay supplies a digest, never raw path fragments interpreted as CLI
/// configuration. Check that all pins still refer to the same declaration.
pub(super) fn relationships(
    gctx: &GlobalContext,
    id: &str,
    root: &Path,
    source: &str,
    pins: &BTreeMap<String, String>,
) -> CargoResult<super::relative::Relative> {
    let mut graph = Graph::load(gctx, id)?;
    if let Some(bundle) = graph.bundle {
        graph
            .siblings
            .insert(bundle::VENDOR.to_owned(), bundle.vendor);
    }
    ensure!(
        graph.root == root && graph.source == source && graph.siblings == *pins,
        "relative virtual graph pins changed"
    );
    graph
        .relative
        .context("missing relative virtual graph layout")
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
        selection: super::VirtualSelection<'_>,
        bundle: Option<&[String]>,
    ) -> CargoResult<String> {
        if bundle.is_some() {
            ensure!(
                !self.cli_unstable().source_cache,
                "bundle export requires disabling separate -Zsource-cache publication"
            );
            ensure!(
                self.locked_flag().is_some()
                    && matches!(&selection, super::VirtualSelection::Include(paths) if !paths.is_empty()),
                "bundle export requires --locked and --include"
            );
            ensure!(
                !publish || expected.is_some(),
                "publishing a source bundle requires --expect with a reviewed graph ID"
            );
        }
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
        if matches!(selection, super::VirtualSelection::LibraryChecks) {
            ensure!(
                source == ws.root() && layout.entries.len() == 1,
                "--library-inputs requires the workspace root without external inputs"
            );
        }
        let selection = selection.resolve(&source, publish, expected)?;
        let include = selection.paths.as_ref();
        // Validate every relationship before publishing any source data.
        for input in layout.entries.iter().filter(|m| m.role == Role::Input) {
            ensure!(
                layout.relative.is_some()
                    || input.origin().parent() == source.parent()
                        && input.origin().file_name() == input.logical.file_name(),
                "portable graphs require sibling inputs named after their directory or file"
            );
        }
        let mut graph = Graph {
            relative: layout.relative.clone(),
            version: if layout.relative.is_some() {
                4
            } else if bundle.is_some() {
                3
            } else if workspace.is_some() {
                2
            } else {
                1
            },
            bundle: None,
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
            if bundle.is_some() {
                if let Some(name) = m.origin().file_name() {
                    bundle::check_name(Path::new(name))?;
                }
                bundle::review(self, &id, m.snapshot.is_none().then_some(m.host.as_path()))?;
            }
            if m.role == Role::Source {
                graph.source = id;
            } else {
                graph.siblings.insert(
                    layout
                        .relative_name(m)
                        .unwrap_or_else(|| m.logical.file_name().unwrap().to_str().unwrap())
                        .to_owned(),
                    id,
                );
            }
        }
        if let Some(sdks) = bundle {
            graph.bundle = Some(bundle::Bundle::capture(&ws, sdks, temp.path())?);
        }
        graph.validate()?;
        let file = temp.path().join("graph.json");
        let bytes = serde_json::to_vec(&graph)?;
        ensure!(bytes.len() <= 256 * 1024, "oversized virtual source graph");
        fs::write(&file, bytes)?;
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
        selection.verify(self, &source, Some(&graph.source))?;
        if let Some(bundle) = &graph.bundle {
            bundle.check_source(ws.root())?;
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
                    .chain(graph.bundle.iter().map(|bundle| &bundle.vendor))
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
        sdks: &[String],
        vendor_from: Option<&Path>,
    ) -> CargoResult<()> {
        ensure!(
            self.get::<Option<inputs::Runtime>>(["virtual-paths", "runtime"])?
                != Some(inputs::Runtime::Host),
            "virtual-paths.runtime = 'host' cannot replay a virtual graph"
        );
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
        let mut graph = Graph::load(self, id)?;
        ensure!(
            sdks.is_empty() || graph.bundle.is_some(),
            "--sdk requires a bundled source graph"
        );
        let requirements = graph
            .bundle
            .as_ref()
            .map(|bundle| bundle.requirements(self, sdks))
            .transpose()?;
        // A local vendor tree can replace the entire transfer. Verify it
        // before any insertion and hold its independent projection for the
        // whole replay, even when the caller deletes the original directory.
        let _vendor_lease = if let Some(from) = vendor_from {
            let bundle = graph
                .bundle
                .as_ref()
                .context("--vendor-from requires a bundled source graph")?;
            let path = self.cwd().join(from);
            ensure!(
                snapshot::describe(&path, &[])? == bundle.vendor,
                "local vendor tree differs from portable graph"
            );
            let dest = snapshot::projection_path(self, &bundle.vendor);
            Some(snapshot::project(self, &bundle.vendor, &dest, &path, &[])?)
        } else {
            None
        };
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
        if let Some(bundle) = &graph.bundle {
            // Reject executable Cargo configuration before starting Cargo
            // in the newly materialized source directory.
            bundle::review(self, &graph.source, None)?;
            bundle.check_source(&workspace)?;
            graph
                .siblings
                .insert(bundle::VENDOR.to_owned(), bundle.vendor.clone());
        }
        let private = self.get::<Option<u64>>(["virtual-paths", "private-budget"])?;
        let proof = (reuse_check
            && private.is_none()
            && command == "check"
            && graph.relative.is_none()
            && graph.workspace.is_none()
            && graph.siblings.is_empty())
        .then(|| super::proof::Scope::from_args(args, &graph.source))
        .flatten()
        .and_then(|scope| {
            super::proof::Check::plan(self, id, &source, &target, &graph.root, scope)
        });
        if proof.as_ref().is_some_and(|proof| proof.hit()) {
            return Ok(());
        }
        let mut cargo = Command::new(std::env::current_exe()?);
        cargo.current_dir(&workspace).env("PWD", &workspace);
        // Do not promote workspace aliases or relative CLI configuration
        // from the exporting invocation to trusted flags in a new checkout.
        if self.offline_flag().is_some() || graph.bundle.is_some() {
            cargo.arg("--offline");
        }
        cargo
            .arg(command)
            .args(["-Zvirtual-paths", "--locked", "--target-dir"])
            .arg(&target)
            .arg("--config")
            .arg("virtual-paths.runtime='layout'")
            .arg("--config")
            .arg(format!("virtual-paths.root='{}'", graph.root.display()))
            .arg("--config")
            .arg(format!("virtual-paths.source-id='{}'", graph.source));
        if graph.relative.is_some() {
            cargo
                .arg("--config")
                .arg(format!("virtual-paths.relative-graph='{id}'"));
        }
        if let Some((identity, sdk)) = requirements {
            cargo
                .arg("--config")
                .arg(format!("virtual-paths.bundle-id='{identity}'"))
                .arg("--config")
                .arg(format!("virtual-paths.bundle-sdk='{sdk}'"));
        }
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
