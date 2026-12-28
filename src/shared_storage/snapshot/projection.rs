//! Persistent projections are disposable, independent trees. The store pin
//! excludes collection and a shared generation lock excludes cooperating
//! installers until the supervisor has waited for the last namespace user.
//! Neither prevents a host edit. Always verify the contents on acquisition.
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};

use super::{Capture, ContentHash, Installation, LookupKey, Manifest, Operation, restore};
use crate::shared_storage::{
    Record, check_directory, layout::SharedStorageLayout, locking, store, user_root,
};
use crate::util::flock;
use crate::{CargoResult, GlobalContext};

const DIRECTORY: &str = "views-v1";

pub(crate) fn projection_path(gctx: &GlobalContext, id: &str) -> PathBuf {
    user_root(gctx).join(DIRECTORY).join(id)
}

pub(crate) struct Projection {
    _store: store::EntryPin,
    _reader: locking::StorageLock,
    pub(crate) reused: bool,
    pub(crate) work: super::SnapshotWork,
    pub(crate) files: usize,
    pub(crate) bytes: u64,
}

fn verified(path: &Path, hash: ContentHash) -> Option<Manifest> {
    let manifest = Capture::read(Operation::Verify, path, BTreeSet::new()).ok()?;
    if manifest.id().ok()? == hash || manifest.directory_graph(None).ok()?.id().ok()? == hash {
        Some(manifest)
    } else {
        None
    }
}

fn size(m: &Manifest) -> u64 {
    m.files.values().map(|f| m.sizes[&f.hash]).sum()
}

/// A valid projection can outlive eviction of its original objects. Avoid
/// touching the provider on this path, even if the index no longer exists.
pub(crate) fn materialize_cached(
    gctx: &GlobalContext,
    id: &str,
    dest: &Path,
) -> CargoResult<Projection> {
    acquire(gctx, id, dest, None)
}

/// Source bytes were hashed while deriving the requested ID. Only a
/// miss needs to insert them into the store. Check the ID again after
/// insertion so a racing source edit cannot select a different view.
pub(crate) fn project(
    gctx: &GlobalContext,
    id: &str,
    dest: &Path,
    source: &Path,
    excluded: &[PathBuf],
) -> CargoResult<Projection> {
    acquire(gctx, id, dest, Some((source, excluded)))
}

fn acquire(
    gctx: &GlobalContext,
    id: &str,
    dest: &Path,
    source: Option<(&Path, &[PathBuf])>,
) -> CargoResult<Projection> {
    let hash = ContentHash::from_hex(id).context("invalid virtual snapshot ID")?;
    let parent = dest
        .parent()
        .context("missing virtual snapshot cache parent")?;
    ensure!(
        dest.as_os_str() == parent.join(id).as_os_str(),
        "invalid virtual snapshot cache path"
    );
    let store = gctx
        .shared_store()
        .context("virtual snapshot storage unavailable")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    check_directory(parent)?;
    if parent == store.layout.root.join(DIRECTORY) {
        ensure!(
            parent.symlink_metadata()?.mode() & 0o077 == 0,
            "non-private virtual snapshot directory"
        );
    }
    let lock = parent.join(format!(".{id}.lock"));
    let finish = |reader, manifest: Manifest, reused, mut work: super::SnapshotWork| {
        if reused {
            work.verified_files += manifest.files.len() as u64;
        } else if work.repaired == 0 {
            work.missing_projections += 1;
        }
        store.touch_index(LookupKey::from_hash(hash));
        Ok(Projection {
            _reader: reader,
            _store: store.pin.clone(),
            reused,
            work,
            files: manifest.files.len(),
            bytes: size(&manifest),
        })
    };
    let gate = parent.join(format!(".{id}.install"));
    {
        let _check = locking::lock(&gate, flock::lock_shared)?;
        let reader = locking::lock(&lock, flock::lock_shared)?;
        if let Some(manifest) = verified(dest, hash) {
            return finish(reader, manifest, true, Default::default());
        }
    }
    // Serialize only misses. Never queue a writer behind a build that
    // might itself be waiting for this process (nested Cargo).
    let _installer = locking::lock(&gate, flock::lock_exclusive)?;
    let reader = locking::lock(&lock, flock::lock_shared)?;
    if let Some(manifest) = verified(dest, hash) {
        let work = super::SnapshotWork {
            filled_by_peer: 1,
            ..Default::default()
        };
        return finish(reader, manifest, true, work);
    }
    drop(reader);
    let writer =
        locking::try_lock_exclusive(&lock)?.context("virtual snapshot changed while in use")?;
    let installation = match dest.symlink_metadata() {
        Ok(_) => Installation::Repair,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Installation::New,
        Err(error) => return Err(error.into()),
    };
    if let Some((source, excluded)) = source {
        ensure!(
            super::capture(gctx, source, excluded, false)? == id,
            "virtual snapshot source changed during capture"
        );
    }
    let (manifest, work) = restore(gctx, hash, dest, installation, None)?;
    // The installer gate spans the (potentially non-atomic) downgrade.
    flock::lock_shared(writer.file())?;
    finish(writer, manifest, false, work)
}

