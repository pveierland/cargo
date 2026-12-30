//! Reuse across private build directories.

mod check_policy;
mod coverage;
mod crate_types;
mod diagnostics;
mod directory;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod effects;
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod environment;
mod executables;
mod external;
#[cfg(unix)]
mod immutable;
#[cfg(unix)]
mod ipc;
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod macros;
#[cfg(unix)]
mod native;
mod outside;
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
pub(crate) mod physical_seeds;
#[cfg(unix)]
mod provider;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod runs;
mod scripts;
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod searches;

use crate::prelude::*;
use crate::utils::tools;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, project};

fn app(dir: &str) -> Project {
    project()
        .at(dir)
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
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", regdep::value()); }"#,
        )
        .build()
}

/// Clippy runs as a workspace wrapper.
#[cargo_test]
fn workspace_wrapper_only_excludes_members() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let check = |dir: &str| {
        let mut cmd = app(dir).cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    check("seed").run();
    check("wrapped")
        .env("RUSTC_WORKSPACE_WRAPPER", tools::echo_wrapper())
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("WRAPPER CALLED: rustc --crate-name app [..]")
        .with_stderr_contains("[..]reason=Wrapper package=app[..]")
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    // A general wrapper also sees dependencies.
    check("general")
        .env("RUSTC_WRAPPER", tools::echo_wrapper())
        .with_stderr_contains("WRAPPER CALLED: rustc --crate-name regdep [..]")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=0[..]")
        .run();
}

#[cargo_test]
fn sharing_policy_is_reversible_and_preserves_freshness() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    build(&app("seed")).run();
    let local = app("local");
    let manifest = local.read_file("Cargo.toml");
    local.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.regdep]\nshare = false\n"),
    );
    build(&local)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[..]reason=SharingPolicy[..]")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=0[..]")
        .run();
    build(&local)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    build(&app("restored"))
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
}

#[cargo_test]
fn local_package_version_preserves_workspace_exclusions() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let build = |p: &Project, spec: &str| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .arg("--config")
            .arg(format!("storage.build-cache-local-packages=['{spec}']"))
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    // A user exclusion prevents publishing a new entry.
    let private = app("private");
    let manifest = private.read_file("Cargo.toml");
    private.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.regdep]\nshare = true\n"),
    );
    build(&private, "regdep@0.1.0")
        .with_stderr_contains("[..]reason=SharingPolicy[..]")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=0[..]")
        .run();
    build(&app("seed"), "regdep@0.1.1")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    let local = app("local");
    local.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.regdep]\nshare = false\n"),
    );
    build(&local, "regdep@0.1.1")
        .with_stderr_contains("[..]reason=SharingPolicy[..]")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=0[..]")
        .run();
    build(&app("remote"), "regdep@0.1.1")
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
}

#[cargo_test]
fn local_package_stays_fresh_during_verification_and_install() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let p = app("local");
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.regdep]\nshare = false\n"),
    );
    let run = |command: &str| {
        let mut cmd = p.cargo(command);
        // install and build can otherwise pick different debug information
        // defaults for this compiler, producing different dependency units.
        cmd.args(&["-v", "-Zbuild-cache"])
            .env("CARGO_PROFILE_DEV_DEBUG", "2")
            .masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    run("build").run();
    for command in [
        "package --allow-dirty",
        "install --path . --debug --locked",
        "build",
    ] {
        run(command)
            .with_stderr_contains("[FRESH] regdep [..]")
            .run();
    }
}

#[cargo_test]
fn sharing_policy_diagnostics() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let p = app("policy");
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.regdeb]\nshare = false\n"),
    );
    p.cargo("check -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_stderr_contains(
            "[WARNING] `workspace.build-cache.package.regdeb` did not match any packages",
        )
        .with_stderr_contains("[HELP] a package with a similar name exists: `regdep`")
        .run();
    p.cargo("check")
        .with_stderr_contains("[WARNING] ignoring `workspace.build-cache`")
        .with_stderr_contains("  [..]= [HELP] pass `-Zbuild-cache` to enable it")
        .run();
}

