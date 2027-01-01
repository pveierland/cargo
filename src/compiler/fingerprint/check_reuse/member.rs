//! Inputs for a workspace library compiled as a dependency. Capture the
//! command independently of the files, which may still be pipelined when
//! Cargo prepares the job.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};

use cargo_util::ProcessBuilder;
use cargo_util::collections::HashMap;

use super::{digest_header, open_regular_with_len};

const COMMAND_DOMAIN: &[u8] = b"cargo-check-member-command-v1";
const INPUT_DOMAIN: &[u8] = b"cargo-check-member-inputs-v1";
const MAX_IMPORTS: usize = 1024;
const MAX_IMPORT_BYTES: u64 = 256 << 20;
const MAX_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 32;
const MAX_SOURCE_BYTES: u64 = 32 << 20;

pub(in crate::compiler) struct MemberInputs {
    command: blake3::Hash,
    directories: Vec<PathBuf>,
    imports: Vec<PathBuf>,
}

impl MemberInputs {
    pub(in crate::compiler) fn new(cmd: &ProcessBuilder, build: &Path) -> Option<Self> {
        let cwd = cmd.get_cwd()?;
        if cmd.get_arg0().is_some() || !cwd.is_absolute() || !build.is_absolute() {
            return None;
        }
        let mut hash = blake3::Hasher::new();
        hash.update(COMMAND_DOMAIN);
        let mut field = |value: &OsStr| {
            let bytes = value.as_encoded_bytes();
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        };
        field(cmd.get_program());
        field(cwd.as_os_str());
        field(build.as_os_str());

        let mut directories = vec![cwd.to_owned(), build.to_owned()];
        let mut imports = Vec::new();
        let mut names = HashMap::default();
        // No custom rustflags, script flags or wrappers are eligible.
        // Ignore Cargo's display preferences only in its formatting block.
        // No diagnostics may accompany the resulting proof.
        let mut formatting = false;
        let mut args = cmd.get_args().inspect(|arg| {
            if formatting && let Some(value) = arg.to_str() {
                if let Some(options) = value.strip_prefix(crate::compiler::RUSTC_JSON)
                    && options.split(',').all(|option| {
                        matches!(
                            option,
                            "" | "diagnostic-short"
                                | "diagnostic-unicode"
                                | "diagnostic-no-graphics"
                        )
                    })
                {
                    field(OsStr::new(crate::compiler::RUSTC_JSON));
                    return;
                }
                if value == "-Zterminal-urls=yes"
                    || value
                        .strip_prefix("--diagnostic-width=")
                        .is_some_and(|n| n.parse::<usize>().is_ok())
                {
                    return;
                }
            }
            formatting = *arg == "--error-format=json";
            field(arg);
        });
        while let Some(arg) = args.next() {
            let arg = arg.to_str()?;
            if arg == "--extern" {
                let (name, path) = args.next()?.to_str()?.split_once('=')?;
                let path = Path::new(path);
                if imports.len() == MAX_IMPORTS
                    || name.is_empty()
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    || !below(build, path)
                    || !matches!(path.extension()?.to_str()?, "rmeta" | "rlib")
                {
                    return None;
                }
                // A non-pipelined invocation can pass both products of the
                // same crate. Never accept a choice between two libraries.
                if let Some(previous) = names.insert(name, Some(path)) {
                    let previous = previous?;
                    if previous.with_extension("") != path.with_extension("")
                        || previous.extension() == path.extension()
                    {
                        return None;
                    }
                    names.insert(name, None);
                }
                imports.push(path.to_owned());
            } else if arg == "-L" {
                // The recursive proof covers the libraries on these paths.
                let path = Path::new(args.next()?.to_str()?.strip_prefix("dependency=")?);
                if directories.len() >= MAX_IMPORTS || !below(build, path) {
                    return None;
                }
                directories.push(path.to_owned());
            } else if arg.starts_with("--extern") || arg.starts_with("-L") || arg.starts_with('@') {
                return None;
            }
        }
        Some(Self {
            command: hash.finalize(),
            directories,
            imports,
        })
    }

    pub(in crate::compiler) fn digest(&self, package: &Path) -> Option<blake3::Hash> {
        let mut hash = BufWriter::with_capacity(64 << 10, blake3::Hasher::new());
        self.digest_with(package, &mut hash)
    }

    /// Use the fresh receipt writer before the outer frame starts. Finish
    /// this digest independently and leave the writer empty for that frame.
    /// A failed read aborts the entire receipt.
    pub(super) fn digest_with(
        &self,
        package: &Path,
        hash: &mut BufWriter<blake3::Hasher>,
    ) -> Option<blake3::Hash> {
        if !physical(package)
            || self
                .directories
                .iter()
                .any(|dir| !physical(dir) || !dir.is_dir())
        {
            return None;
        }
        hash.write_all(INPUT_DOMAIN).ok()?;
        hash.write_all(self.command.as_bytes()).ok()?;
        hash.write_all(&(self.imports.len() as u64).to_le_bytes())
            .ok()?;
        let mut remaining = MAX_IMPORT_BYTES;
        for path in &self.imports {
            if !physical(path) || file(hash, path, &mut remaining)? == 0 {
                return None;
            }
        }
        let root = package.as_os_str().as_encoded_bytes();
        hash.write_all(&(root.len() as u64).to_le_bytes()).ok()?;
        hash.write_all(root).ok()?;
        let mut entries = MAX_ENTRIES;
        let mut bytes = MAX_SOURCE_BYTES;
        directory(hash, package, MAX_DEPTH, &mut entries, &mut bytes)?;
        hash.flush().ok()?;
        let digest = hash.get_ref().finalize();
        hash.get_mut().reset();
        Some(digest)
    }
}

