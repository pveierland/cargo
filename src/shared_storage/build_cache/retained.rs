//! Reinstall a test executable only when all its split debug objects survived
//! incremental cleanup. The live session can still reference *other* objects
//! in this directory. Never replace the directory or any of its files.

use super::*;
use anyhow::{Context as _, ensure};
use std::io::Read as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

pub(super) struct Retained {
    directory: fs::File,
    executable: PathBuf,
    required: BTreeMap<PathBuf, (StoredFile, fs::Metadata)>,
}

impl Retained {
    pub(super) fn check(
        recipe: &Recipe,
        files: &BTreeMap<PathBuf, StoredFile>,
    ) -> CargoResult<Self> {
        ensure!(
            recipe.outputs.len() == 1,
            "expected a single test executable"
        );
        let directory = fs::File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&recipe.output)?;
        let mut retained = Self {
            directory,
            executable: recipe.outputs.first().unwrap().clone(),
            required: BTreeMap::new(),
        };
        let root = retained.root();
        // Reject other generations by name before reading any objects.
        // Validate every manifest path before looking it up on disk.
        for (name, file) in files {
            if dwo::companion(name) {
                ensure!(dwo::valid_name(recipe, name), "invalid split DWARF file");
                let meta = root.join(name).symlink_metadata()?;
                ensure!(
                    meta.is_file() && meta.mode() & 0o7000 == 0,
                    "unexpected retained object"
                );
                retained.required.insert(name.clone(), (file.clone(), meta));
            }
        }
        ensure!(!retained.required.is_empty(), "missing split DWARF objects");
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            ensure!(
                entry.file_type()?.is_file()
                    && dwo::valid_name(recipe, Path::new(&entry.file_name())),
                "unexpected retained output"
            );
        }
        retained.verify(&recipe.output)?;
        Ok(retained)
    }

    // Anchor all operations, including cleanup, to the directory we checked.
    fn root(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    /// Only names in the manifest can satisfy a skeleton reference, even
    /// when the output contains identically named units from earlier edits.
    pub(super) fn open(&self, name: &Path) -> io::Result<fs::File> {
        let (_, original) = self
            .required
            .get(name)
            .ok_or_else(|| io::Error::other("unlisted split DWARF object"))?;
        let file = super::super::open_regular(&self.root().join(name))?;
        if !unchanged(original, &file.metadata()?) {
            return Err(io::Error::other("replaced split DWARF object"));
        }
        Ok(file)
    }

    fn verify(&self, output: &Path) -> CargoResult<()> {
        // rustc hard-links the same object into its incremental directory
        // and multiple output generations. Read only. Check every name and
        // its entire contents independently, including aliases.
        let root = self.root();
        let mut buffer = vec![0; 64 * 1024];
        for (name, (expected, original)) in &self.required {
            let file = self.open(name)?;
            let hash = hash_input((&file).take(original.len().saturating_add(1)), &mut buffer)
                .context("unreadable retained object")?;
            ensure!(
                hash.count() == original.len()
                    && StoredFile::new(hash.finalize().into(), original) == *expected
                    && unchanged(original, &root.join(name).symlink_metadata()?),
                "changed retained object"
            );
        }
        ensure!(
            same_file(&self.directory.metadata()?, &output.symlink_metadata()?),
            "changed output directory"
        );
        Ok(())
    }

    pub(super) fn install(
        self,
        staged: &Path,
        output: &Path,
        finish: impl FnOnce() -> CargoResult<()>,
    ) -> CargoResult<bool> {
        // Under the same exclusive unit lock as ordinary installation,
        // link only new files, executable last. No link replaces a name.
        let root = self.root();
        let mut installed = Vec::new();
        let result = (|| {
            let mut add = |name: &Path| -> CargoResult<()> {
                let src = staged.join(name);
                let dst = root.join(name);
                let meta = src.symlink_metadata()?;
                ensure!(meta.is_file(), "invalid staged file");
                fs::hard_link(src, &dst).with_context(|| {
                    format!("could not install `{}`", output.join(name).display())
                })?;
                installed.push((name.to_owned(), meta));
                Ok(())
            };
            for entry in fs::read_dir(staged)? {
                let name = PathBuf::from(entry?.file_name());
                if name != self.executable && !dwo::companion(&name) {
                    add(&name)?;
                }
            }
            self.verify(output)?;
            add(&self.executable)?;
            finish()
        })();
        let Err(mut error) = result else {
            return Ok(true);
        };
        // Keep the staged names alive so their inodes cannot be recycled
        // during rollback. Never clean up a replacement left by a writer.
        let mut clean = true;
        for (name, meta) in installed.into_iter().rev() {
            let path = root.join(&name);
            let removal = match path.symlink_metadata() {
                Ok(now) if same_file(&meta, &now) => fs::remove_file(&path),
                Ok(_) => Err(io::Error::other("output replaced during installation")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = removal {
                clean = false;
                error = error.context(format!(
                    "could not roll back `{}`: {e}",
                    output.join(name).display()
                ));
            }
        }
        if !clean {
            return Err(error);
        }
        if let Err(e) = self.check_retry(output) {
            return Err(error.context(format!(
                "cannot safely retry compilation in `{}`: {e}",
                output.display()
            )));
        }
        tracing::debug!(%error, "rolled back retained debug restore");
        Ok(false)
    }

    fn check_retry(&self, output: &Path) -> CargoResult<()> {
        ensure!(
            same_file(&self.directory.metadata()?, &output.symlink_metadata()?),
            "changed output directory"
        );
        // An unexpected name (including a collision on the executable)
        // makes a retry unsafe. In particular rustc must not truncate it.
        for entry in fs::read_dir(self.root())? {
            let entry = entry?;
            ensure!(
                entry.file_type()?.is_file() && dwo::companion(&entry.path()),
                "unexpected file `{}` after rollback",
                output.join(entry.file_name()).display()
            );
        }
        Ok(())
    }
}

fn unchanged(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    same_file(a, b)
        && a.mode() == b.mode()
        && a.len() == b.len()
        && a.nlink() == b.nlink()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const NAME: &str = "program.a.rcgu.dwo";

    fn fixture(output: &Path) -> CargoResult<Retained> {
        let path = output.join(NAME);
        fs::write(&path, b"original")?;
        let file = StoredFile::new(ContentHash::of_bytes(b"original"), &path.metadata()?);
        Ok(Retained {
            directory: fs::File::open(output)?,
            executable: "program".into(),
            required: BTreeMap::from([(NAME.into(), (file, path.metadata()?))]),
        })
    }

    #[test]
    fn matching_aliases_are_read_only_and_replacements_are_rejected() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path();
        let retained = fixture(output)?;
        retained.verify(output)?;
        let path = output.join(NAME);
        let saved = output.join("other");
        fs::hard_link(&path, &saved)?;
        assert!(retained.verify(output).is_err());
        let retained = fixture(output)?;
        retained.verify(output)?;
        assert!(retained.open(Path::new("other")).is_err());
        fs::remove_file(&path)?;
        assert!(retained.verify(output).is_err());
        symlink(&saved, &path)?;
        assert!(retained.verify(output).is_err());
        fs::remove_file(&path)?;
        fs::rename(saved, &path)?;
        let mode = path.metadata()?.permissions().mode();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode ^ 0o100))?;
        assert!(retained.verify(output).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        let retained = fixture(output)?;
        retained.verify(output)?;
        fs::write(&path, b"modified")?;
        assert!(retained.verify(output).is_err());
        Ok(())
    }

    #[test]
    fn install_preserves_existing_names_and_rolls_back_new_links() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path();
        let stage = tempfile::tempdir()?;
        let staged = stage.path();
        fs::write(staged.join("program.d"), b"dependencies")?;
        fs::write(staged.join("program"), b"program")?;
        let exe = output.join("program");
        let raw = output.join("program.d");

        let retained = fixture(output)?;
        fs::write(&exe, b"collision")?;
        let collision = retained
            .install(staged, output, || unreachable!())
            .unwrap_err();
        assert!(collision.to_string().contains(&exe.display().to_string()));
        assert!(!format!("{collision:#}").contains("/proc/self/fd/"));
        assert_eq!(fs::read(&exe)?, b"collision");
        assert!(!raw.exists());
        fs::remove_file(&exe)?;

        let retained = fixture(output)?;
        assert!(!retained.install(staged, output, || anyhow::bail!("cannot persist"))?);
        assert!(!raw.exists() && !exe.exists());
        let retained = fixture(output)?;
        let failed = retained.install(staged, output, || {
            // A replacement does not belong to our rollback.
            fs::remove_file(&raw)?;
            fs::write(&raw, b"replacement")?;
            anyhow::bail!("could not persist dep-info")
        });
        let failed = failed.unwrap_err();
        assert!(failed.to_string().contains(&raw.display().to_string()));
        assert!(!format!("{failed:#}").contains("/proc/self/fd/"));
        assert_eq!(
            failed.root_cause().to_string(),
            "could not persist dep-info"
        );
        assert_eq!(fs::read(&raw)?, b"replacement");
        assert!(!exe.exists());
        assert_eq!(fs::read(output.join(NAME))?, b"original");
        Ok(())
    }

    #[test]
    fn rechecks_the_directory_and_objects_before_committing() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path();
        let stage = tempfile::tempdir()?;
        let staged = stage.path();
        fs::write(staged.join("program"), b"program")?;
        let retained = fixture(output)?;
        retained.verify(output)?;
        fs::write(output.join(NAME), b"modified")?;
        assert!(!retained.install(staged, output, || unreachable!())?);
        assert!(!output.join("program").exists());
        let retained = fixture(output)?;
        assert!(retained.verify(staged).is_err());
        Ok(())
    }
}
