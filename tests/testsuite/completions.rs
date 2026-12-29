//! Tests for shell completion.

use cargo_test_support::{project, str};

use crate::prelude::*;

#[cargo_test]
fn complete_features_duplicate_in_workspace() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["crate_a", "crate_b", "crate_c"]
            "#,
        )
        .file(
            "crate_a/Cargo.toml",
            r#"
                [package]
                name = "crate_a"
                version = "0.1.0"
                edition = "2021"

                [features]
                shared_feature = []
                feature_a = []
            "#,
        )
        .file("crate_a/src/lib.rs", "")
        .file(
            "crate_b/Cargo.toml",
            r#"
                [package]
                name = "crate_b"
                version = "0.1.0"
                edition = "2021"

                [features]
                shared_feature = []
                feature_b = []
            "#,
        )
        .file("crate_b/src/lib.rs", "")
        .file(
            "crate_c/Cargo.toml",
            r#"
                [package]
                name = "crate_c"
                version = "0.1.0"
                edition = "2021"

                [features]
                shared_feature = []
            "#,
        )
        .file("crate_c/src/lib.rs", "")
        .build();

    p.cargo("-- cargo check --features")
        .arg("")
        .masquerade_as_nightly_cargo(&["completions"])
        .env("CARGO_COMPLETE", "fish")
        .with_stdout_data(str![[r#"
feature_a	from crate_a
shared_feature	from crate_a, crate_b, crate_c
feature_b	from crate_b

"#]])
        .run();
}

#[cargo_test]
fn complete_features_duplicate_in_workspace_from_member() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["crate_a", "crate_b"]
            "#,
        )
        .file(
            "crate_a/Cargo.toml",
            r#"
                [package]
                name = "crate_a"
                version = "0.1.0"
                edition = "2021"

                [features]
                shared_feature = []
                feature_a = []
            "#,
        )
        .file("crate_a/src/lib.rs", "")
        .file(
            "crate_b/Cargo.toml",
            r#"
                [package]
                name = "crate_b"
                version = "0.1.0"
                edition = "2021"

                [features]
                shared_feature = []
                feature_b = []
            "#,
        )
        .file("crate_b/src/lib.rs", "")
        .build();

    p.cargo("-- cargo check --features")
        .arg("")
        .cwd("crate_b")
        .masquerade_as_nightly_cargo(&["completions"])
        .env("CARGO_COMPLETE", "fish")
        .with_stdout_data(str![[r#"
shared_feature	from crate_a, crate_b
feature_b	from crate_b
feature_a	from crate_a

"#]])
        .run();
}

#[cargo_test]
fn complete_profiles_reuses_the_workspace_compiler() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [profile.small]
                inherits = "release"
            "#,
        )
        .file("src/lib.rs", "")
        .file(".cargo/config.toml", "[profile.doc]\nopt-level = 1\n")
        .build();

    let complete = || {
        p.cargo("-- cargo check --profile")
            .arg("")
            .masquerade_as_nightly_cargo(&["completions"])
            .env("CARGO_COMPLETE", "fish")
            .env("CARGO_CACHE_RUSTC_INFO", "0")
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .run()
    };
    let output = complete();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.matches(" -vV`").count(), 1, "{stderr}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    for candidate in [
        "dev\tunoptimized + debuginfo",
        "doc\toptimized + debuginfo",
        "small\toptimized",
    ] {
        assert!(stdout.lines().any(|line| line == candidate), "{stdout}");
    }

    // An invalid initial configuration falls back before probing the compiler.
    p.change_file(".cargo/config.toml", "[profile.dev]\nopt-level = false\n");
    let output = complete();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains(" -vV`"), "{stderr}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut names: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["bench", "dev", "release", "test"]);
}
