//! Reuse of applications, examples, tests and benchmarks.

use crate::prelude::*;
use cargo_test_support::{Execs, Project, project};

const UNIT_TEST: &str = "[RUNNING] [..]rustc --crate-name member [..] --test [..]";
const TEST: &str = "[RUNNING] [..]rustc --crate-name check [..]";
const APP: &str = "[RUNNING] [..]rustc --crate-name app [..]";
const EXAMPLE: &str = "[RUNNING] [..]rustc --crate-name demo [..]";

/// Create a package with a library, an application, an example and a test.
fn package(root: &str, test: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "member"
            version = "0.1.0"
            edition = "2021"
            [[bin]]
            name = "app"
            path = "src/main.rs"
            [profile.dev]
            trim-paths = "all"
            incremental = false
            "#,
        )
        .file(
            "src/lib.rs",
            "pub fn value() -> u32 { 42 } #[test] fn unit() { assert_eq!(value(), 42); }",
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", member::value()); }"#,
        )
        .file("examples/demo.rs", r#"fn main() { println!("demo"); }"#)
        .file("tests/check.rs", test)
        .build()
}

fn cargo(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{command} -v -Zbuild-cache"));
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
    cmd
}

const PORTABLE: &str = r#"
    #[test]
    fn runs_the_application() {
        let app = std::env::var_os("CARGO_BIN_EXE_app").unwrap();
        let output = std::process::Command::new(app).output().unwrap();
        assert_eq!(output.stdout, b"42\n");
        println!("in {}", std::env::var("CARGO_MANIFEST_DIR").unwrap());
    }
"#;

#[cargo_test]
fn test_programs() {
    cargo(&package("first", PORTABLE), "test")
        .with_stderr_contains(UNIT_TEST)
        .with_stderr_contains(TEST)
        .with_stderr_contains(APP)
        .with_stderr_contains(EXAMPLE)
        .run();
    let second = package("second", PORTABLE);
    cargo(&second, "test")
        .args(&["--", "--nocapture"])
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .with_stdout_contains("test unit ... ok")
        .with_stdout_contains("in [ROOT]/second")
        .run();
    cargo(&second, "test --no-run")
        .with_stderr_does_not_contain("[..]rustc --crate-name [..]")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("42\n")
        .run();

    // Each program contains the library.
    let changed = package("changed", PORTABLE);
    changed.change_file("src/lib.rs", "pub fn value() -> u32 { 17 }");
    cargo(&changed, "test --test check")
        .with_status(101)
        .with_stderr_contains(TEST)
        .with_stderr_contains(APP)
        .run();
    changed
        .process(changed.bin("app"))
        .with_stdout_data("17\n")
        .run();
}

/// The location of a worktree must not reach another one.
#[cargo_test]
fn locations_in_a_program() {
    for (index, variable) in ["CARGO_BIN_EXE_app", "CARGO_MANIFEST_DIR"]
        .iter()
        .enumerate()
    {
        let source = format!(
            r#"
            #[test]
            fn location() {{
                assert_eq!(env!("{variable}"), std::env::var("{variable}").unwrap());
            }}
            "#
        );
        for root in ["first", "second"] {
            cargo(
                &package(&format!("{root}-{index}"), &source),
                "test --test check",
            )
            .with_stderr_contains(TEST)
            .run();
        }
    }
}

