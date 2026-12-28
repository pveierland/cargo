//! A deliberately small source language for plain Rust library checks.
//! Recognize an overestimate of external modules. Never discard strings or
//! comments: guessing their boundaries could hide a real declaration.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use std::sync::{Arc, Mutex};

use super::{Role, VirtualPaths};
use crate::compiler::{BuildRunner, CompileKind, CompileMode, Unit};
use crate::shared_storage::keys::ContentHash;

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_FILES: usize = 1024;

#[derive(Debug, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct LibraryInputs {
    pub(crate) files: BTreeMap<PathBuf, ContentHash>,
    pub(crate) frozen: bool,
}

pub(super) fn read(path: &Path, remaining: &mut u64) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > *remaining || path.canonicalize().ok()? != path {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(meta.len() + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 != meta.len() {
        return None;
    }
    *remaining -= meta.len();
    Some(bytes)
}

// Only ENOENT proves absence. In particular a dangling link, a directory
// named *.rs, or a failed lookup must never certify the other alternative.
fn present(path: &Path, directory: bool) -> Option<bool> {
    match path.symlink_metadata() {
        Ok(meta) if (directory && meta.is_dir()) || (!directory && meta.is_file()) => Some(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

fn identifier(b: &u8) -> bool {
    b.is_ascii_alphanumeric() || *b == b'_'
}

/// Accept only the two built-in data macros in an expression containing a
/// direct, unescaped descendant path. No code inclusion. A renamed import
/// can bind even the name `include_str` to an arbitrary macro, so callers
/// also reject imports throughout a package that uses the shortcut.
fn data_files(source: &[u8], mut visit: impl FnMut(&str) -> Option<()>) -> Option<()> {
    if memchr::memchr(b'!', source).is_none() {
        return Some(());
    }
    if memchr::memmem::find(source, b"//").is_some()
        || memchr::memmem::find(source, b"/*").is_some()
    {
        return None;
    }
    for bang in memchr::memchr_iter(b'!', source) {
        let before = &source[..bang];
        let prefix = before
            .strip_suffix(b"include_str")
            .or_else(|| before.strip_suffix(b"include_bytes"))?;
        if !matches!(
            prefix.trim_ascii_end().last(),
            Some(b'=' | b'(' | b'{' | b',')
        ) {
            return None;
        }
        let arg = source[bang + 1..]
            .trim_ascii_start()
            .strip_prefix(b"(")?
            .trim_ascii_start()
            .strip_prefix(b"\"")?;
        let end = memchr::memchr(b'"', arg)?;
        let name = std::str::from_utf8(&arg[..end]).ok()?;
        if !arg[end + 1..].trim_ascii_start().starts_with(b")")
            || !name.split('/').all(|part| {
                !part.is_empty()
                    && !part.starts_with('.')
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
        {
            return None;
        }
        visit(name)?;
    }
    Some(())
}

fn modules(source: &[u8], mut visit: impl FnMut(&str) -> Option<()>) -> Option<()> {
    // Attributes and raw identifiers require an unrestricted scan.
    if memchr::memchr(b'#', source).is_some() {
        return None;
    }
    for start in memchr::memmem::find_iter(source, b"mod") {
        let tail = &source[start + 3..];
        if tail.first().is_some_and(identifier) {
            continue;
        }
        // Require plain "mod name;". Reject e.g. inline modules, comments
        // between tokens, Unicode identifiers and non-ASCII whitespace.
        if !tail.first()?.is_ascii_whitespace() {
            return None;
        }
        let tail = tail.trim_ascii_start();
        let end = tail.iter().position(|b| !identifier(b))?;
        if end == 0 || !tail[end..].trim_ascii_start().starts_with(b";") {
            return None;
        }
        visit(std::str::from_utf8(&tail[..end]).ok()?)?;
    }
    Some(())
}

impl LibraryInputs {
    pub(super) fn single(package: &Path, path: &Path) -> Option<Self> {
        let mut left = MAX_BYTES;
        let bytes = read(path, &mut left)?;
        data_files(&bytes, |_| None)?;
        modules(&bytes, |_| None)?;
        let relative = path.strip_prefix(package).ok()?.to_owned();
        Some(Self {
            files: BTreeMap::from([(relative, ContentHash::of_bytes(&bytes))]),
            frozen: false,
        })
    }

    /// Re-probe both names on every validation. A file's relative name
    /// therefore identifies both the positive and negative observations.
    pub(crate) fn frozen(package: &Path) -> Option<Self> {
        let mut left = MAX_BYTES;
        let manifest = read(&package.join("Cargo.toml"), &mut left)?;
        let mut files = BTreeMap::from([(
            PathBuf::from("Cargo.toml"),
            ContentHash::of_bytes(&manifest),
        )]);
        let mut data = BTreeSet::new();
        let mut can_import = false;
        let mut work = vec![(PathBuf::from("src/lib.rs"), PathBuf::from("src"))];
        while let Some((file, parent)) = work.pop() {
            let source = read(&package.join(&file), &mut left)?;
            can_import |= memchr::memmem::find(&source, b"use").is_some()
                || memchr::memmem::find(&source, b"extern").is_some();
            data_files(&source, |name| {
                // Paths in include_bytes!/include_str! are relative to
                // the file itself, unlike an external mod declaration.
                data.insert(file.parent()?.join(name));
                (data.len() < MAX_FILES).then_some(())
            })?;
            if files.insert(file, ContentHash::of_bytes(&source)).is_some() {
                return None;
            }
            modules(&source, |name| {
                if files.len() + work.len() >= MAX_FILES || parent.components().count() > 128 {
                    return None;
                }
                let dir = parent.join(name);
                let sibling = dir.with_extension("rs");
                let nested = dir.join("mod.rs");
                let has_sibling = present(&package.join(&sibling), false)?;
                let has_nested =
                    present(&package.join(&dir), true)? && present(&package.join(&nested), false)?;
                if has_sibling == has_nested {
                    return None;
                }
                work.push((if has_sibling { sibling } else { nested }, dir));
                Some(())
            })?;
        }
        if !data.is_empty() && can_import {
            return None;
        }
        for file in data {
            if files.contains_key(&file) {
                continue;
            }
            if files.len() >= MAX_FILES {
                return None;
            }
            let bytes = read(&package.join(&file), &mut left)?;
            files.insert(file, ContentHash::of_bytes(&bytes));
        }
        Some(Self {
            files,
            frozen: true,
        })
    }
}

/// Process-local evidence for the private, read-only tmpfs source mount.
/// Never populate this from a live or retained host directory. Even when
/// reused here, publication and restore still revalidate the observed files.
#[derive(Debug, Default)]
pub(super) struct PrivateLibraries(pub(super) Mutex<BTreeMap<PathBuf, Arc<LibraryInputs>>>);

impl VirtualPaths {
    fn library(&self, root: &Path) -> Option<Arc<LibraryInputs>> {
        if !self.private_source {
            return LibraryInputs::frozen(root).map(Arc::new);
        }
        let path = root.join("src/lib.rs");
        if let Some(inputs) = self.libraries.0.lock().unwrap().get(&path) {
            tracing::trace!("reused private library inputs");
            return Some(inputs.clone());
        }
        let inputs = Arc::new(LibraryInputs::frozen(root)?);
        let mut cached = self.libraries.0.lock().unwrap();
        if cached.len() < 64 {
            cached.insert(path, inputs.clone());
        }
        Some(inputs)
    }

    /// Check every producer, including transitive edges. Each unit has its
    /// own source fingerprint. Cargo tracks the edges locally and the shared
    /// request hashes dependency metadata, so an unrelated edit need not
    /// enter any of these keys. Never narrow an unknown part of this graph.
    pub(crate) fn isolated_check(
        &self,
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> Option<Arc<LibraryInputs>> {
        let bcx = runner.bcx;
        if self.bundle.is_some()
            || self.snapshots().next().is_none()
            || bcx.rustc().wrapper.is_some()
            || bcx.rustc().workspace_wrapper.is_some()
            || bcx.build_config.primary_unit_rustc.is_some()
        {
            return None;
        }
        let frozen = self.find(Role::Source)?.snapshot.is_some();
        let mut work = vec![unit];
        let mut seen = BTreeSet::from([bcx.unit_to_index[unit]]);
        let mut result = None;
        let mut left = MAX_FILES;
        while let Some(current) = work.pop() {
            let path = current.target.src_path().path()?;
            if !matches!(current.mode, CompileMode::Check { test: false })
                || !matches!(current.kind, CompileKind::Host)
                || !current.target.is_lib()
                || current.target.proc_macro()
                || !bcx.ws.is_member(&current.pkg)
                || !current.rustflags.is_empty()
                || !current.profile.rustflags.is_empty()
                || bcx.extra_args_for(current).is_some()
                || current.profile.codegen_backend.is_some()
                || current.is_std
                || current.artifact.is_true()
                || !path.starts_with(self.source())
            {
                return None;
            }
            let root = current.pkg.root();
            if !frozen || path != root.join("src/lib.rs") {
                // Existing live shortcut is restricted to one standalone
                // file. The shared cache still scans the whole package.
                if seen.len() == 1 && runner.unit_deps(current).is_empty() {
                    return LibraryInputs::single(root, path).map(Arc::new);
                }
                return None;
            }
            let inputs = self.library(root)?;
            left = left.checked_sub(inputs.files.len())?;
            result.get_or_insert(inputs);
            for dep in runner.unit_deps(current) {
                if seen.insert(bcx.unit_to_index[&dep.unit]) {
                    if seen.len() > 64 {
                        return None;
                    }
                    work.push(&dep.unit);
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_module_syntax_declines_the_shortcut() {
        for source in [
            "mod /* hidden */ name;",
            "mod name {}",
            "mod r#type;",
            "mod café;",
            "mod\u{200e}name;",
            "include!(\"other.rs\");",
            "#[path=\"other.rs\"] mod name;",
        ] {
            assert!(
                data_files(source.as_bytes(), |_| Some(()))
                    .and_then(|()| modules(source.as_bytes(), |_| Some(())))
                    .is_none(),
                "{source}"
            );
        }
        let mut names = Vec::new();
        modules(
            b"pub mod\n one ; pub(crate) mod two_2; fn model() {}",
            |name| {
                names.push(name.to_owned());
                Some(())
            },
        )
        .unwrap();
        assert_eq!(names, ["one", "two_2"]);
    }

    #[test]
    fn reject_ambiguous_or_escaping_data_includes() {
        for example in [
            r#"x = include!("code.rs")"#,
            r#"x = alias::include_str!("a")"#,
            r#"x = myinclude_bytes!("b")"#,
            r#"x = include_str!("/a")"#,
            r#"x = include_bytes!("a/../b")"#,
            r#"x = include_str!("a\\b")"#,
            r#"x = include_str!(concat!("a", "b"))"#,
            r#"// x = include_str!("a")"#,
        ] {
            assert!(
                data_files(example.as_bytes(), |_| Some(())).is_none(),
                "{example}"
            );
        }
    }

    #[test]
    fn data_inputs_use_the_containing_files_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let src = root.join("src");
        fs::create_dir_all(src.join("assets")).unwrap();
        fs::write(root.join("Cargo.toml"), "").unwrap();
        fs::write(src.join("lib.rs"), "mod x;").unwrap();
        fs::write(
            src.join("x.rs"),
            r#"const X:&[u8]=include_bytes!("assets/data");"#,
        )
        .unwrap();
        let file = src.join("assets/data");
        fs::write(&file, [255]).unwrap();
        let inputs = LibraryInputs::frozen(&root).unwrap();
        assert_eq!(
            inputs.files[Path::new("src/assets/data")],
            ContentHash::of_bytes(&[255])
        );
        fs::write(
            src.join("lib.rs"),
            "use core::include as include_bytes; mod x;",
        )
        .unwrap();
        assert!(LibraryInputs::frozen(&root).is_none());
        fs::write(src.join("lib.rs"), "mod x;").unwrap();
        fs::remove_file(file).unwrap();
        assert!(LibraryInputs::frozen(&root).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn negative_module_probes_refuse_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let src = root.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(root.join("Cargo.toml"), "").unwrap();
        fs::write(src.join("lib.rs"), "mod x;").unwrap();
        fs::write(src.join("x.rs"), "").unwrap();
        assert_eq!(LibraryInputs::frozen(&root).unwrap().files.len(), 3);
        std::os::unix::fs::symlink("other", src.join("x")).unwrap();
        assert!(LibraryInputs::frozen(&root).is_none());
        fs::remove_file(src.join("x")).unwrap();
        fs::create_dir(src.join("x")).unwrap();
        std::os::unix::fs::symlink("missing", src.join("x/mod.rs")).unwrap();
        assert!(LibraryInputs::frozen(&root).is_none());
    }
}
