//! Optional local representation of large rlibs. A member name is opaque
//! data, never a filesystem path. The original ar headers, order and odd
//! padding are part of the output and covered by the original file hash.
//! Storage membership is separate from the compiler's logical output set.
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use anyhow::ensure;
use serde::{Deserialize, Serialize};

use super::keys::ContentHash;
use super::store::{Store, StoredFile};
use crate::CargoResult;

const MAGIC: &[u8; 8] = b"!<arch>\n";
const HEADER: usize = 60;
const CHUNK: usize = 8 << 20;
const MAX_MEMBERS: usize = 1024;
const MAX_SIZE: u64 = 2 << 30;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Archive {
    members: Vec<Member>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    header: String,
    chunks: Vec<ContentHash>,
}

/// Unpadded member size, shared with the compiler output inspector.
pub(super) fn member_size(header: &[u8]) -> Option<usize> {
    if header.len() != HEADER || !header.ends_with(b"\x60\n") {
        return None;
    }
    let size = std::str::from_utf8(&header[48..58])
        .ok()?
        .trim_end_matches(' ');
    if !size.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    size.parse().ok()
}

/// Keep the padding byte verbatim as part of the stored payload.
fn payload(header: &[u8]) -> Option<usize> {
    let size = member_size(header)?;
    size.checked_add(size % 2)
}

