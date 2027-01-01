//! Prepare a complete replacement privately. A failed stage has no effects
//! on the output directory, diagnostics or translated dep-info.

use std::fmt::Write as _;
use tempfile::TempDir;

use super::*;

use crate::shared_storage::store::DirectPaths;

pub(crate) struct RestoredReceipt {
    digest: blake3::Hash,
    generated: runs::Generated,
}

impl RestoredReceipt {
    /// A full compiler hit can still contain unrelated external inputs.
    /// Only the verified run of this library can authorize their bytes.
    pub(crate) fn expected(&self, files: Option<&runs::Generated>) -> Option<blake3::Hash> {
        // Even unused generated files must not broaden the old eligibility.
        match files {
            None if self.generated.is_empty() => Some(self.digest),
            Some(files) if files == &self.generated => Some(self.digest),
            _ => None,
        }
    }
}

#[test]
fn restored_library_requires_exact_generated_inputs() {
    let digest = blake3::hash(b"library");
    let path = std::ffi::OsString::from("/out/private.rs");
    let hash = ContentHash::of_bytes(b"source");
    let files = runs::Generated::from([(path.clone(), hash)]);
    let mut receipt = RestoredReceipt {
        digest,
        generated: files.clone(),
    };
    assert_eq!(receipt.expected(None), None);
    assert_eq!(receipt.expected(Some(&files)), Some(digest));
    for alias in ["/other/private.rs", "/out/./private.rs", "/out//private.rs"] {
        receipt.generated = runs::Generated::from([(alias.into(), hash)]);
        assert_eq!(receipt.expected(Some(&files)), None);
    }
    receipt.generated.clear();
    assert_eq!(receipt.expected(Some(&files)), None);
    receipt
        .generated
        .insert(path, ContentHash::of_bytes(b"edited"));
    assert_eq!(receipt.expected(Some(&files)), None);
}

pub(crate) struct Staged<'a> {
    direct_paths: Option<DirectPaths<'a>>,
    pub(crate) entry: ContentHash,
    pub(crate) bytes: u64,
    pub(crate) metadata_only: bool,
    pub(super) local_registry: bool,
    /// Variables that the compiler reported in dep-info.
    pub(super) environment: BTreeSet<String>,
    /// Files outside the package that the compiler reported in dep-info.
    pub(super) external: Vec<CandidateFile>,
    pub(super) dir: TempDir,
    #[cfg(target_os = "linux")]
    retained: Option<retained::Retained>,
    raw: PathBuf,
    messages: Vec<String>,
}

impl Staged<'_> {
    pub(crate) fn install(
        self,
        output: &Path,
        dep_info: &Path,
        translate: impl FnOnce(&Path, &Path, Option<&DirectPaths<'_>>) -> CargoResult<()>,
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
        translate(&self.raw, &translated, self.direct_paths.as_ref())?;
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
    /// Only a complete restore can reproduce a local Build receipt.
    /// A staged hit alone is insufficient until installation and comparison.
    pub(crate) fn local_receipt(&self, staged: &Staged<'_>) -> Option<RestoredReceipt> {
        #[cfg(target_os = "linux")]
        if self.recipe.registry
            && matches!(self.recipe.product, Product::Library | Product::BuildScript)
            && !self.recipe.cache.verifying()
            && self.local_turn.is_none()
            && !self.retained_debug
            && staged.retained.is_none()
            && !staged.metadata_only
            && (staged.external.is_empty() || self.recipe.product == Product::Library)
        {
            let digest = authorship::read(&self.recipe.cache.store.layout.root, staged.entry)?;
            let generated = runs::generated_files(staged.external.iter().map(|input| {
                let (RootedPath::Absolute(bytes), InputDigest::Blake3(hash)) =
                    (&input.path, &input.digest)
                else {
                    return None;
                };
                Some((paths::bytes2path(bytes).ok()?.into_os_string(), *hash))
            }))?;
            return Some(RestoredReceipt { digest, generated });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = staged;
        None
    }

    pub(crate) fn stage(
        &self,
        cmd: &ProcessBuilder,
        dep_info: &Path,
        measurement: Option<&report::Measurement>,
    ) -> CargoResult<Restore<Staged<'_>>> {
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
        let mut direct_paths = None;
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
                None => {
                    let (len, paths) = store.populate_output(file, &dst)?;
                    if recipe.registry {
                        direct_paths = paths;
                    }
                    len
                }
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
            direct_paths,
            entry,
            bytes,
            metadata_only,
            local_registry: key != recipe.key,
            environment: manifest.env.iter().map(|env| env.name.clone()).collect(),
            // As in dep_info, skip already validated absent probes. An
            // immutable linker input of a build-script executable is also
            // independent of the compiler's source dependencies.
            external: (manifest.inputs.into_iter())
                .filter(|input| {
                    if recipe.product == Product::BuildScript
                        && matches!(input.path, RootedPath::Absolute(_))
                        && matches!(input.digest, InputDigest::Immutable(_))
                    {
                        return false;
                    }
                    !matches!(
                        input.digest,
                        InputDigest::Absent
                            | InputDigest::MacroPath {
                                input: MacroInput::PathOnly | MacroInput::Immutable(_),
                                ..
                            }
                    )
                })
                .filter(|input| matches!(input.path, RootedPath::Cwd(_) | RootedPath::Absolute(_)))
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

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
#[test]
fn restored_registry_paths_preserve_dep_info() -> CargoResult<()> {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let pkg = root.join("pkg");
    let build = pkg.join("build");
    fs::create_dir_all(&build)?;
    fs::write(root.join("outside"), "outside")?;
    fs::write(build.join("generated"), "generated")?;
    let store = Store::open(&root.join("objects"))?;
    let hash = ContentHash::of_bytes(b"inside");
    store.store_buffer(hash, b"inside")?;
    let file = StoredFile {
        hash,
        mode: Some(0o644),
    };
    let leaf = pkg.join("leaf");
    let (_, paths) = store.populate_output(&file, &leaf)?;
    let Some(paths) = paths else {
        // A portable open (including unavailable procfs) supplies no proof.
        return Ok(());
    };
    assert!(paths.is_direct(&leaf));
    symlink("..", pkg.join("parent"))?;
    symlink("leaf", pkg.join("alias"))?;
    let raw = root.join("raw.d");
    let encoded = root.join("encoded");
    let translate = |direct| -> CargoResult<_> {
        let names = fingerprint::translate_dep_info(
            &raw,
            &encoded,
            &pkg,
            &pkg,
            &build,
            &root,
            &ProcessBuilder::new("rustc"),
            false,
            None,
            &Default::default(),
            direct,
            false,
        )?;
        Ok((fs::read(&encoded)?, names))
    };
    for name in [
        "leaf",
        "alias",
        "parent/outside",
        "build/generated",
        "build/../leaf",
        "missing",
    ] {
        assert_eq!(
            paths.is_direct(&pkg.join(name)),
            matches!(name, "leaf" | "build/generated")
        );
        fs::write(&raw, format!("out: {name}\n# env-dep:TRACKED=value\n"))?;
        assert_eq!(translate(Some(&paths))?, translate(None)?);
    }
    fs::remove_file(&leaf)?;
    symlink("../outside", &leaf)?;
    assert!(!paths.is_direct(&leaf));
    fs::write(&raw, "out: leaf\n")?;
    assert_eq!(translate(Some(&paths))?, translate(None)?);
    Ok(())
}
