//! Cargo owns physical locations. Build programs see stable names. A
//! materialized input can have a third path, private to the launcher.
//! Translate only typed paths, never text inside arguments or user data.

#[cfg(target_os = "linux")]
mod artifact;
#[cfg(target_os = "linux")]
mod bundle;
#[cfg(target_os = "linux")]
mod cleanup;
#[cfg(target_os = "linux")]
mod generation;
#[cfg(target_os = "linux")]
mod graph;
#[cfg(target_os = "linux")]
mod inputs;
#[cfg(target_os = "linux")]
mod launch;
mod library;
mod library_syntax;
pub(crate) use library::LibraryInputs;
#[cfg(target_os = "linux")]
mod proof;
#[cfg(target_os = "linux")]
mod relative;
#[cfg(target_os = "linux")]
mod restricted;
#[cfg(target_os = "linux")]
mod runtime;
#[cfg(target_os = "linux")]
mod selection;
#[cfg(target_os = "linux")]
pub use selection::VirtualSelection;

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

use crate::{CargoResult, GlobalContext};
use serde::{Deserialize, Serialize};

pub(crate) const NESTED_SCRIPT: &str = "__CARGO_VIRTUAL_NESTED_SCRIPT";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Role {
    Source,
    Build,
    Target,
    Registry,
    Git,
    Generated,
    Native,
    Toolchain,
    Temporary,
    Input,
}

#[cfg(target_os = "linux")]
impl Role {
    fn directory(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Build => "build",
            Self::Target => "target",
            Self::Registry => "registry",
            Self::Git => "git",
            Self::Generated => "generated",
            Self::Native => "native-out",
            Self::Toolchain => "toolchain",
            Self::Temporary => "tmp",
            Self::Input => "dependencies",
        }
    }
}

/// Only external inputs can opt out of ordinary capture. Neither live
/// files nor a trusted installation have a portable content ID until export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum InputPolicy {
    #[default]
    Snapshot,
    Live,
    Immutable,
}