#[cargo_test]
fn compare_registry_inputs() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { option_env!("LIB_INPUT").unwrap_or("unset") }"#,
        )
        .publish();
    let build = |dir: &str| {
        let mut cmd = app(dir).cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    build("first")
        .with_stderr_contains("[..]build cache summary compiler_hits=0 compiler_misses=1[..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[..]build cache miss[..]")
        .with_stderr_contains("[..]build cache bypass[..]reason=ExecutableLinkInputs[..]")
        .run();
    build("some space")
        .with_stderr_contains("[..]build cache summary compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    build("empty")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .env("LIB_INPUT", "")
        .with_stderr_contains("[..]build cache miss[..]")
        .run();
}

#[cargo_test]
fn private_directories_and_fresh_rebuild() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", r#"pub fn value() -> u32 { 42 }"#)
        .publish();
    let seed = app("seed");
    let consumer = app("private build");
    let build = |p: &Project| {
        let mut command =
            p.cargo("build -v -Zbuild-cache -Zfine-grain-locking -Zshared-object-storage");
        command
            .masquerade_as_nightly_cargo(&[
                "build-cache",
                "fine-grain-locking",
                "shared-object-storage",
            ])
            .env("CARGO_BUILD_BUILD_DIR", p.root().join("intermediate"))
            .arg("--config")
            .arg(r#"profile.dev.trim-paths="all""#);
        command
    };
    build(&seed)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&consumer)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("42\n")
        .run();
    build(&consumer)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
}

#[cargo_test]
fn corrupt_metadata_falls_back_before_installation() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 7 }")
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache", "build-analysis"])
            .args(&["-Zbuild-analysis", "--config", "storage.history=true"]);
        cmd
    };
    let seed = app("seed");
    build(&seed).run();
    let metadata = seed
        .glob("target/debug/build/regdep/*/out/*.rmeta")
        .next()
        .unwrap()
        .unwrap();
    let digest = blake3::hash(&std::fs::read(metadata).unwrap()).to_hex();
    let path = cargo_test_support::paths::home()
        .join(".cargo/storage/v2/objects")
        .join(&digest[..2])
        .join(&digest[2..]);
    assert!(path.is_file());
    std::fs::write(&path, "damaged").unwrap();
    let second = app("second");
    build(&second)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("7\n")
        .run();
    build(&app("third"))
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    let output = second
        .cargo("report cache -Zbuild-analysis --health --all-projects --format json")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .run();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["health"]["object_corruptions"].as_u64().unwrap() > 0);
    assert_eq!(report["health"]["object_repairs"], 1);
    assert_eq!(report["totals"]["installed"], 1);
}

#[cargo_test]
fn failed_local_publication_does_not_seed_the_cache() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("LIB_INPUT") }"#,
        )
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("LIB_INPUT", "new");
        cmd
    };
    let seed = app("seed");
    build(&seed).env("LIB_INPUT", "old").run();
    let marker = seed
        .glob("target/debug/build/regdep/*/fingerprint/lib-regdep")
        .next()
        .unwrap()
        .unwrap();
    let details = marker.with_extension("json");
    std::fs::remove_file(&details).unwrap();
    std::fs::create_dir(&details).unwrap();
    build(&seed)
        .with_status(101)
        .with_stderr_contains("[ERROR] failed to write [..]lib-regdep.json[..]")
        .run();
    assert!(std::fs::read(&marker).unwrap().is_empty());
    std::fs::remove_dir(details).unwrap();
    build(&app("other"))
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&seed)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert!(!std::fs::read(&marker).unwrap().is_empty());
}

#[cargo_test]
fn obstructed_dep_info_prevents_installation() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 9 }")
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    let seed = app("seed");
    build(&seed).run();
    let consumer = app("consumer");
    let dep = seed
        .glob("target/debug/build/regdep/*/fingerprint/dep-lib-regdep")
        .next()
        .unwrap()
        .unwrap();
    let dep = consumer.root().join(dep.strip_prefix(seed.root()).unwrap());
    std::fs::create_dir_all(&dep).unwrap();
    build(&consumer)
        .with_status(101)
        .with_stderr_contains("[ERROR] invalid dep-info destination[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert!(!dep.with_file_name("lib-regdep").exists());
    assert_eq!(
        consumer
            .glob("target/debug/build/regdep/*/out/*.rlib")
            .count(),
        0
    );
    std::fs::remove_dir(dep).unwrap();
    build(&consumer)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("9\n")
        .run();
}

