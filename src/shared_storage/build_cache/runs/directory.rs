//! A native build run can be valid at its original virtual location even
//! when its output cannot be moved to a permanent, content-named folder.
//! Keep the ordinary writable directory and store only its file contents.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use same_file::Handle;

use super::super::script;
use super::*;
use crate::shared_storage::store::{MAX_MANIFEST, encode_manifest};

/// Bound the walk by the store's manifest budget, including the memory
/// required per name. A native SDK may contain thousands of short headers.
/// This limits the inventory. Check the actual serialized size separately
/// before writing any objects.
fn remaining_budget(bytes: usize, name: &Path) -> Option<usize> {
    bytes
        .checked_sub(size_of::<(PathBuf, StoredFile)>())?
        .checked_sub(name.as_os_str().len())
}

/// Paths a build script can receive through native dependency metadata.
pub(super) struct Layout {
    pub(super) path: PathBuf,
    pub(super) native: bool,
    pub(super) outputs: Vec<PathBuf>,
}

impl Layout {
    pub(super) fn new(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Box<Self>> {
        // A direct dependency can forward another library's output directory.
        // Follow only the edges that pass build script metadata, once per unit.
        let mut seen = cargo_util::collections::HashSet::default();
        let mut pending = vec![unit];
        let mut outputs = Vec::new();
        while let Some(script) = pending.pop() {
            for dep in runner.unit_deps(script) {
                if dep.unit.mode.is_run_custom_build()
                    && seen.insert(runner.bcx.unit_to_index[&dep.unit])
                {
                    outputs.push(runner.files().out_dir(&dep.unit));
                    pending.push(&dep.unit);
                }
            }
        }
        let native = native_output_candidate(unit);
        if !native && outputs.is_empty() {
            return None;
        }
        outputs.sort_unstable();
        outputs.dedup();
        Some(Box::new(Self {
            path: runner.files().build_script_run_dir(unit),
            native,
            outputs,
        }))
    }

    /// Keep only actual, literal metadata paths supplied to this command.
    /// An unrelated consumer keeps its usual folder and rerun policy.
    pub(super) fn select(&mut self, cmd: &ProcessBuilder) -> bool {
        self.outputs.retain(|root| {
            cmd.get_envs().iter().any(|(name, value)| {
                (name.starts_with("DEP_") || name.starts_with("CARGO_DEP_"))
                    && value.as_deref().is_some_and(|v| advertised(root, v))
            }) && root
                .canonicalize()
                .is_ok_and(|p| p.as_os_str() == root.as_os_str())
                && root.is_dir()
        });
        self.native || !self.outputs.is_empty()
    }
}

fn advertised(root: &Path, value: &OsStr) -> bool {
    let root = root.as_os_str();
    value == root
        || value
            .as_encoded_bytes()
            .strip_prefix(root.as_encoded_bytes())
            .and_then(|rest| rest.strip_prefix(b"/"))
            .is_some_and(|suffix| {
                suffix
                    .split(|&b| b == b'/')
                    .all(|component| component != b"..")
            })
}

/// Pin both empty directories through observation or staging. The lease
/// protects this unit from other Cargo builds but not from the script itself.
pub(super) struct Destination {
    parent: Handle,
    out: Handle,
    run: Handle,
    temporary: PathBuf,
    mode: u32,
    executable: ContentHash,
}

/// Only ordinary files and directories with reproducible permissions. Avoid
/// broadening the recipient's permissions via a mode from a different umask.
#[cfg(unix)]
fn directory_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;

    let meta = path.symlink_metadata().ok()?;
    meta.is_dir().then_some(meta.mode() & 0o7777)
}

#[cfg(not(unix))]
fn directory_mode(_: &Path) -> Option<u32> {
    None
}

/// Keep uniform trees byte-compatible. For mixed trees, wrap the entries
/// so older readers cannot silently ignore a restriction on a directory.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum OutputTree {
    Uniform {
        directories: BTreeSet<PathBuf>,
        links: BTreeMap<PathBuf, PathBuf>,
    },
    Mixed {
        entries: Tree,
        modes: BTreeMap<String, u32>,
    },
}

struct Inventory {
    hard_links: BTreeMap<PathBuf, PathBuf>,
    modes: BTreeMap<String, u32>,
}

