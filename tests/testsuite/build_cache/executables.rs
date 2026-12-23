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
