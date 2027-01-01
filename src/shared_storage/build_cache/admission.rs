//! Admission hints for non-portable links and incremental edits.
//!
//! A generator can embed its worktree in every executable. After an
//! actual rejection, avoid observing the same expensive native link when
//! the same inputs differ only by the spelling of local roots.
//!
//! After a miss a recent private edit can instead trigger a fresh
//! capture. Neither kind of hint authorizes reuse or changes the
//! compiler command.

use super::relocation::{Relocation, Role};
use super::*;
use std::io::{Read as _, Write as _};
use std::time::Duration;

const DOMAIN: &str = "rustc-embedded-resource-v1";
const EDIT_SETTINGS_DOMAIN: &str = "rustc-edit-settings-v1";
const DEMAND_DOMAIN: &str = "rustc-edit-demand-v1";
const EDIT_EXTENSION: &str = "edit-v1";
const HINTS: &str = ".rustc-embedded-v1";
const DEMAND: &str = ".rustc-edit-demand-v1";
const MAX_RESOURCES: usize = 8;
const MAX_RESOURCE: u64 = 64 * 1024;
// A resource can mention the worktree incidentally, and demand for an
// edit can be transient. Never refresh a hint just because it matched.
const RETRY_AFTER: Duration = Duration::from_secs(300);

fn edit_target(unit: &Unit) -> bool {
    unit.is_local()
        && match unit.mode {
            CompileMode::Build | CompileMode::Test => true,
            CompileMode::Check { test: false } => unit.target.is_bin(),
            _ => false,
        }
}

impl UnitCache {
    /// Find development roots with no consumers, including artifact users.
    /// Traverse the edges once even with many test and example targets.
    pub(super) fn edit_roots(runner: &BuildRunner<'_, '_>) -> BTreeSet<UnitIndex> {
        let bcx = runner.bcx;
        if bcx.build_config.force_rebuild || bcx.build_config.export_dir.is_some() {
            return BTreeSet::new();
        }
        let mut roots: BTreeSet<_> = bcx
            .roots
            .iter()
            .filter(|unit| {
                edit_target(unit)
                    && unit.profile.incremental
                    && unit.profile.opt_level.as_str() == "0"
                    && bcx.ws.is_member(&unit.pkg)
            })
            .map(|unit| bcx.unit_to_index[unit])
            .collect();
        if !roots.is_empty() {
            for dep in bcx.unit_graph.values().flatten() {
                roots.remove(&bcx.unit_to_index[&dep.unit]);
            }
        }
        roots
    }

    /// Publication options apply to compilations, not fresh units.
    pub(crate) fn warn_private_edit(
        &self,
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> CargoResult<()> {
        if (self.publish_edits == Some(true) || self.publication_wait.is_some())
            // A previously private root may now have a consumer, such as
            // an integration test depending on a binary.
            && edit_target(unit)
            && self.includes_check_unit(runner, unit)
            && EditRecord::read(&runner.files().fingerprint_file_path(unit, "dep-"))
                .is_some_and(|record| record.outcome == EditOutcome::Private)
        {
            let threshold = if unit.mode.is_check() && !self.check.minimum.is_zero() {
                ". To share even short checks, also set `build-cache.check-min-ms = 0`"
            } else {
                ""
            };
            runner.bcx.gctx.shell().warn(format!(
                "the private edit to `{}` is fresh and will not be published. \
                 To retry publication, first run `cargo clean -p {}` with the same \
                 --target, --profile and --target-dir options as the build or check{threshold}",
                unit.target.name(),
                unit.pkg.name()
            ))?;
        }
        Ok(())
    }
}

/// Keep the last successful result separate from the diagnostic table,
/// which can be empty after an install into a new Cargo home. Match the
/// translated dep-info to ignore old hints after other kinds of builds.
#[derive(serde::Serialize, serde::Deserialize)]
struct EditRecord {
    settings: ContentHash,
    inputs: ContentHash,
    outcome: EditOutcome,
    stamp: (i64, u32),
}

impl EditRecord {
    fn stamp(dep_info: &Path) -> CargoResult<(i64, u32)> {
        let time = paths::mtime(dep_info)?;
        Ok((time.unix_seconds(), time.nanoseconds()))
    }

