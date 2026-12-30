//! The reference tier keeps independent copies, so removing or changing
//! one local store cannot alter another client's data.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::ensure;
use cargo_util::paths;
use tempfile::TempDir;

use super::super::{locking, read_limited};
use super::{
    Blob, ContentHash, Fetch, LookupKey, Payload, Publication, Root, SharedStorageLayout, Tier,
};
use crate::CargoResult;

/// The start of the name of each staging directory. The seconds since the epoch
/// follow, so that the age of many directories is known without a request for
/// each. No partition of an index has such a name.
const WRITER: &str = "writer-";

/// A writer that takes longer than this fails to install its next index. The
/// upload then stays pending for a later build.
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

#[derive(Clone)]
pub(super) struct Directory {
    layout: SharedStorageLayout,
    /// Each index moves from here to its place. A user can replace or empty the
    /// directory after the upload of a file. This path then no longer exists,
    /// so the index that refers to the file cannot be installed.
    ///
    /// Forks share it, because they also share the record of uploaded files.
    staging: Arc<OnceLock<TempDir>>,
}

impl Directory {
    pub(super) fn new(path: &Path) -> Self {
        Self {
            layout: SharedStorageLayout::new(path),
            staging: Arc::default(),
        }
    }

    /// Call this before the first upload. The directory is never created again.
    fn staging(&self) -> CargoResult<&Path> {
        if self.staging.get().is_none() {
            paths::create_dir_all(&self.layout.index)?;
            let now = SystemTime::now();
            let dir = tempfile::Builder::new()
                .prefix(&format!("{WRITER}{}-", seconds(now)))
                .tempdir_in(&self.layout.index)?;
            if self.staging.set(dir).is_ok() {
                self.remove_abandoned(now - ABANDONED);
            }
        }
        Ok(self.staging.get().unwrap().path())
    }

    /// Remove the staging directories of processes that ended before they could
    /// do so. Other writers can do the same at this time.
    fn remove_abandoned(&self, before: SystemTime) {
        let created = |name: &OsStr| -> Option<u64> {
            let (created, _) = name.to_str()?.strip_prefix(WRITER)?.split_once('-')?;
            created.parse().ok()
        };
        let Ok(entries) = fs::read_dir(&self.layout.index) else {
            return;
        };
        for entry in entries.flatten() {
            if created(&entry.file_name()).is_some_and(|created| created < seconds(before))
                && let Err(error) = fs::remove_dir_all(entry.path())
            {
                tracing::debug!(%error, "could not remove a staging directory");
            }
        }
    }
}

fn copy(blob: Blob, path: &Path, dest: &mut File) -> CargoResult<Fetch> {
    let mut src = super::regular_file(path, blob.limit())?.take(blob.limit() + 1);
    let copied = io::copy(&mut src, dest)?;
    ensure!(copied <= blob.limit(), "oversized storage object");
    Ok(Fetch::Present)
}

impl Tier for Directory {
    fn fork(&self) -> Option<super::OpenTier> {
        let directory = self.clone();
        Some(Box::new(move || Box::new(directory)))
    }

    fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
        // Replacing a directory at the same path starts a new trust domain.
        let path = self.layout.root.join(".repository");
        if !path.try_exists()? {
            paths::create_dir_all(&self.layout.root)?;
            let mut tmp = tempfile::NamedTempFile::new_in(&self.layout.root)?;
            tmp.write_all(&rand::random::<[u8; 32]>())?;
            match tmp.persist_noclobber(&path) {
                Ok(_) => {}
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let id = read_limited(&path, 32)?;
        ensure!(id.len() == 32, "invalid storage repository identity");
        Ok(Some(ContentHash::of_bytes(&id)))
    }

    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
        let path = blob.path(&self.layout);
        match path.symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Fetch::Missing),
            _ => copy(blob, &path, into),
        }
    }

    #[cfg(target_os = "linux")]
    fn get_bytes(
        &mut self,
        blob: Blob,
        limit: u64,
        _staging: &Path,
    ) -> CargoResult<Option<Vec<u8>>> {
        match read_limited(&blob.path(&self.layout), limit.min(blob.limit())) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            result => Ok(Some(result?)),
        }
    }

    #[cfg(target_os = "linux")]
    fn get_ranges(
        &mut self,
        blob: Blob,
        size: u64,
        ranges: &[std::ops::Range<usize>],
        _staging: &Path,
    ) -> CargoResult<Option<super::packs::Ranges>> {
        let path = blob.path(&self.layout);
        let file = match super::regular_file(&path, size) {
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            other => other?,
        };
        let received = ranges.iter().map(|range| range.len() as u64).sum();
        super::packs::read_ranges(&file, size, ranges, received).map(Some)
    }

    fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()> {
        self.staging()?;
        super::install(blob, &blob.path(&self.layout), |dest| match source {
            Payload::Path(path) => copy(blob, path, dest),
            #[cfg(unix)]
            Payload::Stream(..) => anyhow::bail!("directory uploads require a verified source"),
            #[cfg(target_os = "linux")]
            Payload::Bytes(bytes) => {
                dest.write_all(bytes)?;
                Ok(Fetch::Present)
            }
        })?;
        Ok(())
    }

    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
        let path = self.layout.index_entry(key);
        if !path.try_exists()? {
            return Ok(None);
        }
        let bytes = read_limited(&path, super::MAX_INDEX)?;
        let token = blake3::hash(&bytes).to_hex().to_string();
        Ok(Some(Root { bytes, token }))
    }

    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication> {
        let lock = self.layout.index_lock(key);
        paths::create_dir_all(lock.parent().unwrap())?;
        super::super::check_partition(&lock)?;
        let Some(_lock) = locking::try_lock_exclusive(&lock)? else {
            return Ok(Publication::Conflict);
        };
        let current = self.read(key)?;
        if current.as_ref().map(|root| root.token.as_str()) != expected {
            return Ok(Publication::Conflict);
        }
        let path = self.layout.index_entry(key);
        paths::create_dir_all(path.parent().unwrap())?;
        super::super::check_partition(&path)?;
        let mut file = tempfile::NamedTempFile::new_in(self.staging()?)?;
        file.write_all(bytes)?;
        file.persist(path)?;
        Ok(Publication::Committed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::candidate;
    use super::super::{Store, fetch, publish};
    use super::*;

    /// What a user does to the directory while a build publishes a result.
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Replace,
        /// `rm -r *`, which leaves hidden files.
        Empty,
    }

    impl Change {
        fn apply(self, root: &Path) -> CargoResult<()> {
            match self {
                Self::Replace => fs::rename(root, root.with_extension("old"))?,
                Self::Empty => {
                    for entry in fs::read_dir(root)? {
                        let entry = entry?;
                        if !entry.file_name().as_encoded_bytes().starts_with(b".") {
                            fs::remove_dir_all(entry.path())?;
                        }
                    }
                }
            }
            // Another build uses the directory before the publication continues.
            let other = Directory::new(root);
            other.staging()?;
            Ok(())
        }
    }

    struct Changing {
        dir: Directory,
        change: Change,
        /// The number of operations before the change.
        remaining: Option<usize>,
    }

    impl Changing {
        fn next(&mut self) -> CargoResult<&mut Directory> {
            self.remaining = match self.remaining {
                Some(0) => {
                    self.change.apply(&self.dir.layout.root)?;
                    None
                }
                remaining => remaining.map(|n| n - 1),
            };
            Ok(&mut self.dir)
        }
    }

    impl Tier for Changing {
        fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
            self.dir.repository()
        }
        fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
            self.next()?.get(blob, into)
        }
        fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()> {
            self.next()?.put(blob, source)
        }
        fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
            self.next()?.read(key)
        }
        fn replace(
            &mut self,
            key: LookupKey,
            expected: Option<&str>,
            bytes: &[u8],
        ) -> CargoResult<Publication> {
            self.next()?.replace(key, expected, bytes)
        }
    }

    /// Change the directory before each operation of a publication in turn.
    #[test]
    fn an_index_stays_with_its_files() -> CargoResult<()> {
        for change in [Change::Replace, Change::Empty] {
            let mut operations = 0;
            loop {
                let tmp = tempfile::tempdir()?;
                let store = Store::open(&tmp.path().join("home"))?;
                let root = tmp.path().join("shared");
                let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
                let item = candidate(&store, b"contents");
                Directory::new(&root).repository()?;
                let mut tier = Changing {
                    dir: Directory::new(&root),
                    change,
                    remaining: Some(operations),
                };
                let result = publish(&mut tier, &store.layout, key, item.clone());
                if tier.remaining.is_some() {
                    // The publication finished before the change.
                    result?;
                    break;
                }
                let consumer = Store::open(&tmp.path().join("consumer"))?;
                let found = fetch(&mut Directory::new(&root), &consumer, key, |_, _| true)?;
                assert_eq!(found.incomplete, 0, "{change:?} before {operations}");
                assert_eq!(found.index.candidates.len(), usize::from(result.is_ok()));
                // The next build can publish the result.
                publish(&mut Directory::new(&root), &store.layout, key, item)?;
                let found = fetch(&mut Directory::new(&root), &consumer, key, |_, _| true)?;
                assert_eq!((found.index.candidates.len(), found.incomplete), (1, 0));
                operations += 1;
            }
            assert_eq!(operations, 5, "two reads, two files and one update");
        }
        Ok(())
    }

    #[test]
    fn staging_directories_do_not_accumulate() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("home"))?;
        let mut tier = Directory::new(&tmp.path().join("shared"));
        let index = tier.layout.index.clone();
        let now = seconds(SystemTime::now());
        let abandoned = index.join(format!("{WRITER}{}-abcdef", now - 2 * 24 * 60 * 60));
        let recent = index.join(format!("{WRITER}{now}-abcdef"));
        let partition = index.join("ab");
        for dir in [&abandoned, &recent, &partition] {
            fs::create_dir_all(dir)?;
        }
        fs::write(abandoned.join("index"), "")?;
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&store, b"contents");
        publish(&mut tier, &store.layout, key, item)?;
        assert!(!abandoned.exists());
        assert!(recent.exists() && partition.exists());

        // A writer removes its own directory at the end.
        fs::remove_dir(recent)?;
        drop(tier);
        for entry in fs::read_dir(index)? {
            assert_eq!(entry?.file_name().len(), 2);
        }
        Ok(())
    }
}
