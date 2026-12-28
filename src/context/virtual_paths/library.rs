//! Conservative source closures for frozen Rust checks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use std::sync::{Arc, Mutex};

use super::library_syntax::{Input, Syntax};
use super::{Role, VirtualPaths};
use crate::compiler::{BuildRunner, CompileKind, CompileMode, Unit};
use crate::shared_storage::keys::ContentHash;

const MAX_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_FILES: usize = 1024;

#[derive(Debug, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct LibraryInputs {
    pub(crate) files: BTreeMap<PathBuf, ContentHash>,
    pub(crate) frozen_root: Option<PathBuf>,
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

impl LibraryInputs {
    pub(super) fn single(package: &Path, path: &Path) -> Option<Self> {
        let mut left = MAX_BYTES;
        let bytes = read(path, &mut left)?;
        // Live checks stay restricted to one source with no macros,
        // attributes or possible external module declarations.
        if memchr::memchr2(b'#', b'!', &bytes).is_some()
            || memchr::memmem::find_iter(&bytes, b"mod").any(|i| {
                !bytes
                    .get(i + 3)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            })
        {
            return None;
        }
        let relative = path.strip_prefix(package).ok()?.to_owned();
        Some(Self {
            files: BTreeMap::from([(relative, ContentHash::of_bytes(&bytes))]),
            frozen_root: None,
        })
    }

    /// Re-probe both names on every validation. A file's relative name
    /// therefore identifies both the positive and negative observations.
    pub(crate) fn frozen(package: &Path) -> Option<Self> {
        Self::check(package, Path::new("src/lib.rs"))
    }

    pub(crate) fn check(package: &Path, entry: &Path) -> Option<Self> {
        let mut left = MAX_BYTES;
        let manifest = read(&package.join("Cargo.toml"), &mut left)?;
        let mut files = BTreeMap::from([(
            PathBuf::from("Cargo.toml"),
            ContentHash::of_bytes(&manifest),
        )]);
        let mut data = BTreeSet::new();
        let mut syntax = Syntax::default();
        let mut work = vec![(entry.to_owned(), Some(entry.parent()?.to_owned()))];
        while let Some((file, parent)) = work.pop() {
            let source = read(&package.join(&file), &mut left)?;
            let inputs = syntax.inputs(&source, &file, parent.as_deref())?;
            if files.insert(file, ContentHash::of_bytes(&source)).is_some() {
                return None;
            }
            for input in inputs {
                if files.len() + work.len() + data.len() >= MAX_FILES {
                    return None;
                }
                match input {
                    Input::Module(dir) => {
                        if dir.components().count() > 128 {
                            return None;
                        }
                        let sibling = dir.with_extension("rs");
                        let nested = dir.join("mod.rs");
                        let has_sibling = present(&package.join(&sibling), false)?;
                        let has_nested = present(&package.join(&dir), true)?
                            && present(&package.join(&nested), false)?;
                        if has_sibling == has_nested {
                            return None;
                        }
                        work.push((if has_sibling { sibling } else { nested }, Some(dir)));
                    }
                    // A literal include or path override can supply Rust code.
                    // Decline further modules whose ownership would be ambiguous.
                    Input::Source(path) => work.push((path, None)),
                    Input::Data(path) => {
                        data.insert(path);
                    }
                }
            }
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
            frozen_root: Some(entry.to_owned()),
        })
    }
}

/// Process-local evidence for the private, read-only tmpfs source mount.
/// Never populate this from a live or retained host directory. Even when
/// reused here, publication and restore still revalidate the observed files.
#[derive(Debug, Default)]
pub(super) struct PrivateLibraries(pub(super) Mutex<BTreeMap<LibraryKey, Arc<LibraryInputs>>>);

type LibraryKey = (PathBuf, PathBuf);