fn restricted(root: u32, mode: u32) -> bool {
    mode != root && mode & !root == 0 && mode & 0o700 == 0o700
}

fn valid_modes(root: u32, dirs: &BTreeSet<PathBuf>, modes: &BTreeMap<String, u32>) -> bool {
    modes.iter().all(|(name, &mode)| {
        let path = Path::new(name);
        restricted(root, mode) && script::declared_path(path, dirs) && dirs.contains(path)
    })
}

impl Destination {
    pub(super) fn capture(
        surroundings: &Surroundings,
        cmd: &ProcessBuilder,
        out: &Path,
        layout: &Layout,
        executable: ContentHash,
        hash: &mut KeyHasher,
    ) -> Result<Box<Self>, NativeOutput> {
        let parent = out.parent().ok_or(NativeOutput::Location)?;
        let temporary = surroundings
            .logical_temporary(out)
            .ok_or(NativeOutput::Temporary)?;
        let permissions = directory_mode(out).ok_or(NativeOutput::Location)?;
        let run = layout.path.as_path();
        // Keep the native producer's request stable even when this
        // checkout already has a run record. A consumer may ignore the
        // dependency path and use its usual permanent folder instead.
        if layout.native {
            Self::bind(hash, out, &temporary, permissions, &layout.outputs);
        }
        if cmd.get_env("OUT_DIR").as_deref() != Some(out.as_os_str())
            || parent.join("out") != out
            || parent.join("run") != run
            || !parent
                .canonicalize()
                .is_ok_and(|p| p.as_os_str() == parent.as_os_str())
        {
            return Err(NativeOutput::Location);
        }
        let run_mode = directory_mode(run).ok_or(NativeOutput::Location)?;
        if permissions > 0o777 || permissions & 0o700 != 0o700 || run_mode != permissions {
            return Err(NativeOutput::Permissions);
        }
        if !script::empty_directory(out) || !script::empty_directory(run) {
            return Err(NativeOutput::Destination);
        }
        if !absent(&temporary) {
            return Err(NativeOutput::Temporary);
        }
        let pin = |path: &Path| Handle::from_path(path).map_err(|_| NativeOutput::Location);
        Ok(Box::new(Self {
            parent: pin(parent)?,
            out: pin(out)?,
            run: pin(run)?,
            temporary,
            mode: permissions,
            executable,
        }))
    }

    fn bind(
        hash: &mut KeyHasher,
        out: &Path,
        temporary: &Path,
        mode: u32,
        dependencies: &[PathBuf],
    ) {
        hash.field("out", out.as_os_str().as_encoded_bytes());
        hash.field("temporary", temporary.as_os_str().as_encoded_bytes());
        hash.field("mode", &mode.to_le_bytes());
        for dep in dependencies {
            hash.field("dependency-out", dep.as_os_str().as_encoded_bytes());
        }
    }

    /// Only a consumer that embeds a dependency path needs the extra
    /// directory constraints. Its other results retain their existing key.
    pub(super) fn request_hash(&self, request: &Request) -> ContentHash {
        if request.recipe.private_native_output() {
            return request.digest;
        }
        let mut hash = KeyHasher::new(SCRIPT_DIRECTORY_DOMAIN);
        hash.hash_field("request", b"", request.digest);
        Self::bind(
            &mut hash,
            &request.out,
            &self.temporary,
            self.mode,
            request.dependency_outputs(),
        );
        hash.finish_hash()
    }

    fn recheck(&self, request: &Request) -> Result<(), NativeOutput> {
        if !absent(&self.temporary) {
            return Err(NativeOutput::Temporary);
        }
        let out = &request.out;
        let run = &request
            .recipe
            .fixed_run
            .as_ref()
            .ok_or(NativeOutput::Changed)?
            .path;
        let parent = out.parent().ok_or(NativeOutput::Changed)?;
        let same = |path: &Path, old: &Handle| Handle::from_path(path).is_ok_and(|new| &new == old);
        (same(parent, &self.parent)
            && same(out, &self.out)
            && same(run, &self.run)
            && parent
                .canonicalize()
                .is_ok_and(|p| p.as_os_str() == parent.as_os_str())
            && directory_mode(out) == Some(self.mode)
            && directory_mode(run) == Some(self.mode)
            && request.recipe.digest(&request.program) == Some(self.executable))
        .then_some(())
        .ok_or(NativeOutput::Changed)
    }

