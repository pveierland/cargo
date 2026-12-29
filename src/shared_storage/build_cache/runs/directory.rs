//! A native build run can be valid at its original virtual location even
//! when its output cannot be moved to a permanent, content-named folder.
//! Keep the ordinary writable directory and store only its file contents.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use same_file::Handle;

use super::super::script;
use super::*;
use crate::shared_storage::store::{MAX_MANIFEST, encode_manifest};

const NATIVE_OUTPUT_DOMAIN: &str = "native-output-v1";
const NATIVE_SEARCH_TREE_DOMAIN: &str = "native-search-tree-v1";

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
}

fn accepts(root: u32, permissions: Option<u32>) -> bool {
    permissions.is_some_and(|mode| mode & !root == 0 && mode & 0o400 != 0)
}

#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Restore,
    Compile,
}

impl Inventory {
    /// Restoration can only recreate internal hard links and a subset of
    /// recipient permissions. Compilation can read other regular files too,
    /// but must bind their actual modes, internal aliases and contents.
    #[cfg(unix)]
    fn read(
        root: &Path,
        root_mode: u32,
        purpose: Purpose,
        mut visit: impl FnMut(&Path, &Path, &fs::Metadata, u32) -> Option<()>,
    ) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let mut files = BTreeMap::new();
        let mut modes = BTreeMap::new();
        let mut budget = MAX_MANIFEST as usize;
        for entry in walkdir::WalkDir::new(root)
            .follow_root_links(false)
            .min_depth(1)
        {
            let entry = entry.ok()?;
            let name = entry.path().strip_prefix(root).ok()?;
            // The manifest represents output names as UTF-8.
            let spelling = name.to_str()?;
            if spelling.contains(['\r', '\n', '\0']) {
                return None;
            }
            budget = remaining_budget(budget, name)?;
            let meta = entry.metadata().ok()?;
            let mode = meta.mode() & 0o7777;
            if meta.is_dir() {
                if mode != root_mode {
                    if purpose == Purpose::Restore && !restricted(root_mode, mode) {
                        return None;
                    }
                    budget = remaining_budget(budget, name)?;
                    modes.insert(spelling.to_owned(), mode);
                }
            } else if meta.is_file() {
                if purpose == Purpose::Restore && !accepts(root_mode, Some(mode)) {
                    return None;
                }
                if meta.nlink() > 1 {
                    let (count, names) = files
                        .entry((meta.dev(), meta.ino()))
                        .or_insert_with(|| (meta.nlink(), BTreeSet::new()));
                    if purpose == Purpose::Restore && *count != meta.nlink() {
                        return None;
                    }
                    names.insert(name.to_owned());
                }
            } else if meta.is_symlink() {
                budget = budget.checked_sub(usize::try_from(meta.len()).ok()?)?;
            } else {
                return None;
            }
            visit(name, entry.path(), &meta, mode)?;
        }
        let mut links = BTreeMap::new();
        for (count, mut names) in files.into_values() {
            if count < names.len() as u64
                || (purpose == Purpose::Restore && count != names.len() as u64)
            {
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
    fn read(
        _: &Path,
        _: u32,
        _: Purpose,
        _: impl FnMut(&Path, &Path, &fs::Metadata, u32) -> Option<()>,
    ) -> Option<Self> {
        None
    }
}

enum SearchComponent {
    Directory,
    Link(PathBuf),
}

/// Bound each expansion by Linux's pathname limit.
const SEARCH_PATH_LIMIT: usize = 4096;

/// Resolve a native search path using either a full inventory or just
/// the visited names. Only the live walk can verify absolute targets and
/// parent traversal after a link against the original filesystem lookup.
fn search_path(
    root: Option<&Path>,
    relative: &Path,
    mut inspect: impl FnMut(&Path) -> Option<SearchComponent>,
) -> Option<PathBuf> {
    use std::path::Component;
    if relative.as_os_str().len() >= SEARCH_PATH_LIMIT
        || relative.to_str()?.contains(char::is_control)
    {
        return None;
    }
    let mut path = PathBuf::new();
    let mut remaining = 40usize;
    let mut pending = std::borrow::Cow::Borrowed(relative);
    'expand: loop {
        let mut parts = pending.components();
        while let Some(component) = parts.next() {
            match component {
                Component::Normal(name) => path.push(name),
                Component::CurDir => continue,
                Component::ParentDir if (root.is_some() || remaining == 40) && path.pop() => {
                    continue;
                }
                _ => return None,
            }
            let SearchComponent::Link(target) = inspect(&path)? else {
                continue;
            };
            remaining = remaining.checked_sub(1)?;
            if target.as_os_str().is_empty()
                || target.as_os_str().len() >= SEARCH_PATH_LIMIT
                || target.to_str()?.contains(char::is_control)
            {
                return None;
            }
            path.pop();
            let target = if target.is_absolute() {
                path.clear();
                target.strip_prefix(root?).ok()?
            } else {
                target.as_path()
            };
            let rest = parts.as_path();
            if path.as_os_str().len() + target.as_os_str().len() + rest.as_os_str().len() + 2
                > SEARCH_PATH_LIMIT
            {
                return None;
            }
            pending = std::borrow::Cow::Owned(target.join(rest));
            continue 'expand;
        }
        return Some(path);
    }
}

/// Pin at most one multiply linked file during a single tree walk. A
/// writable mapping can change bytes without another timestamp update,
/// so neither later consumers nor rechecks may reuse this evidence.
#[derive(Default)]
struct LinkedFile {
    #[cfg(unix)]
    last: Option<(fs::File, fs::Metadata, ContentHash)>,
}

impl LinkedFile {
    fn digest(
        &mut self,
        path: &Path,
        expected: &fs::Metadata,
        buffer: &mut [u8],
    ) -> Option<ContentHash> {
        let file = crate::shared_storage::open_regular(path).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if expected.nlink() > 1 {
                let identity = |m: &fs::Metadata| (m.dev(), m.ino(), m.mode());
                let version = |m: &fs::Metadata| {
                    (
                        m.len(),
                        m.mtime(),
                        m.mtime_nsec(),
                        m.ctime(),
                        m.ctime_nsec(),
                    )
                };
                let opened = file.metadata().ok()?;
                if identity(expected) != identity(&opened) {
                    return None;
                }
                if let Some((_pin, observed, digest)) = &self.last
                    && identity(observed) == identity(&opened)
                    && version(observed) == version(&opened)
                {
                    return Some(*digest);
                }
                let digest = super::super::digest_with_buffer(&file, buffer)?;
                let after = file.metadata().ok()?;
                if identity(&after) != identity(&opened) {
                    return None;
                }
                self.last = (version(&after) == version(&opened)).then_some((file, opened, digest));
                return Some(digest);
            }
        }
        #[cfg(not(unix))]
        let _ = expected;
        super::super::digest_with_buffer(file, buffer)
    }
}

