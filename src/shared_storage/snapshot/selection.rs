//! Addressing subtrees of a snapshot. The v1 flat manifest remains the
//! portable identity. Derive a directory index bottom-up, so directory
//! digests are independent of the containing snapshot or checkout.
use super::{Capture, ContentHash, Manifest, Operation, Tree, tree, with_snapshot};
use crate::{CargoResult, GlobalContext};
use anyhow::{Context as _, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

impl Manifest {
    /// A selection must itself be a valid snapshot. In particular, a
    /// relative link cannot escape the selected directory even if its
    /// target exists elsewhere in the original snapshot.
    pub(super) fn select(&self, prefix: &Path) -> CargoResult<Self> {
        let tree = self.validate()?;
        ensure!(
            tree::decode(&tree::encode(prefix)?)?.as_os_str() == prefix.as_os_str(),
            "invalid virtual snapshot subtree"
        );
        ensure!(
            tree.directories.contains_key(prefix) || tree.files.contains_key(prefix),
            "virtual snapshot subtree must name a directory or regular file"
        );
        let mut selected = Self::default();
        for (path, mode) in tree.directories {
            if let Ok(subpath) = path.strip_prefix(prefix) {
                selected.directories.insert(tree::encode(subpath)?, mode);
            }
        }
        for (path, (file, size)) in tree.files {
            if let Ok(subpath) = path.strip_prefix(prefix) {
                selected.files.insert(tree::encode(subpath)?, file.clone());
                selected.sizes.insert(file.hash, size);
            }
        }
        for (path, target) in tree.links {
            if let Ok(subpath) = path.strip_prefix(prefix) {
                selected
                    .links
                    .insert(tree::encode(subpath)?, tree::encode(&target)?);
            }
        }
        Ok(selected)
    }

    fn describe(&self, gctx: &GlobalContext, from: Option<&str>) -> CargoResult<String> {
        let tree = self.validate()?;
        let directories = tree.directory_index()?;
        let bytes: u64 = tree.files.values().map(|(_, size)| size).sum();
        let distinct_bytes: u64 = self.sizes.values().sum();
        // Keep non-UTF-8 paths lossless. Plain names are a convenience
        // for review, never input to the content hash.
        let paths = tree
            .directories
            .keys()
            .chain(tree.files.keys())
            .chain(tree.links.keys())
            .map(|path| Ok((tree::encode(path)?, path.to_str())))
            .collect::<CargoResult<BTreeMap<_, _>>>()?;
        let mut json = serde_json::json!({
            "paths": paths,
            "snapshot": self.id()?,
            "bytes": bytes,
            "distinct_bytes": distinct_bytes,
            "directory_ids": directories,
            "manifest": self,
        });
        if let Some(graph) = &self.transport {
            json["flat_snapshot"] = json["snapshot"].take();
            json["snapshot"] = serde_json::to_value(graph.id()?)?;
            json["directory_graph"] = serde_json::to_value(&graph.schema)?;
        }
        if let Some(id) = from {
            json["changes"] = serde_json::to_value(self.changes(gctx, id)?)?;
        }
        Ok(serde_json::to_string_pretty(&json)?)
    }
}

impl Tree<'_> {
    fn directory_index(&self) -> CargoResult<BTreeMap<String, ContentHash>> {
        // Include the type and boundaries of every field. Paths use the
        // manifest's raw Unix spelling, without a UTF-8 round trip.
        let mut children: BTreeMap<&Path, BTreeMap<String, ContentHash>> = BTreeMap::new();
        let mut ids = BTreeMap::new();
        let hash = |node: Vec<u8>| {
            ContentHash::from_blake3({
                let mut h = blake3::Hasher::new_derive_key("cargo.virtual-node.v1");
                h.update(&node);
                h.finalize()
            })
        };
        let name =
            |path: &Path| tree::encode(Path::new(path.file_name().context("missing node name")?));
        for (path, (file, size)) in &self.files {
            if let Some(parent) = path.parent() {
                let object = hash(serde_json::to_vec(&("file", file, size))?);
                children
                    .entry(parent)
                    .or_default()
                    .insert(name(path)?, object);
            }
        }
        for (path, target) in &self.links {
            let parent = path.parent().context("missing link parent")?;
            let link = hash(serde_json::to_vec(&("link", tree::encode(target)?))?);
            children
                .entry(parent)
                .or_default()
                .insert(name(path)?, link);
        }
        for (path, mode) in self.directories.iter().rev() {
            let entries = children.remove(path.as_path()).unwrap_or_default();
            let id = hash(serde_json::to_vec(&("directory", mode, entries))?);
            ids.insert(tree::encode(path)?, id);
            if let Some(parent) = path.parent() {
                children.entry(parent).or_default().insert(name(path)?, id);
            }
        }
        Ok(ids)
    }
}

/// Inspect metadata without requesting a single file object.
pub(crate) fn inspect(gctx: &GlobalContext, id: &str, from: Option<&str>) -> CargoResult<String> {
    let id = ContentHash::from_hex(id).context("invalid virtual snapshot ID")?;
    with_snapshot(gctx, id, |_, manifest, _, _| manifest.describe(gctx, from))
}

/// A preview never registers the mutable tree.
pub(crate) fn preview(
    gctx: &GlobalContext,
    source: &Path,
    excluded: &[PathBuf],
    include: &[PathBuf],
    from: Option<&str>,
    directories: bool,
) -> CargoResult<String> {
    let excluded: BTreeSet<_> = excluded
        .iter()
        .filter_map(|p| p.strip_prefix(source).ok())
        .collect();
    let mut current = Capture::selected(Operation::Describe, source, excluded.clone(), include)?;
    if directories {
        current.transport = Some(Box::new(current.directory_graph(None)?));
    }
    let description = current.describe(gctx, from)?;
    if from.is_some() {
        ensure!(
            Capture::selected(Operation::Describe, source, excluded, include)?.id()?
                == current.id()?,
            "virtual snapshot source changed during comparison"
        );
    }
    Ok(description)
}
