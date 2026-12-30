//! Fingerprint exactly the products visible to this invocation.
//! Include indirect libraries that rustc can find on its dependency search path.

use crate::compiler::{BuildScriptOutputs, UnitHash};
use crate::workspace::PackageId;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

use cargo_util::ProcessBuilder;
use cargo_util_schemas::core::CrateType;

#[cfg(any(test, not(target_os = "linux")))]
use super::file_digest;
use super::macros::Macros;
use super::{
    BuildRunner, CompileMode, ContentHash, KeyHasher, Product, Unit, UnitCache, UnitIndex, snapshot,
};
use super::{native, runs};

const ADMISSION_DEPENDENCIES_DOMAIN: &str = "admission-dependencies-v1";
const LIBRARY_DEPENDENCIES_DOMAIN: &str = "library-dependencies-v1";
const MACRO_REVIEW: &str = "reviewed-v1";
const RUSTC_METADATA_DEPENDENCIES_DOMAIN: &str = "rustc-metadata-dependencies-v1";
const SCRIPT_DIRECTIVES_DOMAIN: &str = "script-directives-v1";

pub(super) fn producers<'a>(runner: &'a BuildRunner<'_, '_>, unit: &Unit) -> Option<Vec<&'a Unit>> {
    let mut seen = BTreeSet::new();
    let root = runner.bcx.unit_to_index[unit];
    let mut pending = Vec::from([unit]);
    let mut producers = Vec::new();
    while let Some(parent) = pending.pop() {
        for edge in runner.unit_deps(parent) {
            let dep = &edge.unit;
            if dep.mode.is_run_custom_build() && dep.pkg.package_id() != parent.pkg.package_id() {
                return None;
            }
            if !seen.insert(runner.bcx.unit_to_index[dep]) {
                continue;
            }
            if dep.mode.is_run_custom_build() {
                // The script has already executed. Its executable and build
                // dependencies are not linked into the consuming product.
                producers.push(dep);
                continue;
            }
            if dep.artifact.is_true() || dep.is_std {
                return None;
            }
            if dep.target.is_executable() && runner.bcx.unit_to_index[parent] == root {
                // A test only runs the programs of its package.
                continue;
            }
            if !dep.target.is_lib() {
                return None;
            }
            if dep.target.proc_macro() {
                // Expansion loads the finished host library. Publication
                // depends on what the library does in the compiler, which
                // can only be observed on this host.
                if dep.mode != CompileMode::Build
                    || !dep.kind.is_host()
                    || runner.bcx.rustc().host.as_str() != "x86_64-unknown-linux-gnu"
                {
                    return None;
                }
                producers.push(dep);
                continue;
            }
            if !provides_static_library(dep) {
                return None;
            }
            pending.push(dep);
            producers.push(dep);
        }
    }
    Some(producers)
}

