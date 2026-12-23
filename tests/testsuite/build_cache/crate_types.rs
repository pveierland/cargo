//! Reuse of packages that produce more than a Rust library.

use crate::prelude::*;
use cargo_test_support::{Execs, Project, project};

const MIXED: &str = "[RUNNING] [..]rustc --crate-name mixed [..]";
const USER: &str = "[RUNNING] [..]rustc --crate-name user [..]";
/// Finds `mixed` through the search path.
const APP: &str = "[RUNNING] [..]rustc --crate-name app [..] --crate-type lib [..]";
const VALUE: &str = "pub fn value() -> u32 { 42 }";

/// Create a workspace in which `app` depends on `user`, which depends on
/// `mixed` with the given crate types.
fn workspace(root: &str, crate_types: &str, source: &str) -> Project {
    let package = |name: &str, rest: &str| {
        format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2021'\n{rest}")
    };
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["app", "user", "mixed"]
            resolver = "2"
            [profile.dev]
            trim-paths = "all"
            incremental = false
            "#,
        )
        .file(
            "app/Cargo.toml",
            &package("app", "[dependencies]\nuser = { path = '../user' }"),
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", user::value()); }"#,
        )
        .file("app/src/lib.rs", "pub fn value() -> u32 { user::value() }")
        .file(
            "user/Cargo.toml",
            &package("user", "[dependencies]\nmixed = { path = '../mixed' }"),
        )
        .file(
            "user/src/lib.rs",
            "pub fn value() -> u32 { mixed::value() }",
        )
        .file(
            "mixed/Cargo.toml",
            &package("mixed", &format!("[lib]\ncrate-type = [{crate_types}]")),
        )
        .file("mixed/src/lib.rs", source)
        .build()
}

fn cargo(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{command} -v -Zbuild-cache"));
    cmd.masquerade_as_nightly_cargo(&["build-cache"]);
    cmd
}

fn assert_value(p: &Project, value: u32) {
    p.process(p.bin("app"))
        .with_stdout_data(&format!("{value}\n"))
        .run();
}

/// The package itself is linked, but its dependents only read the rlib.
#[cargo_test]
fn dependent_of_a_library_with_linked_outputs() {
    for (index, types) in ["'lib', 'cdylib', 'staticlib'", "'rlib', 'staticlib'"]
        .iter()
        .enumerate()
    {
        let make = |root: &str, source: &str| workspace(&format!("{root}-{index}"), types, source);
        let build = |p: &Project| {
            let mut cmd = cargo(p, "build");
            cmd.with_stderr_contains(MIXED);
            cmd
        };
        let first = make("first", VALUE);
        build(&first)
            .with_stderr_contains(USER)
            .with_stderr_contains(APP)
            .run();
        let second = make("second", VALUE);
        build(&second)
            .with_stderr_does_not_contain(USER)
            .with_stderr_does_not_contain(APP)
            .run();
        assert_value(&second, 42);
        let changed = make("changed", &VALUE.replace("42", "17"));
        build(&changed)
            .with_stderr_contains(USER)
            .with_stderr_contains(APP)
            .run();
        assert_value(&changed, 17);
    }
}

/// rustc can select the shared library, which this doesn't compare.
#[cargo_test]
fn dependent_of_a_dynamic_library() {
    for root in ["first", "second"] {
        cargo(&workspace(root, "'rlib', 'dylib'", VALUE), "build")
            .with_stderr_contains(MIXED)
            .with_stderr_contains(USER)
            .run();
    }
}

/// A check writes the same kind of output for every crate type.
#[cargo_test]
fn check_of_any_crate_type() {
    for (index, types) in ["'lib', 'cdylib', 'staticlib'", "'dylib'", "'rlib', 'dylib'"]
        .iter()
        .enumerate()
    {
        let make = |root: &str, source: &str| workspace(&format!("{root}-{index}"), types, source);
        let check = |p: &Project| cargo(p, "check --all-targets");
        check(&make("first", VALUE))
            .with_stderr_contains(MIXED)
            .with_stderr_contains(USER)
            .run();
        check(&make("second", VALUE))
            .with_stderr_does_not_contain("[RUNNING] [..]")
            .run();
        check(&make(
            "changed",
            "pub fn value() -> u32 { 17 } pub fn other() {}",
        ))
        .with_stderr_contains(MIXED)
        .with_stderr_contains(USER)
        .run();
    }
}

#[cargo_test]
fn check_of_a_package_without_a_rust_library() {
    let make = |root: &str, source: &str| {
        project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "mixed"
                version = "0.1.0"
                edition = "2021"
                [lib]
                crate-type = ["cdylib"]
                [profile.dev]
                trim-paths = "all"
                incremental = false
                "#,
            )
            .file("src/lib.rs", source)
            .build()
    };
    for (root, source, reused) in [
        ("first", VALUE, false),
        ("second", VALUE, true),
        ("changed", "pub fn other() {}", false),
    ] {
        let mut cmd = cargo(&make(root, source), "check --all-targets");
        if reused {
            cmd.with_stderr_does_not_contain(MIXED);
        } else {
            cmd.with_stderr_contains(MIXED);
        }
        cmd.run();
    }
}

#[cargo_test]
fn check_of_a_macro_package() {
    const SOURCE: &str = r#"
        #[proc_macro]
        pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
            "42".parse().unwrap()
        }
    "#;
    let make = |root: &str, source: &str| {
        project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "mixed"
                version = "0.1.0"
                edition = "2021"
                [lib]
                proc-macro = true
                [profile.dev]
                trim-paths = "all"
                incremental = false
                "#,
            )
            .file("src/lib.rs", source)
            .build()
    };
    cargo(&make("first", SOURCE), "check --all-targets")
        .with_stderr_contains(MIXED)
        .run();
    cargo(&make("second", SOURCE), "check --all-targets")
        .with_stderr_does_not_contain(MIXED)
        .run();
    cargo(
        &make("changed", &SOURCE.replace("42", "17")),
        "check --all-targets",
    )
    .with_stderr_contains(MIXED)
    .run();
}
