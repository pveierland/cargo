//! Inputs a procedural macro can read, and whether its expansions are
//! shared with another worktree.
//!
//! Every case builds the same sources in two worktrees that differ only in
//! the input under test. A shared result would be stale if that input matters.

use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

use crate::prelude::*;

pub(super) const CONSUMER: &str = "[RUNNING] [..]rustc --crate-name consumer [..]";
const SCRIPT: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";

/// How the second worktree obtains the package that expands the macro.
#[derive(Clone, Copy)]
pub(super) enum Reuse {
    Shared,
    Local,
}

/// Create a workspace where `probe::value!()` expands to the `u32` computed
/// by `body`. The package `consumer` expands it, and `app` prints it.
pub(super) fn worktree(root: &str, body: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            consumer = { path = "consumer" }
            [profile.dev]
            debug = false
            incremental = false
            trim-paths = "all"
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", consumer::value()); }"#,
        )
        .file(
            "consumer/Cargo.toml",
            r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            probe = { path = "../probe" }
            "#,
        )
        .file(
            "consumer/src/lib.rs",
            "pub fn value() -> u32 { probe::value!() }",
        )
        .file(
            "probe/Cargo.toml",
            r#"
            [package]
            name = "probe"
            version = "0.1.0"
            edition = "2021"
            [lib]
            proc-macro = true
            "#,
        )
        .file(
            "probe/src/lib.rs",
            &format!(
                r#"
                #[proc_macro]
                pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{
                    let value: u32 = {{ {body} }};
                    value.to_string().parse().unwrap()
                }}
                "#
            ),
        )
        .build()
}

pub(super) fn cargo(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{command} -v -Zbuild-cache"));
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
    cmd
}

fn expect(cmd: &mut Execs, unit: &str, reuse: Reuse) {
    match reuse {
        Reuse::Shared => cmd.with_stderr_does_not_contain(unit),
        Reuse::Local => cmd.with_stderr_contains(unit),
    };
}

pub(super) fn assert_value(p: &Project, value: u32) {
    p.process(p.bin("app"))
        .with_stdout_data(&format!("{value}\n"))
        .run();
}

/// Build in one worktree and then in another. `input` prepares each of them.
/// Return the second for further checks.
pub(super) fn build_twice(body: &str, input: impl Fn(&Project, &str), reuse: Reuse) -> Project {
    let producer = worktree("producer", body);
    input(&producer, "42");
    cargo(&producer, "build")
        .with_stderr_contains(CONSUMER)
        .run();
    let other = worktree("other", body);
    input(&other, "17");
    let mut cmd = cargo(&other, "build");
    expect(&mut cmd, CONSUMER, reuse);
    cmd.run();
    other
}

#[cargo_test]
fn pure_macro() {
    let p = build_twice("42", |_, _| {}, Reuse::Shared);
    assert_value(&p, 42);
}

fn reexport_macro(p: &Project) {
    // Only the facade directly depends on the macro. The consumer
    // expands it while rustc is writing an ordinary rlib.
    p.change_file(
        "facade/Cargo.toml",
        &p.read_file("consumer/Cargo.toml")
            .replace("consumer", "facade"),
    );
    p.change_file("facade/src/lib.rs", "pub use probe::value;");
    p.change_file(
        "consumer/Cargo.toml",
        &p.read_file("consumer/Cargo.toml").replace(
            r#"probe = { path = "../probe" }"#,
            r#"facade = { path = "../facade" }"#,
        ),
    );
    p.change_file(
        "consumer/src/lib.rs",
        "pub fn value() -> u32 { facade::value!() }",
    );
}

#[cargo_test]
fn local_macro_selection_reaches_reexports_on_check() {
    let p = worktree("reexport", "42");
    reexport_macro(&p);
    let selector = [
        "--config",
        "storage.build-cache-local-packages=['probe@0.1.0']",
    ];
    // Start without shared entries so a change of policy is visible as
    // a compiler invocation even when sharing is enabled again.
    p.cargo("check").run();
    cargo(&p, "check")
        .args(&selector)
        .with_stderr_contains(CONSUMER)
        .run();
    cargo(&p, "check").with_stderr_contains(CONSUMER).run();
    cargo(&p, "check")
        .args(&selector)
        .with_stderr_contains(CONSUMER)
        .run();
    p.cargo("check -v")
        .args(&selector)
        .with_stderr_contains(CONSUMER)
        .run();
    p.cargo("check -v")
        .with_stderr_contains("[FRESH] consumer [..]")
        .run();
}

#[cargo_test]
fn reexported_macro_reads_linker_argument() {
    const BODY: &str = r#"
        match std::env::args().find(|a| a.starts_with("linker=")) {
            Some(arg) if arg.ends_with("/one/driver") => 1,
            Some(arg) if arg.ends_with("/two/driver") => 2,
            _ => 0,
        }
    "#;
    let script = "#!/bin/sh\nexec cc \"$@\"\n";
    let tools = project()
        .at("tools")
        .executable("one/driver", script)
        .executable("two/driver", script)
        .build();
    let host = cargo_test_support::rustc_host();
    let mut binaries = std::collections::BTreeSet::new();
    for (name, dir, reuse, value) in [
        ("producer", "one", Reuse::Local, 1),
        ("same", "one", Reuse::Shared, 1),
        ("changed", "two", Reuse::Local, 2),
    ] {
        let p = worktree(name, BODY);
        reexport_macro(&p);
        let linker = tools.root().join(dir).join("driver");
        let mut cmd = cargo(&p, "build");
        cmd.arg("--target")
            .arg(host)
            .arg("--config")
            .arg(format!("target.{host}.linker={linker:?}"));
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        binaries.insert(probe_digest(&p));
        p.process(p.root().join("target").join(host).join("debug/app"))
            .with_stdout_data(&format!("{value}\n"))
            .run();
    }
    assert_eq!(binaries.len(), 1);
}

#[cargo_test]
fn file_inside_the_package() {
    const BODY: &str = r#"
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let path = std::path::Path::new(&root).join("src/../limit");
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    "#;
    let input = |p: &Project, _: &str| p.change_file("consumer/limit", "42");
    assert_value(&build_twice(BODY, input, Reuse::Shared), 42);

    let changed = worktree("changed", BODY);
    changed.change_file("consumer/limit", "17");
    cargo(&changed, "build")
        .with_stderr_contains(CONSUMER)
        .run();
    assert_value(&changed, 17);
}

/// The included bytes never change. A macro can also observe the path
/// itself, including through a file descriptor opened for reading.
fn changed_observation(body: &str, setup: impl Fn(&Project, bool)) {
    for (name, changed, reuse) in [
        ("producer", false, Reuse::Local),
        ("same", false, Reuse::Shared),
        ("changed", true, Reuse::Local),
    ] {
        let p = worktree(name, body);
        setup(&p, changed);
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, if changed { 23 } else { 17 });
    }
}

#[cargo_test]
fn macro_reads_link_target_of_an_external_include() {
    changed_observation(
        r#"std::fs::read_link("consumer/src/../../inputs/current").unwrap().to_str().unwrap().parse().unwrap()"#,
        |p, changed| {
            p.change_file(
                "consumer/src/lib.rs",
                r#"
                pub const DATA: &[u8] = include_bytes!("../../inputs/current");
                pub fn value() -> u32 { probe::value!() }
            "#,
            );
            p.change_file("inputs/17", "same");
            p.change_file("inputs/23", "same");
            std::os::unix::fs::symlink(
                if changed { "23" } else { "17" },
                p.root().join("inputs/current"),
            )
            .unwrap();
        },
    );
}

#[cargo_test]
fn macro_reads_package_root_link() {
    changed_observation(
        r#"std::fs::read_link("consumer").unwrap().to_str().unwrap().parse().unwrap()"#,
        |p, changed| {
            let name = if changed { "23" } else { "17" };
            let member = p.root().join("consumer");
            std::fs::rename(&member, p.root().join(name)).unwrap();
            std::os::unix::fs::symlink(name, member).unwrap();
        },
    );
}

#[cargo_test]
fn macro_queries_permissions_on_an_open_file() {
    use std::os::unix::fs::PermissionsExt;
    changed_observation(
        r#"
            use std::os::unix::fs::PermissionsExt;
            let file = std::fs::File::open("consumer/value").unwrap();
            if file.metadata().unwrap().permissions().mode() & 0o100 == 0 { 17 } else { 23 }
        "#,
        |p, changed| {
            p.change_file("consumer/value", "same");
            let mode = if changed { 0o744 } else { 0o644 };
            std::fs::set_permissions(
                p.root().join("consumer/value"),
                std::fs::Permissions::from_mode(mode),
            )
            .unwrap();
        },
    );
}

/// An O_RDWR open is classified together with creation and truncation.
/// Even if this macro only inspects its descriptor, a hit could hide a write.
#[cargo_test]
fn macro_opens_a_source_for_reading_and_writing() {
    use std::os::unix::fs::PermissionsExt;
    for (name, value) in [("producer", 42), ("same", 42), ("changed", 17)] {
        let p = worktree(
            name,
            r#"
                use std::os::unix::fs::PermissionsExt;
                let file = std::fs::OpenOptions::new().read(true).write(true)
                    .open("consumer/value").unwrap();
                if file.metadata().unwrap().permissions().mode() & 0o100 == 0 { 42 } else { 17 }
            "#,
        );
        p.change_file("consumer/value", "same");
        let mode = if value == 42 { 0o644 } else { 0o744 };
        std::fs::set_permissions(
            p.root().join("consumer/value"),
            std::fs::Permissions::from_mode(mode),
        )
        .unwrap();
        cargo(&p, "build").with_stderr_contains(CONSUMER).run();
        assert_value(&p, value);
    }
}

#[cargo_test]
fn macro_reads_package_sources_inside_the_build_directory() {
    for (name, reuse, value) in [
        ("producer", Reuse::Local, 17),
        ("same", Reuse::Shared, 17),
        ("changed", Reuse::Local, 23),
    ] {
        let p = worktree(
            &format!("{name}/target/package"),
            r#"if std::path::Path::new("consumer/feature").is_dir() { 23 } else { 17 }"#,
        );
        if value == 23 {
            std::fs::create_dir(p.root().join("consumer/feature")).unwrap();
        }
        let mut cmd = cargo(&p, "build");
        cmd.env("CARGO_TARGET_DIR", p.root().parent().unwrap());
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        p.process(p.root().parent().unwrap().join("debug/app"))
            .with_stdout_data(&format!("{value}\n"))
            .run();
    }
}

#[cargo_test]
fn macro_inspects_spelled_generated_roots() {
    changed_observation(
        r#"
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            assert!(out.join("").is_dir());
            assert!(out.join(".").is_dir());
            if out.join("feature/..").is_dir() { 17 } else { 23 }
        "#,
        |p, changed| {
            p.change_file("switch", if changed { "off" } else { "on" });
            p.change_file(
                "consumer/build.rs",
                r#"
                fn main() {
                    if std::fs::read_to_string("../switch").unwrap() == "on" {
                        let out = std::env::var_os("OUT_DIR").unwrap();
                        std::fs::create_dir_all(std::path::Path::new(&out).join("feature")).unwrap();
                    }
                }
            "#,
            );
        },
    );
}

#[cargo_test]
fn macro_follows_a_cancelled_directory() {
    changed_observation(
        r#"std::fs::read_to_string("consumer/feature/../value").map_or(23, |s| s.parse().unwrap())"#,
        |p, changed| {
            p.change_file("consumer/value", "17");
            if !changed {
                std::fs::create_dir(p.root().join("consumer/feature")).unwrap();
            }
        },
    );
}

#[cargo_test]
fn macro_detects_a_new_empty_directory() {
    changed_observation(
        r#"if std::path::Path::new("consumer/feature").is_dir() { 23 } else { 17 }"#,
        |p, changed| {
            if changed {
                std::fs::create_dir(p.root().join("consumer/feature")).unwrap();
            }
        },
    );
}

