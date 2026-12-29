//! Reuse of packages with inputs in directories that never change.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, paths, project};

const REGDEP: &str = "[RUNNING] [..]rustc --crate-name regdep [..]";

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A directory with one entry for each version of a library.
struct Store {
    root: PathBuf,
}

impl Store {
    /// Create the directory and declare it in the configuration of the user.
    fn new() -> Self {
        Self::at(paths::root().join("store"))
    }

    fn at(root: PathBuf) -> Self {
        std::fs::create_dir_all(&root).unwrap();
        let config = paths::cargo_home().join("config.toml");
        let mut contents = std::fs::read_to_string(&config).unwrap_or_default();
        contents.push_str(&format!("\n[storage]\nimmutable-roots = [{root:?}]\n"));
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, contents).unwrap();
        Self { root }
    }

    /// Add an entry with the file `value`.
    fn add(&self, name: &str, value: &str) -> PathBuf {
        let entry = self.root.join(name);
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("value"), value).unwrap();
        std::fs::write(entry.join("libnative.a"), "!<arch>\n").unwrap();
        set_mode(&entry, 0o555);
        entry
    }
}

impl Drop for Store {
    /// Allow the next run of the test to remove the entries.
    fn drop(&mut self) {
        for entry in std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
        {
            set_mode(&entry.path(), 0o755);
        }
    }
}

/// The macro inspects an ancestor of an included file and also reads
/// the directory. Both observations must fit in a single index entry.
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn macro_inspects_and_lists_an_immutable_entry() {
    use super::macros::{CONSUMER, assert_value, cargo, lock_absolute_fixtures, worktree};

    let _lock = lock_absolute_fixtures();
    let fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let store = Store::at(root.join("store"));
    let entry = store.add("entry", "value");
    let body = format!(
        r#"
        assert!(std::fs::metadata({entry:?}).unwrap().is_dir());
        let count = std::fs::read_dir({entry:?}).unwrap().count() as u32;
        let cwd = std::env::current_dir().unwrap();
        let sibling = cwd.parent().unwrap().join("store");
        if sibling.is_dir() {{ count }} else {{ count + 1 }}
        "#
    );
    let checkout = |name: &str| {
        let p = worktree(root.join(name).to_str().unwrap(), &body);
        p.change_file("consumer/src/lib.rs", &format!(
            "pub const DATA: &[u8] = include_bytes!({:?}); pub fn value() -> u32 {{ probe::value!() }}",
            entry.join("value")
        ));
        p
    };

    // These workspaces are outside the usual cit search boundary.
    let build = |p: &cargo_test_support::Project| {
        let mut cmd = cargo(p, "build");
        cmd.env("__CARGO_TEST_ROOT", &root);
        cmd
    };
    let p = checkout("workspace");
    build(&p).with_stderr_contains(CONSUMER).run();
    assert_value(&p, 2);
    // Force a fresh target without changing any input location.
    std::fs::rename(p.root().join("target"), root.join("saved")).unwrap();
    build(&p).with_stderr_does_not_contain(CONSUMER).run();
    assert_value(&p, 2);

    // The absolute include still points to the same immutable entry, but
    // the macro's computed sibling is no longer its parent.
    let moved = checkout("other/workspace");
    build(&moved).with_stderr_contains(CONSUMER).run();
    assert_value(&moved, 3);
}

