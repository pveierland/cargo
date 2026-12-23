//! Compiler messages of results that come from another worktree.

use crate::prelude::*;
use cargo_test_support::{Execs, Project, project};

const MEMBER: &str = "[RUNNING] [..]rustc --crate-name member [..]";
const SUMMARY: &str = "[WARNING] `member` (lib) generated 1 warning[..]";

/// Create a workspace whose member contains `source`.
fn workspace(root: &str, source: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["app", "member"]
            resolver = "2"
            [profile.dev]
            trim-paths = "all"
            incremental = false
            "#,
        )
        .file(
            "app/Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            member = { path = "../member" }
            "#,
        )
        .file("app/src/main.rs", "fn main() { member::value(); }")
        .file(
            "member/Cargo.toml",
            r#"
            [package]
            name = "member"
            version = "0.1.0"
            edition = "2021"
            "#,
        )
        .file("member/src/lib.rs", source)
        .build()
}

fn cargo(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{command} -v -Zbuild-cache"));
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
    cmd
}

const UNUSED: &str = "fn unused_marker() {} pub fn value() {}";

#[cargo_test]
fn warnings_of_a_reused_result() {
    for command in ["build", "check"] {
        let show = |cmd: &mut Execs| {
            cmd.with_stderr_contains("[WARNING] function `unused_marker` is never used")
                .with_stderr_contains("[..]--> member/src/lib.rs:1:4")
                .with_stderr_contains(SUMMARY)
                .run();
        };
        let first = workspace(&format!("{command}-first"), UNUSED);
        show(cargo(&first, command).with_stderr_contains(MEMBER));
        let second = workspace(&format!("{command}-second"), UNUSED);
        show(cargo(&second, command).with_stderr_does_not_contain(MEMBER));
        // The unit keeps its messages while it is fresh.
        show(cargo(&second, command).with_stderr_does_not_contain("[RUNNING] [..]"));
    }
}

#[cargo_test]
fn json_messages_of_a_reused_result() {
    let messages = |root: &str, format: &str| {
        let p = workspace(root, UNUSED);
        let output = cargo(&p, "check")
            .arg(format!("--message-format={format}"))
            .run();
        let compiled = String::from_utf8(output.stderr)
            .unwrap()
            .contains("rustc --crate-name member ");
        let warning = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find(|line| line.contains("unused_marker"))
            .unwrap()
            .replace(p.root().to_str().unwrap(), "[WORKSPACE]");
        (compiled, warning)
    };
    let (compiled, first) = messages("first", "json");
    assert!(compiled);
    let (compiled, second) = messages("second", "json");
    assert!(!compiled);
    assert_eq!(first, second);
}

/// The terminal does not select another result.
#[cargo_test]
fn terminal_width() {
    for (root, width) in [("first", "80"), ("second", "120")] {
        let p = workspace(root, UNUSED);
        let mut cmd = cargo(&p, "check");
        cmd.env("CARGO_TERM_PROGRESS_WHEN", "always")
            .env("CARGO_TERM_PROGRESS_WIDTH", width)
            .with_stderr_contains(SUMMARY);
        if root == "second" {
            cmd.with_stderr_does_not_contain(MEMBER);
        }
        cmd.run();
    }
}

#[cargo_test]
fn lint_levels() {
    let configure = |root: &str, level: &str| {
        let p = workspace(root, UNUSED);
        let manifest = p.read_file("member/Cargo.toml");
        p.change_file(
            "member/Cargo.toml",
            &format!("{manifest}\n[lints.rust]\ndead_code = \"{level}\"\n"),
        );
        p
    };
    cargo(&configure("warn", "warn"), "check")
        .with_stderr_contains(SUMMARY)
        .run();
    cargo(&configure("allow", "allow"), "check")
        .with_stderr_contains(MEMBER)
        .with_stderr_does_not_contain(SUMMARY)
        .run();
    cargo(&configure("deny", "deny"), "check")
        .with_status(101)
        .with_stderr_contains("[ERROR] function `unused_marker` is never used")
        .run();
}

/// `build.warnings` applies to the messages of a reused result.
#[cargo_test]
fn denied_warnings() {
    cargo(&workspace("first", UNUSED), "check")
        .with_stderr_contains(MEMBER)
        .run();
    cargo(&workspace("second", UNUSED), "check")
        .env("CARGO_BUILD_WARNINGS", "deny")
        .with_status(101)
        .with_stderr_does_not_contain(MEMBER)
        .with_stderr_contains("[ERROR] `member` (lib) generated 1 warning")
        .run();
}

#[cargo_test]
fn warning_in_a_generated_file() {
    let run = |root: &str| {
        let p = workspace(
            root,
            r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));"#,
        );
        p.change_file(
            "member/build.rs",
            r#"
            fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                let source = "fn unused_marker() {} pub fn value() {}";
                std::fs::write(out.join("generated.rs"), source).unwrap();
            }
            "#,
        );
        let mut cmd = cargo(&p, "check");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_GENERATED", "member")
            .with_stderr_contains("[..]--> [..]/out/generated.rs:1:4")
            .with_stderr_contains(SUMMARY);
        cmd
    };
    run("first").with_stderr_contains(MEMBER).run();
    run("second").with_stderr_does_not_contain(MEMBER).run();
}
