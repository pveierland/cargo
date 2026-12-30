//! Environment variables inherited by compilers and build scripts.

use std::path::{Path, PathBuf};

use super::macros::{CONSUMER, assert_value, cargo as cached, worktree as macro_worktree};
use crate::prelude::*;
use cargo_test_support::{Execs, Project, paths, project};

const PROBE: &str = "[RUNNING] [..]rustc --crate-name probe [..]";
const APP: &str = "[RUNNING] [..]rustc --crate-name app [..]";
const MEMBER: &str = "[RUNNING] [..]rustc --crate-name member [..]";
const RUN: &str = "[RUNNING] `[ROOT]/[..]/build_script_build`";
const TRACK: &str = "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_TRACK";

/// Read a variable with a name that no file contains.
const COMPUTED: &str = r#"
    let name = ["PROBE", "LIMIT"].join("_");
    std::env::var(name).map_or(0, |value| value.parse().unwrap())
"#;

fn inherited_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap()
}

fn with_front(directory: &Path) -> std::ffi::OsString {
    let path = inherited_path();
    let entries = [directory.to_owned()].into_iter();
    std::env::join_paths(entries.chain(std::env::split_paths(&path))).unwrap()
}

/// Run a command whose compilers and scripts only see the variables in `pass`.
fn closed(p: &Project, command: &str, pass: &str) -> Execs {
    let mut cmd = cached(p, command);
    cmd.env(
        "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
        inherited_path(),
    )
    .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PASS", pass);
    cmd
}

const PROGRAM_ONLY: &str = "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PROGRAM_ONLY";
const TEST_ONLY: &str = "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_TEST_ONLY";

#[cargo_test]
fn scoped_config_keeps_inherited_macro_inputs() {
    for (tree, inherited, expected, reuse) in [
        ("first", None, 0, false),
        ("second", None, 0, true),
        ("caller", Some("31"), 31, false),
        ("same", Some("31"), 31, true),
        ("different", Some("43"), 43, false),
    ] {
        let p = macro_worktree(tree, COMPUTED);
        p.change_file(
            ".cargo/config.toml",
            "[env]\nPROBE_LIMIT = { value = '', relative = true, force = true }\n",
        );
        p.change_file(
            "src/main.rs",
            r#"fn main() {
                let dir = std::env::var_os("PROBE_LIMIT").unwrap();
                assert_eq!(std::path::Path::new(&dir), std::env::current_dir().unwrap());
                println!("{}", consumer::value());
            }"#,
        );
        let mut cmd = cached(&p, "run");
        cmd.env(PROGRAM_ONLY, "PROBE_LIMIT");
        if let Some(value) = inherited {
            cmd.env("PROBE_LIMIT", value);
        } else {
            cmd.env_remove("PROBE_LIMIT");
        }
        if reuse {
            cmd.with_stderr_does_not_contain(CONSUMER);
        } else {
            cmd.with_stderr_contains(CONSUMER);
        }
        cmd.with_stdout_data(&format!("{expected}\n")).run();
    }
}

#[cargo_test]
fn scoped_config_selects_test_compilers_and_programs() {
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname = 'foo'\nversion = '0.1.0'\nedition = '2021'\n",
        )
        .file(
            ".cargo/config.toml",
            r#"
            [env]
            EXAMPLE_RUNTIME = { value = "", relative = true }
            EXAMPLE_TEST = { value = ".", relative = true }
            EXAMPLE_ALL = "always"
            "#,
        )
        .file(
            "build.rs",
            r#"
            fn main() {
                assert_eq!(env!("EXAMPLE_ALL"), "always");
                assert!(option_env!("EXAMPLE_RUNTIME").is_none());
                assert!(option_env!("EXAMPLE_TEST").is_none());
                assert!(std::env::var_os("EXAMPLE_RUNTIME").is_none());
                assert!(std::env::var_os("EXAMPLE_TEST").is_none());
            }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
            /// ```
            /// assert_eq!(std::path::Path::new(env!("EXAMPLE_TEST")), std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
            /// assert_eq!(std::env::var("EXAMPLE_RUNTIME").unwrap(), env!("EXAMPLE_RUNTIME"));
            /// ```
            pub fn normal() -> Option<&'static str> { option_env!("EXAMPLE_TEST") }

            #[test]
            fn test_config() {
                assert_eq!(std::path::Path::new(normal().unwrap()), std::env::current_dir().unwrap());
                assert!(option_env!("EXAMPLE_RUNTIME").is_none());
                assert!(std::env::var_os("EXAMPLE_TEST").is_none());
                let root = std::env::var_os("EXAMPLE_RUNTIME").unwrap();
                assert_eq!(std::path::Path::new(&root), std::env::current_dir().unwrap());
            }
            "#,
        )
        .file(
            "tests/integration.rs",
            r#"
            #[test]
            fn normal_dependency() {
                assert!(foo::normal().is_none());
                assert_eq!(std::path::Path::new(env!("EXAMPLE_TEST")), std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
            }
        "#,
        )
        .build();
    let test = || {
        let mut cmd = cached(&p, "test");
        cmd.env(PROGRAM_ONLY, "EXAMPLE_RUNTIME")
            .env(TEST_ONLY, "EXAMPLE_TEST");
        cmd
    };
    test().run();
    test()
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
}

#[cargo_test]
fn scoped_config_preserves_non_forced_and_unconfigured_values() {
    let p = project()
        .file(
            ".cargo/config.toml",
            "[env]\nMY_ROOT = {value='',relative=true}",
        )
        .file(
            "src/main.rs",
            r#"
            fn main() {
                assert_eq!(env!("MY_ROOT"), "caller");
                assert_eq!(env!("OTHER_ROOT"), "other");
                assert_eq!(std::env::var("MY_ROOT").unwrap(), "caller");
                assert_eq!(std::env::var("OTHER_ROOT").unwrap(), "other");
            }
        "#,
        )
        .build();
    cached(&p, "run")
        .env(PROGRAM_ONLY, "MY_ROOT OTHER_ROOT")
        .env("MY_ROOT", "caller")
        .env("OTHER_ROOT", "other")
        .run();
}

