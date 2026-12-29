//! Immutable inputs for virtual mounts. The portable ID is the digest of the
//! complete versioned manifest, including the tree shape, raw names and modes.
//! The ordinary named index keeps the manifest and its objects alive. An index
//! from a provider can never select different contents for the requested ID.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File, Permissions};
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context as _, bail, ensure};
use cargo_util::paths;
use filetime::FileTime;
use serde::{Deserialize, Serialize};

pub(crate) use self::workers::Workers;
use super::analysis::SnapshotWork;
use super::keys::{ContentHash, LookupKey};
use super::store::{self, Candidate, Index, LoadedManifest, Store, StoredFile};
use super::tier::{self, Persistence};
use super::tree::{self, MAX_BYTES, MAX_ENTRIES};
use super::{folders, open_regular};
use crate::{CargoResult, GlobalContext};

pub(crate) const CHECKS: &str = "checks-v1";
const MAX_DEPTH: usize = 128;
const SNAPSHOT_TIME: i64 = 1;
// Linux follows at most 40 symbolic links while resolving a single path.
const MAX_LINKS: usize = 40;
// Repeated expansions of a shared chain must also be bounded across a tree.
const MAX_LINK_COMPONENTS: usize = 64 * MAX_ENTRIES;

#[derive(Default, Serialize, Deserialize)]
enum Schema {
    #[default]
    #[serde(rename = "cargo.virtual-snapshot.v1")]
    Current,
    #[serde(rename = "cargo.virtual-directories.v1")]
    Directory { root: ContentHash, nodes: usize },
}

/// The empty name is the root, either a file or a directory. A directory has
/// an entry even when all its children were excluded. Names and link targets
/// are hex-encoded Unix bytes. Keep the standard files map for GC and upload.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    schema: Schema,
    directories: BTreeMap<String, u32>,
    pub(super) files: BTreeMap<String, StoredFile>,
    pub(super) sizes: BTreeMap<ContentHash, u64>,
    links: BTreeMap<String, String>,
    /// The pack order follows the authenticated inventory even when
    /// paths are expanded in memory for ordinary tree validation.
    #[serde(skip)]
    pub(super) transport: Option<Box<Manifest>>,
    #[serde(skip)]
    metadata_work: SnapshotWork,
}

/// One immutable request per index. The provider only exports conditional
/// candidates. A request here identifies the exact manifest to reproduce.
fn candidate(id: ContentHash) -> Candidate {
    Candidate {
        request: Some(id),
        ..Candidate::unconditional(id)
    }
}

fn register(store: &Store, id: ContentHash) -> CargoResult<()> {
    let expected = Index::new(vec![candidate(id)]);
    store.edit_index(LookupKey::from_hash(id), |current| {
        ensure!(
            current == Index::default() || current == expected,
            "conflicting virtual snapshot index for {id}"
        );
        Ok(expected)
    })
}

/// Capture an explicitly selected input. Exclusions use the same absolute
/// spelling as the source. Local capture never opens a provider or announces
/// an upload, even when another client is publishing to the same destination.
pub(crate) fn capture(
    gctx: &GlobalContext,
    source: &Path,
    excluded: &[PathBuf],
    publish: bool,
) -> CargoResult<String> {
    let captured = capture_with_options(gctx, source, excluded, false)?;
    if publish {
        publish_set(gctx, [captured.id.as_str()])?;
    }
    Ok(captured.id)
}

/// Publish only locally registered snapshots. The caller verifies the
/// complete set before announcing any intents, including after reviewing an
/// expected ID. Share one provider session across duplicate and sibling IDs.
pub(crate) fn publish_set<'a>(
    gctx: &GlobalContext,
    ids: impl IntoIterator<Item = &'a str>,
) -> CargoResult<()> {
    let store = gctx
        .shared_store()
        .context("virtual snapshot storage unavailable")?;
    let ids = ids
        .into_iter()
        .map(ContentHash::from_hex)
        .collect::<Result<BTreeSet<_>, _>>()?;
    for &id in &ids {
        ensure!(
            store.current_index(LookupKey::from_hash(id))? == Index::new(vec![candidate(id)]),
            "missing local virtual snapshot {id}"
        );
    }
    let limit = tier::publication_wait(gctx)?.unwrap_or(Duration::from_secs(30));
    let worker = Persistence::start(gctx, store.clone())?
        .context("publishing a virtual snapshot requires an enabled storage destination")?;
    gctx.with_publication_budget(limit, |wait| {
        let started = Instant::now();
        worker.discover(Some(wait));
        for id in ids {
            let upload = worker.announce(LookupKey::from_hash(id), &candidate(id))?;
            worker.submit(upload);
        }
        worker.finish(wait.saturating_sub(started.elapsed()))
    })
}

pub(crate) fn check_expected(id: &str, expected: Option<&str>) -> CargoResult<()> {
    ensure!(
        expected.is_none_or(|expected| expected == id),
        "virtual snapshot {id} differs from the reviewed ID"
    );
    Ok(())
}

pub(crate) struct Captured {
    pub id: String,
    pub files: usize,
    pub entries: usize,
    pub bytes: u64,
}

pub(crate) fn capture_with_options(
    gctx: &GlobalContext,
    source: &Path,
    excluded: &[PathBuf],
    stream: bool,
) -> CargoResult<Captured> {
    capture_selected(gctx, source, excluded, stream, &[])
}

pub(crate) fn capture_selected(
    gctx: &GlobalContext,
    source: &Path,
    excluded: &[PathBuf],
    stream: bool,
    include: &[PathBuf],
) -> CargoResult<Captured> {
    capture_format(gctx, source, excluded, stream, include, false)
}