    fn accepts(&self, permissions: Option<u32>) -> bool {
        permissions.is_some_and(|mode| mode & !self.mode == 0 && mode & 0o400 != 0)
    }

    /// Reject external hard links. Internal links are recreated exclusively
    /// between verified files in a private staging directory.
    #[cfg(unix)]
    fn inventory(&self, root: &Path) -> Option<Inventory> {
        use std::os::unix::fs::MetadataExt;
        let mut files = BTreeMap::new();
        let mut modes = BTreeMap::new();
        let mut budget = MAX_MANIFEST as usize;
        for entry in walkdir::WalkDir::new(root).min_depth(1) {
            let entry = entry.ok()?;
            let name = entry.path().strip_prefix(root).ok()?;
            // The manifest represents output names as UTF-8.
            let spelling = name.to_str()?;
            budget = remaining_budget(budget, name)?;
            let meta = entry.metadata().ok()?;
            let mode = meta.mode() & 0o7777;
            if meta.is_dir() {
                if mode != self.mode {
                    if !restricted(self.mode, mode) {
                        return None;
                    }
                    budget = remaining_budget(budget, name)?;
                    modes.insert(spelling.to_owned(), mode);
                }
            } else if meta.is_file() {
                if !self.accepts(Some(mode)) {
                    return None;
                }
                if meta.nlink() > 1 {
                    let (count, names) = files
                        .entry((meta.dev(), meta.ino()))
                        .or_insert_with(|| (meta.nlink(), BTreeSet::new()));
                    if *count != meta.nlink() {
                        return None;
                    }
                    names.insert(name.to_owned());
                }
            } else if meta.is_symlink() {
                budget = budget.checked_sub(usize::try_from(meta.len()).ok()?)?;
            } else {
                return None;
            }
        }
        let mut links = BTreeMap::new();
        for (count, mut names) in files.into_values() {
            if count != names.len() as u64 {
                return None;
            }
            let first = names.pop_first()?;
            // Each alias repeats the source name in the manifest.
            budget = budget.checked_sub(names.len().checked_mul(first.as_os_str().len())?)?;
            links.extend(names.into_iter().map(|name| (name, first.clone())));
        }
        Some(Inventory {
            hard_links: links,
            modes,
        })
    }

    #[cfg(not(unix))]
    fn inventory(&self, _: &Path) -> Option<Inventory> {
        None
    }

    fn valid_tree(
        &self,
        tree: &Tree,
        files: &BTreeMap<PathBuf, StoredFile>,
        hard_links: &BTreeMap<PathBuf, PathBuf>,
        modes: &BTreeMap<String, u32>,
    ) -> bool {
        let dirs = &tree.directories;
        let links = &tree.links;
        let mut names = dirs
            .iter()
            .chain(files.keys())
            .chain(links.keys())
            .chain(hard_links.keys());
        !files.is_empty()
            && names
                .try_fold(MAX_MANIFEST as usize, |bytes, name| {
                    script::declared_path(name, dirs).then_some(())?;
                    remaining_budget(bytes, name)
                })
                .is_some()
            && files
                .iter()
                .all(|(name, file)| !dirs.contains(name) && self.accepts(file.mode))
            && hard_links.iter().all(|(name, source)| {
                !dirs.contains(name)
                    && !files.contains_key(name)
                    && script::declared_path(source, dirs)
                    && files.contains_key(source)
            })
            && valid_modes(self.mode, dirs, modes)
            && valid_links(tree, files, hard_links)
    }
}