/// rustc inspects ancestors of absolute includes. Creating or removing
/// a sibling fixture changes the parent's ctime and prevents publication.
/// Lock the existing directory across test processes, before creating a
/// TempDir, so the directory is still locked when that TempDir is dropped.
pub(super) fn lock_absolute_fixtures() -> std::fs::File {
    let directory = std::fs::File::open(env!("CARGO_TARGET_TMPDIR")).unwrap();
    directory.lock().unwrap();
    directory
}

#[cargo_test]
fn macro_reads_an_ancestor_of_an_absolute_include() {
    // Keep inputs beside cit, outside the directories where other tests start.
    let _lock = lock_absolute_fixtures();
    let fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let inputs = fixture.path().join("inputs");
    let current = inputs.join("current");
    let p = worktree(
        "workspace",
        &format!("std::fs::read_link({current:?}).unwrap().to_str().unwrap().parse().unwrap()"),
    );
    for name in ["17", "23"] {
        std::fs::create_dir_all(inputs.join(name)).unwrap();
        std::fs::write(inputs.join(name).join("data"), "same").unwrap();
    }
    p.change_file("consumer/src/lib.rs", &format!(
        "pub const DATA: &[u8] = include_bytes!({:?}); pub fn value() -> u32 {{ probe::value!() }}",
        current.join("data")
    ));
    std::os::unix::fs::symlink("17", &current).unwrap();
    // Hold every absolute path fixed, including the build directory.
    for (case, reuse) in [
        ("producer", Reuse::Local),
        ("same", Reuse::Shared),
        ("changed", Reuse::Local),
    ] {
        if case == "changed" {
            std::fs::remove_file(&current).unwrap();
            std::os::unix::fs::symlink("23", &current).unwrap();
        }
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, if case == "changed" { 23 } else { 17 });
        std::fs::rename(p.root().join("target"), paths::root().join(case)).unwrap();
    }
}

#[cargo_test]
fn macro_checks_a_generated_directory_without_generated_files() {
    changed_observation(
        r#"
            let out = std::env::var_os("OUT_DIR").unwrap();
            if std::path::Path::new(&out).join("empty").is_dir() { 23 } else { 17 }
        "#,
        |p, changed| {
            p.change_file("switch", if changed { "on" } else { "off" });
            p.change_file(
                "consumer/build.rs",
                r#"
                fn main() {
                    if std::fs::read_to_string("../switch").unwrap() == "on" {
                        let out = std::env::var_os("OUT_DIR").unwrap();
                        std::fs::create_dir_all(std::path::Path::new(&out).join("empty")).unwrap();
                    }
                }
            "#,
            );
        },
    );
}

#[cargo_test]
fn macro_lists_package_entries() {
    let p = build_twice(
        r#"
            let names = std::fs::read_dir("consumer").unwrap();
            if names.into_iter().any(|e| e.unwrap().file_name() == "flag") { 17 } else { 42 }
        "#,
        |p, value| {
            if value == "17" {
                std::fs::create_dir(p.root().join("consumer/flag")).unwrap();
            }
        },
        Reuse::Local,
    );
    assert_value(&p, 17);
}

/// Put the consumer at the workspace root so both the output directory
/// and the compiler's physical working directory are inside the package.
fn root_consumer(root: &str, body: &str) -> Project {
    let p = worktree(root, body);
    let manifest = p
        .read_file("Cargo.toml")
        .replace(r#"name = "app""#, r#"name = "consumer""#)
        .replace(
            r#"consumer = { path = "consumer" }"#,
            r#"probe = { path = "probe" }"#,
        );
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[[bin]]\nname='app'\npath='src/main.rs'\n"),
    );
    p.change_file("src/lib.rs", "pub fn value() -> u32 { probe::value!() }");
    p
}

#[cargo_test]
fn macro_with_incremental_writes_through_a_linked_target() {
    for (name, reuse, value) in [
        ("producer", Reuse::Local, 17),
        ("same", Reuse::Shared, 17),
        ("changed", Reuse::Local, 23),
    ] {
        let p = root_consumer(
            name,
            r#"if std::path::Path::new("feature").is_dir() { 23 } else { 17 }"#,
        );
        std::fs::create_dir(p.root().join("real")).unwrap();
        std::os::unix::fs::symlink("real", p.root().join("target")).unwrap();
        if value == 23 {
            std::fs::create_dir(p.root().join("feature")).unwrap();
        }
        let mut cmd = cargo(&p, "build");
        cmd.env("CARGO_INCREMENTAL", "1");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, value);
    }
}

/// Only the direct target link is an output alias. Resolving the entire
/// incremental directory here would hide the macro's listing of src/inputs.
/// Check the actual rejection because compiler writes under src can also
/// prevent publication when Cargo rechecks the source snapshot.
#[cargo_test]
fn nested_incremental_link_does_not_hide_macro_source_reads() {
    let p = root_consumer(
        "redirected",
        r#"std::fs::read_dir("src/inputs").unwrap().count() as u32"#,
    );
    p.change_file("src/inputs/value", "17");
    std::fs::create_dir_all(p.root().join("real/debug")).unwrap();
    std::os::unix::fs::symlink("real", p.root().join("target")).unwrap();
    std::os::unix::fs::symlink("../../src", p.root().join("real/debug/incremental")).unwrap();
    cargo(&p, "build --lib")
        .env("CARGO_INCREMENTAL", "1")
        .with_stderr_contains(CONSUMER)
        .with_stderr_contains(
            "[..]is not shared because its macro (probe@0.1.0) used `[ROOT]/redirected/src/inputs`",
        )
        .run();
    assert!(
        p.glob("src/consumer-*/s-*")
            .any(|session| session.unwrap().is_dir()),
        "rustc did not write an incremental session through the nested link"
    );
}

#[cargo_test]
fn macro_observes_only_explicit_workspace_link_reads() {
    for explicit in [false, true] {
        let root = if explicit { "explicit" } else { "relative" };
        let body = if explicit {
            r#"
                let root = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
                let name = std::fs::read_link(root).unwrap();
                if name.as_os_str() == "source" { 17 } else { 23 }
            "#
        } else {
            r#"if std::path::Path::new("feature").is_dir() { 23 } else { 17 }"#
        };
        let p = root_consumer(&format!("{root}/source"), body);
        let dir = paths::root().join(root);
        let alias = dir.join("view");
        for (name, reuse, value) in [
            ("producer", Reuse::Local, 17),
            ("same", Reuse::Shared, 17),
            ("changed", Reuse::Local, 23),
        ] {
            // Both target strings resolve to the very same checkout.
            let target = if name == "producer" || (explicit && name == "same") {
                "source"
            } else {
                "./source"
            };
            std::os::unix::fs::symlink(target, &alias).unwrap();
            if !explicit && value == 23 {
                std::fs::create_dir(p.root().join("feature")).unwrap();
            }
            let output = dir.join(name);
            let mut cmd = cargo(&p, "build");
            cmd.arg("--manifest-path")
                .arg(alias.join("Cargo.toml"))
                .arg("--target-dir")
                .arg(&output);
            expect(&mut cmd, CONSUMER, reuse);
            cmd.run();
            p.process(output.join("debug/app"))
                .with_stdout_data(&format!("{value}\n"))
                .run();
            std::fs::remove_file(&alias).unwrap();
        }
    }
}

#[cfg(unix)]
#[cargo_test]
fn symlinked_workspace_checks_relative_dep_info_spellings() {
    let p = worktree(
        "source",
        r#"std::fs::read_to_string("consumer/src/../../settings/limit").unwrap().parse().unwrap()"#,
    );
    p.change_file(
        "consumer/src/lib.rs",
        r#"
        pub fn value() -> u32 { probe::value!() }
        pub const LIMIT: &str = include_str!("../../settings/limit");
    "#,
    );
    check_linked_checkout(&p);
}

#[cfg(unix)]
#[cargo_test]
fn symlinked_workspace_checks_relative_macro_link_and_payload() {
    let p = worktree(
        "source",
        r#"
            let link = std::fs::read_to_string("consumer/limit").unwrap();
            assert_eq!(link, std::fs::read_to_string("settings/limit").unwrap());
            link.parse().unwrap()
        "#,
    );
    std::os::unix::fs::symlink("../settings/limit", p.root().join("consumer/limit")).unwrap();
    check_linked_checkout(&p);
}

#[cfg(unix)]
fn check_linked_checkout(p: &Project) {
    let alias = paths::root().join("link");
    std::os::unix::fs::symlink(p.root(), &alias).unwrap();
    for (name, value, reuse) in [
        ("first", 17, Reuse::Local),
        ("second", 17, Reuse::Shared),
        ("changed", 23, Reuse::Local),
    ] {
        let target = paths::root().join(name);
        p.change_file("settings/limit", &value.to_string());
        let mut cmd = cargo(p, "build");
        cmd.arg("--manifest-path")
            .arg(alias.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target);
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        p.process(target.join("debug/app"))
            .with_stdout_data(&format!("{value}\n"))
            .run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn links_inside_ignored_directories_are_not_in_the_package_snapshot() {
    for (name, target, value) in [("first", "limit", 17), ("second", "replacement", 23)] {
        let p = worktree(
            name,
            r#"
            let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let path = std::path::Path::new(&root).join(".git/alias");
            std::fs::read_to_string(path).unwrap().parse().unwrap()
        "#,
        );
        p.change_file("consumer/limit", "17");
        p.change_file("consumer/replacement", "23");
        std::fs::create_dir(p.root().join("consumer/.git")).unwrap();
        std::os::unix::fs::symlink(format!("../{target}"), p.root().join("consumer/.git/alias"))
            .unwrap();
        cargo(&p, "build")
            .with_stderr_contains(CONSUMER)
            .with_stderr_contains(
                "[..]is not shared because its macro [..] used [..]/.git/alias[..]",
            )
            .run();
        assert_value(&p, value);
    }
}

#[cfg(unix)]
#[cargo_test]
fn git_build_script_does_not_pin_checkout_metadata() {
    let (repo, _) = cargo_test_support::git::new_repo("checkout", |p| {
        p.file("Cargo.toml", "[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nprobe={path='probe'}")
         .file("build.rs","fn main() {}")
         .file("src/lib.rs", "pub fn value() -> u32 {probe::value!()}")
         .file("limit","17")
         .file("replacement","23")
         .file("probe/Cargo.toml","[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true")
         .file("probe/src/lib.rs",r#"
             #[proc_macro]
             pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                 let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                 std::fs::read_to_string(std::path::Path::new(&root).join(".git/alias")).unwrap().parse().unwrap()
             }
         "#)
    });
    for (name, target, value) in [("first", "limit", 17), ("second", "replacement", 23)] {
        let p = worktree(name, "0");
        p.change_file(
            "Cargo.toml",
            &p.read_file("Cargo.toml").replace(
                r#"consumer = { path = "consumer" }"#,
                &format!("consumer = {{ git = '{}' }}", repo.url()),
            ),
        );
        p.cargo("fetch").run();
        let only_child =
            |dir: std::path::PathBuf| dir.read_dir().unwrap().next().unwrap().unwrap().path();
        let checkout = only_child(only_child(paths::cargo_home().join("git/checkouts")));
        let alias = checkout.join(".git/alias");
        std::os::unix::fs::symlink(format!("../{target}"), &alias).unwrap();
        cargo(&p, "build")
            .with_stderr_contains(CONSUMER)
            .with_stderr_contains(
                "[..]is not shared because its macro [..] used [..]/.git/alias[..]",
            )
            .run();
        assert_value(&p, value);
        std::fs::remove_file(alias).unwrap();
    }
}

#[cargo_test]
fn file_outside_the_package() {
    let p = build_twice(
        r#"
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let path = std::path::Path::new(&root).join("../settings/limit");
        std::fs::read_to_string(path).unwrap().parse().unwrap()
        "#,
        |p, value| p.change_file("settings/limit", value),
        Reuse::Local,
    );
    assert_value(&p, 17);
}

#[cargo_test]
fn file_relative_to_the_working_directory() {
    let p = build_twice(
        r#"std::fs::read_to_string("settings/limit").unwrap().parse().unwrap()"#,
        |p, value| p.change_file("settings/limit", value),
        Reuse::Local,
    );
    assert_value(&p, 17);
}

#[cargo_test]
fn file_read_by_another_thread() {
    let p = build_twice(
        r#"
        std::thread::spawn(|| std::fs::read_to_string("settings/limit").unwrap())
            .join()
            .unwrap()
            .parse()
            .unwrap()
        "#,
        |p, value| p.change_file("settings/limit", value),
        Reuse::Local,
    );
    assert_value(&p, 17);
}

/// The compiler asks the terminal for the width of its messages.
#[cargo_test]
fn terminal() {
    let body = r#"
        let _ = std::fs::File::open("/dev/tty");
        "7".parse().unwrap()
    "#;
    build_twice(body, |_, _| {}, Reuse::Shared);
}

#[cargo_test]
fn missing_file() {
    let p = build_twice(
        r#"if std::path::Path::new("settings/limit").exists() { 17 } else { 42 }"#,
        |p, value| {
            if value == "17" {
                p.change_file("settings/limit", value);
            }
        },
        Reuse::Local,
    );
    assert_value(&p, 17);
}

#[cargo_test]
fn directory_listing() {
    let p = build_twice(
        r#"std::fs::read_dir("settings").unwrap().count() as u32"#,
        |p, value| p.change_file(&format!("settings/{value}"), ""),
        Reuse::Local,
    );
    assert_value(&p, 1);
}

#[cargo_test]
fn network() {
    let p = build_twice(
        r#"u32::from(std::net::TcpStream::connect("127.0.0.1:9").is_ok())"#,
        |_, _| {},
        Reuse::Local,
    );
    assert_value(&p, 0);
}

#[cargo_test]
fn process() {
    let p = build_twice(
        r#"u32::from(std::process::Command::new("true").status().unwrap().success())"#,
        |_, _| {},
        Reuse::Local,
    );
    assert_value(&p, 1);
}

#[cargo_test]
fn environment_variable() {
    // The standard library contains the second name as a part of other text.
    for name in ["PROBE_LIMIT", "DATA"] {
        let body = format!("std::env::var({name:?}).map_or(0, |v| v.parse().unwrap())");
        for (root, variable, reuse, expected) in [
            ("producer", Some("42"), Reuse::Local, 42),
            ("same", Some("42"), Reuse::Shared, 42),
            ("changed", Some("17"), Reuse::Local, 17),
            ("unset", None, Reuse::Local, 0),
        ] {
            let p = worktree(&format!("{name}-{root}"), &body);
            let mut cmd = cargo(&p, "build");
            // Each shell can have its own directory for temporary files.
            p.change_file("temporary/file", "");
            cmd.env("TMPDIR", p.root().join("temporary"));
            match variable {
                Some(value) => cmd.env(name, value),
                None => cmd.env_remove(name),
            };
            expect(&mut cmd, CONSUMER, reuse);
            cmd.run();
            assert_value(&p, expected);
        }
    }
}

/// A build script links its executable, so the compiler starts a linker.
#[cargo_test]
fn build_script_expands_macro() {
    const PURE: &str = "42";
    const BODY: &str = r#"std::fs::read_to_string("settings/limit").unwrap().parse().unwrap()"#;
    let build = |root: &str, body: &str, limit: &str, reuse: Reuse| {
        let p = worktree(root, body);
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace("[dependencies]", "[build-dependencies]"),
        );
        p.change_file(
            "consumer/build.rs",
            r#"fn main() { println!("cargo::rustc-env=LIMIT={}", probe::value!()); }"#,
        );
        p.change_file(
            "consumer/src/lib.rs",
            r#"pub fn value() -> u32 { env!("LIMIT").parse().unwrap() }"#,
        );
        p.change_file("settings/limit", limit);
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, SCRIPT, reuse);
        cmd.run();
        p
    };
    build("producer", BODY, "42", Reuse::Local);
    assert_value(&build("other", BODY, "17", Reuse::Local), 17);
    build("pure producer", PURE, "42", Reuse::Local);
    assert_value(&build("pure other", PURE, "17", Reuse::Shared), 42);
}