pub(crate) fn capture_format(
    gctx: &GlobalContext,
    source: &Path,
    excluded: &[PathBuf],
    stream: bool,
    include: &[PathBuf],
    directories: bool,
) -> CargoResult<Captured> {
    let store = gctx
        .shared_store()
        .context("virtual snapshot storage unavailable")?;
    let excluded = excluded
        .iter()
        .chain([&store.layout.root])
        .filter_map(|p| p.strip_prefix(source).ok())
        .collect();
    let manifest = Capture::selected(
        Operation::Store {
            store,
            stream,
            workers: Workers::new(gctx)?,
        },
        source,
        excluded,
        include,
    )
    .with_context(|| format!("failed to snapshot `{}`", source.display()))?;
    let directory = directories
        .then(|| manifest.directory_graph(Some(store)))
        .transpose()?;
    let (id, _pin) = store.write_manifest(directory.as_ref().unwrap_or(&manifest))?;
    register(store, id)?;
    Ok(Captured {
        id: id.to_string(),
        files: manifest.files.len(),
        entries: manifest.len(),
        bytes: manifest
            .files
            .values()
            .map(|f| manifest.sizes[&f.hash])
            .sum(),
    })
}

#[derive(Clone, Copy)]
enum Operation<'a> {
    Store {
        store: &'a Store,
        stream: bool,
        workers: Workers<'a>,
    },
    Verify,
    Describe,
}

/// Compute an ordinary manifest ID without inserting or trusting any
/// blobs. A warm projection can be checked directly against this ID.
pub(crate) fn describe(source: &Path, excluded: &[PathBuf]) -> CargoResult<String> {
    describe_selected(source, excluded, &[])
}

pub(crate) fn describe_selected(
    source: &Path,
    excluded: &[PathBuf],
    include: &[PathBuf],
) -> CargoResult<String> {
    let excluded = excluded
        .iter()
        .filter_map(|p| p.strip_prefix(source).ok())
        .collect();
    let manifest = Capture::selected(Operation::Describe, source, excluded, include)?;
    Ok(manifest.id()?.to_string())
}

// The directory containing each descriptor-relative path stays open
// until its pending files have been hashed and checked a second time.
struct Pending {
    path: PathBuf,
    name: String,
    before: fs::Metadata,
}

fn unchanged(path: &Path, before: &fs::Metadata) -> CargoResult<()> {
    let after = path.symlink_metadata()?;
    ensure!(
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec(),
        "virtual snapshot source changed"
    );
    Ok(())
}

struct Capture<'a> {
    operation: Operation<'a>,
    excluded: BTreeSet<&'a Path>,
    branches: BTreeMap<&'a Path, BTreeSet<&'a std::ffi::OsStr>>,
    manifest: Manifest,
    bytes_left: u64,
    names_left: usize,
    pending: Vec<Pending>,
}

impl<'a> Capture<'a> {
    fn read(
        operation: Operation<'a>,
        source: &Path,
        excluded: BTreeSet<&'a Path>,
    ) -> CargoResult<Manifest> {
        Self::selected(operation, source, excluded, &[])
    }

    fn selected(
        operation: Operation<'a>,
        source: &Path,
        excluded: BTreeSet<&'a Path>,
        include: &'a [PathBuf],
    ) -> CargoResult<Manifest> {
        // Descend directly through the named ancestors. Do not enumerate
        // or open undeclared siblings of a common workspace root.
        ensure!(
            include.len() <= 1024,
            "too many virtual snapshot selections"
        );
        let mut branches = BTreeMap::<_, BTreeSet<_>>::new();
        for path in include {
            ensure!(
                tree::decode(&tree::encode(path)?)?.as_os_str() == path.as_os_str()
                    && path.components().count() <= MAX_DEPTH,
                "invalid virtual snapshot selection"
            );
            for node in path.ancestors() {
                if let Some(parent) = node.parent() {
                    branches
                        .entry(parent)
                        .or_default()
                        .insert(node.file_name().unwrap());
                }
            }
        }
        ensure!(
            !include
                .iter()
                .any(|path| branches.contains_key(path.as_path())),
            "overlapping virtual snapshot selections"
        );
        let mut capture = Self {
            branches,
            operation,
            excluded,
            manifest: Manifest::default(),
            bytes_left: MAX_BYTES,
            names_left: store::MAX_MANIFEST as usize,
            pending: Vec::new(),
        };
        capture.visit(source, Path::new(""), 0)?;
        let tree = capture.manifest.validate()?;
        for path in include {
            ensure!(
                tree.directories.contains_key(path)
                    || tree.files.contains_key(path)
                    || tree.links.contains_key(path),
                "excluded or unreachable virtual snapshot selection {}",
                path.display()
            );
        }
        Ok(capture.manifest)
    }

    fn encode(&mut self, path: &Path) -> CargoResult<String> {
        let name = tree::encode(path)?;
        self.names_left = self
            .names_left
            .checked_sub(name.len())
            .context("virtual snapshot names too large")?;
        Ok(name)
    }

