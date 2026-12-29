//! Directories with native libraries that build scripts pass to rustc.
//!
//! rustc does not read these directories to emit metadata. An rlib can contain
//! a copy of a native library that its source names, and a linked program can
//! contain any of them. The request then covers the contents of each directory,
//! or its location if nothing in it can change.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::compiler::LibraryPath;

use super::immutable::ImmutableRoots;
use super::{Bypass, KeyHasher, Product, snapshot};
use crate::shared_storage::folders::Folders;

#[derive(Default)]
pub(super) struct Directories {
    directories: BTreeMap<PathBuf, Directory>,
    /// Random components that must not escape through compiler products.
    private_names: BTreeSet<PathBuf>,
}

struct Directory {
    /// The location, relative to the build directory if it is inside, and
    /// without links if it is immutable.
    identity: PathBuf,
    coverage: Coverage,
}

#[derive(Clone, Copy)]
enum Coverage {
    Location,
    Contents,
    /// The location without links, of a directory that never changes.
    Immutable,
}

impl Directories {
    pub(super) fn is_empty(&self) -> bool {
        self.directories.is_empty()
    }

    pub(super) fn insert(
        &mut self,
        path: &LibraryPath,
        product: Product,
        build: &Path,
        immutable: &ImmutableRoots,
        folders: &Folders,
        locations: &BTreeMap<PathBuf, PathBuf>,
    ) -> Result<(), Bypass> {
        // Any other kind of directory can also contain Rust libraries.
        let path = path
            .as_ref()
            .to_str()
            .and_then(|path| path.strip_prefix("native="))
            .map(Path::new)
            .ok_or(Bypass::NativeLinks)?;
        let relative = path.strip_prefix(build).ok();
        let identity = relative.unwrap_or(path).to_owned();
        let directory = match product {
            Product::Metadata => Directory {
                // The name of a permanent folder depends on its contents.
                identity: folders.without_digest(path).unwrap_or(identity),
                coverage: Coverage::Location,
            },
            Product::Library if !locations.is_empty() && folders.private_directory(path) => {
                // For a downstream library without macros or its own script,
                // a native search directory contributes only its files. As
                // with build-relative inputs, reject embedded locations.
                let name = path
                    .strip_prefix(folders.native_root())
                    .ok()
                    .and_then(|p| p.components().next())
                    .ok_or(Bypass::NativeLinks)?;
                let identity = if let Some((private, ordinary)) =
                    locations.iter().find(|(dir, _)| path.starts_with(dir))
                {
                    self.private_names.insert(PathBuf::from(name.as_os_str()));
                    let base = ordinary
                        .strip_prefix(build)
                        .map_err(|_| Bypass::NativeLinks)?;
                    base.join(
                        path.strip_prefix(private)
                            .map_err(|_| Bypass::NativeLinks)?,
                    )
                } else {
                    identity
                };
                Directory {
                    identity,
                    coverage: Coverage::Contents,
                }
            }
            _ if relative.is_some() || folders.private_directory(path) => Directory {
                identity,
                coverage: Coverage::Contents,
            },
            // Any other directory of the system can have any size.
            _ => Directory {
                identity: (immutable.library_directory(path)).ok_or(Bypass::NativeLinks)?,
                coverage: Coverage::Immutable,
            },
        };
        self.directories.insert(path.to_owned(), directory);
        Ok(())
    }

    pub(super) fn private_names(&self) -> impl Iterator<Item = &PathBuf> {
        self.private_names.iter()
    }

    /// Return the same path in each worktree for a directory of the build.
    pub(super) fn identity(&self, path: &Path) -> Option<&Path> {
        (self.directories.get(path)).map(|directory| directory.identity.as_path())
    }

    pub(super) fn contains(&self, path: &LibraryPath) -> bool {
        (path.as_ref().to_str())
            .and_then(|path| path.strip_prefix("native="))
            .is_some_and(|path| self.directories.contains_key(Path::new(path)))
    }

    pub(super) fn needs_contents(&self, root: &Path) -> bool {
        self.directories
            .iter()
            .any(|(path, dir)| matches!(dir.coverage, Coverage::Contents) && path.starts_with(root))
    }

