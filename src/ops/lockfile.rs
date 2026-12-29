use std::collections::BTreeMap;
use std::io::prelude::*;

use anyhow::Context as _;
use cargo_util_schemas::lockfile::{TomlLockfile, TomlLockfileDependency};

use crate::compiler::layout::outer_first;
use crate::resolver::encode::into_resolve;
use crate::resolver::{Resolve, ResolveVersion};
use crate::util::Filesystem;
use crate::util::errors::CargoResult;
use crate::workspace::Workspace;

pub const LOCKFILE_NAME: &str = "Cargo.lock";

#[tracing::instrument(skip_all)]
pub fn load_pkg_lockfile(ws: &Workspace<'_>) -> CargoResult<Option<Resolve>> {
    let lock_root = ws.lock_root();
    if !lock_root.as_path_unlocked().join(LOCKFILE_NAME).exists() {
        return Ok(None);
    }

    let mut f = lock_root.open_ro_shared(LOCKFILE_NAME, ws.gctx(), "Cargo.lock file")?;

    let mut s = String::new();
    f.read_to_string(&mut s)
        .with_context(|| format!("failed to read file: {}", f.path().display()))?;

    let resolve = (|| -> CargoResult<Option<Resolve>> {
        let v: TomlLockfile = toml::from_str(&s)?;
        Ok(Some(into_resolve(v, &s, ws)?))
    })()
    .with_context(|| format!("failed to parse lock file at: {}", f.path().display()))?;
    Ok(resolve)
}

/// Generate a toml String of Cargo.lock from a Resolve.
pub fn resolve_to_string(ws: &Workspace<'_>, resolve: &Resolve) -> CargoResult<String> {
    let (_orig, out, _lock_root) = resolve_to_string_orig(ws, resolve);
    Ok(out)
}

/// Ensure the resolve result is written to fisk
///
/// Returns `true` if the lockfile changed
#[tracing::instrument(skip_all)]
pub fn write_pkg_lockfile(ws: &Workspace<'_>, resolve: &mut Resolve) -> CargoResult<bool> {
    let (orig, mut out, lock_root) = resolve_to_string_orig(ws, resolve);

    // If the lock file contents haven't changed so don't rewrite it. This is
    // helpful on read-only filesystems.
    if let Some(orig) = &orig {
        if are_equal_lockfiles(orig, &out, ws) {
            return Ok(false);
        }
    }

    if let Some(locked_flag) = ws.gctx().locked_flag() {
        let lockfile_path = lock_root.as_path_unlocked().join(LOCKFILE_NAME);
        let action = if lockfile_path.exists() {
            "update"
        } else {
            "create"
        };
        let lockfile_path = lockfile_path.display();
        anyhow::bail!(
            "cannot {action} the lock file {lockfile_path} because {locked_flag} was passed to prevent this\n\
             help: to generate the lock file without accessing the network, \
             remove the {locked_flag} flag and use --offline instead."
        );
    }

    // While we're updating the lock file anyway go ahead and update its
    // encoding to whatever the latest default is. That way we can slowly roll
    // out lock file updates as they're otherwise already updated, and changes
    // which don't touch dependencies won't seemingly spuriously update the lock
    // file.
    let default_version = ResolveVersion::with_rust_version(ws.lowest_rust_version());
    let current_version = resolve.version();
    let next_lockfile_bump = ws.gctx().cli_unstable().next_lockfile_bump;
    tracing::debug!("lockfile - current: {current_version:?}, default: {default_version:?}");

    if current_version < default_version {
        resolve.set_version(default_version);
        out = serialize_resolve(resolve, orig.as_deref());
    } else if current_version > ResolveVersion::max_stable() && !next_lockfile_bump {
        // The next version hasn't yet stabilized.
        anyhow::bail!("lock file version `{current_version:?}` requires `-Znext-lockfile-bump`")
    }

    if !lock_root.as_path_unlocked().exists() {
        // A lock root in the target or build directory, as for a cargo script,
        // would create that directory without excluding it from backups, and
        // `Layout` skips a directory that exists already.
        let target_dir = ws.target_dir().into_path_unlocked();
        let build_dir = ws.build_dir().into_path_unlocked();
        for dir in outer_first(&target_dir, &build_dir) {
            if lock_root.as_path_unlocked().starts_with(dir) {
                cargo_util::paths::create_dir_all_excluded_from_backups_atomic(dir)?;
            }
        }
        lock_root.create_dir()?;
    }

    // Ok, if that didn't work just write it out
    lock_root
        .open_rw_exclusive_create(LOCKFILE_NAME, ws.gctx(), "Cargo.lock file")
        .and_then(|mut f| {
            f.file().set_len(0)?;
            f.write_all(out.as_bytes())?;
            Ok(())
        })
        .with_context(|| {
            format!(
                "failed to write {}",
                lock_root.as_path_unlocked().join(LOCKFILE_NAME).display()
            )
        })?;
    Ok(true)
}