    fn visit(&mut self, path: &Path, relative: &Path, depth: usize) -> CargoResult<()> {
        if self.excluded.contains(relative) {
            ensure!(depth != 0, "virtual snapshot root is excluded");
            return Ok(());
        }
        ensure!(depth <= MAX_DEPTH, "virtual snapshot too deep");
        ensure!(
            self.manifest.len() + self.pending.len() < MAX_ENTRIES,
            "too many virtual snapshot members"
        );
        let name = self.encode(relative)?;
        let meta = path.symlink_metadata()?;
        if matches!(self.operation, Operation::Verify) {
            // A restored file must never share a writable inode with a
            // checkout or an object, even if it currently has the right bytes.
            ensure!(
                (meta.is_dir() || meta.nlink() == 1)
                    && meta.mode() & 0o7000 == 0
                    && meta.mtime() == SNAPSHOT_TIME
                    && meta.mtime_nsec() == 0,
                "virtual snapshot metadata changed"
            );
        }
        if meta.is_dir() {
            self.manifest.directories.insert(name, meta.mode() & 0o777);
            // Keep ancestors open. A concurrent replacement by a symlink
            // must not include the contents of a different directory.
            let dir = File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(path)?;
            let base = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
            let visit = |this: &mut Self, name: &std::ffi::OsStr| {
                let member = relative.join(name);
                this.visit(&base.join(name), &member, depth + 1)
                    .with_context(|| format!("failed to capture `{}`", member.display()))
            };
            if let Some(children) = self.branches.remove(relative) {
                for name in children {
                    visit(self, name)?;
                }
            } else {
                for child in fs::read_dir(&base)? {
                    visit(self, &child?.file_name())?;
                }
            }
            // Once dir is dropped the fd can be reused for an unrelated
            // directory. Always join readers before leaving this scope.
            self.flush_files()?;
        } else if meta.is_file() {
            let size = meta.len();
            ensure!(size <= tier::MAX_OBJECT, "virtual snapshot file too large");
            self.bytes_left = self
                .bytes_left
                .checked_sub(size)
                .context("virtual snapshot too large")?;
            if depth != 0
                && let Operation::Store { workers, .. } = self.operation
                && workers.parallel()
            {
                self.pending.push(Pending {
                    path: path.to_owned(),
                    name,
                    before: meta,
                });
                if self.pending.len() == 512 {
                    self.flush_files()?;
                }
                return Ok(());
            }
            let hash = self
                .operation
                .hash(path, size, |hash| !self.manifest.sizes.contains_key(&hash))?;
            self.record(name, &meta, hash);
        } else if meta.is_symlink() && depth != 0 {
            let target = self.encode(&fs::read_link(path)?)?;
            self.manifest.links.insert(name, target);
        } else {
            bail!(
                "virtual snapshots require regular files, directories or internal relative links"
            );
        }
        unchanged(path, &meta)
    }

    fn record(&mut self, name: String, meta: &fs::Metadata, hash: ContentHash) {
        self.manifest.files.insert(
            name,
            StoredFile {
                hash,
                mode: Some(meta.mode() & 0o777),
            },
        );
        self.manifest.sizes.insert(hash, meta.len());
    }

    fn flush_files(&mut self) -> CargoResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let operation = self.operation;
        let Operation::Store { workers, .. } = operation else {
            unreachable!("only storage captures enqueue files");
        };
        let known = &self.manifest.sizes;
        let installing = std::sync::Mutex::new(BTreeSet::new());
        let batch = std::mem::take(&mut self.pending);
        let captured = workers.run(
            "capture",
            batch.into_iter(),
            |pending, files: &mut Vec<(Pending, ContentHash)>| {
                let hash = operation.hash(&pending.path, pending.before.len(), |hash| {
                    !known.contains_key(&hash) && installing.lock().unwrap().insert(hash)
                })?;
                unchanged(&pending.path, &pending.before)?;
                files.push((pending, hash));
                Ok(())
            },
        )?;
        // No partial batch can be registered if one of its writers failed.
        for (pending, hash) in captured.into_iter().flatten() {
            self.record(pending.name, &pending.before, hash);
        }
        Ok(())
    }
}

impl Operation<'_> {
    fn hash(
        self,
        path: &Path,
        size: u64,
        first: impl FnOnce(ContentHash) -> bool,
    ) -> CargoResult<ContentHash> {
        let source = open_regular(path)?;
        let hash = match self {
            Operation::Store { store, .. } if size <= 128 * 1024 => {
                let mut bytes = Vec::with_capacity(size as usize + 1);
                source.take(size + 1).read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 == size,
                    "virtual snapshot source changed"
                );
                let hash = ContentHash::of_bytes(&bytes);
                if first(hash) {
                    store.store_buffer(hash, &bytes)?;
                }
                hash
            }
            Operation::Store {
                store,
                stream: true,
                ..
            } => store.stream_object(source, size)?,
            _ => {
                let mut hasher = blake3::Hasher::new();
                hasher.update_reader(source.take(size + 1))?;
                ensure!(hasher.count() == size, "virtual snapshot source changed");
                let hash = ContentHash::from_blake3(hasher.finalize());
                if let Operation::Store { store, .. } = self
                    && first(hash)
                {
                    store.store_object(path, hash)?;
                }
                hash
            }
        };
        Ok(hash)
    }
}

/// All names and links have been checked before the first write.
#[derive(Default)]
pub(super) struct Tree<'a> {
    directories: BTreeMap<PathBuf, u32>,
    files: BTreeMap<PathBuf, (&'a StoredFile, u64)>,
    links: BTreeMap<PathBuf, PathBuf>,
}

impl Manifest {
    pub(super) fn id(&self) -> CargoResult<ContentHash> {
        let bytes = store::encode_manifest(self)?;
        ensure!(
            bytes.len() as u64 <= store::MAX_MANIFEST,
            "oversized virtual snapshot manifest"
        );
        Ok(ContentHash::of_bytes(&bytes))
    }