    fn read(dep_info: &Path) -> Option<Self> {
        let bytes =
            super::super::read_limited(&dep_info.with_added_extension(EDIT_EXTENSION), 512).ok()?;
        let record: Self = serde_json::from_slice(&bytes).ok()?;
        (record.stamp == Self::stamp(dep_info).ok()?).then_some(record)
    }
}

/// Only a deliberate private build should create new demand or prompt
/// the user to clean a fresh unit when explicitly requesting publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum EditOutcome {
    /// Installed, stored locally or submitted. Submission does not guarantee persistence.
    Accepted,
    Private,
    Rejected,
}

enum EditPolicy {
    Publish,
    Private,
    OnRepeat(PathBuf),
}

pub(crate) struct EditHint {
    dep_info: PathBuf,
    settings: ContentHash,
    inputs: ContentHash,
    policy: EditPolicy,
    outcome: EditOutcome,
    had_baseline: bool,
}

impl EditHint {
    pub(crate) fn into_private(mut self) -> Self {
        self.outcome = EditOutcome::Private;
        self
    }

    /// Only keep a rejected result if this target already had a baseline.
    /// Record the local result without creating or refreshing demand.
    pub(crate) fn rejected(mut self) -> Option<Self> {
        if !self.had_baseline {
            return None;
        }
        self.outcome = EditOutcome::Rejected;
        Some(self)
    }

    /// Called after the local unit and fingerprint have succeeded. A
    /// rejected capture updates only an existing baseline, never its demand slot.
    pub(crate) fn remember(&self) {
        if let Err(error) = self.write() {
            tracing::trace!(%error, "could not remember incremental result");
        }
    }

    fn demand_key(&self) -> ContentHash {
        let mut hash = KeyHasher::new(DEMAND_DOMAIN);
        hash.hash_field("settings", b"", self.settings);
        hash.hash_field("inputs", b"", self.inputs);
        hash.finish_hash()
    }

    fn write(&self) -> CargoResult<()> {
        let record = EditRecord {
            settings: self.settings,
            inputs: self.inputs,
            outcome: self.outcome,
            stamp: EditRecord::stamp(&self.dep_info)?,
        };
        let mut temp = tempfile::NamedTempFile::new_in(self.dep_info.parent().unwrap())?;
        temp.write_all(&serde_json::to_vec(&record)?)?;
        temp.persist(self.dep_info.with_added_extension(EDIT_EXTENSION))?;
        if self.outcome == EditOutcome::Private
            && let EditPolicy::OnRepeat(directory) = &self.policy
        {
            remember(directory, self.demand_key())?;
        }
        Ok(())
    }

    /// Check the translated dep-info before the compiler can replace it.
    /// Only a successful local build with the same settings counts.
    fn previous(&self) -> Option<EditRecord> {
        EditRecord::read(&self.dep_info).filter(|record| record.settings == self.settings)
    }

    pub(crate) fn previously_embedded(mut self) -> Option<Self> {
        self.had_baseline = self.previous().is_some();
        self.rejected()
    }

    /// An identical rebuild normally deserves capture, unless the
    /// previous result stayed local. In that case apply the same
    /// policy again, for example when undoing a compiler error.
    pub(crate) fn private_edit(&mut self, miss: Miss) -> bool {
        let previous = self.previous();
        self.had_baseline = previous.is_some();
        if matches!(self.policy, EditPolicy::Publish)
            || !can_suppress(miss)
            || matches!(miss, Miss::EmptyIndex)
            || previous.is_none_or(|record| {
                record.outcome == EditOutcome::Accepted && self.inputs == record.inputs
            })
        {
            return false;
        }
        if let EditPolicy::OnRepeat(directory) = &self.policy {
            let key = self.demand_key();
            return recent(&slot(directory, key)) != Some(key);
        }
        true
    }
}

