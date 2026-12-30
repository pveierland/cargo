//! Loose split DWARF outputs share the executable's manifest and private
//! staging directory. Cargo regenerates the unremap file in each worktree.
use super::*;
use anyhow::{Context as _, ensure};
use std::io::Read as _;

pub(super) fn supported(unit: &Unit, product: Product) -> bool {
    cfg!(target_os = "linux")
        && product == Product::Executable
        && matches!(unit.profile.trim_paths, TomlTrimPaths::All)
        && unit.profile.debuginfo.is_turned_on()
        && unit.profile.strip.into_inner() == crate::workspace::profiles::StripInner::None
        && unit
            .profile
            .split_debuginfo
            .is_some_and(|mode| mode.as_str() == "unpacked")
}

/// Only a known difference rules out a candidate. A recorded spelling
/// may be an alias. Never resolve a path from the index on disk here.
pub(super) fn sources_changed(sources: &PackageSources, candidates: &[Candidate]) -> bool {
    candidates.iter().all(|candidate| {
        candidate.files.iter().any(|input| {
            let (RootedPath::Pkg(bytes), InputDigest::Blake3(expected)) =
                (&input.path, &input.digest)
            else {
                return false;
            };
            paths::bytes2path(bytes).is_ok_and(|path| {
                sources
                    .files
                    .get(&path)
                    .is_some_and(|actual| actual != expected)
            })
        })
    })
}

pub(super) fn companion(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("dwo"))
}

/// A transient staging failure does not authorize a second generation with
/// random names. While still holding the local writer lease, remove only an
/// exact matching candidate with confirmed missing or corrupted content.
pub(super) fn can_publish(
    recipe: &Recipe,
    request: ContentHash,
    inputs: &[CandidateFile],
    env: &[CandidateEnv],
) -> CargoResult<bool> {
    let store = &recipe.cache.store;
    let Some(prior) = store
        .current_index(recipe.key)?
        .candidates
        .into_iter()
        .find(|candidate| {
            candidate.request == Some(request) && candidate.files == inputs && candidate.env == env
        })
    else {
        return Ok(true);
    };
    let damaged = match store.load_manifest::<Manifest>(prior.entry) {
        LoadedManifest::Missing | LoadedManifest::Corrupted => true,
        LoadedManifest::Unavailable(_) => false,
        LoadedManifest::Found(_pin, manifest) => {
            manifest
                .files
                .values()
                .any(|file| match store.verify_object(file.hash) {
                    Ok(verified) => !verified,
                    Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                })
        }
    };
    if !damaged {
        return Ok(false);
    }
    store.edit_index(recipe.key, |mut index| {
        let before = index.candidates.len();
        index.candidates.retain(|c| c != &prior);
        ensure!(
            index.candidates.len() < before,
            "split DWARF candidate changed"
        );
        Ok(index)
    })?;
    Ok(true)
}

pub(super) fn valid_name(recipe: &Recipe, name: &Path) -> bool {
    let Some(executable) = recipe.outputs.first().and_then(|path| path.to_str()) else {
        return false;
    };
    valid(executable, name)
}

fn valid(executable: &str, name: &Path) -> bool {
    let Some(id) = name
        .to_str()
        .and_then(|name| name.strip_prefix(executable))
        .and_then(|name| name.strip_prefix('.'))
        .and_then(|name| name.strip_suffix(".rcgu.dwo"))
    else {
        return false;
    };
    id.split('.').all(|component| {
        !component.is_empty()
            && component
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    })
}

pub(super) fn collect(recipe: &Recipe) -> CargoResult<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    for entry in fs::read_dir(&recipe.output)? {
        let name = PathBuf::from(entry?.file_name());
        if companion(&name) {
            ensure!(valid_name(recipe, &name), "unexpected split DWARF file");
            files.insert(name);
        }
    }
    verify(recipe, &recipe.output, |name| {
        super::super::open_regular(&recipe.output.join(name))
    })?;
    Ok(files)
}

/// rustc emits a NUL-terminated remapped path per referenced codegen unit.
/// Check every such reference, including after copying. It may also produce
/// empty companions without a skeleton. No name read from the executable is
/// opened before validating both the exact prefix and the single filename.
pub(super) fn verify(
    recipe: &Recipe,
    directory: &Path,
    open: impl Fn(&Path) -> io::Result<fs::File>,
) -> CargoResult<()> {
    ensure!(recipe.outputs.len() == 1, "expected a single executable");
    let name = recipe.outputs.first().unwrap();
    let prefix = Path::new("/cargo/build-dir").join(recipe.output.strip_prefix(&recipe.build)?);
    let prefix = prefix.to_str().context("invalid split DWARF prefix")?;
    let executable = name.to_str().context("invalid executable name")?;
    let mut section = debug_strings(&directory.join(name))?;
    check_references(&mut section, prefix, executable, open)?;
    ensure!(section.limit() == 0, "truncated debug strings");
    Ok(())
}

