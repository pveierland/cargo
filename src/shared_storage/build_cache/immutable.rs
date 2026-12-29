//! Directories in which nothing changes once it exists.
//!
//! Package managers such as Nix and Guix, and some installations of toolchains,
//! give each version of a package its own directory. The user can name the
//! directory that contains them. An input below such an entry is then
//! identified by its location, without reading it.
//!
//! This only applies below an entry. The directory itself still changes when
//! an entry is added or removed. A link from another place can lead to a new
//! entry, so an input is always identified by the location without links.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
use std::sync::Mutex;

use cargo_util::paths;

use crate::shared_storage::folders::Folders;
use crate::{CargoResult, GlobalContext};

#[cfg(unix)]
use super::ContentHash;
use super::macros::{Kind, Location};

#[cfg(unix)]
type LinkerDigest = Arc<Mutex<Option<ContentHash>>>;

#[derive(Default)]
pub(super) struct ImmutableRoots {
    /// Existing directories, without links.
    roots: Vec<PathBuf>,
    /// A verified bind of an immutable toolchain. Keep the host location
    /// in the evidence so a different mount at the same name misses.
    toolchain: Option<(PathBuf, PathBuf)>,
    folders: Option<(PathBuf, Folders)>,
    /// Entries that are read-only, which many compilations use. Any other
    /// entry can still change, for example while it is being installed.
    entries: Mutex<BTreeSet<PathBuf>>,
    /// The location of directories that contain nothing mutable.
    libraries: Mutex<BTreeMap<PathBuf, Option<PathBuf>>>,
    /// First successful read of each immutable host tool in this build.
    #[cfg(unix)]
    linkers: Mutex<BTreeMap<PathBuf, LinkerDigest>>,
}

/// A location that cannot change, and how to verify it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ImmutableLocation {
    /// The shortest path that determines the location. It is outside of the
    /// entry if it is a link.
    pub(super) path: PathBuf,
    /// What the path leads to.
    pub(super) target: PathBuf,
}

/// A literal spelling below a protected entry. Its ancestors outside
/// the entry can still change before the input is recorded.
pub(super) struct PendingEntry(PathBuf);

impl PendingEntry {
    fn verify(self) -> Option<ImmutableLocation> {
        let entry = self.0;
        let actual = entry.canonicalize().ok()?;
        (actual.as_os_str() == entry.as_os_str()).then_some(ImmutableLocation {
            path: entry,
            target: actual,
        })
    }
}

impl ImmutableRoots {
    /// The output of shared build scripts is immutable in addition to the
    /// directories that the user names.
    pub(super) fn configured(
        gctx: &GlobalContext,
        folders: &Folders,
        native: bool,
    ) -> CargoResult<Self> {
        paths::create_dir_all(folders.root())?;
        let roots = crate::shared_storage::tier::immutable_roots(gctx)?;
        let mut roots = Self::new(roots.into_iter().chain([folders.root().to_owned()]));
        // Allocation may be disabled while the local script record still
        // points to a sealed native folder. Private pins remain mutable.
        if native {
            paths::create_dir_all(folders.native_root())?;
        }
        if gctx
            .virtual_paths
            .as_ref()
            .is_none_or(|layout| layout.native().is_some())
            && folders.native_root().is_dir()
        {
            let root = folders.native_root().canonicalize()?;
            roots.roots.push(root.clone());
            roots.folders = Some((root, folders.clone()));
        }
        if let Some(layout) = &gctx.virtual_paths
            && let Some((logical, source)) = layout.toolchain_mount()
        {
            roots.bind_toolchain(logical, source);
        }
        Ok(roots)
    }