impl PrivateLibraries {
    fn get(&self, root: &Path, entry: &Path) -> Option<Arc<LibraryInputs>> {
        let key = (root.to_owned(), entry.to_owned());
        if let Some(inputs) = self.0.lock().unwrap().get(&key) {
            tracing::trace!("reused private library inputs");
            return Some(inputs.clone());
        }
        let inputs = Arc::new(LibraryInputs::check(root, entry)?);
        let mut cached = self.0.lock().unwrap();
        if cached.len() < 64 {
            cached.insert(key, inputs.clone());
        }
        Some(inputs)
    }
}

impl VirtualPaths {
    fn library(&self, root: &Path, path: &Path) -> Option<Arc<LibraryInputs>> {
        let entry = path.strip_prefix(root).ok()?;
        if !self.private_source {
            return LibraryInputs::check(root, entry).map(Arc::new);
        }
        self.libraries.get(root, entry)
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
                || !(current.target.is_lib() || frozen && current.target.is_bin())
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
            if !frozen {
                // Existing live shortcut is restricted to one standalone
                // file. The shared cache still scans the whole package.
                if seen.len() == 1 && runner.unit_deps(current).is_empty() {
                    return LibraryInputs::single(root, path).map(Arc::new);
                }
                return None;
            }
            let inputs = self.library(root, path)?;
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
    fn unsupported_syntax_declines_the_shortcut() {
        for source in [
            "mod café;",
            "\u{200e}\n---\nx = \"\n---\n#![feature(frontmatter)]\nmod hidden;\n// \"",
            "\u{200f}\n---\n/*\n---\nmod hidden;\n// */",
            "use dep::{thing as println}; println!();",
            "use dep::println::{self}; println!();",
            "use dep::*; println!();",
            "use dep::include as println; mod test { use super::*; println!(); }",
            "  ---\nx = \"\n---\n#![feature(frontmatter)]\nmod hidden;\n// \"",
            "r#if!(hidden);",
            "#[cfg_attr(unix,path=\"b.rs\")] mod a;",
            "#[custom] struct Foo;",
            "mod group { #[path=\"foo.rs\"] mod x; }",
            "macro_rules! println { () => {} }",
            "custom!(name);",
            r#"use core::include as include_str; include_str!("a");"#,
            r#"use crate::*; include_str!("a");"#,
            r#"x = alias::include_str!("a")"#,
            r#"x = myinclude_bytes!("b")"#,
            r#"x = include_str!("/a")"#,
            r#"x = include_bytes!("a/../b")"#,
            r#"x = include_str!("a\\b")"#,
            r#"x = include_str!(concat!("a", "b"))"#,
            r#"include!(concat!(env!("OUT_DIR"),"/code.rs"))"#,
        ] {
            assert!(
                Syntax::default()
                    .inputs(
                        source.as_bytes(),
                        Path::new("src/lib.rs"),
                        Some(Path::new("src"))
                    )
                    .is_none(),
                "{source}"
            );
        }
    }

    #[test]
    fn negated_expressions_are_not_macros() {
        let source = b"fn f(x: bool) -> bool { while !(x) { if !(x && x) { return !(x); } } x }";
        assert!(
            Syntax::default()
                .inputs(source, Path::new("src/lib.rs"), Some(Path::new("src")))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn private_cache_distinguishes_manifests_sharing_a_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let child = root.join("sub");
        fs::create_dir_all(child.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[lib]\npath='sub/src/lib.rs'").unwrap();
        fs::write(child.join("Cargo.toml"), "[lib]").unwrap();
        fs::write(child.join("src/lib.rs"), "").unwrap();
        let cache = PrivateLibraries::default();
        let first = cache.get(&root, Path::new("sub/src/lib.rs")).unwrap();
        let second = cache.get(&child, Path::new("src/lib.rs")).unwrap();
        assert_ne!(
            first.files[Path::new("Cargo.toml")],
            second.files[Path::new("Cargo.toml")]
        );
        assert!(second.files.contains_key(Path::new("src/lib.rs")));
        assert!(Arc::ptr_eq(
            &first,
            &cache.get(&root, Path::new("sub/src/lib.rs")).unwrap()
        ));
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
