//! Caching a subset of a check must not alter which targets are checked.
use super::app;
use crate::prelude::*;
use cargo_test_support::Execs;
use cargo_test_support::registry::Package;

fn check(dir: &str, scope: &str) -> Execs {
    let mut cmd = app(dir).cargo("check --all-targets -v -Zbuild-cache");
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_BUILD_CACHE_CHECK_SCOPE", scope)
        .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
        .env("CARGO_LOG", "cargo::build_cache_report=debug");
    cmd
}

const SCRIPT: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";
const LIBRARY: &str = "[RUNNING] [..]rustc --crate-name regdep [..]";
const APP: &str = "[RUNNING] [..]rustc --crate-name app [..]";

#[cargo_test]
fn dependencies_scope_runs_tools_and_checks_all_targets() {
    Package::new("regdep", "0.1.0")
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rustc-cfg=ready"); }"#,
        )
        .file("src/lib.rs", "#[cfg(ready)] pub fn value() -> u32 { 42 }")
        .publish();
    for dir in ["first", "fresh"] {
        let mut cmd = check(dir, "dependencies");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .with_stderr_contains(SCRIPT)
            .with_stderr_contains(APP)
            .with_stderr_contains(r#"[..]"reason":"check-scope"[..]"#);
        if dir == "first" {
            cmd.with_stderr_contains(LIBRARY);
        } else {
            cmd.with_stderr_does_not_contain(LIBRARY);
        }
        cmd.run();
    }
}

#[cargo_test]
fn threshold_keeps_lookups_and_only_suppresses_new_publications() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    check("first", "metadata")
        .env("CARGO_BUILD_CACHE_CHECK_MIN_MS", "600000")
        .with_stderr_contains(LIBRARY)
        .with_stderr_contains(r#"[..]"publication":"below-threshold"[..]"#)
        .run();
    check("retry", "metadata")
        .env("CARGO_BUILD_CACHE_CHECK_MIN_MS", "1")
        .with_stderr_contains(LIBRARY)
        .run();
    check("hit", "metadata")
        .env("CARGO_BUILD_CACHE_CHECK_MIN_MS", "600000")
        .with_stderr_does_not_contain(LIBRARY)
        .run();
    app("build")
        .cargo("build -v -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_BUILD_CACHE_CHECK_SCOPE", "metadata")
        .with_stderr_contains(LIBRARY)
        .run();
    app("build-again")
        .cargo("build -v -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_BUILD_CACHE_CHECK_SCOPE", "metadata")
        .with_stderr_does_not_contain(LIBRARY)
        .run();
}

#[cargo_test]
fn metadata_scope_includes_primary_results() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    check("first", "metadata")
        .with_stderr_contains(APP)
        .with_stderr_contains(LIBRARY)
        .run();
    check("fresh", "metadata")
        .with_stderr_does_not_contain(APP)
        .with_stderr_does_not_contain(LIBRARY)
        .run();
    check("deps", "dependencies")
        .with_stderr_contains(APP)
        .with_stderr_does_not_contain(LIBRARY)
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cargo_test]
fn preserve_generated_locations_unless_run_sharing_is_disabled() {
    Package::new("regdep", "0.1.0")
        .file(
            "build.rs",
            r#"fn main() {
                use std::path::PathBuf;
                let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("generated"), "42").unwrap();
                println!("cargo::rerun-if-changed=build.rs");
            }"#,
        )
        .file(
            "src/lib.rs",
            r#"pub fn value() -> u32 { include!(concat!(env!("OUT_DIR"), "/generated")) }"#,
        )
        .publish();
    check("first", "dependencies")
        .with_stderr_contains(LIBRARY)
        .run();
    check("fresh", "dependencies")
        .with_stderr_does_not_contain(LIBRARY)
        .run();
    check("local", "dependencies")
        .env("CARGO_BUILD_CACHE_CHECK_SCRIPT_RUNS", "false")
        .with_stderr_contains(LIBRARY)
        .with_stderr_contains(
            r#"[..]"reason":"check-script-runs"[..]"mode":"run-custom-build"[..]"#,
        )
        .run();
}