    pub(super) fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            // A shared configuration can name directories of other hosts.
            roots: (roots.into_iter())
                .filter_map(|root| root.canonicalize().ok())
                .filter(|root| root.is_dir())
                .collect(),
            ..Self::default()
        }
    }

    fn bind_toolchain(&mut self, logical: &Path, source: &Path) {
        if let Ok(source) = source.canonicalize()
            && self.is_protected(&source)
            && same_file::is_same_file(logical, &source).unwrap_or(false)
        {
            self.toolchain = Some((logical.to_path_buf(), source));
        }
    }

    /// Resolve symlinks in the namespace *before* translating. A relative
    /// symlink can leave the mount and point to a mutable host file.
    fn translate(&self, path: PathBuf) -> PathBuf {
        if let Some((logical, source)) = &self.toolchain
            && let Ok(relative) = path.strip_prefix(logical)
        {
            return join(source, relative);
        }
        path
    }

    pub(super) fn roots(&self) -> impl Iterator<Item = &Path> {
        self.roots.iter().map(PathBuf::as_path)
    }

    /// A previous script may have used a tool that is now unavailable.
    /// Check readability before including it in turn coordination, without
    /// rehashing a tool whose immutable location identifies its contents.
    pub(super) fn readable_program(&self, path: &Path, mutable: impl FnOnce() -> bool) -> bool {
        match self.resolve(path) {
            Some(target) => target.is_file() && std::fs::File::open(target).is_ok(),
            None => mutable(),
        }
    }

    /// Follow all links of a path. Return the location if neither it nor its
    /// absence can change. A logical mount alone is insufficient here.
    /// In particular an output symlink is stored without target evidence.
    pub(super) fn resolve(&self, path: &Path) -> Option<PathBuf> {
        let (location, _) = self.canonical(path)?;
        self.is_protected(&location).then_some(location)
    }

    /// The explicit host link ID doesn't confer immutability. Reopen the
    /// selected tool each time and only share bytes from a protected entry.
    #[cfg(unix)]
    pub(super) fn linker_digest(&self, path: &Path) -> Option<ContentHash> {
        let file = std::fs::File::open(path).ok()?;
        let target = self.immutable_linker(path, &file);
        let read = || super::digest_with_buffer(file, &mut [0; 64 * 1024]);
        let Some(target) = target else {
            return read();
        };
        let entry = self
            .linkers
            .lock()
            .unwrap()
            .entry(target)
            .or_default()
            .clone();
        let mut digest = entry.lock().unwrap();
        if digest.is_none() {
            *digest = read();
        }
        *digest
    }

    #[cfg(unix)]
    fn immutable_linker(&self, path: &Path, file: &std::fs::File) -> Option<PathBuf> {
        use std::os::unix::fs::MetadataExt;

        let opened = file.metadata().ok()?;
        if !opened.is_file() || !opened.permissions().readonly() {
            return None;
        }
        // Require a real, canonical entry. A changed symlink must never
        // associate the opened file's bytes with a different tool.
        let target = path.canonicalize().ok()?;
        if !self.is_protected(&target) {
            return None;
        }
        let current = target.symlink_metadata().ok()?;
        (opened.dev() == current.dev() && opened.ino() == current.ino()).then_some(target)
    }

    /// For recorded inputs only. The caller must retain the returned host
    /// identity and compare it on every hit, since the mount can change.
    pub(super) fn recorded(&self, path: &Path) -> Option<PathBuf> {
        let (location, _) = self.canonical(path)?;
        let location = self.translate(location);
        self.is_protected(&location).then_some(location)
    }

    /// For missing names, also return the byte length of the resolved existing ancestor.
    fn canonical(&self, path: &Path) -> Option<(PathBuf, Option<usize>)> {
        if self.roots.is_empty() {
            return None;
        }
        match path.canonicalize() {
            Ok(location) => Some((location, None)),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                missing(path).map(|(location, len)| (location, Some(len)))
            }
            Err(_) => None,
        }
    }

    /// Reduce a path to the part that determines its location, so that many
    /// files of an entry have the same evidence.
    pub(super) fn locate(&self, path: &Path) -> Option<ImmutableLocation> {
        let (resolved, existing_len) = self.canonical(path)?;
        let direct = literal(path, &resolved, existing_len);
        let location = self.translate(resolved);
        let entry = self.protected_entry(&location)?;
        if direct
            && let Some(evidence) = self
                .direct_entry(path, existing_len, entry)
                .and_then(PendingEntry::verify)
        {
            return Some(evidence);
        }
        Some(self.reduce(path, location))
    }

    /// Share one resolution between script filtering and recording. Filtering
    /// can discard this observation, so never establish protection here.
    pub(super) fn direct_script_input(&self, path: &Path) -> Option<(Location, PendingEntry)> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let root = self.roots().find(|root| path.starts_with(root))?;
        let Component::Normal(name) = path.strip_prefix(root).ok()?.components().next()? else {
            return None;
        };
        let entry = root.join(name);
        if !self.entries.lock().unwrap().contains(&entry) {
            return None;
        }
        let (resolved, existing_len) = self.canonical(path)?;
        if !literal(path, &resolved, existing_len) {
            return None;
        }
        let pending = self.direct_entry(path, existing_len, entry)?;
        // Match Location::of, including its empty join for an existing path.
        let location = if existing_len.is_some() {
            Location {
                path: path.to_owned(),
                kind: Kind::Missing,
            }
        } else {
            Location {
                kind: if resolved.is_dir() {
                    Kind::Directory
                } else {
                    Kind::File
                },
                path: resolved.join(""),
            }
        };
        Some((location, pending))
    }

    /// Check the entry at recording time, after filtering, just as in locate.
    pub(super) fn script_location(
        &self,
        path: &Path,
        pending: Option<PendingEntry>,
    ) -> Option<ImmutableLocation> {
        pending
            .and_then(PendingEntry::verify)
            .or_else(|| self.locate(path))
    }

    fn direct_entry(
        &self,
        path: &Path,
        existing_len: Option<usize>,
        entry: PathBuf,
    ) -> Option<PendingEntry> {
        // A literal Linux path under a single root has exactly one possible
        // first protected ancestor. Recheck that entry independently. Never
        // infer a direct spelling from a previous lookup or from Path equality,
        // which normalizes separators and dot components.
        if cfg!(target_os = "linux")
            // Only the literal suffix below an existing entry can be missing.
            && existing_len.is_none_or(|len| entry.as_os_str().len() <= len)
            && self
                .toolchain
                .as_ref()
                .is_none_or(|(logical, _)| !path.starts_with(logical))
            && self
                .roots()
                .filter(|root| path.starts_with(root))
                .nth(1)
                .is_none()
        {
            return Some(PendingEntry(entry));
        }
        None
    }

    fn reduce(&self, path: &Path, location: PathBuf) -> ImmutableLocation {
        let mut ancestors: Vec<_> = path.ancestors().collect();
        ancestors.reverse();
        for ancestor in ancestors {
            let Ok(target) = ancestor.canonicalize() else {
                break;
            };
            let target = self.translate(target);
            if self.is_protected(&target) {
                let rest = path.strip_prefix(ancestor).unwrap();
                if join(&target, rest) == location {
                    return ImmutableLocation {
                        path: ancestor.to_owned(),
                        target,
                    };
                }
                // Another link follows. The complete path covers all of them.
                break;
            }
        }
        ImmutableLocation {
            path: path.to_owned(),
            target: location,
        }
    }

    /// Return the location of a directory if neither the directory nor any
    /// file that it links to can change.
    pub(super) fn library_directory(&self, path: &Path) -> Option<PathBuf> {
        let location = self.resolve(path)?;
        if let Some(known) = self.libraries.lock().unwrap().get(&location) {
            return known.clone();
        }
        let is_closed = || {
            let mut entries = std::fs::read_dir(&location).ok()?;
            entries
                .all(|entry| {
                    entry.is_ok_and(|entry| {
                        entry.file_type().is_ok_and(|ty| !ty.is_symlink())
                            || self.resolve(&entry.path()).is_some()
                    })
                })
                .then(|| location.clone())
        };
        let result = is_closed();
        let mut libraries = self.libraries.lock().unwrap();
        libraries.insert(location, result.clone());
        result
    }

    /// Whether a location without links is inside a complete entry.
    fn is_protected(&self, location: &Path) -> bool {
        self.protected_entry(location).is_some()
    }

    fn protected_entry(&self, location: &Path) -> Option<PathBuf> {
        self.roots.iter().find_map(|root| {
            let Some(Component::Normal(name)) = (location.strip_prefix(root).ok())
                .and_then(|relative| relative.components().next())
            else {
                return None;
            };
            let entry = root.join(name);
            if self.entries.lock().unwrap().contains(&entry) {
                return Some(entry);
            }
            let is_read_only =
                (entry.symlink_metadata()).is_ok_and(|meta| meta.permissions().readonly());
            if is_read_only {
                if let Some((directory, folders)) = &self.folders
                    && root == directory
                    && folders.is_private(&folders.native_root().join(name))
                {
                    return None;
                }
                self.entries.lock().unwrap().insert(entry.clone());
            }
            is_read_only.then_some(entry)
        })
    }
}