fn resolve_to_string_orig(
    ws: &Workspace<'_>,
    resolve: &Resolve,
) -> (Option<String>, String, Filesystem) {
    // Load the original lock file if it exists.
    let lock_root = ws.lock_root();
    let orig = lock_root.open_ro_shared(LOCKFILE_NAME, ws.gctx(), "Cargo.lock file");
    let orig = orig.and_then(|mut f| {
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    });
    let out = serialize_resolve(resolve, orig.as_deref().ok());
    (orig.ok(), out, lock_root)
}

#[tracing::instrument(skip_all)]
fn serialize_resolve(resolve: &Resolve, orig: Option<&str>) -> String {
    let lock = resolve.to_lockfile();

    let mut out = String::new();

    // At the start of the file we notify the reader that the file is generated.
    // Specifically Phabricator ignores files containing "@generated", so we use that.
    let marker_line = "# This file is automatically @generated by Cargo.";
    let extra_line = "# It is not intended for manual editing.";
    out.push_str(marker_line);
    out.push('\n');
    out.push_str(extra_line);
    out.push('\n');
    // and preserve any other top comments
    if let Some(orig) = orig {
        let mut comments = orig.lines().take_while(|line| line.starts_with('#'));
        if let Some(first) = comments.next() {
            if first != marker_line {
                out.push_str(first);
                out.push('\n');
            }
            if let Some(second) = comments.next() {
                if second != extra_line {
                    out.push_str(second);
                    out.push('\n');
                }
                for line in comments {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }

    if let Some(version) = &lock.version {
        emit_value(&mut out, "version = ", version, "\n\n");
    }

    for dep in lock.package.as_ref().unwrap() {
        out.push_str("[[package]]\n");
        emit_package(dep, &mut out);
    }

    for dep in &lock.patch.unused {
        out.push_str("[[patch.unused]]\n");
        emit_package(dep, &mut out);
        out.push('\n');
    }

    if let Some(metadata) = &lock.metadata {
        // Serialize as a document to include the [metadata] header and quote keys.
        let doc = BTreeMap::from([("metadata", metadata)]);
        out.push_str(&toml::to_string(&doc).unwrap());
    }

    // Historical versions of Cargo in the old format accidentally left trailing
    // blank newlines at the end of files, so we just leave that as-is. For all
    // encodings going forward, though, we want to be sure that our encoded lock
    // file doesn't contain any trailing newlines so trim out the extra if
    // necessary.
    if resolve.version() >= ResolveVersion::V2 {
        while out.ends_with("\n\n") {
            out.pop();
        }
    }
    out
}

#[tracing::instrument(skip_all)]
fn are_equal_lockfiles(orig: &str, current: &str, ws: &Workspace<'_>) -> bool {
    // Avoid deserializing lockfiles when their contents already match.
    if orig.lines().eq(current.lines()) {
        return true;
    }

    // If we want to try and avoid updating the lock file, parse both and
    // compare them; since this is somewhat expensive, don't do it in the
    // common case where we can update lock files.
    if !ws.gctx().lock_update_allowed() {
        let res: CargoResult<bool> = (|| {
            let old: TomlLockfile = toml::from_str(orig)?;
            let new: TomlLockfile = toml::from_str(current)?;
            Ok(into_resolve(old, orig, ws)? == into_resolve(new, current, ws)?)
        })();
        if let Ok(true) = res {
            return true;
        }
    }

    false
}

fn emit_package(dep: &TomlLockfileDependency, out: &mut String) {
    emit_string(out, "name = ", &dep.name, "\n");
    emit_string(out, "version = ", &dep.version, "\n");
    if let Some(source) = &dep.source {
        emit_string(out, "source = ", source.source_str(), "\n");
    }
    if let Some(checksum) = &dep.checksum {
        emit_string(out, "checksum = ", checksum, "\n");
    }

    if let Some(dependencies) = &dep.dependencies {
        if !dependencies.is_empty() {
            out.push_str("dependencies = [\n");
            for child in dependencies {
                if child.version.is_none() && child.source.is_none() {
                    // Avoid formatting the package ID when it is just the name.
                    emit_string(out, " ", &child.name, ",\n");
                } else {
                    emit_value(out, " ", child, ",\n");
                }
            }
            out.push_str("]\n");
        }
        out.push('\n');
    } else if let Some(replace) = &dep.replace {
        emit_value(out, "replace = ", replace, "\n\n");
    }
}

fn emit_string(out: &mut String, prefix: &str, value: &str, suffix: &str) {
    // TOML writes a basic string verbatim in the common case. Leave escaping
    // and the choice of alternate delimiters to the serializer.
    if value
        .bytes()
        .any(|b| b.is_ascii_control() || matches!(b, b'"' | b'\\'))
    {
        return emit_value(out, prefix, &value, suffix);
    }
    out.push_str(prefix);
    out.push('"');
    out.push_str(value);
    out.push('"');
    out.push_str(suffix);
}

fn emit_value(out: &mut String, prefix: &str, value: &impl serde::Serialize, suffix: &str) {
    out.push_str(prefix);
    value
        .serialize(toml::ser::ValueSerializer::new(out))
        .unwrap();
    out.push_str(suffix);
}

#[test]
fn dependency_strings_match_toml_serializer() {
    let mut dep: TomlLockfileDependency = toml::from_str(
        r#"name = "root"
version = "1.0.0"
dependencies = ["simple", "same 1.0.0", "same 1.0.0 (registry+https://example.test/index)"]
"#,
    )
    .unwrap();
    let children = dep.dependencies.as_mut().unwrap();
    let mut source_only = children[2].clone();
    source_only.version = None;
    children.push(source_only);
    for name in ["", "a'b", "a\\b\"c", "a\r\nb", "café", "😀"] {
        children.push(name.parse().unwrap());
    }
    for byte in 0..=u8::MAX {
        let mut child = children[0].clone();
        child.name = format!("a{}b", char::from(byte));
        children.push(child);
    }
    let mut expected = String::from("name = \"root\"\nversion = \"1.0.0\"\ndependencies = [\n");
    for child in children.iter() {
        emit_value(&mut expected, " ", child, ",\n");
    }
    expected.push_str("]\n\n");
    let mut actual = String::new();
    emit_package(&dep, &mut actual);
    assert_eq!(actual, expected);
}

#[test]
fn replacement_preserves_source_spelling_and_spacing() {
    // The parsed URL would percent-encode the quote in the branch name.
    let entry = r#"name = "member"
version = "1.0.0"
source = 'git+https://example.test/repo?branch=a"b'
replace = "member 1.0.0 (registry+https://example.test/index)"

"#;
    let dep = toml::from_str(entry).unwrap();
    let mut out = String::new();
    emit_package(&dep, &mut out);
    assert_eq!(out, entry);
}
