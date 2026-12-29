//! Prepare a complete replacement privately. A failed stage has no effects
//! on the output directory, diagnostics or translated dep-info.

use std::fmt::Write as _;
use tempfile::TempDir;

use super::*;

pub(crate) struct Staged {
    pub(crate) entry: ContentHash,
    pub(crate) bytes: u64,
    pub(crate) metadata_only: bool,
    pub(super) local_registry: bool,
    /// Variables that the compiler reported in dep-info.
    pub(super) environment: BTreeSet<String>,
    /// Files outside the package that the compiler reported in dep-info.
    pub(super) external: Vec<RootedPath>,
    pub(super) dir: TempDir,
    #[cfg(target_os = "linux")]
    retained: Option<retained::Retained>,
    raw: PathBuf,
    messages: Vec<String>,
}

impl Staged {
    pub(crate) fn install(
        self,
        output: &Path,
        dep_info: &Path,
        translate: impl FnOnce(&Path, &Path) -> CargoResult<()>,
        write_companions: impl FnOnce(&Path) -> CargoResult<()>,
    ) -> CargoResult<Option<Vec<String>>> {
        match dep_info.symlink_metadata() {
            Ok(meta) => anyhow::ensure!(
                meta.is_file(),
                "invalid dep-info destination: {}",
                dep_info.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let translated =
            tempfile::NamedTempFile::new_in(dep_info.parent().unwrap())?.into_temp_path();
        translate(&self.raw, &translated)?;
        write_companions(self.dir.path())?;
        #[cfg(target_os = "linux")]
        if let Some(retained) = self.retained {
            let installed = retained.install(self.dir.path(), output, || {
                translated.persist(dep_info)?;
                Ok(())
            })?;
            return Ok(installed.then_some(self.messages));
        }
        // The dirty job created an empty directory. One rename installs all
        // compiler outputs. No compiler may run after this mutation fails.
        fs::remove_dir(output)?;
        fs::rename(self.dir.path(), output)?;
        translated.persist(dep_info)?;
        Ok(Some(self.messages))
    }
}

impl Request {
    pub(crate) fn stage(
        &self,
        cmd: &ProcessBuilder,
        dep_info: &Path,
        measurement: Option<&report::Measurement>,
    ) -> CargoResult<Restore<Staged>> {
        let recipe = &self.recipe;
        // Sample before lookup too. A background import can finish between
        // opening an empty index and asking whether the reader is active.
        let incoming = recipe.cache.persistence.as_ref().filter(|_| {
            recipe.registry
                && recipe.product == Product::Library
                && self.local_turn.is_none()
                && !recipe.metadata_only()
        });
        let receiving = incoming.is_some_and(|tier| {
            matches!(
                tier.reading(recipe.key),
                Some(super::super::tier::ReadPhase::Payload { .. })
            )
        });
        let mut found = self.lookup(cmd, measurement);
        if matches!(found, Err(Miss::EmptyIndex))
            && let Some(tier) = incoming
            && tier.wait_for_library(recipe.key, receiving)
        {
            // Retry the full local validation once, including any withdrawal
            // or concurrent replacement. A transfer alone never admits a hit.
            found = self.lookup(cmd, measurement);
        }
        let Matched {
            key,
            entry,
            manifest,
        } = match found {
            Ok(manifest) => manifest,
            Err(reason) => return Ok(Restore::Miss(reason)),
        };
        anyhow::ensure!(
            recipe
                .outputs
                .iter()
                .map(|path| path.as_os_str())
                .eq(manifest
                    .files
                    .keys()
                    .filter(|path| !recipe.unpacked || !dwo::companion(path))
                    .map(|path| path.as_os_str())),
            "unexpected compiler outputs"
        );
        anyhow::ensure!(
            manifest
                .local_rlib_v1
                .keys()
                .all(|name| recipe.product == Product::Library
                    && name.extension() == Some(OsStr::new("rlib"))
                    && manifest.files.contains_key(name)),
            "unexpected archive recipe"
        );
        #[cfg(target_os = "linux")]
        let retained = if self.retained_debug {
            match retained::Retained::check(recipe, &manifest.files) {
                Ok(files) => Some(files),
                Err(error) => {
                    tracing::debug!(%error, "cannot reuse retained debug objects");
                    return Ok(Restore::Miss(Miss::RetainedDebug));
                }
            }
        } else {
            None
        };
        let dir = tempfile::tempdir_in(recipe.output.parent().unwrap())?;
        let mut bytes = 0;
        let metadata_only = recipe.metadata_only();
        for (name, file) in &manifest.files {
            if recipe.unpacked && dwo::companion(name) {
                anyhow::ensure!(dwo::valid_name(recipe, name), "invalid split DWARF file");
                #[cfg(target_os = "linux")]
                if retained.is_some() {
                    continue;
                }
            } else if matches!(recipe.product, Product::BuildScript | Product::Executable) {
                anyhow::ensure!(
                    file.mode.is_some_and(|mode| mode & 0o100 != 0),
                    "non-executable program"
                );
            }
            if metadata_only && name.extension() == Some(OsStr::new("rlib")) {
                tracing::debug!(key = %recipe.key, "skipped intermediate library archive");
                continue;
            }
            let dst = dir.path().join(name);
            let store = &recipe.cache.store;
            bytes += match manifest.local_rlib_v1.get(name) {
                Some(archive) => archive.restore(store, file, &dst)?,
                None => store.populate_output(file, &dst)?,
            };
        }
        if recipe.unpacked {
            dwo::verify(recipe, dir.path(), |name| {
                #[cfg(target_os = "linux")]
                if let Some(objects) = &retained {
                    return objects.open(name);
                }
                super::super::open_regular(&dir.path().join(name))
            })?;
        }
        let contents = self.dep_info(&manifest, cmd, dep_info, metadata_only)?;
        let raw = dir.path().join(dep_info.file_name().unwrap());
        use std::io::Write as _;
        fs::File::create_new(&raw)?.write_all(contents.as_bytes())?;
        if !self.unchanged()
            || !recipe.unambiguous_external_modules(&manifest.inputs)
            || !manifest
                .inputs
                .iter()
                .all(|input| recipe.macro_path_matches(input, None))
        {
            return Ok(Restore::Miss(Miss::ChangedInputs));
        }
        let locations = (recipe.message_locations())
            .ok_or_else(|| anyhow::anyhow!("invalid message location"))?;
        let messages = manifest.diagnostics.lines(&locations)?;
        recipe.cache.store.touch_index(key);
        Ok(Restore::Staged(Staged {
            entry,
            bytes,
            metadata_only,
            local_registry: key != recipe.key,
            environment: manifest.env.iter().map(|env| env.name.clone()).collect(),
            external: (manifest.inputs.iter())
                .filter(|input| {
                    !matches!(
                        input.digest,
                        InputDigest::MacroPath {
                            input: MacroInput::PathOnly | MacroInput::Immutable(_),
                            ..
                        }
                    )
                })
                .map(|input| &input.path)
                .filter(|path| matches!(path, RootedPath::Cwd(_) | RootedPath::Absolute(_)))
                .cloned()
                .collect(),
            dir,
            #[cfg(target_os = "linux")]
            retained,
            raw,
            messages,
        }))
    }

    /// Reconstruct the makefile for this invocation. Never move a producer's
    /// absolute paths or environment values into another build.
    fn dep_info(
        &self,
        manifest: &Manifest,
        cmd: &ProcessBuilder,
        path: &Path,
        metadata_only: bool,
    ) -> CargoResult<String> {
        let mut inputs = Vec::new();
        let mut checksums = String::new();
        for file in &manifest.inputs {
            if matches!(file.path, RootedPath::Program(_) | RootedPath::SearchPath) {
                // Only the linker used it, which the compiler does not report.
                continue;
            }
            let digest = match &file.digest {
                InputDigest::Blake3(digest)
                | InputDigest::MacroPath {
                    input: MacroInput::Contents(digest),
                    ..
                } => digest,
                // Additional evidence from a macro or link is not a source input.
                InputDigest::Immutable(_)
                | InputDigest::MacroPath {
                    input: MacroInput::PathOnly | MacroInput::Immutable(_),
                    ..
                } => {
                    continue;
                }
                // Recheck failed macro and linker probes after
                // materialization. Neither is a makefile input.
                InputDigest::Absent
                    if matches!(file.path, RootedPath::Absolute(_))
                        && self.recipe.matches_recorded_file(file, cmd) =>
                {
                    continue;
                }
                InputDigest::Absent
                | InputDigest::MissingSocket
                | InputDigest::DirTree(_)
                | InputDigest::Execution(_)
                | InputDigest::Kind(_)
                | InputDigest::Link(_)
                | InputDigest::Listing(_) => anyhow::bail!("invalid source digest"),
            };
            let input = match &file.path {
                RootedPath::Pkg(bytes) => {
                    let relative = Path::new(std::str::from_utf8(bytes)?);
                    anyhow::ensure!(
                        verified_input(&self.recipe.package, relative, &self.sources.files)
                            == Some(digest),
                        "unknown source"
                    );
                    let path = self.recipe.package.join(relative);
                    if self.recipe.source.is_relative() {
                        path.strip_prefix(&self.recipe.cwd)?.to_owned()
                    } else {
                        path
                    }
                }
                RootedPath::Build(bytes) => {
                    let relative = Path::new(std::str::from_utf8(bytes)?);
                    anyhow::ensure!(
                        self.dependencies
                            .generated_input(&self.recipe.build, relative)
                            == Some(digest),
                        "unknown generated source"
                    );
                    self.recipe.build.join(relative)
                }
                RootedPath::Cwd(_) | RootedPath::Absolute(_) => {
                    let path = (self.recipe.recorded_path(&file.path))
                        .ok_or_else(|| anyhow::anyhow!("invalid external file"))?;
                    if self.recipe.source.is_relative()
                        && let Ok(relative) = path.strip_prefix(&self.recipe.cwd)
                    {
                        relative.to_owned()
                    } else {
                        path
                    }
                }
                // The compiler does not report these files.
                RootedPath::Ws(_)
                | RootedPath::BuildScriptOut { .. }
                | RootedPath::Program(_)
                | RootedPath::SearchPath => continue,
            };
            let escaped = input
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("invalid input path"))?
                .replace(' ', "\\ ");
            if self.recipe.cache.checksum_freshness {
                // Record the digest verified against this artifact. Rehashing
                // here could bless a concurrent edit as a compiler input.
                let len = fs::metadata(self.recipe.cwd.join(&input))?.len();
                writeln!(
                    checksums,
                    "# checksum:blake3={digest} file_len:{len} {escaped}"
                )?;
            }
            inputs.push(escaped);
        }
        anyhow::ensure!(!inputs.is_empty(), "missing dep-info");
        let prerequisites = inputs.join(" ");
        let mut text = String::new();
        writeln!(text, "{}: {prerequisites}\n", path.display())?;
        for name in &self.recipe.outputs {
            if metadata_only && name.extension() == Some(OsStr::new("rlib")) {
                continue;
            }
            writeln!(
                text,
                "{}: {prerequisites}\n",
                self.recipe.output.join(name).display()
            )?;
        }
        for input in inputs {
            writeln!(text, "{input}:")?;
        }
        text.push_str(&checksums);
        for var in &manifest.env {
            let name = &var.name;
            anyhow::ensure!(valid_env_name(name), "invalid variable");
            write!(text, "\n# env-dep:{name}")?;
            if let Some(value) = cmd.get_env(name) {
                let value = value
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid environment value"))?;
                write!(
                    text,
                    "={}",
                    value
                        .replace('\\', "\\\\")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r")
                )?;
            }
            text.push('\n');
        }
        Ok(text)
    }
}