impl Request {
    pub(crate) fn edit_hint(&self, cmd: &ProcessBuilder, dep_info: &Path) -> Option<EditHint> {
        let recipe = &self.recipe;
        if recipe.unpacked
            || !recipe
                .cache
                .edit_roots
                .as_ref()?
                .get()?
                .contains(&recipe.unit)
        {
            return None;
        }
        let tier = recipe.cache.persistence.as_ref();
        match recipe.product {
            Product::Executable if recipe.observes_link() => {}
            // Built-in checks have no link observation to save. Provider
            // checks with a duration threshold must still time the compiler.
            Product::Metadata if tier.is_some() && self.minimum_duration().is_zero() => {}
            _ => return None,
        }
        // Compute settings separately from the request's cumulative prefix
        // digests. A changed dependency must not hide a simultaneous change
        // in compiler options, linker or environment.
        let mut hash = KeyHasher::new(EDIT_SETTINGS_DOMAIN);
        // Switching to a provider can leave all compiler inputs unchanged.
        // Keep local baselines and repeat demand out of provider decisions.
        if tier.is_none() {
            hash.field("built-in", b"");
        }
        hash.hash_field("index", b"", recipe.key.as_hash());
        hash.hash_field("compiler", b"", self.components.compiler);
        hash_arguments(&mut hash, cmd, recipe)?;
        if recipe.product.is_linked() {
            hash_linker(&mut hash, cmd, recipe)?;
        }
        recipe.hash_compiler_environment(&mut hash, cmd)?;
        for name in &recipe.outputs {
            hash.field("output", name.as_os_str().as_encoded_bytes());
        }
        Some(EditHint {
            dep_info: dep_info.to_owned(),
            outcome: EditOutcome::Accepted,
            had_baseline: false,
            settings: hash.finish_hash(),
            inputs: self.digest,
            policy: if tier.is_some_and(|tier| !tier.writable())
                || recipe.cache.verifying()
                || recipe.cache.publication_wait.is_some()
            {
                EditPolicy::Publish
            } else {
                match recipe.cache.publish_edits {
                    Some(true) => EditPolicy::Publish,
                    Some(false) => EditPolicy::Private,
                    None => EditPolicy::OnRepeat(recipe.storage().join(DEMAND)),
                }
            },
        })
    }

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
        remember(&self.recipe.storage().join(HINTS), key)
    }

    pub(crate) fn previously_embedded(&self, cmd: &ProcessBuilder, miss: Miss) -> bool {
        can_suppress(miss)
            && self.embedding_key(cmd, None).is_some_and(|key| {
                recent(&slot(&self.recipe.storage().join(HINTS), key)) == Some(key)
            })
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
            | Miss::RebuildUnavailable
            | Miss::VerifyConsumer
            | Miss::Pipelined
    )
}

