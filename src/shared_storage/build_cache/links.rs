//! Evidence for native links without a user-supplied host link ID.
//!
//! Only an immutable compiler suite is supported. Keep the entire search
//! path in the request, identify the tools and libraries the driver actually
//! used, and recheck negative configuration probes. A lookup that reaches
//! outside those trees disables publication.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use cargo_util::collections::HashMap;
use cargo_util::{Access, Observation, ProcessBuilder, paths};

use super::{CandidateFile, InputDigest, Product, Recipe, RootedPath, find_program};

/// The macro, driver and program search can observe the same immutable
/// tree. An index requires one condition per path. Conflicting observations
/// invalidate the whole capture, even if one would suffice on its own.
pub(super) fn merge_inputs(inputs: &mut Vec<CandidateFile>) -> bool {
    inputs.sort_by(|a, b| a.path.cmp(&b.path));
    inputs.dedup();
    inputs.windows(2).all(|pair| pair[0].path != pair[1].path)
}

impl Recipe {
    pub(super) fn observes_link(&self) -> bool {
        self.product.is_linked() && self.cache.observe_links && self.cache.host_link_id.is_none()
    }

    /// Dynamic linkers can enumerate the directory in which they write
    /// their shared object. Require a private, empty output directory for
    /// both the original invocation and every restoration of a macro.
    pub(super) fn empty_macro_output(&self) -> bool {
        self.product != Product::ProcMacro
            || match self.output.read_dir() {
                Ok(mut entries) => entries.next().is_none(),
                Err(e) => e.kind() == ErrorKind::NotFound,
            }
    }

