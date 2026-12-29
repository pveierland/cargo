//! File contents alone cannot replay stat, readlink or a traversal through
//! an empty directory. Record these predicates only for source paths actually
//! accessed after loading a macro. They never authorize a new source of bytes.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::ops::Bound::{Included, Unbounded};
use std::path::Path;

use cargo_util::{Access, paths};
use filetime::FileTime;

use super::super::{
    CandidateFile, ContentHash, InputDigest, KeyHasher, MacroInput, SourceLinks, effects,
};
use super::{Known, Recipe, Reviewed, RootedPath, UncoveredInput};

const MACRO_OBSERVED_PACKAGE_DOMAIN: &str = "macro-observed-package-v1";
const MACRO_OBSERVED_PATH_DOMAIN: &str = "macro-observed-path-v1";

impl Reviewed {
    pub(super) fn observe(
        &mut self,
        path: RootedPath,
        len: usize,
        budget: &mut usize,
    ) -> Result<(), UncoveredInput> {
        if self.paths.contains(&path) {
            return Ok(());
        }
        if self.paths.len() >= 4096 || len > *budget {
            return Err(UncoveredInput::Excessive);
        }
        *budget -= len;
        self.paths.insert(path);
        Ok(())
    }
}

// Keep the trailing slash or dot, since lstat and readlink follow a
// directory link with that spelling. Path::strip_prefix can remove them.
fn relative(root: &Path, path: &Path) -> Option<Vec<u8>> {
    let bytes = paths::path2bytes(path).ok()?;
    let prefix = paths::path2bytes(root).ok()?;
    // Location::of appends the unresolved tail, even when it is empty.
    let prefix = prefix.strip_suffix(b"/").unwrap_or(prefix);
    let tail = bytes.strip_prefix(prefix)?;
    if tail.is_empty() {
        return Some(Vec::new());
    }
    let name = tail.strip_prefix(b"/")?;
    if name.is_empty() {
        return Some(b".".to_vec());
    }
    (!name.starts_with(b"/")).then(|| name.to_vec())
}