impl Archive {
    pub(super) fn objects(&self) -> impl Iterator<Item = ContentHash> + '_ {
        self.members.iter().flat_map(|m| m.chunks.iter().copied())
    }

    /// Check the entire framing before inserting anything. Thin archives,
    /// non-ASCII headers and shapes outside the bounds use whole files.
    fn plan(file: &mut std::fs::File, len: u64) -> std::io::Result<Option<Self>> {
        let mut signature = [0; MAGIC.len()];
        file.read_exact(&mut signature)?;
        if &signature != MAGIC {
            return Ok(None);
        }
        let mut members = Vec::new();
        let mut pos = MAGIC.len() as u64;
        while pos < len {
            if members.len() == MAX_MEMBERS || len - pos < HEADER as u64 {
                return Ok(None);
            }
            let mut bytes = [0; HEADER];
            file.read_exact(&mut bytes)?;
            let Some(size) = payload(&bytes) else {
                return Ok(None);
            };
            pos += HEADER as u64 + size as u64;
            if !bytes.is_ascii() || pos > len {
                return Ok(None);
            }
            file.seek(SeekFrom::Start(pos))?;
            members.push(Member {
                header: String::from_utf8(bytes.to_vec()).unwrap(),
                chunks: Vec::new(),
            });
        }
        Ok((members.len() > 1).then_some(Self { members }))
    }

    pub(super) fn capture(
        store: &Store,
        path: &Path,
        hash: ContentHash,
    ) -> CargoResult<Option<(StoredFile, Self)>> {
        let mut source = super::open_regular(path)?;
        let meta = source.metadata()?;
        if !(CHUNK as u64..=MAX_SIZE).contains(&meta.len())
            || store.layout.object_path(hash).try_exists()?
        {
            return Ok(None);
        }
        let Some(mut archive) = Self::plan(&mut source, meta.len())? else {
            return Ok(None);
        };
        source.rewind()?;
        let mut buffer = vec![0; CHUNK];
        let mut whole = blake3::Hasher::new();
        source.read_exact(&mut buffer[..MAGIC.len()])?;
        ensure!(&buffer[..MAGIC.len()] == MAGIC, "archive signature changed");
        whole.update(MAGIC);
        for member in &mut archive.members {
            source.read_exact(&mut buffer[..HEADER])?;
            ensure!(
                &buffer[..HEADER] == member.header.as_bytes(),
                "archive header changed"
            );
            whole.update(&buffer[..HEADER]);
            let size = payload(&buffer[..HEADER]).unwrap();
            for start in (0..size).step_by(CHUNK) {
                let bytes = &mut buffer[..CHUNK.min(size - start)];
                source.read_exact(bytes)?;
                whole.update(bytes);
                let digest = ContentHash::of_bytes(bytes);
                store.store_buffer(digest, bytes)?;
                member.chunks.push(digest);
            }
        }
        ensure!(
            ContentHash::from_blake3(whole.finalize()) == hash
                && source.read(&mut buffer[..1])? == 0,
            "archive changed during capture"
        );
        tracing::debug!(
            bytes = meta.len(),
            members = archive.members.len(),
            chunks = archive.objects().count(),
            "captured local library archive"
        );
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(meta.permissions().mode() & 0o777)
        };
        #[cfg(not(unix))]
        let mode = None;
        Ok(Some((StoredFile { hash, mode }, archive)))
    }

    /// Only publish the private output after checking each referenced
    /// chunk and the complete file against the compiler's output digest.
    pub(super) fn restore(&self, store: &Store, file: &StoredFile, dst: &Path) -> CargoResult<u64> {
        ensure!(
            (2..=MAX_MEMBERS).contains(&self.members.len()),
            "invalid archive member count"
        );
        store.materialize_with(file, dst, |out| {
            let mut whole = blake3::Hasher::new();
            out.write_all(MAGIC)?;
            whole.update(MAGIC);
            for member in &self.members {
                let header = member.header.as_bytes();
                let size =
                    payload(header).ok_or_else(|| anyhow::anyhow!("invalid archive header"))?;
                ensure!(
                    header.is_ascii()
                        && whole.count() + HEADER as u64 + size as u64 <= MAX_SIZE
                        && member.chunks.len() == size.div_ceil(CHUNK),
                    "invalid archive member"
                );
                out.write_all(header)?;
                whole.update(header);
                for (i, &digest) in member.chunks.iter().enumerate() {
                    let len = CHUNK.min(size - i * CHUNK);
                    let bytes = store
                        .read_object(digest, len as u64)
                        .filter(|data| data.len() == len)
                        .ok_or_else(|| anyhow::anyhow!("invalid archive payload"))?;
                    out.write_all(&bytes)?;
                    whole.update(&bytes);
                }
            }
            Ok(whole)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(size: usize) -> String {
        format!("{:<48}{size:<10}\x60\n", "../never-a-path")
    }

    #[test]
    fn reject_unsupported_archives_before_insertion() -> crate::CargoResult<()> {
        let mut input = tempfile::tempfile()?;
        for data in [
            b"!<thin>\n".to_vec(),
            [MAGIC.as_slice(), header(9).as_bytes(), b"truncated"].concat(),
            [MAGIC.as_slice(), header(0).as_bytes(), b"partial"].concat(),
            [
                MAGIC.as_slice(),
                header(0).repeat(MAX_MEMBERS + 1).as_bytes(),
            ]
            .concat(),
        ] {
            input.set_len(0)?;
            input.rewind()?;
            input.write_all(&data)?;
            input.rewind()?;
            assert!(Archive::plan(&mut input, data.len() as u64)?.is_none());
        }
        assert!(payload(header(1).replace('1', "+").as_bytes()).is_none());
        Ok(())
    }

    #[test]
    fn reconstruction_checks_exact_headers_order_padding_and_length() -> crate::CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("objects"))?;
        let src = dir.path().join("input");
        let dst = dir.path().join("output");
        let mut data = MAGIC.to_vec();
        data.extend(header(3).as_bytes());
        data.extend(b"odd!");
        data.extend(header(CHUNK + 2).as_bytes());
        data.resize(data.len() + CHUNK + 2, 37);
        std::fs::write(&src, &data)?;
        let hash = ContentHash::of_bytes(&data);
        let (file, mut archive) = Archive::capture(&store, &src, hash)?.unwrap();
        let encoded = serde_json::to_vec(&archive)?;
        let reject = |archive: &Archive| {
            assert!(archive.restore(&store, &file, &dst).is_err());
            assert!(!dst.exists());
        };
        archive.members.swap(0, 1);
        reject(&archive);
        archive.members.swap(0, 1);
        let changed = ContentHash::of_bytes(b"odd?");
        store.store_buffer(changed, b"odd?")?;
        archive.members[0].chunks[0] = changed;
        reject(&archive);
        archive = serde_json::from_slice(&encoded)?;
        archive.members[0].header.replace_range(0..1, "x");
        reject(&archive);
        archive = serde_json::from_slice(&encoded)?;
        archive.members[1].chunks.pop();
        reject(&archive);
        archive = serde_json::from_slice(&encoded)?;
        assert_eq!(archive.restore(&store, &file, &dst)?, data.len() as u64);
        assert_eq!(super::super::store::file_hash(&dst)?, hash);
        assert!(archive.restore(&store, &file, &dst).is_err());
        assert_eq!(super::super::store::file_hash(&dst)?, hash);
        Ok(())
    }
}
