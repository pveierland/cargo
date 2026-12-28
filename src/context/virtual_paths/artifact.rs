//! Local source maps can move along with an ELF executable. The saved host
//! paths are hints for debuggers. Never use them as launch instructions.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};

use super::VirtualPaths;
use crate::shared_storage::keys::ContentHash;
use crate::{CargoResult, GlobalContext};

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Identity {
    executable: PathBuf,
    digest: ContentHash,
    inputs: BTreeMap<PathBuf, String>,
    restricted: bool,
    host_policy: Option<super::HostPolicy>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceMap {
    version: u8,
    identity: Identity,
    mappings: Vec<(PathBuf, PathBuf)>,
}

fn open(path: &Path) -> CargoResult<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

impl VirtualPaths {
    fn executable(&self, path: &Path) -> CargoResult<(Identity, File)> {
        ensure!(
            self.entries
                .iter()
                .filter(|m| m.is_source())
                .all(|m| m.snapshot.is_some()),
            "an artifact map requires a frozen source and inputs"
        );
        ensure!(
            (path.starts_with(self.build()) || path.starts_with(self.target()))
                && path.canonicalize()?.as_os_str() == path.as_os_str(),
            "expected a canonical virtual path under the build or target directory"
        );
        let file = open(path)?;
        let before = file.metadata()?;
        let mut magic = [0_u8; 4];
        file.read_exact_at(&mut magic, 0)?;
        ensure!(
            before.mode() & 0o111 != 0 && &magic == b"\x7fELF",
            "expected an executable ELF artifact"
        );
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader((&file).take(before.len().saturating_add(1)))?;
        let after = file.metadata()?;
        ensure!(
            hasher.count() == before.len()
                && before.ctime() == after.ctime()
                && before.ctime_nsec() == after.ctime_nsec(),
            "artifact changed during verification"
        );
        Ok((
            Identity {
                digest: hasher.finalize().into(),
                executable: path.to_owned(),
                inputs: self
                    .snapshots()
                    .map(|(path, id)| (path.to_owned(), id.to_owned()))
                    .collect(),
                restricted: self.restricted,
                host_policy: self.host_policy.clone(),
            },
            file,
        ))
    }

    pub(super) fn checked_program(&self, path: &Path, map: &Path) -> CargoResult<(Command, File)> {
        let mut bytes = vec![];
        open(map)?.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 1024 * 1024, "oversized virtual artifact map");
        let saved: SourceMap = serde_json::from_slice(&bytes)?;
        let (identity, file) = self.executable(path)?;
        ensure!(
            saved.version == 1 && saved.identity == identity,
            "virtual artifact or input identity changed"
        );
        // Retain the checked descriptor across exec setup, including a
        // possible atomic replacement of the output by another build.
        let mut cmd = Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
        cmd.arg0(path);
        Ok((cmd, file))
    }
}

impl GlobalContext {
    /// Tie debugger hints to a specific native executable and input set.
    pub fn virtual_artifact_map(&self, path: &Path) -> CargoResult<String> {
        let layout = self
            .virtual_paths
            .as_ref()
            .context("missing virtual layout")?;
        let (identity, _file) = layout.executable(path)?;
        let mappings = layout
            .mounts()
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .collect();
        let data = serde_json::to_string(&SourceMap {
            version: 1,
            identity,
            mappings,
        })?;
        ensure!(data.len() < 1024 * 1024, "oversized virtual artifact map");
        Ok(data)
    }
}