#[cargo_test]
fn check_expands_macro() {
    for (root, reuse) in [("producer", Reuse::Local), ("other", Reuse::Shared)] {
        let p = worktree(root, "42");
        let mut cmd = cargo(&p, "check");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
    }
}

/// A crate can load a macro that only its dependencies mention.
#[cargo_test]
fn reexported_registry_macro() {
    Package::new("derive", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                std::fs::read_to_string("settings/limit")
                    .unwrap_or("42".to_owned())
                    .parse()
                    .unwrap()
            }
            "#,
        )
        .publish();
    Package::new("facade", "1.0.0")
        .edition("2021")
        .dep("derive", "1.0.0")
        .file("src/lib.rs", "pub use derive::value;")
        .publish();
    for (root, reuse) in [("producer", Reuse::Local), ("other", Reuse::Local)] {
        let p = worktree(root, "0");
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace(r#"probe = { path = "../probe" }"#, r#"facade = "1.0.0""#),
        );
        p.change_file(
            "consumer/src/lib.rs",
            "pub fn value() -> u32 { facade::value!() }",
        );
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, CONSUMER, reuse);
        // The facade loads the same library without expanding the macro.
        expect(
            &mut cmd,
            "[RUNNING] [..]rustc --crate-name facade [..]",
            match root {
                "producer" => Reuse::Local,
                _ => Reuse::Shared,
            },
        );
        cmd.with_stderr_contains(
            "[NOTE] `consumer v0.1.0 ([ROOT]/[..]/consumer)` is not shared because \
             its macro (derive@1.0.0) used `[ROOT]/[..]/settings/limit`",
        );
        cmd.run();
    }
}

/// Expand a `macro_rules!` macro of a dependency before the compiler loads the
/// procedural macro.
const EXPAND_FIRST: &str = "rules::function!(text); pub fn value() -> u32 { probe::value!() }";

/// Expand it after that. The compiler visits function bodies in order.
const EXPAND_LAST: &str = "
    pub fn value() -> u32 { probe::value!() }
    pub fn late() -> String { rules::function!(text); text() }
";

/// Let the consumer use a macro that contains a format string. The compiler
/// looks for the source of such a macro when it expands.
fn use_declared_macro(p: &Project, rules: &str, source: &str) {
    p.change_file(
        "consumer/Cargo.toml",
        &format!(
            "{}\nrules = {{ path = '{rules}' }}\n",
            p.read_file("consumer/Cargo.toml").trim_end()
        ),
    );
    p.change_file("consumer/src/lib.rs", source);
}

const RULES_MANIFEST: &str = r#"
    [package]
    name = "rules"
    version = "0.1.0"
    edition = "2021"
"#;

const RULES: &str = r#"
    #[macro_export]
    macro_rules! function {
        ($name:ident) => { pub fn $name() -> String { format!("{:#x}", 1) } };
    }
"#;