#[cargo_test]
fn explicit_codegen_flags_are_part_of_the_request() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .publish();
    let build = |dir: &str, flags: &str| {
        let mut cmd = app(dir).cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("RUSTFLAGS", flags)
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    let flags = "--cfg custom -C target-feature=-crt-static -Copt-level=1";
    build("seed", flags)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    build("reuse", flags)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    for (dir, changed) in [
        ("feature", "--cfg custom -Copt-level=1"),
        (
            "optimization",
            "--cfg custom -C target-feature=-crt-static -Copt-level=2",
        ),
        (
            "panic",
            "--cfg custom -C target-feature=-crt-static -Copt-level=1 -Cpanic=abort",
        ),
    ] {
        build(dir, changed)
            .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
            .run();
    }
}

#[cargo_test]
fn cfg_rustflags_preserve_order_and_spelling() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> u32 { if cfg!(linker = "one") { 1 } else { 2 } }"#,
        )
        .publish();
    let build = |dir: &str, flags: &str| {
        let p = app(dir);
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("RUSTFLAGS", flags)
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    let flags = r#"--cfg=custom --cfg linker="one""#;
    build("seed", flags)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    build("reuse", flags)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build("reordered", r#"--cfg linker="one" --cfg=custom"#)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    build("joined", r#"--cfg=custom --cfg=linker="one""#)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    build("changed", r#"--cfg=custom --cfg linker="two""#)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
}

#[cargo_test]
fn linker_selection_in_library_checks() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 5 }")
        .publish();
    // No native link occurs, so these tools need not be installed.
    let check = |dir: &str, flags: &str| {
        let mut cmd = app(dir).cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("RUSTFLAGS", flags)
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    let flags = "--cfg custom -C link-arg=-fuse-ld=mold";
    check("seed", flags)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    check("reuse", flags)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    check("changed", "--cfg custom -C link-arg=-fuse-ld=lld")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    check(
        "repeated",
        "--cfg custom -C link-arg=-fuse-ld=mold -Clink-arg=-fuse-ld=mold",
    )
    .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
    .run();
    check("conflicting", flags)
        .masquerade_as_nightly_cargo(&["build-cache", "profile-rustflags"])
        .arg("-Zprofile-rustflags")
        .arg(r#"--config=profile.dev.rustflags=["-Clink-arg=-fuse-ld=lld"]"#)
        .with_stderr_contains("[..]reason=CompilerOptions[..]")
        .run();
    check("original", flags)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    check("other", "-Clink-arg=-fuse-ld=gold")
        .with_stderr_contains("[..]reason=CompilerOptions[..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn disabled_or_unsupported_commands_run_normally() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 5 }")
        .publish();
    app("seed")
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .run();
    app("disabled")
        .cargo("build -v")
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_does_not_contain("[..]build cache input hashed[..]")
        .run();
    app("custom")
        .cargo("build -v -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("RUSTFLAGS", "--cfg=custom -Ctarget-cpu=native")
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_does_not_contain("[..]build cache input hashed[..]")
        .run();
}

#[cargo_test]
fn invalid_build_cache_report_setting_cannot_enable_output() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("build -Zbuild-cache-report=true")
        .masquerade_as_nightly_cargo(&["build-cache-report"])
        .with_status(101)
        .with_stderr_contains("[ERROR] flag -Zbuild-cache-report does not take a value[..]")
        .run();
    p.change_file(
        ".cargo/config.toml",
        "[unstable]\nbuild-cache-report = true\n",
    );
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-report"])
        .env_remove("CARGO_LOG")
        .with_stderr_does_not_contain("[..]build-cache-unit-v1 [..]")
        .with_stderr_does_not_contain("[..]build-cache-layout-v1 [..]")
        .run();
}

#[cargo_test]
fn cache_report_is_local_to_the_invocation() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { option_env!("CARGO_LOG").unwrap_or("unset") }"#,
        )
        .publish();
    app("seed")
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env_remove("CARGO_LOG")
        .with_stderr_does_not_contain("[..]build-cache-unit-v1 [..]")
        .run();
    let p = app("reader");
    let output = p
        .cargo("-Zbuild-cache-report build -Zbuild-cache --message-format=json")
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-report"])
        .env_remove("CARGO_LOG")
        .run();
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        let message: serde_json::Value = serde_json::from_str(line).unwrap();
        assert!(message["reason"].is_string());
    }
    let stderr = String::from_utf8(output.stderr).unwrap();
    let records = |marker: &str| {
        stderr
            .lines()
            .filter_map(|line| line.strip_prefix(marker))
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let layout = records("build-cache-layout-v1 ");
    assert_eq!(layout.len(), 1, "{stderr}");
    assert_eq!(layout[0]["virtual_paths"], false);
    let units = records("build-cache-unit-v1 ");
    assert_eq!(units.len(), 2, "{stderr}");
    assert_eq!(units[0]["decision"]["outcome"], "installed");
    let summaries = records("build-cache-summary-v1 ");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0]["installed"]["jobs"], 1);
    assert!(records("storage-summary-v1 ").is_empty());

    // An application argument must not enable Cargo reporting.
    p.cargo("run -Zbuild-cache -- -Zbuild-cache-report")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env_remove("CARGO_LOG")
        .with_stdout_data("unset\n")
        .with_stderr_does_not_contain("[..]build-cache-unit-v1 [..]")
        .run();
    // Explicit user logging is still an input. Do not duplicate its records.
    let logged = p
        .cargo("run -Zbuild-cache -Zbuild-cache-report")
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-report"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stdout_data("cargo::build_cache_report=debug\n")
        .run();
    let stderr = String::from_utf8(logged.stderr).unwrap();
    assert_eq!(
        stderr.matches("build-cache-unit-v1 ").count(),
        2,
        "{stderr}"
    );
    assert_eq!(stderr.matches("build-cache-summary-v1 ").count(), 1);
}