#[cargo_test]
fn scoped_config_rejects_non_root_settings() {
    let p = project().file("src/lib.rs", "").build();
    for value in [
        "'literal'",
        "{value='', relative=false}",
        "{value='subdir', relative=true}",
        "{value='subdir/..', relative=true}",
        "{value='/absolute', relative=true}",
    ] {
        p.change_file(".cargo/config.toml", &format!("[env]\nMY_ROOT = {value}"));
        cached(&p, "check")
            .env(PROGRAM_ONLY, "MY_ROOT")
            .with_status(101)
            .with_stderr_contains("[ERROR] scoping `MY_ROOT` requires a relative `[env]` setting for the configuration root")
            .run();
    }
}

#[cargo_test]
fn scoped_config_cannot_change_tool_selection() {
    let p = project().file("src/lib.rs", "").build();
    for name in [
        "PATH",
        "LD_PRELOAD",
        "RUSTC_BOOTSTRAP",
        "CLIPPY_CONF_DIR",
        "CARGO_TARGET_DIR",
        "OUT_DIR",
        "PWD",
    ] {
        p.change_file(
            ".cargo/config.toml",
            &format!("[env]\n{name} = {{ value = '', relative = true, force = true }}"),
        );
        cached(&p, "check")
            .env(TEST_ONLY, name)
            .with_status(101)
            .with_stderr_contains(&format!(
                "[ERROR] cannot scope tool or build environment variable `{name}`"
            ))
            .run();
    }
}

#[cargo_test]
fn scoped_config_separates_test_linker_leases() {
    // Fail before publication so each attempt has to acquire a lease,
    // without any env-dep or macro evidence from a previous candidate.
    if cargo::util::flock::is_on_nfs_mount(&paths::root()) {
        return;
    }
    let leases = paths::cargo_home().join("storage/v2/.locks/leases/*/*.lock");
    for (tree, value, count) in [("first", "a", 1), ("same", "a", 1), ("different", "b", 2)] {
        let p = project()
            .at(tree)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"
                [profile.dev]
                debug = false
                incremental = false
                trim-paths = "all"
                "#,
            )
            .file("src/lib.rs", r#"compile_error!("unpublished");"#)
            .build();
        let config = paths::root().join(value).join(".cargo/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[env]\nEXAMPLE_PATH = {value='',relative=true}").unwrap();
        cached(&p, "test --lib --no-run")
            .env(TEST_ONLY, "EXAMPLE_PATH")
            .arg("--config")
            .arg(config)
            .with_status(101)
            .with_stderr_contains("[ERROR] unpublished")
            .run();
        assert_eq!(p.glob(&leases).count(), count);
    }
}

#[cargo_test]
fn scoped_config_invalidates_documentation_without_dep_info() {
    let p = project()
        .file(
            ".cargo/config.toml",
            "[env]\nEXAMPLE_TITLE = {value='',relative=true}\n",
        )
        .file(
            "src/lib.rs",
            r#"#[doc = env!("EXAMPLE_TITLE")] pub struct Example;"#,
        )
        .build();
    cached(&p, "doc --no-deps").run();
    cached(&p, "doc --no-deps")
        .env(PROGRAM_ONLY, "EXAMPLE_TITLE")
        .env_remove("EXAMPLE_TITLE")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] environment variable `EXAMPLE_TITLE` not defined at compile time",
        )
        .run();
}

#[cargo_test]
fn scoped_config_changes_invalidate_local_macro_consumers() {
    let p = macro_worktree(
        "project",
        r#"u32::from(std::env::var_os(["PROBE","LIMIT"].join("_")).is_some())"#,
    );
    p.change_file(
        ".cargo/config.toml",
        "[env]\nPROBE_LIMIT = {value='',relative=true}\n",
    );
    for scoped in [false, true, false] {
        let mut cmd = cached(&p, "build");
        if scoped {
            cmd.env(TEST_ONLY, "PROBE_LIMIT");
        }
        cmd.run();
        assert_value(&p, if scoped { 0 } else { 1 });
    }
}

#[cargo_test]
fn scoped_config_rejects_conflicts_and_untrusted_settings() {
    let p = macro_worktree("project", "42");
    cached(&p, "build")
        .env(PROGRAM_ONLY, "PROBE_LIMIT")
        .env(TEST_ONLY, "PROBE_LIMIT")
        .with_status(101)
        .with_stderr_contains("[ERROR] `PROBE_LIMIT` cannot be both program-only and test-only in storage.build-cache-environment")
        .run();
    closed(&p, "build", "")
        .env(TEST_ONLY, "PROBE_LIMIT")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.build-cache-environment.program-only and test-only cannot be combined with `path`")
        .run();
    for key in ["program-only", "test-only"] {
        p.change_file(
            ".cargo/config.toml",
            &format!("[storage.build-cache-environment]\n{key} = ['PROBE_LIMIT']"),
        );
        cached(&p, "build")
            .with_status(101)
            .with_stderr_contains(&format!(
                "[ERROR] storage.build-cache-environment.{key} must be configured by the user"
            ))
            .run();
    }
}

#[cargo_test]
fn track_computed_macro_input() {
    exercise_tracking(macro_worktree, CONSUMER, assert_value);
}

#[cargo_test]
fn macro_observes_configured_output_spelling() {
    if !crate::virtual_paths::supported() {
        return;
    }
    // Unlike env! this reads the bytes without a rustc env-dep record.
    for (tree, configured, expected, reuse) in [
        ("mapped", None, 12, false),
        ("mapped-peer", None, 12, true),
        ("dot", Some("/cargo/build/."), 14, false),
        ("dot-peer", Some("/cargo/build/."), 14, true),
        ("slash", Some("/cargo/build/"), 13, false),
        // The original mapping and this override have identical bytes.
        ("exact", Some("/cargo/build"), 12, true),
    ] {
        let p = macro_worktree(
            tree,
            r#"std::env::var("CARGO_TARGET_DIR").unwrap().len() as u32"#,
        );
        let mut cmd = crate::virtual_paths::virtual_cargo(&p, "build -v -Zbuild-cache");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("CARGO_TARGET_DIR", p.build_dir())
            .args(&["--config", "virtual-paths.output-env=true"]);
        if let Some(value) = configured {
            let config = paths::root().join("override.toml");
            std::fs::write(
                &config,
                format!("[env]\nCARGO_TARGET_DIR={{value='{value}',force=true}}\n"),
            )
            .unwrap();
            cmd.arg("--config").arg(config);
        }
        if reuse {
            cmd.with_stderr_does_not_contain(CONSUMER);
        } else {
            cmd.with_stderr_contains(CONSUMER);
        }
        cmd.run();
        assert_value(&p, expected);
    }
}