#[cargo_test]
fn untrimmed_registry_macro_source_with_parent_in_both_layouts() {
    Package::new("rules", "0.1.0")
        .file("src/lib.rs", "include!(\"../data/rules.rs\");")
        .file("data/rules.rs", RULES)
        .publish();
    let build = |name, virtual_layout, reuse| {
        let p = worktree(name, "42");
        let manifest = p.read_file("Cargo.toml");
        let manifest = if virtual_layout {
            manifest.replace(r#"trim-paths = "all""#, "")
        } else {
            format!("{manifest}\n[profile.dev.package.rules]\ntrim-paths = 'none'\n")
        };
        p.change_file("Cargo.toml", &manifest);
        p.change_file(
            "consumer/Cargo.toml",
            &format!("{}\nrules = '0.1'\n", p.read_file("consumer/Cargo.toml")),
        );
        p.change_file("consumer/src/lib.rs", EXPAND_LAST);
        let mut cmd = cargo(&p, "build");
        if virtual_layout {
            cmd.arg("-Zvirtual-paths")
                .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
        }
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
    };
    build("producer", false, Reuse::Local);
    build("other", false, Reuse::Shared);
    if crate::virtual_paths::supported() {
        build("virtual", true, Reuse::Local);
        build("virtual-other", true, Reuse::Shared);
    }
}

#[cargo_test]
fn trimmed_registry_macro_source_in_a_virtual_layout() {
    if !crate::virtual_paths::supported() {
        return;
    }
    Package::new("rules", "0.1.0")
        .file("src/lib.rs", "include!(\"../data/rules.rs\");")
        .file("data/rules.rs", RULES)
        .publish();
    let build = |name: &str, source: &str, reuse| {
        let p = worktree(name, "42");
        let mut manifest = p.read_file("consumer/Cargo.toml");
        if !source.contains("probe::") {
            manifest = manifest.replace("probe = { path = \"../probe\" }", "");
        }
        p.change_file(
            "consumer/Cargo.toml",
            &format!("{manifest}\nrules = '0.1'\n"),
        );
        p.change_file("consumer/src/lib.rs", source);
        let mut cmd = cargo(&p, "build");
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
    };
    for (name, source) in [
        ("first", EXPAND_FIRST),
        ("last", EXPAND_LAST),
        (
            "declarative",
            "rules::function!(text); pub fn value() -> u32 { 42 }",
        ),
    ] {
        build(name, source, Reuse::Local);
        build(&format!("{name}-other"), source, Reuse::Shared);
    }
}

#[cfg(unix)]
#[cargo_test]
fn virtual_registry_link_into_a_covered_dependency_must_not_escape_review() {
    if !crate::virtual_paths::supported() {
        return;
    }
    Package::new("rules", "0.1.0")
        .file("src/lib.rs", RULES)
        .file("value", "17")
        .publish();
    let fetch = worktree("fetch", "0");
    let add = |p: &Project| {
        p.change_file(
            "consumer/Cargo.toml",
            &format!("{}\nrules = '0.1'\n", p.read_file("consumer/Cargo.toml")),
        )
    };
    add(&fetch);
    fetch.cargo("fetch").run();
    let registry = paths::cargo_home().join("registry");
    let package = std::fs::read_dir(registry.join("src"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("rules-0.1.0"))
        .find(|root| root.join("value").is_file())
        .unwrap();
    let alias = registry.join("0123456789abcdef");
    std::os::unix::fs::symlink(package.strip_prefix(&registry).unwrap(), &alias).unwrap();
    let build = |name, path: &str, reuse, value| {
        let p = worktree(
            name,
            &format!(
                r#"
            std::fs::read_to_string("{path}").map_or(42, |value| value.parse().unwrap())
        "#
            ),
        );
        add(&p);
        let mut cmd = cargo(&p, "build");
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
        if path.starts_with("/alternate/") {
            cmd.args(&["--config", "virtual-paths.root='/alternate'"]);
        }
        expect(&mut cmd, CONSUMER, reuse);
        if value == 17 {
            cmd.with_stderr_contains(
                "[..]is not shared because its macro [..] used [..]/registry/[..]/value[..]",
            );
        }
        cmd.run();
        assert_value(&p, value);
    };
    let literal = "/cargo/registry/0123456789abcdef/value";
    let through_parent = "../registry/0123456789abcdef/value";
    let custom = "/alternate/registry/0123456789abcdef/value";
    let current = "/cargo/registry/current/value";
    let current_alias = registry.join("current");
    std::os::unix::fs::symlink(package.strip_prefix(&registry).unwrap(), &current_alias).unwrap();
    // A dep-info digest covers this exact spelling. It cannot validate
    // a second alias pointing to the same file during compilation.
    let recorded = |name, read: &str, reuse, value| {
        let p = worktree(
            name,
            &format!(r#"std::fs::read_to_string("{read}").unwrap().parse().unwrap()"#),
        );
        add(&p);
        p.change_file(
            "consumer/src/lib.rs",
            &format!(
                r#"pub fn value() -> u32 {{ probe::value!() }}
               pub const DATA: &str = include_str!("{current}");"#
            ),
        );
        let mut cmd = cargo(&p, "build");
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, value);
    };
    recorded("recorded", current, Reuse::Local, 17);
    recorded("recorded-again", current, Reuse::Shared, 17);
    let alternate = registry.join("alternate");
    std::os::unix::fs::symlink(package.strip_prefix(&registry).unwrap(), &alternate).unwrap();
    recorded(
        "different",
        "/cargo/registry/alternate/value",
        Reuse::Local,
        17,
    );
    recorded(
        "different-again",
        "/cargo/registry/alternate/value",
        Reuse::Local,
        17,
    );
    std::fs::remove_file(alternate).unwrap();

    std::fs::remove_file(&current_alias).unwrap();
    std::fs::create_dir(registry.join("replacement")).unwrap();
    std::fs::write(registry.join("replacement/value"), "23").unwrap();
    std::os::unix::fs::symlink("replacement", &current_alias).unwrap();
    recorded("retargeted", current, Reuse::Local, 23);
    std::fs::remove_file(&current_alias).unwrap();
    std::os::unix::fs::symlink(package.strip_prefix(&registry).unwrap(), &current_alias).unwrap();

    build("custom", custom, Reuse::Local, 17);
    build("current", current, Reuse::Local, 17);
    build("linked", literal, Reuse::Local, 17);
    build("parent", through_parent, Reuse::Local, 17);
    std::fs::remove_file(current_alias).unwrap();
    std::fs::remove_file(alias).unwrap();
    build("custom-missing", custom, Reuse::Local, 42);
    build("current-missing", current, Reuse::Local, 42);
    build("parent-missing", through_parent, Reuse::Local, 42);
    build("missing", literal, Reuse::Local, 42);
    build("other", literal, Reuse::Shared, 42);
}

#[cfg(unix)]
#[cargo_test]
fn ordinary_external_alias_must_be_checked_by_its_recorded_name() {
    if !crate::virtual_paths::supported() {
        return;
    }
    for (name, target, value) in [("first", "data", 17), ("other", "replacement", 23)] {
        let p = worktree(
            name,
            r#"std::fs::read_to_string("/cargo/source/inputs/alternate").unwrap().parse().unwrap()"#,
        );
        p.change_file("inputs/data", "17");
        p.change_file("inputs/replacement", "23");
        std::os::unix::fs::symlink("data", p.root().join("inputs/current")).unwrap();
        std::os::unix::fs::symlink(target, p.root().join("inputs/alternate")).unwrap();
        p.change_file(
            "consumer/src/lib.rs",
            r#"
            pub fn value() -> u32 { probe::value!() }
            pub const DATA: &str = include_str!("/cargo/source/inputs/current");
        "#,
        );
        let mut cmd = crate::virtual_paths::virtual_cargo(&p, "build -v -Zbuild-cache");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        expect(&mut cmd, CONSUMER, Reuse::Local);
        cmd.with_stderr_contains(
            "[..]is not shared because its macro [..] used [..]/inputs/alternate[..]",
        );
        cmd.run();
        assert_value(&p, value);
    }
}

#[cfg(unix)]
#[cargo_test]
fn outside_link_into_the_package_does_not_authorize_macro_reads() {
    if !crate::virtual_paths::supported() {
        return;
    }
    for (name, target, value) in [("first", "limit", 17), ("other", "replacement", 23)] {
        let p = worktree(
            name,
            r#"std::fs::read_to_string("/cargo/source/alternate").unwrap().parse().unwrap()"#,
        );
        p.change_file("consumer/limit", "17");
        p.change_file("consumer/replacement", "23");
        std::os::unix::fs::symlink(format!("consumer/{target}"), p.root().join("alternate"))
            .unwrap();
        let mut cmd = crate::virtual_paths::virtual_cargo(&p, "build -v -Zbuild-cache");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        expect(&mut cmd, CONSUMER, Reuse::Local);
        cmd.with_stderr_contains(
            "[..]is not shared because its macro [..] used [..]/source/alternate[..]",
        );
        cmd.run();
        assert_value(&p, value);
    }
}

#[cargo_test]
fn external_path_declarative_macro_rechecks_trimmed_prefix() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let rules = project()
        .at("external-rules")
        .file("Cargo.toml", RULES_MANIFEST)
        .file(
            "src/lib.rs",
            &format!("{RULES}\npub const PLACE: &str = file!();"),
        )
        .build();
    for (name, reuse, shadow) in [
        ("producer", Reuse::Local, false),
        ("other", Reuse::Shared, false),
        ("shadow", Reuse::Local, true),
    ] {
        let p = worktree(name, "0");
        p.change_file("consumer/Cargo.toml", &format!(
            "[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nrules={{path='{}'}}\n",
            rules.root().display()
        ));
        p.change_file("consumer/src/lib.rs", r#"rules::function!(text); pub fn value() -> u32 {assert!(rules::PLACE.starts_with("/cargo/deps/rules-0.1.0/")); 42}"#);
        let mut cmd = crate::virtual_paths::virtual_cargo(&p, "vfs --session");
        cmd.args(&["--config", "virtual-paths.inputs.rules='../external-rules'"]);
        cmd.args(&[
            "--",
            "sh",
            "-ec",
            if shadow {
                r#"mkdir -p /cargo/deps/rules-0.1.0; exec "$CARGO" build -v -Zbuild-cache"#
            } else {
                r#"exec "$CARGO" build -v -Zbuild-cache"#
            },
        ]);
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        if shadow {
            cmd.with_stderr_contains("[..]is not shared because the remapped source prefix `/cargo/deps/rules-0.1.0` could not be verified as absent");
        }
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
    }
}

#[cargo_test]
fn virtual_package_fixture_with_a_hash_name_is_still_covered() {
    if !crate::virtual_paths::supported() {
        return;
    }
    for (name, reuse) in [("producer", Reuse::Local), ("other", Reuse::Shared)] {
        let p = worktree(name, "42");
        p.change_file("consumer/fixtures/0123456789abcdef/data", "hello");
        p.change_file(
            "consumer/src/lib.rs",
            r#"pub fn value() -> u32 {
                assert_eq!(include_str!("../fixtures/0123456789abcdef/data"), "hello");
                probe::value!()
            }"#,
        );
        let mut cmd = cargo(&p, "build");
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
    }
}

#[cargo_test]
fn declarative_macros_check_the_compilers_actual_remap_prefix() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let rules = format!("{RULES}\npub const PLACE: &str = file!();\n");
    let checksum = Package::new("rules", "0.1.0")
        .file("src/lib.rs", &rules)
        .publish();
    let (repo, _) = cargo_test_support::git::new_repo("rules-git", |p| {
        p.file("Cargo.toml", RULES_MANIFEST)
            .file("src/lib.rs", &rules)
    });
    for (kind, directory, dependency) in [
        ("registry", "registry", "'0.1'".to_owned()),
        (
            "git",
            "git/checkouts",
            format!("{{ git = '{}' }}", repo.url()),
        ),
    ] {
        let build = |name: &str, custom: bool, reuse| {
            let p = worktree(&format!("{kind}-{name}"), "0");
            p.change_file("consumer/Cargo.toml", &format!(
                "[package]\nname = 'consumer'\nversion = '0.1.0'\nedition = '2021'\n[dependencies]\nrules = {dependency}\n"
            ));
            p.change_file(
                "consumer/src/lib.rs",
                "rules::function!(text); pub fn value() -> &'static str { rules::PLACE }",
            );
            let mut cmd = cargo(&p, "build");
            cmd.arg("-Zvirtual-paths")
                .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
            if custom {
                cmd.args(&["--config", "virtual-paths.root='/alternate'"]);
            }
            if name == "present" {
                cmd.with_stderr_contains(&format!("[..]is not shared because the remapped source prefix `/cargo/{kind}/[..]` could not be verified as absent"));
            }
            expect(&mut cmd, CONSUMER, reuse);
            cmd.run();
            let output = p.process(p.bin("app")).exec_with_output().unwrap();
            let filename = String::from_utf8(output.stdout).unwrap();
            let relative = filename.strip_prefix(&format!("/cargo/{kind}/")).unwrap();
            let hash = relative.split('/').next().unwrap();
            assert_eq!(hash.len(), 16);
            assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
            hash.to_string()
        };
        let hash = build("producer", false, Reuse::Local);
        assert_eq!(build("other", false, Reuse::Shared), hash);
        std::fs::create_dir(paths::cargo_home().join(directory).join(&hash)).unwrap();
        assert_eq!(build("present", false, Reuse::Local), hash);
        // The shadow now exists under /alternate rather than /cargo.
        // The compiler still emits and looks for the same literal name.
        assert_eq!(build("custom", true, Reuse::Local), hash);
        assert_eq!(build("custom-other", true, Reuse::Shared), hash);
        if kind == "registry" {
            // A vendored package outside the workspace uses /cargo/deps.
            // The existing registry shadow cannot affect this case.
            let vendor = project()
                .at("packages")
                .file("rules/Cargo.toml", RULES_MANIFEST)
                .file("rules/src/lib.rs", &rules)
                .file(
                    "rules/.cargo-checksum.json",
                    &format!(r#"{{"files":{{}},"package":"{checksum}"}}"#),
                )
                .build();
            for (name, reuse) in [("vendor", Reuse::Local), ("other-vendor", Reuse::Shared)] {
                let p = worktree(name, "0");
                p.change_file(".cargo/config.toml", &format!("[source.crates-io]\nreplace-with = 'local'\n[source.local]\ndirectory = '{}'\n",vendor.root().display()));
                p.change_file("consumer/Cargo.toml", "[package]\nname='consumer'\nversion='0.2.0'\nedition='2021'\n[dependencies]\nrules='0.1'\n");
                p.change_file("consumer/src/lib.rs", r#"rules::function!(text); pub fn value() -> u32 {assert!(rules::PLACE.starts_with("/cargo/deps/rules-0.1.0/")); 42}"#);
                let mut cmd = cargo(&p, "build");
                cmd.arg("-Zvirtual-paths")
                    .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
                expect(&mut cmd, CONSUMER, reuse);
                cmd.run();
                assert_value(&p, 42);
            }
        }
    }
}

#[cargo_test]
fn virtual_git_probe_rechecks_the_first_component_before_following_parents() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let checkouts = paths::cargo_home().join("git/checkouts");
    std::fs::create_dir_all(&checkouts).unwrap();
    std::fs::write(checkouts.join("value"), "17").unwrap();
    let build = |name, reuse, value| {
        let p = worktree(
            name,
            r#"
            std::fs::read_to_string("/cargo/git/0123456789abcdef/../value")
                .map_or(42, |value| value.parse().unwrap())
        "#,
        );
        let mut cmd = cargo(&p, "build");
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, value);
    };
    build("producer", Reuse::Local, 42);
    build("other", Reuse::Shared, 42);
    std::fs::create_dir(checkouts.join("0123456789abcdef")).unwrap();
    build("present", Reuse::Local, 17);
}

#[cfg(unix)]
#[cargo_test]
fn virtual_registry_probe_is_rechecked_even_for_a_dangling_link() {
    if !crate::virtual_paths::supported() {
        return;
    }
    const BODY: &str = r#"
        let path = "/cargo/registry/0123456789abcdef/package/src/lib.rs";
        std::fs::read_to_string(path).map_or(42, |value| value.parse().unwrap())
    "#;
    let registry = paths::cargo_home().join("registry");
    std::fs::create_dir_all(&registry).unwrap();
    let root = registry.join("0123456789abcdef");
    let build = |name, reuse, value| {
        let p = worktree(name, BODY);
        let mut cmd = cargo(&p, "build");
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, value);
    };
    build("producer", Reuse::Local, 42);
    build("restored", Reuse::Shared, 42);
    std::os::unix::fs::symlink("replacement", &root).unwrap();
    build("dangling", Reuse::Local, 42);
    std::fs::create_dir_all(registry.join("replacement/package/src")).unwrap();
    std::fs::write(root.join("package/src/lib.rs"), "17").unwrap();
    build("linked", Reuse::Local, 17);
    std::fs::remove_file(&root).unwrap();
    std::fs::create_dir_all(root.join("package/src")).unwrap();
    std::fs::write(root.join("package/src/lib.rs"), "99").unwrap();
    build("present", Reuse::Local, 99);
}