    fn len(&self) -> usize {
        self.directories.len() + self.files.len() + self.links.len()
    }

    pub(super) fn validate(&self) -> CargoResult<Tree<'_>> {
        let mut tree = Tree::default();
        ensure!(
            self.len() <= MAX_ENTRIES,
            "too many virtual snapshot members"
        );
        let decode = |name: &str| {
            if name.is_empty() {
                Ok(PathBuf::new())
            } else {
                tree::decode(name)
            }
        };
        for (name, &mode) in &self.directories {
            ensure!(mode <= 0o777, "invalid virtual snapshot directory mode");
            tree.directories.insert(decode(name)?, mode);
        }
        let mut bytes_left = MAX_BYTES;
        let mut objects = BTreeSet::new();
        for (name, file) in &self.files {
            let path = decode(name)?;
            ensure!(
                !tree.directories.contains_key(&path),
                "duplicate virtual snapshot member"
            );
            ensure!(
                file.mode.is_some_and(|mode| mode <= 0o777),
                "invalid virtual snapshot file mode"
            );
            let &size = self
                .sizes
                .get(&file.hash)
                .context("missing virtual snapshot object size")?;
            ensure!(size <= tier::MAX_OBJECT, "virtual snapshot file too large");
            bytes_left = bytes_left
                .checked_sub(size)
                .context("virtual snapshot too large")?;
            objects.insert(file.hash);
            tree.files.insert(path, (file, size));
        }
        ensure!(
            objects.len() == self.sizes.len(),
            "unexpected virtual snapshot object size"
        );
        for (name, target) in &self.links {
            let path = tree::decode(name)?;
            ensure!(
                !tree.directories.contains_key(&path) && !tree.files.contains_key(&path),
                "duplicate virtual snapshot member"
            );
            ensure!(
                !target.is_empty() && target.len() <= 8192,
                "invalid virtual snapshot link"
            );
            let bytes = hex::decode(target)?;
            ensure!(
                !bytes.contains(&0) && hex::encode(&bytes) == *target,
                "invalid virtual snapshot link"
            );
            tree.links.insert(path, paths::bytes2path(&bytes)?);
        }
        ensure!(self.len() != 0, "missing virtual snapshot root");
        for path in tree
            .directories
            .keys()
            .chain(tree.files.keys())
            .chain(tree.links.keys())
        {
            ensure!(
                path.components().count() <= MAX_DEPTH,
                "virtual snapshot too deep"
            );
            if let Some(parent) = path.parent() {
                ensure!(
                    tree.directories.contains_key(parent),
                    "missing virtual snapshot parent directory"
                );
            }
        }
        tree.check_links()?;
        Ok(tree)
    }
}

impl Tree<'_> {
    /// Resolve links in the manifest, including links encountered *before*
    /// a parent component. Lexically collapsing `a/..` first can let a chain
    /// escape. Missing components may stay dangling within the private tree.
    fn check_links(&self) -> CargoResult<()> {
        let mut steps = 0;
        for (name, target) in &self.links {
            let mut resolved = name.parent().unwrap().to_owned();
            let mut stack = vec![target.components()];
            let mut links = 1;
            while let Some(parts) = stack.last_mut() {
                let Some(component) = parts.next() else {
                    stack.pop();
                    continue;
                };
                steps += 1;
                ensure!(
                    steps <= MAX_LINK_COMPONENTS,
                    "too many virtual snapshot link components"
                );
                match component {
                    Component::Normal(part) => {
                        resolved.push(part);
                        ensure!(
                            resolved.as_os_str().len() <= 4096,
                            "virtual snapshot link too long"
                        );
                        if let Some(next) = self.links.get(&resolved) {
                            links += 1;
                            ensure!(
                                links <= MAX_LINKS,
                                "cyclic or excessive virtual snapshot links"
                            );
                            resolved.pop();
                            stack.push(next.components());
                        }
                    }
                    Component::CurDir => {}
                    Component::ParentDir if resolved.pop() => {}
                    _ => bail!(
                        "virtual snapshot link `{}` escapes the tree",
                        name.display()
                    ),
                }
            }
        }
        Ok(())
    }

    fn populate(
        &self,
        gctx: &GlobalContext,
        store: &Store,
        root: &Path,
        work: &mut SnapshotWork,
    ) -> CargoResult<()> {
        let time = FileTime::from_unix_time(SNAPSHOT_TIME, 0);
        // Parents precede children. Never traverse a restored link while
        // creating a member. Apply directory modes only after all writes.
        for path in self.directories.keys() {
            fs::create_dir(root.join(path))?;
        }
        *work += self.populate_files(gctx, store, root)?;
        for (path, target) in &self.links {
            let dst = root.join(path);
            symlink(target, &dst)?;
            filetime::set_symlink_file_times(dst, time, time)?;
        }
        for (path, &mode) in self.directories.iter().rev() {
            let dst = root.join(path);
            filetime::set_file_mtime(&dst, time)?;
            fs::set_permissions(dst, Permissions::from_mode(mode))?;
        }
        Ok(())
    }
    /// A new tree has no aliases or links during this phase. Each worker
    /// owns a disjoint set of final names. Join even on failure before
    /// creating links, applying directory modes, or removing the stage.
    fn populate_files(
        &self,
        gctx: &GlobalContext,
        store: &Store,
        root: &Path,
    ) -> CargoResult<SnapshotWork> {
        let populate = |path: &Path,
                        file: &StoredFile,
                        size: u64,
                        work: &mut SnapshotWork|
         -> CargoResult<()> {
            let dst = if path.as_os_str().is_empty() {
                root.to_owned()
            } else {
                root.join(path)
            };
            let (written, kernel) = store.populate_member(
                file,
                &dst,
                UNIX_EPOCH + Duration::from_secs(SNAPSHOT_TIME as u64),
            )?;
            ensure!(written == size, "virtual snapshot object changed");
            if kernel {
                work.kernel_files += 1;
                work.kernel_bytes += size;
            } else {
                work.streamed_files += 1;
                work.streamed_bytes += size;
            }
            Ok(())
        };
        let completed = Workers::new(gctx)?.run(
            "restore",
            self.files.iter(),
            |(path, &(file, size)), work| populate(path, file, size, work),
        )?;
        let mut work = SnapshotWork::default();
        for part in completed {
            work += part;
        }
        Ok(work)
    }
}