/// Resolve a path that does not exist, up to the first missing name.
fn missing(path: &Path) -> Option<(PathBuf, usize)> {
    let existing = path.ancestors().skip(1).find(|path| path.exists())?;
    let rest = path.strip_prefix(existing).unwrap();
    let mut names = rest.components();
    let parent = existing.canonicalize().ok()?;
    let first = parent.join(names.next()?);
    // The target of a dangling link can appear later.
    let is_absent =
        (first.symlink_metadata()).is_err_and(|error| error.kind() == ErrorKind::NotFound);
    // Without parents, the remaining names are literal.
    let is_literal = rest
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    (is_absent && is_literal).then(|| (first.join(names.as_path()), parent.as_os_str().len()))
}

fn literal(path: &Path, resolved: &Path, existing_len: Option<usize>) -> bool {
    match existing_len {
        Some(len) => direct_missing(path, resolved, len),
        None => path.as_os_str() == resolved.as_os_str(),
    }
}

/// The synthesized suffix can retain dots and repeated separators. Require
/// literal components even when its bytes match the original spelling.
fn direct_missing(path: &Path, resolved: &Path, existing_len: usize) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    let target = resolved.as_os_str().as_encoded_bytes();
    // Joining an empty remainder in missing() adds a slash to the target.
    (raw == target || target.strip_suffix(b"/") == Some(raw))
        && raw
            .get(existing_len..)
            .and_then(|rest| rest.strip_prefix(b"/"))
            .is_some_and(|names| {
                names
                    .split(|&b| b == b'/')
                    .all(|part| !part.is_empty() && part != b"." && part != b"..")
            })
}