impl Tree {
    /// Unlike permanent folders these outputs remain writable. Capture them
    /// anew on each compiler input check, with the same budget and sibling
    /// link restrictions as a script restoration. Never open a link target.
    pub(in crate::shared_storage::build_cache) fn fingerprint(
        root: &Path,
        hash: &mut KeyHasher,
        mut record: impl FnMut(PathBuf, ContentHash),
    ) -> Option<Self> {
        let mode = directory_mode(root)?;
        if root.canonicalize().ok()?.as_os_str() != root.as_os_str() {
            return None;
        }
        let mut tree = Self::default();
        let mut files = BTreeMap::new();
        let mut buffer = vec![0; 64 * 1024];
        let mut linked = LinkedFile::default();
        let inventory = Inventory::read(
            root,
            mode,
            Purpose::Compile,
            |name, path, meta, permissions| {
                // WalkDir visits parents before children.
                if !script::declared_path(name, &tree.directories) {
                    return None;
                }
                if meta.is_dir() {
                    tree.directories.insert(name.to_owned());
                } else if meta.is_symlink() {
                    tree.links
                        .insert(name.to_owned(), fs::read_link(path).ok()?);
                } else {
                    let digest = linked.digest(path, meta, &mut buffer)?;
                    files.insert(name.to_owned(), (digest, permissions));
                }
                Some(())
            },
        )?;
        if !valid_links(&tree, &files, &inventory.hard_links) {
            return None;
        }
        for (name, source) in &inventory.hard_links {
            if files.get(name)? != files.get(source)? {
                return None;
            }
        }
        hash.field(NATIVE_OUTPUT_DOMAIN, &mode.to_le_bytes());
        for name in &tree.directories {
            hash.field("directory", name.as_os_str().as_encoded_bytes());
            hash.bytes(
                &inventory
                    .modes
                    .get(name.to_str()?)
                    .copied()
                    .unwrap_or(mode)
                    .to_le_bytes(),
            );
        }
        for (name, (digest, permissions)) in files {
            hash.hash_field("generated", name.as_os_str().as_encoded_bytes(), digest);
            hash.bytes(&permissions.to_le_bytes());
            record(name, digest);
        }
        // Bind alias relationships inside the tree. Another checkout
        // adding a link to a shared SDK file cannot change this layout.
        for (name, source) in &inventory.hard_links {
            hash.field("hard-link", name.as_os_str().as_encoded_bytes());
            hash.bytes(source.as_os_str().as_encoded_bytes());
        }
        for (name, target) in &tree.links {
            hash.field("symlink", name.as_os_str().as_encoded_bytes());
            hash.bytes(target.as_os_str().as_encoded_bytes());
        }
        Some(tree)
    }