/// Install an independent copy at an absent file or empty private directory.
/// Only the final rename makes it visible. The caller mounts it read-only.
pub(crate) fn materialize(
    gctx: &GlobalContext,
    id: &str,
    dest: &Path,
) -> CargoResult<SnapshotWork> {
    let id = ContentHash::from_hex(id).context("invalid virtual snapshot ID")?;
    let installation = match dest.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && dest.read_dir()?.next().is_none(),
                "virtual snapshot destination already exists"
            );
            Installation::EmptyDirectory
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Installation::New,
        Err(error) => return Err(error.into()),
    };
    restore(gctx, id, dest, installation, None).map(|(_, work)| work)
}

pub(crate) fn materialize_subtree(
    gctx: &GlobalContext,
    id: &str,
    dest: &Path,
    prefix: &Path,
) -> CargoResult<()> {
    let id = ContentHash::from_hex(id).context("invalid virtual snapshot ID")?;
    restore(gctx, id, dest, Installation::New, Some(prefix)).map(drop)
}

mod changes;
mod directory;
mod workers;
pub(crate) use changes::derive;
mod selection;
pub(crate) use selection::{inspect, preview};
mod projection;
pub(crate) use projection::{Projection, materialize_cached, project, projection_path};
pub(super) use projection::{collect as collect_projections, root as projection_root};

enum Installation {
    New,
    EmptyDirectory,
    Repair,
}

/// Graph metadata is a bounded single file. Read and verify the object in
/// memory without writing a second copy, even for a cold provider lookup.
pub(crate) fn read_file(gctx: &GlobalContext, id: &str, limit: u64) -> CargoResult<Vec<u8>> {
    let id = ContentHash::from_hex(id).context("invalid virtual snapshot ID")?;
    with_snapshot(gctx, id, |store, manifest, require, remember| {
        let tree = manifest.validate()?;
        let (file, size) = tree
            .files
            .get(Path::new(""))
            .context("expected a file snapshot")?;
        ensure!(*size <= limit, "oversized virtual snapshot file");
        require.prepare(&manifest, &manifest.sizes)?;
        let data = store
            .read_object(file.hash, *size)
            .context("invalid snapshot object")?;
        ensure!(data.len() as u64 == *size, "invalid snapshot size");
        remember()?;
        Ok(data)
    })
}

/// Review the authenticated member names without requesting file contents.
pub(crate) fn check_paths(
    gctx: &GlobalContext,
    id: &str,
    mut check: impl FnMut(&Path, bool) -> CargoResult<()>,
) -> CargoResult<()> {
    with_snapshot(gctx, ContentHash::from_hex(id)?, |_, manifest, _, _| {
        let tree = manifest.validate()?;
        for path in tree.directories.keys() {
            check(path, true)?;
        }
        for path in tree.files.keys().chain(tree.links.keys()) {
            check(path, false)?;
        }
        Ok(())
    })
}

/// Confirm an automatically computed file set against the captured object,
/// independently of any subsequent changes in the live checkout.
pub(crate) fn check_selected_files(
    gctx: &GlobalContext,
    id: &str,
    files: &BTreeMap<PathBuf, ContentHash>,
) -> CargoResult<()> {
    with_snapshot(gctx, ContentHash::from_hex(id)?, |_, manifest, _, _| {
        let tree = manifest.validate()?;
        ensure!(
            tree.links.is_empty()
                && tree.files.len() == files.len()
                && tree
                    .files
                    .iter()
                    .all(|(path, (file, _))| files.get(path) == Some(&file.hash)),
            "captured library inputs differ from the observed modules"
        );
        Ok(())
    })
}

fn with_snapshot<T>(
    gctx: &GlobalContext,
    id: ContentHash,
    consume: impl FnOnce(
        &Store,
        Manifest,
        &mut tier::SnapshotReader<'_>,
        &dyn Fn() -> CargoResult<()>,
    ) -> CargoResult<T>,
) -> CargoResult<T> {
    let key = LookupKey::from_hash(id);
    let store = gctx
        .shared_store()
        .context("virtual snapshot storage unavailable")?;
    let expected = Index::new(vec![candidate(id)]);
    let current = store.current_index(key)?;
    ensure!(
        current == Index::default() || current == expected,
        "conflicting virtual snapshot index for {id}"
    );
    let mut require = tier::snapshot_reader(gctx, store, key, &expected)?;
    let manifest = match store.load_manifest::<Manifest>(id) {
        LoadedManifest::Found(_, manifest) => manifest,
        LoadedManifest::Unavailable(error) => return Err(error.into()),
        _ => bail!("missing or invalid virtual snapshot manifest {id}"),
    };
    // Reject duplicate map keys and any noncanonical encodings even when
    // the caller was given the exact digest of those bytes.
    ensure!(
        manifest.id()? == id,
        "noncanonical virtual snapshot manifest {id}"
    );
    let manifest = manifest.expand(store, &mut require)?;
    consume(store, manifest, &mut require, &|| {
        if current == expected {
            store.touch_index(key);
            Ok(())
        } else {
            register(store, id)
        }
    })
}