impl Known<'_> {
    // rustc also writes through the physical names of its private
    // directories. Only translate the package location and the direct
    // output link verified by the source walk. A deeper link can redirect
    // a compiler directory into an otherwise ordinary source tree.
    fn private_output(&self, path: &Path) -> bool {
        let recipe = &self.request.recipe;
        let Some(SourceLinks::Workspace { outputs, .. }) = &recipe.links else {
            return false;
        };
        let target = outputs.get(&recipe.build).unwrap_or(&recipe.build);
        if target.parent() != Some(recipe.package.as_path()) || !recipe.excluded.contains(target) {
            return false;
        }
        let Some(name) = target.file_name() else {
            return false;
        };
        let Ok(relative) = path
            .strip_prefix(&self.package)
            .and_then(|p| p.strip_prefix(name))
        else {
            return false;
        };
        if relative
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return false;
        }
        std::iter::once(&recipe.output)
            .chain(&recipe.incremental)
            .any(|root| {
                root.strip_prefix(&recipe.build)
                    .is_ok_and(|suffix| relative.starts_with(suffix))
            })
    }

    pub(super) fn observe(
        &self,
        access: &Access,
        reviewed: &mut Reviewed,
        budget: &mut usize,
    ) -> Result<(), UncoveredInput> {
        let path = match access {
            Access::Open(path)
            | Access::Inspect(path)
            | Access::List(path)
            | Access::Modify(path)
            | Access::Replace(path)
            | Access::CreateDirectory(path) => path,
            _ => return Ok(()),
        };
        let recipe = &self.request.recipe;
        let reject = || UncoveredInput::File(path.clone());
        let cwd = [&recipe.cwd, &self.cwd]
            .into_iter()
            .find(|root| path.starts_with(root));
        // A compiler can inspect ancestors while resolving a source. The
        // package root itself can be a link that the walker never visits.
        let inspect = matches!(access, Access::Inspect(_));
        // Walking an already anchored cwd-relative name does not inspect
        // the absolute prefixes above cwd. Treating those as external
        // arguments would bind every consumer to its build directory.
        let names = if cwd.is_some() {
            &self.external
        } else {
            &self.absolute
        };
        let external = self.external.contains(path)
            || (inspect
                && names
                    .range::<Path, _>((Included(path.as_path()), Unbounded))
                    .next()
                    .is_some_and(|file| file.starts_with(path)));
        let ancestor = inspect
            && cwd.is_some()
            && (recipe.package.starts_with(path) || self.package.starts_with(path));
        // A complete OUT_DIR snapshot contains files but omits empty
        // directories. Anchor these observations to the producer too.
        let generated = recipe
            .dependencies
            .script_outputs()
            .chain(recipe.dependencies.generated_trees())
            .enumerate()
            .find(|(_, dir)| path.starts_with(dir));
        if generated.is_none()
            && self.trees.iter().any(|(root, resolved)| {
                root != resolved
                    && path.starts_with(resolved)
                    && recipe.dependencies.generated_trees().any(|dir| dir == root)
            })
        {
            // The actual tree may have a private or linked location. Its
            // physical name can survive after OUT_DIR moves elsewhere.
            return Err(reject());
        }
        if !external && !ancestor && generated.is_none() {
            // A package can itself live under the build directory, as
            // during cargo package verification. Skip only output trees
            // below the package, never a common ancestor of its sources.
            let source = [&recipe.package, &self.package].into_iter().any(|root| {
                path.starts_with(root)
                    && !std::iter::once(&recipe.build)
                        .chain(&self.request.build_alias)
                        .any(|dir| dir.starts_with(root) && path.starts_with(dir))
            });
            if !source || self.private_output(path) {
                return Ok(());
            }
        }
        // A sorted file snapshot cannot prove directory iteration order.
        // Modify includes read-write opens (and thus descriptor queries)
        // but also creation and truncation. A hit cannot replay writes.
        if !matches!(access, Access::Open(_) | Access::Inspect(_)) {
            return Err(reject());
        }
        let anchor = if let Some((index, dir)) = generated {
            let rel = relative(dir, path).ok_or_else(reject)?;
            RootedPath::BuildScriptOut { index, rel }
        } else if let Some(root) = cwd {
            let mut relative = relative(root, path).ok_or_else(reject)?;
            if relative.is_empty() && root != &recipe.cwd {
                // The recorder reported the physical cwd. Inspect the
                // directory itself even when the logical cwd is a link.
                relative.push(b'.');
            }
            // A resolved package name is not interchangeable with a
            // separately retargetable logical name. A linked workspace
            // alone still has the same relative name in either spelling.
            // Keep an empty Cwd for an actual read of the logical root,
            // but do not invent such a read for a cwd-relative lookup.
            if !external
                && recipe.package != recipe.cwd
                && path.starts_with(&self.package)
                && !path.starts_with(&recipe.package)
            {
                let package = recipe
                    .package
                    .strip_prefix(&recipe.cwd)
                    .map_err(|_| reject())?;
                let name =
                    RootedPath::Cwd(paths::path2bytes(package).map_err(|_| reject())?.to_owned());
                reviewed.observe(name, package.as_os_str().len(), budget)?;
            }
            RootedPath::Cwd(relative)
        } else if external {
            RootedPath::Absolute(paths::path2bytes(path).map_err(|_| reject())?.to_owned())
        } else {
            return Err(reject());
        };
        reviewed.observe(anchor, path.as_os_str().len(), budget)
    }
}