/// The CLI can hand a live session's argv directly to the namespace launcher.
/// Saved-layout checks must run in Cargo inside the new namespace.
pub enum VirtualSession {
    Checked,
    Program(Vec<std::ffi::OsString>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Mount {
    #[serde(default)]
    policy: InputPolicy,
    role: Role,
    logical: PathBuf,
    host: PathBuf,
    /// Declared location of a pinned input. It can be absent on this host.
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backing: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<String>,
}

impl Mount {
    fn origin(&self) -> &Path {
        self.origin.as_deref().unwrap_or(&self.host)
    }

    fn source(&self) -> &Path {
        self.backing.as_deref().unwrap_or(&self.host)
    }

    fn is_source(&self) -> bool {
        matches!(self.role, Role::Source | Role::Input)
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Preparation {
    pub(crate) work: crate::shared_storage::analysis::SnapshotWork,
    pub(crate) capture_us: u64,
    pub(crate) projection_us: u64,
    pub(crate) reused: usize,
    pub(crate) files: usize,
    pub(crate) bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct HostPolicy {
    #[serde(default)]
    clean_home: bool,
    inputs: Vec<PathBuf>,
    pass_env: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct VirtualPaths {
    root: PathBuf,
    entries: Vec<Mount>,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relative: Option<relative::Relative>,
    seed_budget: Option<u64>,
    #[serde(default)]
    pub(crate) output_env: bool,
    restricted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_policy: Option<HostPolicy>,
    setup_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch: Option<crate::shared_storage::layout_history::Launch>,
    #[serde(skip)]
    entry_us: u64,
    #[serde(default)]
    preparation: Preparation,
    #[serde(default)]
    session_reused: bool,
    #[cfg(target_os = "linux")]
    #[serde(default)]
    discover: bool,
    options_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bundle: Option<String>,
    #[serde(skip)]
    host_locations: std::sync::OnceLock<Vec<PathBuf>>,
    #[serde(skip)]
    libraries: library::PrivateLibraries,
    /// Re-established on entry from the mounted generation, independent of
    /// both the descriptor and per-command accounting.
    #[serde(skip)]
    private_source: bool,
}

fn translate(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    // .. at a bind mount can cross into an unrelated host directory.
    // Leave ambiguous paths untouched. Dependency resolution below handles
    // parent components relative to the *original* manifest instead.
    if rest.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    Some(if rest.as_os_str().is_empty() {
        to.to_owned()
    } else {
        to.join(rest)
    })
}

impl VirtualPaths {
    fn find(&self, role: Role) -> Option<&Mount> {
        self.entries.iter().find(|m| m.role == role)
    }

    fn path(&self, role: Role) -> &Path {
        &self.find(role).expect("validated virtual layout").logical
    }

    pub(crate) fn source(&self) -> &Path {
        self.path(Role::Source)
    }

    pub(crate) fn build(&self) -> &Path {
        self.path(Role::Build)
    }

    pub(crate) fn target(&self) -> &Path {
        self.find(Role::Target)
            .map_or_else(|| self.build(), |m| &m.logical)
    }

    /// Return the actual source of the read-only sysroot mount. Its name
    /// inside a namespace is stable across compiler upgrades.
    pub(crate) fn toolchain_mount(&self) -> Option<(&Path, &Path)> {
        let mount = self.find(Role::Toolchain)?;
        Some((&mount.logical, mount.source()))
    }

    pub(crate) fn registry(&self) -> &Path {
        self.path(Role::Registry)
    }

    pub(crate) fn git(&self) -> &Path {
        self.path(Role::Git)
    }

    pub(crate) fn generated(&self) -> &Path {
        self.path(Role::Generated)
    }

    pub(crate) fn native(&self) -> Option<&Path> {
        self.find(Role::Native).map(|m| m.logical.as_path())
    }

    /// Translate before following symlinks. For example, build/debug can
    /// be an absolute symlink to a host SSD outside the build mount.
    pub(crate) fn durable_build_path(&self, path: &Path) -> Option<PathBuf> {
        let host = translate(path, self.build(), &self.find(Role::Build)?.host)?;
        let canonical = host.canonicalize().ok()?;
        if canonical.starts_with(&self.root)
            || canonical.starts_with("/proc")
            || !same_file::is_same_file(path, &canonical).ok()?
        {
            return None;
        }
        Some(canonical)
    }

    pub(crate) fn temporary(&self) -> &Path {
        self.path(Role::Temporary)
    }

    pub(crate) fn stats(&self) -> crate::shared_storage::analysis::LayoutStats {
        use crate::shared_storage::analysis::LayoutMode;
        crate::shared_storage::analysis::LayoutStats {
            mode: Some(if self.restricted {
                LayoutMode::Restricted
            } else if self
                .find(Role::Source)
                .is_some_and(|m| m.snapshot.is_some())
            {
                LayoutMode::Snapshot
            } else {
                LayoutMode::Live
            }),
            work: self.preparation.work,
            setup_us: self.setup_us,
            entry_us: self.entry_us,
            lifecycle_file: self.launch.as_ref().map(|l| l.file.clone()),
            session_reused: self.session_reused,
            snapshots: self.snapshots().count(),
            capture_us: self.preparation.capture_us,
            projection_us: self.preparation.projection_us,
            reused: self.preparation.reused,
            files: self.preparation.files,
            bytes: self.preparation.bytes,
        }
    }

    pub(crate) fn seed_budget(&self) -> Option<u64> {
        self.seed_budget
    }

    #[cfg(target_os = "linux")]
    fn cache_probes(&self) -> bool {
        !self.restricted && self.bundle.is_none()
    }

    /// A layout may supply its own sysroot or a portable bundle. Only a
    /// direct bind of the compiler's original immutable sysroot is eligible
    /// for the host compiler memo.
    #[cfg(target_os = "linux")]
    pub(crate) fn probe_toolchain(&self, physical: &Path) -> Option<&Path> {
        let mount = self.find(Role::Toolchain)?;
        if !self.cache_probes()
            || mount.host != physical
            || !same_file::is_same_file(physical, &mount.logical).ok()?
        {
            return None;
        }
        Some(&mount.logical)
    }

    pub(crate) fn mounts(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.entries
            .iter()
            .filter(|m| m.role != Role::Temporary)
            .map(|m| (m.logical.as_path(), m.host.as_path()))
    }

    /// Check the physical spelling, its canonical alias and any staging
    /// directory. System sysroots can be broad prefixes such as /usr and
    /// are identified separately as part of the compiler cache key.
    pub(crate) fn host_locations(&self) -> &[PathBuf] {
        self.host_locations.get_or_init(|| {
            let mut roots = std::collections::BTreeSet::new();
            for m in self.entries.iter().filter(|m| m.role != Role::Toolchain) {
                for path in [m.host.as_path(), m.source(), m.origin()] {
                    if roots.insert(path.to_owned())
                        && let Ok(real) = path.canonicalize()
                    {
                        roots.insert(real);
                    }
                }
            }
            roots.into_iter().collect()
        })
    }

    pub(crate) fn immutable_source(&self, path: &Path) -> bool {
        self.entries
            .iter()
            .any(|m| m.is_source() && m.snapshot.is_some() && path.starts_with(&m.logical))
    }

    pub(crate) fn mapped_source(&self, path: &Path) -> bool {
        self.entries.iter().any(|m| {
            (m.is_source() || matches!(m.role, Role::Registry | Role::Git))
                && path.starts_with(&m.logical)
        })
    }

    /// Include topology in compiler identity. Contents change on an edit and
    /// belong to freshness checks, not the name of the incremental directory.
    pub(crate) fn hash_layout(&self, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        // Earlier entries did not inspect encoded paths or ELF sections.
        "cargo-virtual-paths-v3".hash(h);
        self.root.hash(h);
        self.restricted.hash(h);
        if let Some(policy) = &self.host_policy {
            policy.hash(h);
        }
        for m in &self.entries {
            m.logical.hash(h);
            m.snapshot.is_some().hash(h);
            if m.policy != InputPolicy::Snapshot {
                m.policy.hash(h);
            }
            self.sibling(m).hash(h);
        }
    }

    pub(crate) fn snapshots(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.entries
            .iter()
            .filter_map(|m| Some((m.logical.as_path(), m.snapshot.as_deref()?)))
            .chain(
                self.bundle
                    .as_deref()
                    .map(|id| (self.path(Role::Toolchain), id)),
            )
    }

    /// Keep an explicit sysroot supplied by the user (for example an SDK).
    pub(crate) fn use_toolchain(&self, cmd: &mut cargo_util::ProcessBuilder) {
        if !cmd
            .get_args()
            .any(|arg| arg == "--sysroot" || arg.as_encoded_bytes().starts_with(b"--sysroot="))
        {
            let mut arg = std::ffi::OsString::from("--sysroot=");
            arg.push(self.path(Role::Toolchain));
            cmd.arg(arg);
        }
    }

    fn sibling(&self, mount: &Mount) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        if self.relative.is_some() {
            return self
                .relative_name(mount)
                .map(|name| self.root.join(Role::Input.directory()).join(name));
        }
        if mount.role == Role::Input
            && mount.origin().parent() == self.find(Role::Source)?.host.parent()
        {
            Some(self.root.join(mount.origin().file_name()?))
        } else {
            None
        }
    }

    /// Only declared sources and their sibling aliases identify checkout
    /// paths for parent-relative member diagnostics. A writable output
    /// mount at the same relative spelling is not a source.
    pub(crate) fn maps_member(&self, path: &Path) -> bool {
        self.entries.iter().any(|mount| {
            mount.is_source()
                && (path.starts_with(&mount.logical)
                    || mount.role == Role::Input
                        && self
                            .sibling(mount)
                            .is_some_and(|alias| path.starts_with(alias)))
        })
    }

    /// Recover a path that can be used outside the namespace.
    pub(crate) fn host<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        if !path.starts_with(&self.root) {
            return Cow::Borrowed(path);
        }
        let direct = |path: &Path| {
            self.entries
                .iter()
                .find_map(|m| translate(path, &m.logical, &m.host))
                .or_else(|| {
                    self.entries
                        .iter()
                        .filter(|m| m.role == Role::Input)
                        .find_map(|m| translate(path, &self.sibling(m)?, &m.host))
                })
        };
        // Resolve aliases and parent components in the mount namespace.
        // Lexical normalization could traverse a different symlink on the host.
        direct(path)
            .or_else(|| path.canonicalize().ok().and_then(|p| direct(&p)))
            .map_or(Cow::Borrowed(path), Cow::Owned)
    }

    fn workspace_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        self.entries
            .iter()
            .filter(|m| m.is_source() && path.starts_with(&m.host))
            .max_by_key(|m| m.host.components().count())
            .and_then(|m| translate(path, &m.host, &m.logical))
            .map_or(Cow::Borrowed(path), Cow::Owned)
    }

    // A pinned input has both a declared checkout path and a local
    // projection. Package selectors and dependencies must recognize both.
    fn source_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        self.entries
            .iter()
            .filter(|m| m.is_source())
            // A projection in a nested Cargo home also matches the workspace
            // origin. Rank both spellings together so the deeper mount wins.
            .flat_map(|m| {
                std::iter::once(&m.host)
                    .chain(m.origin.iter())
                    .map(move |prefix| (prefix, &m.logical))
            })
            .filter(|(prefix, _)| path.starts_with(prefix))
            .max_by_key(|(prefix, _)| prefix.components().count())
            .and_then(|(prefix, logical)| translate(path, prefix, logical))
            .map_or(Cow::Borrowed(path), Cow::Owned)
    }

    pub(crate) fn package_url(&self, url: &url::Url) -> Option<url::Url> {
        let host = url.to_file_path().ok()?;
        // Don't turn encoded separators into path components.
        if url::Url::from_file_path(&host).ok()?.as_str() != url.as_str() {
            return None;
        }
        let Cow::Owned(path) = self.source_path(&host) else {
            return None;
        };
        url::Url::from_file_path(path).ok()
    }

    pub(crate) fn dependency(&self, base: &Path, value: &Path) -> CargoResult<PathBuf> {
        #[cfg(target_os = "linux")]
        if self.relative.is_some()
            && value.is_relative()
            && base.starts_with(self.root.join(Role::Source.directory()))
        {
            return self.relative_dependency(base, value);
        }
        // Resolve against the declared source graph. A pinned package
        // may exist only at its digest in the build directory, and can
        // itself depend on another pinned sibling.
        let original = self
            .entries
            .iter()
            .find_map(|m| translate(base, &m.logical, m.origin()))
            .map_or(Cow::Borrowed(base), Cow::Owned);
        let path = cargo_util::paths::normalize_path(&original.join(value));
        let mapped = self.source_path(&path);
        if self.mapped_source(base) && !self.mapped_source(&mapped) {
            anyhow::bail!(
                "path dependency {} leaves the virtual sources, declare it in [virtual-paths.inputs] or select a common -Zroot-dir",
                value.display()
            );
        }
        Ok(mapped.into_owned())
    }
}

impl GlobalContext {
    /// A build script can hold the lease or output folder its child
    /// needs. A false positive only skips waiting for a busy resource.
    pub(crate) fn avoid_script_wait(&self) -> bool {
        use crate::compiler::build_environment::ACTIVE_OUTPUTS;

        self.get_env_os("OUT_DIR").is_some()
            || self.get_env_os(ACTIVE_OUTPUTS).is_some()
            || self.get_env_os(NESTED_SCRIPT).is_some()
    }

    pub(crate) fn workspace_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        self.virtual_paths
            .as_ref()
            .map_or(Cow::Borrowed(path), |p| p.workspace_path(path))
    }

    pub(crate) fn host_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        self.virtual_paths
            .as_ref()
            .map_or(Cow::Borrowed(path), |p| p.host(path))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn enter_virtual_paths(
        &mut self,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<VirtualSession>,
    ) -> CargoResult<()> {
        anyhow::bail!("-Zvirtual-paths requires Linux mount namespaces")
    }
}

impl VirtualPaths {
    pub(crate) fn host_target(&self, target: &mut crate::workspace::Target) {
        use crate::workspace::manifest::TargetSourcePath;
        if let TargetSourcePath::Path(src) = target.src_path() {
            target.set_src_path(TargetSourcePath::Path(self.host(src).into_owned()));
        }
    }