fn debug_strings(path: &Path) -> CargoResult<std::io::Take<fs::File>> {
    #[cfg(target_os = "linux")]
    return super::compressed::debug_strings(fs::File::open(path)?);
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("unsupported split DWARF executable {}", path.display());
}

fn check_references(
    mut strings: impl std::io::Read,
    prefix: &str,
    executable: &str,
    open: impl Fn(&Path) -> io::Result<fs::File>,
) -> CargoResult<()> {
    // The string section includes dependencies' debug information. Its
    // size need not fit the ELF metadata budget. Keep a whole Linux path
    // across reads so even a split terminator retains its full prefix.
    const KEEP: usize = 4096;
    let mut buffer = vec![0; KEEP + 64 * 1024];
    let mut retained = 0;
    let mut found = false;
    let suffix = b".rcgu.dwo\0";
    loop {
        let count = strings.read(&mut buffer[retained..])?;
        if count == 0 {
            break;
        }
        let end = retained + count;
        let bytes = &buffer[..end];
        for offset in memchr::memmem::find_iter(bytes, suffix) {
            if offset + suffix.len() <= retained {
                continue;
            }
            let end = offset + suffix.len() - 1;
            let path = &bytes[end.saturating_sub(KEEP)..end];
            let start = memchr::memrchr(0, path).map_or(0, |index| index + 1);
            let name = std::str::from_utf8(&path[start..])?
                .strip_prefix(prefix)
                .and_then(|path| path.strip_prefix('/'))
                .context("unmapped split DWARF path")?;
            ensure!(
                valid(executable, Path::new(name)),
                "invalid split DWARF name"
            );
            let mut magic = [0; 6];
            open(Path::new(name))?.read_exact(&mut magic)?;
            ensure!(&magic == b"\x7fELF\x02\x01", "invalid split DWARF object");
            found = true;
        }
        retained = KEEP.min(end);
        buffer.copy_within(end - retained..end, 0);
    }
    ensure!(found, "missing split DWARF references");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_test_requires_a_known_difference_for_every_candidate() {
        let mut sources = PackageSources::default();
        let current = ContentHash::of_bytes(b"current");
        let prior = ContentHash::of_bytes(b"prior");
        sources.files.insert(PathBuf::from("lib.rs"), current);
        let recorded = |path, digest| Candidate {
            request: Some(prior),
            files: vec![CandidateFile {
                path,
                digest: InputDigest::Blake3(digest),
            }],
            env: Vec::new(),
            entry: prior,
        };
        let lib = RootedPath::Pkg(b"lib.rs".to_vec());
        let stale = recorded(lib.clone(), prior);
        assert!(sources_changed(&sources, std::slice::from_ref(&stale)));
        for possible in [
            recorded(lib, current),
            recorded(RootedPath::Pkg(b"alias.rs".to_vec()), prior),
            recorded(RootedPath::Build(b"lib.rs".to_vec()), prior),
        ] {
            assert!(!sources_changed(&sources, &[stale.clone(), possible]));
        }
    }

    #[test]
    fn requires_relocated_references_to_present_companions() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tool.a.rcgu.dwo");
        let verify = |bytes| {
            check_references(bytes, "/cargo/build-dir/out", "tool", |name| {
                fs::File::open(dir.path().join(name))
            })
        };
        let good = b"\0/cargo/build-dir/out/tool.a.rcgu.dwo\0";
        assert!(verify(good.as_slice()).is_err());
        fs::write(&path, b"not an object")?;
        assert!(verify(good).is_err());
        fs::write(&path, b"\x7fELF\x02\x01")?;
        verify(good)?;
        let mut split = vec![0; 4096 + 64 * 1024 - good.len() + 3];
        split.extend_from_slice(good);
        verify(&split)?;
        assert!(verify(b"\0/tmp/out/tool.a.rcgu.dwo\0").is_err());
        assert!(
            verify(
                b"\0/cargo/build-dir/out/tool.a.rcgu.dwo\0/cargo/build-dir/out/tool.b.rcgu.dwo\0"
            )
            .is_err()
        );
        assert!(verify(b"").is_err());
        Ok(())
    }

    #[test]
    fn only_codegen_units_for_this_executable() {
        assert!(valid("tool", Path::new("tool.123.a3.rcgu.dwo")));
        for path in [
            "tool../x.rcgu.dwo",
            "tool.x/../y.rcgu.dwo",
            "other.x.rcgu.dwo",
            "tool..rcgu.dwo",
        ] {
            assert!(!valid("tool", Path::new(path)));
        }
    }
}
