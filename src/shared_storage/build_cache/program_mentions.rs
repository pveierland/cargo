//! Local memo for environment name searches in large immutable script tools.
//! Store only presence bits. Values are still compared on every invocation.

use std::ffi::OsString;
use std::fs::File;
use std::io::Seek;
use std::path::Path;
use std::time::Duration;

use super::environment::{Mention, find_mentions};
use super::file_identity::{identity, local_identity};
use super::immutable::ImmutableRoots;
use super::memo::Memo;
use super::{ContentHash, KeyHasher};

const IMMUTABLE_PROGRAM_MENTIONS_DOMAIN: &str = "immutable-program-mentions-v1";
const DIRECTORY: &str = ".program-mentions";
const MAX_NAMES: usize = 256;
const MIN_BYTES: u64 = 1 << 20;

fn evidence(
    target: &Path,
    file: &File,
    names: &[OsString],
    immutable: &ImmutableRoots,
) -> Option<ContentHash> {
    let meta = file.metadata().ok()?;
    if names.len() > MAX_NAMES || meta.len() < MIN_BYTES || !meta.permissions().readonly() {
        return None;
    }
    let id = local_identity(target, file)?;
    if identity(target)? != id || immutable.resolve(target)? != target {
        return None;
    }
    // A stable logical spelling alone cannot identify a toolchain mount.
    let host = immutable.recorded(target)?;
    let mut hash = KeyHasher::new(IMMUTABLE_PROGRAM_MENTIONS_DOMAIN);
    hash.hash_field("file", b"", id);
    hash.field("host", host.as_os_str().as_encoded_bytes());
    for name in names {
        hash.field("name", name.as_encoded_bytes());
    }
    Some(hash.finish_hash())
}

fn decode(body: &str, count: usize) -> Option<Vec<Mention>> {
    if body.len() != count {
        return None;
    }
    body.bytes()
        .map(|byte| match byte {
            b'1' => Some(Mention::Present),
            b'0' => Some(Mention::Absent),
            _ => None,
        })
        .collect()
}