/// Follow only declared sibling names in memory. An edge can end at a
/// directory because no link is ever used as the parent of a restored
/// entry. Links are installed last, preserving their literal targets.
fn valid_links(
    tree: &Tree,
    files: &BTreeMap<PathBuf, StoredFile>,
    hard_links: &BTreeMap<PathBuf, PathBuf>,
) -> bool {
    let stored = |name: &Path| {
        tree.directories.contains(name) || files.contains_key(name) || hard_links.contains_key(name)
    };
    // Each chain either reaches a stored entry or joins a checked chain.
    // Encountering the same origin twice detects a cycle without recursion.
    let mut origins = BTreeMap::new();
    for start in tree.links.keys() {
        if stored(start) {
            return false;
        }
        let mut name = start;
        loop {
            if let Some(previous) = origins.insert(name, start) {
                if previous == start {
                    return false;
                }
                break;
            }
            let target = &tree.links[name];
            if target.file_name() != Some(target.as_os_str()) {
                return false;
            }
            let sibling = name.with_file_name(target);
            if stored(&sibling) {
                break;
            }
            let Some((next, _)) = tree.links.get_key_value(&sibling) else {
                return false;
            };
            name = next;
        }
    }
    true
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Keep the common UTF-8 representation compact. Diagnostic bytes from
/// native tools need not be text and must survive a cache hit unchanged.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Stderr {
    Text(String),
    Binary { base64: String },
}

impl Stderr {
    fn capture(bytes: &[u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(text) => Self::Text(text.to_owned()),
            Err(_) => Self::Binary {
                base64: STANDARD.encode(bytes),
            },
        }
    }

    fn into_bytes(self) -> CargoResult<Vec<u8>> {
        Ok(match self {
            Self::Text(text) => text.into_bytes(),
            Self::Binary { base64 } => STANDARD.decode(base64)?,
        })
    }
}

pub(crate) struct Saved {
    pub(super) entry: ContentHash,
    pub(super) manifest: Manifest,
}

impl Request {
    fn usable_streams(&self, stdout: &str, stderr: &[u8]) -> bool {
        // Use the usual full manifest limit for an observed native run.
        if stdout.len() + stderr.len() > MAX_MANIFEST as usize
            || stdout.contains('\0')
            || stderr.contains(&0)
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Some(scanner) = self.recipe.surroundings.cache.physical_scanner()
            && (scanner.contains(stdout.as_bytes()) || scanner.contains(stderr))
        {
            return false;
        }
        true
    }