#[cargo_test]
fn macro_declared_in_the_workspace() {
    for source in [EXPAND_FIRST, EXPAND_LAST] {
        let input = |p: &Project, _: &str| {
            p.change_file("rules/Cargo.toml", RULES_MANIFEST);
            p.change_file("rules/src/lib.rs", RULES);
            use_declared_macro(p, "../rules", source);
        };
        let p = build_twice("42", input, Reuse::Shared);
        // The comparison also needs the source.
        cargo(&p, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .args(&["--target-dir", "verify"])
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 1 equal, 0 different, 0 not comparable",
            )
            .run();
    }
}

#[cargo_test]
fn macro_declared_outside_the_workspace() {
    let rules = project()
        .at("shared-rules")
        .file("Cargo.toml", RULES_MANIFEST)
        .file("src/lib.rs", r#"include!("../data/rules.rs");"#)
        .file("data/rules.rs", RULES)
        .build();
    let input =
        |p: &Project, _: &str| use_declared_macro(p, rules.root().to_str().unwrap(), EXPAND_LAST);
    build_twice("42", input, Reuse::Shared);
}

fn generated_rules(p: &Project, source: &str) {
    p.change_file("rules/Cargo.toml", RULES_MANIFEST);
    p.change_file(
        "rules/build.rs",
        &format!(
            r##"
            fn main() {{
                println!("cargo:rerun-if-changed=build.rs");
                let dir = std::env::var_os("OUT_DIR").unwrap();
                std::fs::write(std::path::Path::new(&dir).join("rules.rs"), r#"{}"#).unwrap();
            }}
            "##,
            RULES.replace("{:#x}", "{:x}")
        ),
    );
    p.change_file(
        "rules/src/lib.rs",
        r#"include!(concat!(env!("OUT_DIR"), "/rules.rs"));"#,
    );
    use_declared_macro(p, "../rules", source);
}

#[cargo_test]
fn macro_declared_in_generated_code() {
    build_twice("42", |p, _| generated_rules(p, EXPAND_LAST), Reuse::Shared);
}

#[cargo_test]
fn generated_declaration_before_macro_load() {
    let build = |name, reuse| {
        let p = worktree(name, "42");
        // Opt this member into script caching in its ordinary OUT_DIR.
        // The default permanent folder is a different, immutable input.
        let manifest = p.read_file("Cargo.toml");
        p.change_file(
            "Cargo.toml",
            &format!("{manifest}\n[workspace]\nmembers = ['rules']\n"),
        );
        generated_rules(&p, EXPAND_FIRST);
        let mut cmd = p.cargo("build -v -Zbuild-cache -Zbuild-cache-script=rules");
        cmd.masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
        p
    };
    let producer = build("producer", Reuse::Local);
    // A hit alone would also pass if review silently lost the source.
    // Only the consumer expands the generated declaration.
    let generated = serde_json::json!({"index": 0, "rel": b"rules.rs"});
    let pattern = paths::home().join(".cargo/storage/v2/index/*/*.json");
    assert!(producer.glob(pattern).any(|file| {
        let index: serde_json::Value =
            serde_json::from_str(&producer.read_file(file.unwrap())).unwrap();
        index["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|candidate| {
                candidate["files"].as_array().is_some_and(|files| {
                    files.iter().any(|input| {
                        input["path"]["BuildScriptOut"] == generated
                            && input["digest"].get("Blake3").is_some()
                    })
                })
            })
    }));
    build("other", Reuse::Shared);
}

/// The operating system cannot tell whether the compiler or a macro reads a
/// file of a dependency. Such a result is only valid for the same contents.
#[cargo_test]
fn file_in_a_dependency() {
    const READ: &str = r#"
        let package = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let workspace = std::path::Path::new(&package).parent().unwrap();
        let text = std::fs::read_to_string(workspace.join("rules/value.txt")).unwrap();
        text.trim().parse().unwrap()
    "#;
    let input = |value: &str| {
        let value = value.to_owned();
        move |p: &Project, _: &str| {
            p.change_file("rules/Cargo.toml", RULES_MANIFEST);
            p.change_file("rules/src/lib.rs", RULES);
            p.change_file("rules/value.txt", &value);
            use_declared_macro(p, "../rules", EXPAND_LAST);
        }
    };
    let p = build_twice(READ, input("42"), Reuse::Shared);
    assert_value(&p, 42);
    let p = worktree("changed", READ);
    input("17")(&p, "");
    cargo(&p, "build").with_stderr_contains(CONSUMER).run();
    assert_value(&p, 17);
}

/// The compiler inspects the links that lead to a registry package.
#[cargo_test]
fn linked_registry() {
    const EXPANDER: &str = "[RUNNING] [..]rustc --crate-name expander [..]";
    Package::new("derive", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                "42".parse().unwrap()
            }
            "#,
        )
        .publish();
    Package::new("expander", "1.0.0")
        .edition("2021")
        .file("build.rs", "fn main() {}")
        .dep("derive", "1.0.0")
        .file(
            "src/lib.rs",
            "mod nested; pub fn value() -> u32 { nested::value() }",
        )
        .file(
            "src/nested.rs",
            "pub fn value() -> u32 { derive::value!() }",
        )
        .publish();
    let original = paths::cargo_home();
    std::fs::create_dir_all(original.join("registry")).unwrap();
    let home = paths::home().join("linked");
    std::fs::create_dir(&home).unwrap();
    std::fs::copy(original.join("config.toml"), home.join("config.toml")).unwrap();
    std::os::unix::fs::symlink(original.join("registry"), home.join("registry")).unwrap();
    for (root, reuse) in [("producer", Reuse::Local), ("other", Reuse::Shared)] {
        let p = worktree(root, "0");
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace(r#"probe = { path = "../probe" }"#, r#"expander = "1.0.0""#),
        );
        p.change_file(
            "consumer/src/lib.rs",
            "pub fn value() -> u32 { expander::value() }",
        );
        let mut cmd = cargo(&p, "build");
        cmd.env("CARGO_HOME", &home);
        expect(&mut cmd, EXPANDER, reuse);
        cmd.run();
        assert_value(&p, 42);
    }
}

#[cargo_test]
fn explanation_names_the_input() {
    for (body, input) in [
        (
            r#"std::process::Command::new("true").output().unwrap().status.code().unwrap() as u32"#,
            "ran `[..]/true`",
        ),
        (
            r#"u32::from(std::net::TcpStream::connect("127.0.0.1:9").is_ok())"#,
            "opened a socket",
        ),
    ] {
        let p = worktree("explained", body);
        cargo(&p, "check")
            .with_stderr_contains(format!(
                "[NOTE] `consumer v0.1.0 ([ROOT]/explained/consumer)` is not shared because \
                 its macro (probe@0.1.0) {input}"
            ))
            .run();
    }
}

#[cargo_test]
fn report_names_the_input() {
    let p = worktree(
        "private",
        r#"std::fs::read_to_string("settings/limit").unwrap().parse().unwrap()"#,
    );
    p.change_file("settings/limit", "42");
    cargo(&p, "check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis", "build-cache"])
        .args(&["--config", "storage.history=true"])
        .run();
    let report = |format: &str| {
        let mut cmd = p.cargo(&format!("report cache -Zbuild-analysis {format}"));
        cmd.masquerade_as_nightly_cargo(&["build-analysis"]);
        cmd
    };
    report("")
        .with_stdout_contains("Not shared because of a macro")
        .with_stdout_contains(
            "[..] 1  consumer@0.1.0: its macro (probe@0.1.0) used `[ROOT]/private/settings/limit`",
        )
        .run();
    let output = report("--format json --redact").run();
    let output = String::from_utf8(output.stdout).unwrap();
    let json: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(json["withheld"][0]["jobs"], 1);
    assert!(json["withheld"][0]["input"]["file"].is_string());
    assert!(!output.contains("private"));
    assert!(!output.contains("probe"));

    // The same history can also contain a script with a private effect.
    p.change_file(
        "build.rs",
        r#"fn main() { std::fs::write("generated", "").unwrap(); }"#,
    );
    cargo(&p, "check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis", "build-cache"])
        .args(&["--config", "storage.history=true"])
        .run();
    report("")
        .with_stdout_contains("Results kept local")
        .with_stdout_does_not_contain("Not shared because of a macro")
        .with_stdout_contains("[..]app@0.1.0: its build script changed [..]generated[..]")
        .with_stdout_contains("[..]consumer@0.1.0: its macro (probe@0.1.0) used [..]")
        .run();
}

/// The policy for a library extends to macros that contain it.
#[cargo_test]
fn package_without_sharing() {
    let build = |root: &str, package: Option<&str>, reuse: Reuse| {
        let p = worktree(root, "helper::VALUE");
        p.change_file(
            "helper/Cargo.toml",
            r#"
            [package]
            name = "helper"
            version = "0.1.0"
            edition = "2021"
            "#,
        );
        p.change_file("helper/src/lib.rs", "pub const VALUE: u32 = 42;");
        let manifest = p.read_file("probe/Cargo.toml");
        p.change_file(
            "probe/Cargo.toml",
            &format!("{manifest}\n[dependencies]\nhelper = {{ path = \"../helper\" }}\n"),
        );
        if let Some(package) = package {
            let manifest = p.read_file("Cargo.toml");
            p.change_file(
                "Cargo.toml",
                &format!("{manifest}\n[workspace.build-cache.package.{package}]\nshare = false\n"),
            );
        }
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
    };
    build("producer", None, Reuse::Local);
    build("shared", None, Reuse::Shared);
    build("local consumer", Some("consumer"), Reuse::Local);
    build("local macro", Some("probe"), Reuse::Local);
    build("local helper", Some("helper"), Reuse::Local);
}

// Neither observation nor the environment check finds a name that a macro
// computes. Only a rebuild with another environment does.
const UNTRACKED_LIMIT: &str = r#"
    let name = ["PROBE", "LIMIT"].join("_");
    std::env::var(name).map_or(0, |value| value.parse().unwrap())
"#;

#[cargo_test]
fn local_macro_invalidates_a_restored_target() {
    Package::new("sibling", "1.0.0")
        .file("src/lib.rs", "")
        .publish();
    let tree = |root| {
        let p = worktree(root, UNTRACKED_LIMIT);
        let manifest = p.read_file("consumer/Cargo.toml");
        p.change_file(
            "consumer/Cargo.toml",
            &format!("{manifest}\nsibling = '1'\n"),
        );
        p
    };
    cargo(&tree("producer"), "build")
        .env("PROBE_LIMIT", "42")
        .run();
    let p = tree("other");
    cargo(&p, "build")
        .env("PROBE_LIMIT", "17")
        .with_stderr_does_not_contain(CONSUMER)
        .run();
    assert_value(&p, 42);

    // Keep the same target, including the stale expansion.
    let build = |version: &str| {
        let mut cmd = cargo(&p, "build");
        cmd.env("PROBE_LIMIT", "17").arg("--config").arg(format!(
            "storage.build-cache-local-packages=['probe@{version}']"
        ));
        cmd
    };
    build("0.1.1")
        .with_stderr_contains("[FRESH] consumer [..]")
        .run();
    assert_value(&p, 42);
    build("0.1.0")
        .with_stderr_contains("[FRESH] sibling [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name probe [..]")
        .with_stderr_contains(CONSUMER)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    assert_value(&p, 17);
    build("0.1.0")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    assert_value(&p, 17);
}

#[cargo_test]
fn verification_rejects_a_stale_expansion() {
    let build = |root: &str, limit: &str| {
        let p = worktree(root, UNTRACKED_LIMIT);
        let mut cmd = cargo(&p, "build");
        cmd.env("PROBE_LIMIT", limit);
        (p, cmd)
    };
    let (_, mut cmd) = build("producer", "42");
    cmd.run();
    // This documents the limit of the other checks.
    let (stale, mut cmd) = build("stale", "17");
    cmd.with_stderr_does_not_contain(CONSUMER).run();
    assert_value(&stale, 42);

    let (verified, mut cmd) = build("verified", "17");
    cmd.args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(
            "[WARNING] a cached result of `consumer v0.1.0 ([ROOT]/verified/consumer)` \
             differs from a rebuild",
        )
        .with_stderr_contains("[..]can affect these macros: probe@0.1.0")
        .with_stderr_contains(CONSUMER)
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 1 different, 0 not comparable",
        )
        .run();
    assert_value(&verified, 17);

    // The verifier leaves the producer alone. A user can keep the
    // affected version private even without changing a project manifest.
    let (private, mut cmd) = build("private", "23");
    cmd.args(&[
        "--config",
        "storage.build-cache-local-packages=['probe@0.1.0']",
    ])
    .with_stderr_contains(CONSUMER)
    .run();
    assert_value(&private, 23);
    let (original, mut cmd) = build("original", "42");
    cmd.args(&[
        "--config",
        "storage.build-cache-local-packages=['probe@0.1.1']",
    ])
    .with_stderr_does_not_contain(CONSUMER)
    .run();
    assert_value(&original, 42);
}