/// Unlike `Path::join`, don't add a separator for an empty path.
fn join(base: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        base.to_owned()
    } else {
        base.join(rest)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn protect(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Allow the removal of the temporary directory.
    struct Writable<'a>(&'a Path);

    impl Drop for Writable<'_> {
        fn drop(&mut self) {
            protect(self.0, 0o755);
        }
    }

    #[test]
    fn linker_digests_follow_immutable_targets_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let tools = store.join("tools");
        fs::create_dir_all(&tools).unwrap();
        let first = tools.join("first");
        let second = tools.join("second");
        let outside = dir.path().join("outside");
        let link = dir.path().join("ld");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"other").unwrap();
        fs::write(&outside, b"other").unwrap();
        protect(&first, 0o555);
        protect(&second, 0o555);
        protect(&outside, 0o555);
        let roots = ImmutableRoots::new([store]);
        symlink(&first, &link).unwrap();
        let check = |n| {
            assert_eq!(roots.linker_digest(&link), super::super::file_digest(&link));
            assert_eq!(roots.linkers.lock().unwrap().len(), n);
        };
        check(0); // still a writable store entry
        let _writable = Writable(&tools);
        protect(&tools, 0o555);
        check(1);
        check(1);
        let opened = fs::File::open(&link).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&second, &link).unwrap();
        assert!(roots.immutable_linker(&link, &opened).is_none());
        check(2);
        fs::remove_file(&link).unwrap();
        symlink(&outside, &link).unwrap();
        check(2);
        protect(&outside, 0o755);
        fs::write(&outside, b"again").unwrap();
        check(2);
        fs::remove_file(&link).unwrap();
        assert!(roots.linker_digest(&link).is_none());
    }

    #[test]
    fn only_matching_immutable_toolchains_can_be_translated() {
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        let source = tools.join("compiler");
        let logical = dir.path().join("mounted");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir(&logical).unwrap();
        fs::write(source.join("rust-lld"), b"linker").unwrap();
        fs::hard_link(source.join("rust-lld"), logical.join("rust-lld")).unwrap();
        let mut roots = ImmutableRoots::new([tools]);
        let _writable = Writable(&source);
        protect(&source, 0o555);
        roots.bind_toolchain(&logical, &source);
        assert!(roots.toolchain.is_none());
        // A bind keeps the inode while canonicalization preserves the
        // logical name. Model that mapping after checking the real guard.
        roots.bind_toolchain(&source, &source);
        assert!(roots.toolchain.is_some());
        roots.toolchain = Some((logical.clone(), source.clone()));
        assert!(roots.resolve(&logical).is_none());
        assert!(roots.library_directory(&logical).is_none());
        assert!(roots.resolve(&logical.join("rust-lld")).is_none());
        assert_eq!(
            roots.recorded(&logical.join("rust-lld")),
            Some(source.join("rust-lld"))
        );
        assert_eq!(
            roots.recorded(&logical.join("absent")),
            Some(source.join("absent"))
        );
        let evidence = roots.locate(&logical.join("absent")).unwrap();
        assert_eq!(evidence.path, logical);
        assert_eq!(roots.recorded(&evidence.path), Some(source.clone()));
        roots.toolchain = Some((logical.clone(), source.join("other-version")));
        assert_ne!(roots.recorded(&evidence.path), Some(evidence.target));
        let outside = dir.path().join("elsewhere");
        fs::write(&outside, b"mutable").unwrap();
        symlink(&outside, logical.join("escape")).unwrap();
        assert!(roots.locate(&logical.join("escape")).is_none());
    }

    #[test]
    fn locations() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let root = dir.join("root");
        let entry = root.join("entry");
        fs::create_dir_all(entry.join("lib")).unwrap();
        fs::create_dir_all(root.join("incomplete")).unwrap();
        fs::write(dir.join("mutable"), "").unwrap();
        for file in ["entry/lib/a", "incomplete/a"] {
            fs::write(root.join(file), "").unwrap();
        }
        symlink("lib", entry.join("inside")).unwrap();
        symlink(dir.join("mutable"), entry.join("outside")).unwrap();
        symlink(dir.join("later"), entry.join("dangling")).unwrap();
        symlink(&entry, dir.join("current")).unwrap();
        protect(&entry, 0o555);
        let _writable = Writable(&entry);

        let roots = ImmutableRoots::new([root.clone(), dir.join("other-host")]);
        let locate =
            |path: PathBuf| (roots.locate(&path)).map(|location| (location.path, location.target));
        let of_entry = Some((entry.clone(), entry.clone()));
        for path in ["", "lib", "lib/a", "missing", "lib/missing/a"] {
            assert_eq!(locate(join(&entry, Path::new(path))), of_entry, "{path}");
        }
        // Links in an entry are fixed, but the remaining path has another
        // meaning.
        assert_eq!(
            locate(entry.join("inside/a")),
            Some((entry.join("inside/a"), entry.join("lib/a")))
        );
        assert_eq!(
            locate(dir.join("current/lib/a")),
            Some((dir.join("current"), entry.clone()))
        );
        for path in ["outside", "dangling", "missing/../lib/a"] {
            assert_eq!(locate(entry.join(path)), None, "{path}");
        }
        for path in ["", "missing", "missing/a", "incomplete/a", "../mutable"] {
            assert_eq!(locate(join(&root, Path::new(path))), None, "{path}");
        }
        assert!(ImmutableRoots::default().locate(&entry).is_none());
    }

    #[test]
    fn direct_missing_spelling() {
        let parent = Path::new("/store/entry");
        let direct = |name: &str, target: &str| {
            direct_missing(
                &parent.join(name),
                &parent.join(target),
                parent.as_os_str().len(),
            )
        };
        assert!(direct("missing", "missing/"));
        assert!(direct("missing/child", "missing/child"));
        assert!(!direct("alias/child", "other/child"));
        for name in [
            "missing/",
            "missing//child",
            "missing/./child",
            "missing/../child",
        ] {
            assert!(!direct(name, name), "{name}");
        }
    }

    #[test]
    fn direct_entries_match_the_ancestor_walk() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let root = dir.join("store");
        let entry = root.join("one");
        let lib = entry.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("file"), "").unwrap();
        symlink("lib", entry.join("inside")).unwrap();
        protect(&entry, 0o555);
        let _entry = Writable(&entry);
        protect(&lib, 0o555);
        let _lib = Writable(&lib);
        let alias = dir.join("alias");
        symlink(&entry, &alias).unwrap();

        for roots in [
            ImmutableRoots::new([root.clone()]),
            // The inner root finds a protected entry first, but the outer
            // root supplies the shortest evidence.
            ImmutableRoots::new([entry.clone(), root.clone()]),
        ] {
            for path in [
                entry.clone(),
                lib.join("file"),
                lib.join("missing"),
                lib.join("missing/child"),
                lib.join("missing/"),
                lib.join("missing//child"),
                lib.join("missing/./child"),
                entry.join("inside/file"),
                entry.join("inside/missing"),
                entry.join("lib/../lib/file"),
                entry.join("./lib//file"),
                alias.join("lib/file"),
                alias.join("lib/missing"),
            ] {
                let location = roots.recorded(&path).unwrap();
                let expected = roots.reduce(&path, location);
                let actual = roots.locate(&path).unwrap();
                assert_eq!(actual.path.as_os_str(), expected.path.as_os_str());
                assert_eq!(actual.target.as_os_str(), expected.target.as_os_str());
            }
            assert_eq!(roots.locate(&lib.join("file")).unwrap().path, entry);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn direct_script_inputs_match_separate_lookups() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let entry = root.join("one");
        let lib = entry.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("file"), "").unwrap();
        symlink("lib", entry.join("inside")).unwrap();
        symlink("absent", entry.join("dangling")).unwrap();
        let mut roots = ImmutableRoots::new([root.clone()]);
        assert!(roots.direct_script_input(&lib).is_none());
        assert!(roots.locate(&lib).is_none());
        protect(&entry, 0o555);
        let _entry = Writable(&entry);
        // A filtered observation must not populate the protected entry set.
        assert!(roots.direct_script_input(&lib).is_none());
        assert!(roots.entries.lock().unwrap().is_empty());
        roots.locate(&lib).unwrap();
        for path in [
            entry.clone(),
            lib.join("file"),
            lib.join("missing"),
            lib.join("missing/child"),
        ] {
            let (location, pending) = roots.direct_script_input(&path).unwrap();
            let evidence = pending.verify().unwrap();
            let expected = Location::of(&path);
            assert_eq!(location.path.as_os_str(), expected.path.as_os_str());
            assert!(location.kind == expected.kind);
            let expected = roots.locate(&path).unwrap();
            assert_eq!(evidence.path.as_os_str(), expected.path.as_os_str());
            assert_eq!(evidence.target.as_os_str(), expected.target.as_os_str());
        }
        for name in [
            "inside/file",
            "inside/missing",
            "dangling",
            "dangling/child",
            "lib/../lib/file",
            "./lib/file",
            "lib/file/child",
            "lib/missing/",
            "lib/missing//child",
            "lib/missing/./child",
        ] {
            assert!(
                roots.direct_script_input(&entry.join(name)).is_none(),
                "{name}"
            );
        }
        roots.toolchain = Some((entry.clone(), root.join("elsewhere")));
        assert!(roots.direct_script_input(&lib).is_none());
        roots.toolchain = None;
        roots.roots.push(entry.clone());
        assert!(roots.direct_script_input(&lib).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn script_recording_rechecks_the_store_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let store = dir.join("store");
        let moved = dir.join("moved");
        let other = dir.join("other");
        let outside = dir.join("mutable");
        for base in [&store, &other, &outside] {
            fs::create_dir_all(base.join("one")).unwrap();
            fs::write(base.join("one/file"), "").unwrap();
        }
        let entry = store.join("one");
        let alternate = other.join("one");
        protect(&entry, 0o555);
        let _entry = Writable(&entry);
        protect(&alternate, 0o555);
        let _alternate = Writable(&alternate);
        let roots = ImmutableRoots::new([store.clone(), other.clone()]);
        for path in [entry.join("file"), entry.join("missing/child")] {
            let original = roots.locate(&path).unwrap();
            for target in [&other, &outside] {
                let (_, pending) = roots.direct_script_input(&path).unwrap();
                fs::rename(&store, &moved).unwrap();
                symlink(target, &store).unwrap();
                let recorded = roots.script_location(&path, Some(pending));
                let expected = roots.locate(&path);
                let direct = roots.direct_script_input(&path);
                fs::remove_file(&store).unwrap();
                fs::rename(&moved, &store).unwrap();
                assert!(direct.is_none());
                assert_ne!(recorded.as_ref(), Some(&original));
                assert_eq!(recorded, expected);
                assert_eq!(recorded.is_some(), target == &other);
            }
        }
    }

    #[test]
    fn locating_a_mutable_alias_rechecks_its_target() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let root = dir.join("store");
        let entry = root.join("package");
        let alias = dir.join("alias");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("tool"), "").unwrap();
        fs::write(dir.join("tool"), "").unwrap();
        protect(&entry, 0o555);
        let _entry = Writable(&entry);
        let roots = ImmutableRoots::new([root]);
        symlink(&entry, &alias).unwrap();
        assert_eq!(roots.locate(&alias.join("tool")).unwrap().path, alias);
        fs::remove_file(&alias).unwrap();
        symlink(&dir, &alias).unwrap();
        assert!(roots.locate(&alias.join("tool")).is_none());
    }

    #[test]
    fn earlier_script_programs_require_readable_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let entry = root.join("package");
        fs::create_dir_all(&entry).unwrap();
        let program = entry.join("tool");
        fs::write(&program, "tool").unwrap();
        let denied = entry.join("denied");
        fs::write(&denied, "").unwrap();
        protect(&denied, 0);
        protect(&entry, 0o555);
        let _writable = Writable(&entry);
        let roots = ImmutableRoots::new([root]);
        let readable = |path: &Path| roots.readable_program(path, || panic!("unexpected hash"));
        assert!(readable(&program));
        assert!(!readable(&entry));
        assert!(!readable(&entry.join("missing")));
        // A privileged test process may still read mode-000 files.
        assert_eq!(readable(&denied), fs::File::open(&denied).is_ok());
        let mutable = dir.path().join("tool");
        fs::write(&mutable, "mutable").unwrap();
        assert!(!roots.readable_program(&mutable, || false));
        assert!(roots.readable_program(&mutable, || true));
    }

    #[test]
    fn script_environment_follows_the_current_immutable_program() {
        use super::super::environment::Mentions;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let entry = root.join("package");
        let link = dir.path().join("program");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("first"), "FIRST").unwrap();
        fs::write(entry.join("second"), "SECOND").unwrap();
        protect(&entry, 0o555);
        let _writable = Writable(&entry);

        let roots = ImmutableRoots::new([root]);
        let mentions = Mentions::default();
        let names = BTreeSet::from(["FIRST".into(), "SECOND".into()]);
        let search = || {
            mentions.find_program(&link, &names, &roots, dir.path(), || {
                panic!("unexpected hash")
            })
        };
        symlink(entry.join("first"), &link).unwrap();
        assert_eq!(search().unwrap(), BTreeSet::from(["FIRST".into()]));
        fs::remove_file(&link).unwrap();
        symlink(entry.join("second"), &link).unwrap();
        assert_eq!(search().unwrap(), BTreeSet::from(["SECOND".into()]));
        fs::remove_file(&link).unwrap();
        fs::write(&link, "FIRST").unwrap();
        assert!(
            mentions
                .find_program(&link, &names, &roots, dir.path(), || None)
                .is_none()
        );
    }

    #[test]
    fn library_directories() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let root = dir.join("root");
        let entry = root.join("entry");
        for lib in ["closed", "open"] {
            fs::create_dir_all(entry.join(lib)).unwrap();
            fs::write(entry.join(lib).join("liba.a"), "").unwrap();
        }
        symlink("liba.a", entry.join("closed/libb.a")).unwrap();
        symlink(dir.join("libc.a"), entry.join("open/libc.a")).unwrap();
        protect(&entry, 0o555);
        let _writable = Writable(&entry);

        let roots = ImmutableRoots::new([root]);
        let closed = entry.join("closed");
        for _ in 0..2 {
            assert_eq!(roots.library_directory(&closed), Some(closed.clone()));
            assert_eq!(roots.library_directory(&entry.join("open")), None);
        }
    }
}
