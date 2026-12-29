//! Reuse immutable host queries across empty target directories. The
//! workspace's .rustc_info.json is never a source for these records.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output};

use cargo_util::ProcessBuilder;

use super::{
    ContentHash, KeyHasher, can_execute, immutable::ImmutableRoots, memo::Memo,
    options::probe_flags,
};
use crate::{CargoResult, GlobalContext};

const LIMIT: usize = 16 * 1024;
const DIRECTORY: &str = ".rustc-probes-v1";
const COMPILER_DOMAIN: &str = "rustc-host-probes-v1";
const COMMAND_DOMAIN: &str = "rustc-host-command-v1";

#[derive(Debug, Clone, Copy)]
enum Scope {
    Host,
    Session,
    Mounted,
}

#[derive(Debug)]
pub(crate) struct Shared {
    scope: Scope,
    directory: PathBuf,
    compiler: PathBuf,
    evidence: ContentHash,
}

/// The environment of an immutable host probe must not select a different
/// compiler, load mutable libraries, or introduce target-specific flags.
fn unsupported_environment(name: &str, value: &OsStr) -> bool {
    matches!(
        name,
        "RUSTC"
            | "RUSTUP_HOME"
            | "RUSTUP_TOOLCHAIN"
            | "RUST_TARGET_PATH"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
    ) || (!value.is_empty()
        && (name.starts_with("LD_")
            || matches!(
                name,
                "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" | "CARGO_BUILD_RUSTFLAGS"
            )
            || (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"))))
}

// A shared probe bypasses the normal PATH search, even on a memo miss.
// Only skip absent candidates. A symlink loop can stop the normal search
// before it reaches a later compiler.
fn probe_compiler(search: &OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(search) {
        if !dir.is_absolute() {
            return None;
        }
        let candidate = dir.join("rustc");
        match candidate.symlink_metadata() {
            Ok(meta) => return meta.is_file().then_some(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        }
    }
    None
}

impl Shared {
    pub(crate) fn new(gctx: &GlobalContext, rustc: &Path) -> Option<Self> {
        if !gctx.cli_unstable().build_cache
            || rustc != Path::new("rustc")
            || gctx.build_config().ok()?.rustc.is_some()
            || gctx
                .get::<Option<crate::context::StringList>>(["build", "rustflags"])
                .ok()?
                .is_some_and(|flags| !probe_flags(flags.as_slice()))
            // apply_env_config puts effective overrides into the command.
            // key() hashes their exact spellings, including relative values
            // resolved against a checkout. PATH is special: executable
            // discovery here searches the parent process's PATH.
            || gctx.env_config().ok()?.iter().any(|(name, value)| {
                matches!(name.as_str(), "PATH" | "MAKEFLAGS" | "MFLAGS" | "CARGO_MAKEFLAGS")
                    || unsupported_environment(name, value)
            })
            || gctx.jobserver_from_env().is_some()
        {
            return None;
        }
        let roots = ImmutableRoots::new(crate::shared_storage::tier::immutable_roots(gctx).ok()?);
        let compiler = probe_compiler(gctx.get_env_os("PATH")?)?;
        let mut hash = KeyHasher::new(COMPILER_DOMAIN);
        if let Some(layout) = &gctx.virtual_paths {
            let physical = compiler.parent()?.parent()?;
            let logical = layout.probe_toolchain(physical)?;
            hash.field("mounted-sysroot", logical.as_os_str().as_encoded_bytes());
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "the compiler inherits the process environment, including non-UTF8 values"
        )]
        let mut env: Vec<_> = std::env::vars_os().collect();
        env.sort_unstable();
        for (name, value) in env {
            match name.to_str()? {
                name if unsupported_environment(name, &value) => return None,
                // Bare rustc does not consult Cargo's output directories.
                "CARGO_TARGET_DIR" | "CARGO_BUILD_TARGET_DIR" | "CARGO_BUILD_BUILD_DIR" => continue,
                // The launcher and check proof channel allocate a private
                // temporary path on every invocation, independent of rustc.
                "__CARGO_VIRTUAL_PRIVATE" | "__CARGO_VIRTUAL_CHECK_GENERATION" => continue,
                name if super::environment::SESSION.contains(&name)
                    || super::environment::TEMPORARY_DIRECTORY.contains(&name) =>
                {
                    continue;
                }
                _ => {}
            }
            hash.field("name", name.as_encoded_bytes());
            hash.field("value", value.as_encoded_bytes());
        }
        // Unsupported compiler options should not pay for hashing rustc.
        compiler_identity(&roots, &compiler, &mut hash)?;
        Some(Self {
            scope: if gctx.virtual_paths.is_some() {
                Scope::Mounted
            } else if gctx.get_env_os("__CARGO_VIRTUAL_ROOT").is_some() {
                Scope::Session
            } else {
                Scope::Host
            },
            directory: gctx.cargo_home().as_path_unlocked().join(DIRECTORY),
            compiler,
            evidence: hash.finish_hash(),
        })
    }

    pub(crate) fn output(
        &self,
        cmd: &ProcessBuilder,
        extra: u64,
        rustflags: &[String],
        after_cfg: bool,
    ) -> Option<CargoResult<Output>> {
        if !probe_flags(rustflags)
            || cmd.get_program() != "rustc"
            || cmd.get_arg0().is_some()
            || cmd.get_cwd().is_some()
            // A local spelling of argv[0] can affect sysroot inference.
            || !matches!(Path::new("rustc").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            || probe_compiler(&cmd.get_env("PATH")?)?.as_os_str() != self.compiler.as_os_str()
        {
            return None;
        }
        let key = self.key(cmd, extra);
        // A direct-mapped table bounds persistent storage to 256 small files.
        // The launcher, pre-adoption session check and mounted command can
        // all run for one checkout. Never let those records evict each other.
        let query = cmd.get_args().next()?.to_str()?;
        let partition = match (query, self.scope) {
            ("-vV", Scope::Host) => 0,
            ("-vV", Scope::Session) => 32,
            ("-vV", Scope::Mounted) => 64,
            ("--print=sysroot", Scope::Host) => 96,
            ("--print=sysroot", Scope::Session) => 128,
            (_, Scope::Session) => 160,
            (_, Scope::Host) => 192,
            (_, Scope::Mounted) => 224,
        };
        // Both host queries may have flags, before and after matching cfg.
        // Give each pass half the partition so they cannot evict each other.
        let hash = u8::from_str_radix(&key.to_hex().as_str()[..2], 16).ok()?;
        let slot = if query == "-" {
            (hash & 15) | (u8::from(after_cfg) << 4)
        } else {
            hash & 31
        };
        let name = format!("{:02x}", slot | partition);
        let memo = Memo::open(self.directory.clone(), &name, key)?;
        if let Some(stdout) = memo.read_text(LIMIT) {
            tracing::debug!(target: "cargo::util::rustc", %cmd, "reused immutable compiler probe");
            return Some(Ok(Output {
                status: ExitStatus::from_raw(0),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            }));
        }
        // Do not execute a second PATH search on the way to writing the memo.
        tracing::debug!(target: "cargo::util::rustc", "running {}", cmd);
        let result = cmd.clone().program(&self.compiler).arg0("rustc").output();
        if let Ok(output) = &result
            && output.status.success()
            && output.stderr.is_empty()
            && !output.stdout.is_empty()
            && output.stdout.len() <= LIMIT
            && let Ok(text) = std::str::from_utf8(&output.stdout)
        {
            let _ = memo.write_text(text);
        }
        Some(result)
    }

    fn key(&self, cmd: &ProcessBuilder, extra: u64) -> ContentHash {
        let mut hash = KeyHasher::new(COMMAND_DOMAIN);
        hash.hash_field("compiler", b"", self.evidence);
        hash.field("extra", &extra.to_le_bytes());
        for arg in cmd.get_args() {
            hash.field("arg", arg.as_encoded_bytes());
        }
        for (name, value) in cmd.get_envs() {
            hash.str_field("name", name);
            match value {
                Some(v) => hash.field("value", v.as_encoded_bytes()),
                None => hash.field("remove", b""),
            }
        }
        hash.finish_hash()
    }
}

/// Only admit direct toolchains, without a script, rustup proxy or symlink
/// choosing a different compiler depending on the current directory.
fn compiler_identity(roots: &ImmutableRoots, exe: &Path, hash: &mut KeyHasher) -> Option<()> {
    let sysroot = exe.parent()?.parent()?;
    if !exe.ends_with("bin/rustc")
        || !exe.is_absolute()
        || roots.resolve(exe)?.as_os_str() != exe.as_os_str()
        || !can_execute(exe)
        || !exe.metadata().ok()?.permissions().readonly()
    {
        return None;
    }
    let lib = roots.library_directory(&sysroot.join("lib"))?;
    if lib != sysroot.join("lib") {
        return None;
    }
    let driver = dependency(roots, exe, &lib, "librustc_driver-")?;
    let llvm = dependency(roots, &driver, &lib, "libLLVM")?;
    hash.field("path", exe.as_os_str().as_encoded_bytes());
    hash.hash_field("compiler", b"", super::file_digest(exe)?);
    hash.field("driver", driver.as_os_str().as_encoded_bytes());
    hash.field("llvm", llvm.as_os_str().as_encoded_bytes());
    Some(())
}

/// Read only the dynamic loader's program headers, tags and selected strings.
/// Require a conventional ELF64 installation that searches its own immutable
/// library directory first. Never infer the dependency from a filename alone.
fn dependency(roots: &ImmutableRoots, exe: &Path, lib: &Path, prefix: &str) -> Option<PathBuf> {
    fn word(bytes: &[u8], offset: usize) -> Option<u64> {
        Some(u64::from_le_bytes(
            bytes.get(offset..offset + 8)?.try_into().ok()?,
        ))
    }
    let file = fs::File::open(exe).ok()?;
    let mut header = [0; 64];
    file.read_exact_at(&mut header, 0).ok()?;
    if !header.starts_with(b"\x7fELF\x02\x01") || header[54..56] != 56u16.to_le_bytes() {
        return None;
    }
    let count = u16::from_le_bytes([header[56], header[57]]);
    if count > 128 {
        return None;
    }
    let mut headers = vec![0; usize::from(count) * 56];
    file.read_exact_at(&mut headers, word(&header, 32)?).ok()?;
    let dynamic = headers
        .chunks_exact(56)
        .find(|ph| ph[..4] == 2u32.to_le_bytes())?; // PT_DYNAMIC
    let len = word(dynamic, 32)?;
    if len > 4096 || len % 16 != 0 {
        return None;
    }
    let mut table = vec![0; len as usize];
    file.read_exact_at(&mut table, word(dynamic, 8)?).ok()?;
    let tags = table.chunks_exact(16).take_while(|t| t[..8] != [0; 8]);
    let value = |tag: u64| word(tags.clone().find(|t| t[..8] == tag.to_le_bytes())?, 8);
    let address = value(5)?; // DT_STRTAB
    let size = value(10)?; // DT_STRSZ
    let start = headers.chunks_exact(56).find_map(|ph| {
        if ph[..4] != 1u32.to_le_bytes() {
            return None;
        } // PT_LOAD
        let offset = address.checked_sub(word(ph, 16)?)?;
        if size > word(ph, 32)?.checked_sub(offset)? {
            return None;
        }
        word(ph, 8)?.checked_add(offset)
    })?;
    let string = |offset: u64| {
        let mut bytes = [0; 4096];
        let len = size.checked_sub(offset)?.min(bytes.len() as u64) as usize;
        file.read_exact_at(&mut bytes[..len], start.checked_add(offset)?)
            .ok()?;
        let end = bytes[..len].iter().position(|&b| b == 0)?;
        std::str::from_utf8(&bytes[..end]).ok().map(str::to_owned)
    };
    let search = string(value(29).or_else(|| value(15))?)?; // DT_RUNPATH or DT_RPATH
    let first = search.split(':').next()?;
    let directory = if let Some(rest) = first.strip_prefix("$ORIGIN/") {
        exe.parent()?.join(rest)
    } else if first == "$ORIGIN" {
        exe.parent()?.to_owned()
    } else {
        PathBuf::from(first)
    };
    if !directory.is_absolute()
        || roots.resolve(&directory)? != lib
        || lib.join("glibc-hwcaps").try_exists().ok()?
    {
        return None;
    }
    let mut found = None;
    for entry in tags.filter(|t| t[..8] == 1u64.to_le_bytes()) {
        // DT_NEEDED
        let name = string(word(entry, 8)?)?;
        if name.starts_with(prefix) {
            if found.is_some() || name.contains(['/', '$']) {
                return None;
            }
            let path = roots.resolve(&lib.join(name))?;
            if !path.is_file() {
                return None;
            }
            found = Some(path);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn probe_compiler_requires_unambiguous_path_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let compiler = bin.join("rustc");
        fs::write(&compiler, b"compiler").unwrap();
        let find = |first: &Path| probe_compiler(&std::env::join_paths([first, &bin]).unwrap());
        assert_eq!(find(tmp.path()), Some(compiler));
        assert_eq!(find(Path::new("relative")), None);
        assert_eq!(find(Path::new("")), None);
        let loop_dir = tmp.path().join("loop");
        symlink("loop", &loop_dir).unwrap();
        assert_eq!(find(&loop_dir), None);
        let earlier = tmp.path().join("rustc");
        symlink("missing", &earlier).unwrap();
        assert_eq!(find(tmp.path()), None);
        fs::remove_file(&earlier).unwrap();
        fs::create_dir(&earlier).unwrap();
        assert_eq!(find(tmp.path()), None);
    }

    fn elf(lib: &Path, dependency: &str) -> Vec<u8> {
        let mut data = vec![0; 1024];
        data[..6].copy_from_slice(b"\x7fELF\x02\x01");
        data[54] = 56;
        data[56] = 2;
        for (offset, value) in [
            (32, 64u64),
            (64, 1),
            (96, 1024),
            (120, 2),
            (128, 176),
            (152, 80),
            (176, 5),
            (184, 256),
            (192, 10),
            (200, 768),
            (208, 29),
            (216, 0),
            (224, 1),
            (232, 512),
        ] {
            data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        let path = lib.as_os_str().as_encoded_bytes();
        data[256..256 + path.len()].copy_from_slice(path);
        data[768..768 + dependency.len()].copy_from_slice(dependency.as_bytes());
        data
    }

    #[test]
    fn requires_direct_immutable_compiler_and_driver() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let sysroot = root.join("toolchain");
        let exe = sysroot.join("bin/rustc");
        let driver = sysroot.join("lib/librustc_driver-111.so");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(driver.parent().unwrap()).unwrap();
        let lib = sysroot.join("lib");
        fs::write(&exe, elf(&lib, "librustc_driver-111.so")).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o555)).unwrap();
        let roots = ImmutableRoots::new([root.clone()]);
        let identity = |path: &Path| compiler_identity(&roots, path, &mut KeyHasher::new("test"));
        assert!(identity(&exe).is_none());
        fs::set_permissions(&sysroot, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(identity(&exe).is_none());
        fs::write(&driver, elf(&lib, "libLLVM.so")).unwrap();
        assert!(identity(&exe).is_none());
        let llvm = lib.join("libLLVM.so");
        fs::write(&llvm, b"llvm").unwrap();
        assert!(identity(&exe).is_some());
        fs::write(&driver, elf(Path::new("/usr/lib"), "libLLVM.so")).unwrap();
        assert!(identity(&exe).is_none());
        fs::write(&driver, elf(&lib, "libLLVM.so")).unwrap();
        fs::remove_file(&llvm).unwrap();
        symlink("/bin/sh", &llvm).unwrap();
        assert!(identity(&exe).is_none());
        fs::remove_file(&llvm).unwrap();
        fs::write(&llvm, b"llvm").unwrap();
        let alias = root.join("alias");
        symlink(&sysroot, &alias).unwrap();
        assert!(identity(&alias.join("bin/rustc")).is_none());
        fs::remove_file(&driver).unwrap();
        symlink("/bin/sh", &driver).unwrap();
        assert!(identity(&exe).is_none());
        fs::remove_file(&exe).unwrap();
        fs::write(&exe, b"#!/bin/sh\0librustc_driver-111.so\0").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(identity(&exe).is_none());
        fs::set_permissions(&sysroot, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn distinguishes_compiler_argv_environment_and_kind() {
        let mut shared = Shared {
            scope: Scope::Host,
            directory: PathBuf::new(),
            compiler: PathBuf::new(),
            evidence: ContentHash::of_bytes(b"one"),
        };
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.arg("-vV");
        let first = shared.key(&cmd, 0);
        assert_ne!(first, shared.key(&cmd, 1));
        assert_ne!(first, shared.key(cmd.clone().arg("--print=cfg"), 0));
        assert_ne!(first, shared.key(cmd.clone().env_remove("RUSTC_LOG"), 0));
        assert_ne!(
            shared.key(cmd.clone().env("A", ""), 0),
            shared.key(cmd.clone().env_remove("A"), 0)
        );
        shared.evidence = ContentHash::of_bytes(b"two");
        assert_ne!(first, shared.key(&cmd, 0));
    }

    #[test]
    fn bounded_private_records_reject_corruption_and_collisions() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("probes");
        let file = dir.join("12");
        let memo = |compiler: &[u8]| Memo::open(dir.clone(), "12", ContentHash::of_bytes(compiler));
        let a = memo(b"a").unwrap();
        let b = memo(b"b").unwrap();
        a.write_text("rustc").unwrap();
        assert_eq!(a.read_text(5).as_deref(), Some("rustc"));
        assert_eq!(a.read_text(4), None);
        assert_eq!(b.read_text(LIMIT), None);
        let mut bytes = fs::read(&file).unwrap();
        bytes[64] ^= 1;
        fs::write(&file, bytes).unwrap();
        assert_eq!(a.read_text(LIMIT), None);
        a.write_text("rustc").unwrap();
        fs::rename(&file, dir.join("other")).unwrap();
        symlink("other", &file).unwrap();
        assert_eq!(a.read_text(LIMIT), None);
        b.write_text("version").unwrap();
        assert_eq!(a.read_text(LIMIT), None);
        assert_eq!(b.read_text(LIMIT).as_deref(), Some("version"));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(b.read_text(LIMIT), None);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(memo(b"b").is_none());
    }
}