    pub(super) fn record_directory(
        &self,
        destination: &Destination,
        mut conditions: Conditions,
        output: &std::process::Output,
        started: FileTime,
        measurement: Option<&Measurement>,
    ) -> CargoResult<Verdict> {
        let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
            return Ok(Verdict::private_output(NativeOutput::Streams));
        };
        if !self.usable_streams(stdout, &output.stderr) {
            return Ok(Verdict::private_output(NativeOutput::Streams));
        }
        if let Err(reason) = destination.recheck(self) {
            return Ok(Verdict::private_output(reason));
        }
        let Some(Inventory { hard_links, modes }) = destination.inventory(&self.out) else {
            return Ok(Verdict::private_output(NativeOutput::Tree));
        };
        let (tree, mut files) = Self::collect_files(&self.out, |path, digest| {
            let meta = path.symlink_metadata()?;
            ensure!(meta.is_file(), "native output is no longer a file");
            Ok(StoredFile::new(digest, &meta))
        })?;
        for (name, source) in &hard_links {
            let link = files
                .remove(name)
                .context("native output link disappeared")?;
            ensure!(
                files
                    .get(source)
                    .is_some_and(|file| file.hash == link.hash && file.mode == link.mode),
                "native hard link changed during capture"
            );
        }
        if !destination.valid_tree(&tree, &files, &hard_links, &modes) {
            return Ok(Verdict::private_output(NativeOutput::Tree));
        }
        conditions.request = destination.request_hash(self);
        let manifest = Manifest {
            evidence: conditions,
            folder: None,
            result: RunResult::BuildDirectory {
                stdout: stdout.to_owned(),
                stderr: Stderr::capture(&output.stderr),
                times: timestamps::Times::capture(
                    &self.out,
                    tree.directories.iter().chain(files.keys()),
                    started,
                )?,
                tree: if modes.is_empty() {
                    OutputTree::Uniform {
                        directories: tree.directories,
                        links: tree.links,
                    }
                } else {
                    OutputTree::Mixed {
                        entries: tree,
                        modes,
                    }
                },
                hard_links,
            },
            files,
        };
        // Include the actual escaped names, timestamps, streams and inputs.
        // A tree too large to publish must not populate the object store.
        if encode_manifest(&manifest)?.len() as u64 > MAX_MANIFEST {
            tracing::debug!("native script output exceeds the manifest limit");
            return Ok(Verdict::private_output(NativeOutput::Size));
        }
        let store = &self.recipe.surroundings.cache.store;
        for (name, file) in &manifest.files {
            let stored = store.store_object(&self.out.join(name), file.hash)?;
            ensure!(stored.file == *file, "native output changed during capture");
        }
        let (entry, status) = self.publish(&manifest, measurement)?;
        Ok(Verdict::Recorded(entry, status))
    }

    /// No live output changes before all objects, directives and inputs
    /// have been checked. Failures here can still fall back to execution.
    pub(crate) fn stage_directory(
        &self,
        saved: Saved,
        cmd: &ProcessBuilder,
        parse: impl FnOnce(&[u8]) -> CargoResult<BuildOutput>,
    ) -> CargoResult<(script::Staged, BTreeSet<String>)> {
        let destination = self.destination().context("missing build directory")?;
        let Saved { entry, manifest } = saved;
        let RunResult::BuildDirectory {
            stdout,
            stderr,
            tree,
            hard_links,
            times,
        } = manifest.result
        else {
            anyhow::bail!("unexpected native script result");
        };
        let (tree, modes) = match tree {
            OutputTree::Uniform { directories, links } => {
                (Tree { directories, links }, BTreeMap::new())
            }
            OutputTree::Mixed { entries, modes } => {
                ensure!(!modes.is_empty(), "empty native directory modes");
                (entries, modes)
            }
        };
        let files = manifest.files;
        let stderr = stderr.into_bytes()?;
        ensure!(
            self.usable_streams(&stdout, &stderr)
                && destination.valid_tree(&tree, &files, &hard_links, &modes),
            "invalid cached native output"
        );
        let parsed = parse(stdout.as_bytes())?;
        ensure!(
            parsed.rerun_if_env_changed.iter().all(|name| manifest
                .evidence
                .env
                .iter()
                .any(|input| input.name == *name)),
            "untracked native script environment"
        );
        let root = tempfile::tempdir_in(self.out.parent().unwrap())?;
        let out = root.path().join("out");
        let run = root.path().join("run");
        fs::create_dir(&out)?;
        fs::create_dir(&run)?;
        ensure!(
            directory_mode(&out) == Some(destination.mode)
                && directory_mode(&run) == Some(destination.mode),
            "different script output permissions"
        );
        let directories = tree.directories;
        for dir in &directories {
            let name = dir.to_str().context("invalid directory name")?;
            let mode = modes.get(name).copied().unwrap_or(destination.mode);
            let path = out.join(dir);
            // Let umask and inherited ACLs restrict creation. Never chmod
            // through a restriction to make the staged tree match.
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(mode).create(&path)?;
            }
            #[cfg(not(unix))]
            fs::create_dir(&path)?;
            ensure!(
                directory_mode(&path) == Some(mode),
                "different native directory permissions"
            );
        }
        let store = &self.recipe.surroundings.cache.store;
        let mut bytes = 0;
        for (name, file) in &files {
            bytes += store.populate_output(file, &out.join(name))?;
        }
        ensure!(
            script::matches_tree(&out, &directories, &files),
            "incomplete native script output"
        );
        for (name, source) in hard_links {
            fs::hard_link(out.join(source), out.join(name))?;
        }
        // Install symlinks last, and never use a symlink for a write.
        for (name, target) in tree.links {
            symlink(&target, &out.join(name))?;
        }
        times.install(&out, directories.iter().chain(files.keys()))?;
        ensure!(
            destination.recheck(self).is_ok() && self.is_met(&manifest.evidence, cmd, Some(&root)),
            "native script inputs or output changed during restore"
        );
        let staged = script::Staged {
            entry,
            bytes,
            root,
            stdout,
            stderr,
            parsed,
        };
        Ok((staged, manifest.evidence.missing_programs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn metadata_requires_a_declared_literal_output() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("out");
        fs::create_dir(&root).unwrap();
        let accepts = |name: &str, value: &Path| {
            let mut cmd = ProcessBuilder::new("build-script");
            cmd.env(name, value);
            let mut layout = Layout {
                path: dir.path().join("run"),
                native: false,
                outputs: vec![root.clone()],
            };
            layout.select(&cmd)
        };
        assert!(accepts("DEP_NATIVE_ROOT", &root));
        assert!(accepts(
            "CARGO_DEP_PRODUCER_INCLUDE",
            &root.join("include/headers")
        ));
        for suffix in ["", "include/", "/include", "./include", "include/./headers"] {
            let value = format!("{}/{suffix}", root.display());
            assert!(accepts("DEP_NATIVE_ROOT", Path::new(&value)), "{value}");
        }
        assert!(!accepts("UNRELATED", &root));
        assert!(!accepts("DEP_BAD", &root.join("../sibling")));
        assert!(!accepts("DEP_BAD", &root.with_file_name("out-old")));
        assert!(!accepts("DEP_BAD", &root.with_file_name("other")));
        fs::remove_dir(&root).unwrap();
        assert!(!accepts("DEP_MISSING", &root));
        std::os::unix::fs::symlink(dir.path(), &root).unwrap();
        assert!(!accepts("DEP_ALIAS", &root));
    }

    #[test]
    fn inventory_accounts_for_names_and_per_entry_storage() {
        let path = Path::new("include/generated.h");
        let exact = path.as_os_str().len() + size_of::<(PathBuf, StoredFile)>();
        assert_eq!(remaining_budget(exact, path), Some(0));
        assert_eq!(remaining_budget(exact - 1, path), None);
        assert_eq!(remaining_budget(0, path), None);
    }

    #[test]
    fn directory_modes_only_restrict_declared_directories() {
        let dirs = BTreeSet::from(["lib".into(), "lib/private".into()]);
        let valid = |name: &str, mode| {
            valid_modes(0o750, &dirs, &BTreeMap::from([(name.to_owned(), mode)]))
        };
        assert!(valid("lib/private", 0o700));
        for mode in [0o755, 0o750, 0o500, 0o600, 0o1700, 0o2700, 0o4700] {
            assert!(!valid("lib/private", mode), "{mode:o}");
        }
        for name in ["", "/lib", "../lib", "lib/./private", "lib/", "lib/file"] {
            assert!(!valid(name, 0o700), "{name}");
        }
    }

    #[test]
    fn mixed_directory_modes_require_new_readers_and_affect_conflicts() -> CargoResult<()> {
        use crate::shared_storage::store::OutputDigest;

        let mut tree = Tree::default();
        tree.directories.insert("private".into());
        let legacy = serde_json::to_vec(&tree)?;
        let uniform: OutputTree = serde_json::from_slice(&legacy)?;
        assert_eq!(serde_json::to_vec(&uniform)?, legacy);
        let mut ambiguous = serde_json::to_value(&tree)?;
        ambiguous["modes"] = serde_json::json!({"private": 0o700});
        assert!(serde_json::from_value::<OutputTree>(ambiguous).is_err());
        let output = |mode| {
            let mixed = OutputTree::Mixed {
                entries: tree.clone(),
                modes: BTreeMap::from([("private".to_owned(), mode)]),
            };
            assert!(serde_json::from_slice::<Tree>(&serde_json::to_vec(&mixed)?).is_err());
            let manifest = serde_json::json!({"result": {"build-directory": {"tree": mixed}}});
            OutputDigest::of_manifest(&encode_manifest(&manifest)?)
        };
        assert_ne!(output(0o700)?, output(0o750)?);
        Ok(())
    }

    #[test]
    fn link_chains_must_end_at_a_declared_sibling() {
        let mut tree = Tree::default();
        tree.directories.insert("include".into());
        tree.links.insert("a".into(), "b".into());
        tree.links.insert("b".into(), "c".into());
        tree.links.insert("other".into(), "b".into());
        let valid = |tree: &Tree| valid_links(tree, &BTreeMap::new(), &BTreeMap::new());
        assert!(!valid(&tree));
        for target in ["a", "c", "./include", "../include", "/include", "include/"] {
            tree.links.insert("c".into(), target.into());
            assert!(!valid(&tree), "{target}");
        }
        tree.links.insert("c".into(), "include".into());
        assert!(valid(&tree));
        tree.directories.insert("a".into());
        assert!(!valid(&tree));
    }
}