fn restore(
    gctx: &GlobalContext,
    id: ContentHash,
    dest: &Path,
    installation: Installation,
    prefix: Option<&Path>,
) -> CargoResult<(Manifest, SnapshotWork)> {
    with_snapshot(gctx, id, |store, manifest, require, remember| {
        let selected = prefix.map(|prefix| manifest.select(prefix)).transpose()?;
        let view = selected.as_ref().unwrap_or(&manifest);
        let tree = view.validate()?;
        ensure!(
            !matches!(installation, Installation::EmptyDirectory) || !tree.directories.is_empty(),
            "virtual snapshot file requires an absent destination"
        );
        let parent = dest
            .parent()
            .context("missing virtual snapshot destination parent")?;
        let stage_prefix = if matches!(installation, Installation::Repair) {
            ".rejected-".to_owned()
        } else if parent == projection_root(&store.layout) {
            format!(".snapshot-{id}-")
        } else {
            ".snapshot-".to_owned()
        };
        let stage = tempfile::Builder::new()
            .prefix(&stage_prefix)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let root = stage.path().join(id.to_string());
        // Transport offsets are derived from the complete, authenticated
        // manifest. Only ask for members of the validated selection.
        let mut work = require.prepare(&manifest, &view.sizes)?;
        work += manifest.metadata_work;
        let mut repaired_dir = None;
        let mut install = || -> CargoResult<()> {
            tree.populate(gctx, store, &root, &mut work)?;
            if prefix.is_some() {
                // Do not claim a complete parent when only selected
                // objects are present locally.
                let (child, _pin) = store.write_manifest(view)?;
                register(store, child)?;
            } else {
                remember()?;
            }
            match installation {
                Installation::New => {
                    tempfile::TempPath::try_from_path(&root)?.persist_noclobber(dest)?
                }
                Installation::EmptyDirectory => fs::rename(&root, dest)?,
                Installation::Repair => {
                    if !tree.directories.is_empty() {
                        repaired_dir = Some(
                            File::options()
                                .read(true)
                                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                                .open(&root)?,
                        );
                    }
                    exchange(&root, dest)?;
                }
            }
            Ok(())
        };
        install().inspect_err(|_| {
            let _ = folders::unseal(&root);
        })?;
        if matches!(installation, Installation::Repair) {
            // Never traverse a damaged tree for cleanup. It could contain
            // unrelated data, or still be mounted by a concurrent build.
            work.repaired += 1;
            let _ = stage.keep();
            // XFS can update the moved directory's mtime on an exchange
            // across parents. Touch only the descriptor we just installed,
            // after permanently releasing the old tree from cleanup.
            if let Some(dir) = repaired_dir {
                dir.set_modified(UNIX_EPOCH + Duration::from_secs(SNAPSHOT_TIME as u64))?;
            }
            gctx.shell().warn(format!(
                "repaired virtual snapshot {id}, retained changed input at `{}`",
                root.display()
            ))?;
        }
        Ok((selected.unwrap_or(manifest), work))
    })
}