    /// Check every access from the selected driver and its children. A
    /// delegated execution is mandatory even for crates with no libraries.
    pub(super) fn link_inputs(
        &self,
        cmd: &ProcessBuilder,
        observation: &mut Observation,
        build_alias: Option<&Path>,
    ) -> Option<Vec<CandidateFile>> {
        let Observation::Complete(events) = observation else {
            tracing::debug!(?observation, "unable to observe native link");
            return None;
        };
        if let Some(alias) = build_alias {
            for event in events.iter_mut() {
                translate_output(event, alias, &self.build)?;
            }
        }
        let driver = find_program(cmd, "cc")?;
        let mut programs = BTreeSet::new();
        let mut transient = BTreeSet::new();
        let mut directories = BTreeSet::new();
        let search = super::searches::directories(cmd);
        let temporary = cmd
            .get_env("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        if !temporary.is_absolute() || temporary.parent().is_none() {
            return None;
        }
        // A normalized output override is only a location for writing.
        // Never replay an input reached through its physical spelling.
        let relocated_outputs: Vec<_> = [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
        ]
        .into_iter()
        .filter_map(|name| {
            let value = cmd.get_env(name)?;
            self.virtual_output(cmd, name, &value)?;
            Some(PathBuf::from(value))
        })
        .collect();
        let mut seen = HashMap::default();
        let mut inputs = BTreeMap::new();
        for event in events.iter() {
            let access = match event {
                Access::Delegated(access) => access.as_ref(),
                Access::CreateDirectory(path) => {
                    if below(&self.output, path) {
                        directories.insert(path);
                    }
                    continue;
                }
                Access::Modify(path) | Access::Replace(path) => {
                    if below(&self.output, path) && absent(path) {
                        transient.insert(path);
                    }
                    continue;
                }
                _ => continue,
            };
            let path = match access {
                Access::Execute(path) => {
                    // Without macros, rustc's failed attempts before the
                    // first cc are covered by hash_linker. A driver or
                    // macro can also try the same name independently.
                    if !programs.contains(&driver)
                        && path != &driver
                        && self.dependencies.macros().is_empty()
                        && earlier_driver(cmd, &driver, path)
                    {
                        continue;
                    }
                    programs.insert(path.clone());
                    path
                }
                Access::Open(path) | Access::Inspect(path) | Access::List(path) => path,
                Access::Modify(path) | Access::Replace(path) => {
                    if self.link_output(path)
                        || matches!(path.to_str(), Some("/dev/tty" | "/dev/null"))
                    {
                        continue;
                    }
                    if absent(path) && (below(&self.output, path) || below(&temporary, path)) {
                        transient.insert(path);
                        continue;
                    }
                    tracing::trace!(?path, "unexpected linker write");
                    return None;
                }
                Access::MissingSocket(path) if name_service(path) && absent(path) => path,
                Access::CreateDirectory(_)
                | Access::Socket
                | Access::MissingSocket(_)
                | Access::Delegated(_) => {
                    tracing::trace!(?access, "unsupported native link access");
                    return None;
                }
            };
            // Writes, program searches and socket checks above must run even
            // for repeated paths. Below this point the exemptions can only
            // skip recording. Remember a path only after those checks, so an
            // exempt inspection cannot hide a later open of the same name.
            let std::collections::hash_map::Entry::Vacant(entry) = seen.entry(path) else {
                continue;
            };
            if matches!(access, Access::Inspect(_))
                && (self.link_output(path)
                    || build_alias.is_some_and(|alias| alias.starts_with(path))
                    || self.package.starts_with(path)
                    || self.resolved_package.starts_with(path)
                    || self.dependencies.is_artifact_or_ancestor(path)
                    || self.output.starts_with(path)
                    || self.cwd.starts_with(path)
                    || self.workspace.starts_with(path)
                    || self.sysroot.starts_with(path)
                    // A native driver can walk upwards from the physical
                    // mount location even though rustc works in the logical
                    // tree. A successful mount proves those ancestors exist.
                    // This exemption does not cover opens, lists or siblings.
                    || self.cache.immutable.roots().any(|root| root.starts_with(path))
                    || self.cache.virtual_paths.as_ref().is_some_and(|layout| {
                        layout.host_locations().iter().any(|root| {
                            root != path && root.starts_with(path) && path.is_dir()
                        })
                    })
                    || path == &temporary)
            {
                continue;
            }
            if !matches!(access, Access::Execute(_) | Access::MissingSocket(_)) {
                if (self.product == Product::ProcMacro
                    && *path == self.output
                    && matches!(access, Access::List(_)))
                    || transient.contains(path)
                    || self.dependencies.contains(path)
                    || (matches!(access, Access::Open(_))
                        && (self.output == *path
                            || self.dependencies.is_artifact_or_ancestor(path))
                        && path.is_dir())
                    || self
                        .dependencies
                        .generated_trees()
                        .any(|dir| path == dir || below(dir, path))
                    || process_information(path)
                    || compiler_scratch(&self.output, path, &transient, &directories)
                {
                    continue;
                }
            }
            entry.insert(());
            if relocated_outputs.iter().any(|root| path.starts_with(root)) {
                tracing::trace!(?path, "linker read a relocated host output");
                return None;
            }
            if seen.len() > 16 * 1024 {
                return None;
            }
            let bytes = |path| Some(paths::path2bytes(path).ok()?.to_vec());
            if let Some(location) = self.cache.immutable.locate(path) {
                inputs.insert(
                    RootedPath::Absolute(bytes(&location.path)?),
                    InputDigest::Immutable(bytes(&location.target)?),
                );
            } else if (below(Path::new("/etc"), path)
                || name_service(path)
                || path.parent().is_some_and(|dir| search.contains(dir))
                // Native drivers probe absent directories using parent
                // components. Compare the exact, unresolved pathname.
                || self.cache.immutable.roots().any(|dir| path.starts_with(dir)))
                && absent(path)
            {
                inputs.insert(RootedPath::Absolute(bytes(path)?), InputDigest::Absent);
            } else {
                tracing::trace!(?access, "uncovered native link input");
                return None;
            }
        }
        if !programs.contains(&driver) {
            tracing::trace!("missing native driver execution");
            return None;
        }
        // The kernel opens the script interpreter or ELF loader without
        // an observable open or execve. Check their identities too.
        for program in programs {
            if absent(&program) {
                continue;
            }
            let mut binary = self.cache.immutable.recorded(&program)?;
            let mut depth = 0;
            while let Some(interpreter) = interpreter(&binary)? {
                depth += 1;
                if depth > 5 || !interpreter.is_absolute() {
                    return None;
                }
                binary = self.cache.immutable.recorded(&interpreter)?;
                inputs.insert(
                    RootedPath::Absolute(paths::path2bytes(&interpreter).ok()?.to_vec()),
                    InputDigest::Immutable(paths::path2bytes(&binary).ok()?.to_vec()),
                );
            }
        }
        Some(
            inputs
                .into_iter()
                .map(|(path, digest)| CandidateFile { path, digest })
                .collect(),
        )
    }

