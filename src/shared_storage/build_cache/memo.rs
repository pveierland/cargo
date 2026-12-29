//! Best-effort local memo. Only a private storage directory may supply
//! evidence, and a checksum binds that evidence to the observed inputs.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

use super::{ContentHash, KeyHasher};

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