#[cargo_test]
fn virtual_macro_freshness_tracks_output_spellings_and_guard() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let p = macro_worktree(
        "same",
        r#"
        let target = std::env::var("CARGO_TARGET_DIR").unwrap();
        let active = std::env::var_os("__CARGO_VIRTUAL_ACTIVE_OUTPUTS").unwrap();
        let nested = std::env::split_paths(&active).any(|p| p == std::path::Path::new("/beta"));
        target.len() as u32 + if nested { 100 } else { 0 }
    "#,
    );
    // Keep the sources and the target in place. A local freshness check
    // must notice the change before any shared lookup can run.
    let config = paths::root().join("caller.toml");
    let build = |ancestor: &str| {
        let mut cmd = crate::virtual_paths::virtual_cargo(&p, "build -v");
        cmd.env("CARGO_TARGET_DIR", p.build_dir())
            .env("__CARGO_VIRTUAL_ACTIVE_OUTPUTS", ancestor)
            .args(&["--config", "virtual-paths.output-env=true", "--config"])
            .arg(&config);
        cmd
    };
    for (value, ancestor, expected) in [
        ("/cargo/build", "/alfa", 12),
        ("/cargo/build/.", "/alfa", 14),
        ("/cargo/build/", "/alfa", 13),
        ("/cargo/build/", "/beta", 113),
    ] {
        std::fs::write(
            &config,
            format!("[env]\nCARGO_TARGET_DIR={{value='{value}',force=true}}\n"),
        )
        .unwrap();
        build(ancestor).with_stderr_contains(CONSUMER).run();
        assert_value(&p, expected);
        build(ancestor).with_stderr_does_not_contain(CONSUMER).run();
    }
}

#[cargo_test]
fn macro_observes_effective_configured_value() {
    for (tree, caller, expected, reuse) in [
        ("base", None, 42, false),
        ("override", Some("17"), 17, false),
        ("different", Some("23"), 23, false),
        ("same", Some("23"), 23, true),
        ("back", None, 42, true),
    ] {
        let p = macro_worktree(tree, COMPUTED);
        let mut cmd = cached(&p, "build");
        cmd.args(&["--config", "env.PROBE_LIMIT='42'"]);
        if let Some(value) = caller {
            cmd.env("PROBE_LIMIT", value);
        } else {
            cmd.env_remove("PROBE_LIMIT");
        }
        if reuse {
            cmd.with_stderr_does_not_contain(CONSUMER);
        } else {
            cmd.with_stderr_contains(CONSUMER);
        }
        cmd.run();
        assert_value(&p, expected);
    }
}

#[cargo_test]
fn macro_verification_preserves_configured_input_paths() {
    let p = macro_worktree(
        "project",
        r#"
        let name = ["PROBE", "DIR"].join("_");
        std::env::var_os(name).unwrap().len() as u32
    "#,
    );
    p.change_file(
        ".cargo/config.toml",
        "[env]\nPROBE_DIR = { value = 'consumer', relative = true }",
    );
    let build = || {
        let mut cmd = cached(&p, "build");
        cmd.env_remove("PROBE_DIR");
        cmd
    };
    build().run();
    build()
        .args(&[
            "--target-dir",
            "verify",
            "--config",
            "build-cache.verify='macros'",
        ])
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 0 different, 1 not comparable",
        )
        .run();
}

#[cargo_test]
fn track_computed_script_input() {
    exercise_tracking(
        |root, body| script_worktree(root, &format!("let value: u32 = {{{body}}};")),
        RUN,
        assert_member,
    );
}

fn exercise_tracking(worktree: fn(&str, &str) -> Project, action: &str, output: fn(&Project, u32)) {
    let body = format!(
        r#"
        assert_eq!(std::env::var("PROBE_EXTRA").unwrap(), "visible");
        {COMPUTED}
        "#
    );
    let build = |p: &Project| {
        let mut cmd = cached(p, "build");
        cmd.env("PROBE_EXTRA", "visible");
        cmd
    };

    // Neither a shared hit nor a local fingerprint from before tracking is sufficient.
    let first = worktree("first", &body);
    build(&first).env("PROBE_LIMIT", "42").run();
    output(&first, 42);
    let absent = worktree("absent", &body);
    build(&absent)
        .env(TRACK, "PROBE_LIMIT")
        .env_remove("PROBE_LIMIT")
        .with_stderr_contains(action)
        .run();
    output(&absent, 0);

    std::fs::write(
        paths::cargo_home().join("config.toml"),
        "[storage.build-cache-environment]\ntrack = ['PROBE_LIMIT']\n",
    )
    .unwrap();
    for value in [17, 23] {
        build(&first)
            .env("PROBE_LIMIT", value.to_string())
            .with_stderr_contains(action)
            .run();
        output(&first, value);
    }
    let same = worktree("same", &body);
    for p in [&first, &same] {
        build(p)
            .env("PROBE_LIMIT", "23")
            .with_stderr_does_not_contain(action)
            .run();
        output(p, 23);
    }
    let changed = worktree("changed", &body);
    build(&changed)
        .env("PROBE_LIMIT", "31")
        .with_stderr_contains(action)
        .run();
    output(&changed, 31);
    build(&changed).env_remove("PROBE_LIMIT").run();
    output(&changed, 0);
}

#[cargo_test]
fn track_incremental_macro_input() {
    let p = macro_worktree("project", COMPUTED);
    // Use the ordinary dev profile, including rustc's live incremental directory.
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        manifest.split_once("[profile.dev]").unwrap().0,
    );
    for value in [17, 23, 17] {
        let mut cmd = cached(&p, "build");
        cmd.env_remove("CARGO_INCREMENTAL")
            .env(TRACK, "PROBE_LIMIT")
            .env("PROBE_LIMIT", value.to_string());
        if value == 23 {
            cmd.with_stderr_contains(
                "[RUNNING] [..]rustc --crate-name consumer [..] -C incremental=[..]",
            );
        }
        cmd.run();
        assert_value(&p, value);
    }
}