#[cargo_test]
fn verification_finds_dependence_on_the_location() {
    const BODY: &str = r#"std::env::var("CARGO_MANIFEST_DIR").unwrap().len() as u32"#;
    build_twice(BODY, |_, _| {}, Reuse::Shared);
    let p = worktree("a longer name", BODY);
    cargo(&p, "build")
        .args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(CONSUMER)
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 1 different, 0 not comparable",
        )
        .run();
    assert_value(&p, p.root().join("consumer").as_os_str().len() as u32);
}

#[cargo_test]
fn verification_keeps_virtual_paths_and_rechecks_the_environment() {
    if !crate::virtual_paths::supported() {
        return;
    }
    const BODY: &str = r#"
        let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let tmp = std::env::temp_dir();
        let name = ["PROBE", "LIMIT"].join("_");
        let extra = std::env::var(name).map_or(0, |n| n.parse::<u32>().unwrap());
        (manifest.len() + cwd.as_os_str().len() + tmp.as_os_str().len()) as u32 + extra
    "#;
    let build = |p: &Project| {
        let mut cmd = cargo(p, "build");
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"])
            .args(&["--config", "build-cache.verify='macros'"])
            .env(
                "CARGO_LOG",
                "cargo::shared_storage::build_cache::verify=trace",
            )
            .env_remove("PROBE_LIMIT");
        cmd
    };
    build(&worktree("producer", BODY)).run();
    let same = worktree("another-checkout", BODY);
    // The virtual path also allows Cargo to restore the linked application.
    build(&same)
        .with_stderr_contains(
            "[..]staging virtual verification[..]/fingerprint/cargo-build-cache-verify[..]",
        )
        .with_stderr_does_not_contain(CONSUMER)
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
        )
        .run();
    assert!(
        same.glob(same.build_dir().join("**/cargo-build-cache-verify*"))
            .next()
            .is_none()
    );
    let value =
        ("/cargo/source/consumer".len() + "/cargo/source".len() + "/cargo/tmp".len()) as u32;
    assert_value(&same, value);

    let changed = worktree("changed", BODY);
    build(&changed)
        .env("PROBE_LIMIT", "17")
        .with_stderr_contains(CONSUMER)
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 1 different, 0 not comparable",
        )
        .run();
    assert_value(&changed, value + 17);
}

/// Both temporary output directories would produce the same value as the
/// producer. No declaration was needed to share the library.
#[cargo_test]
fn verification_checks_the_actual_output_directory() {
    const BODY: &str = r#"
        let mut args = std::env::args_os();
        args.find(|arg| arg == "--out-dir").unwrap();
        let path = std::path::PathBuf::from(args.next().unwrap());
        if path.iter().any(|part| part == "receiver-marker") { 5 } else { 3 }
    "#;
    let producer = worktree("producer", BODY);
    cargo(&producer, "build").run();
    assert_value(&producer, 3);
    let receiver = worktree("receiver-marker", BODY);
    let output = cargo(&receiver, "build")
        .args(&["--config", "build-cache.verify='macros'"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains("[..]a cached result of `consumer [..]differs from a rebuild")
        .with_stderr_does_not_contain("[..]storage.build-cache-macro-contracts[..]")
        .run();
    assert_private_miss(&output.stderr, "rebuild-differs", true);
    assert_value(&receiver, 5);
}

/// Inputs that the request covers do not count as a difference.
#[cargo_test]
fn verification_accepts_covered_inputs() {
    const BODY: &str = r#"
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let path = std::path::Path::new(&root).join("limit");
        let limit: u32 = std::fs::read_to_string(path).unwrap().parse().unwrap();
        limit + std::env::var("PROBE_LIMIT").unwrap().parse::<u32>().unwrap()
    "#;
    for (root, incremental) in [
        ("producer", "0"),
        ("other", "0"),
        ("incremental producer", "1"),
        ("incremental other", "1"),
    ] {
        let p = worktree(root, BODY);
        p.change_file("consumer/limit", "40");
        p.change_file("consumer/build.rs", "fn main() { probe::value!(); }");
        let manifest = p.read_file("consumer/Cargo.toml");
        p.change_file(
            "consumer/Cargo.toml",
            &format!("{manifest}\n[build-dependencies]\nprobe = {{ path = \"../probe\" }}\n"),
        );
        // The compiler reports this variable in dep-info.
        p.change_file(
            "consumer/src/lib.rs",
            r#"pub fn value() -> u32 { probe::value!() + env!("AMBIENT").len() as u32 }"#,
        );
        let mut cmd = cargo(&p, "build");
        cmd.env("PROBE_LIMIT", "1")
            .env("AMBIENT", "x")
            .env("CARGO_INCREMENTAL", incremental)
            .args(&["--config", "build-cache.verify='macros'"]);
        match root {
            "other" => cmd
                .with_stderr_contains(CONSUMER)
                .with_stderr_contains(SCRIPT)
                .with_stderr_contains(
                    "[..]Verified restored macro expansions: 3 equal, 0 different, 0 not comparable",
                ),
            // The build script's partitioning can differ. Its private
            // rebuild leaves no shared script result for the final link.
            "incremental other" => cmd
                .with_stderr_contains(CONSUMER)
                .with_stderr_contains(SCRIPT)
                .with_stderr_contains(
                    "[..]Verified restored macro expansions: 1 equal, 0 different, 1 not comparable",
                ),
            _ => cmd.with_stderr_contains(
                "[WARNING] `build-cache.verify` had no restored macro expansions to compare",
            ),
        };
        cmd.run();
        assert_value(&p, 42);
    }
}

/// Cargo maps the sources of a registry package through their parent
/// directory, which also covers the macros that its dependencies declare. A
/// failure elsewhere in the build does not hide the summary.
#[cargo_test]
fn verification_of_a_registry_package() {
    verify_registry_package("");
}

#[cargo_test]
fn verification_of_a_local_registry_package() {
    verify_registry_package(
        r#"pub const SOURCE: &str = env!("CARGO_MANIFEST_DIR");
    pub const DIR: &str = env!("SCRIPT_DIR");"#,
    );
}

fn verify_registry_package(extra: &str) {
    Package::new("derive", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                let value = std::env::var("INHERITED_REGISTRY_PATH").unwrap_or_default();
                if !value.is_empty() {
                    let cwd = std::env::current_dir().unwrap();
                    assert_eq!(cwd, std::path::Path::new(&value));
                    let path = proc_macro::Span::call_site().local_file().unwrap();
                    assert_eq!(path, cwd.join("src/lib.rs"));
                }
                format!("{{ let _ = {value:?}; 42 }}").parse().unwrap()
            }
            "#,
        )
        .publish();
    Package::new("rules", "1.0.0")
        .file(
            "src/lib.rs",
            r#"
            #[macro_export]
            macro_rules! function {
                ($name:ident) => { pub fn $name() -> String { format!("{:#x}", 1) } };
            }
            "#,
        )
        .publish();
    let script = if extra.is_empty() {
        "fn main() {}"
    } else {
        r#"fn main() {
            println!("cargo::rustc-env=SCRIPT_DIR={}", env!("CARGO_MANIFEST_DIR"));
        }"#
    };
    Package::new("expander", "1.0.0")
        .edition("2021")
        .file("build.rs", script)
        .dep("derive", "1.0.0")
        .dep("rules", "1.0.0")
        .file(
            "src/lib.rs",
            &[
                extra,
                r#"
            #[derive(Debug)] pub struct Value(pub u32);
            rules::function!(text);
            #[inline] pub fn value<T>(_: T) -> u32 { derive::value!() }
            "#,
            ]
            .concat(),
        )
        .publish();
    let build = |root: &str, source: &str| {
        let p = worktree(root, "0");
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace(r#"probe = { path = "../probe" }"#, r#"expander = "1.0.0""#),
        );
        p.change_file("consumer/src/lib.rs", source);
        let mut cmd = cargo(&p, "build");
        if !extra.is_empty() {
            p.cargo("fetch").run();
            let index = std::fs::read_dir(paths::cargo_home().join("registry/src"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let package = index.join("expander-1.0.0");
            assert!(package.is_dir());
            cmd.env("INHERITED_REGISTRY_PATH", &package);
        }
        cmd
    };
    build("producer", "pub fn value() -> u32 { expander::value(0) }").run();
    build("other", "pub fn value() -> u32 { missing() }")
        .args(&["--config", "build-cache.verify='macros'"])
        .with_status(101)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name expander [..]")
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 1 equal, 0 different, 0 not comparable",
        )
        .run();
}

/// The value differs from the producer, so a rebuild without the variable
/// would confirm the stale result.
#[cargo_test]
fn verification_uses_the_actual_environment() {
    const BODY: &str = r#"
        let name = ["PROBE", "LIMIT"].join("_");
        std::env::var(name).map_or(0, |value| value.parse().unwrap())
    "#;
    cargo(&worktree("producer", BODY), "build").run();
    let p = worktree("verified", BODY);
    cargo(&p, "build")
        .env("PROBE_LIMIT", "17")
        .args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 1 different, 0 not comparable",
        )
        .run();
    assert_value(&p, 17);
}

/// Most macros cannot read any variable, although they contain this name.
#[cargo_test]
fn path_without_a_reader() {
    let mut directories = ["first", "second"].into_iter();
    for reuse in [Reuse::Local, Reuse::Shared] {
        let root = directories.next().unwrap();
        let mut cmd = cargo(&worktree(root, "42"), "build");
        let inherited = std::env::var_os("PATH").unwrap();
        let path = [paths::root().join(format!("tools-{root}"))];
        let path = path.into_iter().chain(std::env::split_paths(&inherited));
        cmd.env("PATH", std::env::join_paths(path).unwrap());
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
    }
}

/// The name of this variable occurs in every library.
#[cargo_test]
fn text_of_path() {
    const BODY: &str = r#"std::env::var("PATH").unwrap().contains("/some-marker") as u32"#;
    let build = |root: &str, directory: Option<&str>| {
        let p = worktree(root, BODY);
        let mut cmd = cargo(&p, "build");
        if let Some(directory) = directory {
            let inherited = std::env::var_os("PATH").unwrap();
            let directory = paths::root().join(directory);
            let path = [directory]
                .into_iter()
                .chain(std::env::split_paths(&inherited));
            cmd.env("PATH", std::env::join_paths(path).unwrap());
        }
        cmd.run();
        p
    };
    assert_value(&build("producer", None), 0);
    assert_value(&build("other", Some("some-marker")), 1);
}

#[cargo_test]
fn virtual_macro_rechecks_absent_output_roots() {
    if !crate::virtual_paths::supported() {
        return;
    }
    for (name, reuse, value, setup) in [
        ("producer", Reuse::Local, 42, ":"),
        ("other", Reuse::Shared, 42, ":"),
        (
            "shadow",
            Reuse::Local,
            17,
            "mkdir /cargo/native-out && echo -n 17 >/cargo/native-out/value",
        ),
        (
            "build",
            Reuse::Local,
            23,
            "mkdir /cargo/build-dir && echo -n 23 >/cargo/build-dir/value",
        ),
    ] {
        let p = worktree(
            name,
            r#"
                ["/cargo/native-out/value", "/cargo/build-dir/value"]
                    .into_iter()
                    .find_map(|path| std::fs::read_to_string(path).ok())
                    .map_or(42, |value| value.parse().unwrap())
            "#,
        );
        let mut cmd = crate::virtual_paths::virtual_cargo(&p, "vfs --session");
        cmd.args(&[
            "--",
            "sh",
            "-ec",
            &format!(r#"{setup}; exec "$CARGO" build -v -Zbuild-cache"#),
        ]);
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, value);
    }
}