    /// Resolve only previously checked sibling links in memory. Linux
    /// permits at most 40 links per lookup. Never expand all aliases of
    /// an entire directory or normalize a parent traversal across a link.
    pub(in crate::shared_storage::build_cache) fn resolve(
        &self,
        relative: &Path,
    ) -> Option<PathBuf> {
        let mut remaining = 40usize;
        let mut path = PathBuf::new();
        for component in relative.components() {
            let std::path::Component::Normal(name) = component else {
                return None;
            };
            path.push(name);
            while let Some(target) = self.links.get(&path) {
                remaining = remaining.checked_sub(1)?;
                path.set_file_name(target);
            }
        }
        Some(path)
    }

    pub(in crate::shared_storage::build_cache) fn contains_directory(
        &self,
        relative: &Path,
    ) -> bool {
        search_path(None, relative, |path| {
            if self.directories.contains(path) {
                Some(SearchComponent::Directory)
            } else {
                self.links.get(path).cloned().map(SearchComponent::Link)
            }
        })
        .is_some()
    }

    /// An inherited -L only exposes the named subtree. Include each
    /// alias on the way to it, even if both targets have identical bytes.
    pub(in crate::shared_storage::build_cache) fn hash_search_directory(
        root: &Path,
        relative: &Path,
        hash: &mut KeyHasher,
        searched: &mut BTreeMap<PathBuf, ContentHash>,
    ) -> Option<()> {
        let mut search = KeyHasher::new(NATIVE_SEARCH_TREE_DOMAIN);
        search.field("root-mode", &directory_mode(root)?.to_le_bytes());
        if root.canonicalize().ok()?.as_os_str() != root.as_os_str() {
            return None;
        }
        let resolved = search_path(Some(root), relative, |name| {
            let path = root.join(name);
            let meta = path.symlink_metadata().ok()?;
            if meta.is_symlink() {
                if meta.len() >= SEARCH_PATH_LIMIT as u64 {
                    return None;
                }
                let target = fs::read_link(path).ok()?;
                search.field("link", name.as_os_str().as_encoded_bytes());
                search.bytes(target.as_os_str().as_encoded_bytes());
                Some(SearchComponent::Link(target))
            } else if meta.is_dir() {
                search.field("dir", name.as_os_str().as_encoded_bytes());
                search.bytes(&directory_mode(&path)?.to_le_bytes());
                Some(SearchComponent::Directory)
            } else {
                None
            }
        })?;
        let directory = if resolved.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(&resolved)
        };
        if root.join(relative).canonicalize().ok()? != directory {
            return None;
        }
        let digest = match searched.entry(directory) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let mut tree = KeyHasher::new(NATIVE_OUTPUT_DOMAIN);
                Self::fingerprint(entry.key(), &mut tree, |_, _| {})?;
                *entry.insert(tree.finish_hash())
            }
        };
        search.hash_field("contents", resolved.as_os_str().as_encoded_bytes(), digest);
        hash.hash_field(
            "native-search",
            relative.as_os_str().as_encoded_bytes(),
            search.finish_hash(),
        );
        Some(())
    }
}