/// Keep the old tree reachable after the switch. If the filesystem cannot
/// exchange names atomically, leave the suspect tree untouched and fail.
fn exchange(staged: &Path, dest: &Path) -> CargoResult<()> {
    let staged = CString::new(staged.as_os_str().as_encoded_bytes())?;
    let dest = CString::new(dest.as_os_str().as_encoded_bytes())?;
    // SAFETY: both C strings are terminated and live for the entire syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            staged.as_ptr(),
            libc::AT_FDCWD,
            dest.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error())
            .context("cannot safely replace damaged virtual snapshot");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_storage::{garbage, layout::SharedStorageLayout, locking};
    use cargo_util_terminal::Shell;

    fn context(home: &Path, provider: &Path) -> CargoResult<GlobalContext> {
        fs::create_dir_all(home)?;
        let mut gctx = GlobalContext::new(Shell::new(), home.to_owned(), home.to_owned());
        gctx.set_search_stop_path(home);
        gctx.nightly_features_allowed = true;
        let env = (
            "CARGO_STORAGE_DIR".into(),
            provider.to_str().unwrap().to_owned(),
        );
        gctx.set_env([env].into_iter().collect());
        gctx.configure(
            0,
            true,
            None,
            false,
            false,
            false,
            &None,
            &["virtual-paths".into()],
            &[],
        )?;
        Ok(gctx)
    }

    #[test]
    fn local_tree_is_portable_independent_and_collectable() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let provider = root.join("remote");
        let gctx = context(&root.join("home"), &provider)?;
        let src = root.join("source");
        let dst = root.join("copy");
        let raw = paths::bytes2path(b"\xff")?;
        fs::create_dir_all(src.join("sub/empty"))?;
        fs::create_dir_all(src.join("target"))?;
        fs::write(src.join("target/ignored"), b"private")?;
        fs::write(src.join(&raw), b"same")?;
        fs::write(src.join("tool"), b"same")?;
        fs::set_permissions(src.join("tool"), Permissions::from_mode(0o751))?;
        fs::set_permissions(src.join("sub"), Permissions::from_mode(0o750))?;
        symlink("../tool", src.join("sub/tool"))?;
        symlink("missing", src.join("sub/dangling"))?;
        let excluded = [src.join("target")];
        let id = capture(&gctx, &src, &excluded, false)?;
        fs::create_dir(&dst)?;
        materialize(&gctx, &id, &dst)?;
        assert!(dst.join("sub/empty").is_dir());
        assert!(!dst.join("target").exists());
        assert_eq!(fs::read(dst.join(&raw))?, b"same");
        assert_eq!(fs::read(dst.join("sub/tool"))?, b"same");
        assert_eq!(
            fs::read_link(dst.join("sub/dangling"))?,
            Path::new("missing")
        );
        assert_eq!(dst.join("sub").metadata()?.mode() & 0o777, 0o750);
        assert_eq!(dst.join("tool").metadata()?.mode() & 0o777, 0o751);
        assert_eq!(capture(&gctx, &dst, &[], false)?, id);
        let layout = gctx.shared_store().unwrap().layout.clone();
        let object = layout.object_path(ContentHash::of_bytes(b"same"));
        fs::write(dst.join("tool"), b"edit")?;
        assert_eq!(fs::read(&object)?, b"same");
        assert_eq!(fs::read(src.join("tool"))?, b"same");
        assert!(materialize(&gctx, &id, &dst).is_err());
        assert_eq!(fs::read(dst.join("tool"))?, b"edit");
        assert!(!provider.exists());
        assert!(locking::try_lock_exclusive(&layout.gc_lock)?.is_none());
        drop(gctx);
        let hash = ContentHash::from_hex(&id)?;
        assert_eq!(
            garbage(&layout, None, None)?,
            [layout.index_lock(LookupKey::from_hash(hash))]
        );
        let removed = garbage(&layout, None, Some(0))?;
        assert!(removed.contains(&object));
        assert!(removed.contains(&layout.manifest_path(hash)));
        Ok(())
    }

    #[test]
    fn file_identity_tracks_contents_and_permissions() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let gctx = context(&root.join("home"), &root.join("remote"))?;
        let src = root.join("file");
        let dst = root.join("copy");
        fs::write(&src, "one")?;
        fs::set_permissions(&src, Permissions::from_mode(0o600))?;
        let id = capture(&gctx, &src, &[], false)?;
        fs::set_permissions(&src, Permissions::from_mode(0o640))?;
        let changed_mode = capture(&gctx, &src, &[], false)?;
        assert_ne!(id, changed_mode);
        fs::write(&src, "two")?;
        filetime::set_file_mtime(&src, FileTime::from_unix_time(1, 0))?;
        assert_ne!(capture(&gctx, &src, &[], false)?, changed_mode);
        materialize(&gctx, &id, &dst)?;
        assert_eq!(fs::read(&dst)?, b"one");
        assert!(materialize(&gctx, &changed_mode, &dst).is_err());
        assert_eq!(dst.metadata()?.mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn explicit_publication_and_cold_restore_only_fetch_missing_members() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let provider = root.join("remote");
        let producer = context(&root.join("producer"), &provider)?;
        let src = root.join("src");
        fs::create_dir(&src)?;
        fs::write(src.join("a"), b"shared")?;
        fs::write(src.join("b"), b"different")?;
        let id = capture(&producer, &src, &[], false)?;
        assert!(!provider.exists());
        assert_eq!(capture(&producer, &src, &[], true)?, id);
        let remote = SharedStorageLayout::new(&provider.join("cargo/v1"));
        let consumer = context(&root.join("consumer"), &provider)?;
        capture(&consumer, &src.join("a"), &[], false)?;
        fs::remove_file(remote.object_path(ContentHash::of_bytes(b"shared")))?;
        fs::rename(&src, root.join("removed"))?;
        let dst = root.join("dst");
        let hash = ContentHash::from_hex(&id)?;
        let key = LookupKey::from_hash(hash);
        let index = remote.index_entry(key);
        let actual = fs::read(&index)?;
        let other = candidate(ContentHash::of_bytes(b"other"));
        fs::write(&index, serde_json::to_vec(&Index::new(vec![other]))?)?;
        assert!(materialize(&consumer, &id, &dst).is_err());
        let local = &consumer.shared_store().unwrap().layout;
        assert!(!local.manifest_path(hash).exists());
        fs::write(index, actual)?;
        let object = remote.object_path(ContentHash::of_bytes(b"different"));
        fs::write(&object, "corrupted")?;
        assert!(materialize(&consumer, &id, &dst).is_err());
        assert!(!dst.exists());
        assert!(!local.index_entry(key).exists());
        fs::write(&object, "different")?;
        materialize(&consumer, &id, &dst)?;
        assert_eq!(fs::read(dst.join("a"))?, b"shared");
        assert_eq!(fs::read(dst.join("b"))?, b"different");
        fs::rename(&provider, root.join("offline"))?;
        materialize(&consumer, &id, &root.join("offline-copy"))?;
        assert!(!provider.exists());
        Ok(())
    }

    #[test]
    fn cached_readers_share_installation_and_survive_collection() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let home = root.join("home");
        let provider = root.join("remote");
        let gctx = context(&home, &provider)?;
        let src = root.join("source");
        fs::create_dir_all(src.join("sub"))?;
        fs::write(src.join("sub/data"), "valid")?;
        symlink("sub/data", src.join("link"))?;
        let id = capture(&gctx, &src, &[], false)?;
        let cache = root.join("imports");
        let dest = cache.join(&id);
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| -> CargoResult<()> {
            let mut readers = Vec::new();
            for _ in 0..4 {
                readers.push(scope.spawn(|| -> CargoResult<u64> {
                    barrier.wait();
                    let reader = context(&home, &provider)?;
                    materialize_cached(&reader, &id, &dest)?;
                    Ok(dest.metadata()?.ino())
                }));
            }
            for reader in readers {
                assert_eq!(reader.join().unwrap()?, dest.metadata()?.ino());
            }
            Ok(())
        })?;
        assert_eq!(dest.read_dir()?.count(), 2);
        let old = dest.metadata()?.ino();
        // Same name, size, permissions and timestamp are not sufficient.
        fs::write(dest.join("sub/data"), "wrong")?;
        filetime::set_file_mtime(
            dest.join("sub/data"),
            FileTime::from_unix_time(SNAPSHOT_TIME, 0),
        )?;
        materialize_cached(&gctx, &id, &dest)?;
        let repaired = dest.metadata()?.ino();
        assert_ne!(old, repaired);
        assert_eq!(fs::read(dest.join("link"))?, b"valid");
        assert_eq!(dest.metadata()?.mtime(), SNAPSHOT_TIME);
        assert!(materialize_cached(&gctx, &id, &dest)?.reused);
        let rejected = cache
            .read_dir()?
            .filter_map(Result::ok)
            .find(|e| e.file_name().as_encoded_bytes().starts_with(b".rejected-"))
            .unwrap();
        assert_eq!(fs::read(rejected.path().join(&id).join("link"))?, b"wrong");

        let store_root = gctx.shared_store().unwrap().layout.root.clone();
        drop(gctx);
        fs::rename(store_root, root.join("evicted"))?;
        let gctx = context(&home, &provider)?;
        materialize_cached(&gctx, &id, &dest)?;
        assert_eq!(dest.metadata()?.ino(), repaired);
        assert!(!provider.exists());
        assert_eq!(
            gctx.shared_store()
                .unwrap()
                .layout
                .objects
                .read_dir()?
                .count(),
            0
        );
        // If reconstruction isn't possible, leave the modified tree alone.
        fs::write(dest.join("extra"), "user data")?;
        assert!(materialize_cached(&gctx, &id, &dest).is_err());
        assert_eq!(fs::read(dest.join("extra"))?, b"user data");
        Ok(())
    }

    #[test]
    fn cached_files_must_be_independent_and_never_follow_cache_links() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let gctx = context(&root.join("home"), &root.join("remote"))?;
        let src = root.join("source");
        fs::write(&src, b"bytes")?;
        let id = capture(&gctx, &src, &[], false)?;
        let cache = root.join("imports");
        let dest = cache.join(&id);
        symlink(root, &cache)?;
        assert!(materialize_cached(&gctx, &id, &dest).is_err());
        fs::remove_file(&cache)?;
        fs::create_dir(&cache)?;
        symlink(&src, &dest)?;
        materialize_cached(&gctx, &id, &dest)?;
        assert!(dest.symlink_metadata()?.is_file());
        assert_eq!(fs::read(&src)?, b"bytes");
        fs::hard_link(&dest, root.join("other"))?;
        materialize_cached(&gctx, &id, &dest)?;
        fs::write(root.join("other"), b"changed")?;
        assert_eq!(fs::read(&dest)?, b"bytes");
        Ok(())
    }

    #[test]
    fn malformed_trees_and_link_chains_fail_closed() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let gctx = context(&root.join("home"), &root.join("remote"))?;
        let src = root.join("source");
        fs::create_dir_all(src.join("sub"))?;
        symlink("..", src.join("sub/back"))?;
        for target in ["/absolute", "../outside", "self", "sub/back/../outside"] {
            symlink(target, src.join("self"))?;
            assert!(capture(&gctx, &src, &[], false).is_err(), "{target}");
            fs::remove_file(src.join("self"))?;
        }
        let mut manifest = Manifest::default();
        assert!(manifest.validate().is_err());
        manifest.directories.insert(String::new(), 0o755);
        for path in ["../bad", "no/parent", "a/./b", "a//b", "/bad", "a\0"] {
            let encoded = hex::encode(path);
            manifest.directories.insert(encoded.clone(), 0o755);
            assert!(manifest.validate().is_err(), "{path}");
            manifest.directories.remove(&encoded);
        }
        manifest.directories.insert(hex::encode("bad"), 0o4755);
        assert!(manifest.validate().is_err());
        manifest.directories.insert(hex::encode("bad"), 0o755);
        manifest
            .links
            .insert(hex::encode("bad"), hex::encode("target"));
        assert!(manifest.validate().is_err());
        manifest.links.clear();
        // Charge every materialized copy, even for one shared object.
        let object = ContentHash::of_bytes(b"shared");
        manifest.sizes.insert(object, tier::MAX_OBJECT);
        for path in ["one", "two", "three"] {
            manifest.files.insert(
                hex::encode(path),
                StoredFile {
                    hash: object,
                    mode: Some(0o600),
                },
            );
        }
        assert!(manifest.validate().is_err());
        manifest.files.clear();
        manifest.sizes.clear();
        manifest.validate()?;
        // Even an ID matching the bytes must not admit duplicate map keys.
        let bytes = String::from_utf8(store::encode_manifest(&manifest)?)?
            .replace("\"\":493", "\"\":0,\"\":493");
        let hash = ContentHash::of_bytes(bytes.as_bytes());
        let path = gctx.shared_store().unwrap().layout.manifest_path(hash);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)?;
        assert!(materialize(&gctx, &hash.to_string(), &root.join("dst")).is_err());
        assert!(!root.join("dst").exists());
        Ok(())
    }
}