#[cargo_test]
fn cache_report_distinguishes_local_freshness_from_installed_results() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let run = |dir: &str, expected: &str| {
        let output = app(dir)
            .cargo("build -Zbuild-cache")
            .masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .env("PRIVATE_VALUE", "private-value")
            .run();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let records = |prefix: &str| {
            stderr
                .lines()
                .filter_map(|line| {
                    let (_, json) = line.split_once(prefix)?;
                    assert!(!json.contains("private-value"));
                    assert!(!json.contains(dir));
                    Some(serde_json::from_str::<serde_json::Value>(json).unwrap())
                })
                .collect::<Vec<_>>()
        };
        let units = records("build-cache-unit-v1 ");
        assert_eq!(units.len(), 2, "{stderr}");
        assert_eq!(units[0]["identity"]["package"], "regdep");
        assert_eq!(units[0]["decision"]["outcome"], expected);
        assert_eq!(units[0]["success"], true);
        let timings = &units[0]["timings"];
        assert!(timings["request_us"].is_number());
        if expected == "installed" {
            for field in ["cpu_user_us", "cpu_system_us", "peak_rss"] {
                assert!(units[0].get(field).unwrap().is_null());
            }
            assert_eq!(timings["command_us"], 0);
            assert_eq!(timings["record_us"], 0);
            assert!(timings["restore_us"].as_u64().unwrap() > 0);
        } else {
            #[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
            for field in ["cpu_user_us", "cpu_system_us", "peak_rss"] {
                assert!(units[0][field].is_u64(), "{stderr}");
            }
            assert_eq!(units[0]["publication"], "local");
            assert_eq!(units[0]["decision"]["reason"], "empty-index");
            assert!(timings["command_us"].as_u64().unwrap() > 0);
        }
        let totals = records("build-cache-summary-v1 ");
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0][expected]["jobs"], 1);
        assert_eq!(totals[0][expected]["job_us"], units[0]["job_us"]);
        assert_eq!(units[1]["decision"]["reason"], "executable-link-inputs");
    };
    run("private-producer", "miss");
    run("private-consumer", "installed");
    let output = app("private-warm");
    output
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::storage_summary=debug")
        .with_stderr_does_not_contain("[..]build-cache-unit-v1 [..]")
        .run();
    output
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(r#"[..]build-cache-summary-v1 [..]"fresh":[..]"jobs":2[..]"#)
        .run();
}