/// A mutable ancestor of an immutable include can also be a macro input.
/// Changing just the target directory's name changes the computed lookup,
/// even when the two target directories have the same depth and parent.
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn macro_computes_an_include_ancestor_from_the_output_directory() {
    use super::macros::{CONSUMER, cargo, lock_absolute_fixtures, worktree};

    let _lock = lock_absolute_fixtures();
    let fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let store = Store::at(root.join("first/store"));
    let entry = store.add("entry", "unchanged");
    std::fs::create_dir(root.join("second")).unwrap();
    set_mode(&root.join("first"), 0o755);
    set_mode(&root.join("second"), 0o775);

    let p = worktree(
        "workspace",
        r#"
        use std::os::unix::fs::PermissionsExt;
        let mut args = std::env::args_os();
        assert!(args.any(|arg| arg == "--out-dir"));
        let out = std::path::PathBuf::from(args.next().unwrap());
        let profile = out.ancestors().find(|dir| dir.ends_with("debug")).unwrap();
        let target = profile.parent().unwrap();
        let sibling = target.parent().unwrap().parent().unwrap().join(target.file_stem().unwrap());
        let mode = std::fs::metadata(sibling).unwrap().permissions().mode();
        if mode & 0o020 == 0 { 17 } else { 23 }
        "#,
    );
    p.change_file("consumer/src/lib.rs", &format!(
        "pub const DATA: &[u8] = include_bytes!({:?}); pub fn value() -> u32 {{ probe::value!() }}",
        entry.join("value")
    ));
    for (target, run, value) in [
        ("first.build", "producer", "17\n"),
        ("first.build", "same", "17\n"),
        ("second.build", "moved", "23\n"),
    ] {
        let dir = root.join("targets").join(target);
        let mut cmd = cargo(&p, "build");
        cmd.arg("--target-dir").arg(&dir);
        if run == "same" {
            cmd.with_stderr_does_not_contain(CONSUMER);
        } else {
            cmd.with_stderr_contains(CONSUMER);
        }
        cmd.run();
        p.process(dir.join("debug/app"))
            .with_stdout_data(value)
            .run();
        std::fs::rename(dir, root.join(run)).unwrap();
    }
}

/// Publish a library whose dependency names a native library directory.
fn publish_native() {
    Package::new("native-sys", "0.1.0")
        .file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo::rerun-if-env-changed=NATIVE_DIR");
                let dir = std::env::var("NATIVE_DIR").unwrap();
                println!("cargo::rustc-link-search=native={dir}");
            }
            "#,
        )
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    Package::new("regdep", "0.1.0")
        .dep("native-sys", "0.1.0")
        .file(
            "src/lib.rs",
            r#"
            #[link(name = "native", kind = "static")] extern "C" {}
            pub fn value() -> u32 { native_sys::value() }
            "#,
        )
        .publish();
}

fn native(root: &str, directory: &Path) -> Execs {
    let p = project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            regdep = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "pub fn value() -> u32 { regdep::value() }")
        .build();
    let mut cmd = p.cargo("build -v -Zbuild-cache");
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("NATIVE_DIR", directory);
    cmd
}

fn compiles(mut cmd: Execs) {
    cmd.with_stderr_contains(REGDEP).run();
}

fn reuses(mut cmd: Execs) {
    cmd.with_stderr_does_not_contain(REGDEP).run();
}

#[cargo_test]
fn native_library_directory() {
    publish_native();
    let store = Store::new();
    let one = store.add("one", "");
    compiles(native("first", &one));
    reuses(native("second", &one));
    compiles(native("other-entry", &store.add("two", "")));
}

/// The request contains the location that the link leads to.
#[cargo_test]
fn link_to_a_native_library_directory() {
    publish_native();
    let store = Store::new();
    let current = paths::root().join("current");
    symlink(store.add("one", ""), &current).unwrap();
    compiles(native("first", &current));
    reuses(native("second", &current));
    std::fs::remove_file(&current).unwrap();
    symlink(store.add("two", ""), &current).unwrap();
    compiles(native("updated", &current));
}

#[cargo_test]
fn unprotected_native_library_directories() {
    publish_native();
    let store = Store::new();
    let incomplete = store.add("incomplete", "");
    set_mode(&incomplete, 0o755);
    let open = store.add("open", "");
    set_mode(&open, 0o755);
    symlink(paths::root().join("libother.a"), open.join("libother.a")).unwrap();
    set_mode(&open, 0o555);
    std::fs::write(store.root.join("libnative.a"), "!<arch>\n").unwrap();
    for directory in [incomplete, open, store.root.clone()] {
        for worktree in ["first", "second"] {
            let name = directory.file_name().unwrap().to_str().unwrap();
            compiles(native(&format!("{name}-{worktree}"), &directory));
        }
    }
}