    pub(crate) fn host_search_path(&self, value: &str) -> String {
        let (prefix, path) = match value.split_once('=') {
            Some((kind, path))
                if matches!(
                    kind,
                    "native" | "dependency" | "crate" | "framework" | "all"
                ) =>
            {
                (&value[..=kind.len()], path)
            }
            _ => ("", value),
        };
        let host = self.host(Path::new(path));
        match host.to_str() {
            Some(host) => format!("{prefix}{host}"),
            None => value.to_owned(),
        }
    }

    /// Visit only typed span fields. Borrow nested objects as raw JSON so a
    /// chain of macro expansions can exceed serde's ordinary recursion limit.
    /// Splice in just the filename tokens, preserving source text, rendered
    /// diagnostics, suggestions and the original byte representation.
    pub(crate) fn host_spans(&self, raw: &mut Box<serde_json::value::RawValue>) {
        use serde_json::value::RawValue;

        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Node<'a> {
            byte_start: Option<u64>,
            #[serde(borrow)]
            file_name: Option<&'a RawValue>,
            #[serde(borrow)]
            spans: Vec<&'a RawValue>,
            #[serde(borrow)]
            children: Vec<&'a RawValue>,
            #[serde(borrow)]
            expansion: Option<&'a RawValue>,
            #[serde(borrow)]
            span: Option<&'a RawValue>,
            #[serde(borrow)]
            def_site_span: Option<&'a RawValue>,
        }

