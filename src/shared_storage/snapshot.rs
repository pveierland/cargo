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
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use cargo_util::paths;
use filetime::FileTime;
use serde::{Deserialize, Serialize};

use super::keys::{ContentHash, LookupKey};
use super::store::{self, Candidate, Index, LoadedManifest, Store, StoredFile};
use super::tier::{self, Blob, Persistence};
use super::tree::{self, MAX_BYTES, MAX_ENTRIES};
use super::{check_directory, folders, locking, open_regular};
use crate::util::flock;
use crate::{CargoResult, GlobalContext};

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
}

/// The empty name is the root, either a file or a directory. A directory has
/// an entry even when all its children were excluded. Names and link targets
/// are hex-encoded Unix bytes. Keep the standard files map for GC and upload.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: Schema,
    directories: BTreeMap<String, u32>,
    files: BTreeMap<String, StoredFile>,
    sizes: BTreeMap<ContentHash, u64>,
    links: BTreeMap<String, String>,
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
    let store = gctx
        .shared_store()
        .context("virtual snapshot storage unavailable")?;
    let excluded = excluded
        .iter()
        .chain([&store.layout.root])
        .filter_map(|p| p.strip_prefix(source).ok())
        .collect();
    let manifest = Capture::read(Some(store), source, excluded)
        .with_context(|| format!("failed to snapshot `{}`", source.display()))?;
    let (id, _pin) = store.write_manifest(&manifest)?;
    if publish {
        let limit = tier::publication_wait(gctx)?.unwrap_or(Duration::from_secs(30));
        let worker = Persistence::start(gctx, store.clone())?
            .context("publishing a virtual snapshot requires an enabled storage destination")?;
        gctx.with_publication_budget(limit, |wait| {
            let started = Instant::now();
            worker.discover(Some(wait));
            let upload = worker.announce(LookupKey::from_hash(id), &candidate(id))?;
            register(store, id)?;
            worker.submit(upload);
            worker.finish(wait.saturating_sub(started.elapsed()))
        })?;
    } else {
        register(store, id)?;
    }
    Ok(id.to_string())
}

struct Capture<'a> {
    /// No store when just verifying a previously materialized tree.
    store: Option<&'a Store>,
    excluded: BTreeSet<&'a Path>,
    manifest: Manifest,
    bytes_left: u64,
    names_left: usize,
}

impl<'a> Capture<'a> {
    fn read(
        store: Option<&'a Store>,
        source: &Path,
        excluded: BTreeSet<&'a Path>,
    ) -> CargoResult<Manifest> {
        let mut capture = Self {
            store,
            excluded,
            manifest: Manifest::default(),
            bytes_left: MAX_BYTES,
            names_left: store::MAX_MANIFEST as usize,
        };
        capture.visit(source, Path::new(""), 0)?;
        capture.manifest.validate()?;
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
            self.manifest.len() < MAX_ENTRIES,
            "too many virtual snapshot members"
        );
        let name = self.encode(relative)?;
        let meta = path.symlink_metadata()?;
        if self.store.is_none() {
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
            for child in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
                let child = child?;
                let member = relative.join(child.file_name());
                self.visit(&child.path(), &member, depth + 1)
                    .with_context(|| format!("failed to capture `{}`", member.display()))?;
            }
        } else if meta.is_file() {
            self.file(path, name, &meta)?;
        } else if meta.is_symlink() && depth != 0 {
            let target = self.encode(&fs::read_link(path)?)?;
            self.manifest.links.insert(name, target);
        } else {
            bail!(
                "virtual snapshots require regular files, directories or internal relative links"
            );
        }
        let after = path.symlink_metadata()?;
        ensure!(
            meta.dev() == after.dev()
                && meta.ino() == after.ino()
                && meta.ctime() == after.ctime()
                && meta.ctime_nsec() == after.ctime_nsec(),
            "virtual snapshot source changed"
        );
        Ok(())
    }

    fn file(&mut self, path: &Path, name: String, meta: &fs::Metadata) -> CargoResult<()> {
        let size = meta.len();
        ensure!(size <= tier::MAX_OBJECT, "virtual snapshot file too large");
        self.bytes_left = self
            .bytes_left
            .checked_sub(size)
            .context("virtual snapshot too large")?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(open_regular(path)?.take(size + 1))?;
        ensure!(hasher.count() == size, "virtual snapshot source changed");
        let hash = ContentHash::from_blake3(hasher.finalize());
        let file = match self.store {
            Some(store) => store.store_object(path, hash)?.file,
            None => StoredFile {
                hash,
                mode: Some(meta.mode() & 0o777),
            },
        };
        self.manifest.files.insert(name, file);
        self.manifest.sizes.insert(hash, size);
        Ok(())
    }
}

/// All names and links have been checked before the first write.
#[derive(Default)]
struct Tree<'a> {
    directories: BTreeMap<PathBuf, u32>,
    files: BTreeMap<PathBuf, (&'a StoredFile, u64)>,
    links: BTreeMap<PathBuf, PathBuf>,
}