#[cargo_test]
fn track_inherited_macro_input_during_verification() {
    let first = macro_worktree("first", COMPUTED);
    cached(&first, "build")
        .env(TRACK, "PROBE_UNUSED PROBE_LIMIT PROBE_LIMIT")
        .env("PROBE_LIMIT", "17")
        .run();
    assert_value(&first, 17);

    // Order and duplicates don't affect reuse. The verifier must also see
    // the inherited variable, even though the macro contains no such name.
    let other = macro_worktree("other", COMPUTED);
    cached(&other, "build")
        .env(TRACK, "PROBE_LIMIT PROBE_UNUSED")
        .env("PROBE_LIMIT", "17")
        .args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
        )
        .run();
    assert_value(&other, 17);
}

#[cargo_test]
fn track_live_workspace_path_cannot_be_verified_at_another_path() {
    let p = macro_worktree(
        "project",
        r#"
        let length = |suffix| {
            let name = ["PROBE", suffix].join("_");
            std::env::var_os(name).unwrap().len() as u32
        };
        length("CONFIG") + length("INHERITED") + length("SCRIPT")
        "#,
    );
    p.change_file(
        ".cargo/config.toml",
        "[env]\nPROBE_CONFIG = { value = 'consumer', relative = true, force = true }",
    );
    p.change_file(
        "consumer/build.rs",
        r#"fn main() {
            let path = std::env::var("PROBE_INHERITED").unwrap();
            println!("cargo::rustc-env=PROBE_SCRIPT={path}");
        }"#,
    );
    let build = || {
        let mut cmd = cached(&p, "build");
        cmd.env(TRACK, "PROBE_CONFIG PROBE_INHERITED PROBE_SCRIPT")
            .env("PROBE_INHERITED", p.root());
        cmd
    };
    build().run();
    build()
        .args(&[
            "--target-dir",
            "verify",
            "--config",
            "build-cache.verify='macros'",
        ])
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 0 different, 1 not comparable",
        )
        .run();
}

#[cargo_test]
fn track_script_temporary_directory_keeps_its_value() {
    let body = r#"
        let value = match std::env::var_os("TMP") {
            None => 0,
            Some(path) if std::path::Path::new(&path).ends_with("private-input") => 1,
            Some(_) => 2,
        };
    "#;
    let directory = paths::root().join("private-input");
    std::fs::create_dir(&directory).unwrap();
    for name in ["first", "other"] {
        let p = script_worktree(name, body);
        cached(&p, "build")
            .env(TRACK, "TMP")
            .env("TMP", &directory)
            .with_stderr_contains(RUN)
            .run();
        assert_member(&p, 1);
        cached(&p, "build")
            .env(TRACK, "TMP")
            .env_remove("TMP")
            .with_stderr_contains(RUN)
            .run();
        assert_member(&p, 0);
    }
}

#[cargo_test]
fn track_private_verification_directory() {
    let temporary = paths::root().join("temporary");
    std::fs::create_dir(&temporary).unwrap();
    let build = |p: &Project| {
        let mut cmd = cached(p, "build");
        cmd.env(TRACK, "TMPDIR").env("TMPDIR", &temporary);
        cmd
    };
    build(&macro_worktree("first", "42")).run();
    build(&macro_worktree("other", "42"))
        .args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 0 different, 2 not comparable",
        )
        .run();
}

#[cargo_test]
fn track_effective_script_input() {
    let p = script_worktree(
        "project",
        r#"
        let name = ["PROBE", "LIMIT"].join("_");
        let value = match std::env::var(name) {
            Err(_) => 0,
            Ok(s) if s.is_empty() => 1,
            Ok(s) => s.parse::<u32>().unwrap(),
        };
        "#,
    );
    let build = || {
        let mut cmd = cached(&p, "build");
        cmd.env(TRACK, "PROBE_LIMIT");
        cmd
    };
    build().env_remove("PROBE_LIMIT").run();
    assert_member(&p, 0);
    build()
        .env("PROBE_LIMIT", "")
        .with_stderr_contains(RUN)
        .run();
    assert_member(&p, 1);

    p.change_file(".cargo/config.toml", "[env]\nPROBE_LIMIT = '42'");
    build().env("PROBE_LIMIT", "17").run();
    assert_member(&p, 17);
    p.change_file(
        ".cargo/config.toml",
        "[env]\nPROBE_LIMIT = { value = '42', force = true }",
    );
    build()
        .env("PROBE_LIMIT", "17")
        .with_stderr_contains(RUN)
        .run();
    assert_member(&p, 42);
    build()
        .env("PROBE_LIMIT", "23")
        .with_stderr_does_not_contain(RUN)
        .run();
    assert_member(&p, 42);
}

#[cargo_test]
fn track_rejects_invalid_settings() {
    let p = macro_worktree("project", "42");
    p.change_file(
        ".cargo/config.toml",
        "[storage.build-cache-environment]\ntrack = ['PROBE_LIMIT']",
    );
    cached(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-environment.track must be configured by the user",
        )
        .run();
    p.change_file(".cargo/config.toml", "");
    for name in ["SOME*OPTION", "PROBE_*"] {
        cached(&p, "build")
            .env(TRACK, name)
            .with_status(101)
            .with_stderr_contains(&format!(
                "[ERROR] invalid name `{name}` in storage.build-cache-environment.track"
            ))
            .run();
    }
    closed(&p, "build", "")
        .env(TRACK, "PROBE_LIMIT")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-environment.track cannot be combined with `path`",
        )
        .run();
}

#[cargo_test]
fn hidden_variable_has_no_effect() {
    let first = macro_worktree("first", COMPUTED);
    closed(&first, "build", "")
        .env("PROBE_LIMIT", "42")
        .with_stderr_contains(CONSUMER)
        .run();
    assert_value(&first, 0);
    let second = macro_worktree("second", COMPUTED);
    closed(&second, "build", "")
        .env("PROBE_LIMIT", "17")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    assert_value(&second, 0);
}

