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

use crate::compiler::fingerprint;

use super::{
    CandidateFile, ContentHash, InputDigest, KeyHasher, MacroInput, Recipe, RootedPath, searches,
    within_root,
};

const RUSTC_LOCATED_INPUTS_DOMAIN: &str = "rustc-located-inputs-v1";

pub(super) struct Located {
    pub(super) digest: ContentHash,
    /// Local diagnostic evidence only. Never used to match a request.
    pub(super) before_build: Option<ContentHash>,
}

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

    /// Dep-info omits the unsuccessful probe for the other module spelling.
    /// Check names outside the package and generated tree snapshots.
    pub(super) fn unambiguous_external_modules(&self, files: &[CandidateFile]) -> bool {
        files
            .iter()
            .all(|file| self.unambiguous_external_module(file))
    }

    fn unambiguous_external_module(&self, file: &CandidateFile) -> bool {
        match (&file.path, &file.digest) {
            // An external parent can select a mod.rs at the very root of
            // a snapshot. Its competing flat file lies beside that root.
            // Keep the check even for a crate root. Dep-info does not
            // say whether another lookup also selected that same file.
            // A package-relative path cannot leave and reenter the
            // package by name. Such a spelling is an external input.
            (RootedPath::Pkg(name), InputDigest::Blake3(_)) if name == b"mod.rs" => {
                no_flat_module(&self.package)
            }
            (RootedPath::Build(name), InputDigest::Blake3(_)) if name.ends_with(b"mod.rs") => {
                unambiguous_generated_module(&self.build, name, self.dependencies.generated_trees())
            }
            (
                RootedPath::Cwd(name) | RootedPath::Absolute(name),
                InputDigest::Blake3(_)
                | InputDigest::MacroPath {
                    input: MacroInput::Contents(_),
                    ..
                },
            ) if name.ends_with(b".rs") => self
                .recorded_path(&file.path)
                .is_some_and(|path| unambiguous_module(&path)),
            _ => true,
        }
    }

    /// Check a recorded file against this worktree.
    pub(super) fn matches_recorded_file(&self, file: &CandidateFile, cmd: &ProcessBuilder) -> bool {
        if !self.unambiguous_external_module(file) {
            return false;
        }
        match (&file.path, &file.digest) {
            (_, InputDigest::MacroPath { .. }) => self.macro_path_matches(file, None),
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
    /// Leave the digest unchanged if no observation binds a location.
    pub(super) fn hash_locations(&self, request: ContentHash, inputs: &[CandidateFile]) -> Located {
        let mut result = Located {
            digest: request,
            before_build: None,
        };
        let macros = !self.dependencies.macros().is_empty();
        let independent = self.independent_of_build_dir();
        // The build field must be last. A relocated workspace may add a
        // later field, and a direct build input adds another hash outside
        // this method. Only explain the registry ancestor case.
        let mut explain = self.cache.history
            && self.registry
            && macros
            && !independent
            && !self.relocated_workspace
            && self.accepts_contracts();
        let absolute: Vec<_> = inputs
            .iter()
            .filter_map(|input| {
                let RootedPath::Absolute(path) = &input.path else {
                    return None;
                };
                let Ok(path) = paths::bytes2path(path) else {
                    explain = false;
                    return None;
                };
                // Macros can derive paths from a common ancestor. Linker
                // probes and immutable names have fixed search locations,
                // but even a missing probe can be relative to a moving cwd.
                let computed = macros
                    && input.digest != InputDigest::Absent
                    && self.cache.immutable.recorded(&path).is_none();
                // rustc canonicalizes registry source names after loading
                // macros. A declaration can separate these ancestor probes
                // from the build directory. Keep validating the observation.
                let source_ancestor = (independent || explain)
                    && matches!(
                        input.digest,
                        InputDigest::MacroPath {
                            input: MacroInput::PathOnly,
                            ..
                        }
                    )
                    // The registry itself can be a symlink. The compiler
                    // walks both spellings when resolving source paths.
                    && (self.package.starts_with(&path) || self.resolved_package.starts_with(&path));
                Some((path, computed, source_ancestor))
            })
            .collect();
        if absolute.is_empty() {
            return result;
        }
        // Only the build location and a separately approved workspace
        // variable can move independently of the registry source. The
        // package and compiler cwd keep all their ancestor bindings.
        let mut locations = [
            ("package", &self.package, false),
            ("workspace", &self.cwd, false),
            ("build", &self.build, independent),
        ]
        .into_iter()
        // For external dependencies the compiler's cwd is the package.
        // A linker can still follow a relative [env] setting through a
        // symlink in the invoking workspace to a different immutable input.
        .chain(
            self.relocated_workspace
                .then_some(("link-workspace", &self.workspace, independent)),
        )
        .filter_map(|(name, location, allow_source_ancestor)| {
            let depends_on = |location: &Path, skip_ancestors: bool| {
                absolute.iter().any(|(path, computed, source_ancestor)| {
                    path.starts_with(location)
                        || (*computed
                            && !(skip_ancestors && *source_ancestor)
                            && have_ancestor(path, location))
                })
            };
            let real = location.canonicalize().ok();
            let bound = |skip| {
                depends_on(location, skip)
                    || real.as_deref().is_some_and(|path| depends_on(path, skip))
            };
            if !bound(allow_source_ancestor) {
                return None;
            }
            // Reuse both canonicalizations. Suppress the explanation if
            // even one other observation independently binds this location.
            let only_ancestors = explain && name == "build" && real.is_some() && !bound(true);
            Some((name, location, real, only_ancestors))
        })
        .peekable();
        if locations.peek().is_none() {
            return result;
        }
        let mut hash = KeyHasher::new(RUSTC_LOCATED_INPUTS_DOMAIN);
        hash.hash_field("request", b"", request);
        for (name, location, real, only_ancestors) in locations {
            if only_ancestors {
                result.before_build = Some(hash.checkpoint());
            }
            hash.field(name, location.as_os_str().as_encoded_bytes());
            // Retargeting a symlink can preserve the spelling of a location
            // while changing which absolute names a relative open reaches.
            if let Some(real) = real
                && real != *location
            {
                hash.field("resolved-location", real.as_os_str().as_encoded_bytes());
            }
        }
        result.digest = hash.finish_hash();
        result
    }
}

/// A generated file can reach its own tree via `out/../out/mod.rs`. Match
/// the lookup used by verified_input, which checks every directory in the
/// original traversal before cancelling a parent component.
fn unambiguous_generated_module<'a>(
    base: &Path,
    name: &[u8],
    roots: impl IntoIterator<Item = &'a Path>,
) -> bool {
    let Ok(mut relative) = paths::bytes2path(name) else {
        return false;
    };
    if !relative.ends_with("mod.rs") {
        return true;
    }
    if relative
        .components()
        .any(|part| part == Component::ParentDir)
    {
        let Some(resolved) = fingerprint::confined_file(base, &relative) else {
            return false;
        };
        relative = resolved;
    }
    let file = base.join(relative);
    roots
        .into_iter()
        .all(|root| file.parent() != Some(root) || no_flat_module(root))
}