pub(super) fn scan(
    target: &Path,
    mut file: File,
    names: &[OsString],
    immutable: &ImmutableRoots,
    storage: &Path,
) -> Option<Vec<Mention>> {
    let Some(key) = evidence(target, &file, names, immutable) else {
        return find_mentions(file, names);
    };
    // 256 slots. Both the checksum and the second observation bind the
    // complete key, including the exact order of the names in this scan.
    let slot = key.to_hex();
    let Some(memo) = Memo::open(storage.join(DIRECTORY), &slot.as_str()[..2], key) else {
        return find_mentions(file, names);
    };
    // Simultaneous builds often scan the same compiler and linker. Hold
    // the reservation through publication, but scan independently on a
    // timeout or lock error. Bound the wait even if another tool in the
    // same slot is slow or the process holding the lock is suspended.
    let (hit, _reservation) = memo.read_or_reserve(Duration::from_millis(250), |memo| {
        decode(&memo.read_text(names.len())?, names.len())
    });
    let cached = hit.is_some();
    let found = match hit {
        Some(found) => found,
        None => {
            let found = find_mentions(&mut file, names)?;
            if file.stream_position().ok()? != file.metadata().ok()?.len() {
                return None;
            }
            found
        }
    };
    if evidence(target, &file, names, immutable)? != key {
        return None;
    }
    if !cached {
        let body: String = found
            .iter()
            .map(|m| match m {
                Mention::Present => '1',
                Mention::Absent => '0',
            })
            .collect();
        let _ = memo.write_text(&body);
    }
    tracing::trace!(
        cached,
        names = names.len(),
        ?target,
        "immutable program mentions"
    );
    Some(found)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn only_exact_presence_vectors_are_decoded() {
        assert!(decode("10", 3).is_none());
        assert!(decode("1?", 2).is_none());
        assert!(decode("100", 2).is_none());
        assert!(matches!(
            decode("10", 2).unwrap().as_slice(),
            [Mention::Present, Mention::Absent]
        ));
    }

    #[test]
    fn a_reserved_slot_cannot_supply_another_tools_mentions() {
        let dir = tempfile::tempdir().unwrap();
        let open = |input| {
            Memo::open(
                dir.path().join(DIRECTORY),
                "ab",
                ContentHash::of_bytes(input),
            )
            .unwrap()
        };
        let lookup = |memo: &Memo| {
            memo.read_or_reserve(Duration::ZERO, |memo| decode(&memo.read_text(2)?, 2))
        };
        let writer = open(b"tool");
        let reader = open(b"tool");
        let other = open(b"other");
        let (_, lock) = lookup(&writer);
        let lock = lock.unwrap();
        assert!(matches!(lookup(&reader), (None, None)));
        assert!(matches!(lookup(&other), (None, None)));
        writer.write_text("10").unwrap();
        let (hit, reservation) = lookup(&reader);
        assert!(reservation.is_none());
        assert!(matches!(
            hit.unwrap().as_slice(),
            [Mention::Present, Mention::Absent]
        ));
        let (hit, replacement) = lookup(&other);
        assert!(hit.is_none());
        let replacement = replacement.unwrap();
        other.write_text("01").unwrap();
        drop((lock, replacement));
        assert!(matches!(lookup(&reader), (None, Some(_))));
        assert!(matches!(
            lookup(&other).0.unwrap().as_slice(),
            [Mention::Absent, Mention::Present]
        ));
    }

    #[test]
    fn immutable_scans_bind_the_file_and_ordered_names() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path();
        let tools = storage.join("tools");
        fs::create_dir(&tools).unwrap();
        let roots = ImmutableRoots::new([tools.clone()]);
        let target = tools.join("tool");
        let write = |path: &Path, bytes: &[u8]| {
            fs::write(path, bytes).unwrap();
            let file = File::options().write(true).open(path).unwrap();
            file.set_len(MIN_BYTES).unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o444))
                .unwrap();
        };
        write(&target, b"PREFIX_NAME");
        let target = target.canonicalize().unwrap();
        let names = [OsString::from("PREFIX"), OsString::from("OTHER")];
        let full_scan = |names: &[OsString], roots: &ImmutableRoots| {
            let file = File::open(&target).unwrap();
            // The duplicate descriptor shares the offset. A memo hit must
            // preserve it, and a fallback must read the complete tool.
            let mut offset = file.try_clone().unwrap();
            let result = scan(&target, file, names, roots, storage).unwrap();
            (result, offset.stream_position().unwrap())
        };
        let lookup = || full_scan(&names, &roots);
        // Unsupported filesystems and changes in the current tick rescan.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let file = File::open(&target).unwrap();
        let key = evidence(&target, &file, &names, &roots);
        let (first, bytes) = lookup();
        assert_eq!(bytes, MIN_BYTES);
        assert!(matches!(
            first.as_slice(),
            [Mention::Present, Mention::Absent]
        ));
        let Some(key) = key else {
            return;
        };
        let (second, bytes) = lookup();
        assert_eq!(bytes, 0);
        assert!(matches!(
            second.as_slice(),
            [Mention::Present, Mention::Absent]
        ));
        assert_eq!(full_scan(&names, &ImmutableRoots::default()).1, MIN_BYTES);
        let slot = storage.join(DIRECTORY).join(&key.to_hex().as_str()[..2]);
        fs::write(&slot, "0".repeat(66)).unwrap();
        let (repaired, bytes) = lookup();
        assert_eq!(bytes, MIN_BYTES);
        assert!(matches!(repaired[0], Mention::Present));
        assert_eq!(lookup().1, 0);

        let reversed = [names[1].clone(), names[0].clone()];
        let (result, bytes) = full_scan(&reversed, &roots);
        assert_eq!(bytes, MIN_BYTES);
        assert!(matches!(
            result.as_slice(),
            [Mention::Absent, Mention::Present]
        ));
        let replacement = tools.join("replacement");
        write(&replacement, b"OTHER_VALUE");
        fs::rename(replacement, &target).unwrap();
        assert!(evidence(&target, &file, &names, &roots).is_none());
        let (changed, bytes) = lookup();
        assert_eq!(bytes, MIN_BYTES);
        assert!(matches!(
            changed.as_slice(),
            [Mention::Absent, Mention::Present]
        ));
    }
}