/// Everything that a macro can see is compared, however it reads it.
#[cargo_test]
fn passed_variable_is_compared() {
    for (index, body) in [
        COMPUTED,
        r#"
            let mut values = std::env::vars().filter(|(name, _)| name.ends_with("_LIMIT"));
            values.next().map_or(0, |(_, value)| value.parse().unwrap())
        "#,
    ]
    .iter()
    .enumerate()
    {
        let build = |name: &str, value: u32| {
            let p = macro_worktree(&format!("{name}-{index}"), body);
            let mut cmd = closed(&p, "build", "UNUSED PROBE_*");
            cmd.env("PROBE_LIMIT", value.to_string());
            (p, cmd)
        };
        let (first, mut cmd) = build("first", 42);
        cmd.run();
        assert_value(&first, 42);
        let (same, mut cmd) = build("same", 42);
        cmd.with_stderr_does_not_contain(CONSUMER).run();
        assert_value(&same, 42);
        let (other, mut cmd) = build("other", 17);
        cmd.with_stderr_contains(CONSUMER).run();
        assert_value(&other, 17);
    }
}

#[cargo_test]
fn path_of_the_shell_does_not_matter() {
    let body = r#"std::env::var("PATH").unwrap().contains("/some-marker") as u32"#;
    closed(&macro_worktree("first", body), "build", "")
        .with_stderr_contains(PROBE)
        .with_stderr_contains(APP)
        .run();
    let second = macro_worktree("second", body);
    closed(&second, "build", "")
        .env("PATH", with_front(&paths::root().join("some-marker")))
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    assert_value(&second, 0);
}

/// The linker and the programs of a script come from the configured path.
#[cargo_test]
fn programs_come_from_the_configured_path() {
    let shadow = paths::root().join("shadow");
    for name in ["cc", "ld", "fixture-tool"] {
        program(&shadow, name, 1);
    }
    let tools = program(&paths::root().join("tools"), "fixture-tool", 11);
    let build = |root: &str, path: &Path| {
        let p = script_worktree(
            root,
            r#"
            let status = std::process::Command::new("fixture-tool").status().unwrap();
            let value = status.code().unwrap();
            "#,
        );
        let mut cmd = closed(&p, "build", "");
        cmd.env(
            "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
            with_front(path),
        )
        .env("PATH", with_front(&shadow));
        (p, cmd)
    };
    let (first, mut cmd) = build("first", &tools);
    cmd.with_stderr_contains(RUN).run();
    assert_member(&first, 11);
    let (second, mut cmd) = build("second", &tools);
    cmd.with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name member [..]")
        .run();
    assert_member(&second, 11);
    program(&tools, "fixture-tool", 22);
    let (third, mut cmd) = build("third", &tools);
    cmd.with_stderr_contains(RUN).run();
    assert_member(&third, 22);
}

/// Nothing else is visible to a script, so any way to read variables works.
#[cargo_test]
fn script_that_reads_all_variables() {
    let build = |root: &str, limit: u32, noise: &str| {
        let p = script_worktree(
            root,
            r#"
            let environment = std::fs::read("/proc/self/environ").unwrap();
            let text = String::from_utf8(environment).unwrap();
            assert!(!text.contains("SOME_NOISE"));
            assert!(std::env::vars().all(|(name, _)| name != "SOME_NOISE"));
            let output = std::process::Command::new("sh")
                .args(["-c", "A=PROBE; eval echo \\$${A}_LIMIT"])
                .output()
                .unwrap();
            let value: u32 = String::from_utf8(output.stdout).unwrap().trim().parse().unwrap();
            "#,
        );
        let mut cmd = closed(&p, "build", "PROBE_LIMIT");
        cmd.env("PROBE_LIMIT", limit.to_string())
            .env("SOME_NOISE", noise);
        (p, cmd)
    };
    let (first, mut cmd) = build("first", 42, "1");
    cmd.with_stderr_contains(RUN).run();
    assert_member(&first, 42);
    let (second, mut cmd) = build("second", 42, "2");
    cmd.with_stderr_does_not_contain(RUN).run();
    assert_member(&second, 42);
    let (third, mut cmd) = build("third", 17, "2");
    cmd.with_stderr_contains(RUN).run();
    assert_member(&third, 17);
}

/// Without a selection, Cargo can miss a variable that a program reads. Such a
/// result must not reach a build that relies on the selection.
#[cargo_test]
fn results_of_an_open_environment() {
    let member = |root: &str| script_worktree(root, &format!("let value: u32 = {{{COMPUTED}}};"));
    let open = |p: &Project| {
        let mut cmd = cached(p, "build");
        // Any other difference could keep the results apart as well.
        for name in [
            "LANG",
            "LANGUAGE",
            "LOCALE_ARCHIVE",
            "LOCALE_ARCHIVE_2_27",
            "TZDIR",
        ] {
            cmd.env_remove(name);
        }
        cmd.env("PROBE_LIMIT", "42").env("SHELL", "/bin/sh");
        cmd
    };
    let first = member("first-script");
    open(&first).run();
    assert_member(&first, 42);
    let second = member("second-script");
    closed(&second, "build", "").run();
    assert_member(&second, 0);

    let first = macro_worktree("first-macro", COMPUTED);
    open(&first).run();
    assert_value(&first, 42);
    let second = macro_worktree("second-macro", COMPUTED);
    closed(&second, "build", "").run();
    assert_value(&second, 0);
}

/// The configuration of a project replaces a variable that is hidden.
#[cargo_test]
fn configured_variable() {
    let build = |root: &str, value: u32| {
        let p = macro_worktree(root, COMPUTED);
        p.change_file(
            ".cargo/config.toml",
            &format!("[env]\nPROBE_LIMIT = '{value}'"),
        );
        let mut cmd = closed(&p, "build", "");
        cmd.env("PROBE_LIMIT", "1");
        (p, cmd)
    };
    let (first, mut cmd) = build("first", 42);
    cmd.run();
    assert_value(&first, 42);
    let (same, mut cmd) = build("same", 42);
    cmd.with_stderr_does_not_contain(CONSUMER).run();
    assert_value(&same, 42);
    let (other, mut cmd) = build("other", 17);
    cmd.with_stderr_contains(CONSUMER).run();
    assert_value(&other, 17);
}