fn remember(directory: &Path, key: ContentHash) -> CargoResult<()> {
    fs::create_dir_all(directory)?;
    super::super::check_directory(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(key.to_hex().as_str().as_bytes())?;
    file.persist(slot(directory, key))?;
    Ok(())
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
fn slot(directory: &Path, key: ContentHash) -> PathBuf {
    directory.join(&key.to_hex().as_str()[..3])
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
    fn edit_hints_are_local_and_preserve_repairs() {
        let root = tempfile::tempdir().unwrap();
        let original = ContentHash::of_bytes(b"original");
        let changed = ContentHash::of_bytes(b"changed");
        let mut hint = EditHint {
            dep_info: root.path().join("dep-app"),
            outcome: EditOutcome::Accepted,
            had_baseline: false,
            settings: original,
            inputs: original,
            policy: EditPolicy::Private,
        };
        assert!(hint.write().is_err());
        fs::write(&hint.dep_info, b"dep-info").unwrap();
        let path = hint.dep_info.with_added_extension(EDIT_EXTENSION);
        assert!(!hint.private_edit(Miss::SourceMismatch));
        assert!(!hint.had_baseline);
        hint.write().unwrap();
        assert!(!hint.private_edit(Miss::SourceMismatch));
        assert!(hint.had_baseline);
        hint.inputs = changed;
        for miss in [
            Miss::SourceMismatch,
            Miss::RequestMismatch,
            Miss::DependencyMismatch,
            Miss::EnvironmentMismatch,
        ] {
            assert!(hint.private_edit(miss));
        }
        for miss in [
            Miss::ManifestUnavailable,
            Miss::StageError,
            Miss::EmptyIndex,
            Miss::ChangedInputs,
            Miss::Pipelined,
            Miss::RebuildDiffers,
            Miss::RebuildUnavailable,
            Miss::VerifyConsumer,
        ] {
            assert!(!hint.private_edit(miss));
        }
        hint.settings = changed;
        assert!(!hint.private_edit(Miss::DependencyMismatch));
        assert!(!hint.had_baseline);
        hint.settings = original;
        hint.policy = EditPolicy::Publish;
        assert!(!hint.private_edit(Miss::SourceMismatch));
        hint.policy = EditPolicy::Private;
        let mut record = EditRecord::read(&hint.dep_info).unwrap();
        assert_eq!(record.outcome, EditOutcome::Accepted);
        record.stamp.0 -= 1;
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(!hint.private_edit(Miss::SourceMismatch));
        fs::write(&path, b"damaged").unwrap();
        assert!(!hint.private_edit(Miss::DependencyMismatch));
        #[cfg(unix)]
        {
            let mut hint = hint.into_private();
            hint.write().unwrap();
            assert_eq!(
                EditRecord::read(&hint.dep_info).unwrap().outcome,
                EditOutcome::Private
            );
            assert!(hint.private_edit(Miss::SourceMismatch));
            hint.inputs = original;
            assert!(hint.private_edit(Miss::DependencyMismatch));
            let target = root.path().join("target");
            fs::rename(&path, &target).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(!hint.private_edit(Miss::DependencyMismatch));
        }
    }

    #[test]
    fn repeated_edits_only_retry_capture_after_a_recent_success_in_this_home() {
        let root = tempfile::tempdir().unwrap();
        let demand = root.path().join(DEMAND);
        let original = ContentHash::of_bytes(b"original");
        let changed = ContentHash::of_bytes(b"changed");
        let hint = |name: &str| {
            let dep_info = root.path().join(name);
            fs::write(&dep_info, b"dep-info").unwrap();
            let mut edit = EditHint {
                dep_info,
                settings: original,
                inputs: original,
                outcome: EditOutcome::Accepted,
                had_baseline: false,
                policy: EditPolicy::OnRepeat(demand.clone()),
            };
            edit.write().unwrap();
            edit.inputs = changed;
            edit
        };
        let mut first = hint("first").into_private();
        let mut second = hint("second");
        let path = slot(&demand, first.demand_key());
        assert!(!demand.exists());
        // A failed or still-running compilation has no effect.
        assert!(second.private_edit(Miss::SourceMismatch));
        first.write().unwrap();
        assert!(!first.private_edit(Miss::SourceMismatch));
        assert!(!second.private_edit(Miss::SourceMismatch));
        assert!(!second.private_edit(Miss::ManifestUnavailable));
        assert!(second.had_baseline);
        second.policy = EditPolicy::OnRepeat(root.path().join("elsewhere"));
        assert!(second.private_edit(Miss::SourceMismatch));
        second.policy = EditPolicy::Private;
        assert!(second.private_edit(Miss::SourceMismatch));
        second.policy = EditPolicy::OnRepeat(demand.clone());
        let expired = std::time::SystemTime::now() - RETRY_AFTER - Duration::from_secs(1);
        filetime::set_file_mtime(&path, expired.into()).unwrap();
        assert!(first.private_edit(Miss::SourceMismatch));
        assert!(second.private_edit(Miss::SourceMismatch));
        // An observed retry that could not be published is still local.
        // It cannot manufacture new demand for itself.
        let mut rejected = second.rejected().unwrap();
        rejected.write().unwrap();
        assert_eq!(recent(&path), None);
        assert_eq!(
            EditRecord::read(&rejected.dep_info).unwrap().outcome,
            EditOutcome::Rejected
        );
        assert!(rejected.private_edit(Miss::SourceMismatch));
        let mut second = hint("third");
        // A collision in the bounded table can lose a signal.
        fs::write(&path, original.to_hex().as_str()).unwrap();
        assert!(second.private_edit(Miss::SourceMismatch));
    }

    #[test]
    fn repair_and_verification_override_admission() {
        for miss in [
            Miss::ManifestUnavailable,
            Miss::StageError,
            Miss::ChangedInputs,
            Miss::RebuildDiffers,
            Miss::RebuildUnavailable,
            Miss::VerifyConsumer,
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
        let path = slot(&dir.path().join(HINTS), key);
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