#[cargo_test]
fn cache_history_is_explicit_and_omits_private_build_inputs() {
    let p = project()
        .at("sensitive-directory")
        .file("src/main.rs", "fn main(){panic!()}")
        .build();
    let dir = cargo_test_support::paths::log_dir().join("cache");
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .run();
    assert!(!dir.exists());
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&["--config", "storage.history=true"])
        .env("RUSTFLAGS", "--cfg private_command_flag")
        .env("SECRET", "private_environment_value")
        .run();
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(files.len(), 1);
    let path = files[0].as_ref().unwrap().path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    let run = std::fs::read_to_string(path).unwrap();
    for secret in [
        "sensitive-directory",
        "private_command_flag",
        "private_environment_value",
    ] {
        assert!(!run.contains(secret));
    }
    let events = run
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events[0]["schema"], 1);
    assert_eq!(events.last().unwrap()["event"], "end");
    assert_eq!(events.last().unwrap()["success"], true);
    assert!(events.iter().any(|event| event["event"] == "unit"));
}

#[cargo_test]
fn project_configuration_cannot_enable_cache_history() {
    let p = project()
        .file("src/lib.rs", "")
        .file(".cargo/config.toml", "[storage]\nhistory=true")
        .build();
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.history must be configured by the user")
        .run();
    assert!(!cargo_test_support::paths::log_dir().join("cache").exists());
}

#[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
#[cargo_test]
fn cache_report_measures_failed_build_script() {
    let p = project()
        .file("src/lib.rs", "")
        .file("build.rs", "fn main() { std::process::exit(1); }")
        .build();
    let output = p
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_status(101)
        .with_stderr_contains("[ERROR] failed to run custom build command for [..]")
        .run();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let script = stderr
        .lines()
        .filter_map(|line| line.split_once("build-cache-unit-v1 "))
        .map(|(_, json)| serde_json::from_str::<serde_json::Value>(json).unwrap())
        .find(|unit| unit["identity"]["mode"] == "run-custom-build")
        .unwrap();
    assert_eq!(script["success"], false);
    assert!(script["cpu_user_us"].is_u64());
    assert!(script["cpu_system_us"].is_u64());
}