const TRACKED: &str = r#"
    pub fn value() -> u32 {
        probe::value!() + option_env!("SOME_OPTION").map_or(0, |value| value.len() as u32)
    }
"#;

/// Cargo names the variables that a package asks for and cannot see.
#[cargo_test]
fn requested_variable_is_hidden() {
    let p = macro_worktree("project", "42");
    p.change_file("consumer/src/lib.rs", TRACKED);
    p.change_file(
        "consumer/build.rs",
        r#"fn main() { println!("cargo::rerun-if-env-changed=SCRIPT_OPTION"); }"#,
    );
    let build = |pass: &str| {
        let mut cmd = closed(&p, "build", pass);
        cmd.env("SOME_OPTION", "123").env("SCRIPT_OPTION", "1");
        cmd
    };
    build("")
        .with_stderr_contains("[WARNING] environment variables that packages use are hidden")
        .with_stderr_contains(
            "[..]= [NOTE] `SCRIPT_OPTION` is used by the build script of consumer",
        )
        .with_stderr_contains("[..]= [NOTE] `SOME_OPTION` is used by consumer")
        .with_stderr_contains(
            "[..]= [HELP] add them to `storage.build-cache-environment.pass` if they matter[..]",
        )
        .run();
    assert_value(&p, 42);
    // The compiler did not see a value, so the result remains fresh.
    build("")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .with_stderr_does_not_contain("[WARNING] [..]")
        .run();
    build("SCRIPT_OPTION SOME_OPTION")
        .with_stderr_contains(CONSUMER)
        .with_stderr_does_not_contain("[WARNING] [..]")
        .run();
    assert_value(&p, 45);
}

/// The compiler does not list what a failed compilation asked for.
#[cargo_test]
fn required_variable_is_hidden() {
    let p = macro_worktree("project", "42");
    p.change_file(
        "consumer/src/lib.rs",
        r#"
        macro_rules! option { ($name:literal) => { env!($name) } }
        pub fn value() -> u32 { option!("SOME_OPTION").len() as u32 + env!("NO_OPTION").len() as u32 }
        "#,
    );
    closed(&p, "build", "")
        .env("SOME_OPTION", "123")
        .with_status(101)
        .with_stderr_contains("[WARNING] environment variables that packages use are hidden")
        .with_stderr_contains("[..]= [NOTE] `SOME_OPTION` is used by consumer")
        // The user did not set this one.
        .with_stderr_does_not_contain("[..]`NO_OPTION` is used by[..]")
        .run();
}

/// Programs that Cargo runs for the user see everything.
#[cargo_test]
fn run_and_test_have_the_whole_environment() {
    let p = macro_worktree("project", "42");
    p.change_file(
        "src/main.rs",
        r#"
        fn main() { println!("{} {}", consumer::value(), std::env::var("SOME_NOISE").unwrap()); }
        #[test] fn noise() { assert_eq!(std::env::var("SOME_NOISE").unwrap(), "1"); }
        "#,
    );
    closed(&p, "run", "")
        .env("SOME_NOISE", "1")
        .with_stdout_data("42 1\n")
        .run();
    closed(&p, "test", "").env("SOME_NOISE", "1").run();
}

/// A script can continue without a program that it does not find. Cargo names the
/// programs that the user has.
#[cargo_test]
fn requested_program_is_hidden() {
    let tools = program(&paths::root().join("tools"), "fixture-tool", 11);
    let p = script_worktree(
        "member",
        r#"
        for name in ["fixture-tool", "fixture-missing", "sh"] {
            let _ = std::process::Command::new(name).arg("-c").arg("exit 1").status();
        }
        let found = std::process::Command::new("fixture-tool").status();
        let value = found.map_or(0, |status| status.code().unwrap());
        "#,
    );
    let build = || {
        let mut cmd = closed(&p, "build", "");
        cmd.env("PATH", with_front(&tools));
        cmd
    };
    build()
        .with_stderr_contains("[WARNING] programs that packages look for are hidden")
        .with_stderr_contains("[..]= [NOTE] `fixture-tool` is used by the build script of member")
        .with_stderr_does_not_contain("[..]= [NOTE] `sh` is used by [..]")
        .with_stderr_does_not_contain("[..]fixture-missing[..]")
        .with_stderr_contains(
            "[..]= [HELP] add their directories to \
             `storage.build-cache-environment.script-path` if they matter",
        )
        .run();
    assert_member(&p, 0);
    build()
        .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PATH", &tools)
        .with_stderr_does_not_contain("[WARNING] [..]")
        .run();
    assert_member(&p, 11);

    let failing = script_worktree(
        "failing",
        r#"
        let status = std::process::Command::new("fixture-tool").status().expect("no tool");
        let value = status.code().unwrap();
        "#,
    );
    closed(&failing, "build", "")
        .env("PATH", with_front(&tools))
        .with_status(101)
        .with_stderr_contains("[..]= [NOTE] `fixture-tool` is used by the build script of member")
        .run();
}

/// Read a program and a variable without declaring either of them.
fn undeclared_inputs() -> String {
    format!(
        r#"
        let found = std::process::Command::new("fixture-tool").status();
        let code = found.map_or(0, |status| status.code().unwrap() as u32);
        let limit: u32 = {{{COMPUTED}}};
        let value = code + limit;
        "#
    )
}

/// A script runs again in the same build directory if it sees something else.
#[cargo_test]
fn changed_selection_for_scripts() {
    let empty = paths::root().join("empty");
    let tools = program(&paths::root().join("tools"), "fixture-tool", 11);
    let p = script_worktree("member", &undeclared_inputs());
    let build = |path: &Path, pass: &str, limit: &str| {
        let mut cmd = closed(&p, "build", "");
        cmd.env("PATH", with_front(&tools))
            .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PATH", path)
            .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PASS", pass)
            .env("PROBE_LIMIT", limit);
        cmd
    };
    build(&empty, "", "42").with_stderr_contains(RUN).run();
    assert_member(&p, 0);
    build(&tools, "", "42")
        .with_stderr_contains("[DIRTY] member v0.1.0 ([ROOT]/member): the config settings changed")
        .with_stderr_contains(RUN)
        .run();
    assert_member(&p, 11);
    build(&tools, "PROBE_*", "42")
        .with_stderr_contains(RUN)
        .run();
    assert_member(&p, 53);
    build(&tools, "PROBE_*", "17")
        .with_stderr_contains(RUN)
        .run();
    assert_member(&p, 28);
    // Nothing that the script sees is different.
    build(&tools, "PROBE_*", "17")
        .env("PATH", inherited_path())
        .env("SOME_NOISE", "1")
        .env("TMPDIR", paths::root())
        .env("RUST_BACKTRACE", "1")
        .with_stderr_does_not_contain("[DIRTY] [..]")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
    build(&empty, "", "17").run();
    assert_member(&p, 0);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cargo_test]
