//! Opt-in reuse of already-built dependencies by cargo check.

mod workspace;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, project};
use serde_json::Value;

use crate::prelude::*;

fn ordinary(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(command);
    cmd.args(&["--bin", "app"]);
    cmd.masquerade_as_nightly_cargo(&["check-reuse-build"]);
    cmd
}

fn reuse(p: &Project, command: &str) -> Execs {
    let mut cmd = ordinary(p, command);
    cmd.arg("-Zcheck-reuse-build");
    cmd
}

fn artifacts(cmd: &mut Execs) -> BTreeMap<String, Value> {
    artifacts_with_scripts(cmd, |_| {})
}

fn artifacts_with_scripts(cmd: &mut Execs, script: impl FnMut(&Path)) -> BTreeMap<String, Value> {
    collect_artifacts(cmd, script, |_, _| {})
}

fn collect_artifacts(
    cmd: &mut Execs,
    mut script: impl FnMut(&Path),
    mut distinguish: impl FnMut(&Value, &mut String),
) -> BTreeMap<String, Value> {
    let output = cmd.arg("--message-format=json").run();
    let mut result = BTreeMap::new();
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        let message: Value = serde_json::from_str(line).unwrap();
        if message["reason"] == "build-script-executed" {
            script(Path::new(message["out_dir"].as_str().unwrap()));
        } else if message["reason"] == "compiler-artifact" {
            let mut name = message["target"]["name"].as_str().unwrap().to_owned();
            // Different packages commonly share the default script name.
            if message["target"]["kind"][0] == "custom-build" {
                name.push('@');
                name.push_str(message["package_id"].as_str().unwrap());
            }
            distinguish(&message, &mut name);
            assert!(result.insert(name, message).is_none());
        }
    }
    result
}

fn checked(artifact: &Value, fresh: bool) {
    let files = artifact["filenames"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{artifact}");
    assert!(files[0].as_str().unwrap().ends_with(".rmeta"), "{artifact}");
    assert_eq!(artifact["fresh"], fresh, "{artifact}");
}

#[cargo_test]
fn renamed_diamond() {
    Package::new("leaf", "1.0.0")
        .file("src/lib.rs", "pub struct Token;")
        .publish();
    for (name, body) in [
        ("left", "pub fn give() -> leaf::Token { leaf::Token }"),
        ("right", "pub fn take(_: leaf::Token) {}"),
    ] {
        Package::new(name, "1.0.0")
            .edition("2021")
            .dep("leaf", "1")
            .file("src/lib.rs", body)
            .publish();
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "1.0.0"
                edition = "2021"
                [dependencies]
                receiver = { package = "right", version = "1" }
                bridge = { path = "bridge" }
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { receiver::take(bridge::give()); }",
        )
        .file(
            "bridge/Cargo.toml",
            r#"
                [package]
                name = "bridge"
                version = "1.0.0"
                edition = "2021"
                [dependencies]
                left = "1"
            "#,
        )
        .file("bridge/src/lib.rs", "pub use left::give;")
        .build();

    let built = artifacts(&mut reuse(&p, "build"));
    let first = artifacts(&mut reuse(&p, "check"));
    for name in ["leaf", "left", "right"] {
        assert_eq!(first[name]["fresh"], true);
        assert_eq!(first[name]["filenames"], built[name]["filenames"]);
        assert!(
            first[name]["filenames"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f.as_str().unwrap().ends_with(".rlib"))
        );
    }
    for name in ["bridge", "app"] {
        checked(&first[name], false);
    }
    let repeat = artifacts(&mut reuse(&p, "check"));
    assert_eq!(repeat.len(), 5);
    assert!(repeat.values().all(|a| a["fresh"] == true));

    p.change_file("src/main.rs", "fn main() { receiver::take(42); }");
    reuse(&p, "check")
        .with_status(101)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();

    p.change_file("src/main.rs", "fn main() { let _ = bridge::give(); }");
    let edited = artifacts(&mut reuse(&p, "check"));
    checked(&edited["app"], false);
    checked(&edited["bridge"], true);

    let standard = artifacts(&mut ordinary(&p, "check"));
    for name in ["leaf", "left", "right", "bridge", "app"] {
        checked(&standard[name], false);
    }
}

fn chain() -> Project {
    Package::new("base", "1.0.0")
        .file(
            "src/lib.rs",
            r#"
                pub const VALUE: u32 = if option_env!("REUSE_BREAK_BASE").is_some() {
                    panic!("base input changed")
                } else {
                    42
                };
            "#,
        )
        .publish();
    Package::new("middle", "1.0.0")
        .edition("2021")
        .dep("base", "1")
        .file("src/lib.rs", "pub use base::VALUE;")
        .publish();
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "1.0.0"
                edition = "2021"
                [dependencies]
                middle = "1"
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { assert_eq!(middle::VALUE, 42); }",
        )
        .build()
}

fn assert_fallback(cmd: &mut Execs) {
    let outputs = artifacts(cmd);
    for name in ["base", "middle", "app"] {
        checked(&outputs[name], false);
    }
}

#[cargo_test]
fn cold_check_never_builds() {
    let p = chain();
    assert_fallback(&mut reuse(&p, "check"));
    let standard = artifacts(&mut ordinary(&p, "check"));
    for name in ["base", "middle", "app"] {
        checked(&standard[name], true);
    }
}

#[cargo_test]
fn missing_transitive_metadata() {
    let p = chain();
    let built = artifacts(&mut reuse(&p, "build"));
    let base = metadata_path(&built["base"]);
    fs::remove_file(base).unwrap();
    assert_fallback(&mut reuse(&p, "check"));
    assert!(!base.exists());
}

