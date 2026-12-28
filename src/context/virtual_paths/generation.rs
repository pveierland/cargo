//! The generation lives on a fresh, size-limited tmpfs. Cargo populates it
//! before Bubblewrap makes both aliases read-only. Nothing in a retained
//! projection, layout JSON or reporting counter can provide these facts.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{LibraryInputs, Role, VirtualPaths};
use crate::shared_storage::store::mount_id;
use crate::workspace::Workspace;

const EVIDENCE: &str = "library-evidence-v1";
const LIMIT: usize = 1024 * 1024;

pub(super) fn private_volume(root: &Path, sealed: bool) -> bool {
    let Ok(dir) = File::open(root) else {
        return false;
    };
    let mut info = std::mem::MaybeUninit::uninit();
    let mut mount = std::mem::MaybeUninit::uninit();
    // SAFETY: the directory descriptor stays open and both structures are
    // read only after a successful syscall.
    unsafe {
        libc::fstatfs(dir.as_raw_fd(), info.as_mut_ptr()) == 0
            && libc::fstatvfs(dir.as_raw_fd(), mount.as_mut_ptr()) == 0
            && info.assume_init().f_type as u32 == libc::TMPFS_MAGIC as u32
            && (mount.assume_init().f_flag & libc::ST_RDONLY != 0) == sealed
    }
}

#[derive(Serialize, Deserialize)]
struct Evidence {
    // The same source generation can be visited by other Cargo versions.
    // Only the binary which recorded these observations may consume them.
    cargo: (u64, u64, i64, i64),
    source: (u64, u64),
    snapshot: String,
    packages: BTreeMap<PathBuf, LibraryInputs>,
}

fn identity(path: &Path, snapshot: &str) -> Option<Evidence> {
    let cargo = fs::metadata("/proc/self/exe").ok()?;
    let meta = path.symlink_metadata().ok()?;
    Some(Evidence {
        cargo: (cargo.dev(), cargo.ino(), cargo.ctime(), cargo.ctime_nsec()),
        source: (meta.dev(), meta.ino()),
        snapshot: snapshot.to_owned(),
        packages: BTreeMap::new(),
    })
}

impl VirtualPaths {
    /// Prepare only bounded, optional evidence for an explicit session. A
    /// tight quota or unrepresentable name leaves ordinary validation intact.
    pub(super) fn prepare_library_evidence(&self, volume: &Path, ws: &Workspace<'_>) {
        let Some(source) = self.find(Role::Source) else {
            return;
        };
        let Some(id) = &source.snapshot else { return };
        let Some(mut evidence) = identity(source.source(), id) else {
            return;
        };
        let mut remaining = 1024usize;
        for member in ws.members().take(64) {
            let Ok(package) = member.root().strip_prefix(&source.host) else {
                continue;
            };
            if let Some(inputs) = LibraryInputs::frozen(&source.source().join(package)) {
                let Some(left) = remaining.checked_sub(inputs.files.len()) else {
                    break;
                };
                remaining = left;
                evidence.packages.insert(package.to_owned(), inputs);
            }
        }
        if evidence.packages.is_empty() {
            return;
        }
        if let Ok(bytes) = serde_json::to_vec(&evidence)
            && bytes.len() <= LIMIT
            && let Ok(mut file) = File::create_new(volume.join(EVIDENCE))
        {
            let _ = file.write_all(&bytes);
        }
    }

    pub(super) fn adopt_generation(&mut self) {
        let Some(source) = self.find(Role::Source) else {
            return;
        };
        let (Some(id), Some(backing)) = (&source.snapshot, &source.backing) else {
            return;
        };
        let Some(root) = backing.parent() else { return };
        if !root
            .symlink_metadata()
            .is_ok_and(|m| m.ino() == 1 && m.mode() & 0o777 == 0o700)
            || !private_volume(root, true)
            || !private_volume(backing, true)
            || !private_volume(self.source(), true)
            || !matches!(uncovered(self.source(), root), Some(true))
        {
            return;
        }
        if let Some(current) = identity(self.source(), id)
            && let Some(evidence) = read_evidence(root, &current)
        {
            let mut cache = self.libraries.0.lock().unwrap();
            for (package, inputs) in evidence.packages {
                cache.insert(
                    (self.source().join(package), PathBuf::from("src/lib.rs")),
                    Arc::new(inputs),
                );
            }
            tracing::trace!(packages = cache.len(), "adopted private session evidence");
        }
        self.private_source = true;
    }
}

// A nested editor or build tool can create another mount namespace.
// Checking just the root inode would miss a bind over an individual module.
fn uncovered(source: &Path, volume: &Path) -> Option<bool> {
    let meta = source.metadata().ok()?;
    if meta.dev() != volume.metadata().ok()?.dev() {
        return None;
    }
    let id = mount_id(&File::open(source).ok()?)?.to_string();
    let table = fs::read("/proc/self/mountinfo").ok()?;
    let mut found = false;
    for line in table.split(|b| *b == b'\n').filter(|s| !s.is_empty()) {
        let mut fields = line.split(|b| *b == b' ');
        found |= fields.next()? == id.as_bytes();
        if fields.next()? == id.as_bytes() {
            return Some(false);
        }
    }
    Some(found)
}

fn read_evidence(root: &Path, current: &Evidence) -> Option<Evidence> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(EVIDENCE))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.dev() != current.source.0
        || meta.len() > LIMIT as u64
        || mount_id(&file)? != mount_id(&File::open(root).ok()?)?
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
    let data: Evidence = serde_json::from_slice(&bytes).ok()?;
    (data.source == current.source
        && data.snapshot == current.snapshot
        && data.cargo == current.cargo)
        .then_some(data)
}