#[cargo_test]
fn without_a_link_identity() {
    for root in ["first", "second"] {
        cargo(&package(root, PORTABLE), "test")
            .env_remove("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID")
            .with_stderr_contains(TEST)
            .with_stderr_contains(APP)
            .with_stderr_contains("[..]build cache bypass[..]reason=ExecutableLinkInputs[..]")
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn observing_links_requires_an_immutable_driver() {
    for (root, key, value) in [
        (
            "configured",
            "CARGO_STORAGE_BUILD_CACHE_OBSERVE_LINKS",
            "true",
        ),
        ("launcher", "__CARGO_CASITA_OBSERVE_LINKS", "1"),
    ] {
        cargo(&package(root, PORTABLE), "build")
            .arg("--config")
            .arg("storage.immutable-roots=[]")
            .env_remove("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID")
            .env(key, value)
            .with_stderr_contains("[..]build cache request rejected[..]reason=UnverifiedLinker[..]")
            .with_stderr_contains(APP)
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn explicit_link_identity_takes_precedence_over_observation() {
    let build = |root| {
        let mut cmd = cargo(&package(root, PORTABLE), "build");
        cmd.arg("--config")
            .arg("storage.immutable-roots=[]")
            .env("CARGO_STORAGE_BUILD_CACHE_OBSERVE_LINKS", "true");
        cmd
    };
    build("first").with_stderr_contains(APP).run();
    build("second").with_stderr_does_not_contain(APP).run();
}

#[cargo_test]
fn observation_default_respects_user_configuration() {
    let p = package("consumer", PORTABLE);
    let home = cargo_test_support::paths::cargo_home();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[storage]\nbuild-cache-observe-links = false\n",
    )
    .unwrap();
    cargo(&p, "build")
        .env_remove("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID")
        .env("__CARGO_CASITA_OBSERVE_LINKS", "1")
        .with_stderr_contains("[..]build cache bypass[..]reason=ExecutableLinkInputs[..]")
        .run();
}

/// Add a build script that compiles a C function returning `value`.
fn native(root: &str, value: u32, directive: &str) -> Project {
    let p = package(root, "#[test] fn empty() {}");
    p.change_file(
        "native.c",
        &format!("int native(void) {{ return {value}; }}"),
    );
    p.change_file(
        "build.rs",
        &format!(
            r#"
            use std::process::Command;
            fn main() {{
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                let object = out.join("native.o");
                let run = |cmd: &mut Command| assert!(cmd.status().unwrap().success());
                run(Command::new("cc").args(["-c", "native.c", "-o"]).arg(&object));
                run(Command::new("ar").arg("crsD").arg(out.join("libnative.a")).arg(&object));
                println!("cargo::rerun-if-changed=native.c");
                println!("cargo::rustc-link-search=native={{}}", out.display());
                println!("cargo::rustc-link-lib=static=native");
                {directive}
            }}
            "#
        ),
    );
    p.change_file(
        "src/lib.rs",
        r#"
        extern "C" { fn native() -> i32; }
        pub fn value() -> i32 { unsafe { native() } }
        "#,
    );
    p
}

fn assert_native(p: &Project, value: u32) {
    p.process(p.bin("app"))
        .with_stdout_data(&format!("{value}\n"))
        .run();
}

#[cargo_test]
fn native_library() {
    let first = native("first", 1, "");
    cargo(&first, "build").with_stderr_contains(APP).run();
    assert_native(&first, 1);
    let second = native("second", 1, "");
    cargo(&second, "build")
        .with_stderr_does_not_contain(APP)
        .run();
    assert_native(&second, 1);
    let changed = native("changed", 2, "");
    cargo(&changed, "build").with_stderr_contains(APP).run();
    assert_native(&changed, 2);
}

/// An argument can name a file that nothing else reports.
#[cargo_test]
fn link_argument() {
    let directive = r#"println!("cargo::rustc-link-arg-bins=-Wl,--build-id=none");"#;
    for root in ["first", "second"] {
        cargo(&native(root, 1, directive), "build")
            .with_stderr_contains(APP)
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn restores_unpacked_debug_companions() {
    let run = |p: &Project| {
        let mut cmd = cargo(p, "test --lib");
        cmd.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
            .env("CARGO_INCREMENTAL", "1");
        cmd
    };
    let files = |p: &Project| {
        walkdir::WalkDir::new(p.root().join("target/debug/build"))
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "dwo"))
            .map(|entry| {
                let name = entry.file_name().to_owned();
                (name, std::fs::read(entry.path()).unwrap())
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let first = package("first", PORTABLE);
    run(&first).with_stderr_contains(UNIT_TEST).run();
    let debug = files(&first);
    assert!(!debug.is_empty());
    let second = package("second", PORTABLE);
    run(&second)
        .with_stderr_does_not_contain(UNIT_TEST)
        .with_stdout_contains("test unit ... ok")
        .run();
    assert_eq!(debug, files(&second));
    second.change_file("src/lib.rs", "#[test] fn edited() {}");
    run(&second)
        .with_stderr_contains(UNIT_TEST)
        .with_stdout_contains("test edited ... ok")
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn incremental_companion_failure_recovers_without_withdrawing_the_replacement() {
    use cargo_test_support::paths;

    let run = |p: &Project| {
        let mut cmd = cargo(p, "test --lib");
        cmd.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_LOG", "cargo::build_cache_report=trace");
        cmd
    };
    let first = package("first", PORTABLE);
    run(&first).with_stderr_contains(UNIT_TEST).run();
    let file = first
        .glob("target/debug/build/member/*/out/*.dwo")
        .next()
        .unwrap()
        .unwrap();
    let digest = blake3::hash(&std::fs::read(file).unwrap()).to_hex();
    let store = paths::cargo_home().join("storage/v2");
    let object = store.join("objects").join(&digest[..2]).join(&digest[2..]);
    let hidden = paths::root().join("temporarily-missing");

    // An unexpected link is a read error, not proof of corrupted bytes.
    std::fs::rename(&object, &hidden).unwrap();
    std::os::unix::fs::symlink(&hidden, &object).unwrap();
    run(&package("transient", PORTABLE))
        .with_stderr_contains(UNIT_TEST)
        .with_stderr_contains("[..]stage-error[..]")
        .with_stderr_contains("[..]candidate-retained[..]")
        .run();
    std::fs::remove_file(&object).unwrap();
    std::fs::rename(&hidden, &object).unwrap();
    run(&package("original", PORTABLE))
        .with_stderr_does_not_contain(UNIT_TEST)
        .run();

    // An absent object makes the existing candidate unusable. Its
    // replacement must survive the ordinary withdrawal checks.
    std::fs::remove_file(&object).unwrap();
    run(&package("miss", PORTABLE))
        .with_stderr_contains(UNIT_TEST)
        .with_stderr_contains("[..]stage-error[..]")
        .run();
    run(&package("restored", PORTABLE))
        .with_stderr_does_not_contain(UNIT_TEST)
        .run();

    // The worker may compile through a lease failure, but must never
    // publish a second independent generation without the writer lock.
    let leases = store.join(".locks/leases");
    std::fs::rename(&leases, &hidden).unwrap();
    std::fs::write(&leases, "unavailable").unwrap();
    let changed = |name| {
        let p = package(name, PORTABLE);
        p.change_file("src/lib.rs", "#[test] fn changed() {}");
        p
    };
    run(&changed("no-lease"))
        .with_stderr_contains(UNIT_TEST)
        .with_stderr_contains("[..]writer-unavailable[..]")
        .run();
    std::fs::remove_file(&leases).unwrap();
    std::fs::rename(&hidden, &leases).unwrap();
    run(&changed("still-cold"))
        .with_stderr_contains(UNIT_TEST)
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn incremental_companion_repairs_damaged_cache_entries() {
    for damage in ["corrupt-object", "missing-manifest", "corrupt-manifest"] {
        let home = cargo_test_support::paths::root().join(damage);
        let run = |name| {
            let p = package(&format!("{damage}-{name}"), PORTABLE);
            let mut cmd = cargo(&p, "test --lib");
            cmd.env("CARGO_HOME", &home)
                .env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
                .env("CARGO_INCREMENTAL", "1");
            cmd
        };
        run("producer").with_stderr_contains(UNIT_TEST).run();
        let store = home.join("storage/v2");
        let path = if damage == "corrupt-object" {
            let pattern = home
                .with_file_name(format!("{damage}-producer"))
                .join("target/debug/build/member/*/out/*.dwo");
            let file = glob::glob(pattern.to_str().unwrap())
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            let hash = blake3::hash(&std::fs::read(file).unwrap()).to_hex();
            store.join("objects").join(&hash[..2]).join(&hash[2..])
        } else {
            let pattern = store.join("manifests/*/*");
            let mut manifests = glob::glob(pattern.to_str().unwrap()).unwrap();
            let manifest = manifests.next().unwrap().unwrap();
            assert!(manifests.next().is_none());
            manifest
        };
        std::fs::remove_file(&path).unwrap();
        if damage != "missing-manifest" {
            std::fs::write(path, "corrupt").unwrap();
        }
        run("repair").with_stderr_contains(UNIT_TEST).run();
        run("restored")
            .with_stderr_does_not_contain(UNIT_TEST)
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn independent_incremental_debug_producers_remain_local() {
    use cargo_test_support::paths;

    let shared = paths::root().join("shared");
    for home in ["a", "b"] {
        let run = |p: &Project| {
            let mut cmd = cargo(p, "test --lib");
            cmd.env("CARGO_HOME", paths::root().join(home))
                .env("CARGO_STORAGE_DIR", &shared)
                .env("CARGO_LOG", "cargo::shared_storage=trace")
                .env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
                .env("CARGO_INCREMENTAL", "1")
                .with_stderr_does_not_contain("[..]storage publication queued key=[..]")
                .with_stderr_does_not_contain("[..]storage lookup started key=[..]");
            cmd
        };
        run(&package(&format!("{home}-producer"), PORTABLE))
            .with_stderr_contains(UNIT_TEST)
            .run();
        run(&package(&format!("{home}-reader"), PORTABLE))
            .with_stderr_does_not_contain(UNIT_TEST)
            .with_stdout_contains("test unit ... ok")
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn unpacked_line_tables() {
    for (name, cold) in [("first", true), ("second", false)] {
        let p = package(name, PORTABLE);
        p.change_file("src/lib.rs", "");
        let mut cmd = cargo(&p, "test --lib");
        cmd.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
            .env("CARGO_PROFILE_DEV_DEBUG", "line-tables-only");
        if cold {
            cmd.with_stderr_contains(UNIT_TEST);
        } else {
            cmd.with_stderr_does_not_contain(UNIT_TEST);
        }
        cmd.run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn stripped_unpacked_bypasses_cache() {
    for strip in ["debuginfo", "symbols"] {
        cargo(&package(strip, PORTABLE), "test --lib")
            .env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
            .env("CARGO_PROFILE_DEV_STRIP", strip)
            .env("CARGO_LOG", "cargo::build_cache_report=trace")
            .with_stderr_contains(UNIT_TEST)
            .with_stderr_contains("[..]host-output-layout[..]")
            .run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn non_incremental_unpacked_binary_and_verification() {
    use super::macros;

    let run = |p: &Project| {
        let mut cmd = macros::cargo(p, "build");
        cmd.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
            .args(&["--config", "profile.dev.package.app.debug=1"]);
        cmd
    };
    let make = |name: &str| {
        let p = macros::worktree(name, "42");
        p.change_file(
            "src/main.rs",
            r#"fn main() { println!("{} .rcgu.dwo\0", consumer::value()); }"#,
        );
        p
    };
    run(&make("producer")).with_stderr_contains(APP).run();
    let second = make("second");
    run(&second)
        .args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
        )
        .run();
    let exe = std::fs::read(second.bin("app")).unwrap();
    let map = walkdir::WalkDir::new(second.root().join("target/debug/build/app"))
        .into_iter()
        .map(Result::unwrap)
        .find(|item| {
            item.file_name()
                .to_string_lossy()
                .ends_with(".trim-paths.json")
        })
        .unwrap();
    let map: serde_json::Value =
        serde_json::from_slice(&std::fs::read(map.path()).unwrap()).unwrap();
    let target = map["remaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["from"] == "/cargo/build-dir")
        .unwrap()["to"]
        .as_str()
        .unwrap();
    assert_eq!(std::path::Path::new(target), second.root().join("target"));
    let mut found = 0;
    for bytes in exe.split(|byte| *byte == 0) {
        if let Some(path) = bytes.strip_prefix(b"/cargo/build-dir/")
            && path.ends_with(b".rcgu.dwo")
        {
            let file = std::path::Path::new(target).join(std::str::from_utf8(path).unwrap());
            assert!(std::fs::read(file).unwrap().starts_with(b"\x7fELF"));
            found += 1;
        }
    }
    assert!(found > 0);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn unpacked_library_keeps_its_loose_companions() {
    for root in ["one", "two"] {
        let p = package(root, PORTABLE);
        cargo(&p, "build --bin app")
            .env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked")
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name member [..]")
            .with_stderr_contains(APP)
            .run();
        assert!(
            walkdir::WalkDir::new(p.root().join("target/debug/build/member"))
                .into_iter()
                .map(Result::unwrap)
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "dwo"))
        );
    }
}