/// Use the compiler's spelling, including any symlinks and parent components.
/// Dep-info cannot distinguish an explicit `#[path]` from ordinary module
/// discovery. Leave coexisting alternatives to rustc, which may report E0761.
fn unambiguous_module(path: &Path) -> bool {
    if !absent_module(&path.with_extension("").join("mod.rs")) {
        return false;
    }
    // A mod.rs can also be the nested spelling of its parent's name.
    if path.file_name().is_some_and(|name| name == "mod.rs")
        && let Some(parent) = path.parent()
    {
        return no_flat_module(parent);
    }
    true
}

fn no_flat_module(directory: &Path) -> bool {
    directory.file_name().is_none() || absent_module(&directory.with_added_extension("rs"))
}

fn absent_module(path: &Path) -> bool {
    // A regular file named foo also rules out foo/mod.rs.
    match path.try_exists() {
        Ok(exists) => !exists,
        Err(error) => error.kind() == std::io::ErrorKind::NotADirectory,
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
    fn competing_file_beside_an_aliased_generated_tree() {
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let build = dir.path();
        let out = build.join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("mod.rs"), "").unwrap();
        let check = |name: &[u8]| unambiguous_generated_module(build, name, [out.as_path()]);
        assert!(check(b"out/../out/mod.rs"));
        assert!(!check(b"missing/../out/mod.rs"));
        fs::write(build.join("out.rs"), "").unwrap();
        assert!(!check(b"out/../out/mod.rs"));
        assert!(!check(b"out/mod.rs"));
    }

    #[test]
    fn alternative_follows_the_module_name_not_the_link_target() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let module = root.join("util.rs");
        fs::write(root.join("real.rs"), "").unwrap();
        symlink("real.rs", &module).unwrap();
        assert!(unambiguous_module(&module));
        fs::write(root.join("util"), "").unwrap();
        assert!(unambiguous_module(&module));
        fs::remove_file(root.join("util")).unwrap();
        fs::create_dir(root.join("util")).unwrap();
        fs::write(root.join("util/mod.rs"), "").unwrap();
        assert!(!unambiguous_module(&module));
    }

    #[test]
    fn ancestors() {
        let check = |a: &str, b: &str| have_ancestor(Path::new(a), Path::new(b));
        assert!(check("/home/user/data", "/home/user/workspace"));
        assert!(check("/home/user", "/home/user/workspace"));
        assert!(!check("/usr/share/data", "/home/user/workspace"));
        assert!(!check("/", "/home"));
    }
}