    fn link_output(&self, path: &Path) -> bool {
        path.strip_prefix(&self.output)
            .is_ok_and(|file| self.outputs.contains(file))
    }
}

/// The driver key contains both the exact search path and the first cc
/// it resolves to. This also covers a dangling cc link that may become
/// usable later. Other driver probes need their own evidence.
fn earlier_driver(cmd: &ProcessBuilder, driver: &Path, probe: &Path) -> bool {
    let Some(search) = cmd.get_env("PATH") else {
        return false;
    };
    std::env::split_paths(&search)
        .map(|directory| directory.join("cc"))
        .take_while(|path| path != driver)
        .any(|path| path == probe)
}

/// The compiler and its linker see a bind mount of this build directory.
/// A parent component can escape that mount, and cannot be translated by
/// replacing a prefix. Leave the rest of the namespace unchanged.
fn translate_output(event: &mut Access, alias: &Path, build: &Path) -> Option<()> {
    let path = match event {
        Access::Delegated(access) => match access.as_mut() {
            Access::Open(path)
            | Access::Inspect(path)
            | Access::List(path)
            | Access::Modify(path)
            | Access::Replace(path)
            | Access::CreateDirectory(path) => path,
            // Never admit programs or services through the output mount.
            _ => return Some(()),
        },
        // The linker can read transient objects written by rustc.
        Access::Modify(path) | Access::Replace(path) | Access::CreateDirectory(path) => path,
        _ => return Some(()),
    };
    if let Ok(relative) = path.strip_prefix(alias) {
        if relative
            .components()
            .any(|part| part == Component::ParentDir)
        {
            return None;
        }
        *path = build.join(relative);
    }
    Some(())
}

/// The link observer is limited to Linux x86-64. Read only the bounded
/// script header or the ELF64 program headers, never whole executables.
/// An unknown executable format cannot authorize a shared result.
fn interpreter(binary: &Path) -> Option<Option<PathBuf>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(binary).ok()?;
    let mut prefix = [0; 256];
    let n = usize::try_from(file.metadata().ok()?.len().min(256)).ok()?;
    let bytes = &mut prefix[..n];
    file.read_exact(bytes).ok()?;
    if let Some(script) = bytes.strip_prefix(b"#!") {
        let last = script.iter().position(|&c| c == b'\n')?;
        let name = script[..last]
            .split(|c| matches!(c, b' ' | b'\t'))
            .find(|s| !s.is_empty())?;
        return Some(Some(paths::bytes2path(name).ok()?));
    }
    if !bytes.starts_with(b"\x7fELF\x02\x01\x01") || n < 64 {
        return None;
    }
    let table = u64::from_le_bytes(bytes[32..40].try_into().ok()?);
    let entry = u16::from_le_bytes(bytes[54..56].try_into().ok()?);
    let count = u16::from_le_bytes(bytes[56..58].try_into().ok()?);
    if entry != 56 || count == 0 || count > 1024 {
        return None;
    }
    file.seek(SeekFrom::Start(table)).ok()?;
    let mut programs = vec![0; usize::from(entry) * usize::from(count)];
    file.read_exact(&mut programs).ok()?;
    for header in programs.chunks_exact(usize::from(entry)) {
        // PT_INTERP names the absolute pathname of the dynamic loader.
        if u32::from_le_bytes(header[..4].try_into().ok()?) == 3 {
            let offset = u64::from_le_bytes(header[8..16].try_into().ok()?);
            let size = u64::from_le_bytes(header[32..40].try_into().ok()?);
            if !(2..=4096).contains(&size) {
                return None;
            }
            file.seek(SeekFrom::Start(offset)).ok()?;
            let mut name = vec![0; size as usize];
            file.read_exact(&mut name).ok()?;
            return Some(Some(paths::bytes2path(name.strip_suffix(&[0])?).ok()?));
        }
    }
    Some(None)
}