/// Called only under the exclusive store lock. Prefer keeping the ordinary
/// CAS objects over their projections. Leave unrecognized or damaged content
/// alone, including quarantined generations containing possible user edits.
pub(in crate::shared_storage) fn collect(
    layout: &SharedStorageLayout,
    live: &BTreeSet<Record>,
    mut remaining: Option<u64>,
    cutoff: Option<u128>,
    remove: &mut Vec<PathBuf>,
) -> CargoResult<()> {
    let checks = layout.root.join(super::CHECKS);
    if checks.try_exists()? {
        check_directory(&checks)?;
        for entry in fs::read_dir(checks)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // A receipt supervisor keeps the source projection pinned.
            // Exclusive collection therefore has no active profile waiters.
            if let Some(id) = name.strip_suffix(".lock")
                && ContentHash::from_hex(id).is_ok()
            {
                remove.push(entry.path());
                continue;
            }
            if ContentHash::from_hex(name).is_err() {
                continue;
            }
            let meta = entry.metadata()?;
            let created = meta
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            if cutoff.is_some_and(|t| created <= t)
                || remaining.is_some_and(|budget| budget < meta.len())
            {
                remove.push(entry.path());
            } else if let Some(budget) = remaining.as_mut() {
                *budget -= meta.len();
            }
        }
    }
    let root = layout.root.join(DIRECTORY);
    if !root.try_exists()? {
        return Ok(());
    }
    check_directory(&root)?;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // Installation holds the store pin. Under exclusive GC these
        // unpublished stages can only be leftovers of interrupted fills.
        // Never touch a repair quarantine or an arbitrary output parent.
        if let Some((id, suffix)) = name
            .strip_prefix(".snapshot-")
            .and_then(|s| s.split_once('-'))
            && ContentHash::from_hex(id).is_ok()
            && suffix.len() == 6
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            && entry.file_type()?.is_dir()
        {
            remove.push(entry.path());
            continue;
        }
        if let Some(stem) = name.strip_prefix('.')
            && let Some(id) = stem
                .strip_suffix(".lock")
                .or_else(|| stem.strip_suffix(".install"))
            && ContentHash::from_hex(id).is_ok()
            && entry.file_type()?.is_file()
        {
            remove.push(entry.path());
            continue;
        }
        let Ok(hash) = ContentHash::from_hex(name) else {
            continue;
        };
        let keep = live.contains(&Record::Manifest(hash));
        if keep && remaining.is_none() {
            continue;
        }
        if let Some(manifest) = verified(&entry.path(), hash) {
            if keep
                && let Some(budget) = remaining.as_mut()
                && let Some(rest) = budget.checked_sub(size(&manifest))
            {
                *budget = rest;
                continue;
            }
            remove.push(entry.path());
        }
    }
    Ok(())
}

pub(in crate::shared_storage) fn root(layout: &SharedStorageLayout) -> PathBuf {
    layout.root.join(DIRECTORY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_abandoned_fills_but_leave_quarantines_and_unknown_entries() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let layout = SharedStorageLayout::new(tmp.path());
        let checks = tmp.path().join(super::super::CHECKS);
        let views = root(&layout);
        let id = ContentHash::of_bytes(b"a").to_string();
        let record = checks.join(&id);
        let lock = record.with_extension("lock");
        let stage = views.join(format!(".snapshot-{id}-xQu3OP"));
        fs::create_dir(&checks)?;
        fs::write(&record, "receipt")?;
        fs::write(&lock, "")?;
        fs::write(checks.join("other.lock"), "")?;
        fs::create_dir_all(&stage)?;
        fs::create_dir(views.join(format!(".rejected-{id}-xQu3OP")))?;
        fs::create_dir(views.join(".snapshot-xQu3OP"))?;
        std::os::unix::fs::symlink(&checks, views.join(format!(".snapshot-{id}-zzzzzz")))?;
        let mut remove = Vec::new();
        collect(&layout, &BTreeSet::new(), Some(0), None, &mut remove)?;
        remove.sort();
        assert_eq!(remove, [record, lock, stage]);
        Ok(())
    }
}