/// A claim is about audited executable bytes, not a package name.
fn audited_probe() -> String {
    let p = worktree("audit", "42");
    cargo(&p, "build").run();
    probe_digest(&p)
}

fn probe_digest(p: &Project) -> String {
    let file = p
        .glob("target/debug/**/libprobe-*.so")
        .next()
        .unwrap()
        .unwrap();
    blake3::hash(&std::fs::read(file).unwrap()).to_string()
}

fn with_workspace_root(name: &str, body: &str) -> Project {
    let p = worktree(name, body);
    p.change_file(
        ".cargo/config.toml",
        "[env]\nPROJECT_ROOT = { value = '', relative = true }",
    );
    p
}

#[cargo_test]
fn history_explains_only_observed_workspace_moves() {
    let build = |name: &str, inherited: Option<&str>| {
        let p = with_workspace_root(name, "42");
        let manifest = std::fs::read_to_string(p.root().join("Cargo.toml")).unwrap();
        p.change_file(
            "Cargo.toml",
            &format!("{manifest}\n[workspace]\nmembers = ['consumer', 'probe']"),
        );
        // End at the consumer. A later publication could replace the local
        // diagnostic slot even if its cache entry remains available.
        let mut build = p.cargo("build -p consumer -Zbuild-cache -Zbuild-analysis");
        build
            .masquerade_as_nightly_cargo(&["build-cache", "build-analysis"])
            .env_remove("PROJECT_ROOT")
            .arg("--config")
            .arg("storage.history=true")
            // A declaration for an unrelated binary cannot mask this change.
            .arg("--config")
            .arg(format!(
                "storage.build-cache-macro-contracts=['{}:independent-of-env:PROJECT_ROOT']",
                "0".repeat(64)
            ));
        if let Some(value) = inherited {
            build.env("PROJECT_ROOT", value);
        }
        build.run();
        p
    };
    let report = |p: &Project, flags: &[&str]| {
        let mut cmd = p.cargo("report cache -Zbuild-analysis --format json");
        cmd.masquerade_as_nightly_cargo(&["build-analysis"])
            .args(flags);
        serde_json::from_slice::<serde_json::Value>(&cmd.run().stdout).unwrap()
    };
    let producer = build("first-private-root", None);
    assert!(report(&producer, &[]).get("workspace_moves").is_none());
    let p = build("other-private-root", None);
    let summary = report(&p, &[]);
    let rows = summary["workspace_moves"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["jobs"], 1);
    assert_eq!(rows[0]["package"], "consumer@0.1.0");
    assert_eq!(rows[0]["variables"], serde_json::json!(["PROJECT_ROOT"]));
    assert_eq!(rows[0]["macros"], serde_json::json!(["probe@0.1.0"]));
    assert!(!rows[0].to_string().contains("private-root"));
    let digest = probe_digest(&p);
    assert!(!summary.to_string().contains(&digest));
    assert!(rows[0].get("macro_inputs").is_none());
    let inventory = report(&p, &["--macro-inputs"]);
    assert_eq!(
        inventory["workspace_moves"][0]["macro_inputs"],
        serde_json::json!([{"package": "probe@0.1.0", "blake3": digest}])
    );
    let redacted = report(&p, &["--redact"]);
    assert!(!redacted.to_string().contains(&digest));
    assert!(
        redacted["workspace_moves"]
            .to_string()
            .contains("variable-")
    );
    for name in ["PROJECT_ROOT", "probe", "consumer", "private-root"] {
        assert!(!redacted.to_string().contains(name), "{name}");
    }
    let html = p
        .cargo("report cache -Zbuild-analysis --format html --redact")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .run();
    let html = String::from_utf8(html.stdout).unwrap();
    let (_, json) = html
        .split_once(r#"<script type="application/json" id="report">"#)
        .unwrap();
    let (json, _) = json.split_once("</script>").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(json).unwrap(),
        redacted
    );
    p.cargo("report cache -Zbuild-analysis --misses")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_stdout_contains("[..]consumer@0.1.0  PROJECT_ROOT  probe@0.1.0")
        .run();
    // An effective literal is still an environment miss, but no longer
    // evidence of a configured root changing between the two commands.
    let other = build("overridden", Some("not-a-checkout"));
    let summary = report(&other, &[]);
    assert!(summary.get("workspace_moves").is_none());
    assert!(!summary.to_string().contains("not-a-checkout"));
}

#[cargo_test]
fn macro_contract_requires_exact_library_and_workspace_setting() {
    let digest = audited_probe();
    let pin =
        format!("storage.build-cache-macro-contracts=['{digest}:independent-of-env:PROJECT_ROOT']");
    for (name, approved, tracked, reuse) in [
        ("producer", true, false, Reuse::Local),
        ("recipient", true, false, Reuse::Shared),
        ("verified", true, false, Reuse::Local),
        ("default", false, false, Reuse::Local),
        ("tracked", true, true, Reuse::Local),
    ] {
        let p = with_workspace_root(name, "42");
        let mut cmd = cargo(&p, "build");
        cmd.env_remove("PROJECT_ROOT");
        if approved {
            cmd.arg("--config").arg(&pin);
        }
        if tracked {
            cmd.env(
                "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_TRACK",
                "PROJECT_ROOT",
            );
        }
        if name == "verified" {
            cmd.args(&["--config", "build-cache.verify='macros'"])
                .env("CARGO_LOG", "cargo::build_cache_report=debug")
                .with_stderr_contains(
                    "[..]Verified restored macro expansions: 1 equal, 0 different, 0 not comparable",
                );
        }
        expect(&mut cmd, CONSUMER, reuse);
        let output = cmd.run();
        if name == "verified" {
            assert_private_miss(&output.stderr, "verify-consumer", true);
            // The consumer wrote its normal dep-info. A repeat should be fresh.
            cargo(&p, "build")
                .env_remove("PROJECT_ROOT")
                .arg("--config")
                .arg(&pin)
                .with_stderr_contains("[FRESH] consumer v0.1.0 [..]")
                .run();
        }
        assert_value(&p, 42);
    }

    // A changed module now reads the setting through a computed name.
    for name in ["reader", "other-reader"] {
        let p = with_workspace_root(
            name,
            r#"let name = ["PROJECT", "ROOT"].join("_");
               let root = std::env::var_os(name).unwrap();
               std::path::Path::new(&root).file_name().unwrap().len() as u32"#,
        );
        cargo(&p, "build")
            .env_remove("PROJECT_ROOT")
            .arg("--config")
            .arg(&pin)
            .with_stderr_contains(CONSUMER)
            .run();
        assert_value(&p, name.len() as u32);
    }
}

#[cargo_test]
fn macro_contract_preserves_rustc_env_dep() {
    let digest = audited_probe();
    let pin =
        format!("storage.build-cache-macro-contracts=['{digest}:independent-of-env:PROJECT_ROOT']");
    for name in ["new", "different"] {
        let p = with_workspace_root(name, "42");
        // Constant-fold the length. Otherwise the rlib embeds the path and
        // is rejected before we can exercise dep-info or verification.
        p.change_file(
            "Cargo.toml",
            &format!(
                "{}\n[profile.dev.package.consumer]\nopt-level = 1\n",
                p.read_file("Cargo.toml")
            ),
        );
        p.change_file(
            "consumer/src/lib.rs",
            r#"
            pub fn value() -> u32 { probe::value!() + env!("PROJECT_ROOT").len() as u32 }
        "#,
        );
        cargo(&p, "build")
            .env_remove("PROJECT_ROOT")
            .arg("--config")
            .arg(&pin)
            .with_stderr_contains(CONSUMER)
            .run();
        assert_value(&p, 42 + p.root().join("").as_os_str().len() as u32);
        // A private copy must not change a tracked input and then blame
        // the declaration for the difference.
        cargo(&p, "build --target-dir alternate")
            .env_remove("PROJECT_ROOT")
            .arg("--config")
            .arg(&pin)
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_contains(CONSUMER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 0 equal, 0 different, 1 not comparable",
            )
            .run();
    }
}

#[cargo_test]
fn macro_contract_verifier_varies_root_for_registry_consumers() {
    verify_registry_claim(
        "independent-of-env:PROJECT_ROOT",
        r#"
            let root = std::env::var(["PROJECT", "ROOT"].join("_")).unwrap();
            assert!(root.ends_with('/'));
            if root.ends_with("/audit/") { "42" } else { "17" }
        "#,
        "rebuild-differs",
    );
}

#[cargo_test]
fn macro_contract_verifier_checks_build_directory_claims() {
    verify_registry_claim(
        "independent-of-build-dir",
        r#"
            // The private copy cannot compile this macro expansion. No
            // workspace variable has been declared independent here.
            assert!(!std::env::args_os().any(|arg| {
                arg.to_string_lossy().contains("cargo-build-cache-verify")
            }));
            "42"
        "#,
        "rebuild-unavailable",
    );
}

fn verify_registry_claim(property: &str, body: &str, reason: &str) {
    Package::new("probe", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            &format!(
                r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{
                {{ {body} }}.parse().unwrap()
            }}
            "#
            ),
        )
        .publish();
    Package::new("consumer", "1.0.0")
        .edition("2021")
        .dep("probe", "1.0.0")
        .file("src/lib.rs", "pub fn value() -> u32 { probe::value!() }")
        .publish();
    let p = with_workspace_root("audit", "0");
    p.change_file(
        "Cargo.toml",
        &p.read_file("Cargo.toml").replace(
            r#"consumer = { path = "consumer" }"#,
            r#"consumer = "1.0.0""#,
        ),
    );
    cargo(&p, "build").env_remove("PROJECT_ROOT").run();
    assert_value(&p, 42);
    let file = p
        .glob("target/debug/**/libprobe-*.so")
        .next()
        .unwrap()
        .unwrap();
    let digest = blake3::hash(&std::fs::read(file).unwrap());
    let pin = format!("storage.build-cache-macro-contracts=['{digest}:{property}']");
    // Keep the original checkout. The verifier must supply its own root
    // even though the registry package has a different working directory.
    cargo(&p, "build --target-dir producer")
        .env_remove("PROJECT_ROOT")
        .arg("--config")
        .arg(&pin)
        .with_stderr_contains(CONSUMER)
        .run();
    let mut verify = cargo(&p, "build --target-dir verify");
    verify.env_remove("PROJECT_ROOT").arg("--config").arg(&pin);
    verify_private_fallback(&mut verify, reason);
}

fn verify_private_fallback(cmd: &mut Execs, reason: &str) {
    cmd.args(&["--config", "build-cache.verify='macros'"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(CONSUMER);
    match reason {
        "rebuild-differs" => cmd
            .with_stderr_contains("[..]remove the affected declarations from [..]")
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 0 equal, 1 different, 0 not comparable",
            ),
        "rebuild-unavailable" => cmd
            .with_stderr_contains("[..]could not verify a cached result of `consumer [..]")
            .with_stderr_contains("[..]did not install the cached result[..]probe@[..]")
            .with_stderr_contains("[..]review the declarations in [..]")
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 0 equal, 0 different, 1 not comparable",
            ),
        _ => unreachable!(),
    };
    assert_private_miss(&cmd.run().stderr, reason, true);
}

fn assert_private_miss(stderr: &[u8], reason: &str, success: bool) {
    let log = std::str::from_utf8(stderr).unwrap();
    let unit = log
        .lines()
        .filter_map(|line| line.split_once("build-cache-unit-v1 "))
        .map(|(_, json)| serde_json::from_str::<serde_json::Value>(json).unwrap())
        .find(|unit| unit["identity"]["package"] == "consumer")
        .unwrap();
    assert_eq!(unit["success"], success);
    assert_eq!(unit["decision"]["outcome"], "miss");
    assert_eq!(unit["decision"]["reason"], reason);
    assert!(unit.get("publication").unwrap().is_null(), "{unit}");
}

