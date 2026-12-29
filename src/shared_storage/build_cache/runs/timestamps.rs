//! Keep the order and ties used by timestamp-based generators such as
//! make. Absolute times from the producer's clock would disagree on every
//! independent publication and could lie in a later checkout's future.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, ensure};
use cargo_util::paths;
use filetime::FileTime;
use serde::{Deserialize, Serialize};

use crate::CargoResult;

/// One stamp per declared directory and file in manifest order. Never
/// accept additional paths from the timestamp metadata.
#[derive(Serialize, Deserialize)]
pub(super) struct Times {
    // Two parallel jobs can finish in either order. The conflict check
    // ignores their ranks but includes explicitly preserved times.
    #[serde(rename = "native_mtime_order_v1")]
    order: Vec<usize>,
    preserved: Vec<(usize, i64, u32)>,
}

impl Times {
    pub(super) fn capture<'a>(
        root: &Path,
        names: impl Iterator<Item = &'a PathBuf>,
        started: FileTime,
    ) -> CargoResult<Self> {
        let times = names
            .map(|path| paths::mtime(&root.join(path)))
            .collect::<CargoResult<Vec<_>>>()?;
        let now = FileTime::now();
        ensure!(
            times.iter().all(|t| *t <= now),
            "future native output timestamp"
        );
        let generated: BTreeSet<_> = times.iter().copied().filter(|t| *t >= started).collect();
        let ranks: BTreeMap<_, _> = generated.into_iter().zip(0..).collect();
        let mut preserved = Vec::new();
        let order = times
            .into_iter()
            .enumerate()
            .map(|(i, time)| {
                if let Some(rank) = ranks.get(&time) {
                    *rank
                } else {
                    preserved.push((i, time.unix_seconds(), time.nanoseconds()));
                    0
                }
            })
            .collect();
        Ok(Self { order, preserved })
    }

    pub(super) fn install<'a>(
        &self,
        root: &Path,
        names: impl Iterator<Item = &'a PathBuf>,
    ) -> CargoResult<()> {
        let mut names = names;
        let bound = self.order.len();
        // Use the staging filesystem's own clock. A higher-resolution host
        // clock could put restored inputs ahead of the next invocation.
        let after: SystemTime = paths::mtime(root)?.into();
        let first = after
            .checked_sub(Duration::from_nanos(bound as u64))
            .context("unsupported native filesystem timestamp")?;
        let mut preserved = self.preserved.iter().copied().peekable();
        for (i, &rank) in self.order.iter().enumerate() {
            let name = names.next().context("extra native output timestamp")?;
            let path = root.join(name);
            let time = if let Some((_, seconds, nanos)) = preserved.next_if(|&(n, _, _)| n == i) {
                ensure!(
                    rank == 0 && nanos < 1_000_000_000,
                    "invalid native output timestamp"
                );
                let time = FileTime::from_unix_time(seconds, nanos);
                ensure!(
                    time < FileTime::from_system_time(first),
                    "future native output timestamp"
                );
                time
            } else {
                ensure!(rank < bound, "invalid native output order");
                FileTime::from_system_time(first + Duration::from_nanos(rank as u64))
            };
            filetime::set_file_mtime(&path, time)?;
            ensure!(
                paths::mtime(&path)? == time,
                "native output timestamp lost precision"
            );
        }
        ensure!(
            names.next().is_none() && preserved.next().is_none(),
            "inconsistent native output timestamps"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_order_is_independent_of_file_names_and_clock() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let names = ["a.result", "old", "y.input", "z.input"].map(PathBuf::from);
        let make = |offset| -> CargoResult<Times> {
            for (name, seconds) in names.iter().zip([offset + 2, 1, offset + 1, offset + 1]) {
                let path = root.join(name);
                std::fs::write(&path, "")?;
                filetime::set_file_mtime(&path, FileTime::from_unix_time(seconds, 0))?;
            }
            Times::capture(root, names.iter(), FileTime::from_unix_time(offset, 0))
        };
        let saved = make(100)?;
        assert_eq!(
            serde_json::to_vec(&saved)?,
            serde_json::to_vec(&make(200)?)?
        );
        saved.install(root, names.iter())?;
        let [result, old, a, b] = names
            .each_ref()
            .map(|name| paths::mtime(&root.join(name)).unwrap());
        assert_eq!(old, FileTime::from_unix_time(1, 0));
        assert_eq!(a, b);
        assert!(old < a && a < result && result <= paths::mtime(root)?);
        assert!(
            Times {
                order: vec![1],
                preserved: vec![]
            }
            .install(root, names.iter())
            .is_err()
        );
        Ok(())
    }
}