fn below(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    })
}

// A lexical prefix is insufficient if a component redirects resolution.
fn physical(path: &Path) -> bool {
    fs::canonicalize(path).is_ok_and(|resolved| resolved.as_os_str() == path.as_os_str())
}

fn file(hash: &mut BufWriter<blake3::Hasher>, path: &Path, remaining: &mut u64) -> Option<u64> {
    let (file, len) = open_regular_with_len(path).ok()?;
    *remaining = remaining.checked_sub(len)?;
    digest_header(hash, path, len)?;
    (io::copy(&mut file.take(len + 1), hash).ok()? == len).then_some(len)
}

// Charge names before sorting so even a single enormous directory is
// bounded. Include empty directories and every entry, including .git and
// target. A new sibling module can change resolution without appearing in
// the previous dep-info.
fn directory(
    hash: &mut BufWriter<blake3::Hasher>,
    path: &Path,
    depth: usize,
    entries: &mut usize,
    bytes: &mut u64,
) -> Option<()> {
    let depth = depth.checked_sub(1)?;
    let mut children = Vec::new();
    for child in fs::read_dir(path).ok()? {
        *entries = entries.checked_sub(1)?;
        children.push(child.ok()?.file_name());
    }
    children.sort_unstable();
    digest_header(hash, path, children.len() as u64)?;
    for child in children {
        let child = path.join(child);
        let kind = child.symlink_metadata().ok()?.file_type();
        hash.write_all(&[u8::from(kind.is_dir())]).ok()?;
        if kind.is_dir() {
            directory(hash, &child, depth, entries, bytes)?;
        } else if kind.is_file() {
            file(hash, &child, bytes)?;
        } else {
            return None;
        }
    }
    Some(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_cargo_display_arguments_are_ignored() {
        let root = Path::new("/project");
        let command = |json: &str, rest: &[&str]| {
            let mut cmd = ProcessBuilder::new("rustc");
            cmd.cwd(root)
                .arg("--error-format=json")
                .arg(json)
                .args(rest);
            MemberInputs::new(&cmd, root).unwrap().command
        };
        let base = crate::compiler::RUSTC_JSON;
        let original = command(base, &["--crate-type", "lib"]);
        assert_eq!(
            original,
            command(
                &format!("{base},diagnostic-short"),
                &[
                    "--diagnostic-width=120",
                    "-Zterminal-urls=yes",
                    "--crate-type",
                    "lib",
                ]
            )
        );
        assert_ne!(
            original,
            command(&format!("{base},timings"), &["--crate-type", "lib"])
        );
        assert_ne!(
            original,
            command(base, &["--crate-type", "lib", "--diagnostic-width=120"])
        );
    }

    #[test]
    fn command_and_pipelined_imports() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let package = root.join("member");
        fs::create_dir(&package).unwrap();
        let build = root.join("target");
        let path = build.join("libdep.rmeta");
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.cwd(&root)
            .arg("--extern")
            .arg(format!("dep={}", path.display()));
        let inputs = MemberInputs::new(&cmd, &build).unwrap();
        assert!(inputs.digest(&package).is_none());
        fs::create_dir(&build).unwrap();
        fs::write(&path, b"one").unwrap();
        let before = inputs.digest(&package).unwrap();
        cmd.arg("-Dwarnings");
        let changed = MemberInputs::new(&cmd, &build).unwrap();
        assert_ne!(before, changed.digest(&package).unwrap());
        fs::write(&path, b"two").unwrap();
        assert_ne!(before, inputs.digest(&package).unwrap());
        fs::rename(&path, build.join("other")).unwrap();
        symlink("other", &path).unwrap();
        assert!(inputs.digest(&package).is_none());
        cmd.arg("--extern").arg("proc_macro");
        assert!(MemberInputs::new(&cmd, &build).is_none());
    }

    #[test]
    fn member_inputs_leave_a_fresh_receipt_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let package = root.join("member");
        fs::create_dir(&package).unwrap();
        let import = root.join("libdep.rmeta");
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.cwd(&root)
            .arg("--extern")
            .arg(format!("dep={}", import.display()));
        let inputs = MemberInputs::new(&cmd, &root).unwrap();
        let mut writer = super::super::verification_buffer();
        for size in [1, writer.capacity() + 1, 3] {
            fs::write(&import, vec![42; size]).unwrap();
            let expected = inputs.digest(&package).unwrap();
            assert_eq!(inputs.digest_with(&package, &mut writer), Some(expected));
            assert!(writer.buffer().is_empty());
            assert_eq!(writer.get_ref().finalize(), blake3::hash(b""));
        }
    }

    #[test]
    fn package_includes_hidden_and_empty_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut cmd = ProcessBuilder::new("rustc");
        let inputs = MemberInputs::new(cmd.cwd(&root), &root).unwrap();
        let before = inputs.digest(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        let empty = inputs.digest(&root).unwrap();
        assert_ne!(before, empty);
        fs::write(root.join(".git/config"), b"").unwrap();
        assert_ne!(empty, inputs.digest(&root).unwrap());
        symlink(".git", root.join("target")).unwrap();
        assert!(inputs.digest(&root).is_none());
    }
}