#[cargo_test]
fn cache_history_times_documentation_commands() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("doc -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&["--config", "storage.history=true"])
        .run();
    let path = std::fs::read_dir(cargo_test_support::paths::log_dir().join("cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let unit = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["mode"] == "doc")
        .unwrap();
    assert!(unit["command_us"].as_u64().unwrap() > 0);
    assert_eq!(unit["decision"]["outcome"], "bypass");
}

#[cfg(unix)]
#[cargo_test]
fn cache_rechecks_sources_with_preserved_mtime() {
    let p = project()
        .file("src/lib.rs", "mod value;")
        .file("src/value.rs", "const N: u8 = 1;")
        .file("src/other.rs", "const N: u8 = 3;")
        .file("src/last.rs", "const N: u8 = 5;")
        .build();
    let check = || {
        let mut cmd = p.cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    check().run();
    check().with_stderr_contains("[FRESH] foo [..]").run();
    let path = p.root().join("src/value.rs");
    let old = filetime::FileTime::from_last_modification_time(&path.metadata().unwrap());
    p.change_file("src/value.rs", "const N: u8 = 2;");
    filetime::set_file_mtime(&path, old).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();

    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("other.rs", &path).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
    check().with_stderr_contains("[FRESH] foo [..]").run();
    p.change_file("src/other.rs", "const N: u8 = 4;");
    filetime::set_file_mtime(p.root().join("src/other.rs"), old).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();

    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("last.rs", &path).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn cache_rechecks_indirect_source_symlinks() {
    let p = project()
        .file("src/lib.rs", "mod link;")
        .file("src/a/mod.rs", "pub const N: u8 = 1;")
        .file("src/b/mod.rs", "pub const N: u8 = 2;")
        .build();
    let check = || {
        let mut cmd = p.cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    let middle = p.root().join("src/middle");
    std::os::unix::fs::symlink("middle", p.root().join("src/link")).unwrap();
    std::os::unix::fs::symlink("a", &middle).unwrap();
    p.cargo("check").run();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
    check().with_stderr_contains("[FRESH] foo [..]").run();
    p.cargo("check -v")
        .with_stderr_contains("[FRESH] foo [..]")
        .run();
    std::fs::remove_file(&middle).unwrap();
    std::os::unix::fs::symlink("b", middle).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn cache_tracks_parent_traversals_in_a_sibling_package() {
    let p = project()
        .no_manifest()
        .file(
            "app/Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            sibling = { path = "../sibling" }
        "#,
        )
        .file("app/src/main.rs", "fn main() {}")
        .file(
            "sibling/Cargo.toml",
            r#"
            [package]
            name = "sibling"
            version = "0.1.0"
            edition = "2021"
        "#,
        )
        .file(
            "sibling/src/lib.rs",
            r#"pub const VALUE: &str = include_str!("../data");"#,
        )
        .file("first", "one")
        .file("second", "two")
        .build();
    let check = || {
        let mut cmd = p.cargo("check -v -Zbuild-cache --manifest-path app/Cargo.toml");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    let link = p.root().join("sibling/data");
    std::os::unix::fs::symlink("../first", &link).unwrap();
    check().run();
    check().with_stderr_contains("[FRESH] sibling [..]").run();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("../second", link).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name sibling [..]")
        .run();
    let path = p.root().join("second");
    let old = filetime::FileTime::from_last_modification_time(&path.metadata().unwrap());
    p.change_file("second", "six");
    filetime::set_file_mtime(path, old).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name sibling [..]")
        .run();
}

#[cfg(unix)]
#[cargo_test(nightly, reason = "requires -Zchecksum-hash-algorithm")]
fn cache_checks_identity_only_with_mtime() {
    let p = project().file("src/lib.rs", "pub fn lib() {}").build();
    let check = || {
        let mut cmd = p.cargo("check -v -Zbuild-cache -Zchecksum-freshness");
        cmd.env("CARGO_BUILD_FINGERPRINT", "content")
            .masquerade_as_nightly_cargo(&["build-cache", "checksum-freshness"]);
        cmd
    };
    check().run();
    std::fs::rename(p.root().join("src"), p.root().join("original")).unwrap();
    std::fs::create_dir(p.root().join("src")).unwrap();
    p.change_file("src/lib.rs", "pub fn lib() {}");
    check().with_stderr_contains("[FRESH] foo [..]").run();
}

#[cfg(unix)]
#[cargo_test]
fn cache_checks_identity_skips_immutable_registry_inputs() {
    let home = cargo_test_support::paths::cargo_home();
    std::fs::create_dir_all(&home).unwrap();
    let alias = home.with_file_name("linked-home");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let input = home.join("registry/input");
    std::fs::create_dir_all(&input).unwrap();
    let source = input.join("value.rs");
    std::fs::write(&source, "pub fn lib() {}").unwrap();
    let p = project()
        .file(
            "src/lib.rs",
            &format!(r#"include!({source:?}); mod linked {{ include!("alias.rs"); }}"#),
        )
        .build();
    std::os::unix::fs::symlink(&source, p.root().join("src/alias.rs")).unwrap();
    let check = || {
        let mut cmd = p.cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    check().env("CARGO_HOME", &alias).run();
    std::fs::rename(&input, input.with_file_name("old")).unwrap();
    std::fs::create_dir(&input).unwrap();
    std::fs::write(&source, "pub fn lib() {}").unwrap();
    filetime::set_file_mtime(&source, filetime::FileTime::from_unix_time(1234, 0)).unwrap();
    check()
        .env("CARGO_HOME", &alias)
        .with_stderr_contains("[FRESH] foo [..]")
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn cache_checks_identity_of_external_alias_chain() {
    let p = project()
        .file("src/lib.rs", r#"include!("../../shared/alias.rs");"#)
        .build();
    let shared = p.root().parent().unwrap().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::write(shared.join("a"), "pub const N: u8 = 1;").unwrap();
    std::fs::write(shared.join("b"), "pub const N: u8 = 2;").unwrap();
    std::os::unix::fs::symlink("middle", shared.join("alias.rs")).unwrap();
    std::os::unix::fs::symlink("a", shared.join("middle")).unwrap();
    let check = || {
        let mut cmd = p.cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    check().run();
    check().with_stderr_contains("[FRESH] foo [..]").run();
    std::fs::remove_file(shared.join("middle")).unwrap();
    std::os::unix::fs::symlink("b", shared.join("middle")).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn cache_checks_identity_of_external_alias_targets() {
    let p = project().file("src/lib.rs", "mod link;").build();
    let external = p.root().parent().unwrap().join("external");
    for (name, code) in [("a", "pub const N: u8 = 1;"), ("b", "pub const N: u8 = 2;")] {
        let path = external.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("mod.rs"), code).unwrap();
    }
    std::os::unix::fs::symlink(external.join("a"), p.root().join("src/link")).unwrap();
    let check = || {
        let mut cmd = p.cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    check().run();
    check().with_stderr_contains("[FRESH] foo [..]").run();
    std::fs::rename(external.join("a"), external.join("old")).unwrap();
    std::fs::rename(external.join("b"), external.join("a")).unwrap();
    check()
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn cache_checks_identity_of_real_source_directories() {
    for name in ["replace", "redirect"] {
        let p = project()
            .at(name)
            .file("src/lib.rs", "mod a;")
            .file("src/a/mod.rs", "pub const N: u8 = 1;")
            .file("src/b/mod.rs", "pub const N: u8 = 2;")
            .build();
        let check = || {
            let mut cmd = p.cargo("check -v -Zbuild-cache");
            cmd.masquerade_as_nightly_cargo(&["build-cache"]);
            cmd
        };
        check().run();
        p.change_file("src/a/notes", "unrelated");
        check().with_stderr_contains("[FRESH] foo [..]").run();
        let src = p.root().join("src");
        std::fs::rename(src.join("a"), src.join("old")).unwrap();
        if name == "replace" {
            std::fs::rename(src.join("b"), src.join("a")).unwrap();
        } else {
            std::os::unix::fs::symlink("b", src.join("a")).unwrap();
        }
        check()
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
            .run();
    }
}

#[cargo_test(nightly, reason = "requires -Zchecksum-hash-algorithm")]
fn restored_checksums_track_content() {
    let library = |dir: &str| {
        project()
            .at(dir)
            .file("src/lib.rs", r#"#[path = "a b.rs"] pub mod value;"#)
            .file("src/a b.rs", "pub const N: u8 = 1;")
            .build()
    };
    let check = |p: &Project| {
        let mut cmd = p.cargo("check -v -Zbuild-cache -Zchecksum-freshness");
        cmd.masquerade_as_nightly_cargo(&[
            "build-cache",
            "checksum-freshness",
            "fine-grain-locking",
            "shared-object-storage",
        ])
        .env("CARGO_BUILD_FINGERPRINT", "content")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#)
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    check(&library("seed")).run();
    let shared = library("shared");
    check(&shared)
        .args(&["-Zfine-grain-locking", "-Zshared-object-storage"])
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    let p = library("private build");
    check(&p)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    let file = p.root().join("src/a b.rs");
    let original = filetime::FileTime::from_last_modification_time(&file.metadata().unwrap());
    p.change_file("src/a b.rs", "pub const N: u8 = 1;");
    check(&p).with_stderr_contains("[FRESH] foo [..]").run();
    p.change_file("src/a b.rs", "pub const N: u8 = 2;");
    filetime::set_file_mtime(file, original).unwrap();
    check(&p)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name foo [..]")
        .run();
}