/// Never classify an untrusted path by a prefix followed by a parent.
fn below(dir: &Path, path: &Path) -> bool {
    path.strip_prefix(dir).is_ok_and(|rest| {
        !rest.as_os_str().is_empty() && rest.components().all(|c| matches!(c, Component::Normal(_)))
    })
}

fn name_service(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some("/var/run/nscd/socket" | "/run/nscd/socket")
    )
}

/// A dangling link still reveals the target to a linker using readlink.
pub(super) fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

/// rustc searches a private raw library directory when linking. Depending
/// on the compiler it may also write a symbols object next to that directory.
/// Require evidence from the compiler before the driver lookup. No existing
/// file of the output tree is covered by this rule.
fn compiler_scratch(
    output: &Path,
    path: &Path,
    transient: &BTreeSet<&PathBuf>,
    directories: &BTreeSet<&PathBuf>,
) -> bool {
    let Ok(relative) = path.strip_prefix(output) else {
        return false;
    };
    let mut components = relative.components();
    let Some(Component::Normal(name)) = components.next() else {
        return false;
    };
    let name = name.as_encoded_bytes();
    if name.len() <= 5
        || !name.starts_with(b"rustc")
        || !name[5..].iter().all(u8::is_ascii_alphanumeric)
    {
        return false;
    }
    let dir = output.join(relative.components().next().unwrap());
    let raw = "raw-dylibs";
    let created = directories.contains(&dir) && directories.contains(&dir.join(raw));
    if !created && !transient.contains(&dir.join("symbols.o")) {
        return false;
    }
    (components.as_path().as_os_str().is_empty() || components.as_path().starts_with(raw))
        && components.all(|c| matches!(c, Component::Normal(_)))
        && absent(&dir)
}