#[cargo_test]
fn macro_contract_verifier_detects_an_incorrect_claim() {
    verify_incorrect_claim(
        r#"
        let name = ["PROJECT", "ROOT"].join("_");
        let root = std::env::var_os(name).unwrap();
        std::path::Path::new(&root).file_name().unwrap().len() as u32
    "#,
        "rebuild-differs",
    );
}

#[cargo_test]
fn macro_contract_verifier_checks_the_actual_workspace() {
    // Both private roots and the producer would return 3. Only the
    // receiving workspace exposes the false declaration.
    verify_incorrect_claim(
        r#"
        let root = std::env::var_os(["PROJECT", "ROOT"].join("_")).unwrap();
        if std::path::Path::new(&root).ends_with("other") { 5 } else { 3 }
    "#,
        "rebuild-differs",
    );
}

#[cargo_test]
fn macro_contract_verifier_preserves_a_consumer_error() {
    let body = r#"
        let root = std::env::var_os(["PROJECT", "ROOT"].join("_")).unwrap();
        assert!(!std::path::Path::new(&root).ends_with("other"), "consumer marker");
        42
    "#;
    let p = with_workspace_root("audit", body);
    cargo(&p, "build").env_remove("PROJECT_ROOT").run();
    let pin = format!(
        "storage.build-cache-macro-contracts=['{}:independent-of-env:PROJECT_ROOT']",
        probe_digest(&p)
    );
    let producer = with_workspace_root("one", body);
    cargo(&producer, "build")
        .env_remove("PROJECT_ROOT")
        .arg("--config")
        .arg(&pin)
        .run();
    let p = with_workspace_root("other", body);
    let output = cargo(&p, "build")
        .env_remove("PROJECT_ROOT")
        .arg("--config")
        .arg(&pin)
        .args(&["--config", "build-cache.verify='macros'"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_status(101)
        .with_stderr_contains("[..]consumer marker[..]")
        .with_stderr_contains("[..]did not install the cached result[..]probe@[..]")
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 0 different, 1 not comparable",
        )
        .run();
    assert_private_miss(&output.stderr, "rebuild-unavailable", false);
    assert!(!p.bin("app").exists());
}

#[cargo_test]
fn macro_contract_verifier_rebuilds_when_the_private_copy_fails() {
    // The same false declaration can also prevent verification itself.
    // The cached value is 3. The real compiler must produce 5.
    verify_incorrect_claim(
        r#"
        let name = ["PROJECT", "ROOT"].join("_");
        let root = std::env::var_os(name).unwrap();
        let dir = std::path::Path::new(&root).file_name().unwrap();
        assert!(dir == "audit" || dir == "one" || dir == "other");
        dir.len() as u32
    "#,
        "rebuild-unavailable",
    );
}

fn verify_incorrect_claim(body: &str, reason: &str) {
    let p = with_workspace_root("audit", body);
    cargo(&p, "build").env_remove("PROJECT_ROOT").run();
    let file = p
        .glob("target/debug/**/libprobe-*.so")
        .next()
        .unwrap()
        .unwrap();
    let digest = blake3::hash(&std::fs::read(file).unwrap());
    // Deliberately make a false statement about an untracked input.
    let pin =
        format!("storage.build-cache-macro-contracts=['{digest}:independent-of-env:PROJECT_ROOT']");
    for name in ["one", "other"] {
        let p = with_workspace_root(name, body);
        let mut cmd = cargo(&p, "build");
        cmd.env_remove("PROJECT_ROOT").arg("--config").arg(&pin);
        if name == "other" {
            verify_private_fallback(&mut cmd, reason);
        } else {
            cmd.with_stderr_contains(CONSUMER).run();
        }
        assert_value(&p, name.len() as u32);
    }
}

#[cargo_test]
fn macro_contract_cannot_be_approved_by_a_project() {
    let p = worktree("untrusted", "42");
    let digest = blake3::hash(b"macro");
    let selection = format!("build-cache-macro-contracts=['{digest}:independent-of-build-dir']");
    p.change_file(".cargo/config.toml", &format!("[storage]\n{selection}"));
    for extend in [false, true] {
        let mut cmd = cargo(&p, "build");
        if extend {
            cmd.arg("--config").arg(format!("storage.{selection}"));
        }
        cmd.with_status(101)
            .with_stderr_contains(
                "[ERROR] storage.build-cache-macro-contracts must be configured by the user",
            )
            .run();
    }
}

#[cargo_test]
fn registry_macro_build_directory_contract_preserves_ancestor_observations() {
    registry_macro_build_directory(RegistryCase::Ancestors);
}

#[cargo_test]
fn registry_macro_build_directory_ignores_independently_bound_misses() {
    registry_macro_build_directory(RegistryCase::Sibling);
}

#[cargo_test]
fn registry_macro_build_directory_requires_producer_history() {
    registry_macro_build_directory(RegistryCase::NoProducerHistory);
}

enum RegistryCase {
    Ancestors,
    Sibling,
    NoProducerHistory,
}

fn registry_macro_build_directory(case: RegistryCase) {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    // A different executable with the same crate name must not authorize this one.
    let unrelated = audited_probe();
    Package::new("probe", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                use std::os::unix::fs::PermissionsExt;
                // Make both observations ourselves, regardless of which paths
                // rustc happens to canonicalize while writing dep-info.
                let manifest = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
                manifest.join("src/lib.rs").canonicalize().unwrap();
                let home = std::env::var_os("CARGO_HOME").unwrap();
                let mode = std::fs::symlink_metadata(home).unwrap().permissions().mode();
                if mode & 0o1000 == 0 { "42" } else { "17" }.parse().unwrap()
            }
            "#,
        )
        .publish();
    let _lock = lock_absolute_fixtures();
    let storage = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut source = String::from(
        r#"
            include!(concat!(env!("OUT_DIR"), "/private.rs"));
            pub fn value() -> u32 { probe::value!() + OFFSET }
            "#,
    );
    if matches!(case, RegistryCase::Sibling) {
        // This absolute input shares an ancestor with the target but is
        // neither a registry source ancestor nor a generated file.
        let file = storage.path().join("sibling");
        fs::write(&file, "same bytes").unwrap();
        source.push_str(&format!(
            "pub const EXTRA: &[u8] = include_bytes!({file:?});"
        ));
    }
    Package::new("consumer", "1.0.0")
        .edition("2021")
        .dep("probe", "1.0.0")
        .file(
            "build.rs",
            r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("private.rs"), "pub const OFFSET: u32 = 1;").unwrap();
            }
            "#,
        )
        .file("src/lib.rs", &source)
        .publish();

    // Cargo home is a lexical ancestor of both the package and its
    // generated input. Only the registry resolves outside that home.
    // Canonicalization observes the registry's parents. Parallel tests
    // add sibling directories inside cit/ while this macro runs, which
    // would correctly prevent publication. Isolate both registry spellings.
    let home = storage.path().join("linked");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::copy(
        paths::cargo_home().join("config.toml"),
        home.join("config.toml"),
    )
    .unwrap();
    let registry = storage.path().join("registry");
    fs::create_dir(&registry).unwrap();
    symlink(&registry, home.join("registry")).unwrap();

    let build = |name: &str, pin: Option<&str>, workspace: bool, reuse: Reuse, value: u32| {
        let p = if workspace {
            with_workspace_root(name, "0")
        } else {
            worktree(name, "0")
        };
        // Keep the app for the value check, but don't let its publication
        // evict the consumer's entry from the bounded local diagnostics.
        let manifest = p.read_file("Cargo.toml").replace(
            r#"consumer = { path = "consumer" }"#,
            r#"consumer = "1.0.0""#,
        );
        p.change_file(
            "Cargo.toml",
            &format!("{manifest}\n[workspace.build-cache.package.app]\nshare = false\n"),
        );
        let mut cmd = cargo(&p, "build");
        cmd.env("CARGO_HOME", &home).env_remove("PROJECT_ROOT");
        let history = pin.is_none()
            && !(name == "discover" && matches!(case, RegistryCase::NoProducerHistory));
        if history {
            cmd.arg("-Zbuild-analysis")
                .masquerade_as_nightly_cargo(&["build-analysis", "build-cache"])
                .args(&["--config", "storage.history=true"]);
        }
        if let Some(digest) = pin {
            let mut contracts = vec![format!("{digest}:independent-of-build-dir")];
            if workspace {
                contracts.push(format!("{digest}:independent-of-env:PROJECT_ROOT"));
            }
            cmd.arg("--config")
                .arg(format!("storage.build-cache-macro-contracts={contracts:?}"));
        }
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, value);
        let digest = probe_digest(&p);
        let report = |flags: &str| {
            let mut cmd = p.cargo(&format!("report cache -Zbuild-analysis {flags}"));
            cmd.masquerade_as_nightly_cargo(&["build-analysis"])
                .env("CARGO_HOME", &home);
            cmd
        };
        if history {
            let data = report("--format json").run();
            let summary: serde_json::Value = serde_json::from_slice(&data.stdout).unwrap();
            if name == "discover" {
                assert!(summary.get("build_directory_moves").is_none());
            } else if !matches!(case, RegistryCase::Ancestors) {
                // Require a real candidate comparison. A cold miss would
                // leave this row absent even with a broken guard.
                assert!(
                    summary["misses"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["name"] == "miss/generated-path-mismatch"),
                    "{summary}"
                );
                assert!(summary.get("build_directory_moves").is_none());
            } else {
                let rows = summary["build_directory_moves"].as_array().unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["package"], "consumer@1.0.0");
                assert_eq!(rows[0]["macros"], serde_json::json!(["probe@1.0.0"]));
                assert_eq!(rows[0]["jobs"], 1);
                assert!(rows[0].get("variables").is_none());
                assert!(rows[0].get("macro_inputs").is_none());
                assert!(!summary.to_string().contains(&digest));
                let data = report("--format json --macro-inputs").run();
                let inventory: serde_json::Value = serde_json::from_slice(&data.stdout).unwrap();
                assert_eq!(
                    inventory["build_directory_moves"][0]["macro_inputs"],
                    serde_json::json!([{"package": "probe@1.0.0", "blake3": digest}])
                );
                assert!(!inventory.to_string().contains(home.to_str().unwrap()));
                for flags in ["--format html", "--misses"] {
                    let output = String::from_utf8(report(flags).run().stdout).unwrap();
                    assert!(!output.contains(&digest), "{flags}");
                }
                report("--misses")
                    .with_stdout_contains("[..]consumer@1.0.0  probe@1.0.0")
                    .run();
                for flags in [
                    "--format json --redact",
                    "--format html --redact",
                    "--misses --redact",
                ] {
                    let output = String::from_utf8(report(flags).run().stdout).unwrap();
                    for name in [
                        "consumer@1.0.0",
                        "probe@1.0.0",
                        &digest,
                        home.to_str().unwrap(),
                    ] {
                        assert!(!output.contains(name), "{name} in {flags}");
                    }
                    assert!(output.contains("package-"));
                }
            }
        }
        digest
    };

    let digest = build("discover", None, false, Reuse::Local, 43);
    if !matches!(case, RegistryCase::Ancestors) {
        assert_eq!(build("default", None, false, Reuse::Local, 43), digest);
        return;
    }
    assert_ne!(digest, unrelated);
    for (name, pin, workspace, reuse) in [
        ("default", None, false, Reuse::Local),
        ("approved", Some(digest.as_str()), false, Reuse::Local),
        ("recipient", Some(digest.as_str()), false, Reuse::Shared),
        ("wrong", Some(unrelated.as_str()), false, Reuse::Local),
        ("both", Some(digest.as_str()), true, Reuse::Local),
        ("both-recipient", Some(digest.as_str()), true, Reuse::Shared),
    ] {
        assert_eq!(build(name, pin, workspace, reuse, 43), digest, "{name}");
    }

    // Keep spelling, resolved source, generated bytes and library unchanged.
    // The declaration cannot waive the observed directory mode.
    fs::set_permissions(&home, fs::Permissions::from_mode(0o1700)).unwrap();
    assert_eq!(
        build("changed", Some(&digest), true, Reuse::Local, 18),
        digest
    );
}
