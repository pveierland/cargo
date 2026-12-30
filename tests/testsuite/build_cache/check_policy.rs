//! Caching a subset of a check must not alter which targets are checked.
use super::app;
use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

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

fn incremental_check(p: &Project) -> Execs {
    let mut cmd = p.cargo("check -v -Zbuild-cache");
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_INCREMENTAL", "1")
        .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
        .env("CARGO_STORAGE_DIR", paths::root().join("shared"))
        .env("CARGO_LOG", "cargo::build_cache_report=debug");
    cmd
}

const SUBMITTED: &str = r#"[..]"package":"app"[..]"publication":"submitted"[..]"#;
const PRIVATE: &str = r#"[..]"package":"app"[..]"publication":"private-edit"[..]"#;
const INSTALLED: &str = r#"[..]"outcome":"installed"[..]"package":"app"[..]"#;

#[cargo_test]
fn binary_check_edits_keep_lookups_and_local_diagnostics() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let writer = app("writer");
    let reader = app("reader");
    let original = writer.read_file("src/main.rs");
    incremental_check(&writer)
        .with_stderr_contains(SUBMITTED)
        .run();
    incremental_check(&reader)
        .with_stderr_contains(INSTALLED)
        .run();

    reader.change_file(
        "src/main.rs",
        "fn main() { let _: bool = regdep::value(); }",
    );
    incremental_check(&reader)
        .with_status(101)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
    let edited = "fn main() { let unused = regdep::value(); }";
    reader.change_file("src/main.rs", edited);
    incremental_check(&reader)
        .with_stderr_contains(APP)
        .with_stderr_contains(PRIVATE)
        .with_stderr_contains("[WARNING] unused variable: `unused`")
        .run();
    incremental_check(&reader)
        .args(&["--config", "build-cache.publish-edits=true"])
        .with_stderr_does_not_contain(APP)
        .with_stderr_contains("[..]is fresh and will not be published[..]")
        .with_stderr_does_not_contain("[..]check-min-ms[..]")
        .with_stderr_contains("[WARNING] unused variable: `unused`")
        .run();
    incremental_check(&reader)
        .args(&["--config", "build-cache.publish-edits=true"])
        .args(&["--config", "build-cache.check-scope='dependencies'"])
        .with_stderr_does_not_contain(APP)
        .with_stderr_does_not_contain("[..]is fresh and will not be published[..]")
        .run();
    incremental_check(&reader)
        .args(&["--config", "storage.build-cache-wait=15"])
        .args(&["--config", "build-cache.check-min-ms=600000"])
        .with_stderr_does_not_contain(APP)
        .with_stderr_contains(
            "[..]is fresh and will not be published[..]build-cache.check-min-ms = 0[..]",
        )
        .run();
    reader.change_file("src/main.rs", &original);
    incremental_check(&reader)
        .with_stderr_contains(INSTALLED)
        .run();

    // The edited result was never shared. A clean peer still publishes it.
    let peer = app("peer");
    peer.change_file("src/main.rs", edited);
    incremental_check(&peer)
        .with_stderr_contains(APP)
        .with_stderr_contains(SUBMITTED)
        .run();
}

#[cargo_test]
fn built_in_binary_check_edits_stay_shared() {
    let check = |p: &Project| {
        let mut cmd = incremental_check(p);
        cmd.env_remove("CARGO_STORAGE_DIR")
            .env("CARGO_STORAGE_BUILD_CACHE_OBSERVE_LINKS", "true")
            .args(&["--config", "build-cache.publish-edits=false"]);
        cmd
    };
    let app = |name, source| {
        project()
            .at(name)
            .file(
                "Cargo.toml",
                &cargo_test_support::basic_manifest("app", "0.1.0"),
            )
            .file("src/main.rs", source)
            .build()
    };
    let local = r#"[..]"package":"app"[..]"publication":"local"[..]"#;
    let writer = app("writer", "fn main() {}");
    check(&writer).with_stderr_contains(local).run();
    let edit = "fn main() { println!(\"edited\"); }";
    writer.change_file("src/main.rs", edit);
    check(&writer).with_stderr_contains(local).run();
    check(&app("reader", edit))
        .with_stderr_contains(INSTALLED)
        .with_stderr_does_not_contain(APP)
        .run();
}