/// The supported native toolchain reads its own process state, allocator
/// settings and parallelism limits. These are not linker search directories.
fn process_information(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some(
            "/sys/devices/system/cpu/online"
                | "/proc/self/exe"
                | "/proc/self/cgroup"
                | "/proc/self/maps"
                | "/proc/self/statm"
                | "/proc/sys/vm/overcommit_memory"
                | "/sys/kernel/mm/transparent_hugepage/enabled"
                | "/dev/null"
                | "/dev/urandom"
                | "/dev/tty"
        )
    ) || (path.starts_with("/sys/fs/cgroup")
        && path.components().all(|c| c != Component::ParentDir)
        && matches!(
            path.file_name().and_then(|v| v.to_str()),
            Some("cpu.max" | "cgroup.controllers")
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converging_inputs_require_the_same_evidence() {
        let observed = |name: u8| CandidateFile {
            path: RootedPath::Absolute(vec![b'/', name]),
            digest: InputDigest::Immutable(vec![b'/', name]),
        };
        let mut inputs = vec![observed(b'b'), observed(b'a'), observed(b'b')];
        assert!(merge_inputs(&mut inputs));
        assert_eq!(inputs, [observed(b'a'), observed(b'b')]);
        inputs.push(CandidateFile {
            digest: InputDigest::Absent,
            ..observed(b'a')
        });
        assert!(!merge_inputs(&mut inputs));
    }

    #[test]
    fn driver_selection_only_covers_the_initial_search() {
        let mut cmd = ProcessBuilder::new("compiler");
        let directory = tempfile::tempdir().unwrap();
        let [file, denied, dangling, bin, after] =
            ["file", "denied", "dangling", "bin", "after"].map(|s| directory.path().join(s));
        cmd.env(
            "PATH",
            std::env::join_paths([&file, &denied, &dangling, &bin, &after]).unwrap(),
        );
        let driver = bin.join("cc");
        for entry in [file, denied, dangling] {
            assert!(earlier_driver(&cmd, &driver, &entry.join("cc")));
            assert!(!earlier_driver(&cmd, &driver, &entry.join("ld")));
        }
        assert!(!earlier_driver(&cmd, &driver, &driver));
        assert!(!earlier_driver(&cmd, &driver, &after.join("cc")));
        assert!(!earlier_driver(&cmd, &driver, &directory.path().join("cc")));
    }

    #[test]
    fn negative_evidence_is_invalidated_by_any_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");
        assert!(absent(&path));
        std::fs::write(&path, "").unwrap();
        assert!(!absent(&path));
        #[cfg(unix)]
        {
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink("not-created", &alias).unwrap();
            assert!(!absent(&alias));
        }
    }

    #[test]
    fn observes_implicit_programs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("driver");
        std::fs::write(&file, b"#!\t/example/shell -e\n").unwrap();
        assert_eq!(interpreter(&file), Some(Some("/example/shell".into())));
        for bytes in [b"#!".as_slice(), b"\x7fELF\x02\x01\x01", b"data"] {
            std::fs::write(&file, bytes).unwrap();
            assert!(interpreter(&file).is_none());
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
        assert!(interpreter(&std::env::current_exe().unwrap()).is_some());
    }

    #[test]
    fn scratch_without_symbols_requires_both_directories() {
        let output = tempfile::tempdir().unwrap();
        let dir = output.path().join("rustc5rVc42");
        let raw = dir.join("raw-dylibs");
        let lookup = raw.join("libgcc.so");
        let seen = BTreeSet::from([&dir, &raw]);
        let covers =
            |path: &Path, dirs| compiler_scratch(output.path(), path, &BTreeSet::new(), &dirs);
        assert!(covers(&dir, seen.clone()));
        assert!(covers(&raw, seen.clone()));
        assert!(covers(&lookup, seen.clone()));
        assert!(!covers(&lookup, BTreeSet::from([&dir])));
        assert!(!covers(&lookup, BTreeSet::from([&raw])));
        assert!(!covers(&dir.join("input.o"), seen.clone()));
        assert!(!covers(&raw.join("../../input.o"), seen.clone()));
        assert!(!covers(
            &output.path().join("rustcOther/raw-dylibs"),
            seen.clone()
        ));
        std::fs::create_dir_all(&raw).unwrap();
        assert!(!covers(&lookup, seen));
    }

    #[test]
    fn scratch_is_bounded_by_the_observed_output() {
        let output = tempfile::tempdir().unwrap();
        let dir = output.path().join("rustcAb3");
        let symbols = dir.join("symbols.o");
        let matches =
            |path: &Path, seen| compiler_scratch(output.path(), path, &seen, &BTreeSet::new());
        assert!(!matches(&dir, BTreeSet::new()));
        let seen = BTreeSet::from([&symbols]);
        assert!(matches(&dir, seen.clone()));
        assert!(matches(&dir.join("raw-dylibs/input"), seen.clone()));
        assert!(!matches(&dir.join("raw-dylibs/../../other"), seen.clone()));
        assert!(!below(output.path(), &dir.join("../../other")));
        std::fs::create_dir(&dir).unwrap();
        assert!(!matches(&dir, seen));
    }
}

#[cfg(test)]
mod physical_alias {
    use super::*;

    #[test]
    fn translates_only_the_current_build_mount() {
        let alias = Path::new("/private/mount");
        let build = Path::new("/target");
        let read = |path: &str| Access::Delegated(Box::new(Access::Open(path.into())));
        let mut file = read("/private/mount/debug/object");
        translate_output(&mut file, alias, build).unwrap();
        assert_eq!(file, read("/target/debug/object"));
        let mut write = Access::Modify("/private/mount/debug/object".into());
        translate_output(&mut write, alias, build).unwrap();
        assert_eq!(write, Access::Modify("/target/debug/object".into()));
        let mut unrelated = read("/private/mounts/debug/object");
        translate_output(&mut unrelated, alias, build).unwrap();
        assert_eq!(unrelated, read("/private/mounts/debug/object"));
        assert!(translate_output(&mut read("/private/mount/../x"), alias, build).is_none());
    }
}
