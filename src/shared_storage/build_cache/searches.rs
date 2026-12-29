//! The programs that a linker finds through `PATH`.
//!
//! The request identifies the linker, but the linker can start other programs
//! or test whether they exist. Record the names that it looks for and what it
//! finds. A result is valid with any `PATH` that leads to the same programs.
//! The host link identity covers the contents of these programs.
//!
//! This cannot show that a program uses the text of `PATH` itself.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use cargo_util::{Access, Observation, ProcessBuilder, paths};

use super::environment::SEARCH_PATH;
use super::{CandidateFile, ContentHash, InputDigest, Recipe, RootedPath, find_program};
use crate::CargoResult;

/// How a request covers the search for programs during a link.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Searches {
    /// The result lists what the linker looked for.
    Observed,
    /// There is no linker, or the request contains the whole `PATH`.
    Unobserved,
}

impl Recipe {
    pub(super) fn searches(&self) -> Searches {
        // In a closed environment, `PATH` is the same everywhere.
        if self.product.is_linked() && !self.observes_link() && !self.cache.environment.is_closed()
        {
            Searches::Observed
        } else {
            Searches::Unobserved
        }
    }

    /// Return what a search for a program has to find for a result to be valid.
    pub(super) fn record_searches(
        &self,
        observation: &Observation,
        cmd: &ProcessBuilder,
    ) -> CargoResult<Vec<CandidateFile>> {
        if self.searches() == Searches::Unobserved {
            return Ok(Vec::new());
        }
        let names = match observation {
            Observation::Complete(accesses) => names(accesses, &directories(cmd)),
            Observation::Unavailable(reason) => {
                tracing::debug!(?reason, "searches of the linker unknown");
                None
            }
        };
        let Some(names) = names else {
            return Ok(vec![CandidateFile {
                path: RootedPath::SearchPath,
                digest: text(cmd),
            }]);
        };
        (names.into_iter())
            .map(|name| {
                Ok(CandidateFile {
                    path: RootedPath::Program(paths::path2bytes(Path::new(name))?.to_vec()),
                    digest: found(name, cmd),
                })
            })
            .collect()
    }
}

/// Whether a search leads to the recorded program.
pub(super) fn is_current(file: &CandidateFile, cmd: &ProcessBuilder) -> bool {
    match &file.path {
        RootedPath::Program(name) => {
            (paths::bytes2path(name)).is_ok_and(|name| found(name.as_os_str(), cmd) == file.digest)
        }
        RootedPath::SearchPath => text(cmd) == file.digest,
        _ => false,
    }
}

/// The directories in which `cmd` and its descendants look for programs.
pub(super) fn directories(cmd: &ProcessBuilder) -> BTreeSet<PathBuf> {
    (cmd.get_env(SEARCH_PATH).iter())
        .flat_map(std::env::split_paths)
        .collect()
}

/// Return the names that were looked for, or `None` if a program considered
/// every name in a directory.
fn names<'a>(
    accesses: &'a [Access],
    directories: &BTreeSet<PathBuf>,
) -> Option<BTreeSet<&'a OsStr>> {
    let mut names = BTreeSet::new();
    for access in accesses {
        let access = match access {
            Access::Delegated(access) => access,
            access => access,
        };
        match access {
            Access::Execute(path) | Access::Inspect(path)
                if path
                    .parent()
                    .is_some_and(|parent| directories.contains(parent)) =>
            {
                names.extend(path.file_name());
            }
            Access::List(path) if directories.contains(path) => return None,
            _ => {}
        }
    }
    Some(names)
}

fn found(name: &OsStr, cmd: &ProcessBuilder) -> InputDigest {
    match (name.to_str()).and_then(|name| find_program(cmd, name)) {
        // Programs disagree on whether such a file ends the search.
        #[cfg(target_os = "linux")]
        Some(path) if !super::can_execute(&path) => text(cmd),
        Some(path) => InputDigest::Link(path.into_os_string().into_encoded_bytes()),
        None => InputDigest::Absent,
    }
}

fn text(cmd: &ProcessBuilder) -> InputDigest {
    match cmd.get_env(SEARCH_PATH) {
        Some(path) => InputDigest::Blake3(ContentHash::of_bytes(path.as_encoded_bytes())),
        None => InputDigest::Absent,
    }
}
