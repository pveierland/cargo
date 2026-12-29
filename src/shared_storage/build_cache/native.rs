//! Directories with native libraries that build scripts pass to rustc.
//!
//! rustc does not read these directories to emit metadata. An rlib can contain
//! a copy of a native library that its source names, and a linked program can
//! contain any of them. The request then covers the contents of each directory,
//! or its location if nothing in it can change.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::compiler::LibraryPath;

use super::immutable::ImmutableRoots;
use super::{Bypass, KeyHasher, Product, snapshot};
use crate::shared_storage::folders::Folders;

#[derive(Default)]
pub(super) struct Directories {
    directories: BTreeMap<PathBuf, Directory>,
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
            _ if relative.is_some() => Directory {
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

    /// Return the same path in each worktree for a directory of the build.
    pub(super) fn identity(&self, path: &Path) -> Option<&Path> {
        (self.directories.get(path)).map(|directory| directory.identity.as_path())
    }

    pub(super) fn contains(&self, path: &LibraryPath) -> bool {
        (path.as_ref().to_str())
            .and_then(|path| path.strip_prefix("native="))
            .is_some_and(|path| self.directories.contains_key(Path::new(path)))
    }

    pub(super) fn hash_contents(&self, hash: &mut KeyHasher) -> Option<()> {
        for (path, directory) in &self.directories {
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
                    for (file, digest) in snapshot(path)? {
                        hash.hash_field("native", file.as_os_str().as_encoded_bytes(), digest);
                    }
                }
            }
        }
        Some(())
    }
}