impl Destination {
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
                .all(|(name, file)| !dirs.contains(name) && accepts(self.mode, file.mode))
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
fn valid_links<T>(
    tree: &Tree,
    files: &BTreeMap<PathBuf, T>,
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
        let Some(Inventory { hard_links, modes }) = Inventory::read(
            &self.out,
            destination.mode,
            Purpose::Restore,
            |_, _, _, _| Some(()),
        ) else {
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
        let (entry, status) = self.publish(&manifest, measurement, None)?;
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
            bytes += store.populate_output(file, &out.join(name))?.0;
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
            destination.recheck(self).is_ok()
                && self
                    .check_inputs(&manifest.evidence, cmd, Some(&root), None)
                    .is_ok(),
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
    fn linked_digest_pins_one_inode_per_walk() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("first");
        let alias = tmp.path().join("second");
        fs::write(&path, "first")?;
        fs::hard_link(&path, &alias)?;
        let expected = path.symlink_metadata()?;
        let mut buffer = [0; 16];
        let mut linked = LinkedFile::default();
        let initial = linked.digest(&path, &expected, &mut buffer).unwrap();
        buffer.fill(0);
        assert_eq!(
            linked.digest(&alias, &alias.symlink_metadata()?, &mut buffer),
            Some(initial)
        );
        assert_eq!(buffer, [0; 16], "the second alias was reread");

        fs::write(&alias, "other")?;
        let mut next = LinkedFile::default();
        assert_ne!(
            next.digest(&path, &path.symlink_metadata()?, &mut buffer)
                .unwrap(),
            initial
        );
        fs::remove_file(&alias)?;
        fs::write(&alias, "replacement")?;
        assert!(next.digest(&alias, &expected, &mut buffer).is_none());
        fs::remove_file(&alias)?;
        std::os::unix::fs::symlink("first", &alias)?;
        assert!(next.digest(&alias, &expected, &mut buffer).is_none());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn search_aliases_share_only_the_subtree_digest() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        fs::create_dir(root.join("lib"))?;
        std::os::unix::fs::symlink("lib", root.join("alias"))?;
        let file = root.join("lib/archive");
        fs::write(&file, "first")?;
        let visit = |name: &str, searched: &mut BTreeMap<PathBuf, ContentHash>| {
            let mut hash = KeyHasher::new("test-search");
            Tree::hash_search_directory(&root, Path::new(name), &mut hash, searched).unwrap();
            hash.finish_hash()
        };
        let mut searched = BTreeMap::new();
        let direct = visit("lib", &mut searched);
        let alias = visit("alias", &mut searched);
        assert_eq!(searched.len(), 1);
        assert_ne!(direct, alias);
        assert_eq!(alias, visit("alias", &mut BTreeMap::new()));
        fs::write(&file, "other")?;
        assert_ne!(alias, visit("alias", &mut BTreeMap::new()));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn compiler_fingerprint_tracks_native_modes_and_aliases() -> CargoResult<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?.join("out");
        let dir = root.join("lib");
        fs::create_dir_all(&dir)?;
        let chmod = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
        chmod(&root, 0o755)?;
        chmod(&dir, 0o755)?;
        let file = dir.join("file");
        let other = dir.join("other");
        fs::write(&file, "same")?;
        chmod(&file, 0o644)?;
        fs::hard_link(&file, &other)?;
        symlink("lib", root.join("alias"))?;
        symlink("file", dir.join("current"))?;
        let snapshot = || {
            let mut hash = KeyHasher::new("test-native-tree");
            let tree = Tree::fingerprint(&root, &mut hash, |_, _| {})?;
            Some((tree, hash.finish_hash()))
        };
        let (tree, original) = snapshot().unwrap();
        assert_eq!(
            tree.resolve(Path::new("alias/current")).unwrap(),
            Path::new("lib/file")
        );
        assert!(tree.resolve(Path::new("alias/../lib/file")).is_none());
        assert!(tree.contains_directory(Path::new("alias")));
        assert!(tree.contains_directory(Path::new("lib/../alias")));
        assert!(!tree.contains_directory(Path::new("alias/../lib")));
        assert!(!tree.contains_directory(Path::new("lib/file/../..")));
        assert!(!tree.contains_directory(Path::new("lib/../..")));
        assert!(!tree.contains_directory(Path::new("alias/current")));
        chmod(&dir, 0o700)?;
        assert_ne!(snapshot().unwrap().1, original);
        chmod(&dir, 0o755)?;
        chmod(&file, 0o444)?;
        assert_ne!(snapshot().unwrap().1, original);
        chmod(&file, 0o644)?;
        assert_eq!(snapshot().unwrap().1, original);
        fs::remove_file(&other)?;
        fs::copy(&file, &other)?;
        let separate = snapshot().unwrap().1;
        assert_ne!(separate, original);
        fs::remove_file(dir.join("current"))?;
        symlink("other", dir.join("current"))?;
        let retargeted = snapshot().unwrap().1;
        assert_ne!(retargeted, separate);
        fs::hard_link(&other, tmp.path().join("external"))?;
        let external = snapshot().unwrap().1;
        assert_eq!(external, retargeted);
        assert!(Inventory::read(&root, 0o755, Purpose::Restore, |_, _, _, _| Some(())).is_none());
        chmod(&file, 0o1644)?;
        assert_ne!(snapshot().unwrap().1, external);
        chmod(&file, 0o664)?;
        chmod(&dir, 0o555)?;
        chmod(&root, 0o2755)?;
        assert!(snapshot().is_some());
        chmod(&dir, 0o755)?;
        fs::write(root.join("bad\nname"), "")?;
        assert!(snapshot().is_none());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreign_search_fingerprints_only_the_selected_tree() -> CargoResult<()> {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        for dir in ["build", "one", "two"] {
            fs::create_dir(root.join(dir))?;
        }
        symlink("one", root.join("current"))?;
        symlink("current", root.join("lib"))?;
        let digest = |path: &str| {
            let mut hash = KeyHasher::new("test-native-search");
            let before = hash.checkpoint();
            if Tree::hash_search_directory(&root, Path::new(path), &mut hash, &mut BTreeMap::new())
                .is_none()
            {
                assert_eq!(hash.finish_hash(), before);
                return None;
            }
            Some(hash.finish_hash())
        };
        assert!(digest("").is_some());
        let selected = "build/../lib";
        let first = digest(selected).unwrap();
        fs::write(root.join("build/config.log"), "irrelevant")?;
        symlink("../outside", root.join("unsupported"))?;
        assert_eq!(digest(selected), Some(first));
        fs::remove_file(root.join("current"))?;
        symlink("two", root.join("current"))?;
        let second = digest(selected).unwrap();
        assert_ne!(second, first);
        fs::write(root.join("two/archive"), "changed")?;
        let changed = digest(selected).unwrap();
        assert_ne!(changed, second);
        assert!(digest("lib/../lib").is_some());
        // Follow intermediate links from their own parents and resume
        // the original suffix from the resolved directory.
        symlink("../two", root.join("build/sdk"))?;
        fs::remove_file(root.join("current"))?;
        symlink("build/sdk", root.join("current"))?;
        let nested = digest(selected).unwrap();
        assert_ne!(nested, changed);
        fs::remove_file(root.join("current"))?;
        symlink(root.join("build/sdk"), root.join("current"))?;
        let absolute = digest(selected).unwrap();
        assert_ne!(absolute, nested);
        fs::write(root.join("two/archive"), "new")?;
        assert_ne!(digest(selected).unwrap(), absolute);
        fs::create_dir(root.join("two/child"))?;
        assert!(digest("lib/child").is_some());

        // Ending at a directory inside the root does not prove confinement.
        let reentry = root.join("..").join(root.file_name().unwrap()).join("two");
        symlink(reentry, root.join("escape"))?;
        assert_eq!(root.join("escape").canonicalize()?, root.join("two"));
        symlink(root.parent().unwrap(), root.join("external"))?;
        symlink("build/loop", root.join("cycle"))?;
        symlink("../cycle", root.join("build/loop"))?;
        fs::create_dir(root.join("bad\nname"))?;
        symlink("bad\nname", root.join("control"))?;
        for invalid in [
            "../lib",
            "lib/../../lib",
            "missing/../lib",
            "unsupported",
            "two/archive/..",
            "escape",
            "external",
            "cycle",
            "control",
        ] {
            assert!(digest(invalid).is_none(), "{invalid}");
        }
        symlink("../outside", root.join("two/unsupported"))?;
        assert!(digest(selected).is_none());
        Ok(())
    }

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
        let valid = |tree: &Tree| valid_links::<()>(tree, &BTreeMap::new(), &BTreeMap::new());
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