/// Keep the kernel spelling, including cancelled directories. A lexical
/// depth check alone cannot prove that a link followed by ".." stayed
/// within the tree. Check each prefix through the last parent traversal
/// again when restoring, including in a different producer tree.
fn generated_path(root: &Path, name: &Path) -> Option<std::path::PathBuf> {
    super::super::relative_depth(name)?;
    if let Some(prefix) = name.ancestors().find(|path| path.ends_with("..")) {
        let mut current = root.to_owned();
        for component in prefix.components() {
            current.push(component);
            if !current.symlink_metadata().ok()?.is_dir() {
                return None;
            }
        }
    }
    Some(root.join(name))
}

impl Recipe {
    /// Index entries require strictly increasing, unique paths. Keep the
    /// original content predicate when a macro also inspected a dep-info
    /// input. Only that content predicate is a makefile prerequisite.
    pub(in super::super) fn record_macro_paths(
        &self,
        inputs: &mut Vec<CandidateFile>,
        paths: BTreeSet<RootedPath>,
        started: FileTime,
    ) -> Option<()> {
        let sorted = inputs.len();
        for path in paths {
            let observation = self.macro_path_digest(&path, Some(started))?;
            if let Ok(index) = inputs[..sorted].binary_search_by(|input| input.path.cmp(&path)) {
                let input = match &inputs[index].digest {
                    InputDigest::Blake3(contents) => MacroInput::Contents(*contents),
                    InputDigest::Immutable(target) => MacroInput::Immutable(target.clone()),
                    _ => return None,
                };
                inputs[index].digest = InputDigest::MacroPath { observation, input };
            } else {
                inputs.push(CandidateFile {
                    path,
                    digest: InputDigest::MacroPath {
                        observation,
                        input: MacroInput::PathOnly,
                    },
                });
            }
        }
        if inputs.len() != sorted {
            inputs.sort_by(|a, b| a.path.cmp(&b.path));
        }
        Some(())
    }

    fn macro_path_digest(
        &self,
        name: &RootedPath,
        started: Option<FileTime>,
    ) -> Option<ContentHash> {
        let path = match name {
            // Appending an empty path adds a slash and dereferences a link.
            RootedPath::Cwd(relative) if relative.is_empty() => self.cwd.clone(),
            RootedPath::BuildScriptOut { index, rel } => {
                let root = self
                    .dependencies
                    .script_outputs()
                    .chain(self.dependencies.generated_trees())
                    .nth(*index)?;
                if rel.is_empty() {
                    root.to_owned()
                } else {
                    let name = paths::bytes2path(rel).ok()?;
                    generated_path(root, &name)?
                }
            }
            _ => self.recorded_path(name)?,
        };
        let cwd = matches!(name, RootedPath::Cwd(_)).then_some(self.cwd.as_path());
        let state = digest(&path, started, cwd)?;
        if path != self.package {
            return Some(state);
        }
        // Compiler accesses through a resolved member name remain covered
        // only if the same relative path still names the package.
        let real = path.canonicalize().ok()?;
        let cwd = self.cwd.canonicalize().ok()?;
        let mut hash = KeyHasher::new(MACRO_OBSERVED_PACKAGE_DOMAIN);
        hash.hash_field("entry", b"", state);
        hash.field(
            "resolved",
            real.strip_prefix(&cwd)
                .unwrap_or(&real)
                .as_os_str()
                .as_encoded_bytes(),
        );
        Some(hash.finish_hash())
    }

    pub(in super::super) fn macro_path_matches(
        &self,
        input: &CandidateFile,
        started: Option<FileTime>,
    ) -> bool {
        let InputDigest::MacroPath {
            observation,
            input: condition,
        } = &input.digest
        else {
            return true;
        };
        if self.macro_path_digest(&input.path, started) != Some(*observation) {
            return false;
        }
        match condition {
            MacroInput::PathOnly => true,
            // Publication checks ctime against the start of compilation.
            // Restoration compares bytes before and after staging even
            // when a replacement has identical permissions and size.
            MacroInput::Contents(expected) => {
                started.is_some()
                    || self
                        .recorded_path(&input.path)
                        .and_then(|path| self.cache.artifacts.digest(&path, self.storage()))
                        == Some(*expected)
            }
            MacroInput::Immutable(expected) => self
                .recorded_path(&input.path)
                .and_then(|path| self.cache.immutable.recorded(&path))
                .is_some_and(|target| {
                    paths::path2bytes(&target).is_ok_and(|bytes| bytes == expected)
                }),
        }
    }
}

