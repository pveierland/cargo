//! Explicit source selection for a closed set of plain Rust libraries.
//! No dependency resolution, configuration loading or tool execution here.
//! The resulting snapshot represents check --workspace --lib --frozen only.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use cargo_util::paths;

use super::{LibraryInputs, library};
use crate::shared_storage::{keys::ContentHash, snapshot};
use crate::{CargoResult, GlobalContext};

type Files = BTreeMap<PathBuf, ContentHash>;

/// How an explicit virtual source capture chooses the files to keep.
pub enum VirtualSelection<'a> {
    /// Include the given paths, or everything when no paths are specified.
    Include(&'a [PathBuf]),
    /// Require a self-contained, dependency-closed library workspace.
    LibraryChecks,
}

pub(super) struct Selection<'a> {
    pub paths: Cow<'a, [PathBuf]>,
    files: Option<Files>,
}

impl<'a> VirtualSelection<'a> {
    pub(super) fn resolve(
        self,
        root: &Path,
        publish: bool,
        expected: Option<&str>,
    ) -> CargoResult<Selection<'a>> {
        match self {
            Self::Include(include) => Ok(Selection {
                paths: Cow::Borrowed(include),
                files: None,
            }),
            Self::LibraryChecks => {
                ensure!(
                    !publish || expected.is_some(),
                    "publishing library inputs requires --expect with a reviewed ID"
                );
                let files = workspace_files(root).context(
                    "--library-inputs requires a locked workspace of plain Rust libraries with explicit local members",
                )?;
                Ok(Selection {
                    paths: Cow::Owned(files.keys().cloned().collect()),
                    files: Some(files),
                })
            }
        }
    }
}

impl Selection<'_> {
    pub(super) fn verify(
        &self,
        gctx: &GlobalContext,
        root: &Path,
        id: Option<&str>,
    ) -> CargoResult<()> {
        if let Some(expected) = &self.files {
            ensure!(
                workspace_files(root).as_ref() == Some(expected),
                "library inputs changed during capture"
            );
            if let Some(id) = id {
                snapshot::check_selected_files(gctx, id, expected)?;
            }
        }
        Ok(())
    }
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

fn record(root: &Path, file: &Path, files: &mut Files) -> Option<Vec<u8>> {
    let mut limit = 1024 * 1024;
    let bytes = library::read(&root.join(file), &mut limit)?;
    let digest = ContentHash::of_bytes(&bytes);
    if files
        .insert(file.to_owned(), digest)
        .is_some_and(|d| d != digest)
    {
        return None;
    }
    Some(bytes)
}

fn manifest(root: &Path, package: &Path, files: &mut Files) -> Option<toml::Table> {
    if !absent(&root.join(package).join(".cargo")) {
        return None;
    }
    let bytes = record(root, &package.join("Cargo.toml"), files)?;
    std::str::from_utf8(&bytes).ok()?.parse().ok()
}

fn workspace_files(root: &Path) -> Option<Files> {
    workspace(root).map(|(files, _)| files)
}

/// All possible edges, including optional dependencies. The manifest and
/// lockfile bytes in the sealed source bind the feature definitions.
pub(super) type Dependencies = BTreeMap<String, BTreeSet<String>>;

pub(super) fn workspace(root: &Path) -> Option<(Files, Dependencies)> {
    let mut names = BTreeMap::new();
    let mut edges = BTreeMap::new();
    let mut files = Files::new();
    record(root, Path::new("Cargo.lock"), &mut files)?;
    let mut top = manifest(root, Path::new(""), &mut files)?;
    let workspace = top.remove("workspace")?;
    let workspace = workspace.as_table()?;
    if workspace
        .keys()
        .any(|key| !matches!(key.as_str(), "members" | "resolver"))
    {
        return None;
    }
    let mut members = BTreeSet::new();
    if let Some(paths) = workspace.get("members") {
        for entry in paths.as_array()? {
            let path = entry.as_str()?;
            // Literal child packages only. In particular do not interpret a
            // glob or follow a path through an undeclared parent directory.
            if path.starts_with('.')
                || !super::inputs::valid_name(path)
                || !members.insert(PathBuf::from(path))
            {
                return None;
            }
        }
    }
    if !top.is_empty() {
        members.insert(PathBuf::new());
    }
    if members.is_empty() || members.len() > 64 {
        return None;
    }
    for member in &members {
        let package = root.join(member);
        if !absent(&package.join("build.rs")) {
            return None;
        }
        let mut table = if member.as_os_str().is_empty() {
            std::mem::take(&mut top)
        } else {
            manifest(root, member, &mut files)?
        };
        let metadata = table.remove("package")?;
        let name = metadata.get("name")?.as_str()?.to_owned();
        names.insert(member.as_path(), name.clone());
        if edges.insert(name.clone(), BTreeSet::new()).is_some() {
            return None;
        }
        if metadata.as_table()?.keys().any(|key| {
            !matches!(
                key.as_str(),
                "name" | "version" | "edition" | "rust-version"
            )
        }) {
            return None;
        }
        // Feature selection can only remove edges from this closure.
        // Include optional members even when defaults disable them.
        if let Some(features) = table.remove("features") {
            for feature in features.as_table()?.values() {
                if !feature.as_array()?.iter().all(toml::Value::is_str) {
                    return None;
                }
            }
        }
        if let Some(deps) = table.remove("dependencies") {
            for dep in deps.as_table()?.values() {
                let dep = dep.as_table()?;
                let path = Path::new(dep.get("path")?.as_str()?);
                // Do not normalize through an omitted directory or symlink.
                let dest = paths::normalize_path(&package.join(path));
                let target = dest.strip_prefix(root).ok()?;
                let direct = if member.as_os_str().is_empty() {
                    target.to_owned()
                } else {
                    Path::new("..").join(target)
                };
                if dep.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "path"
                            | "optional"
                            | "default-features"
                            | "features"
                            | "package"
                            | "version"
                    )
                }) || !members.contains(target)
                    || path != direct
                {
                    return None;
                }
                edges.get_mut(&name)?.insert(target.to_owned());
            }
        }
        if !table.is_empty() {
            return None;
        }
        for (path, digest) in LibraryInputs::frozen(&package)?.files {
            if files
                .insert(member.join(path), digest)
                .is_some_and(|d| d != digest)
            {
                return None;
            }
        }
        if files.len() > 1024 {
            return None;
        }
    }
    let dependencies = edges
        .into_iter()
        .map(|(name, paths)| {
            let deps = paths
                .iter()
                .map(|p| names.get(p.as_path()).cloned())
                .collect::<Option<_>>()?;
            Some((name, deps))
        })
        .collect::<Option<_>>()?;
    Some((files, dependencies))
}
