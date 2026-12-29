//! A generator can embed its worktree in every executable. After an
//! actual rejection, avoid observing the same expensive native link when
//! the same inputs differ only by the spelling of local roots.
//!
//! This local hint can only suppress publication after a miss. Neither
//! the result of a lookup nor the compiler command depends on it.

use super::relocation::{Relocation, Role};
use super::*;
use std::io::{Read as _, Write as _};
use std::time::Duration;

const DOMAIN: &str = "rustc-embedded-resource-v1";
const HINTS: &str = ".rustc-embedded-v1";
const MAX_RESOURCES: usize = 8;
const MAX_RESOURCE: u64 = 64 * 1024;
// A resource can mention the worktree incidentally. Never extend the
// lifetime of a hint on a suppressed miss. Retry even if no sources change.
const RETRY_AFTER: Duration = Duration::from_secs(300);

impl Request {
    /// A native directory or macro can contribute extra, unreported reads.
    /// Leave those to the regular observation and publication path.
    fn embedding_key(
        &self,
        cmd: &ProcessBuilder,
        observed: Option<&[CandidateFile]>,
    ) -> Option<ContentHash> {
        let recipe = &self.recipe;
        if recipe.product != Product::Executable
            || !recipe.observes_link()
            || recipe.cache.virtual_paths.is_some()
            || !(1..=MAX_RESOURCES).contains(&self.dependencies.generated.len())
            || !self.sources.links.is_empty()
            || !recipe.dependencies.macros().is_empty()
            || !recipe.dependencies.native.is_empty()
        {
            return None;
        }
        let mut hash = KeyHasher::new(DOMAIN);
        hash.hash_field("lookup", b"", recipe.key.as_hash());
        hash.hash_field("compiler", b"", self.components.compiler);
        hash.hash_field("compiled", b"", self.dependencies.compiled?);
        hash_arguments(&mut hash, cmd, recipe)?;
        recipe.hash_compiler_environment(&mut hash, cmd)?;
        hash_linker(&mut hash, cmd, recipe)?;
        // Include package files with arbitrary extensions.
        for (path, digest) in &self.sources.files {
            hash.hash_field("source", path.as_os_str().as_encoded_bytes(), *digest);
        }
        // Generated code can stop using a path even while a comment
        // mentioning the checkout remains. Bind every byte of the small
        // generated tree, including clean inputs. When learning, require
        // an actual rustc read of a file with a local path.
        let locations = Relocation::new([
            (Role::Out, recipe.output.clone()),
            (Role::Build, recipe.build.clone()),
            (Role::Package, recipe.package.clone()),
            (Role::Workspace, recipe.cwd.clone()),
        ]);
        let mut local = false;
        for (path, digest) in &self.dependencies.generated {
            let name = paths::path2bytes(path).ok()?;
            let data = resource(&recipe.build.join(path))?;
            if ContentHash::of_bytes(&data) != *digest {
                return None;
            }
            let normalized = locations.generalize(&data)?;
            if normalized != data
                && observed.is_none_or(|inputs| {
                    inputs.iter().any(
                    |input| matches!(&input.path, RootedPath::Build(relative) if relative == name),
                )
                })
            {
                local = true;
            }
            hash.field("generated", name);
            hash.field("contents", &normalized);
        }
        local.then(|| hash.finish_hash())
    }

    pub(super) fn remember_embedded(
        &self,
        cmd: &ProcessBuilder,
        inputs: &[CandidateFile],
    ) -> CargoResult<()> {
        let Some(key) = self.embedding_key(cmd, Some(inputs)) else {
            return Ok(());
        };
        let directory = self.recipe.storage().join(HINTS);
        fs::create_dir_all(&directory)?;
        super::super::check_directory(&directory)?;
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        file.write_all(key.to_hex().as_str().as_bytes())?;
        file.persist(slot(self.recipe.storage(), key))?;
        Ok(())
    }

    pub(crate) fn previously_embedded(&self, cmd: &ProcessBuilder, miss: Miss) -> bool {
        can_suppress(miss)
            && self
                .embedding_key(cmd, None)
                .is_some_and(|key| recent(&slot(self.recipe.storage(), key)) == Some(key))
    }
}

// Incomplete entries deserve repair even if a prior build of the same
// crate embedded its original directory. Verification takes precedence.
fn can_suppress(miss: Miss) -> bool {
    !matches!(
        miss,
        Miss::ManifestUnavailable
            | Miss::StageError
            | Miss::ChangedInputs
            | Miss::RebuildDiffers
            | Miss::Pipelined
    )
}

fn recent(path: &Path) -> Option<ContentHash> {
    super::super::check_partition(path).ok()?;
    let mut file = super::super::open_regular(path).ok()?;
    let metadata = file.metadata().ok()?;
    if metadata.len() != 64 || metadata.modified().ok()?.elapsed().ok()? >= RETRY_AFTER {
        return None;
    }
    let mut bytes = [0; 64];
    file.read_exact(&mut bytes).ok()?;
    ContentHash::from_hex(std::str::from_utf8(&bytes).ok()?).ok()
}

/// Direct-mapped, with at most 4096 slots of 64 bytes each.
fn slot(root: &Path, key: ContentHash) -> PathBuf {
    root.join(HINTS).join(&key.to_hex().as_str()[..3])
}

fn resource(path: &Path) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_RESOURCE {
        return None;
    }
    super::super::read_limited(path, MAX_RESOURCE).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_and_verification_override_admission() {
        for miss in [
            Miss::ManifestUnavailable,
            Miss::StageError,
            Miss::ChangedInputs,
            Miss::RebuildDiffers,
            Miss::Pipelined,
        ] {
            assert!(!can_suppress(miss), "{miss:?}");
        }
        assert!(can_suppress(Miss::DependencyMismatch));
    }

    #[test]
    fn retries_if_an_admission_hint_is_invalid_or_expired() {
        let dir = tempfile::tempdir().unwrap();
        let key = ContentHash::of_bytes(b"application");
        let path = slot(dir.path(), key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(recent(&path), None);
        for bytes in [b"short".as_slice(), &[b'a'; 65], &[b'g'; 64]] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(recent(&path), None);
        }
        fs::write(&path, key.to_hex().as_str()).unwrap();
        assert_eq!(recent(&path), Some(key));
        #[cfg(unix)]
        {
            let link = path.with_extension("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(recent(&link), None);
        }
        let now = std::time::SystemTime::now();
        for invalid in [
            now - RETRY_AFTER - Duration::from_secs(1),
            now + RETRY_AFTER,
        ] {
            filetime::set_file_mtime(&path, invalid.into()).unwrap();
            assert_eq!(recent(&path), None);
        }
    }

    #[test]
    fn only_small_regular_resources() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("resource");
        assert_eq!(resource(&file), None);
        fs::write(&file, "generated").unwrap();
        assert_eq!(resource(&file).as_deref(), Some(b"generated".as_slice()));
        #[cfg(unix)]
        {
            let alias = dir.path().join("link");
            std::os::unix::fs::symlink(&file, &alias).unwrap();
            assert_eq!(resource(&alias), None);
        }
        fs::write(&file, vec![b'a'; MAX_RESOURCE as usize + 1]).unwrap();
        assert_eq!(resource(&file), None);
    }
}