fn digest(path: &Path, started: Option<FileTime>, cwd: Option<&Path>) -> Option<ContentHash> {
    // Use the kernel traversal, not lexical normalization. In particular
    // feature/../value requires a searchable directory named feature.
    let mut hash = KeyHasher::new(MACRO_OBSERVED_PATH_DOMAIN);
    let mode = |path: &Path, meta: &std::fs::Metadata| {
        effects::observed_mode(path, meta, started)
            .ok()
            .map(u32::to_le_bytes)
    };
    // During recording, a directory removed and re-created around rustc
    // can hide a failed read even if the eventual file never changed.
    if started.is_some() {
        for prefix in path.ancestors().filter(|p| p.ends_with("..")) {
            let dir = prefix.parent()?;
            let entry = dir.symlink_metadata().ok()?;
            mode(dir, &entry)?;
            if entry.is_symlink() {
                mode(dir, &dir.metadata().ok()?)?;
            }
        }
    }
    let entry = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            // rustc can probe a/b/mod.rs when a itself is absent.
            // Bind the first missing component as well as the parent
            // that could have gained or lost it during compilation.
            for parent in path.ancestors().skip(1) {
                let entry = match parent.symlink_metadata() {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == error.kind() => continue,
                    Err(_) => return None,
                };
                let suffix = path.strip_prefix(parent).ok()?;
                if !suffix
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                {
                    return None;
                }
                hash.field("missing", suffix.as_os_str().as_encoded_bytes());
                let meta = if entry.is_symlink() {
                    // A lookup relative to cwd starts at the directory,
                    // not the link by which Cargo reached it. Still check
                    // for a concurrent retarget. A readlink of cwd itself
                    // has a separate observation of its literal spelling.
                    let link_mode = mode(parent, &entry)?;
                    if cwd != Some(parent) {
                        hash.field("parent-link-mode", &link_mode);
                        hash.field(
                            "parent-link",
                            parent.read_link().ok()?.as_os_str().as_encoded_bytes(),
                        );
                    }
                    parent.metadata().ok()?
                } else {
                    entry
                };
                let tag = match error.kind() {
                    ErrorKind::NotFound if meta.is_dir() => "parent",
                    ErrorKind::NotADirectory if meta.is_file() => "not-directory",
                    _ => return None,
                };
                hash.field(tag, &mode(parent, &meta)?);
                return Some(hash.finish_hash());
            }
            return None;
        }
        Err(_) => return None,
    };
    let meta = if entry.is_symlink() {
        hash.field("link-mode", &mode(path, &entry)?);
        hash.field(
            "link",
            path.read_link().ok()?.as_os_str().as_encoded_bytes(),
        );
        path.metadata().ok()?
    } else {
        entry
    };
    if meta.is_file() {
        hash.field("file", &mode(path, &meta)?);
        hash.field("size", &meta.len().to_le_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            hash.field("links", &meta.nlink().to_le_bytes());
        }
    } else if meta.is_dir() {
        hash.field("directory", &mode(path, &meta)?);
    } else {
        return None;
    }
    Some(hash.finish_hash())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn digest(path: &Path, started: Option<FileTime>) -> Option<ContentHash> {
        super::digest(path, started, None)
    }

    #[test]
    fn missing_children_follow_the_cwd_but_keep_other_link_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let view = root.join("view");
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        symlink("source", &view).unwrap();
        let missing = view.join("feature");
        let relative = || super::digest(&missing, None, Some(&view)).unwrap();
        let first = relative();
        let absolute = digest(&missing, None).unwrap();
        let link = super::digest(&view, None, Some(&view)).unwrap();
        fs::remove_file(&view).unwrap();
        symlink("./source", &view).unwrap();
        assert_eq!(relative(), first);
        assert_eq!(digest(&source.join("feature"), None).unwrap(), first);
        assert_ne!(digest(&missing, None).unwrap(), absolute);
        assert_ne!(super::digest(&view, None, Some(&view)).unwrap(), link);
        fs::create_dir(source.join("feature")).unwrap();
        assert_ne!(relative(), first);
    }

    #[test]
    fn observations_keep_the_last_component_and_intermediate_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let link = root.join("link");
        let real = root.join("real");
        fs::create_dir(&real).unwrap();
        symlink("real", &link).unwrap();
        let dotted = link.join(".");
        assert_eq!(relative(&root.join(""), &dotted).unwrap(), b"link/.");
        let link_state = digest(&link, None).unwrap();
        assert_ne!(digest(&dotted, None).unwrap(), link_state);
        fs::remove_file(&link).unwrap();
        symlink("./real", &link).unwrap();
        assert_ne!(digest(&link, None).unwrap(), link_state);
        let missing = link.join("unix/mod.rs");
        let absent = digest(&missing, None).unwrap();
        fs::create_dir(real.join("unix")).unwrap();
        assert_ne!(digest(&missing, None).unwrap(), absent);
        assert!(digest(&missing.join("../other"), None).is_none());
    }

    #[test]
    fn generated_root_observations_keep_the_walk_inside_the_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(relative(root, &root.join("")).unwrap(), b".");
        let path = |name: &str| generated_path(root, Path::new(name));
        assert_eq!(path(".").unwrap().as_os_str(), root.join(".").as_os_str());
        assert!(path("missing/..").is_none());
        assert!(path("../elsewhere").is_none());
        fs::create_dir(root.join("dir")).unwrap();
        assert_eq!(
            path("dir/..").unwrap().as_os_str(),
            root.join("dir/..").as_os_str()
        );
        assert!(path("dir/../..").is_none());
        symlink("dir", root.join("link")).unwrap();
        assert!(path("link/..").is_none());
        fs::create_dir(root.join("dir/nested")).unwrap();
        assert!(path("link/nested/../..").is_none());
    }

    #[test]
    fn missing_and_blocked_lookups_are_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        let child = file.join("nested/child");
        fs::write(&file, b"").unwrap();
        let blocked = digest(&child, None).unwrap();
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert_ne!(digest(&child, None).unwrap(), blocked);
    }

    #[test]
    fn observations_include_permissions_size_and_hard_link_count() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        fs::write(&file, b"same").unwrap();
        let state = || digest(&file, None).unwrap();
        let initial = state();
        let mode = file.metadata().unwrap().permissions().mode();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode ^ 0o100)).unwrap();
        let executable = state();
        assert_ne!(executable, initial);
        fs::hard_link(&file, tmp.path().join("second")).unwrap();
        let linked = state();
        assert_ne!(linked, executable);
        fs::write(&file, b"longer").unwrap();
        assert_ne!(state(), linked);
        assert!(digest(&file, Some(FileTime::from_unix_time(1, 0))).is_none());
    }

    #[test]
    fn repeated_observations_share_the_budget() {
        let mut reviewed = Reviewed::default();
        let mut budget = 5;
        let path = RootedPath::Cwd(b"input".to_vec());
        reviewed.observe(path.clone(), 5, &mut budget).unwrap();
        reviewed.observe(path, 5, &mut budget).unwrap();
        assert_eq!(
            reviewed.observe(RootedPath::Cwd(b"x".to_vec()), 1, &mut budget),
            Err(UncoveredInput::Excessive)
        );
        assert_eq!(reviewed.paths.len(), 1);
    }
}
