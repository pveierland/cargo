//! Private evidence of a previously published local compilation. A provider
//! can supply the same manifest but cannot supply this record. The caller
//! must still compare the installed outputs with the original receipt.

use std::path::Path;

use super::memo::ArtifactMemo;
use super::{ContentHash, KeyHasher};

const DIRECTORY: &str = ".check-build-v1";

fn evidence(entry: ContentHash) -> ContentHash {
    let mut key = KeyHasher::new("cargo-local-check-build-receipt-v1");
    key.hash_field("manifest", b"", entry);
    key.finish_hash()
}

fn slot(root: &Path, entry: ContentHash) -> Option<ArtifactMemo> {
    ArtifactMemo::open(root.join(DIRECTORY), evidence(entry))
}

pub(super) fn record(root: &Path, entry: ContentHash, receipt: blake3::Hash) {
    // Read before inserting to retain a colliding record in the same slot.
    // Concurrent replacements can lose a hit. Each of the two records is
    // independently checked against the full domain-separated manifest key.
    let digest = ContentHash::from(receipt);
    if let Some(mut slot) = slot(root, entry)
        && slot.read() != Some(digest)
    {
        let _ = slot.write(digest);
    }
}

pub(super) fn read(root: &Path, entry: ContentHash) -> Option<blake3::Hash> {
    if !root.join(DIRECTORY).is_dir() {
        return None;
    }
    slot(root, entry)?.read().map(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    fn colliding_entries() -> [ContentHash; 3] {
        // The slots use the first three hex digits of the derived key.
        let mut slots = BTreeMap::new();
        for id in 0..=8192u32 {
            let entry = ContentHash::of_bytes(&id.to_le_bytes());
            let prefix = evidence(entry).to_hex().as_str()[..3].to_owned();
            let entries = slots.entry(prefix).or_insert_with(Vec::new);
            entries.push(entry);
            if let &[a, b, c] = entries.as_slice() {
                return [a, b, c];
            }
        }
        unreachable!("more than two entries per slot")
    }

    #[test]
    fn collision_preserves_two_independently_checked_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let [a, b, c] = colliding_entries();
        let first = blake3::hash(b"first");
        let second = blake3::hash(b"second");
        let third = blake3::hash(b"third");
        record(root, a, first);
        assert_eq!(read(root, b), None);
        record(root, b, second);
        record(root, a, first);
        assert_eq!(read(root, a), Some(first));
        assert_eq!(read(root, b), Some(second));
        assert_eq!(read(root, c), None);

        record(root, c, third);
        assert_eq!(read(root, a), None);
        assert_eq!(read(root, b), Some(second));
        assert_eq!(read(root, c), Some(third));

        let file = root
            .join(DIRECTORY)
            .join(&evidence(c).to_hex().as_str()[..3]);
        let mut bytes = fs::read(&file).unwrap();
        assert_eq!(bytes.len(), 256);
        bytes[..64].copy_from_slice(first.to_hex().as_bytes());
        fs::write(file, bytes).unwrap();
        assert_eq!(read(root, a), None);
        assert_eq!(read(root, c), None);
        assert_eq!(read(root, b), Some(second));
    }

    #[test]
    fn overlapping_writes_cannot_transfer_a_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let [a, b, c] = colliding_entries();
        let first = blake3::hash(b"first");
        let third = blake3::hash(b"third");
        record(root, a, first);
        // Interleave a second publisher between the read and atomic rename.
        let mut pending = slot(root, c).unwrap();
        assert_eq!(pending.read(), None);
        record(root, b, blake3::hash(b"second"));
        pending.write(third.into()).unwrap();
        assert_eq!(read(root, a), Some(first));
        assert_eq!(read(root, b), None);
        assert_eq!(read(root, c), Some(third));
    }
}