#[cargo_test]
fn project_configuration_cannot_declare_a_root() {
    let p = project()
        .file("src/lib.rs", "")
        .file(".cargo/config.toml", "[storage]\nimmutable-roots = ['/']\n")
        .build();
    p.cargo("check -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.immutable-roots must be configured by the user")
        .run();
}

#[cargo_test]
fn relative_root() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("check -Zbuild-cache")
        .args(&["--config", "storage.immutable-roots=['store']"])
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.immutable-roots needs absolute paths")
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod macros {
    use super::super::macros::{CONSUMER, Reuse, assert_value, build_twice, cargo, worktree};
    use super::*;

    fn read(path: &Path) -> String {
        format!("std::fs::read_to_string({path:?}).unwrap().parse().unwrap()")
    }

    #[cargo_test]
    fn file() {
        let store = Store::new();
        let entry = store.add("one", "42");
        let body = read(&entry.join("value"));
        assert_value(&build_twice(&body, |_, _| {}, Reuse::Shared), 42);
    }

    #[cargo_test]
    fn missing_file_and_directory_listing() {
        let store = Store::new();
        let entry = store.add("one", "");
        let body = format!(
            r#"
            let entry = std::path::Path::new({entry:?});
            let missing = u32::from(entry.join("other").exists());
            missing + std::fs::read_dir(entry).unwrap().count() as u32
            "#
        );
        assert_value(&build_twice(&body, |_, _| {}, Reuse::Shared), 2);
    }

    /// Resolving a path inspects the directories above the entry.
    #[cargo_test]
    fn canonical_path() {
        let store = Store::new();
        let entry = store.add("one", "42");
        let body = format!(
            "let path = std::fs::canonicalize({:?}).unwrap();
             std::fs::read_to_string(path).unwrap().parse().unwrap()",
            entry.join("value")
        );
        assert_value(&build_twice(&body, |_, _| {}, Reuse::Shared), 42);
    }

    /// The entry is not part of the source or the environment.
    #[cargo_test]
    fn link_to_another_entry() {
        let store = Store::new();
        let entries = [store.add("one", "42"), store.add("two", "17")];
        let current = paths::root().join("current");
        let link = |entry: &Path| {
            let _ = std::fs::remove_file(&current);
            symlink(entry, &current).unwrap();
        };
        let body = read(&current.join("value"));
        link(&entries[0]);
        assert_value(&build_twice(&body, |_, _| {}, Reuse::Shared), 42);

        link(&entries[1]);
        let updated = worktree("updated", &body);
        cargo(&updated, "build")
            .with_stderr_contains(CONSUMER)
            .run();
        assert_value(&updated, 17);
        // The new result does not replace the other one.
        link(&entries[0]);
        let reverted = worktree("reverted", &body);
        cargo(&reverted, "build")
            .with_stderr_does_not_contain(CONSUMER)
            .run();
        assert_value(&reverted, 42);
    }

    #[cargo_test]
    fn inputs_that_can_change() {
        let store = Store::new();
        let incomplete = store.add("incomplete", "42");
        set_mode(&incomplete, 0o755);
        let bodies = [
            read(&incomplete.join("value")),
            format!(
                "u32::from(std::path::Path::new({:?}).exists())",
                store.root.join("later")
            ),
            format!(
                "std::fs::read_dir({:?}).unwrap().count() as u32",
                store.root
            ),
        ];
        for body in bodies {
            build_twice(&body, |_, _| {}, Reuse::Local);
            paths::root().join("producer").rm_rf();
            paths::root().join("other").rm_rf();
        }
    }

    /// A program can use variables that the request does not contain.
    #[cargo_test]
    fn program() {
        let store = Store::new();
        let entry = store.root.join("tools");
        std::fs::create_dir_all(&entry).unwrap();
        let program = entry.join("tool");
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
        set_mode(&program, 0o555);
        set_mode(&entry, 0o555);
        let body = format!(
            "u32::from(std::process::Command::new({program:?}).status().unwrap().success())"
        );
        assert_value(&build_twice(&body, |_, _| {}, Reuse::Local), 1);
    }
}