#[cargo_test]
fn repeated_check_edits_compile_before_sharing() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let first = app("first");
    let second = app("second");
    let third = app("third");
    incremental_check(&first)
        .with_stderr_contains(SUBMITTED)
        .run();
    for p in [&second, &third] {
        incremental_check(p).with_stderr_contains(INSTALLED).run();
    }
    for p in [&first, &second, &third] {
        p.change_file(
            "src/main.rs",
            "fn main() { assert_eq!(regdep::value(), 42); }",
        );
    }
    incremental_check(&first)
        .with_stderr_contains(APP)
        .with_stderr_contains(PRIVATE)
        .run();
    incremental_check(&second)
        .with_stderr_contains(APP)
        .with_stderr_contains(SUBMITTED)
        .run();
    incremental_check(&third)
        .with_stderr_does_not_contain(APP)
        .with_stderr_contains(INSTALLED)
        .run();
}

#[cargo_test]
fn check_edits_respect_publication_policy_and_library_roots() {
    let p = project()
        .file(
            "Cargo.toml",
            &cargo_test_support::basic_manifest("app", "0.1.0"),
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    incremental_check(&p).with_stderr_contains(SUBMITTED).run();
    let below = r#"[..]"publication":"below-threshold"[..]"#;
    for (i, (policy, expected)) in [
        ("build-cache.publish-edits=true", SUBMITTED),
        ("storage.build-cache-wait=15", SUBMITTED),
        ("build-cache.verify='macros'", SUBMITTED),
        ("build-cache.check-min-ms=600000", below),
    ]
    .into_iter()
    .enumerate()
    {
        p.change_file("src/main.rs", &format!("fn main() {{ let _ = {i}; }}"));
        incremental_check(&p)
            .args(&["--config", policy])
            .with_stderr_contains(expected)
            .run();
    }
    for value in [1, 2] {
        p.change_file("src/lib.rs", &format!("pub const VALUE: u32 = {value};"));
        incremental_check(&p)
            .arg("--lib")
            .with_stderr_contains(SUBMITTED)
            .run();
    }
}

#[cargo_test]
fn registry_check_defers_monomorphization_errors_until_build() {
    // Keep the assertion generic so it is evaluated only when codegen
    // instantiates the function inside the registry crate.
    Package::new("regdep", "0.1.0")
        .edition("2021")
        .file(
            "src/lib.rs",
            r#"
            pub fn value() -> u32 {
                instantiate::<u8>();
                42
            }
            fn instantiate<T>() {
                const {
                    assert!(
                        std::mem::size_of::<T>() > 0 && option_env!("LATE_ERROR").is_none(),
                        "intentional monomorphization error"
                    );
                }
            }
            "#,
        )
        .publish();
    let cargo = |p: &Project, command: &str| {
        let mut cmd = p.cargo(command);
        cmd.args(&["-v", "-Zbuild-cache"])
            .masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .env_remove("LATE_ERROR");
        cmd
    };
    let fail_build = |p: &Project| {
        cargo(p, "build")
            .env("LATE_ERROR", "1")
            .with_status(101)
            .with_stderr_contains(LIBRARY)
            .with_stderr_contains("error[E0080]: [..]intentional monomorphization error")
            .with_stderr_contains("[ERROR] could not compile `regdep` (lib) [..]")
            .run();
    };

    let seed = app("seed");
    cargo(&seed, "check")
        .env("LATE_ERROR", "1")
        .with_stderr_contains(
            "[RUNNING] [..]rustc --crate-name regdep [..]--emit=dep-info,metadata [..]",
        )
        .run();
    fail_build(&seed);
    cargo(&seed, "build").run();

    // Restore a valid build, then check with the changed environment.
    // Neither the old rlib nor the new metadata can satisfy the next build.
    let peer = app("peer");
    let restored = |cmd: &mut Execs| {
        let installed = [r#""package":"regdep""#, r#""outcome":"installed""#];
        cmd.with_stderr_does_not_contain(LIBRARY)
            .with_stderr_line_without(&installed, &[])
            .run();
    };
    restored(&mut cargo(&peer, "build"));
    restored(cargo(&peer, "check").env("LATE_ERROR", "1"));
    fail_build(&peer);
    cargo(&peer, "build").run();
    peer.process(peer.bin("app")).with_stdout_data("42\n").run();
}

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
