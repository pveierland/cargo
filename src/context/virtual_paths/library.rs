//! A deliberately small source language for dependency-free library checks.
//! Recognize an overestimate of external modules. Never discard strings or
//! comments: guessing their boundaries could hide a real declaration.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::shared_storage::keys::ContentHash;

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_FILES: usize = 1024;

#[derive(Hash)]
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

fn modules(source: &[u8], mut visit: impl FnMut(&str) -> Option<()>) -> Option<()> {
    // Includes attributes, raw identifiers and every macro invocation.
    if memchr::memchr2(b'!', b'#', source).is_some() {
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
        let mut work = vec![(PathBuf::from("src/lib.rs"), PathBuf::from("src"))];
        while let Some((file, parent)) = work.pop() {
            let source = read(&package.join(&file), &mut left)?;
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
        Some(Self {
            files,
            frozen: true,
        })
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
                modules(source.as_bytes(), |_| Some(())).is_none(),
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
