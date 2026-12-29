//! Best-effort local memo. Only a private storage directory may supply
//! evidence, and a checksum binds that evidence to the observed inputs.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::Duration;

use super::{ContentHash, KeyHasher};
use crate::shared_storage::locking::{self, StorageLock};

const TOOLCHAIN_RECORD_DOMAIN: &str = "toolchain-record-v1";
const TEXT_RECORD_DOMAIN: &str = "rustc-probe-record-v1";

pub(super) struct Memo {
    record: PathBuf,
    evidence: ContentHash,
}

fn private(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.uid() == uid && meta.mode() & 0o077 == 0
}

impl Memo {
    pub(super) fn open(dir: PathBuf, name: &str, evidence: ContentHash) -> Option<Self> {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        let meta = dir.symlink_metadata().ok()?;
        if !meta.is_dir() || !private(&meta) {
            return None;
        }
        Some(Self {
            record: dir.join(name),
            evidence,
        })
    }

    fn checksum(&self, domain: &str, digest: ContentHash) -> ContentHash {
        let mut hash = KeyHasher::new(domain);
        hash.hash_field("identity", b"", self.evidence);
        hash.hash_field("digest", b"", digest);
        hash.finish_hash()
    }

    fn file(&self) -> Option<(fs::File, u64)> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.record)
            .ok()?;
        let meta = file.metadata().ok()?;
        (meta.is_file() && private(&meta)).then_some((file, meta.len()))
    }

    pub(super) fn read_text(&self, limit: usize) -> Option<String> {
        let mut bytes = Vec::new();
        self.file()?
            .0
            .take(limit as u64 + 65)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > limit + 64 {
            return None;
        }
        let (checksum, body) = bytes.split_at_checked(64)?;
        if self
            .checksum(TEXT_RECORD_DOMAIN, ContentHash::of_bytes(body))
            .to_hex()
            .as_str()
            .as_bytes()
            != checksum
        {
            return None;
        }
        std::str::from_utf8(body).ok().map(str::to_owned)
    }

    pub(super) fn write_text(&self, body: &str) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.record.parent().unwrap())?;
        let digest = ContentHash::of_bytes(body.as_bytes());
        tmp.write_all(
            self.checksum(TEXT_RECORD_DOMAIN, digest)
                .to_hex()
                .as_str()
                .as_bytes(),
        )?;
        tmp.write_all(body.as_bytes())?;
        tmp.persist(&self.record)?;
        Ok(())
    }

    pub(super) fn read(&self) -> Option<ContentHash> {
        let (mut file, len) = self.file()?;
        let mut bytes = [0; 128];
        if len != bytes.len() as u64 {
            return None;
        }
        file.read_exact(&mut bytes).ok()?;
        let digest = ContentHash::from_hex(std::str::from_utf8(&bytes[..64]).ok()?).ok()?;
        (self
            .checksum(TOOLCHAIN_RECORD_DOMAIN, digest)
            .to_hex()
            .as_str()
            .as_bytes()
            == &bytes[64..])
            .then_some(digest)
    }

    /// For expensive misses only. Hold the returned lock through publication.
    /// The lock is on the old record (or an empty placeholder). Publishing by
    /// rename makes a complete new record immediately available to readers.
    /// Neither the lock nor an empty record supplies evidence.
    pub(super) fn read_or_reserve(
        &self,
        max_wait: Duration,
    ) -> (Option<ContentHash>, Option<StorageLock>) {
        let start = std::time::Instant::now();
        let mut delay = Duration::from_millis(1);
        loop {
            if let Some(hit) = self.read() {
                return (Some(hit), None);
            }
            match locking::try_lock_exclusive(&self.record) {
                // Another writer could have published since the first read.
                Ok(Some(lock)) => return (self.read(), Some(lock)),
                Err(_) => return (None, None),
                Ok(None) => {}
            }
            let remaining = max_wait.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return (None, None);
            }
            std::thread::sleep(delay.min(remaining));
            delay = (delay * 2).min(Duration::from_millis(16));
        }
    }

    pub(super) fn write(&self, digest: ContentHash) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.record.parent().unwrap())?;
        tmp.write_all(digest.to_hex().as_str().as_bytes())?;
        tmp.write_all(
            self.checksum(TOOLCHAIN_RECORD_DOMAIN, digest)
                .to_hex()
                .as_str()
                .as_bytes(),
        )?;
        tmp.persist(&self.record)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_replaces_the_locked_record_without_relaxing_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let open = |input| Memo::open(tmp.path().join("records"), "slot", input).unwrap();
        let input = ContentHash::of_bytes(b"input");
        let digest = ContentHash::of_bytes(b"digest");
        let writer = open(input);
        let reader = open(input);
        let (hit, lock) = writer.read_or_reserve(Duration::ZERO);
        assert_eq!(hit, None);
        let lock = lock.unwrap();
        assert!(matches!(
            reader.read_or_reserve(Duration::ZERO),
            (None, None)
        ));
        writer.write(digest).unwrap();
        let (hit, second) = reader.read_or_reserve(Duration::ZERO);
        assert_eq!(hit, Some(digest));
        assert!(second.is_none());
        let changed = open(ContentHash::of_bytes(b"other input"));
        let (hit, replacement) = changed.read_or_reserve(Duration::ZERO);
        assert_eq!(hit, None);
        assert!(replacement.is_some());
        drop(lock);
        assert_eq!(reader.read(), Some(digest));
    }

    #[test]
    fn abandoned_reservation_allows_a_new_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let input = ContentHash::of_bytes(b"input");
        let memo = Memo::open(tmp.path().join("records"), "slot", input).unwrap();
        let (hit, lock) = memo.read_or_reserve(Duration::ZERO);
        assert_eq!(hit, None);
        drop(lock.unwrap());
        let (hit, lock) = memo.read_or_reserve(Duration::ZERO);
        assert_eq!(hit, None);
        assert!(lock.is_some());
    }
}