fn metadata_path(artifact: &Value) -> &Path {
    artifact["filenames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .find(|f| f.ends_with(".rmeta"))
        .map(Path::new)
        .unwrap()
}

#[cargo_test]
fn corrupt_metadata_with_unchanged_timestamp() {
    let p = chain();
    let built = artifacts(&mut reuse(&p, "build"));
    let base = metadata_path(&built["base"]);
    let stamp = base.metadata().unwrap().modified().unwrap();
    let mut bytes = fs::read(base).unwrap();
    bytes[0] ^= 1;
    fs::write(base, &bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(base)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    assert_fallback(&mut reuse(&p, "check"));
    assert_eq!(fs::read(base).unwrap(), bytes);
}

#[cargo_test]
fn stale_transitive_environment_reports_error() {
    let p = chain();
    reuse(&p, "build").env_remove("REUSE_BREAK_BASE").run();
    reuse(&p, "check")
        .env("REUSE_BREAK_BASE", "1")
        .with_status(101)
        .with_stderr_contains("[CHECKING] base v1.0.0")
        .with_stderr_contains("error[E0080]: [..]base input changed")
        .run();
}

#[cargo_test]
fn wrapper_falls_back_to_check() {
    let p = chain();
    reuse(&p, "build").run();
    assert_fallback(reuse(&p, "check").env("RUSTC_WRAPPER", crate::utils::tools::echo_wrapper()));
}

#[cargo_test]
fn custom_flags_fall_back_to_check() {
    let p = chain();
    reuse(&p, "build").env("RUSTFLAGS", "--cfg custom").run();
    assert_fallback(reuse(&p, "check").env("RUSTFLAGS", "--cfg custom"));
}

#[cargo_test]
fn unflagged_build_cannot_supply_check() {
    let p = chain();
    ordinary(&p, "build").run();
    // An up-to-date build cannot establish evidence about the original compiler.
    let opted_in = artifacts(&mut reuse(&p, "build"));
    for name in ["base", "middle"] {
        assert_eq!(opted_in[name]["fresh"], true);
    }
    assert_fallback(&mut reuse(&p, "check"));
    let repeated = artifacts(&mut reuse(&p, "check"));
    for name in ["base", "middle", "app"] {
        checked(&repeated[name], true);
    }
}

fn assert_reused(build: &Value, check: &Value) {
    assert_eq!(check["fresh"], true, "build={build}, check={check}");
    assert_eq!(check["filenames"], build["filenames"]);
    assert!(metadata_path(check).is_file());
    assert!(
        check["filenames"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f.as_str().unwrap().ends_with(".rlib"))
    );
}

// Keep the registry libraries in their normal dependency role during
// both builds. Selecting them as primary packages can change their outputs.
fn prime_dependencies(p: &Project, deps: &str) -> BTreeMap<String, Value> {
    p.change_file(
        "Cargo.toml",
        &format!(
            "{}\n[workspace]\nmembers = ['primer']\n",
            p.read_file("Cargo.toml")
        ),
    );
    p.change_file(
        "primer/Cargo.toml",
        &format!("[package]\nname = 'primer'\nversion = '1.0.0'\nedition = '2021'\n[dependencies]\n{deps}\n"),
    );
    p.change_file("primer/src/lib.rs", "");
    let mut cmd = p.cargo("build -p primer");
    cmd.masquerade_as_nightly_cargo(&["check-reuse-build"]);
    artifacts(&mut cmd)
}

fn incomplete_local_build() -> (Project, BTreeMap<String, Value>) {
    for name in ["left", "right", "kept"] {
        Package::new(name, "1.0.0")
            .file("src/lib.rs", "pub const N: usize = 1;")
            .publish();
    }
    Package::new("layer", "1.0.0")
        .edition("2021")
        .dep("left", "1")
        .dep("right", "1")
        .file("src/lib.rs", "pub const N: usize = left::N + right::N;")
        .publish();
    let p = app(
        "layer = '1'\nkept = '1'",
        "fn main() { let _: [(); 3] = [(); layer::N + kept::N]; }",
    );
    // The flagged Build can attest layer and kept, but not its fresh inputs.
    let primed = prime_dependencies(&p, "left = '1'\nright = '1'");
    let built = artifacts(&mut reuse(&p, "build"));
    for name in ["left", "right"] {
        assert_reused(&primed[name], &built[name]);
        assert_no_evidence(&p, "target", name, &format!("lib-{name}"));
    }
    (p, built)
}

#[cargo_test]
fn incomplete_local_build_keeps_independent_library() {
    let (p, built) = incomplete_local_build();
    let snapshot = || {
        built
            .iter()
            .filter(|(name, _)| name.as_str() != "app")
            .flat_map(|(_, artifact)| artifact["filenames"].as_array().unwrap())
            .map(|file| {
                let path = Path::new(file.as_str().unwrap());
                (
                    path.metadata().unwrap().modified().unwrap(),
                    fs::read(path).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let original = snapshot();
    for fresh in [false, true] {
        let mut cmd = reuse(&p, "check");
        cmd.arg("-v")
            .with_stderr_does_not_contain("[COMPILING] [..]");
        if fresh {
            cmd.with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]");
        } else {
            cmd.with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name kept [..]")
                .with_stderr_contains(
                    "[RUNNING] [..]rustc --crate-name layer [..]--emit=dep-info,metadata [..]",
                );
        }
        let selected = artifacts(&mut cmd);
        assert_reused(&built["kept"], &selected["kept"]);
        for name in ["left", "right", "layer", "app"] {
            checked(&selected[name], fresh);
        }
        assert_eq!(original, snapshot());
    }
}

// Ordinary Check can emit a host rlib and target metadata with
// the same crate name. A selected target may instead share the host.
fn helper_artifacts(cmd: &mut Execs) -> BTreeMap<String, Value> {
    collect_artifacts(
        cmd,
        |_| {},
        |artifact, name| {
            if name == "helper" {
                if artifact["filenames"].as_array().unwrap().len() == 1 {
                    name.push_str("@check");
                } else if artifact["features"][0] == "runtime" {
                    name.push_str("@runtime");
                }
            }
        },
    )
}

#[cargo_test]
fn incomplete_local_build_follows_script_dependencies() {
    Package::new("helper", "1.0.0")
        .file("src/lib.rs", "pub const N: usize = 1;")
        .publish();
    Package::new("affected", "1.0.0")
        .edition("2021")
        .build_dep("helper", "1")
        .file("build.rs", "fn main() { assert_eq!(helper::N, 1); }")
        .file("src/lib.rs", "pub const N: usize = 1;")
        .publish();
    Package::new("scripted", "1.0.0")
        .file("build.rs", "fn main() {}")
        .file("src/lib.rs", "pub const N: usize = 1;")
        .publish();
    Package::new("kept", "1.0.0")
        .file("src/lib.rs", "pub const N: usize = 1;")
        .publish();
    let p = app(
        "helper = '1'\naffected = '1'\nscripted = '1'\nkept = '1'",
        "fn main() { let _: [(); 4] = [(); helper::N + affected::N + scripted::N + kept::N]; }",
    );
    // Build shares helper between the script and the application. Returning
    // the runtime copy to Check can change debuginfo for the host copy.
    let primed = prime_dependencies(&p, "helper = '1'");
    let built = helper_artifacts(&mut reuse(&p, "build"));
    assert_reused(&primed["helper"], &built["helper"]);
    assert_no_evidence(&p, "target", "helper", "lib-helper");
    for fresh in [false, true] {
        let selected = helper_artifacts(&mut reuse(&p, "check"));
        for name in ["scripted", "kept"] {
            assert_reused(&built[name], &selected[name]);
        }
        for name in ["helper@check", "affected", "app"] {
            checked(&selected[name], fresh);
        }
    }
}

#[cargo_test]
fn incomplete_local_build_rejects_damaged_dependent() {
    let (p, built) = incomplete_local_build();
    // Even a library that would be excluded on retry must not hide corruption.
    let mut files = p.glob("target/debug/build/layer/*/fingerprint/lib-layer.json");
    let path = files.next().unwrap().unwrap();
    assert!(files.next().is_none());
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(record["check_reuse_build_v1"].is_string());
    for (fresh, bad) in [(false, Value::Null), (true, Value::String("00".repeat(32)))] {
        record["check_reuse_build_v1"] = bad;
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let rejected = artifacts(&mut reuse(&p, "check"));
        for name in built.keys() {
            checked(&rejected[name], fresh);
        }
    }
}

#[cargo_test]
fn wrapped_build_cannot_supply_check() {
    let p = chain();
    reuse(&p, "build")
        .env("RUSTC_WRAPPER", crate::utils::tools::echo_wrapper())
        .run();
    assert_fallback(&mut reuse(&p, "check"));
}

#[cargo_test]
fn ordinary_check_uses_separate_fingerprints() {
    let p = chain();
    let built = artifacts(&mut reuse(&p, "build"));
    let standard = artifacts(&mut ordinary(&p, "check"));
    let selected = artifacts(&mut reuse(&p, "check"));
    for name in ["base", "middle"] {
        checked(&standard[name], false);
        assert_eq!(selected[name]["filenames"], built[name]["filenames"]);
        assert_eq!(selected[name]["fresh"], true);
    }
    checked(&selected["app"], false);
    assert_ne!(selected["app"]["filenames"], standard["app"]["filenames"]);

    let again = artifacts(&mut ordinary(&p, "check"));
    for name in ["base", "middle", "app"] {
        checked(&again[name], true);
        assert_eq!(again[name]["filenames"], standard[name]["filenames"]);
    }
}

#[cargo_test]
fn project_config_cannot_opt_in() {
    let p = chain();
    reuse(&p, "build").run();
    p.change_file(
        ".cargo/config.toml",
        "[unstable]\ncheck-reuse-build = true\n",
    );
    assert_fallback(&mut ordinary(&p, "check"));
}

fn app(deps: &str, main: &str) -> Project {
    project()
        .file(
            "Cargo.toml",
            &format!(
                r#"
                    [package]
                    name = "app"
                    version = "1.0.0"
                    edition = "2021"
                    [dependencies]
                    {deps}
                "#,
            ),
        )
        .file("src/main.rs", main)
        .build()
}

fn assert_no_evidence(p: &Project, target: &str, package: &str, stem: &str) {
    let mut files = p.glob(format!(
        "{target}/debug/build/{package}/*/fingerprint/{stem}.json"
    ));
    let file = files.next().unwrap().unwrap();
    assert!(files.next().is_none());
    let record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert!(record.get("check_reuse_build_v1").is_none(), "{file:?}");
}

#[cfg(target_os = "linux")]
fn vendored_reader(source: &str) -> Project {
    Package::new("reader", "1.0.0")
        .file("src/lib.rs", source)
        .publish();
    let p = app("reader = '1'", "fn main() { let _ = reader::N; }");
    p.change_file("shared/number.rs", "1");
    p.cargo("vendor --respect-source-config").run();
    p.change_file(
        ".cargo/config.toml",
        r#"
            [source.crates-io]
            replace-with = "vendored-sources"
            [source.vendored-sources]
            directory = "vendor"
        "#,
    );
    p
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn vendored_exact_workspace_input_without_script() {
    let p = vendored_reader(r#"pub const N: usize = include!(env!("FOOTER_PATH"));"#);
    let input = p.root().join("shared/number.rs");
    reuse(&p, "build").env("FOOTER_PATH", &input).run();
    cargo_test_support::assert_deps_contains(
        &p,
        "target/debug/build/reader/*/fingerprint/dep-lib-reader",
        &[(2, "shared/number.rs")],
    );
    assert_no_evidence(&p, "target", "reader", "lib-reader");
    let selected = artifacts(reuse(&p, "check").env("FOOTER_PATH", &input));
    checked(&selected["reader"], false);
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn vendored_workspace_input_follows_copied_target() {
    use cargo_test_support::paths::{self, CargoPathExt};

    let p = vendored_reader(r#"pub const N: usize = include!("../../../shared/number.rs");"#);
    let build = |root: &Path| {
        let mut cmd = reuse(&p, "build");
        cmd.cwd(root)
            .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
            .env("CARGO_INCREMENTAL", "0");
        cmd
    };
    build(&p.root()).run();
    assert_no_evidence(&p, "target", "reader", "lib-reader");

    // Keep the original workspace intact. An absolute dependency would
    // still exist there and miss edits made only in the copy.
    let copy = paths::root().join("copy");
    for src in p.root().ls_r() {
        let dst = copy.join(src.strip_prefix(p.root()).unwrap());
        if src.is_dir() {
            fs::create_dir_all(dst).unwrap();
        } else {
            fs::copy(&src, &dst).unwrap();
            fs::File::open(dst)
                .unwrap()
                .set_modified(src.metadata().unwrap().modified().unwrap())
                .unwrap();
        }
    }
    let moved = artifacts(&mut build(&copy));
    assert_eq!(moved["reader"]["fresh"], true);
    let input = copy.join("shared/number.rs");
    fs::write(&input, r#"compile_error!("copied workspace input")"#).unwrap();
    input.move_into_the_future();
    build(&copy)
        .with_status(101)
        .with_stderr_contains("[COMPILING] reader v1.0.0")
        .with_stderr_contains("[ERROR] copied workspace input")
        .run();
    cargo_test_support::assert_deps_contains(
        &p,
        "target/debug/build/reader/*/fingerprint/dep-lib-reader",
        &[(2, "*shared/number.rs")],
    );
}

#[cargo_test]
fn registry_selection_changes_the_primary_package_environment() {
    Package::new("selected", "1.0.0")
        .file(
            "src/lib.rs",
            r#"pub const N: usize = option_env!("CARGO_PRIMARY_PACKAGE").is_some() as usize;"#,
        )
        .publish();
    let p = app(
        "selected = '1'",
        "fn main() { let _: [(); 0] = [(); selected::N]; }",
    );
    p.cargo("build -p selected -Zcheck-reuse-build")
        .masquerade_as_nightly_cargo(&["check-reuse-build"])
        .env_remove("CARGO_PRIMARY_PACKAGE")
        .run();
    assert_no_evidence(&p, "target", "selected", "lib-selected");
    let selected = artifacts(reuse(&p, "check").env_remove("CARGO_PRIMARY_PACKAGE"));
    checked(&selected["selected"], false);
    checked(&selected["app"], false);
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn inherited_library_path_can_be_a_compiler_input() {
    Package::new("reader", "1.0.0")
        .file(
            "src/lib.rs",
            r#"
                const PATH: &[u8] = env!("LD_LIBRARY_PATH").as_bytes();
                pub const N: usize = matches!(PATH.last(), Some(b'@')) as usize;
            "#,
        )
        .publish();
    let p = app(
        "reader = '1'",
        "fn main() { let _: [(); 1] = [(); reader::N]; }",
    );
    // Both invocations construct a library search path for rustc. Only the
    // first one inherits a final component ending in the marker.
    let mut paths = std::env::split_paths(&std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default())
        .collect::<Vec<_>>();
    paths.push(p.root().join("marker@"));
    reuse(&p, "build")
        .env("LD_LIBRARY_PATH", std::env::join_paths(&paths).unwrap())
        .run();
    assert_no_evidence(&p, "target", "reader", "lib-reader");
    p.change_file(
        "src/main.rs",
        "fn main() { let _: [(); 0] = [(); reader::N]; }",
    );
    paths.push(p.root().join("ordinary"));
    let selected =
        artifacts(reuse(&p, "check").env("LD_LIBRARY_PATH", std::env::join_paths(paths).unwrap()));
    checked(&selected["reader"], false);
    checked(&selected["app"], false);
}

#[cargo_test]
fn relocated_registry_package_observes_its_current_directory() {
    use cargo_test_support::paths;
    Package::new("located", "1.0.0")
        .file(
            "src/lib.rs",
            r#"pub const N: usize = env!("CARGO_MANIFEST_DIR").len() + env!("CARGO_MANIFEST_PATH").len();"#,
        )
        .publish();
    let p = app("located = '1'", "fn main() { let _ = located::N; }");
    let built = artifacts(&mut reuse(&p, "build"));
    let original = Path::new(built["located"]["manifest_path"].as_str().unwrap());
    let home = p.root().join("relocated-cargo-home");
    fs::create_dir(&home).unwrap();
    fs::copy(
        paths::cargo_home().join("config.toml"),
        home.join("config.toml"),
    )
    .unwrap();
    let relocated = home.join(original.strip_prefix(paths::cargo_home()).unwrap());
    let length = relocated.as_os_str().len() + relocated.parent().unwrap().as_os_str().len();
    p.change_file(
        "src/main.rs",
        &format!("fn main() {{ let _: [(); {length}] = [(); located::N]; }}"),
    );
    let selected = artifacts(reuse(&p, "check").env("CARGO_HOME", &home));
    assert_eq!(
        Path::new(selected["located"]["manifest_path"].as_str().unwrap()),
        relocated
    );
    checked(&selected["located"], false);
    checked(&selected["app"], false);
}

#[cargo_test]
fn relocated_target_preserves_current_script_output_path() {
    Package::new("scripted", "1.0.0")
        .file("build.rs", "fn main() {}")
        .file(
            "src/lib.rs",
            r#"pub const N: usize = env!("OUT_DIR").len();"#,
        )
        .publish();
    let p = app("scripted = '1'", "fn main() { let _ = scripted::N; }");
    let mut original = None;
    artifacts_with_scripts(&mut reuse(&p, "build"), |dir| {
        original = Some(dir.to_owned());
    });
    let old = p.root().join("target");
    let new = p.root().join("relocated-target");
    fs::rename(&old, &new).unwrap();
    let expected = new.join(original.unwrap().strip_prefix(old).unwrap());
    let length = expected.as_os_str().len();
    p.change_file(
        "src/main.rs",
        &format!("fn main() {{ let _: [(); {length}] = [(); scripted::N]; }}"),
    );
    let selected =
        artifacts_with_scripts(reuse(&p, "check").arg("--target-dir").arg(&new), |dir| {
            assert_eq!(dir, expected);
        });
    checked(&selected["scripted"], false);
    checked(&selected["app"], false);
}

#[cargo_test]
fn large_local_script_log_can_still_supply_check() {
    Package::new("scripted", "1.0.0")
        .file(
            "build.rs",
            r#"fn main() { eprint!("{}", "x".repeat((4 << 20) + 1)); }"#,
        )
        .file("src/lib.rs", "pub fn call() {}")
        .publish();
    let p = app("scripted = '1'", "fn main() { scripted::call(); }");
    let built = artifacts(&mut reuse(&p, "build"));
    let selected = artifacts(&mut reuse(&p, "check"));
    assert_eq!(selected["scripted"]["fresh"], true);
    assert_eq!(
        selected["scripted"]["filenames"],
        built["scripted"]["filenames"]
    );
    checked(&selected["app"], false);
}

fn replace_digit(input: &Path, digit: &[u8; 1]) {
    let stamp = input.metadata().unwrap().modified().unwrap();
    assert_eq!(input.metadata().unwrap().len(), 1);
    fs::write(input, digit).unwrap();
    fs::File::options()
        .write(true)
        .open(input)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    assert_eq!(input.metadata().unwrap().modified().unwrap(), stamp);
}

fn external_input(command: fn(&Project, &str) -> Execs) {
    Package::new("reader", "1.0.0")
        .file(
            "src/lib.rs",
            r#"pub const N: usize = include!(env!("FOOTER_PATH"));"#,
        )
        .publish();
    let p = app(
        "reader = '1'",
        "fn main() { let _: [(); 1] = [(); reader::N]; }",
    );

    // Give each first Check its own Build and input, including when both
    // targets share a cache. Only the guarded Check may substitute Build.
    for target in ["control", "guarded"] {
        let input = p.root().join(format!("{target}.rs"));
        fs::write(&input, b"1").unwrap();
        let run = |verb| {
            let mut cmd = command(&p, verb);
            cmd.args(&["--target-dir", target])
                .env("FOOTER_PATH", &input);
            cmd
        };
        run("build").arg("-Zcheck-reuse-build").run();
        replace_digit(&input, b"2");
        let mut check = run("check");
        if target == "guarded" {
            check.arg("-Zcheck-reuse-build");
        }
        check
            .with_status(101)
            .with_stderr_contains("[CHECKING] reader v1.0.0")
            .with_stderr_contains("error[E0308]: mismatched types")
            .run();
    }
}

#[cargo_test]
fn external_input_without_script() {
    external_input(ordinary);
}

#[cargo_test]
fn local_generated_input_with_unchanged_timestamp() {
    Package::new("scripted", "1.0.0")
        .file(
            "build.rs",
            r#"fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("number file.rs"), "1").unwrap();
            }"#,
        )
        .file(
            "src/lib.rs",
            r#"pub const N: usize = include!(concat!(env!("OUT_DIR"), "/number file.rs"))
                + include_bytes!(concat!(env!("OUT_DIR"), "/number file.rs"))[0] as usize;"#,
        )
        .publish();
    let p = app(
        "scripted = '1'",
        "fn main() { let _: [(); 50] = [(); scripted::N]; }",
    );

    // Start both checks with only Build artifacts. An earlier ordinary Check
    // could itself be fresh under the default mtime policy.
    for (target, mut check) in [
        ("control", ordinary(&p, "check")),
        ("guarded", reuse(&p, "check")),
    ] {
        let mut input = None;
        let built =
            artifacts_with_scripts(reuse(&p, "build").args(&["--target-dir", target]), |out| {
                assert!(input.replace(out.join("number file.rs")).is_none())
            });
        let input = input.unwrap();
        assert_eq!(fs::read(&input).unwrap(), b"1");
        replace_digit(&input, b"2");
        check
            .args(&["--target-dir", target])
            .with_status(101)
            .with_stderr_contains("[CHECKING] scripted v1.0.0")
            .with_stderr_contains("error[E0308]: mismatched types")
            .run();
        assert_eq!(fs::read(&input).unwrap(), b"2");

        if target == "guarded" {
            replace_digit(&input, b"1");
            let selected = artifacts(reuse(&p, "check").args(&["--target-dir", target]));
            assert_eq!(selected["scripted"]["fresh"], true);
            assert_eq!(
                selected["scripted"]["filenames"],
                built["scripted"]["filenames"]
            );
        }
    }
}

#[cfg(unix)]
#[cargo_test]
fn local_generated_link_into_registry_requires_check() {
    Package::new("scripted", "1.0.0")
        .file("number.rs", "1")
        .file(
            "build.rs",
            r#"fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                let source = std::env::current_dir().unwrap().join("number.rs");
                std::os::unix::fs::symlink(source, out.join("alias.rs")).unwrap();
            }"#,
        )
        .file(
            "src/lib.rs",
            r#"pub const N: usize = include!(concat!(env!("OUT_DIR"), "/alias.rs"));"#,
        )
        .publish();
    let p = app(
        "scripted = '1'",
        "fn main() { let _: [(); 1] = [(); scripted::N]; }",
    );
    let mut alias = None;
    artifacts_with_scripts(&mut reuse(&p, "build"), |out| {
        assert!(alias.replace(out.join("alias.rs")).is_none());
    });
    // The canonical registry path is absent from the translated dep-info.
    // Replacing the original name must not silently preserve the old value.
    let alias = alias.unwrap();
    assert!(alias.is_symlink());
    fs::remove_file(&alias).unwrap();
    fs::write(alias, b"2").unwrap();
    reuse(&p, "check")
        .with_status(101)
        .with_stderr_contains("[CHECKING] scripted v1.0.0")
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn local_generated_aliases_to_script_output() {
    // Both links resolve to a regular file under the owner's OUT_DIR.
    // Neither resolution proves that the original input will stay there.
    for (name, root) in [("internal", "OUT_DIR"), ("incoming", "CARGO_MANIFEST_DIR")] {
        Package::new(name, "1.0.0")
            .file(
                "build.rs",
                &format!(
                    r#"fn main() {{
                    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                    let file = out.join("number.rs");
                    std::fs::write(&file, "1").unwrap();
                    let root = std::path::PathBuf::from(std::env::var_os("{root}").unwrap());
                    std::os::unix::fs::symlink(file, root.join("alias.rs")).unwrap();
                }}"#
                ),
            )
            .file(
                "src/lib.rs",
                &format!(r#"pub const N: usize = include!(concat!(env!("{root}"), "/alias.rs"));"#),
            )
            .publish();
    }
    let p = app("internal = '1'\nincoming = '1'", "fn main() {}");
    reuse(&p, "build").run();
    for name in ["internal", "incoming"] {
        assert_no_evidence(&p, "target", name, &format!("lib-{name}"));
    }
}

#[cargo_test]
fn local_generated_input_from_another_package() {
    // The generator reads only macro.rs. The unscripted consumer is the
    // only library whose dep-info mentions the generated number.
    Package::new("generator", "1.0.0")
        .file("build.rs", r##"fn main() {
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            let input = out.join("number.rs");
            std::fs::write(&input, "1").unwrap();
            let source = format!("#[macro_export] macro_rules! number {{ () => {{ include!({:?}) }} }}", input);
            std::fs::write(out.join("macro.rs"), source).unwrap();
        }"##)
        .file("src/lib.rs", r#"include!(concat!(env!("OUT_DIR"), "/macro.rs"));"#)
        .publish();
    Package::new("reader", "1.0.0")
        .edition("2021")
        .dep("generator", "1")
        .file("src/lib.rs", "pub const N: usize = generator::number!();")
        .publish();
    let p = app(
        "reader = '1'",
        "fn main() { let _: [(); 1] = [(); reader::N]; }",
    );
    artifacts_with_scripts(&mut reuse(&p, "build"), |out| {
        replace_digit(&out.join("number.rs"), b"2");
    });
    reuse(&p, "check")
        .with_status(101)
        .with_stderr_contains("[CHECKING] reader v1.0.0")
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
}

#[cargo_test]
fn local_generated_registry_inside_target() {
    Package::new("scripted", "1.0.0")
        .file("build.rs", "fn main() {}")
        .file("src/lib.rs", "pub fn call() {}")
        .publish();
    let p = app("scripted = '1'", "fn main() { scripted::call(); }");
    let home = p.build_dir().join("cargo-home");
    fs::create_dir_all(&home).unwrap();
    fs::copy(
        cargo_test_support::paths::cargo_home().join("config.toml"),
        home.join("config.toml"),
    )
    .unwrap();
    let run = |verb| artifacts(reuse(&p, verb).env("CARGO_HOME", &home));
    let built = run("build");
    assert!(Path::new(built["scripted"]["manifest_path"].as_str().unwrap()).starts_with(&home));
    let selected = run("check");
    assert_eq!(selected["scripted"]["fresh"], true);
    assert_eq!(
        selected["scripted"]["filenames"],
        built["scripted"]["filenames"]
    );
}

#[cfg(unix)]
#[cargo_test]
fn local_generated_replaced_parent_under_linked_target() {
    use std::os::unix::fs::symlink;
    Package::new("scripted", "1.0.0")
        .file(
            "build.rs",
            r#"fn main() {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::create_dir(out.join("nested")).unwrap();
                std::fs::write(out.join("nested/number.rs"), "1").unwrap();
            }"#,
        )
        .file(
            "src/lib.rs",
            r#"pub const N: usize = include!(concat!(env!("OUT_DIR"), "/nested/number.rs"));"#,
        )
        .publish();
    let p = app("scripted = '1'", "fn main() { let _ = scripted::N; }");
    fs::create_dir(p.root().join("real")).unwrap();
    symlink("real", p.build_dir()).unwrap();
    let mut output = None;
    let built = artifacts_with_scripts(&mut reuse(&p, "build"), |out| {
        output = Some(out.to_owned());
    });
    let selected = artifacts(&mut reuse(&p, "check"));
    assert_eq!(selected["scripted"]["fresh"], true);
    assert_eq!(
        selected["scripted"]["filenames"],
        built["scripted"]["filenames"]
    );

    // Keep the same file and bytes, changing only how its parent resolves.
    let out = output.unwrap();
    fs::rename(out.join("nested"), out.join("moved")).unwrap();
    symlink("moved", out.join("nested")).unwrap();
    let fallback = artifacts(&mut reuse(&p, "check"));
    checked(&fallback["scripted"], false);
}

#[cargo_test]
fn changed_local_script_directives_require_check() {
    Package::new("scripted", "1.0.0")
        .file(
            "build.rs",
            r#"fn main() { println!("cargo:rustc-env=SNAPSHOT=A"); }"#,
        )
        .file(
            "src/lib.rs",
            r#"pub const N: usize = env!("SNAPSHOT").as_bytes()[0] as usize;"#,
        )
        .publish();
    let p = app(
        "scripted = '1'",
        "fn main() { let _: [(); 65] = [(); scripted::N]; }",
    );
    reuse(&p, "build").run();
    let mut runs = p.glob("target/debug/build/scripted/*/run/stdout");
    let stdout = runs.next().unwrap().unwrap();
    assert!(runs.next().is_none());
    let stamp = fs::metadata(&stdout).unwrap().modified().unwrap();
    let bytes = fs::read(&stdout).unwrap();
    assert_eq!(bytes, b"cargo:rustc-env=SNAPSHOT=A\n");
    fs::write(&stdout, b"cargo:rustc-env=SNAPSHOT=B\n").unwrap();
    fs::File::options()
        .write(true)
        .open(stdout)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    p.change_file(
        "src/main.rs",
        "fn main() { let _: [(); 66] = [(); scripted::N]; }",
    );
    let selected = artifacts(&mut reuse(&p, "check"));
    checked(&selected["scripted"], false);
    checked(&selected["app"], false);
}

#[cargo_test]
fn registry_unused_externs_and_local_script() {
    // Cargo consumes the unused extern report without showing it to users.
    Package::new("unused", "1.0.0").publish();
    Package::new("library", "1.0.0")
        .edition("2021")
        .dep("unused", "1")
        .file("src/lib.rs", "pub fn call() {}")
        .publish();
    let p = app("library = '1'", "fn main() { library::call(); }");
    p.change_file("build.rs", "fn main() {}");
    let built = artifacts(&mut reuse(&p, "build"));
    let first = artifacts(&mut reuse(&p, "check"));
    for name in ["library", "unused"] {
        assert_eq!(first[name]["fresh"], true);
        assert_eq!(first[name]["filenames"], built[name]["filenames"]);
    }
    p.change_file(
        "build.rs",
        "fn main() { println!(\"cargo:rustc-env=APP_ONLY=1\"); }",
    );
    reuse(&p, "check").run();
    let next = artifacts(&mut reuse(&p, "check"));
    assert_eq!(next["library"]["fresh"], true);
    assert_eq!(next["library"]["filenames"], built["library"]["filenames"]);
    let repeat = artifacts(&mut reuse(&p, "check"));
    assert!(repeat.values().all(|a| a["fresh"] == true));
}

#[cargo_test]
fn registry_script_environment_changes() {
    Package::new("scripted", "1.0.0")
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo:rerun-if-env-changed=REUSE_SIZE");
                    println!("cargo:rustc-env=SIZE={}", std::env::var("REUSE_SIZE").unwrap());
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"pub const SIZE: usize = env!("SIZE").len();"#,
        )
        .publish();
    let p = app(
        "scripted = '1'",
        "fn main() { let _: [(); 1] = [(); scripted::SIZE]; }",
    );
    let built = artifacts(reuse(&p, "build").env("REUSE_SIZE", "x"));
    let first = artifacts(reuse(&p, "check").env("REUSE_SIZE", "x"));
    assert_eq!(first["scripted"]["fresh"], true);
    assert_eq!(
        first["scripted"]["filenames"],
        built["scripted"]["filenames"]
    );

    p.change_file(
        "src/main.rs",
        "fn main() { let _: [(); 2] = [(); scripted::SIZE]; }",
    );
    let changed = artifacts(reuse(&p, "check").env("REUSE_SIZE", "xx"));
    checked(&changed["scripted"], false);
    checked(&changed["app"], false);
}

#[cargo_test]
fn fresh_local_scripts_can_have_multiple_runs() {
    let script = |key: &str| {
        format!(
            r#"fn main() {{
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                let file = out.join("{key}");
                std::fs::write(&file, "x").unwrap();
                println!("cargo:rustc-env={key}={{}}", file.display());
            }}"#
        )
    };
    Package::new("scripted", "1.0.0")
        .file(
            "Cargo.toml",
            r#"
                cargo-features = ["multiple-build-scripts"]
                [package]
                name = "scripted"
                version = "1.0.0"
                edition = "2021"
                build = ["first.rs", "second.rs"]
            "#,
        )
        .file("first.rs", &script("FIRST"))
        .file("second.rs", &script("SECOND"))
        .file(
            "src/lib.rs",
            r#"pub const VALUE: &str = concat!(include_str!(env!("FIRST")), include_str!(env!("SECOND")));"#,
        )
        .publish();
    let p = app(
        "scripted = '1'",
        "fn main() { let _: [(); 2] = [(); scripted::VALUE.len()]; }",
    );
    let run = |verb| {
        artifacts(
            reuse(&p, verb)
                .masquerade_as_nightly_cargo(&["check-reuse-build", "multiple-build-scripts"]),
        )
    };
    let built = run("build");
    let selected = run("check");
    assert_eq!(selected["scripted"]["fresh"], true);
    assert_eq!(
        selected["scripted"]["filenames"],
        built["scripted"]["filenames"]
    );
    checked(&selected["app"], false);
}

#[cargo_test]
fn proc_macro_shares_a_normal_dependency() {
    Package::new("shared", "1.0.0")
        .file("src/lib.rs", "pub const N: usize = 1;")
        .publish();
    Package::new("make", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .dep("shared", "1")
        .file(
            "src/lib.rs",
            r#"
                extern crate proc_macro;
                use proc_macro::TokenStream;
                #[proc_macro]
                pub fn size(_: TokenStream) -> TokenStream {
                    (shared::N + usize::from(option_env!("REUSE_EXTRA").is_some()))
                        .to_string().parse().unwrap()
                }
            "#,
        )
        .publish();
    let p = app(
        "shared = '1'\nmake = '1'",
        "fn main() { let _: [(); shared::N] = [(); make::size!()]; }",
    );
    let built = artifacts(reuse(&p, "build").env_remove("REUSE_EXTRA"));
    let first = artifacts(reuse(&p, "check").env_remove("REUSE_EXTRA"));
    for name in ["make", "shared"] {
        assert_eq!(first[name]["fresh"], true);
        assert_eq!(first[name]["filenames"], built[name]["filenames"]);
    }
    checked(&first["app"], false);

    // Only the application uses this macro. It must be recompiled, while
    // the shared library can still serve both the macro and the application.
    p.change_file(
        "src/main.rs",
        "fn main() { let _: [(); shared::N + 1] = [(); make::size!()]; }",
    );
    let changed = artifacts(reuse(&p, "check").env("REUSE_EXTRA", "1"));
    assert_eq!(changed["make"]["fresh"], false);
    assert_eq!(changed["shared"]["fresh"], true);
    assert_eq!(changed["shared"]["filenames"], built["shared"]["filenames"]);
    checked(&changed["app"], false);
    let next = artifacts(reuse(&p, "check").env("REUSE_EXTRA", "1"));
    assert!(next.values().all(|a| a["fresh"] == true));
}

fn publish_mode_macro() {
    Package::new("mode", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r##"
                extern crate proc_macro;
                #[proc_macro]
                pub fn require_link(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    let linking = std::env::args_os().any(|arg| arg.to_str().is_some_and(|s|
                        s.strip_prefix("--emit=").is_some_and(|kinds|
                            kinds.split(',').any(|kind| kind == "link"))));
                    if linking { "1" } else { r#"compile_error!("mode-dependent expansion")"# }
                        .parse().unwrap()
                }
            "##,
        )
        .publish();
}

fn mode_dependent_macro() -> Project {
    publish_mode_macro();
    Package::new("consumer", "1.0.0")
        .edition("2021")
        .dep("mode", "1")
        .file("src/lib.rs", "pub const N: usize = mode::require_link!();")
        .publish();
    app(
        "consumer = '1'",
        "fn main() { let _: [(); 1] = [(); consumer::N]; }",
    )
}

#[cargo_test]
fn check_cannot_skip_mode_dependent_macro_expansion() {
    let p = mode_dependent_macro();
    reuse(&p, "build").run();
    reuse(&p, "check")
        .with_status(101)
        .with_stderr_contains("[ERROR] mode-dependent expansion")
        .run();
}

#[cargo_test]
fn build_script_macro_does_not_disqualify_the_library() {
    publish_mode_macro();
    Package::new("scripted", "1.0.0")
        .edition("2021")
        .build_dep("mode", "1")
        .file(
            "build.rs",
            "fn main() { let _: usize = mode::require_link!(); }",
        )
        .file("src/lib.rs", "pub const N: usize = 1;")
        .publish();
    let p = app(
        "scripted = '1'",
        "fn main() { let _: [(); 1] = [(); scripted::N]; }",
    );
    let built = artifacts(&mut reuse(&p, "build"));
    let first = artifacts(&mut reuse(&p, "check"));
    assert_reused(&built["scripted"], &first["scripted"]);
}

#[cargo_test]
fn macro_consumers_and_dependents_stay_in_check_mode() {
    Package::new("make", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
                extern crate proc_macro;
                #[proc_macro]
                pub fn size(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    env!("REUSE_SIZE").parse().unwrap()
                }
            "#,
        )
        .publish();
    Package::new("consumer", "1.0.0")
        .edition("2021")
        .dep("make", "1")
        .file("src/lib.rs", "pub const N: usize = make::size!();")
        .publish();
    Package::new("wrapper", "1.0.0")
        .edition("2021")
        .dep("consumer", "1")
        .file("src/lib.rs", "pub use consumer::N;")
        .publish();
    Package::new("base", "1.0.0")
        .file("src/lib.rs", "pub const OFFSET: usize = 0;")
        .publish();
    let p = app(
        "wrapper = '1'\nbase = '1'",
        "fn main() { let _: [(); 1] = [(); wrapper::N + base::OFFSET]; }",
    );
    let built = artifacts(reuse(&p, "build").env("REUSE_SIZE", "1"));
    assert_no_evidence(&p, "target", "consumer", "lib-consumer");
    assert_no_evidence(&p, "target", "wrapper", "lib-wrapper");
    let first = artifacts(reuse(&p, "check").env("REUSE_SIZE", "1"));
    for name in ["make", "base"] {
        assert_eq!(first[name]["fresh"], true);
        assert_eq!(first[name]["filenames"], built[name]["filenames"]);
    }
    for name in ["consumer", "wrapper", "app"] {
        checked(&first[name], false);
    }
    p.change_file(
        "src/main.rs",
        "fn main() { let _: [(); 2] = [(); wrapper::N + base::OFFSET]; }",
    );
    let changed = artifacts(reuse(&p, "check").env("REUSE_SIZE", "2"));
    assert_eq!(changed["make"]["fresh"], false);
    assert_eq!(changed["base"]["filenames"], built["base"]["filenames"]);
    for name in ["consumer", "wrapper", "app"] {
        checked(&changed[name], false);
    }
}

#[cargo_test]
fn library_root() {
    let p = chain();
    p.change_file("src/lib.rs", "pub use middle::VALUE;");
    let selected = |verb| {
        let mut cmd = p.cargo(verb);
        cmd.masquerade_as_nightly_cargo(&["check-reuse-build"]);
        cmd.args(&["--lib", "-Zcheck-reuse-build"]);
        artifacts(&mut cmd)
    };
    let built = selected("build");
    let first = selected("check");
    for name in ["base", "middle"] {
        assert_eq!(first[name]["fresh"], true);
        assert_eq!(first[name]["filenames"], built[name]["filenames"]);
    }
    checked(&first["app"], false);
    let repeat = selected("check");
    assert!(repeat.values().all(|a| a["fresh"] == true));
}

#[cargo_test]
fn shared_dependency_across_roots() {
    Package::new("common", "1.0.0")
        .file("src/lib.rs", "pub struct Token;")
        .publish();
    let p = app("common = '1'", "fn main() { app::take(common::Token); }");
    p.change_file("src/lib.rs", "pub fn take(_: common::Token) {}");
    p.change_file(
        "src/bin/second.rs",
        "fn main() { app::take(common::Token); }",
    );
    let selected = |verb| {
        let mut cmd = p.cargo(verb);
        cmd.masquerade_as_nightly_cargo(&["check-reuse-build"]);
        cmd.arg("-Zcheck-reuse-build");
        cmd
    };
    selected("build").run();
    selected("check")
        .with_stderr_does_not_contain("[CHECKING] common [..]")
        .with_stderr_contains("[CHECKING] app [..]")
        .run();
    selected("check")
        .with_stderr_does_not_contain("[CHECKING] [..]")
        .run();
    p.cargo("check")
        .masquerade_as_nightly_cargo(&["check-reuse-build"])
        .with_stderr_contains("[CHECKING] common [..]")
        .run();
}

#[cargo_test]
fn registry_future_incompatibility_is_reported() {
    // A real future-incompatibility lint keeps the rustflags eligibility
    // check active. Passing -Zfuture-incompat-test would itself force fallback.
    Package::new("legacy", "1.0.0")
        .file("src/lib.rs", "pub fn old<T = u8>() {}")
        .publish();
    let p = app("legacy = '1'", "fn main() { legacy::old::<u8>(); }");
    reuse(&p, "build").run();
    reuse(&p, "check")
        .with_stderr_contains("[CHECKING] legacy v1.0.0")
        .with_stderr_contains(
            "[WARNING] [..]will be rejected by a future version of Rust: legacy v1.0.0",
        )
        .run();
}

mod shared_cache {
    use super::*;
    use cargo_test_support::paths::{self, CargoPathExt};

    const REUSE: &str = "-Zcheck-reuse-build";
    const APP_SUBMITTED: &str = r#"[..]"package":"app"[..]"publication":"submitted"[..]"#;
    const APP_INSTALLED: &str = r#"[..]"outcome":"installed"[..]"package":"app"[..]"#;
    const BASE_COMPILED: &str = r#"[..]"outcome":"miss"[..]"package":"base"[..]"#;
    const BASE_INSTALLED: &str = r#"[..]"outcome":"installed"[..]"package":"base"[..]"#;

    fn cached(p: &Project, command: &str) -> Execs {
        let mut cmd = ordinary(p, command);
        cmd.masquerade_as_nightly_cargo(&["build-cache", "check-reuse-build", "virtual-paths"])
            .arg("-Zbuild-cache")
            .env_remove("REUSE_BREAK_BASE")
            .env("CARGO_LOG", "cargo::build_cache_report=debug");
        cmd
    }

    #[cargo_test]
    fn external_input_without_script() {
        external_input(cached);
    }

    #[cargo_test]
    fn local_build_preserves_both_check_identities() {
        let p = chain();
        let built = artifacts(
            cached(&p, "build")
                .arg(REUSE)
                .with_stderr_contains(BASE_COMPILED),
        );
        let ordinary = artifacts(&mut cached(&p, "check"));
        let selected = artifacts(cached(&p, "check").arg(REUSE));
        for name in ["base", "middle"] {
            checked(&ordinary[name], false);
            assert_reused(&built[name], &selected[name]);
        }
        checked(&selected["app"], false);
        assert_ne!(selected["app"]["filenames"], ordinary["app"]["filenames"]);

        for (repeat, expected) in [
            (artifacts(&mut cached(&p, "check")), ordinary),
            (artifacts(cached(&p, "check").arg(REUSE)), selected),
        ] {
            for name in ["base", "middle", "app"] {
                assert_eq!(repeat[name]["fresh"], true);
                assert_eq!(repeat[name]["filenames"], expected[name]["filenames"]);
            }
        }
    }

    #[cargo_test]
    fn unselected_producer_cannot_be_certified_by_a_fresh_build() {
        let p = chain();
        cached(&p, "build")
            .with_stderr_contains(BASE_COMPILED)
            .run();
        let fresh = artifacts(cached(&p, "build").arg(REUSE));
        assert_eq!(fresh["base"]["fresh"], true);
        assert_fallback(cached(&p, "check").arg(REUSE));
    }

    #[cfg(target_os = "linux")]
    #[cargo_test]
    fn restored_local_build_supplies_check() {
        Package::new("base", "1.0.0").publish();
        // Keep a real unused-extern report and a tracked environment input
        // alongside a source file with a space in its name.
        Package::new("middle", "1.0.0")
            .edition("2021")
            .dep("base", "1")
            .file("src/lib.rs", r#"include!("two words.rs");"#)
            .file(
                "src/two words.rs",
                r#"pub const VALUE: bool = option_env!("REUSE_BREAK_BASE").is_some();"#,
            )
            .publish();
        let p = app("middle = '1'", "fn main() { assert!(!middle::VALUE); }");
        let seed = artifacts(
            cached(&p, "build")
                .arg(REUSE)
                .args(&["--target-dir", "seed"])
                .with_stderr_contains(BASE_COMPILED)
                .with_stderr_contains(r#"[..]"outcome":"miss"[..]"package":"middle"[..]"#),
        );
        let inputs = |lib: &Value| {
            let dir = metadata_path(lib)
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("fingerprint");
            let dep = fs::read(dir.join("dep-lib-middle")).unwrap();
            let report = fs::read(dir.join("output-lib-middle")).unwrap();
            (dep, report)
        };
        let (dep, messages) = inputs(&seed["middle"]);
        assert!(String::from_utf8_lossy(&dep).contains("REUSE_BREAK_BASE"));
        let report: Value = serde_json::from_slice(&messages).unwrap();
        assert_eq!(report["unused_extern_names"], serde_json::json!(["base"]));
        p.root().join("seed").rm_rf();
        let built = artifacts(
            cached(&p, "build")
                .arg(REUSE)
                .with_stderr_contains(BASE_INSTALLED)
                .with_stderr_contains(r#"[..]"outcome":"installed"[..]"package":"middle"[..]"#),
        );
        assert_eq!(inputs(&built["middle"]), (dep, messages));
        let selected = artifacts(cached(&p, "check").arg(REUSE));
        for name in ["base", "middle"] {
            assert_reused(&built[name], &selected[name]);
        }
        checked(&selected["app"], false);
        reject_modified_archive(&p, &built["base"]);
    }

    #[cfg(target_os = "linux")]
    #[cargo_test]
    fn restored_local_build_with_writable_provider() {
        provider_restore(false);
    }

    #[cfg(target_os = "linux")]
    #[cargo_test]
    fn restored_local_build_with_read_only_provider() {
        provider_restore(true);
    }

    #[cfg(target_os = "linux")]
    fn provider_restore(read_only: bool) {
        let p = chain();
        let shared = paths::root().join("shared");
        fs::create_dir(&shared).unwrap();
        let _guard = read_only.then(|| paths::ReadOnly::new(&shared));
        if read_only && fs::create_dir(shared.join("probe")).is_ok() {
            // Privileged users can bypass the directory's read-only mode.
            return;
        }
        let command = |action| {
            let mut cmd = cached(&p, action);
            cmd.arg(REUSE)
                .env("CARGO_STORAGE_DIR", &shared)
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all");
            if !read_only {
                cmd.args(&["--config", "storage.build-cache-wait=15"]);
            }
            cmd
        };
        // Both publications update the local index. Only one can queue an upload.
        let publication = if read_only {
            r#"[..]"package":"base"[..]"publication":"queue-error"[..]"#
        } else {
            r#"[..]"package":"base"[..]"publication":"submitted"[..]"#
        };
        command("build")
            .args(&["--target-dir", "seed"])
            .with_stderr_contains(publication)
            .run();
        check_restored_chain(command("build"), command("check"));
    }

    #[cfg(target_os = "linux")]
    #[cargo_test]
    fn restored_trimmed_virtual_dependency_chain() {
        if !crate::virtual_paths::supported() {
            return;
        }
        let p = chain();
        let command = |action| {
            let mut cmd = cached(&p, action);
            cmd.args(&[REUSE, "-Zvirtual-paths"])
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all");
            cmd
        };
        command("build")
            .args(&["--target-dir", "seed"])
            .with_stderr_contains(BASE_COMPILED)
            .run();
        // The trimmed dependency adds a negative remap probe to middle.
        check_restored_chain(command("build"), command("check"));
    }

    #[cfg(target_os = "linux")]
    fn check_restored_chain(mut build: Execs, mut check: Execs) {
        let built = artifacts(
            build
                .with_stderr_contains(BASE_INSTALLED)
                .with_stderr_contains(r#"[..]"outcome":"installed"[..]"package":"middle"[..]"#),
        );
        let selected = artifacts(&mut check);
        for name in ["base", "middle"] {
            assert_reused(&built[name], &selected[name]);
        }
        checked(&selected["app"], false);
    }

    #[cfg(target_os = "linux")]
    #[cargo_test]
    fn restored_build_requires_intact_local_evidence() {
        Package::new("base", "1.0.0")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let p = app("base = '1'", "fn main() { base::call(); }");
        let command = |action, target: &str| {
            let mut cmd = cached(&p, action);
            cmd.arg(REUSE).args(&["--target-dir", target]);
            cmd
        };
        command("build", "seed")
            .with_stderr_contains(BASE_COMPILED)
            .run();

        // A damaged or missing local record affects only Check eligibility.
        // Both ordinary Build restorations must still succeed.
        let root = paths::cargo_home().join("storage/v2/.check-build-v1");
        let mut records = walkdir::WalkDir::new(&root)
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file());
        let path = records.next().unwrap().into_path();
        assert!(records.next().is_none());
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 1;
        fs::write(path, bytes).unwrap();
        for target in ["damaged", "missing"] {
            if target == "missing" {
                root.rm_rf();
            }
            command("build", target)
                .with_stderr_contains(BASE_INSTALLED)
                .run();
            let selected = artifacts(&mut command("check", target));
            checked(&selected["base"], false);
            checked(&selected["app"], false);
        }
    }

    #[cargo_test]
    fn restored_leaf_blocks_locally_compiled_parent() {
        let p = chain();
        // The unflagged seed has no authority to supply the leaf.
        let manifest = p.read_file("Cargo.toml");
        let main = p.read_file("src/main.rs");
        p.change_file("Cargo.toml", &manifest.replace("middle", "base"));
        p.change_file("src/main.rs", &main.replace("middle", "base"));
        cached(&p, "build")
            .args(&["--target-dir", "seed"])
            .with_stderr_contains(BASE_COMPILED)
            .run();
        p.change_file("Cargo.toml", &manifest);
        p.change_file("src/main.rs", &main);
        cached(&p, "build")
            .arg(REUSE)
            .with_stderr_contains(BASE_INSTALLED)
            .with_stderr_contains(r#"[..]"outcome":"miss"[..]"package":"middle"[..]"#)
            .run();
        assert_fallback(cached(&p, "check").arg(REUSE));
    }

    #[cargo_test]
    fn restored_library_keeps_independent_builds() {
        mixed_library_restore(false);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn restored_library_and_script_keep_independent_builds() {
        mixed_library_restore(true);
    }

    fn mixed_library_restore(scripted: bool) {
        Package::new("base", "1.0.0")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        Package::new("independent", "1.0.0")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let mut layer = Package::new("layer", "1.0.0");
        layer.edition("2021").dep("base", "1");
        let mut kept = Package::new("kept", "1.0.0");
        if scripted {
            // The same retry must exclude both gaps and retain a proven script.
            Package::new("seeded", "1.0.0")
                .file("build.rs", "fn main() {}")
                .file("src/lib.rs", "pub fn call() {}")
                .publish();
            layer.dep("seeded", "1").file(
                "src/lib.rs",
                "pub fn call() { base::call(); seeded::call(); }",
            );
            kept.file(
                "build.rs",
                r#"fn main() { println!("cargo:rerun-if-env-changed=REUSE_CHANGE_KEPT"); }"#,
            );
        } else {
            layer.file("src/lib.rs", "pub use base::call;");
        }
        layer.publish();
        kept.file("src/lib.rs", "pub fn call() {}").publish();
        let p = app(
            "layer = '1'\nkept = '1'\nindependent = '1'",
            "fn main() { layer::call(); kept::call(); independent::call(); }",
        );

        let cached_command = |args| {
            let mut cmd = p.cargo(args);
            cmd.env_remove("REUSE_CHANGE_KEPT")
                .masquerade_as_nightly_cargo(&["build-cache", "check-reuse-build"])
                .arg("-Zbuild-cache")
                .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
                .env("CARGO_LOG", "cargo::build_cache_report=debug");
            cmd
        };
        // Leave the restored dependencies without local Check evidence.
        cached_command("build -p layer --target-dir seed").run();
        let command = |args| {
            let mut cmd = cached_command(args);
            cmd.arg(REUSE);
            cmd
        };
        let mut build = command("build --bin app");
        build
            .with_stderr_contains(BASE_INSTALLED)
            .with_stderr_contains(r#"[..]"outcome":"miss"[..]"package":"layer"[..]"#);
        if scripted {
            build.with_stderr_contains(
                r#"[..]"outcome":"installed"[..]"mode":"build","package":"seeded","target":"build-script-build"[..]"#,
            );
        }
        let built = artifacts(&mut build);
        let mut files = p.glob("target/debug/build/base/*/fingerprint/lib-base.json");
        let path = files.next().unwrap().unwrap();
        assert!(files.next().is_none());
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(record.get("check_reuse_build_v1").is_none());

        for fresh in [false, true] {
            let selected = artifacts(&mut command("check --bin app"));
            assert_reused(&built["kept"], &selected["kept"]);
            for name in ["base", "layer", "app"] {
                checked(&selected[name], fresh);
            }
            if scripted {
                checked(&selected["seeded"], fresh);
            }
        }

        if scripted {
            // First exclude base and seeded. A bad retained run digest then
            // drops scripts without forgetting the ordinary library gap.
            let mut runs = p.glob("target/debug/build/kept/*/fingerprint/run-build-script-*.json");
            let run = runs.next().unwrap().unwrap();
            assert!(runs.next().is_none());
            let saved = fs::read(&run).unwrap();
            let mut bad: Value = serde_json::from_slice(&saved).unwrap();
            bad["check_reuse_build_v1"] = Value::String("00".repeat(32));
            fs::write(&run, serde_json::to_vec(&bad).unwrap()).unwrap();
            let plain = artifacts(&mut command("check --bin app"));
            assert_reused(&built["independent"], &plain["independent"]);
            checked(&plain["kept"], false);
            fs::write(&run, saved).unwrap();

            // Now reject the stale script before reading the receipts.
            // The script-free graph discovers the missing library first.
            let stale = artifacts(command("check --bin app").env("REUSE_CHANGE_KEPT", "yes"));
            assert_reused(&built["independent"], &stale["independent"]);
            checked(&stale["kept"], false);
        } else {
            // A present but malformed digest must reject the whole substitution.
            record["check_reuse_build_v1"] = Value::Null;
            fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
            let rejected = artifacts(&mut command("check --bin app"));
            checked(&rejected["kept"], false);
        }
    }

    #[cargo_test]
    fn directory_restore_replaces_old_evidence() {
        Package::new("base", "1.0.0")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let p = app("base = '1'", "fn main() { base::call(); }");
        let shared = paths::root().join("shared");
        let command = |action| {
            let mut cmd = cached(&p, action);
            cmd.arg(REUSE)
                .env("CARGO_STORAGE_DIR", &shared)
                .env(
                    "CARGO_LOG",
                    "cargo::build_cache_report=debug,cargo::shared_storage::tier::persistence=trace",
                )
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
                .args(&["--config", "storage.build-cache-wait=15"])
                .args(&["--config", "storage.prefetch-timeout-ms=5000"]);
            cmd
        };
        let built = artifacts(command("build").with_stderr_contains(BASE_COMPILED));
        assert!(shared.join("cargo/v1/index").is_dir());
        let publish = || {
            artifacts(
                command("check")
                    .with_stderr_contains(APP_SUBMITTED)
                    .with_stderr_contains("[..]storage publication acknowledged key=[..]"),
            )
        };
        let restore = |original: &Value| {
            // Preserve the Build evidence while forcing Check to fetch its
            // own output from the provider, with no local storage available.
            fs::remove_file(metadata_path(original)).unwrap();
            paths::cargo_home().join("storage").rm_rf();
            let restored = artifacts(command("check").with_stderr_contains(APP_INSTALLED));
            assert_eq!(restored["app"]["filenames"], original["filenames"]);
            assert!(metadata_path(&restored["app"]).is_file());
        };
        let first = publish();
        assert_reused(&built["base"], &first["base"]);
        restore(&first["app"]);

        // Force installation into the same slot, leaving the previous
        // fingerprint and all the successful selected Check outputs in place.
        fs::remove_file(metadata_path(&built["base"])).unwrap();
        paths::cargo_home().join("storage").rm_rf();
        command("build").with_stderr_contains(BASE_INSTALLED).run();
        // A provider import must not confer local authorship, even after
        // another flagged Build finds the imported library fresh.
        let fresh = artifacts(&mut command("build"));
        assert_eq!(fresh["base"]["fresh"], true);
        let fallback = publish();
        checked(&fallback["base"], false);
        checked(&fallback["app"], false);
        assert_ne!(first["app"]["filenames"], fallback["app"]["filenames"]);
        restore(&fallback["app"]);
    }

    #[cargo_test]
    fn rejected_probe_keeps_incremental_root_edits_private() {
        // The alternate graph coalesces the two alpha units. Since alpha
        // sorts before app, restoring the original graph moves the root.
        Package::new("alpha", "1.0.0")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let p = app(
            "alpha = '1'\n[build-dependencies]\nalpha = '1'",
            "fn main() { alpha::call(); }",
        );
        p.change_file(
            "build.rs",
            r#"fn main() { println!("cargo:rerun-if-changed=build.rs"); }"#,
        );
        let check = || {
            let mut cmd = cached(&p, "check");
            cmd.env("CARGO_INCREMENTAL", "1")
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
                .env("CARGO_STORAGE_DIR", paths::root().join("shared"));
            cmd
        };
        // An ordinary Check gives the root an edit baseline and leaves
        // alpha's host build without evidence for the alternate graph.
        check().with_stderr_contains(APP_SUBMITTED).run();
        p.change_file("src/main.rs", "fn main() { alpha::call(); alpha::call(); }");
        check()
            .arg(REUSE)
            .with_stderr_contains(r#"[..]"package":"app"[..]"publication":"private-edit"[..]"#)
            .run();
    }

    #[cargo_test]
    fn cache_policy_must_match_and_verification_excludes_reuse() {
        let p = chain();
        let verify = ["--config", "build-cache.verify='macros'"];
        let built = artifacts(
            cached(&p, "build")
                .arg(REUSE)
                .with_stderr_contains(BASE_COMPILED),
        );
        assert_fallback(cached(&p, "check").arg(REUSE).args(&verify));
        let plain = artifacts(&mut reuse(&p, "check"));
        let selected = artifacts(cached(&p, "check").arg(REUSE));
        for name in ["base", "middle"] {
            checked(&plain[name], true);
            assert_reused(&built[name], &selected[name]);
        }
        assert_ne!(selected["app"]["filenames"], plain["app"]["filenames"]);
    }

    #[cargo_test]
    fn verifying_build_cannot_certify() {
        let p = chain();
        cached(&p, "build")
            .arg(REUSE)
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_contains(BASE_COMPILED)
            .run();
        assert_fallback(cached(&p, "check").arg(REUSE));
    }

    #[cargo_test]
    fn native_script_and_its_consumers_stay_on_check() {
        Package::new("common", "1.0.0")
            .file("src/lib.rs", "pub struct Token;")
            .publish();
        Package::new("scripted", "1.0.0")
            .edition("2021")
            .dep("common", "1")
            .links("native")
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "scripted"
                version = "1.0.0"
                edition = "2021"
                links = "native"
                [dependencies]
                common = "1"
            "#,
            )
            .file("build.rs", "fn main() {}")
            .file(
                "src/lib.rs",
                "pub fn give() -> common::Token { common::Token }",
            )
            .publish();
        Package::new("layer", "1.0.0")
            .edition("2021")
            .dep("scripted", "1")
            .file("src/lib.rs", "pub use scripted::give;")
            .publish();
        let p = app(
            "layer = '1'\ncommon = '1'",
            "fn main() { let _: common::Token = layer::give(); }",
        );
        let built = artifacts(cached(&p, "build").arg(REUSE));
        let selected = artifacts(cached(&p, "check").arg(REUSE));
        assert_reused(&built["common"], &selected["common"]);
        let ordinary = artifacts(&mut cached(&p, "check"));
        checked(&ordinary["common"], false);
        for name in ["layer", "scripted", "app"] {
            checked(&selected[name], false);
            checked(&ordinary[name], false);
            assert_ne!(selected[name]["filenames"], ordinary[name]["filenames"]);
        }
        let again = artifacts(cached(&p, "check").arg(REUSE));
        assert!(again.values().all(|a| a["fresh"] == true));
    }

    #[cargo_test]
    fn modified_archive_rejects_the_entire_plan() {
        let p = chain();
        let built = artifacts(cached(&p, "build").arg(REUSE));
        let selected = artifacts(cached(&p, "check").arg(REUSE));
        assert_reused(&built["middle"], &selected["middle"]);
        reject_modified_archive(&p, &built["base"]);
    }

    fn reject_modified_archive(p: &Project, base: &Value) {
        let (archive, bytes) = modify_archive(base);
        assert_fallback(cached(p, "check").arg(REUSE));
        assert_eq!(fs::read(&archive).unwrap(), bytes);
    }

    fn modify_archive(base: &Value) -> (std::path::PathBuf, Vec<u8>) {
        let archive = metadata_path(base).with_extension("rlib");
        let mtime = archive.metadata().unwrap().modified().unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&archive, &bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(archive.metadata().unwrap().modified().unwrap(), mtime);
        (archive, bytes)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn empty_script_requires_local_run_evidence_and_fresh_inputs() {
        Package::new("base", "1.0.0").publish();
        Package::new("scripted", "1.0.0")
            .file(
                "build.rs",
                r#"fn main() {
                    println!("cargo:rerun-if-env-changed=REUSE_WIDE");
                    println!("cargo:rustc-check-cfg=cfg(wide)");
                    if std::env::var_os("REUSE_WIDE").is_some() {
                        println!("cargo:rustc-cfg=wide");
                    }
                }"#,
            )
            .file(
                "src/lib.rs",
                "pub const SIZE: usize = if cfg!(wide) { 2 } else { 1 };",
            )
            .publish();
        let p = app(
            "base = '1'\nscripted = '1'",
            "fn main() { let _: [(); 1] = [(); scripted::SIZE]; }",
        );
        let command = |action| {
            let mut cmd = cached(&p, action);
            cmd.arg(REUSE).env_remove("REUSE_WIDE");
            cmd
        };
        let built = artifacts(&mut command("build"));
        let selected = artifacts(&mut command("check"));
        for name in ["base", "scripted"] {
            assert_reused(&built[name], &selected[name]);
        }

        // Leave the ordinary short fingerprint, host binary and library intact.
        let mut files = p.glob("target/debug/build/scripted/*/fingerprint/run-build-script-*.json");
        let path = files.next().unwrap().unwrap();
        assert!(files.next().is_none());
        let saved = fs::read(&path).unwrap();
        let mut run: Value = serde_json::from_slice(&saved).unwrap();
        assert!(
            run.as_object_mut()
                .unwrap()
                .remove("check_reuse_build_v1")
                .is_some()
        );
        fs::write(&path, serde_json::to_vec(&run).unwrap()).unwrap();
        let partial = artifacts(&mut command("check"));
        assert_reused(&built["base"], &partial["base"]);
        checked(&partial["scripted"], false);
        assert_ne!(selected["app"]["filenames"], partial["app"]["filenames"]);

        fs::write(&path, saved).unwrap();
        let again = artifacts(&mut command("check"));
        assert_reused(&built["scripted"], &again["scripted"]);
        p.change_file(
            "src/main.rs",
            "fn main() { let _: [(); 2] = [(); scripted::SIZE]; }",
        );
        let changed = artifacts(command("check").env("REUSE_WIDE", "1"));
        assert_reused(&built["base"], &changed["base"]);
        checked(&changed["scripted"], false);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod restored_scripts {
        use super::*;

        fn fixture(generated: bool) -> Project {
            Package::new("base", "1.0.0").publish();
            let write = if generated {
                r#"let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                   std::fs::write(out.join("unused"), "data").unwrap();"#
            } else {
                ""
            };
            Package::new("scripted", "1.0.0")
                .file(
                    "build.rs",
                    &format!(
                        r#"fn main() {{
                        println!("cargo:rerun-if-changed=build.rs");
                        println!("cargo:rustc-check-cfg=cfg(wide)");
                        println!("cargo:rustc-cfg=wide");
                        {write}
                    }}"#
                    ),
                )
                .file(
                    "src/lib.rs",
                    "pub const SIZE: usize = if cfg!(wide) { 2 } else { 1 };",
                )
                .publish();
            Package::new("layer", "1.0.0")
                .edition("2021")
                .dep("scripted", "1")
                .file("src/lib.rs", "pub use scripted::SIZE;")
                .publish();
            app(
                "layer = '1'\nbase = '1'",
                r#"fn main() { let _: [(); 2] = [(); layer::SIZE]; println!("{}", layer::SIZE); }"#,
            )
        }

        fn command(p: &Project, action: &str, target: &str) -> Execs {
            let mut cmd = unflagged(p, action, target);
            cmd.arg(REUSE);
            cmd
        }

        fn unflagged(p: &Project, action: &str, target: &str) -> Execs {
            let mut cmd = cached(p, action);
            cmd.args(&["--target-dir", target])
                .env_remove("REUSE_NARROW_HELPER")
                .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all");
            cmd
        }

        fn restore(cmd: &mut Execs) -> BTreeMap<String, Value> {
            artifacts(
                cmd.with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"build","package":"scripted","target":"build-script-build"[..]"#)
                    .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"run-custom-build","package":"scripted"[..]"#)
                    .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"build","package":"scripted","target":"scripted"[..]"#),
            )
        }

        fn partial(p: &Project, target: &str, built: &BTreeMap<String, Value>) {
            let check = artifacts(&mut command(p, "check", target));
            assert_reused(&built["base"], &check["base"]);
            for name in ["scripted", "layer", "app"] {
                checked(&check[name], false);
            }
        }

        #[cargo_test]
        fn requires_intact_installed_streams() {
            let p = fixture(false);
            command(&p, "build", "seed").run();
            p.root().join("seed").rm_rf();
            let built = restore(&mut command(&p, "build", "target"));
            p.process(p.bin("app")).with_stdout_data("2\n").run();
            let check = artifacts(&mut command(&p, "check", "target"));
            for name in ["base", "scripted", "layer"] {
                assert_reused(&built[name], &check[name]);
            }
            checked(&check["app"], false);

            // Stderr is not covered by the folder receipt. Check must
            // revalidate it even when all compiler outputs remain fresh.
            let mut paths = p.glob("target/debug/build/scripted/*/run/stderr");
            let stderr = paths.next().unwrap().unwrap();
            assert!(paths.next().is_none());
            assert!(fs::read(&stderr).unwrap().is_empty());
            fs::write(&stderr, "unexpected").unwrap();
            partial(&p, "target", &built);
            fs::write(&stderr, "").unwrap();
            let again = artifacts(&mut command(&p, "check", "target"));
            assert_reused(&built["scripted"], &again["scripted"]);

            // A changed directive must not reach a new compilation. The
            // application type-checks only with the original value.
            let stdout = stderr.with_file_name("stdout");
            let saved = fs::read_to_string(&stdout).unwrap();
            let changed = saved.replace("rustc-cfg=wide", "rustc-cfg=tiny");
            assert_ne!(changed, saved);
            let mtime = stdout.metadata().unwrap().modified().unwrap();
            fs::write(&stdout, changed).unwrap();
            fs::File::options()
                .write(true)
                .open(&stdout)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
            p.change_file(
                "src/main.rs",
                "fn main() { let _: [(); 2] = [(); layer::SIZE]; }",
            );
            let repaired = artifacts(&mut command(&p, "check", "target"));
            assert_reused(&built["base"], &repaired["base"]);
            checked(&repaired["app"], false);
            assert_eq!(fs::read_to_string(stdout).unwrap(), saved);
        }

        #[cargo_test]
        fn each_stage_needs_its_own_author() {
            let p = fixture(false);
            command(&p, "build", "seed").run();
            for (target, pattern) in [
                ("host", "build-script-*"),
                ("run", "run-build-script-*"),
                ("owner", "lib-scripted"),
            ] {
                let glob = format!("seed/debug/build/scripted/*/fingerprint/{pattern}.json");
                let built = restore_without_proof(&p, &glob, &mut command(&p, "build", target));
                // Restoring the private record after Build cannot backfill
                // the receiving fingerprint on Check.
                partial(&p, target, &built);
            }
        }

        fn restore_without_proof(
            p: &Project,
            glob: &str,
            cmd: &mut Execs,
        ) -> BTreeMap<String, Value> {
            let root = paths::cargo_home().join("storage/v2/.check-build-v1");
            let mut files = p.glob(glob);
            let marker = files.next().unwrap().unwrap();
            assert!(files.next().is_none());
            let record: Value = serde_json::from_slice(&fs::read(marker).unwrap()).unwrap();
            let proof = record["check_reuse_build_v1"].as_str().unwrap().as_bytes();
            assert_eq!(proof.len(), 64);
            // Locate the original digest without assuming a unique slot.
            // Leave any other receipt sharing the same file intact.
            let mut matches = fs::read_dir(&root).unwrap().filter_map(|entry| {
                let path = entry.unwrap().path();
                let bytes = fs::read(&path).unwrap();
                let offset = bytes.windows(proof.len()).position(|part| part == proof)?;
                Some((path, bytes, offset))
            });
            let (path, saved, offset) = matches.next().unwrap();
            assert!(matches.next().is_none());
            let mut damaged = saved.clone();
            damaged[offset] ^= 1;
            fs::write(&path, &damaged).unwrap();
            let built = restore(cmd);
            assert_eq!(fs::read(&path).unwrap(), damaged);
            fs::write(&path, saved).unwrap();
            built
        }

        fn generated_inputs(built: &BTreeMap<String, Value>) -> (Vec<u8>, String) {
            let fingerprint = metadata_path(&built["scripted"])
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("fingerprint");
            let record: Value =
                serde_json::from_slice(&fs::read(fingerprint.join("lib-scripted.json")).unwrap())
                    .unwrap();
            let digest = record["check_reuse_build_v1"].as_str().unwrap();
            assert_eq!(digest.len(), 64);
            (
                fs::read(fingerprint.join("dep-lib-scripted")).unwrap(),
                digest.to_owned(),
            )
        }

        #[cargo_test]
        fn generated_include_rechecks_restored_bytes() {
            let p = generated_source();
            let seed = artifacts(&mut command(&p, "build", "seed"));
            let (inputs, proof) = generated_inputs(&seed);
            p.root().join("seed").rm_rf();

            let built = restore(&mut command(&p, "build", "target"));
            let mut files = p.glob("target/debug/build/scripted/*/run/root-output");
            let out = fs::read_to_string(files.next().unwrap().unwrap()).unwrap();
            assert!(files.next().is_none());
            let path = Path::new(&out).join("number.rs");
            assert!(String::from_utf8_lossy(&inputs).contains(path.to_str().unwrap()));
            assert_eq!(generated_inputs(&built), (inputs, proof));
            check_generated_source(&p, &built, path, || command(&p, "check", "target"));
        }

        #[cargo_test]
        fn generated_include_requires_flagged_producer() {
            let p = generated_source();
            unflagged(&p, "build", "seed").run();
            p.root().join("seed").rm_rf();
            restore(&mut command(&p, "build", "target"));
            // A missing base receipt would also block selection. Ensure the
            // run and owner did not acquire evidence from a cache hit alone.
            for pattern in ["run-build-script-*", "lib-scripted"] {
                let mut files = p.glob(format!(
                    "target/debug/build/scripted/*/fingerprint/{pattern}.json"
                ));
                let path = files.next().unwrap().unwrap();
                assert!(files.next().is_none());
                let record: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                assert!(record.get("check_reuse_build_v1").is_none());
            }
            let check = artifacts(&mut command(&p, "check", "target"));
            for name in ["base", "scripted", "app"] {
                checked(&check[name], false);
            }
        }

        // Remove exactly one manifest, keeping the index, objects, local
        // receipts, command, paths and all source bytes unchanged.
        fn remove_manifest(p: &Project, output: &str) {
            let mut manifests = p
                .glob(paths::cargo_home().join("storage/v2/manifests/*/*"))
                .map(Result::unwrap)
                .filter(|path| {
                    let record: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                    record["payload"]["files"][output].is_object()
                });
            let path = manifests.next().unwrap();
            assert!(manifests.next().is_none());
            fs::remove_file(path).unwrap();
        }

        #[cargo_test]
        fn invocation_inputs_withhold_compiled_and_restored_evidence() {
            Package::new("base", "1.0.0")
                .file(
                    "src/lib.rs",
                    r#"pub const PRIMARY: bool = option_env!("CARGO_PRIMARY_PACKAGE").is_some();"#,
                )
                .publish();
            Package::new("scripted", "1.0.0")
                .file(
                    "build.rs",
                    r#"fn main() {
                        assert!(option_env!("CARGO_PRIMARY_PACKAGE").is_none());
                        println!("cargo:rerun-if-changed=build.rs");
                    }"#,
                )
                .file("src/lib.rs", "pub fn call() {}")
                .publish();
            Package::new("kept", "1.0.0")
                .file("src/lib.rs", "pub fn call() {}")
                .publish();
            let p = app(
                "base = '1'\nscripted = '1'\nkept = '1'",
                "fn main() { assert!(!base::PRIMARY); scripted::call(); kept::call(); }",
            );
            for target in ["seed", "target"] {
                let mut build = command(&p, "build", target);
                build.env_remove("CARGO_PRIMARY_PACKAGE");
                if target == "target" {
                    build.with_stderr_contains(BASE_INSTALLED)
                        .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"build","package":"scripted","target":"build-script-build"[..]"#);
                }
                let built = artifacts(&mut build);
                assert_no_evidence(&p, target, "base", "lib-base");
                assert_no_evidence(&p, target, "scripted", "build-script-*");
                assert_no_evidence(&p, target, "scripted", "lib-scripted");
                let checked_units =
                    artifacts(command(&p, "check", target).env_remove("CARGO_PRIMARY_PACKAGE"));
                assert_reused(&built["kept"], &checked_units["kept"]);
                for name in ["base", "scripted", "app"] {
                    checked(&checked_units[name], false);
                }
            }
        }

        fn script_record(p: &Project, target: &str, name: &str) -> Value {
            let mut files = p.glob(format!(
                "{target}/debug/build/scripted/*/fingerprint/{name}.json"
            ));
            let path = files.next().unwrap().unwrap();
            assert!(files.next().is_none());
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        }

        fn mixed_generated_check(p: &Project, built: &BTreeMap<String, Value>) {
            // Only the receiving owner should lack evidence. Its host and
            // run must reproduce the complete original script proof.
            let original = script_record(p, "seed", "lib-scripted");
            assert!(original["check_reuse_build_v1"].is_string());
            let seed = script_record(p, "seed", "run-build-script-*");
            let run = script_record(p, "target", "run-build-script-*");
            let proof = seed["check_reuse_build_v1"].as_str().unwrap();
            assert_eq!(run["check_reuse_build_v1"], proof);
            let owner = || script_record(p, "target", "lib-scripted");
            assert!(owner().get("check_reuse_build_v1").is_none());

            // A fully fresh Build cannot repair the missing proof either.
            let fresh = artifacts(command(p, "build", "target").with_stderr_contains(
                r#"[..]"outcome":"fresh"[..]"mode":"run-custom-build","package":"scripted"[..]"#,
            ));
            assert_reused(&built["scripted"], &fresh["scripted"]);
            assert!(owner().get("check_reuse_build_v1").is_none());
            let check = artifacts(&mut command(p, "check", "target"));
            assert_reused(&built["base"], &check["base"]);
            checked(&check["scripted"], false);
            checked(&check["app"], false);
        }

        #[cargo_test]
        fn restored_generated_run_does_not_certify_compiled_owner() {
            let p = generated_source();
            let seed = artifacts(&mut command(&p, "build", "seed"));
            let metadata = metadata_path(&seed["scripted"]).file_name().unwrap();
            remove_manifest(&p, metadata.to_str().unwrap());
            let built = artifacts(
                command(&p, "build", "target")
                    .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"build","package":"scripted","target":"build-script-build"[..]"#)
                    .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"run-custom-build","package":"scripted"[..]"#)
                    .with_stderr_contains(r#"[..]"outcome":"miss"[..]"mode":"build","package":"scripted","target":"scripted"[..]"#),
            );
            mixed_generated_check(&p, &built);
        }

        #[cargo_test]
        fn local_generated_run_does_not_certify_restored_owner() {
            let p = generated_source();
            command(&p, "build", "seed").run();
            remove_manifest(&p, "number.rs");
            let built = artifacts(
                command(&p, "build", "target")
                    .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"build","package":"scripted","target":"build-script-build"[..]"#)
                    .with_stderr_contains(r#"[..]"outcome":"miss"[..]"mode":"run-custom-build","package":"scripted"[..]"#)
                    .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"build","package":"scripted","target":"scripted"[..]"#),
            );
            mixed_generated_check(&p, &built);
        }

        fn publish_helpers() {
            Package::new("helper", "1.0.0")
                .feature("runtime", &[])
                .file(
                    "src/lib.rs",
                    r#"
                    pub fn run() {
                        println!("cargo:rustc-check-cfg=cfg(wide)");
                        if option_env!("REUSE_NARROW_HELPER").is_none() {
                            println!("cargo:rustc-cfg=wide");
                        }
                    }
                "#,
                )
                .publish();
            for name in ["scripted", "other"] {
                Package::new(name, "1.0.0")
                    .edition("2021")
                    .build_dep("helper", "1")
                    .file("build.rs", "fn main() { helper::run(); }")
                    .file(
                        "src/lib.rs",
                        "pub const SIZE: usize = if cfg!(wide) { 2 } else { 1 };",
                    )
                    .publish();
            }
        }

        fn shared_helper(extra: &str) -> Project {
            Package::new("base", "1.0.0").publish();
            publish_helpers();
            app(
                &format!("base = '1'\nscripted = '1'\nother = '1'\n{extra}"),
                "fn main() { let _: [(); 4] = [(); scripted::SIZE + other::SIZE]; }",
            )
        }

        const HELPER_INSTALLED: &str = r#"[..]"outcome":"installed"[..]"package":"helper"[..]"#;

        #[cargo_test]
        fn shared_host_helper_requires_intact_archive() {
            let p = shared_helper("");
            let seed = artifacts(&mut command(&p, "build", "seed"));
            let first = artifacts(&mut command(&p, "check", "seed"));
            for name in ["scripted", "other"] {
                assert_reused(&seed[name], &first[name]);
            }

            // One restored owner and one local compilation must both
            // verify the same installed helper through their separate hosts.
            let metadata = metadata_path(&seed["other"]).file_name().unwrap();
            remove_manifest(&p, metadata.to_str().unwrap());
            let built = restore(
                command(&p, "build", "target")
                    .with_stderr_contains(HELPER_INSTALLED)
                    .with_stderr_contains(r#"[..]"outcome":"miss"[..]"mode":"build","package":"other","target":"other"[..]"#),
            );
            for fresh in [false, true] {
                let check = artifacts(&mut command(&p, "check", "target"));
                for name in ["base", "helper", "scripted", "other"] {
                    assert_reused(&built[name], &check[name]);
                }
                checked(&check["app"], fresh);
            }

            // The ordinary host fingerprints still look fresh. A changed
            // helper invalidates both substitutions, even on a repeat.
            let (archive, bytes) = modify_archive(&seed["helper"]);
            let check = artifacts(&mut command(&p, "check", "seed"));
            assert_reused(&seed["base"], &check["base"]);
            for name in ["scripted", "other", "app"] {
                checked(&check[name], false);
            }
            assert_eq!(fs::read(archive).unwrap(), bytes);
        }

        #[cargo_test]
        fn restored_host_helper_needs_its_own_local_proof() {
            let p = shared_helper("");
            command(&p, "build", "seed").run();
            let built = restore_without_proof(
                &p,
                "seed/debug/build/helper/*/fingerprint/lib-helper.json",
                command(&p, "build", "target").with_stderr_contains(HELPER_INSTALLED),
            );
            // Putting the sidecar back cannot certify this fresh helper.
            let fresh = artifacts(&mut command(&p, "build", "target"));
            assert_reused(&built["helper"], &fresh["helper"]);
            let host = script_record(&p, "target", "build-script-*");
            assert!(host.get("check_reuse_build_v1").is_none());
            let check = artifacts(&mut command(&p, "check", "target"));
            assert_reused(&built["base"], &check["base"]);
            for name in ["scripted", "other", "app"] {
                checked(&check[name], false);
            }
        }

        #[cargo_test]
        fn shared_host_helper_is_also_a_producer() {
            let p = shared_helper("helper = '1'");
            let built = helper_artifacts(&mut command(&p, "build", "target"));
            let first = helper_artifacts(&mut command(&p, "check", "target"));
            for name in ["helper", "scripted", "other"] {
                assert_reused(&built[name], &first[name]);
            }
            assert!(!first.contains_key("helper@check"));

            // Dropping scripts still leaves the damaged normal producer.
            let (archive, bytes) = modify_archive(&built["helper"]);
            let plain = helper_artifacts(&mut command(&p, "check", "target"));
            for name in ["helper@check", "scripted", "other", "app"] {
                checked(&plain[name], false);
            }
            assert_eq!(fs::read(archive).unwrap(), bytes);
        }

        #[cargo_test]
        fn split_host_helper_verifies_both_archives() {
            let p = shared_helper("helper = { version = '1', features = ['runtime'] }");
            let built = helper_artifacts(&mut command(&p, "build", "target"));
            let check = || helper_artifacts(&mut command(&p, "check", "target"));
            let first = check();
            for name in ["helper", "helper@runtime", "scripted", "other"] {
                assert_reused(&built[name], &first[name]);
            }
            assert_ne!(
                metadata_path(&built["helper"]),
                metadata_path(&built["helper@runtime"])
            );

            // Only the host is bad. The target feature variant can still
            // serve the application once the scripted owners are excluded.
            let (archive, bytes) = modify_archive(&built["helper"]);
            let partial = check();
            assert_reused(&built["helper@runtime"], &partial["helper@runtime"]);
            for name in ["scripted", "other"] {
                checked(&partial[name], false);
            }
            assert_eq!(fs::read(archive).unwrap(), bytes);

            // Undo the same bit flip before testing the other archive.
            let _ = modify_archive(&built["helper"]);
            let repaired = check();
            assert_reused(&built["scripted"], &repaired["scripted"]);
            let (archive, bytes) = modify_archive(&built["helper@runtime"]);
            let plain = check();
            checked(&plain["helper@check"], false);
            assert_reused(&built["helper"], &plain["helper"]);
            assert_eq!(fs::read(archive).unwrap(), bytes);
        }

        #[cargo_test]
        fn missing_helper_proof_keeps_independent_script() {
            Package::new("kept", "1.0.0")
                .file("build.rs", "fn main() {}")
                .file("src/lib.rs", "pub fn call() {}")
                .publish();
            let p = shared_helper("kept = '1'");
            let built = artifacts(&mut command(&p, "build", "target"));
            let first = artifacts(&mut command(&p, "check", "target"));
            for name in ["scripted", "other", "kept"] {
                assert_reused(&built[name], &first[name]);
            }
            // Remove only the helper field. Both hosts, runs, and owners
            // retain their proofs, so package-only filtering is insufficient.
            remove_library_proof(&p, "helper");

            let partial = artifacts(&mut command(&p, "check", "target"));
            assert_reused(&built["kept"], &partial["kept"]);
            for name in ["scripted", "other", "app"] {
                checked(&partial[name], false);
            }
        }

        #[cargo_test]
        fn missing_owner_keeps_other_host_with_shared_helper() {
            let p = shared_helper("");
            let built = artifacts(&mut command(&p, "build", "target"));
            // The first attempt still needs the helper to verify scripted's
            // host. The reduced graph must verify it again for other.
            remove_library_proof(&p, "scripted");
            let partial = artifacts(&mut command(&p, "check", "target"));
            for name in ["base", "other"] {
                assert_reused(&built[name], &partial[name]);
            }
            for name in ["scripted", "app"] {
                checked(&partial[name], false);
            }
        }

        fn remove_library_proof(p: &Project, name: &str) -> (std::path::PathBuf, Vec<u8>) {
            let mut files = p.glob(format!(
                "target/debug/build/{name}/*/fingerprint/lib-{name}.json"
            ));
            let marker = files.next().unwrap().unwrap();
            assert!(files.next().is_none());
            let saved = fs::read(&marker).unwrap();
            let mut record: Value = serde_json::from_slice(&saved).unwrap();
            let fields = record.as_object_mut().unwrap();
            assert!(fields.remove("check_reuse_build_v1").unwrap().is_string());
            fs::write(&marker, serde_json::to_vec(&record).unwrap()).unwrap();
            (marker, saved)
        }

        #[cargo_test]
        fn fresh_helper_supplies_new_host() {
            add_scripted_consumer(false);
        }

        #[cargo_test]
        fn fresh_helper_without_proof_cannot_supply_new_host() {
            add_scripted_consumer(true);
        }

        fn add_scripted_consumer(remove_proof: bool) {
            publish_helpers();
            let p = app(
                "other = '1'",
                "fn main() { let _: [(); 2] = [(); other::SIZE]; }",
            );
            let first = artifacts(&mut command(&p, "build", "target"));
            assert!(!first.contains_key("scripted"));
            let saved = remove_proof.then(|| remove_library_proof(&p, "helper"));

            p.change_file(
                "Cargo.toml",
                &format!("{}\nscripted = '1'\n", p.read_file("Cargo.toml")),
            );
            p.change_file(
                "src/main.rs",
                "fn main() { let _: [(); 4] = [(); scripted::SIZE + other::SIZE]; }",
            );
            let built = artifacts(command(&p, "build", "target").with_stderr_contains(
                r#"[..]"outcome":"miss"[..]"mode":"build","package":"scripted","target":"build-script-build"[..]"#,
            ));
            for name in ["helper", "other"] {
                assert_reused(&first[name], &built[name]);
            }
            let host = script_record(&p, "target", "build-script-*");
            assert_eq!(host.get("check_reuse_build_v1").is_none(), remove_proof);

            // Restore the helper evidence before Check. A gap during the
            // second Build affects only the new chain and cannot be repaired here.
            if let Some((marker, bytes)) = saved {
                fs::write(marker, bytes).unwrap();
            }
            let check = artifacts(&mut command(&p, "check", "target"));
            assert_reused(&built["other"], &check["other"]);
            if remove_proof {
                checked(&check["scripted"], false);
            } else {
                assert_reused(&built["scripted"], &check["scripted"]);
            }
            checked(&check["app"], false);
        }

        #[cargo_test]
        fn stale_helper_changes_both_script_outputs() {
            let p = shared_helper("");
            let built = artifacts(&mut command(&p, "build", "target"));
            let first = artifacts(&mut command(&p, "check", "target"));
            for name in ["scripted", "other"] {
                assert_reused(&built[name], &first[name]);
            }
            p.change_file(
                "src/main.rs",
                "fn main() { let _: [(); 2] = [(); scripted::SIZE + other::SIZE]; }",
            );
            let changed = artifacts(command(&p, "check", "target").env("REUSE_NARROW_HELPER", "1"));
            assert_eq!(changed["helper"]["fresh"], false);
            assert_reused(&built["base"], &changed["base"]);
            for name in ["scripted", "other", "app"] {
                checked(&changed[name], false);
            }
        }

        #[cargo_test]
        fn nonempty_run_stays_on_check() {
            let p = fixture(true);
            let seed = artifacts(&mut command(&p, "build", "seed"));
            let selected = artifacts(&mut command(&p, "check", "seed"));
            assert_reused(&seed["scripted"], &selected["scripted"]);
            // The external source list must cover every generated file.
            let built = restore(&mut command(&p, "build", "target"));
            let mut files = p.glob("target/debug/build/scripted/*/run/root-output");
            let out = fs::read_to_string(files.next().unwrap().unwrap()).unwrap();
            assert!(files.next().is_none());
            assert_eq!(fs::read(Path::new(&out).join("unused")).unwrap(), b"data");
            partial(&p, "target", &built);
        }

        #[cargo_test]
        fn provider_import_cannot_supply_authorship() {
            let p = fixture(false);
            let shared = paths::root().join("shared");
            let provider = |action, target: &str| {
                let mut cmd = command(&p, action, target);
                cmd.env("CARGO_STORAGE_DIR", &shared)
                    .args(&["--config", "storage.build-cache-wait=15"])
                    .args(&["--config", "storage.prefetch-timeout-ms=5000"]);
                cmd
            };
            provider("build", "seed").run();
            p.root().join("seed").rm_rf();
            paths::cargo_home().join("storage").rm_rf();
            restore(provider("build", "target").with_stderr_contains(BASE_INSTALLED));
            p.process(p.bin("app")).with_stdout_data("2\n").run();
            let checked_only = artifacts(&mut provider("check", "target"));
            for name in ["base", "scripted", "layer", "app"] {
                checked(&checked_only[name], false);
            }
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn restored_host_only_excludes_its_script_and_consumers() {
        Package::new("seeded", "1.0.0")
            .file("build.rs", "fn main() {}")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        Package::new("layer", "1.0.0")
            .edition("2021")
            .dep("seeded", "1")
            .file("src/lib.rs", "pub use seeded::call;")
            .publish();
        Package::new("base", "1.0.0")
            .file("src/lib.rs", "pub struct Token;")
            .publish();
        Package::new("kept", "1.0.0")
            .edition("2021")
            .dep("base", "1")
            .file("build.rs", "fn main() {}")
            .file("src/lib.rs", "pub fn accept(_: base::Token) {}")
            .publish();
        let p = app(
            "layer = '1'\nkept = '1'\nbase = '1'",
            "fn main() { layer::call(); kept::accept(base::Token); }",
        );

        // An unflagged producer cannot transfer evidence. Select the parent
        // because a non-workspace root bypasses compiler publication.
        p.cargo("build -p layer --target-dir seed")
            .masquerade_as_nightly_cargo(&["build-cache"])
            .arg("-Zbuild-cache")
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .run();
        let command = |action| {
            let mut cmd = cached(&p, action);
            cmd.arg(REUSE)
                .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all");
            cmd
        };
        let built = artifacts(
            command("build")
                .with_stderr_contains(r#"[..]"outcome":"installed"[..]"mode":"build","package":"seeded","target":"build-script-build"[..]"#)
                .with_stderr_contains(r#"[..]"outcome":"miss"[..]"package":"layer"[..]"#),
        );
        let selected = artifacts(&mut command("check"));
        for name in ["base", "kept"] {
            assert_reused(&built[name], &selected[name]);
        }
        for name in ["seeded", "layer", "app"] {
            checked(&selected[name], false);
        }

        // With the seeded host absent, the filtered graph must still
        // verify kept. A bad run digest forces the plain graph. Restore it
        // before testing malformed and mismatched host evidence separately.
        let marker = |pattern| {
            let mut paths = p.glob(pattern);
            let path = paths.next().unwrap().unwrap();
            assert!(paths.next().is_none());
            path
        };
        let host = marker("target/debug/build/seeded/*/fingerprint/build-script-*.json");
        let run = marker("target/debug/build/kept/*/fingerprint/run-build-script-*.json");
        let wrong = Value::String("00".repeat(32));
        for (path, bad) in [(&run, wrong.clone()), (&host, Value::Null), (&host, wrong)] {
            let saved = fs::read(path).unwrap();
            let mut record: Value = serde_json::from_slice(&saved).unwrap();
            assert_eq!(record.get("check_reuse_build_v1").is_some(), path == &run);
            record["check_reuse_build_v1"] = bad;
            fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
            let plain = artifacts(&mut command("check"));
            fs::write(path, saved).unwrap();
            assert_reused(&built["base"], &plain["base"]);
            checked(&plain["kept"], path == &host);
            assert_ne!(selected["app"]["filenames"], plain["app"]["filenames"]);
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn unsupported_run_keeps_independent_script_evidence() {
        Package::new("setsenv", "1.0.0")
            .file(
                "build.rs",
                r#"fn main() { println!("cargo:rustc-env=VALUE=yes"); }"#,
            )
            .file("src/lib.rs", r#"pub const VALUE: &str = env!("VALUE");"#)
            .publish();
        Package::new("kept", "1.0.0")
            .file("build.rs", "fn main() {}")
            .file("src/lib.rs", "pub fn accept(_: &str) {}")
            .publish();
        let p = app(
            "setsenv = '1'\nkept = '1'",
            "fn main() { kept::accept(setsenv::VALUE); }",
        );
        let built = artifacts(cached(&p, "build").arg(REUSE));
        // The host is eligible. Only the run lacks local evidence.
        for (prefix, expected) in [("build-script", true), ("run-build-script", false)] {
            let pattern = format!("target/debug/build/setsenv/*/fingerprint/{prefix}-*.json");
            let mut paths = p.glob(&pattern);
            let path = paths.next().unwrap().unwrap();
            assert!(paths.next().is_none());
            let record: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(record.get("check_reuse_build_v1").is_some(), expected);
        }
        let selected = artifacts(cached(&p, "check").arg(REUSE));
        assert_reused(&built["kept"], &selected["kept"]);
        checked(&selected["setsenv"], false);
        checked(&selected["app"], false);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn generated_source() -> Project {
        Package::new("base", "1.0.0")
            .file("src/lib.rs", "pub const N: usize = 1;")
            .publish();
        Package::new("scripted", "1.0.0")
            .edition("2021")
            .dep("base", "1")
            .file(
                "build.rs",
                r#"fn main() {
                    println!("cargo:rerun-if-changed=build.rs");
                    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                    std::fs::write(out.join("number.rs"), "1").unwrap();
                }"#,
            )
            .file("src/lib.rs", r#"pub const SIZE: usize = base::N + include!(concat!(env!("OUT_DIR"), "/number.rs"));"#)
            .publish();
        app(
            "scripted = '1'",
            "fn main() { let _: [(); 2] = [(); scripted::SIZE]; }",
        )
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn generated_source_under_a_linked_cargo_home() {
        let p = generated_source();
        let home = paths::root().join("linked-home");
        std::os::unix::fs::symlink(paths::cargo_home(), &home).unwrap();
        check_generated_home(&p, &home);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn generated_source_under_a_workspace_cargo_home() {
        let p = generated_source();
        check_generated_home(&p, &workspace_cargo_home(&p));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn workspace_cargo_home(p: &Project) -> std::path::PathBuf {
        let home = p.root().join(".cargo");
        fs::create_dir_all(&home).unwrap();
        fs::copy(
            paths::cargo_home().join("config.toml"),
            home.join("config.toml"),
        )
        .unwrap();
        home
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn workspace_sibling_lacks_script_proof() {
        let p = workspace_script(r#"env!("FOOTER_PATH")"#);
        // A valid run cannot vouch for a sibling with the same name and bytes.
        p.change_file("shared/number.rs", "1");
        let input = p.root().join("shared/number.rs");
        assert_uncovered_input(&p, "FOOTER_PATH", &input, Some(&input));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn workspace_script_output_through_external_alias() {
        let p = workspace_script(r#"concat!(env!("ALIAS_ROOT"), env!("OUT_DIR"), "/number.rs")"#);
        // Prefix the absolute OUT_DIR with an external symlink. This reaches
        // the same file as the direct spelling even on the very first Build.
        let alias = paths::root().join("alias");
        std::os::unix::fs::symlink("/", &alias).unwrap();
        assert_uncovered_input(&p, "ALIAS_ROOT", &alias, None);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn workspace_script(input: &str) -> Project {
        Package::new("scripted", "1.0.0")
            .edition("2021")
            .file(
                "build.rs",
                r#"fn main() {
                    println!("cargo:rerun-if-changed=build.rs");
                    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                    std::fs::write(out.join("number.rs"), "1").unwrap();
                }"#,
            )
            .file(
                "src/lib.rs",
                &format!("pub const N: usize = include!({input});"),
            )
            .publish();
        app("scripted = '1'", "fn main() { let _ = scripted::N; }")
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn assert_uncovered_input(p: &Project, key: &str, value: &Path, sibling: Option<&Path>) {
        let home = workspace_cargo_home(p);
        let mut generated = None;
        artifacts_with_scripts(
            cached(p, "build")
                .arg(REUSE)
                .env("CARGO_HOME", &home)
                .env(key, value),
            |out| assert!(generated.replace(out.join("number.rs")).is_none()),
        );
        let output = generated.unwrap();
        assert!(output.starts_with(home.join("storage")), "{output:?}");
        assert_eq!(fs::read(&output).unwrap(), b"1");
        let relative = sibling.unwrap_or(&output).strip_prefix(p.root()).unwrap();
        cargo_test_support::assert_deps_contains(
            p,
            "target/debug/build/scripted/*/fingerprint/dep-lib-scripted",
            &[(2, relative.to_str().unwrap())],
        );
        let mut runs = p.glob("target/debug/build/scripted/*/fingerprint/run-build-script-*.json");
        let path = runs.next().unwrap().unwrap();
        assert!(runs.next().is_none());
        let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(record["check_reuse_build_v1"].is_string(), "{path:?}");
        assert_no_evidence(p, "target", "scripted", "lib-scripted");
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn nested_generated_source_under_a_workspace_cargo_home() {
        Package::new("scripted", "1.0.0")
            .file(
                "build.rs",
                r#"fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::create_dir_all(out.join("nested")).unwrap();
                std::fs::write(out.join("nested/number.rs"), "1").unwrap();
            }"#,
            )
            .file(
                "src/lib.rs",
                r#"pub const N: usize = include!(concat!(env!("OUT_DIR"), "/nested/number.rs"));"#,
            )
            .publish();
        let p = app("scripted = '1'", "fn main() { let _ = scripted::N; }");
        let home = workspace_cargo_home(&p);
        let mut generated = None;
        artifacts_with_scripts(
            cached(&p, "build").arg(REUSE).env("CARGO_HOME", &home),
            |out| assert!(generated.replace(out.join("nested/number.rs")).is_none()),
        );
        let input = generated.unwrap();
        assert!(input.starts_with(home.join("storage")), "{input:?}");
        assert_eq!(fs::read(&input).unwrap(), b"1");
        assert_no_evidence(&p, "target", "scripted", "lib-scripted");
        cargo_test_support::assert_deps_contains(
            &p,
            "target/debug/build/scripted/*/fingerprint/dep-lib-scripted",
            &[(2, input.strip_prefix(p.root()).unwrap().to_str().unwrap())],
        );
        let selected = artifacts(cached(&p, "check").arg(REUSE).env("CARGO_HOME", &home));
        checked(&selected["scripted"], false);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn check_generated_home(p: &Project, home: &Path) {
        let mut generated = None;
        let built = artifacts_with_scripts(
            cached(p, "build").arg(REUSE).env("CARGO_HOME", home),
            |out| assert!(generated.replace(out.join("number.rs")).is_none()),
        );
        let input = generated.unwrap();
        assert!(input.starts_with(home.join("storage")), "{input:?}");
        assert_eq!(fs::read(&input).unwrap(), b"1");
        let selected = artifacts(cached(p, "check").arg(REUSE).env("CARGO_HOME", home));
        assert_reused(&built["scripted"], &selected["scripted"]);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn generated_source_requires_unchanged_installed_bytes() {
        let p = generated_source();
        let mut generated = None;
        let built = artifacts_with_scripts(cached(&p, "build").arg(REUSE), |out| {
            assert!(generated.replace(out.join("number.rs")).is_none());
        });
        check_generated_source(&p, &built, generated.unwrap(), || {
            let mut cmd = cached(&p, "check");
            cmd.arg(REUSE);
            cmd
        });
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn check_generated_source(
        p: &Project,
        built: &BTreeMap<String, Value>,
        path: std::path::PathBuf,
        check: impl Fn() -> Execs,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let selected = artifacts(&mut check());
        assert_reused(&built["scripted"], &selected["scripted"]);
        checked(&selected["app"], false);
        assert!(path.starts_with(paths::cargo_home().join("storage")));
        let metadata = path.metadata().unwrap();
        assert!(metadata.permissions().readonly());
        assert_eq!(fs::read(&path).unwrap(), b"1");
        // Restore the sealed mode and timestamp after an equal-length edit.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, b"2").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(metadata.modified().unwrap())
            .unwrap();
        fs::set_permissions(&path, metadata.permissions()).unwrap();
        let damaged = path.metadata().unwrap();
        assert_eq!(damaged.permissions(), metadata.permissions());
        assert_eq!(damaged.modified().unwrap(), metadata.modified().unwrap());
        // The fallback Check must consume the regenerated bytes. The damaged
        // shared copy can still be in use by another target.
        let mut local = None;
        let partial = artifacts_with_scripts(&mut check(), |out| {
            assert!(local.replace(out.join("number.rs")).is_none());
        });
        let local = local.unwrap();
        assert!(local.starts_with(p.build_dir()));
        assert_eq!(fs::read(local).unwrap(), b"1");
        assert_eq!(fs::read(path).unwrap(), b"2");
        assert_reused(&built["base"], &partial["base"]);
        checked(&partial["scripted"], false);
        assert_ne!(selected["app"]["filenames"], partial["app"]["filenames"]);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn empty_script_output_requires_current_folder_receipt() {
        Package::new("scripted", "1.0.0")
            .file("build.rs", "fn main() {}")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let p = app("scripted = '1'", "fn main() { scripted::call(); }");
        let built = artifacts(cached(&p, "build").arg(REUSE));
        let selected = artifacts(cached(&p, "check").arg(REUSE));
        assert_reused(&built["scripted"], &selected["scripted"]);

        // The host, run and library still have intact Check reuse evidence.
        // Only the receipt for replaying the shared OUT_DIR is missing.
        let mut receipts = p.glob("target/debug/build/scripted/**/shared-output-v1");
        let receipt = receipts.next().unwrap().unwrap();
        assert!(receipts.next().is_none());
        let saved = fs::read(&receipt).unwrap();
        fs::remove_file(&receipt).unwrap();
        let fallback = artifacts(cached(&p, "check").arg(REUSE));
        checked(&fallback["scripted"], false);
        checked(&fallback["app"], false);
        assert_eq!(fs::read(receipt).unwrap(), saved);
    }

    #[cargo_test]
    fn multiple_scripts_cannot_supply_partial_proof() {
        Package::new("scripted", "1.0.0")
            .file(
                "Cargo.toml",
                r#"
                cargo-features = ["multiple-build-scripts"]
                [package]
                name = "scripted"
                version = "1.0.0"
                edition = "2021"
                build = ["first.rs", "second.rs"]
            "#,
            )
            .file("first.rs", "fn main() {}")
            .file("second.rs", "fn main() {}")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let p = app("scripted = '1'", "fn main() { scripted::call(); }");
        let command = |action| {
            let mut cmd = cached(&p, action);
            cmd.masquerade_as_nightly_cargo(&[
                "build-cache",
                "multiple-build-scripts",
                "check-reuse-build",
            ])
            .arg(REUSE);
            cmd
        };
        let mut runs = 0;
        let _ = artifacts_with_scripts(&mut command("build"), |_| runs += 1);
        assert_eq!(runs, 2);
        let mut paths = p.glob("target/debug/build/scripted/*/fingerprint/lib-scripted.json");
        let bytes = fs::read(paths.next().unwrap().unwrap()).unwrap();
        let fingerprint: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(fingerprint.get("check_reuse_build_v1").is_none());
        let fallback = artifacts(&mut command("check"));
        checked(&fallback["scripted"], false);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn rebuilding_an_owner_does_not_certify_a_fresh_or_restored_script() {
        Package::new("scripted", "1.0.0")
            .file(
                "build.rs",
                r#"fn main() { println!("cargo:rerun-if-env-changed=SCRIPT_RUN_KEY"); }"#,
            )
            .file(
                "src/lib.rs",
                r#"pub const KEY: &str = env!("SCRIPT_OWNER_KEY");"#,
            )
            .publish();
        let p = app("scripted = '1'", "fn main() { let _ = scripted::KEY; }");
        let cmd = |action, target: &str, key: &str| {
            let mut cmd = cached(&p, action);
            cmd.arg(REUSE)
                .args(&["--target-dir", target])
                .env_remove("SCRIPT_RUN_KEY")
                .env("SCRIPT_OWNER_KEY", key);
            cmd
        };
        let first = artifacts(&mut cmd("build", "target", "one"));
        let reused = artifacts(&mut cmd("check", "target", "one"));
        assert_reused(&first["scripted"], &reused["scripted"]);

        let rebuilt = artifacts(cmd("build", "target", "two").with_stderr_contains(
            r#"[..]"outcome":"fresh"[..]"mode":"run-custom-build"[..]"package":"scripted"[..]"#,
        ));
        assert_eq!(rebuilt["scripted"]["fresh"], false);
        let host = rebuilt
            .values()
            .find(|a| a["target"]["name"] == "build-script-build")
            .unwrap();
        assert_eq!(host["fresh"], true);
        checked(
            &artifacts(&mut cmd("check", "target", "two"))["scripted"],
            false,
        );

        // A distinct run published without the flag cannot supply a new
        // owner's proof even though the library itself recompiles.
        cached(&p, "build")
            .args(&["--target-dir", "unflagged"])
            .env("SCRIPT_RUN_KEY", "other")
            .env("SCRIPT_OWNER_KEY", "unflagged")
            .run();
        let remote = artifacts(
            cmd("build", "other", "three").env("SCRIPT_RUN_KEY", "other")
                .with_stderr_contains(
                    r#"[..]"outcome":"installed"[..]"mode":"run-custom-build"[..]"package":"scripted"[..]"#,
                )
                .with_stderr_contains(r#"[..]"outcome":"miss"[..]"package":"scripted"[..]"#),
        );
        assert_eq!(remote["scripted"]["fresh"], false);
        checked(
            &artifacts(cmd("check", "other", "three").env("SCRIPT_RUN_KEY", "other"))["scripted"],
            false,
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn virtual_script_uses_the_verified_layout_only() {
        if !crate::virtual_paths::supported() {
            return;
        }
        Package::new("scripted", "1.0.0")
            .file(
                "build.rs",
                r#"fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("n.rs"), "42").unwrap();
            }"#,
            )
            .file(
                "src/lib.rs",
                r#"pub const N: usize = include!(concat!(env!("OUT_DIR"), "/n.rs"));"#,
            )
            .publish();
        let p = app(
            "scripted = '1'",
            "fn main() { let _: [(); 42] = [(); scripted::N]; }",
        );
        let flags = [REUSE, "-Zvirtual-paths"];
        let built = artifacts(cached(&p, "build").args(&flags));
        let selected = artifacts(cached(&p, "check").args(&flags));
        assert_reused(&built["scripted"], &selected["scripted"]);
        let changed = artifacts(
            cached(&p, "check")
                .args(&flags)
                .args(&["--config", "virtual-paths.root='/alternate'"]),
        );
        checked(&changed["scripted"], false);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[cargo_test]
    fn shared_script_folder_requires_a_cache_enabled_probe() {
        Package::new("scripted", "1.0.0")
            .file("build.rs", "fn main() {}")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let p = app("scripted = '1'", "fn main() { scripted::call(); }");
        let mut out_dir = None;
        let built = artifacts_with_scripts(cached(&p, "build").arg(REUSE), |out| {
            out_dir = Some(out.to_owned());
        });
        let out = out_dir.unwrap();
        assert!(out.starts_with(paths::cargo_home().join("storage")));
        // Rebuild only the owner. The same fresh run and shared folder
        // are visible even with the cache disabled.
        fs::remove_file(metadata_path(&built["scripted"])).unwrap();
        let mut inherited = None;
        let rebuilt = artifacts_with_scripts(&mut reuse(&p, "build"), |out| {
            inherited = Some(out.to_owned());
        });
        assert_eq!(inherited.as_ref(), Some(&out));
        assert_eq!(rebuilt["scripted"]["fresh"], false);
        let fallback = artifacts(&mut reuse(&p, "check"));
        checked(&fallback["scripted"], false);
    }

    #[cargo_test]
    fn shared_check_cannot_skip_mode_dependent_macro_expansion() {
        let p = mode_dependent_macro();
        cached(&p, "build").arg(REUSE).run();
        assert_no_evidence(&p, "target", "consumer", "lib-consumer");
        cached(&p, "check")
            .arg(REUSE)
            .with_status(101)
            .with_stderr_contains("[ERROR] mode-dependent expansion")
            .run();
    }

    #[cargo_test]
    fn registry_script_with_transitive_host_dependency_requires_ordinary_check() {
        Package::new("leaf", "1.0.0")
            .file("src/lib.rs", "pub fn run() {}")
            .publish();
        Package::new("helper", "1.0.0")
            .edition("2021")
            .dep("leaf", "1")
            .file("src/lib.rs", "pub use leaf::run;")
            .publish();
        Package::new("scripted", "1.0.0")
            .edition("2021")
            .build_dep("helper", "1")
            .file("build.rs", "fn main() { helper::run(); }")
            .file("src/lib.rs", "pub fn call() {}")
            .publish();
        let p = app("scripted = '1'", "fn main() { scripted::call(); }");
        cached(&p, "build").arg(REUSE).run();
        let fallback = artifacts(cached(&p, "check").arg(REUSE));
        checked(&fallback["scripted"], false);
        checked(&fallback["app"], false);
    }

    #[cfg(target_os = "linux")]
    #[cargo_test]
    fn virtual_build_without_cache() {
        if !crate::virtual_paths::supported() {
            return;
        }
        let p = chain();
        let built = artifacts(reuse(&p, "build").arg("-Zvirtual-paths"));
        let selected = artifacts(reuse(&p, "check").arg("-Zvirtual-paths"));
        for name in ["base", "middle"] {
            assert_reused(&built[name], &selected[name]);
        }
        checked(&selected["app"], false);
    }

    #[cfg(target_os = "linux")]
    #[cargo_test]
    fn virtual_build_requires_same_layout() {
        if !crate::virtual_paths::supported() {
            return;
        }
        let p = chain();
        let flags = [REUSE, "-Zvirtual-paths"];
        let built = artifacts(
            cached(&p, "build")
                .args(&flags)
                .with_stderr_contains(BASE_COMPILED),
        );
        let selected = artifacts(cached(&p, "check").args(&flags));
        for name in ["base", "middle"] {
            assert_reused(&built[name], &selected[name]);
        }
        checked(&selected["app"], false);
        assert_fallback(
            cached(&p, "check")
                .args(&flags)
                .args(&["--config", "virtual-paths.root='/alternate'"]),
        );
    }
}