fn changed_script_io_policy() {
    let p = script_worktree("member", "let value = 1;");
    let key = "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_DISABLE_IO_URING";
    closed(&p, "build", "").with_stderr_contains(RUN).run();
    closed(&p, "build", "")
        .env(key, "true")
        .with_stderr_contains("[DIRTY] member v0.1.0 ([ROOT]/member): the config settings changed")
        .with_stderr_contains(RUN)
        .run();
    closed(&p, "build", "")
        .env(key, "true")
        .with_stderr_does_not_contain(RUN)
        .run();
}

/// The same applies to compilations with macros or a linker, but not to others.
#[cargo_test]
fn changed_selection_for_compilers() {
    let p = macro_worktree("project", COMPUTED);
    p.change_file(
        "consumer/Cargo.toml",
        r#"
        [package]
        name = "consumer"
        version = "0.1.0"
        edition = "2021"
        [dependencies]
        plain = { path = "../plain" }
        probe = { path = "../probe" }
        "#,
    );
    p.change_file(
        "plain/Cargo.toml",
        r#"
        [package]
        name = "plain"
        version = "0.1.0"
        edition = "2021"
        "#,
    );
    p.change_file("plain/src/lib.rs", "");
    let build = |pass: &str, limit: &str| {
        let mut cmd = closed(&p, "build", pass);
        cmd.env("PROBE_LIMIT", limit);
        cmd
    };
    const PLAIN: &str = "[FRESH] plain v0.1.0 ([ROOT]/project/plain)";
    build("", "42").run();
    assert_value(&p, 0);
    for (limit, value) in [("42", 42), ("17", 17)] {
        build("PROBE_LIMIT", limit)
            .with_stderr_contains(PLAIN)
            .with_stderr_contains(PROBE)
            .with_stderr_contains(CONSUMER)
            .run();
        assert_value(&p, value);
    }
    build("PROBE_LIMIT", "17")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
    // Another linker could come first.
    build("PROBE_LIMIT", "17")
        .env(
            "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
            with_front(&paths::root().join("other")),
        )
        .with_stderr_contains(PLAIN)
        .with_stderr_contains(APP)
        .run();
    assert_value(&p, 17);
}

/// A build directory does not keep results from the other kind of environment.
#[cargo_test]
fn changed_kind_of_environment() {
    let p = script_worktree("member", &undeclared_inputs());
    let open = |limit: &str| {
        let mut cmd = cached(&p, "build");
        cmd.env("PROBE_LIMIT", limit);
        cmd
    };
    open("42").run();
    assert_member(&p, 42);
    // As usual, Cargo does not know that this matters.
    open("17")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
    closed(&p, "build", "").env("PROBE_LIMIT", "42").run();
    assert_member(&p, 0);
}

/// The configuration of a project is a part of what a program sees.
#[cargo_test]
fn changed_configuration() {
    let member = script_worktree("member", &undeclared_inputs());
    let project = macro_worktree("project", COMPUTED);
    for value in [42, 17] {
        for p in [&member, &project] {
            p.change_file(
                ".cargo/config.toml",
                &format!("[env]\nPROBE_LIMIT = '{value}'"),
            );
            closed(p, "build", "").run();
        }
        assert_member(&member, value);
        assert_value(&project, value);
    }
}

/// Hidden inputs do not become silent when another worktree reuses the result.
#[cargo_test]
fn restored_results_name_hidden_inputs() {
    let tools = program(&paths::root().join("tools"), "fixture-tool", 11);
    let build = |root: &str| {
        let body = format!(
            r#"println!("cargo::rerun-if-env-changed=SCRIPT_OPTION"); {}"#,
            undeclared_inputs()
        );
        let p = script_worktree(root, &body);
        p.change_file(
            "src/main.rs",
            r#"fn main() { option_env!("SOME_OPTION"); println!(env!("VALUE")); }"#,
        );
        (closed(&p, "build", ""), p)
    };
    let hidden = |cmd: &mut Execs| {
        cmd.env("PATH", with_front(&tools))
            .env("SOME_OPTION", "1")
            .env("SCRIPT_OPTION", "1")
            .with_stderr_contains("[..]= [NOTE] `SOME_OPTION` is used by member")
            .with_stderr_contains(
                "[..]= [NOTE] `SCRIPT_OPTION` is used by the build script of member",
            )
            .with_stderr_contains(
                "[..]= [NOTE] `fixture-tool` is used by the build script of member",
            )
            .run();
    };
    let (mut cmd, _) = build("first");
    hidden(cmd.with_stderr_contains(RUN));
    let (mut cmd, _) = build("second");
    hidden(
        cmd.with_stderr_does_not_contain(RUN)
            .with_stderr_does_not_contain(MEMBER),
    );
    // This user has none of them.
    let (mut cmd, p) = build("third");
    cmd.with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain(MEMBER)
        .with_stderr_does_not_contain("[WARNING] [..]")
        .run();
    assert_member(&p, 0);
}

/// The files of an earlier run only prevent sharing.
#[cargo_test]
fn hidden_program_of_a_script_with_earlier_files() {
    let tools = program(&paths::root().join("tools"), "fixture-tool", 11);
    let body = format!(
        r#"
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        std::fs::write(out.join("location"), std::env::var("CARGO_MANIFEST_DIR").unwrap()).unwrap();
        {}
        "#,
        undeclared_inputs()
    );
    let p = script_worktree("member", &body);
    for pass in ["", "PROBE_LIMIT"] {
        closed(&p, "build", pass)
            .env("PATH", with_front(&tools))
            .env("PROBE_LIMIT", "42")
            .with_stderr_contains(RUN)
            .with_stderr_contains(
                "[..]= [NOTE] `fixture-tool` is used by the build script of member",
            )
            .run();
    }
    assert_member(&p, 42);
}