/// Whether consumers only read the metadata or the rlib of a dependency.
///
/// rustc cannot load the other outputs of the same compilation, except for a
/// `dylib`, which it can select instead of the rlib.
fn provides_static_library(dep: &Unit) -> bool {
    if dep.mode.is_check() {
        return true;
    }
    let types = dep.target.rustc_crate_types();
    let is_rlib = |ty: &CrateType| matches!(ty, CrateType::Lib | CrateType::Rlib);
    types.iter().any(is_rlib)
        && (types.iter())
            .all(|ty| is_rlib(ty) || matches!(ty, CrateType::Cdylib | CrateType::Staticlib))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Consumption {
    /// The compilation is not linked. rustc reads the metadata of each
    /// dependency, which can be inside an rlib.
    Metadata,
    Objects,
}

pub(super) struct Inputs {
    consumption: Consumption,
    // A link or macro expansion cannot run against provisional evidence.
    required: BTreeSet<UnitIndex>,
    pub(super) producers: BTreeSet<UnitIndex>,
    macros: Macros,
    /// Package roots whose contents a registry or Git revision pins.
    immutable_sources: BTreeSet<PathBuf>,
    /// A declarative macro can make rustc look up a trimmed source name
    /// even in a compilation with no procedural macro observer.
    pub(super) trimmed_sources: BTreeSet<PathBuf>,
    /// Package roots of libraries that can change between builds.
    mutable_sources: BTreeSet<PathBuf>,
    /// Output directories of the build scripts of other packages, which only
    /// matter if the compiler reads one of their files.
    script_outputs: BTreeMap<PathBuf, Generated>,
    artifacts: BTreeMap<PathBuf, PathBuf>,
    generated: BTreeMap<PathBuf, Generated>,
    /// Known only after the build scripts of dependencies have run.
    pub(super) native: native::Directories,
}

pub(super) struct Snapshot {
    pub(super) digest: ContentHash,
    pub(super) macro_contract: Option<Box<super::macro_contract::Contract>>,
    pub(super) macro_inputs: Box<[(PackageId, ContentHash)]>,
    /// Compiled artifacts and generator directives for advisory admission.
    pub(super) compiled: Option<ContentHash>,
    /// Only files observed in completed script output trees. Paths are
    /// relative to the build directory, just like the artifact keys.
    pub(super) generated: BTreeMap<PathBuf, ContentHash>,
    native_trees: BTreeMap<PathBuf, runs::Tree>,
}

impl Snapshot {
    pub(super) fn generated_input(&self, build: &Path, relative: &Path) -> Option<&ContentHash> {
        if relative.to_str()?.contains(['\r', '\n', '\0']) {
            return None;
        }
        if let Some(digest) = super::verified_input(build, relative, &self.generated) {
            return Some(digest);
        }
        // Keep the original spelling in dep-info. Only the in-memory
        // lookup uses a sibling's name, and only in its producer's tree.
        for (root, tree) in &self.native_trees {
            let base = root.strip_prefix(build).ok()?;
            if let Ok(name) = relative.strip_prefix(base) {
                return self.generated.get(&base.join(tree.resolve(name)?));
            }
        }
        None
    }
}

struct Generated {
    outputs: Arc<Mutex<BuildScriptOutputs>>,
    unit: UnitHash,
    out_dir: PathBuf,
    native_package: Option<PackageId>,
}

impl Generated {
    fn new(runner: &BuildRunner<'_, '_>, dep: &Unit, out_dir: PathBuf) -> Self {
        Self {
            outputs: runner.build_script_outputs.clone(),
            unit: runner.get_run_build_script_metadata(dep),
            out_dir,
            native_package: runs::native_output_candidate(dep).then(|| dep.pkg.package_id()),
        }
    }

    // A different producer in the same graph can use a permanent folder.
    // Always fingerprint this producer according to its own selection.
    fn virtual_native(&self, cache: &UnitCache) -> bool {
        cache.virtual_paths.is_some()
            && self
                .native_package
                .is_some_and(|id| !cache.native_folders.selects(id))
    }

    /// The permanent folder, possibly private to this build.
    fn shared_folder(&self) -> Option<PathBuf> {
        let outputs = self.outputs.lock().unwrap();
        outputs.get(self.unit)?.shared_out_dir.clone()
    }

    /// Hash the effects of the script on the compiler. Metadata, warnings and
    /// watched files matter to Cargo and to other scripts.
    fn directives(&self, native: &native::Directories) -> Option<ContentHash> {
        // Consult Cargo's effective parsed effects, including overrides.
        // A links namespace by itself says nothing about native inputs.
        let outputs = self.outputs.lock().unwrap();
        let output = outputs.get(self.unit)?;
        // An argument can name any file, which dep-info would not list.
        if !output.linker_args.is_empty()
            || !(output.library_paths.iter()).all(|path| native.contains(path))
        {
            return None;
        }
        let mut hash = KeyHasher::new(SCRIPT_DIRECTIVES_DOMAIN);
        for cfg in &output.cfgs {
            hash.str_field("cfg", cfg);
        }
        for check in &output.check_cfgs {
            hash.str_field("check-cfg", check);
        }
        for (name, value) in &output.env {
            hash.str_field("env", name);
            hash.str_field("value", value);
        }
        for library in &output.library_links {
            hash.str_field("library", library);
        }
        Some(hash.finish_hash())
    }
}

impl Inputs {
    fn empty(consumption: Consumption) -> Self {
        Self {
            consumption,
            required: BTreeSet::new(),
            producers: BTreeSet::new(),
            macros: Macros::default(),
            immutable_sources: BTreeSet::new(),
            trimmed_sources: BTreeSet::new(),
            mutable_sources: BTreeSet::new(),
            script_outputs: BTreeMap::new(),
            artifacts: BTreeMap::new(),
            generated: BTreeMap::new(),
            native: native::Directories::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(producers: impl IntoIterator<Item = UnitIndex>) -> Self {
        let mut inputs = Self::empty(Consumption::Metadata);
        inputs.producers.extend(producers);
        inputs
    }

    pub(super) fn prepare(
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        product: Product,
    ) -> Option<Self> {
        let deps = producers(runner, unit)?;
        let consumption = if cfg!(unix) && !product.is_linked() {
            Consumption::Metadata
        } else {
            Consumption::Objects
        };
        let mut inputs = Self::empty(consumption);
        for dep in deps {
            // An rmeta doesn't name the private script files of its package,
            // except the source of a declared macro. The consumer's own script
            // and its actual compiler arguments are always checked. Real links
            // retain the complete closure.
            if consumption == Consumption::Metadata
                && dep.mode.is_run_custom_build()
                && dep.pkg != unit.pkg
            {
                let out_dir = runner.files().out_dir(dep);
                inputs
                    .script_outputs
                    .insert(out_dir.clone(), Generated::new(runner, dep, out_dir));
                continue;
            }
            // External path packages also have an absolute /cargo/deps
            // remap. A declarative macro has no procedural observer.
            if !dep.profile.trim_paths.is_none()
                && runner.bcx.gctx.virtual_paths.is_some()
                && let Some((_, target)) =
                    crate::compiler::trim_paths::dependency_remap(runner, dep)
            {
                let prefix = super::macros::remap_prefix(Path::new(&target))?;
                inputs.trimmed_sources.insert(prefix);
            }
            let source = dep.pkg.package_id().source_id();
            if source.is_registry() || source.is_git() {
                inputs.immutable_sources.insert(dep.pkg.root().to_owned());
            } else if dep.mode == CompileMode::Build || dep.mode.is_check() {
                inputs.mutable_sources.insert(dep.pkg.root().to_owned());
            }
            let index = runner.bcx.unit_to_index[dep];
            inputs.producers.insert(index);
            if consumption == Consumption::Objects
                || dep.target.proc_macro()
                || dep.mode.is_run_custom_build()
            {
                inputs.required.insert(index);
            }
            if dep.mode.is_run_custom_build() {
                let out_dir = runner.files().out_dir(dep);
                let relative = out_dir
                    .strip_prefix(runner.bcx.ws.build_dir().as_path_unlocked())
                    .ok()?
                    .to_owned();
                // Overrides have no executable edge and no authoritative
                // local stdout. Never accept a stale run in their place.
                if runner.unit_deps(dep).is_empty() {
                    return None;
                }
                let generated = Generated::new(runner, dep, out_dir);
                if inputs.generated.insert(relative, generated).is_some() {
                    return None;
                }
            } else if dep.target.proc_macro() {
                let outputs = runner.outputs(dep).ok()?;
                let mut libraries = outputs.iter().filter(|output| {
                    !matches!(
                        output.flavor,
                        crate::compiler::FileFlavor::DebugInfo
                            | crate::compiler::FileFlavor::Unremap
                    )
                });
                let path = &libraries.next()?.path;
                if path.extension()? != "so" || libraries.next().is_some() {
                    return None;
                }
                let relative = path
                    .strip_prefix(runner.bcx.ws.build_dir().as_path_unlocked())
                    .ok()?;
                inputs.macros.insert(dep.pkg.package_id(), path.clone());
                inputs.artifacts.insert(path.clone(), relative.to_owned());
            } else {
                use crate::compiler::FileFlavor;

                let outputs = runner.outputs(dep).ok()?;
                // Cargo passes the rlib if the dependency has other crate
                // types, because rustc then writes no separate metadata.
                let only_metadata =
                    consumption == Consumption::Metadata && runner.uses_metadata(unit, dep);
                if !only_metadata {
                    inputs.required.insert(index);
                }
                let mut libraries = (outputs.iter())
                    .filter(|output| match output.flavor {
                        FileFlavor::Rmeta => true,
                        FileFlavor::Linkable => !only_metadata,
                        _ => false,
                    })
                    .peekable();
                libraries.peek()?;
                for output in libraries {
                    let path = &output.path;
                    if !matches!(path.extension()?.to_str()?, "rmeta" | "rlib") {
                        return None;
                    }
                    let relative = path
                        .strip_prefix(runner.bcx.ws.build_dir().as_path_unlocked())
                        .ok()?;
                    inputs.artifacts.insert(path.clone(), relative.to_owned());
                }
            }
        }
        Some(inputs)
    }

    /// Keep a script's identity stable across private reruns and distinct
    /// from other producers of the same package and version.
    pub(super) fn native_locations(
        &self,
        outputs: &BuildScriptOutputs,
    ) -> BTreeMap<PathBuf, PathBuf> {
        if !self.generated.is_empty() || !self.macros.is_empty() {
            return BTreeMap::new();
        }
        self.script_outputs
            .iter()
            .filter_map(|(ordinary, script)| {
                Some((
                    outputs.get(script.unit)?.shared_out_dir.clone()?,
                    ordinary.clone(),
                ))
            })
            .collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.producers.is_empty()
    }

    pub(super) fn macros(&self) -> &Macros {
        &self.macros
    }

    pub(super) fn artifacts(&self) -> impl Iterator<Item = &Path> {
        self.artifacts.keys().map(PathBuf::as_path)
    }

    pub(super) fn immutable_sources(&self) -> impl Iterator<Item = &Path> {
        self.immutable_sources.iter().map(PathBuf::as_path)
    }

    pub(super) fn mutable_sources(&self) -> impl Iterator<Item = &Path> {
        self.mutable_sources.iter().map(PathBuf::as_path)
    }

    /// Resolve private locations only when building the final request, after
    /// producers have run. Keep ordering by the ordinary output path so the
    /// indexes used in macro evidence never depend on the private name.
    pub(super) fn resolve_private(&mut self, cache: &UnitCache) {
        for generated in self
            .generated
            .values_mut()
            .chain(self.script_outputs.values_mut())
        {
            if let Some(folder) = generated.shared_folder()
                && cache.folders.private_directory(&folder)
            {
                generated.out_dir = folder;
            }
        }
    }

    /// The order is the same in each worktree.
    pub(super) fn script_outputs(&self) -> impl Iterator<Item = &Path> {
        self.script_outputs
            .values()
            .map(|generated| generated.out_dir.as_path())
    }

    /// Complete output trees of build scripts, which the snapshot covers.
    pub(super) fn generated_trees(&self) -> impl Iterator<Item = &Path> {
        (self.generated.values()).map(|generated| generated.out_dir.as_path())
    }

    pub(super) fn empty_script_output(&self, unit: UnitHash, path: &Path) -> bool {
        self.generated.values().any(|output| {
            output.unit == unit
                && output.shared_folder().as_deref().unwrap_or(&output.out_dir) == path
        }) && path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            && path
                .read_dir()
                .is_ok_and(|mut files| files.next().is_none())
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.artifacts.contains_key(path)
    }

    /// Path ordering compares components, so an exact match and all its
    /// descendants form a contiguous range starting at the search key.
    fn artifacts_from(&self, path: &Path) -> impl Iterator<Item = &Path> {
        use std::ops::Bound::{Included, Unbounded};

        self.artifacts
            .range::<Path, _>((Included(path), Unbounded))
            .map(|(artifact, _)| artifact.as_path())
    }

    pub(super) fn is_artifact_or_ancestor(&self, path: &Path) -> bool {
        self.artifacts_from(path)
            .next()
            .is_some_and(|artifact| artifact.starts_with(path))
    }

    /// Direct externs have already been checked against the artifact map.
    /// Give each indirect search path a private view in the same order,
    /// including empty directories. No stale archive or shadow crate from
    /// the producer directory can affect a metadata-only request.
    pub(super) fn project(
        &self,
        cmd: &ProcessBuilder,
        scratch_parent: &Path,
    ) -> std::io::Result<Option<Projection>> {
        if self.consumption == Consumption::Objects || !cmd.get_args().any(|arg| arg == "-L") {
            return Ok(None);
        }
        #[cfg(not(unix))]
        {
            let _ = scratch_parent;
            unreachable!("metadata projections require Unix");
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir_in(scratch_parent)?;
            let mut args: Vec<_> = cmd.get_args().cloned().collect();
            for index in 1..args.len() {
                if args[index - 1] != "-L" {
                    continue;
                }
                let path = args[index].to_str().unwrap_or_default();
                if path.starts_with("native=") {
                    continue;
                }
                let Some(source) = path.strip_prefix("dependency=") else {
                    return Err(std::io::ErrorKind::InvalidInput.into());
                };
                let view = dir.path().join(index.to_string());
                std::fs::create_dir(&view)?;
                let source = Path::new(source);
                for path in self.artifacts_from(source) {
                    if path.parent() == Some(source) {
                        std::os::unix::fs::symlink(path, view.join(path.file_name().unwrap()))?;
                    } else if !path.starts_with(source) {
                        // Nested entries may precede a direct child. Only stop
                        // when we leave the source directory altogether.
                        break;
                    }
                }
                args[index] = "dependency=".into();
                args[index].push(view);
            }
            let mut command = cmd.clone();
            command.args_replace(&args);
            Ok(Some(Projection { command, dir }))
        }
    }

    fn hash_macro_inputs(&self, hash: &mut KeyHasher, virtual_layout: bool) {
        if !self.macros.is_empty() {
            // Older clients also published results they had not reviewed, and
            // ignored variables whose names occur in the standard library.
            hash.str_field("macro-inputs", MACRO_REVIEW);
            // Previous reviews accepted unrecorded links to covered files.
            hash.field("macro-source-spellings", b"");
            // Both layouts previously trusted missing remap roots without
            // checking that they were still absent on restoration.
            hash.field("macro-remap-roots", b"");
            // Earlier reviews assumed file contents covered metadata,
            // readlink and the existence of empty directories.
            hash.field(super::MACRO_PATHS, super::MACRO_PATH_POLICY);
            if virtual_layout {
                // Older virtual clients could follow an untracked remap
                // alias into an otherwise covered dependency tree.
                hash.field("virtual-macro-probes", b"");
            }
        }
    }

    pub(super) fn snapshot(&self, cache: &UnitCache) -> Option<Snapshot> {
        if !self
            .required
            .is_subset(&cache.pipeline.lock().unwrap().completed)
        {
            return None;
        }
        let mut hash = KeyHasher::new(match self.consumption {
            Consumption::Metadata => RUSTC_METADATA_DEPENDENCIES_DOMAIN,
            Consumption::Objects => LIBRARY_DEPENDENCIES_DOMAIN,
        });
        self.hash_macro_inputs(&mut hash, cache.virtual_paths.is_some());
        for path in &self.trimmed_sources {
            hash.field("trimmed-source-prefix", path.as_os_str().as_encoded_bytes());
        }
        // Match declarations against the same bytes as the dependency key.
        // Reopening a library here could see a different version.
        let mut libraries = Vec::new();
        let mut macro_inputs = Vec::new();
        for (path, relative) in &self.artifacts {
            let digest = cache.artifacts.digest(path, &cache.store.layout.root)?;
            hash.hash_field("artifact", relative.as_os_str().as_encoded_bytes(), digest);
            if !cache.macro_contracts.is_empty() && self.macros.contains(path) {
                libraries.push(digest);
            }
            if cache.history
                && let Some(package) = self.macros.package(path)
            {
                macro_inputs.push((package, digest));
            }
        }
        // Keep the ordinary request digest and its field order unchanged.
        let mut compiled = (!self.generated.is_empty()).then(|| {
            let mut prefix = KeyHasher::new(ADMISSION_DEPENDENCIES_DOMAIN);
            prefix.hash_field("compiled", b"", hash.checkpoint());
            prefix
        });
        let mut files = BTreeMap::new();
        let mut native_trees = BTreeMap::new();
        for (relative, generated) in &self.generated {
            // Frame each output tree, including empty ones, by producer.
            hash.field("out-dir", relative.as_os_str().as_encoded_bytes());
            let directives = generated.directives(&self.native)?;
            hash.hash_field("directives", b"", directives);
            if let Some(prefix) = &mut compiled {
                prefix.hash_field(
                    "directives",
                    relative.as_os_str().as_encoded_bytes(),
                    directives,
                );
            }
            let folder = generated.shared_folder();
            if let Some(folder) = &folder {
                // A shared tree has no complete local file map.
                compiled = None;
                hash.field("shared-out-dir", folder.as_os_str().as_encoded_bytes());
                if !cache.folders.is_private(folder) {
                    continue;
                }
                if *folder != generated.out_dir {
                    return None;
                }
            } else if generated.virtual_native(cache) {
                compiled = None;
                let tree =
                    runs::Tree::fingerprint(&generated.out_dir, &mut hash, |path, digest| {
                        files.insert(relative.join(path), digest);
                    })?;
                native_trees.insert(generated.out_dir.clone(), tree);
                continue;
            }
            let root = folder.as_deref().unwrap_or(&generated.out_dir);
            for (path, digest) in snapshot(root)? {
                hash.hash_field("generated", path.as_os_str().as_encoded_bytes(), digest);
                files.insert(relative.join(path), digest);
            }
        }
        // An rlib can see a foreign script's native search directory even
        // when it otherwise consumes only the dependency's metadata. Do
        // not expose that tree as generated Rust sources or macro evidence.
        let mut foreign = BTreeSet::new();
        if let Some(layout) = &cache.virtual_paths {
            for script in self.script_outputs.values() {
                if script.virtual_native(cache)
                    && self.native.needs_contents(&script.out_dir)
                    && script.shared_folder().is_none()
                {
                    compiled = None;
                    let base = script.out_dir.strip_prefix(layout.build()).ok()?;
                    hash.field("native-out-dir", base.as_os_str().as_encoded_bytes());
                    foreign.insert(script.out_dir.as_path());
                }
            }
        }
        self.native
            .hash_contents(&mut hash, &native_trees, &foreign)?;
        Some(Snapshot {
            digest: hash.finish_hash(),
            macro_contract: cache.macro_contracts.common(&self.macros, &libraries),
            macro_inputs: macro_inputs.into_boxed_slice(),
            compiled: compiled.map(KeyHasher::finish_hash),
            generated: files,
            native_trees,
        })
    }
}

pub(crate) struct Projection {
    pub(crate) command: ProcessBuilder,
    dir: tempfile::TempDir,
}

impl Projection {
    pub(crate) fn directory(&self) -> &Path {
        self.dir.path()
    }
}

/// Share the first verified read across consumers while the scheduler
/// protects the finished producer. An attempt restart ends that protection.
#[derive(Default)]
pub(super) struct Artifacts {
    #[cfg(target_os = "linux")]
    files: Mutex<BTreeMap<ContentHash, Arc<Artifact>>>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct Artifact {
    digest: OnceLock<Option<ContentHash>>,
}

impl Artifacts {
    pub(super) fn clear(&self) {
        #[cfg(target_os = "linux")]
        self.files.lock().unwrap().clear();
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn digest(&self, path: &Path, _storage: &Path) -> Option<ContentHash> {
        file_digest(path)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn digest(&self, path: &Path, storage: &Path) -> Option<ContentHash> {
        let (before, size) = super::file_identity::identity_with_size(path);
        self.digest_sample(path, storage, before, size)
    }

    #[cfg(target_os = "linux")]
    fn digest_sample(
        &self,
        path: &Path,
        storage: &Path,
        before: Option<ContentHash>,
        size: u64,
    ) -> Option<ContentHash> {
        use super::file_identity::identity;

        let Some(before) = before else {
            return read_artifact(std::fs::File::open(path).ok()?, size);
        };
        // Do not hold the map lock while hashing unrelated artifacts.
        let entry = self
            .files
            .lock()
            .unwrap()
            .entry(before)
            .or_default()
            .clone();
        *entry.digest.get_or_init(|| {
            let file = std::fs::File::open(path).ok()?;
            let mut memo = if super::file_identity::local_identity(path, &file) == Some(before) {
                super::memo::ArtifactMemo::open(storage.join(".artifacts"), before)
            } else {
                None
            };
            if let Some(hit) = memo.as_mut().and_then(super::memo::ArtifactMemo::read) {
                tracing::trace!("reused dependency artifact digest");
                return (identity(path)? == before).then_some(hit);
            }
            let digest = read_artifact(file, size)?;
            if let Some(memo) = memo
                && identity(path)? == before
            {
                let _ = memo.write(digest);
            }
            (identity(path)? == before).then_some(digest)
        })
    }
}

/// The size observed before opening the file is only a hint. Always read to EOF.
#[cfg(target_os = "linux")]
fn read_artifact(file: impl std::io::Read, size: u64) -> Option<ContentHash> {
    if let Some(mut buffer) = crate::shared_storage::store::large_read_buffer(size) {
        return super::digest_with_buffer(file, &mut buffer);
    }
    super::digest_with_buffer(file, &mut [0; 64 * 1024])
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn artifact_ancestor_matches_linear_search() {
        use std::os::unix::ffi::OsStrExt;

        let mut inputs = Inputs::empty(Consumption::Objects);
        let non_utf8 = Path::new(std::ffi::OsStr::from_bytes(b"/build/\xff"));
        let probes = [
            "/",
            "/build",
            "/build/dep",
            "/build/deps",
            "/build//deps/./",
            "/build/deps/../deps",
            "/build/deps/lib",
            "/build/deps/lib42.rlib",
            "/build/deps/lib42.rlib/child",
            "/build/deps-old",
            "/build/z",
            "build/deps",
        ];
        let check = |inputs: &Inputs| {
            for path in probes.iter().map(Path::new).chain([non_utf8]) {
                assert_eq!(
                    inputs.is_artifact_or_ancestor(path),
                    inputs.artifacts().any(|dep| dep.starts_with(path)),
                    "{path:?}"
                );
                assert!(
                    inputs
                        .artifacts_from(path)
                        .take_while(|dep| dep.starts_with(path))
                        .eq(inputs.artifacts().filter(|dep| dep.starts_with(path))),
                    "{path:?}"
                );
            }
        };
        check(&inputs);
        // A sibling can sort before descendants in byte order.
        for path in [PathBuf::from("/build/deps-old/a"), non_utf8.join("b")] {
            inputs.artifacts.insert(path, PathBuf::new());
        }
        check(&inputs);
        for i in 0..64 {
            let path = PathBuf::from(format!("/build/deps/lib{i}.rlib"));
            inputs.artifacts.insert(path, PathBuf::new());
        }
        check(&inputs);
    }

    #[test]
    fn macro_inputs_invalidate_old_physical_and_virtual_requests() {
        use crate::workspace::{PackageId, SourceId};
        let dir = tempfile::tempdir().unwrap();
        let source = SourceId::for_path(dir.path()).unwrap();
        let package = PackageId::new("probe".into(), semver::Version::new(1, 0, 0), source);
        let mut inputs = Inputs::empty(Consumption::Metadata);
        inputs.macros.insert(package, dir.path().join("probe.so"));
        let key = |inputs: &Inputs, virtual_layout| {
            let mut hash = KeyHasher::new(RUSTC_METADATA_DEPENDENCIES_DOMAIN);
            inputs.hash_macro_inputs(&mut hash, virtual_layout);
            hash.finish_hash()
        };
        for virtual_layout in [false, true] {
            let mut old = KeyHasher::new(RUSTC_METADATA_DEPENDENCIES_DOMAIN);
            old.str_field("macro-inputs", "reviewed-v1");
            old.field("macro-source-spellings", b"");
            old.field("macro-remap-roots", b"");
            if virtual_layout {
                old.field("virtual-macro-probes", b"");
            }
            assert_ne!(key(&inputs, virtual_layout), old.finish_hash());
        }
        assert_ne!(key(&inputs, true), key(&inputs, false));
    }

    #[test]
    fn search_projection_exposes_only_selected_artifacts_in_order() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("producer");
        fs::create_dir(&source).unwrap();
        let metadata = source.join("libdep.rmeta");
        fs::write(&metadata, "expected").unwrap();
        fs::write(source.join("libdep.rlib"), "archive").unwrap();
        fs::write(source.join("libshadow.rmeta"), "shadow").unwrap();
        // A nested artifact sorts before the direct child. Skip it without
        // stopping the search or exposing it in the parent view.
        let nested = source.join("child/libnested.rmeta");
        fs::create_dir(source.join("child")).unwrap();
        fs::write(&nested, "nested").unwrap();
        let inputs = Inputs {
            consumption: Consumption::Metadata,
            required: BTreeSet::new(),
            producers: BTreeSet::new(),
            macros: Macros::default(),
            immutable_sources: BTreeSet::new(),
            trimmed_sources: BTreeSet::new(),
            mutable_sources: BTreeSet::new(),
            script_outputs: BTreeMap::new(),
            generated: BTreeMap::new(),
            native: native::Directories::default(),
            artifacts: BTreeMap::from([
                (metadata, PathBuf::from("producer/libdep.rmeta")),
                (nested, PathBuf::from("producer/child/libnested.rmeta")),
            ]),
        };
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.arg("-L")
            .arg(format!("dependency={}", source.display()))
            .arg("-L")
            .arg(format!("dependency={}", root.path().display()));
        let view = inputs.project(&cmd, root.path()).unwrap().unwrap();
        let paths: Vec<_> = view
            .command
            .get_args()
            .filter_map(|arg| arg.to_str()?.strip_prefix("dependency=").map(PathBuf::from))
            .collect();
        assert_eq!(paths.len(), 2);
        assert_eq!(
            fs::read_to_string(paths[0].join("libdep.rmeta")).unwrap(),
            "expected"
        );
        assert_eq!(fs::read_dir(&paths[0]).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&paths[1]).unwrap().count(), 0);
        drop(view);
        assert!(!paths[0].exists());
        assert!(source.join("libdep.rlib").exists());
    }

    #[test]
    fn artifact_size_hint_never_limits_the_digest() {
        let mut bytes = vec![1; 256 * 1024 + 1];
        bytes[256 * 1024] = 2;
        let expected = ContentHash::of_bytes(&bytes);
        for size in [0, 128 * 1024, 128 * 1024 + 1, u64::MAX] {
            assert_eq!(read_artifact(bytes.as_slice(), size), Some(expected));
        }
    }

    #[test]
    fn recent_large_artifact_bypasses_both_digest_caches() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependency.rlib");
        let artifacts = Artifacts::default();
        for byte in [1, 2] {
            let bytes = vec![byte; 128 * 1024 + 1];
            fs::write(&path, &bytes).unwrap();
            let actual = artifacts.digest_sample(&path, temp.path(), None, bytes.len() as u64);
            assert_eq!(actual, Some(ContentHash::of_bytes(&bytes)));
            assert!(artifacts.files.lock().unwrap().is_empty());
            assert!(!temp.path().join(".artifacts").exists());
        }
    }

    #[test]
    fn retained_digest_checks_identity_and_checksum() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependency.rlib");
        fs::write(&path, vec![1; 128 * 1024 + 1]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let digest = || Artifacts::default().digest(&path, temp.path()).unwrap();
        let first = digest();
        assert_eq!(first, digest());
        if let Ok(records) = fs::read_dir(temp.path().join(".artifacts")) {
            for record in records {
                fs::write(record.unwrap().path(), [b'0'; 128]).unwrap();
            }
            assert_eq!(first, digest());
        }
        fs::write(&path, vec![2; 128 * 1024 + 1]).unwrap();
        assert_ne!(first, digest());
        assert_eq!(Some(digest()), file_digest(&path));
    }

    #[test]
    fn shared_digest_requires_unchanged_identity_and_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependency.rlib");
        fs::write(&path, "original").unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let artifacts = Artifacts::default();
        let first = artifacts.digest(&path, temp.path()).unwrap();
        assert_eq!(artifacts.digest(&path, temp.path()), Some(first));
        fs::write(&path, "replaced").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let edited = artifacts.digest(&path, temp.path()).unwrap();
        assert_ne!(edited, first);
        assert_eq!(Some(edited), file_digest(&path));
        let next = temp.path().join("next.rlib");
        fs::write(&next, "from-new").unwrap();
        fs::rename(next, &path).unwrap();
        assert_ne!(artifacts.digest(&path, temp.path()).unwrap(), edited);
        artifacts.clear();
        assert!(artifacts.files.lock().unwrap().is_empty());
        fs::remove_file(&path).unwrap();
        assert!(artifacts.digest(&path, temp.path()).is_none());
    }
}