impl Manifest {
    fn id(&self) -> CargoResult<ContentHash> {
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

    fn validate(&self) -> CargoResult<Tree<'_>> {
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
        store: &Store,
        root: &Path,
        mut require: impl FnMut(Blob) -> CargoResult<u64>,
    ) -> CargoResult<()> {
        let time = FileTime::from_unix_time(SNAPSHOT_TIME, 0);
        // Parents precede children. Never traverse a restored link while
        // creating a member. Apply directory modes only after all writes.
        for path in self.directories.keys() {
            fs::create_dir(root.join(path))?;
        }
        for (path, &(file, size)) in &self.files {
            let dst = if path.as_os_str().is_empty() {
                root.to_owned()
            } else {
                root.join(path)
            };
            ensure!(
                require(Blob::Object(file.hash))? == size,
                "invalid virtual snapshot object size"
            );
            ensure!(
                store.materialize_object(file, &dst)? == size,
                "virtual snapshot object changed"
            );
            filetime::set_file_mtime(&dst, time)?;
        }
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
}

/// Install an independent copy at an absent file or empty private directory.
/// Only the final rename makes it visible. The caller mounts it read-only.
pub(crate) fn materialize(gctx: &GlobalContext, id: &str, dest: &Path) -> CargoResult<()> {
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
    restore(gctx, id, dest, installation)
}

/// A retained import can be the last copy after local GC or remote eviction.
/// Derive its manifest again without storing files or trusting a marker. Share
/// the lock between readers, then recheck after waiting for another installer.
pub(crate) fn materialize_cached(gctx: &GlobalContext, id: &str, dest: &Path) -> CargoResult<()> {
    let hash = ContentHash::from_hex(id).context("invalid virtual snapshot ID")?;
    let parent = dest
        .parent()
        .context("missing virtual snapshot cache parent")?;
    ensure!(
        dest.as_os_str() == parent.join(id).as_os_str(),
        "invalid virtual snapshot cache path"
    );
    paths::create_dir_all(parent)?;
    check_directory(parent)?;
    let lock = parent.join(format!(".{id}.lock"));
    let verified = || {
        let result = Capture::read(None, dest, BTreeSet::new()).and_then(|manifest| manifest.id());
        if !result.is_ok_and(|actual| actual == hash) {
            return false;
        }
        if let Some(store) = gctx.shared_store() {
            store.touch_index(LookupKey::from_hash(hash));
        }
        true
    };
    {
        let _reader = locking::lock(&lock, flock::lock_shared)?;
        if verified() {
            return Ok(());
        }
    }
    let _writer = locking::lock(&lock, flock::lock_exclusive)?;
    let installation = match dest.symlink_metadata() {
        Ok(_) if verified() => return Ok(()),
        Ok(_) => Installation::Repair,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Installation::New,
        Err(error) => return Err(error.into()),
    };
    restore(gctx, hash, dest, installation)
}

enum Installation {
    New,
    EmptyDirectory,
    Repair,
}

fn restore(
    gctx: &GlobalContext,
    id: ContentHash,
    dest: &Path,
    installation: Installation,
) -> CargoResult<()> {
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
    let mut require = tier::snapshot_reader(gctx, store, key, &expected);
    require(Blob::Manifest(id))?;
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
    let tree = manifest.validate()?;
    ensure!(
        !matches!(installation, Installation::EmptyDirectory) || !tree.directories.is_empty(),
        "virtual snapshot file requires an absent destination"
    );
    let parent = dest
        .parent()
        .context("missing virtual snapshot destination parent")?;
    let stage = tempfile::Builder::new()
        .prefix(if matches!(installation, Installation::Repair) {
            ".rejected-"
        } else {
            ".snapshot-"
        })
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let root = stage.path().join(id.to_string());
    let install = || -> CargoResult<()> {
        tree.populate(store, &root, require)?;
        if current == expected {
            store.touch_index(key);
        } else {
            register(store, id)?;
        }
        match installation {
            Installation::New => {
                tempfile::TempPath::try_from_path(&root)?.persist_noclobber(dest)?
            }
            Installation::EmptyDirectory => fs::rename(&root, dest)?,
            Installation::Repair => exchange(&root, dest)?,
        }
        Ok(())
    };
    install().inspect_err(|_| {
        let _ = folders::unseal(&root);
    })?;
    if matches!(installation, Installation::Repair) {
        // Never traverse a damaged tree for cleanup. It could contain
        // unrelated data, or still be mounted by a concurrent build.
        let _ = stage.keep();
        gctx.shell().warn(format!(
            "repaired virtual snapshot {id}, retained changed input at `{}`",
            root.display()
        ))?;
    }
    Ok(())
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
    use crate::shared_storage::{garbage, layout::SharedStorageLayout};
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