        let json = raw.get();
        if !json.contains(self.root.to_str().unwrap()) {
            return;
        }
        let mut stack = vec![raw.as_ref()];
        let mut edits = Vec::new();
        // Bound total rescans of nested JSON, including hostile diagnostics
        // from wrappers. An oversized message is forwarded intact.
        let mut remaining = 64 * 1024 * 1024;
        while let Some(value) = stack.pop() {
            if value.get().len() > remaining {
                return;
            }
            remaining -= value.get().len();
            let Ok(node) = serde_json::from_str::<Node<'_>>(value.get()) else {
                return;
            };
            if node.byte_start.is_some()
                && let Some(token) = node.file_name
                && let Ok(name) = serde_json::from_str::<String>(token.get())
                && let Cow::Owned(host) = self.host(Path::new(&name))
                && let Some(host) = host.to_str()
            {
                // RawValue borrows a complete token from the same input.
                let start = token.get().as_ptr() as usize - json.as_ptr() as usize;
                edits.push((
                    start,
                    start + token.get().len(),
                    serde_json::to_string(host).unwrap(),
                ));
            }
            stack.extend(node.spans);
            stack.extend(node.children);
            stack.extend(node.expansion);
            stack.extend(node.span);
            stack.extend(node.def_site_span);
        }
        if edits.is_empty() {
            return;
        }
        edits.sort_unstable_by_key(|e| e.0);
        let mut updated = String::with_capacity(json.len());
        let mut end = 0;
        for (start, next, value) in edits {
            updated.push_str(&json[end..start]);
            updated.push_str(&value);
            end = next;
        }
        updated.push_str(&json[end..]);
        if let Ok(result) = RawValue::from_string(updated) {
            *raw = result;
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod probe_tests {
    use super::*;

    #[test]
    fn accepts_only_the_original_direct_sysroot_mount() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = root.path();
        let mut layout = VirtualPaths::new(&inputs::Options::default()).unwrap();
        layout.add(Role::Toolchain, path.to_owned());
        let tool = layout
            .entries
            .iter_mut()
            .find(|e| e.role == Role::Toolchain)
            .unwrap();
        tool.logical = path.to_owned();
        assert_eq!(layout.probe_toolchain(path), Some(path));
        assert_eq!(layout.probe_toolchain(other.path()), None);
        layout.restricted = true;
        assert!(!layout.cache_probes());
        assert_eq!(layout.probe_toolchain(path), None);
        layout.restricted = false;
        layout.bundle = Some("portable".to_string());
        assert!(!layout.cache_probes());
        assert_eq!(layout.probe_toolchain(path), None);
        layout.bundle = None;
        layout
            .entries
            .iter_mut()
            .find(|e| e.role == Role::Toolchain)
            .unwrap()
            .logical = other.path().to_owned();
        assert_eq!(layout.probe_toolchain(path), None);
    }
}