    pub(super) fn hash_contents(
        &self,
        hash: &mut KeyHasher,
        trees: &BTreeMap<PathBuf, super::runs::Tree>,
        foreign: &BTreeSet<&Path>,
    ) -> Option<()> {
        // The arguments retain the search order. File evidence uses
        // stable identities because private locations have random names.
        let mut directories: Vec<_> = self.directories.iter().collect();
        if !self.private_names.is_empty() {
            directories.sort_by_key(|(_, directory)| &directory.identity);
            if directories.windows(2).any(|pair| {
                pair[0].1.identity == pair[1].1.identity
                    && pair
                        .iter()
                        .any(|(_, dir)| matches!(dir.coverage, Coverage::Contents))
            }) {
                return None;
            }
        }
        // Several -L spellings may designate one native search directory.
        // Revalidate all aliases, but read the subtree only once per snapshot.
        let mut searched = BTreeMap::new();
        for (path, directory) in directories {
            match directory.coverage {
                Coverage::Location => {}
                Coverage::Immutable => {
                    // A link on the way to the directory can change.
                    if path.canonicalize().ok()? != directory.identity {
                        return None;
                    }
                    let identity = directory.identity.as_os_str().as_encoded_bytes();
                    hash.field("immutable-native-directory", identity);
                }
                Coverage::Contents => {
                    let identity = directory.identity.as_os_str().as_encoded_bytes();
                    hash.field("native-directory", identity);
                    // The complete producer tree is already in this digest.
                    // Validate the search path against that same inventory,
                    // including directory aliases, without walking it again.
                    if let Some((tree, relative)) = trees
                        .iter()
                        .find_map(|(root, tree)| Some((tree, path.strip_prefix(root).ok()?)))
                    {
                        if !tree.contains_directory(relative) || !path.is_dir() {
                            return None;
                        }
                        hash.field(
                            "native-subdirectory",
                            relative.as_os_str().as_encoded_bytes(),
                        );
                        continue;
                    }
                    if let Some(root) = foreign.iter().copied().find(|root| path.starts_with(root))
                    {
                        super::runs::Tree::hash_search_directory(
                            root,
                            path.strip_prefix(root).ok()?,
                            hash,
                            &mut searched,
                        )?;
                        continue;
                    }
                    for (file, digest) in snapshot(path)? {
                        hash.hash_field("native", file.as_os_str().as_encoded_bytes(), digest);
                    }
                }
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn immutable_aliases_alongside_private_directories() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("lib");
        let alias = root.path().join("lib64");
        let private = root.path().join("private");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&private).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let identity = real.canonicalize().unwrap();
        let mut dirs = Directories::default();
        dirs.private_names.insert("private".into());
        for path in [real, alias] {
            dirs.directories.insert(
                path,
                Directory {
                    identity: identity.clone(),
                    coverage: Coverage::Immutable,
                },
            );
        }
        dirs.directories.insert(
            private.clone(),
            Directory {
                identity: "ordinary".into(),
                coverage: Coverage::Contents,
            },
        );
        let hash = |dirs: &Directories| {
            dirs.hash_contents(
                &mut KeyHasher::new("test-directory-collisions"),
                &BTreeMap::new(),
                &BTreeSet::new(),
            )
        };
        assert!(hash(&dirs).is_some());
        dirs.directories.get_mut(&private).unwrap().identity = identity;
        assert!(hash(&dirs).is_none());
    }

    #[test]
    fn registry_fallback_still_rejects_private_output_names() {
        let mut dirs = Directories::default();
        dirs.private_names.insert("private-folder".into());
        for workspace in [None, Some(Path::new("/project root"))] {
            let scanner = super::super::output_scanner(
                Path::new("/build"),
                Path::new("/out"),
                &dirs,
                workspace,
            );
            assert!(!scanner.contains(b"/registry/src/demo"));
            assert!(scanner.contains(b"/out/dep"));
            assert!(scanner.contains(b"/build/generated"));
            assert!(scanner.contains(b"/other/private-folder/lib"));
            assert_eq!(scanner.contains(b"/project root/src"), workspace.is_some());
            #[cfg(target_os = "linux")]
            assert_eq!(
                scanner.contains(b"/project%20root/src"),
                workspace.is_some()
            );
        }
    }

    #[test]
    fn private_directory_order_is_independent_of_physical_names() {
        let temp = tempfile::tempdir().unwrap();
        let digest = |physical: [&str; 3]| {
            let mut dirs = Directories::default();
            for (name, stable) in physical.into_iter().zip(["one", "two", "three"]) {
                let path = temp.path().join(name);
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("lib.a"), stable).unwrap();
                dirs.private_names.insert(name.into());
                dirs.directories.insert(
                    path,
                    Directory {
                        identity: stable.into(),
                        coverage: Coverage::Contents,
                    },
                );
            }
            let mut hash = KeyHasher::new("test-private-directories");
            dirs.hash_contents(&mut hash, &BTreeMap::new(), &BTreeSet::new())
                .unwrap();
            hash.finish_hash()
        };
        assert_eq!(digest(["a", "b", "c"]), digest(["f", "e", "d"]));
    }
}