/// What only build scripts see does not affect compilations directly.
#[cargo_test]
fn selection_for_scripts() {
    let build = |root: &str, tool: u32, option: &str| {
        let tools = program(&paths::root().join(format!("tools-{tool}")), "tool", tool);
        let p = macro_worktree(root, COMPUTED);
        p.change_file(
            "consumer/build.rs",
            r#"
            fn main() {
                println!("cargo::rerun-if-changed=build.rs");
                let status = std::process::Command::new("tool").status().unwrap();
                let limit = std::env::var("PROBE_LIMIT").unwrap();
                println!("cargo::warning=tool {} limit {limit}", status.code().unwrap());
            }
            "#,
        );
        let mut cmd = closed(&p, "build", "UNUSED");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PATH", tools)
            .env(
                "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PASS",
                "PROBE_*",
            )
            .env("PROBE_LIMIT", option);
        (p, cmd)
    };
    let (first, mut cmd) = build("first", 11, "42");
    cmd.with_stderr_contains("[WARNING] consumer@0.1.0: tool 11 limit 42")
        .with_stderr_contains(CONSUMER)
        .run();
    // A macro does not see the variable.
    assert_value(&first, 0);
    let (second, mut cmd) = build("second", 22, "17");
    cmd.with_stderr_contains("[WARNING] consumer@0.1.0: tool 22 limit 17")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    assert_value(&second, 0);
    let (_, mut cmd) = build("third", 22, "17");
    cmd.with_stderr_contains("[WARNING] consumer@0.1.0: tool 22 limit 17")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
}

/// A crate cannot use a variable that only build scripts see.
#[cargo_test]
fn requested_variable_is_only_for_scripts() {
    let p = macro_worktree("project", "42");
    p.change_file("consumer/src/lib.rs", TRACKED);
    p.change_file(
        "consumer/build.rs",
        r#"fn main() { println!("cargo::rerun-if-env-changed=SOME_OPTION"); }"#,
    );
    let build = |pass: &str, value: &str| {
        let mut cmd = closed(&p, "build", pass);
        cmd.env(
            "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PASS",
            "SOME_OPTION",
        )
        .env("SOME_OPTION", value);
        cmd
    };
    build("", "123")
        .with_stderr_contains("[..]= [NOTE] `SOME_OPTION` is used by consumer")
        .run();
    assert_value(&p, 42);
    // Only the script depends on it.
    build("", "1234").with_stderr_contains(RUN).run();
    assert_value(&p, 42);
    build("SOME_OPTION", "1234")
        .with_stderr_contains(CONSUMER)
        .with_stderr_does_not_contain("[..]= [NOTE] `SOME_OPTION` is used by consumer")
        .run();
    assert_value(&p, 46);
}

/// `cargo clippy` configures its driver with variables that the user cannot be
/// expected to select.
#[cargo_test]
fn workspace_wrapper() {
    let wrapper = paths::root().join("wrapper");
    // Cargo also asks the driver for its version.
    let body = r#"
        case "$*" in
            *--emit*) test "$CLIPPY_ARGS" = 1 && test -z "$SOME_NOISE" || exit 1
        esac
        exec "$@"
    "#;
    script(&wrapper, "driver", body);
    let p = macro_worktree("project", "42");
    closed(&p, "build", "")
        .env("RUSTC_WORKSPACE_WRAPPER", wrapper.join("driver"))
        .env("CLIPPY_ARGS", "1")
        .env("SOME_NOISE", "1")
        .run();
    assert_value(&p, 42);
}

/// Without the cache, the setting has no effect.
#[cargo_test]
fn without_the_cache() {
    let p = macro_worktree("project", COMPUTED);
    p.cargo("build")
        .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH", "/nonexistent")
        .env("PROBE_LIMIT", "17")
        .run();
    assert_value(&p, 17);
}

#[cargo_test]
fn invalid_settings() {
    let p = macro_worktree("project", "42");
    p.change_file(
        ".cargo/config.toml",
        "[storage.build-cache-environment]\npath = '/usr/bin'",
    );
    cached(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-environment.path must be configured by the user",
        )
        .run();
    p.change_file(
        ".cargo/config.toml",
        "[storage.build-cache-environment]\nscript-disable-io-uring = true",
    );
    closed(&p, "build", "")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-environment.script-disable-io-uring must be configured by the user",
        )
        .run();
    p.change_file(".cargo/config.toml", "");
    cached(&p, "build")
        .env(
            "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
            "relative:/bin",
        )
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-environment.path needs absolute directories",
        )
        .run();
    cached(&p, "build")
        .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PASS", "SOME_OPTION")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-environment.pass needs a `path` for programs",
        )
        .run();
    cached(&p, "build")
        .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PATH", "/bin")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-environment.script-path needs a `path` for programs",
        )
        .run();
    closed(&p, "build", "SOME*OPTION")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] invalid name `SOME*OPTION` in storage.build-cache-environment.pass",
        )
        .run();
}

/// Create a program that exits with `code`.
pub(super) fn program(directory: &Path, name: &str, code: u32) -> PathBuf {
    script(directory, name, &format!("exit {code}"));
    directory.to_owned()
}

pub(super) fn script(directory: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(directory).unwrap();
    let path = directory.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Create a program that prints the `value` that its build script computes.
fn script_worktree(root: &str, body: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "member"
            version = "0.1.0"
            edition = "2021"
            [profile.dev]
            debug = false
            incremental = false
            trim-paths = "all"
            "#,
        )
        .file(
            "build.rs",
            &format!(
                r#"
                fn main() {{
                    println!("cargo::rerun-if-changed=build.rs");
                    {body}
                    println!("cargo::rustc-env=VALUE={{value}}");
                }}
                "#
            ),
        )
        .file("src/main.rs", r#"fn main() { println!(env!("VALUE")); }"#)
        .build()
}

fn assert_member(p: &Project, value: u32) {
    p.process(p.bin("member"))
        .with_stdout_data(&format!("{value}\n"))
        .run();
}
