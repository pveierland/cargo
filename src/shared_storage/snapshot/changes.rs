//! Updates between explicitly named immutable generations. The baseline is
//! the verified manifest, never a pathname, inode, timestamp or watcher.
//! A live checkout still requires a complete scan.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use serde::Serialize;

use super::{ContentHash, MAX_ENTRIES, Manifest, register, tree, with_snapshot};
use crate::{CargoResult, GlobalContext};

#[derive(Serialize)]
pub(super) struct Changes {
    baseline: ContentHash,
    added: BTreeSet<String>,
    removed: BTreeSet<String>,
    modified: BTreeSet<String>,
    added_bytes: u64,
}

impl Manifest {
    fn names(&self) -> BTreeSet<&String> {
        self.directories
            .keys()
            .chain(self.files.keys())
            .chain(self.links.keys())
            .collect()
    }

    pub(super) fn changes(&self, gctx: &GlobalContext, from: &str) -> CargoResult<Changes> {
        let baseline = ContentHash::from_hex(from)?;
        with_snapshot(gctx, baseline, |_, old, _, _| {
            old.validate()?;
            let previous = old.names();
            let next = self.names();
            Ok(Changes {
                baseline,
                added: next.difference(&previous).map(|s| (*s).clone()).collect(),
                removed: previous.difference(&next).map(|s| (*s).clone()).collect(),
                modified: next
                    .intersection(&previous)
                    .copied()
                    .filter(|&name| {
                        self.files.get(name) != old.files.get(name)
                            || self.directories.get(name) != old.directories.get(name)
                            || self.links.get(name) != old.links.get(name)
                    })
                    .cloned()
                    .collect(),
                added_bytes: self
                    .sizes
                    .iter()
                    .filter(|(hash, _)| !old.sizes.contains_key(hash))
                    .map(|(_, n)| *n)
                    .sum(),
            })
        })
    }

    fn prune(&mut self, edits: &BTreeMap<PathBuf, Option<ContentHash>>) -> CargoResult<()> {
        let tree = self.validate()?;
        ensure!(
            tree.directories.contains_key(Path::new("")),
            "snapshot updates require a directory baseline"
        );
        for (path, id) in edits {
            if id.is_none() {
                ensure!(
                    tree.files.contains_key(path)
                        || tree.directories.contains_key(path)
                        || tree.links.contains_key(path),
                    "missing virtual snapshot member {}",
                    path.display()
                );
            }
            if let Some(parent) = path.parent() {
                ensure!(
                    tree.directories.contains_key(parent)
                        && !parent.ancestors().any(|p| edits.contains_key(p)),
                    "overlapping updates or missing snapshot parent"
                );
            }
        }
        let mut removed = BTreeSet::new();
        for path in tree
            .directories
            .keys()
            .chain(tree.files.keys())
            .chain(tree.links.keys())
        {
            if path.ancestors().any(|p| edits.contains_key(p)) {
                removed.insert(tree::encode(path)?);
            }
        }
        self.directories.retain(|path, _| !removed.contains(path));
        self.files.retain(|path, _| !removed.contains(path));
        self.links.retain(|path, _| !removed.contains(path));
        let retained = self
            .files
            .values()
            .map(|file| file.hash)
            .collect::<BTreeSet<_>>();
        self.sizes.retain(|hash, _| retained.contains(hash));
        Ok(())
    }

    fn graft(&mut self, path: &Path, child: &Manifest) -> CargoResult<()> {
        ensure!(
            self.len() + child.len() <= MAX_ENTRIES,
            "too many virtual snapshot members"
        );
        let tree = child.validate()?;
        let join = |subpath: &Path| {
            if subpath.as_os_str().is_empty() {
                tree::encode(path)
            } else {
                tree::encode(&path.join(subpath))
            }
        };
        for (name, mode) in tree.directories {
            self.directories.insert(join(&name)?, mode);
        }
        for (name, (file, size)) in tree.files {
            self.files.insert(join(&name)?, file.clone());
            self.sizes.insert(file.hash, size);
        }
        for (name, target) in tree.links {
            self.links.insert(join(&name)?, tree::encode(&target)?);
        }
        Ok(())
    }
}

/// Resolve the complete change set against a single baseline. Accept only
/// disjoint, canonical relative names. Register the result after resolving
/// retained blobs in their original provider roots, under the store GC pin.
pub(crate) fn derive(
    gctx: &GlobalContext,
    from: &str,
    put: &[OsString],
    remove: &[PathBuf],
    expected: Option<&str>,
) -> CargoResult<String> {
    let mut edits = BTreeMap::new();
    let mut add = |path: &Path, id| -> CargoResult<()> {
        let name = tree::decode(&tree::encode(path)?)?;
        ensure!(
            edits.insert(name, id).is_none(),
            "duplicate virtual snapshot update"
        );
        Ok(())
    };
    for item in put {
        let bytes = item.as_bytes();
        let split = bytes
            .iter()
            .rposition(|&b| b == b'=')
            .context("expected PATH=ID")?;
        let path = Path::new(std::ffi::OsStr::from_bytes(&bytes[..split]));
        add(
            path,
            Some(ContentHash::from_hex(std::str::from_utf8(
                &bytes[split + 1..],
            )?)?),
        )?;
    }
    for path in remove {
        add(path, None)?;
    }
    ensure!(
        !edits.is_empty() && edits.len() <= 256,
        "expected 1 to 256 virtual snapshot updates"
    );
    with_snapshot(
        gctx,
        ContentHash::from_hex(from)?,
        |store, base, reader, _| {
            let mut result = Manifest {
                directories: base.directories.clone(),
                files: base.files.clone(),
                links: base.links.clone(),
                sizes: base.sizes.clone(),
                ..Manifest::default()
            };
            result.prune(&edits)?;
            // The resulting root has no provider index yet. Fetch only the
            // references we keep, without reconstructing a working directory.
            reader.prepare(&base, &result.sizes)?;
            for (path, id) in edits {
                if let Some(id) = id {
                    with_snapshot(gctx, id, |_, child, reader, _| {
                        result.graft(&path, &child)?;
                        result.id()?;
                        reader.prepare(&child, &child.sizes).map(drop)
                    })?;
                }
            }
            result.validate()?;
            result.id()?;
            let result = if base.transport.is_some() {
                result.directory_graph(Some(store))?
            } else {
                result
            };
            // Check the final representation, including directory pages. Even an
            // unindexed manifest can be inspected by ID once it reaches the store.
            if expected.is_some() {
                super::check_expected(&result.id()?.to_string(), expected)?;
            }
            let (id, _pin) = store.write_manifest(&result)?;
            register(store, id)?;
            Ok(id.to_string())
        },
    )
}
