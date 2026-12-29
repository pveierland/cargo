//! Files outside the package that the compiler reports in dep-info.
//!
//! The request covers the package and the output of its build script. Record
//! any other file with its contents, and reuse the result only where the
//! compiler would read the same contents again.
//!
//! This requires knowing which file the compiler would read in another
//! worktree. A path that starts at the package moves with it. An absolute path
//! stays the same, unless a macro computed it from the location of the package,
//! which dep-info cannot show. A result with such a path is only valid in the
//! same location.

use std::path::{Component, Path, PathBuf};

use cargo_util::{ProcessBuilder, paths};

use super::{
    CandidateFile, ContentHash, InputDigest, KeyHasher, Recipe, RootedPath, searches, within_root,
};

const RUSTC_LOCATED_INPUTS_DOMAIN: &str = "rustc-located-inputs-v1";

impl Recipe {
    /// Identify a file by the path that dep-info contains. Return `None` for
    /// an output of this or another compilation, because it can be incomplete.
    pub(super) fn external_file(&self, reported: &Path) -> Option<RootedPath> {
        let path = self.cwd.join(reported);
        if path.to_str()?.contains(['\r', '\n', '\0']) {
            return None;
        }
        let real = path.canonicalize().ok()?;
        let is_output = [&self.build, &self.output]
            .into_iter()
            .chain(&self.excluded)
            .any(|dir| {
                path.starts_with(dir) || dir.canonicalize().is_ok_and(|dir| real.starts_with(dir))
            });
        if is_output {
            return None;
        }
        if (reported.is_relative() || reported.starts_with(&self.package))
            && let Ok(relative) = path.strip_prefix(&self.cwd)
        {
            return Some(RootedPath::Cwd(paths::path2bytes(relative).ok()?.to_vec()));
        }
        Some(RootedPath::Absolute(
            paths::path2bytes(&path).ok()?.to_vec(),
        ))
    }

    /// Locate a recorded file in this worktree. The request covers the files
    /// for which this returns `None`.
    pub(super) fn recorded_path(&self, path: &RootedPath) -> Option<PathBuf> {
        let confined = |root: &Path, relative: &[u8]| {
            let relative = paths::bytes2path(relative).ok()?;
            within_root(&relative).then(|| root.join(relative))
        };
        match path {
            RootedPath::Build(_)
            | RootedPath::Pkg(_)
            | RootedPath::Program(_)
            | RootedPath::SearchPath => None,
            RootedPath::Ws(relative) => confined(&self.cwd, relative),
            RootedPath::BuildScriptOut { index, rel } => {
                confined(self.dependencies.script_outputs().nth(*index)?, rel)
            }
            // The compiler follows the same path, including parents.
            RootedPath::Cwd(relative) => {
                let relative = paths::bytes2path(relative).ok()?;
                relative.is_relative().then(|| self.cwd.join(relative))
            }
            RootedPath::Absolute(path) => {
                let path = paths::bytes2path(path).ok()?;
                path.is_absolute().then_some(path)
            }
        }
    }

    /// Check a recorded file against this worktree.
    pub(super) fn matches_recorded_file(&self, file: &CandidateFile, cmd: &ProcessBuilder) -> bool {
        match (&file.path, &file.digest) {
            (RootedPath::Program(_) | RootedPath::SearchPath, _) => searches::is_current(file, cmd),
            (RootedPath::Build(_) | RootedPath::Pkg(_), _) => true,
            (path @ RootedPath::Absolute(_), InputDigest::Absent) => {
                self.recorded_path(path).is_some_and(|path| {
                    if super::macros::is_remap_prefix(&path) {
                        self.missing_remap_prefix(&path, None)
                    } else {
                        self.observes_link() && super::links::absent(&path)
                    }
                })
            }
            (path, InputDigest::Blake3(expected)) => (self.recorded_path(path))
                .and_then(|path| self.cache.artifacts.digest(&path, self.storage()))
                .is_some_and(|digest| digest == *expected),
            (path, InputDigest::Immutable(expected)) => (self.recorded_path(path))
                .and_then(|path| self.cache.immutable.recorded(&path))
                .is_some_and(|target| paths::path2bytes(&target).is_ok_and(|t| t == expected)),
            _ => false,
        }
    }

    /// Bind a result to each location that can determine one of its inputs.
    ///
    /// Return `None` if every input is the same file in another worktree.
    pub(super) fn hash_locations(
        &self,
        request: ContentHash,
        inputs: &[CandidateFile],
    ) -> Option<ContentHash> {
        let macros = !self.dependencies.macros().is_empty();
        let absolute: Vec<_> = inputs
            .iter()
            .filter_map(|input| {
                let RootedPath::Absolute(path) = &input.path else {
                    return None;
                };
                let path = paths::bytes2path(path).ok()?;
                // Macros can derive paths from a common ancestor. Linker
                // probes and immutable names have fixed search locations,
                // but even a missing probe can be relative to a moving cwd.
                let computed = macros
                    && input.digest != InputDigest::Absent
                    && self.cache.immutable.recorded(&path).is_none();
                Some((path, computed))
            })
            .collect();
        if absolute.is_empty() {
            return None;
        }
        let depends_on = |location: &Path| {
            absolute.iter().any(|(path, computed)| {
                path.starts_with(location) || (*computed && have_ancestor(path, location))
            })
        };
        let mut locations = [
            ("package", &self.package),
            ("workspace", &self.cwd),
            ("build", &self.build),
        ]
        .into_iter()
        // For external dependencies the compiler's cwd is the package.
        // A linker can still follow a relative [env] setting through a
        // symlink in the invoking workspace to a different immutable input.
        .chain(
            self.relocated_workspace
                .then_some(("link-workspace", &self.workspace)),
        )
        .filter_map(|(name, location)| {
            let real = location.canonicalize().ok();
            (depends_on(location) || real.as_deref().is_some_and(depends_on))
                .then_some((name, location, real))
        })
        .peekable();
        locations.peek()?;
        let mut hash = KeyHasher::new(RUSTC_LOCATED_INPUTS_DOMAIN);
        hash.hash_field("request", b"", request);
        for (name, location, real) in locations {
            hash.field(name, location.as_os_str().as_encoded_bytes());
            // Retargeting a symlink can preserve the spelling of a location
            // while changing which absolute names a relative open reaches.
            if let Some(real) = real
                && real != *location
            {
                hash.field("resolved-location", real.as_os_str().as_encoded_bytes());
            }
        }
        Some(hash.finish_hash())
    }
}

/// Whether two absolute paths have an ancestor besides the root directory,
/// which is the same for each worktree.
fn have_ancestor(a: &Path, b: &Path) -> bool {
    a.components()
        .zip(b.components())
        .take_while(|(a, b)| a == b)
        .any(|(component, _)| matches!(component, Component::Normal(_)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn ancestors() {
        let check = |a: &str, b: &str| have_ancestor(Path::new(a), Path::new(b));
        assert!(check("/home/user/data", "/home/user/workspace"));
        assert!(check("/home/user", "/home/user/workspace"));
        assert!(!check("/usr/share/data", "/home/user/workspace"));
        assert!(!check("/", "/home"));
    }
}
