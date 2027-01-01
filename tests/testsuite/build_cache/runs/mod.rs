//! Reuse of build script runs between worktrees.

use std::process::Stdio;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, execs, paths, project};

mod literals;
mod publication;
mod relocation;

const MANIFEST: &str = r#"
    [package]
    name = "member"
    version = "0.1.0"
    edition = "2021"
    [profile.dev]
    trim-paths = "all"
"#;

/// Create a worktree whose script runs `body`.
fn worktree(root: &str, body: &str, library: &str) -> Project {
    let script = format!(
        r#"
        #![allow(unused)]
        use std::path::{{Path, PathBuf}};
        fn main() {{
            println!("cargo::rerun-if-changed=build.rs");
            println!("cargo::rerun-if-changed=input");
            let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            {body}
            println!("the script was here");
        }}
        "#
    );
    project()
        .at(root)
        .file("Cargo.toml", MANIFEST)
        .file("src/lib.rs", library)
        .file("input", "42")
        .file("build.rs", &script)
        .build()
}

fn cargo(p: &Project, args: &str) -> Execs {
    let mut cmd = p.cargo(args);
    cmd.arg("-v")
        .arg("-Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"]);
    cmd
}

const RUN: &str = "[RUNNING] `[ROOT]/[..]/build_script_build`";
const COMPILE: &str = "[RUNNING] `rustc --crate-name member --edition[..]";

/// Expect that a build runs the script and compiles the library.
fn executes(p: &Project) {
    cargo(p, "check")
        .with_stderr_contains(RUN)
        .with_stderr_contains(COMPILE)
        .run();
}

/// Expect that a build reuses the result of the script and of its library.
fn reuses(p: &Project) {
    cargo(p, "check")
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain(COMPILE)
        .run();
    cargo(p, "check")
        .with_stderr_contains("[FRESH] member v0.1.0 ([ROOT]/[..])")
        .run();
}

fn folders() -> Vec<std::path::PathBuf> {
    let storage = paths::cargo_home().join("storage");
    let version = std::fs::read_dir(storage).unwrap().next().unwrap().unwrap();
    let mut folders = Vec::new();
    for root in ["out", "native-out"] {
        let Ok(entries) = std::fs::read_dir(version.path().join(root)) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            folders.push(if root == "native-out" {
                path.join("out")
            } else {
                path
            });
        }
    }
    folders
}

const GENERATE: &str = r#"
    let value = std::fs::read_to_string("input").unwrap();
    std::fs::create_dir(out.join("dir")).unwrap();
    std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
"#;
const INCLUDE: &str = r#"include!(concat!(env!("OUT_DIR"), "/dir/value.rs"));"#;

#[cargo_test]
fn silent_script_validates_inputs_before_skipping_the_package_scan() {
    let p = project()
        .file("Cargo.toml", MANIFEST)
        .file("src/lib.rs", "pub fn lib() {}")
        .file("src/main.rs", "fn main() {}")
        .file("input", "ok")
        .file(
            "build.rs",
            r#"fn main() {
            assert_eq!(std::fs::read_to_string("input").unwrap(), "ok");
        }"#,
        )
        .build();
    executes(&p);
    p.change_file("src/main.rs", "fn main() { member::lib(); }");
    cargo(&p, "check")
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain(
            "[RUNNING] `rustc --crate-name member --edition[..]src/lib.rs[..]",
        )
        .with_stderr_contains("[RUNNING] `rustc --crate-name member --edition[..]src/main.rs[..]")
        .run();
    p.change_file("input", "bad");
    cargo(&p, "check")
        .with_status(101)
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn silent_script_rechecks_environment_and_metadata() {
    let p = project()
        .file(
            "Cargo.toml",
            &format!("{MANIFEST}\n[dependencies]\ndep = {{ path = 'dep' }}"),
        )
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            r#"fn main() {
            assert!(std::env::var("DEP_NATIVE_FLAG").unwrap() == "ok", "changed native flag");
            assert!(std::env::var_os("SCRIPT_OPTION").is_none(), "changed script option");
        }"#,
        )
        .file(
            "dep/Cargo.toml",
            r#"
            [package]
            name = "dep"
            version = "0.1.0"
            edition = "2021"
            links = "native"
        "#,
        )
        .file("dep/src/lib.rs", "")
        .file(
            "dep/build.rs",
            r#"fn main() {
            println!("cargo::rerun-if-changed=mode");
            println!("cargo::metadata=flag={}", std::fs::read_to_string("mode").unwrap());
        }"#,
        )
        .file("dep/mode", "ok")
        .build();
    executes(&p);
    cargo(&p, "check")
        .with_stderr_contains("[FRESH] member [..]")
        .run();
    p.change_file("new-input", "changed");
    cargo(&p, "check")
        .env("SCRIPT_OPTION", "changed")
        .with_status(101)
        .with_stderr_contains("  changed script option")
        .run();
    cargo(&p, "check").run();
    p.change_file("dep/mode", "bad");
    cargo(&p, "check")
        .with_status(101)
        .with_stderr_contains("  changed native flag")
        .run();
}

#[cargo_test]
fn silent_script_keeps_ordinary_freshness() {
    for (name, body) in [
        (
            "withheld",
            r#"std::fs::write("../outside", "effect").unwrap();"#,
        ),
        ("collected", ""),
        ("changed", ""),
    ] {
        let p = project()
            .at(name)
            .file("Cargo.toml", MANIFEST)
            .file("src/lib.rs", "")
            .file("build.rs", &format!("fn main() {{ {body} }}"))
            .build();
        executes(&p);
        if name == "collected" {
            p.cargo("clean gc -Zgc --max-shared-storage-size=0")
                .args(&["-Zbuild-cache", "-Zshared-object-storage"])
                .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
                .run();
        } else if name == "changed" {
            p.change_file("build.rs", r#"fn main() { println!("ordinary output"); }"#);
            cargo(&p, "check").with_stderr_contains(RUN).run();
        }
        cargo(&p, "check")
            .with_stderr_contains("[FRESH] member [..]")
            .run();
    }
}

#[cargo_test]
fn silent_script_uses_overridden_metadata() {
    let p = project()
        .file(
            "Cargo.toml",
            &format!("{MANIFEST}\n[dependencies]\ndep = {{ path = 'dep' }}"),
        )
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            r#"fn main() {
            assert_eq!(std::env::var("DEP_NATIVE_FLAG").unwrap(), "ok");
        }"#,
        )
        .file(
            "dep/Cargo.toml",
            r#"
            [package]
            name = "dep"
            version = "0.1.0"
            edition = "2021"
            links = "native"
        "#,
        )
        .file("dep/src/lib.rs", "")
        .file("dep/build.rs", "invalid")
        .file(
            ".cargo/config.toml",
            &format!(
                "[target.{}.native]\nflag = 'ok'",
                cargo_test_support::rustc_host()
            ),
        )
        .build();
    executes(&p);
    cargo(&p, "check")
        .with_stderr_contains("[FRESH] member [..]")
        .run();
    p.change_file("new-input", "changed");
    cargo(&p, "check")
        .with_stderr_contains("[FRESH] member [..]")
        .run();

    // The exclusion affects the library, but the script has no executable
    // or restored output. Its fingerprint describes only the override.
    let mut hashes =
        p.glob("target/debug/build/dep/*/fingerprint/run-build-script-build-script-build");
    let marker = hashes.next().unwrap().unwrap();
    assert!(hashes.next().is_none());
    let before = p.read_file(&marker);
    cargo(&p, "check")
        .args(&["--config", "storage.build-cache-local-packages=['dep']"])
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name dep [..]")
        .run();
    assert_eq!(before, p.read_file(marker));
}

#[cargo_test]
fn generated_source() {
    let first = worktree("first", GENERATE, INCLUDE);
    executes(&first);
    cargo(&first, "check")
        .with_stderr_contains("[FRESH] member v0.1.0 ([ROOT]/first)")
        .run();
    reuses(&worktree("second", GENERATE, INCLUDE));

    // The files have a single place.
    assert_eq!(folders().len(), 1);
    assert!(
        first
            .glob("target/debug/build/**/value.rs")
            .next()
            .is_none()
    );
}

#[cargo_test]
fn changed_input() {
    executes(&worktree("first", GENERATE, INCLUDE));
    let second = worktree("second", GENERATE, INCLUDE);
    second.change_file("input", "43");
    executes(&second);
    // The result of the first worktree is still available.
    second.change_file("input", "42");
    reuses(&second);
    assert_eq!(folders().len(), 2);
}

// Resolving OUT_DIR probes the build root. Other compiler jobs must not
// create and remove temporary search paths there while the script runs.
#[cfg(unix)]
#[cargo_test]
fn compiler_projections_stay_below_the_unit_fingerprint() {
    concurrent_workspace_units("check", "target/debug/build/viewer/*/out/*.rmeta", false);
}

#[cfg(unix)]
#[cargo_test]
fn resolving_out_dir_during_sibling_artifact_publication() {
    // Linking the sibling into the profile changes the ctime of an ancestor
    // probed by canonicalize, even though its mode and location are unchanged.
    concurrent_workspace_units("build", "target/debug/viewer", false);
}

#[cfg(unix)]
#[cargo_test]
fn resolving_linked_out_dir_during_sibling_artifact_publication() {
    concurrent_workspace_units("build", "target/debug/viewer", true);
}

#[cfg(unix)]
fn concurrent_workspace_units(command: &str, sibling_artifact: &str, linked: bool) {
    // Cargo only passes -Ldependency for indirect dependencies.
    Package::new("indirect", "1.0.0").publish();
    Package::new("direct", "1.0.0")
        .dep("indirect", "1")
        .publish();
    // Hold the observer across an independent crate's compilation. Each
    // script waits only on a private file, invisible to the cache key.
    const HOLD: &str = r#"
        let waiting = out.join("waiting");
        std::fs::write(&waiting, "").unwrap();
        let start = std::time::Instant::now();
        while waiting.exists() {
            assert!(start.elapsed().as_secs() < 30);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    "#;
    let tree = |name| {
        let script = format!("assert!(out.canonicalize().unwrap().is_dir()); {HOLD} {GENERATE}");
        let p = worktree(name, &script, INCLUDE);
        p.change_file(
            "Cargo.toml",
            &format!("{MANIFEST}\n[workspace]\nmembers = ['viewer']\n"),
        );
        p.change_file(
            "viewer/Cargo.toml",
            r#"
            [package]
            name = "viewer"
            version = "1.0.0"
            edition = "2021"
            [dependencies]
            direct = "1"
        "#,
        );
        if linked {
            std::fs::create_dir(p.root().join("real")).unwrap();
            std::os::unix::fs::symlink("real", p.root().join("target")).unwrap();
        }
        if command == "build" {
            // Only final artifacts are linked into the profile by default.
            p.change_file("viewer/src/main.rs", "fn main() {}");
        } else {
            p.change_file("viewer/src/lib.rs", "");
        }
        p.change_file(
            "viewer/build.rs",
            &format!(
                r#"fn main() {{
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            {HOLD}
        }}"#
            ),
        );
        p
    };
    let first = tree("first");
    let log = first.root().with_extension("log");
    let mut child = cargo(&first, &format!("{command} --workspace -j2"))
        .build_command()
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let mut wait_for = |pattern: &str| loop {
        if let Some(path) = first.glob(pattern).next() {
            break path.unwrap();
        }
        assert!(
            child.try_wait().unwrap().is_none() && start.elapsed().as_secs() < 30,
            "waiting for {pattern}: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let observer = wait_for("target/debug/build/member/*/out/waiting");
    let viewer = wait_for("target/debug/build/viewer/*/out/waiting");
    std::fs::remove_file(viewer).unwrap();
    wait_for(sibling_artifact);
    std::fs::remove_file(observer).unwrap();
    let mut output = child.wait_with_output().unwrap();
    output.stderr = std::fs::read(log).unwrap();
    // Metadata consumers use a temporary projection. A linked binary
    // searches the object directory and publishes into the shared profile.
    let dependency = if command == "check" {
        "fingerprint/.tmp[..]"
    } else {
        "indirect/[HASH]/out [..]"
    };
    execs()
        .with_stderr_contains(&format!(
            "[RUNNING] `rustc --crate-name viewer [..] -L [..]dependency=[..]/{dependency}"
        ))
        .run_output(&output);
    assert!(
        first
            .glob("target/debug/build/**/fingerprint/.tmp*")
            .next()
            .is_none()
    );
    let second = tree("second");
    if command == "check" {
        reuses(&second);
    } else {
        cargo(&second, "build")
            .with_stderr_does_not_contain(RUN)
            .with_stderr_does_not_contain(COMPILE)
            .run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn observed_package_root_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let script = r#"
        use std::os::unix::fs::MetadataExt;
        let root = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
        let value = std::fs::metadata(root).unwrap().mode() & 0o777;
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    let tree = |name, mode| {
        let p = worktree(name, script, INCLUDE);
        std::fs::set_permissions(p.root(), std::fs::Permissions::from_mode(mode)).unwrap();
        p
    };
    executes(&tree("first", 0o750));
    reuses(&tree("same", 0o750));
    executes(&tree("private", 0o700));
    reuses(&tree("again", 0o700));
}

#[cargo_test]
fn inspection_distinguishes_plain_and_missing_paths_from_links() {
    let run = |root: &str, kind: &str| {
        let p = worktree(
            root,
            r#"
                let kind = match std::fs::symlink_metadata("probe") {
                    Ok(m) if m.is_symlink() => 1,
                    Ok(_) => 2,
                    Err(_) => 3,
                };
                // A failed open also records absence in the same input slot.
                let opened = std::fs::File::open("probe").is_ok();
                std::fs::create_dir(out.join("dir")).unwrap();
                std::fs::write(out.join("dir/value.rs"),
                    format!("pub const VALUE: (u32, bool) = ({kind}, {opened});")).unwrap();
            "#,
            INCLUDE,
        );
        match kind {
            "plain" => p.change_file("probe", "42"),
            "missing" => {}
            target => std::os::unix::fs::symlink(target, p.root().join("probe")).unwrap(),
        }
        p
    };
    executes(&run("first", "plain"));
    reuses(&run("same", "plain"));
    // The followed file has identical bytes, permissions, size and link count.
    executes(&run("linked", "input"));
    executes(&run("absent", "missing"));
    reuses(&run("still-absent", "missing"));
    executes(&run("dangling", "nonexistent"));
    reuses(&run("absent-again", "missing"));
}

#[cargo_test]
fn same_files_from_another_script() {
    executes(&worktree("first", GENERATE, INCLUDE));
    let script = format!("{GENERATE} eprintln!(\"message\");");
    let second = worktree("second", &script, INCLUDE);
    assert_member_miss(
        cargo(&second, "check").with_stderr_contains(COMPILE),
        "request-mismatch",
    );
    assert_eq!(folders().len(), 1);
}

#[cargo_test]
fn output_with_locations() {
    // Each worktree gets its own location, which matters to the library.
    let script = r#"
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo::rerun-if-changed={dir}/input");
        println!("cargo::rustc-env=OUTPUT={}", out.display());
        println!("cargo::warning=in {dir}");
    "#;
    let library = r#"pub const OUTPUT: &str = env!("OUTPUT");"#;
    executes(&worktree("first", script, library));
    let second = worktree("second", script, library);
    cargo(&second, "check")
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain(COMPILE)
        .with_stderr_contains("[WARNING] member@0.1.0: in [ROOT]/second")
        .run();
}

/// A script whose files contain the path of `OUT_DIR`.
const EMBED: &str = r#"
    let value = out.join("data");
    std::fs::write(&value, "text").unwrap();
    std::fs::write(out.join("lib.rs"), format!("pub static DATA: &str = include_str!({value:?});"));
"#;
const EMBEDDED: &str = r#"include!(concat!(env!("OUT_DIR"), "/lib.rs"));"#;

#[cargo_test]
fn files_with_the_output_directory() {
    let first = worktree("first", EMBED, EMBEDDED);
    executes(&first);
    assert!(folders().is_empty());
    // The files are created again in a place that remains.
    let second = worktree("second", EMBED, EMBEDDED);
    assert_member_miss(
        cargo(&second, "check").with_stderr_contains(COMPILE),
        "no-match",
    );
    assert_eq!(folders().len(), 1);
    reuses(&worktree("third", EMBED, EMBEDDED));
    // The first worktree keeps its own files.
    cargo(&first, "check")
        .with_stderr_contains("[FRESH] member v0.1.0 ([ROOT]/first)")
        .run();
}

#[cargo_test]
fn script_that_needs_the_build_directory() {
    let script = r#"
        std::fs::write(out.join("path"), out.to_str().unwrap()).unwrap();
        assert!(out.components().any(|part| part.as_os_str() == "debug"));
    "#;
    let count = |p: &Project, reason| {
        assert_member_miss(&mut cargo(p, "check"), reason);
        assert!(folders().is_empty());
    };
    count(&worktree("first", script, ""), "empty-index");
    // The failed permanent folder attempt records a local-only result.
    count(&worktree("second", script, ""), "no-match");
    count(&worktree("third", script, ""), "no-match");
}

fn member_script_record(stderr: &str) -> serde_json::Value {
    stderr
        .lines()
        .filter_map(|line| line.split_once("build-cache-unit-v1 "))
        .map(|(_, json)| serde_json::from_str::<serde_json::Value>(json).unwrap())
        .find(|unit| {
            unit["identity"]["mode"] == "run-custom-build"
                && unit["identity"]["package"] == "member"
        })
        .unwrap_or_else(|| panic!("no build script record for member in {stderr}"))
}

fn assert_member_miss(cmd: &mut Execs, reason: &str) {
    let output = cmd
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(RUN)
        .run();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        member_script_record(&stderr)["decision"],
        serde_json::json!({"outcome":"miss","reason":reason}),
        "{stderr}"
    );
}

#[cargo_test]
fn missing_script_manifest() {
    let first = worktree("first", GENERATE, INCLUDE);
    executes(&first);
    // Leave the lookup index and compiler manifests intact.
    let script = first
        .glob(paths::cargo_home().join("storage/v2/manifests/*/*"))
        .map(Result::unwrap)
        .find(|path| {
            let bytes = std::fs::read(path).unwrap();
            let manifest: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            manifest["payload"]["evidence"].is_object()
        })
        .unwrap();
    std::fs::remove_file(script).unwrap();
    let second = worktree("second", GENERATE, INCLUDE);
    assert_member_miss(&mut cargo(&second, "check"), "manifest-unavailable");
    reuses(&worktree("third", GENERATE, INCLUDE));
}

#[cargo_test]
fn report_observed_script_lookups() {
    let script = format!(
        r#"println!("cargo::rerun-if-env-changed=PRIVATE_SCRIPT_OPTION");
           {GENERATE}"#
    );
    let run = |root: &str, input: &str, option: &str, reason: Option<&str>| {
        let p = worktree(root, &script, INCLUDE);
        p.change_file("input", input);
        let output = cargo(&p, "check")
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .env("PRIVATE_SCRIPT_OPTION", option)
            .run();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let script = member_script_record(&stderr);
        let record = script.to_string();
        assert!(!record.contains("PRIVATE_SCRIPT_OPTION"));
        assert!(!record.contains(option));
        assert!(!record.contains(root));
        let expected = match reason {
            Some(reason) => serde_json::json!({"outcome": "miss", "reason": reason}),
            None => serde_json::json!({"outcome": "installed"}),
        };
        assert_eq!(script["decision"], expected, "{stderr}");
    };
    run("private-cold", "42", "private-a", Some("empty-index"));
    run("private-hit", "42", "private-a", None);
    run(
        "private-env",
        "42",
        "private-b",
        Some("environment-mismatch"),
    );
    // Only one candidate matches the environment. Check both orders.
    run("private-file-a", "43", "private-a", Some("changed-inputs"));
    run("private-file-b", "43", "private-b", Some("changed-inputs"));
    run("private-fallback", "42", "private-a", None);
}

#[cargo_test]
fn environment() {
    let script = r#"
        let _input = std::fs::read("input").unwrap();
        if let Ok(value) = std::env::var("SCRIPT_OPTION") {
            std::fs::write(out.join("option"), value).unwrap();
        }
    "#;
    let check = |root: &str, input: &str, value: Option<&str>| {
        let p = worktree(root, script, "");
        p.change_file("input", input);
        let mut cmd = cargo(&p, "check");
        cmd.env("UNRELATED_OPTION", root)
            .env("CARGO_LOG", "cargo::build_cache_report=debug");
        if let Some(value) = value {
            cmd.env("SCRIPT_OPTION", value);
        } else {
            cmd.env_remove("SCRIPT_OPTION");
        }
        cmd
    };
    check("first", "42", None).with_stderr_contains(RUN).run();
    check("same", "42", None)
        .with_stderr_does_not_contain(RUN)
        .run();
    check("different", "43", None)
        .with_stderr_contains(RUN)
        .run();
    // The script never declared the variable. The candidate with matching
    // files gets as far as the scan for new names, regardless of index order.
    assert_member_miss(&mut check("new", "42", Some("1")), "environment-mismatch");
    check("same-value", "42", Some("1"))
        .with_stderr_does_not_contain(RUN)
        .run();
    check("other-value", "42", Some("2"))
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn shared_script_output_requires_the_current_directives_and_receipt() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let producer = worktree("producer", GENERATE, INCLUDE);
    executes(&producer);
    for damage in ["missing", "changed", "linked", "directives"] {
        let p = worktree(damage, GENERATE, INCLUDE);
        reuses(&p);
        let record = p
            .glob(p.build_dir().join("debug/build/**/root-output"))
            .next()
            .unwrap()
            .unwrap();
        let receipt = record.with_file_name("shared-output-v1");
        assert_eq!(fs::metadata(&receipt).unwrap().len(), 64);
        match damage {
            "missing" => fs::remove_file(&receipt).unwrap(),
            "changed" => fs::write(&receipt, "0".repeat(64)).unwrap(),
            "linked" => {
                let other = receipt.with_file_name("other");
                fs::rename(&receipt, &other).unwrap();
                symlink(&other, &receipt).unwrap();
            }
            "directives" => {
                let stdout = record.with_file_name("stdout");
                let mut prior = fs::read(&stdout).unwrap();
                prior.extend_from_slice(b"cargo::rustc-env=UNEXPECTED=yes\n");
                fs::write(stdout, prior).unwrap();
            }
            _ => unreachable!(),
        }
        p.cargo("check -v")
            .masquerade_as_nightly_cargo(&["trim-paths"])
            .with_stderr_contains(RUN)
            .run();
        assert!(
            !std::path::Path::new(&p.read_file(&record))
                .starts_with(paths::cargo_home().join("storage"))
        );
    }
}

#[cargo_test]
fn same_target_rechecks_sealed_output_after_consumer_edit() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let cached = worktree("cached", GENERATE, INCLUDE);
    let plain = worktree("plain", GENERATE, INCLUDE);
    executes(&cached);
    reuses(&plain);
    let plain_check = || {
        let mut cmd = plain.cargo("check -v");
        cmd.masquerade_as_nightly_cargo(&["trim-paths"]);
        cmd
    };
    plain_check()
        .with_stderr_contains("[FRESH] member v0.1.0 ([ROOT]/plain)")
        .run();

    // Both targets use the same folder. Preserve the seal, length and mtime.
    let [folder] = folders().try_into().unwrap();
    let file = folder.join("dir/value.rs");
    let metadata = file.metadata().unwrap();
    let time = filetime::FileTime::from_last_modification_time(&metadata);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&file, "pub const VALUE: u32 = 43;").unwrap();
    fs::set_permissions(&file, metadata.permissions()).unwrap();
    filetime::set_file_mtime(&file, time).unwrap();

    // Neither edit changes a watched input. Compiling stale generated code fails.
    let edited = format!("{INCLUDE}\nconst _: () = assert!(VALUE == 42);");
    plain.change_file("src/lib.rs", &edited);
    plain_check().with_stderr_contains(COMPILE).run();
    cached.change_file("src/lib.rs", &edited);
    cargo(&cached, "check").with_stderr_contains(COMPILE).run();
}

#[cargo_test]
fn missing_folder() {
    let p = worktree("first", GENERATE, INCLUDE);
    executes(&p);
    let [folder] = folders().try_into().unwrap();
    make_writable(&folder);
    std::fs::remove_dir_all(&folder).unwrap();
    // The storage still has the files.
    reuses(&p);
    assert_eq!(folders(), [folder]);
}

#[cargo_test]
fn incomplete_folder() {
    executes(&worktree("first", GENERATE, INCLUDE));
    let [folder] = folders().try_into().unwrap();
    make_writable(&folder);
    std::fs::remove_file(folder.join("dir/value.rs")).unwrap();
    std::fs::write(folder.join("unexpected"), "").unwrap();
    reuses(&worktree("second", GENERATE, INCLUDE));
    assert!(folder.join("dir/value.rs").exists());
    assert!(!folder.join("unexpected").exists());
}

#[cargo_test]
fn damaged_sealed_folder_does_not_replace_local_script_output() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    let script = r#"
        let value = std::fs::read_to_string("input").unwrap();
        std::fs::write(out.join("value.rs"), value.trim()).unwrap();
    "#;
    let library = r#"
        const VALUE: u32 = include!(concat!(env!("OUT_DIR"), "/value.rs"));
        const _: () = assert!(VALUE == 42);
    "#;
    executes(&worktree("first", script, library));
    let [folder] = folders().try_into().unwrap();
    let file = folder.join("value.rs");
    let metadata = file.metadata().unwrap();
    assert!(metadata.permissions().readonly());
    let time = filetime::FileTime::from_last_modification_time(&metadata);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&file, "43").unwrap();
    fs::set_permissions(&file, metadata.permissions()).unwrap();
    filetime::set_file_mtime(&file, time).unwrap();

    let check = |root: &str, input: &str, reason: &str| {
        let p = worktree(root, script, library);
        p.change_file("input", input);
        assert_member_miss(&mut cargo(&p, "check"), reason);
        let record = p
            .glob(p.build_dir().join("debug/build/**/root-output"))
            .next()
            .unwrap()
            .unwrap();
        let out = PathBuf::from(p.read_file(record));
        assert!(out.starts_with(p.build_dir()));
        assert_eq!(p.read_file(out.join("value.rs")), "42");
        // The first worktree can still be using this folder.
        assert!(folder.metadata().unwrap().permissions().readonly());
        assert_eq!(fs::read_to_string(&file).unwrap(), "43");
    };
    // Reject both the cached run and placement of the freshly generated file.
    check("restore", "42", "stage-error");
    // A different watched input produces the same content-based folder name.
    check("rerun", "42\n", "changed-inputs");
}

fn make_writable(folder: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;

    for directory in [folder.to_owned(), folder.join("dir")] {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[cargo_test]
fn local_result() {
    let script = format!("{GENERATE} std::fs::write(\"effect\", \"\").unwrap();");
    executes(&worktree("first", &script, INCLUDE));
    // The script runs again, but the library finds the same files.
    let second = worktree("second", &script, INCLUDE);
    cargo(&second, "check")
        .with_stderr_contains(RUN)
        .with_stderr_does_not_contain(COMPILE)
        .run();
    cargo(&second, "check")
        .with_stderr_contains("[FRESH] member v0.1.0 ([ROOT]/second)")
        .run();
    assert_eq!(folders().len(), 1);
}

#[cargo_test]
fn effect_in_the_build_directory() {
    // The other file can depend on the location of `OUT_DIR`.
    let script = format!("{GENERATE} std::fs::write(out.join(\"../effect\"), \"\").unwrap();");
    executes(&worktree("first", &script, INCLUDE));
    executes(&worktree("second", &script, INCLUDE));
    assert!(folders().is_empty());
}

#[cargo_test]
fn failing_script() {
    let script = format!("{GENERATE} eprintln!(\"some reason\"); std::process::exit(3);");
    for root in ["first", "second"] {
        cargo(&worktree(root, &script, INCLUDE), "check")
            .with_status(101)
            .with_stderr_contains("[ERROR] failed to run custom build command for `member [..]`")
            .with_stderr_contains("  process didn't exit successfully: `[..]` ([EXIT_STATUS]: 3)")
            .with_stderr_contains("  some reason")
            .run();
    }
    assert!(folders().is_empty());
}

#[cargo_test]
fn concurrent_builds() {
    for (case, script, library) in [("generate", GENERATE, INCLUDE), ("embed", EMBED, EMBEDDED)] {
        let worktrees: Vec<_> = (0..4)
            .map(|n| worktree(&format!("{case}-{n}"), script, library))
            .collect();
        // The second round has a result to reuse.
        for _ in 0..2 {
            check_at_once(&worktrees, |_, _| {});
        }
        reuses(&worktree(&format!("{case}-last"), script, library));
    }
    assert_eq!(folders().len(), 2);
}

/// Build all worktrees at the same time and return their messages.
fn check_at_once(
    worktrees: &[Project],
    configure: impl Fn(usize, &mut std::process::Command),
) -> Vec<String> {
    let builds: Vec<_> = (worktrees.iter().enumerate())
        .map(|(n, p)| {
            p.cargo("clean").run();
            let mut build = cargo(p, "check").build_command();
            configure(n, &mut build);
            build.stdout(Stdio::piped()).stderr(Stdio::piped());
            build.spawn().unwrap()
        })
        .collect();
    (builds.into_iter())
        .map(|build| {
            let output = build.wait_with_output().unwrap();
            execs().run_output(&output);
            String::from_utf8(output.stderr).unwrap()
        })
        .collect()
}

fn count(messages: &[String], text: &str) -> usize {
    messages
        .iter()
        .filter(|message| message.contains(text))
        .count()
}

/// Long enough for the other builds to need the result in the meantime.
const SLEEP: &str = "std::thread::sleep(std::time::Duration::from_secs(2));";
const WAITS: &str = "note: waiting for another build that runs the build script of `member";

#[cargo_test]
fn nested_restore_shares_a_completed_folder_with_another_reader() {
    executes(&worktree("first", GENERATE, INCLUDE));
    let folder = folders().pop().unwrap();
    let lock = folder
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".locks/out")
        .join(format!(
            "{}.lock",
            folder.file_name().unwrap().to_str().unwrap()
        ));
    let reader = std::fs::File::open(&lock).unwrap();
    reader.try_lock_shared().unwrap();
    let (done, release) = std::sync::mpsc::channel();
    let unlock = std::thread::spawn(move || {
        let _ = release.recv_timeout(std::time::Duration::from_secs(60));
        drop(reader);
    });
    let other = worktree("second", GENERATE, INCLUDE);
    cargo(&other, "check")
        .env("OUT_DIR", paths::root().join("parent"))
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain(COMPILE)
        .run();
    done.send(()).unwrap();
    unlock.join().unwrap();
}

#[cargo_test]
fn nested_scheduling_hint_stays_private_to_cargo() {
    let body = format!(
        r#"
        assert!(std::env::var_os("__CARGO_VIRTUAL_NESTED_SCRIPT").is_none());
        {GENERATE}
    "#
    );
    let first = worktree("first", &body, INCLUDE);
    cargo(&first, "check")
        .env("__CARGO_VIRTUAL_NESTED_SCRIPT", "1")
        .with_stderr_contains(RUN)
        .run();
    reuses(&worktree("second", &body, INCLUDE));
}

// Cargo must not wait for a build script that's waiting for Cargo.
// Exercise both the scheduler's trusted lease and the observed worker turn.
enum RecursiveScript {
    Observed,
    FixedFolder,
    Trusted,
    TrustedWithGuard,
    TrustedWithDifferentInput,
}

fn recursive_script(script: RecursiveScript) {
    let fixed = matches!(script, RecursiveScript::FixedFolder);
    let guarded = matches!(script, RecursiveScript::TrustedWithGuard);
    let different = matches!(script, RecursiveScript::TrustedWithDifferentInput);
    let trusted = guarded || different || matches!(script, RecursiveScript::Trusted);
    let script = r#"
        use std::time::{Duration, Instant};
        fn main() {
            let out = std::env::var("OUT_DIR").unwrap();
            if out.contains("/nested-check-dir/") {
                return;
            }
            if FIXED {
                // On the second build the parent writes directly into a
                // permanent folder. Its child must use a local fallback.
                std::fs::write(std::path::Path::new(&out).join("path"), &out).unwrap();
                if out.ends_with("/out") {
                    return;
                }
            }
            let mut cmd = std::process::Command::new(std::env::var_os("CARGO").unwrap());
            let cwd = std::env::current_dir().unwrap();
            cmd.args(["check", "-Zbuild-cache", "--target-dir"])
                .arg(cwd.parent().unwrap().join("nested-check-dir"));
            if TRUSTED {
                cmd.arg("-Zbuild-cache-script=member");
            }
            if DIFFERENT {
                cmd.env("PROBE_MODE", "child");
            }
            if GUARDED {
                cmd.env_remove("OUT_DIR");
            }
            let mut child = cmd.env_remove("CARGO_MANIFEST_DIR")
                .stderr(std::process::Stdio::piped()).spawn().unwrap();
            let err = child.stderr.take().unwrap();
            let log = std::thread::spawn(|| std::io::read_to_string(err).unwrap());
            let start = Instant::now();
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    let text = log.join().unwrap();
                    assert!(status.success(), "{text}");
                    assert!(!text.contains("waiting for build cache lease"), "{text}");
                    if FIXED {
                        assert!(text.contains("script output folder is busy"), "{text}");
                    } else if DIFFERENT {
                        assert!(!text.contains("skipping a busy build script lease"), "{text}");
                    } else if TRUSTED {
                        assert!(text.contains("skipping a busy build script lease"), "{text}");
                    } else {
                        assert!(text.contains("without waiting for a busy turn"), "{text}");
                    }
                    break;
                }
                if start.elapsed() >= Duration::from_secs(20) {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("nested Cargo is waiting for a build script in its parent");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if FIXED {
                std::fs::write("finished", "yes").unwrap();
            }
        }
    "#
    .replace("FIXED", &fixed.to_string())
    .replace("TRUSTED", &trusted.to_string())
    .replace("DIFFERENT", &different.to_string())
    .replace("GUARDED", &guarded.to_string());
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nresolver='2'\nmembers=['member']",
        )
        .file(
            "member/Cargo.toml",
            "[package]\nname='member'\nversion='1.0.0'\nedition='2024'",
        )
        .file("member/src/lib.rs", "")
        .file("member/build.rs", &script)
        .build();
    let check = |target| {
        let mut check = p.cargo("check -Zbuild-cache");
        if trusted {
            check.arg("-Zbuild-cache-script=member");
        }
        if different {
            check
                .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_TRACK", "PROBE_MODE")
                .env("PROBE_MODE", "parent");
        }
        if guarded {
            check.env("__CARGO_VIRTUAL_ACTIVE_OUTPUTS", "/ancestor");
        }
        check
            .args(&["--target-dir", target])
            .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
            .env(
                "CARGO_LOG",
                "cargo::compiler::job_queue::leases=debug,cargo::shared_storage::build_cache=debug",
            )
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .run();
    };
    check("target");
    if fixed {
        assert!(!p.root().join("member/finished").exists());
        check("another-target");
        assert_eq!(p.read_file("member/finished"), "yes");
    }
}

#[cargo_test]
fn observed_recursive_script() {
    recursive_script(RecursiveScript::Observed);
}

#[cargo_test]
fn trusted_recursive_script() {
    recursive_script(RecursiveScript::Trusted);
}

#[cargo_test]
fn tracked_recursive_script_uses_a_separate_lease() {
    recursive_script(RecursiveScript::TrustedWithDifferentInput);
}

#[cargo_test]
fn guarded_recursive_script() {
    recursive_script(RecursiveScript::TrustedWithGuard);
}

#[cargo_test]
fn fixed_folder_recursive_script() {
    recursive_script(RecursiveScript::FixedFolder);
}

#[cargo_test]
fn nested_build_publishes_an_uncontended_permanent_folder() {
    let first = worktree("first", EMBED, EMBEDDED);
    executes(&first);
    let second = worktree("second", EMBED, EMBEDDED);
    cargo(&second, "check")
        .env("OUT_DIR", paths::root().join("parent"))
        .with_stderr_contains(RUN)
        .run();
    assert_eq!(folders().len(), 1);
    reuses(&worktree("third", EMBED, EMBEDDED));
}

#[cargo_test]
fn concurrent_builds_run_a_script_once() {
    let script = format!("{SLEEP} {GENERATE}");
    let worktrees = [0, 1, 2, 3].map(|n| worktree(&format!("build-{n}"), &script, INCLUDE));
    let messages = check_at_once(&worktrees, |_, _| {});
    assert_eq!(count(&messages, "build_script_build`"), 1, "{messages:#?}");
}

#[cargo_test]
fn nobody_waits_for_a_script_with_other_inputs() {
    let script = format!("{SLEEP} println!(\"{{:?}}\", std::env::var(\"SOME_INPUT\"));");
    let worktrees = [0, 1].map(|n| worktree(&format!("build-{n}"), &script, ""));
    let messages = check_at_once(&worktrees, |n, build| {
        build.env("SOME_INPUT", n.to_string());
    });
    assert_eq!(count(&messages, "build_script_build`"), 2);
    assert_eq!(count(&messages, WAITS), 0, "{messages:#?}");
}

/// The script can start a compiler, which Cargo only knows afterwards.
#[cargo_test]
fn nobody_waits_for_a_script_in_another_native_environment() {
    let script = format!("{SLEEP} {GENERATE}");
    let worktrees = [0, 1].map(|n| worktree(&format!("build-{n}"), &script, INCLUDE));
    let messages = check_at_once(&worktrees, |n, build| {
        build.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", n.to_string());
    });
    assert_eq!(count(&messages, WAITS), 0, "{messages:#?}");
}

#[cargo_test]
fn nobody_waits_again_for_a_script_with_a_local_result() {
    let script = format!("{SLEEP} {GENERATE} std::fs::write(\"effect\", \"\").unwrap();");
    let worktrees = [0, 1].map(|n| worktree(&format!("build-{n}"), &script, INCLUDE));
    let messages = check_at_once(&worktrees, |_, _| {});
    assert_eq!(count(&messages, "build_script_build`"), 2);
    let messages = check_at_once(&worktrees, |_, _| {});
    assert_eq!(count(&messages, "build_script_build`"), 2);
    assert_eq!(count(&messages, WAITS), 0, "{messages:#?}");
}

#[cargo_test]
fn nobody_waits_again_for_an_unobserved_script() {
    // A failed lookup beyond PATH_MAX makes observation incomplete.
    let script = format!(
        r#"{SLEEP} {GENERATE}
        assert!(std::fs::metadata("x".repeat(8192)).is_err());
    "#
    );
    let worktrees = [0, 1].map(|n| worktree(&format!("build-{n}"), &script, INCLUDE));
    for round in 0..2 {
        let messages = check_at_once(&worktrees, |_, _| {});
        assert_eq!(count(&messages, "build_script_build`"), 2, "{messages:#?}");
        assert_eq!(
            count(&messages, "could not be observed"),
            2,
            "{messages:#?}"
        );
        if round == 0 {
            // Verify the marker even if the first two processes happened
            // to run sequentially on a busy host.
            assert!(
                worktrees[0]
                    .glob(paths::cargo_home().join("storage/v2/.locks/leases/*/*.lock"))
                    .any(|lock| lock.unwrap().metadata().unwrap().len() != 0)
            );
        } else {
            assert_eq!(count(&messages, WAITS), 0, "{messages:#?}");
        }
    }
}

#[cargo_test]
fn workspace_exclusion_reruns_a_restored_script_once() {
    let script = GENERATE.replace("create_dir(", "create_dir_all(");
    executes(&worktree("producer", &script, INCLUDE));
    let p = worktree("other", &script, INCLUDE);
    reuses(&p);
    p.change_file(
        "Cargo.toml",
        &format!("{MANIFEST}\n[workspace.build-cache.package.member]\nshare = false\n"),
    );
    executes(&p);
    cargo(&p, "check")
        .with_stderr_does_not_contain(RUN)
        .with_stderr_contains("[FRESH] member [..]")
        .run();
}

#[cargo_test]
fn sharing_policy() {
    let policy = "[workspace.build-cache.package.member]\nshare = false";
    for root in ["first", "second"] {
        let p = worktree(root, GENERATE, INCLUDE);
        p.change_file("Cargo.toml", &format!("{MANIFEST}\n{policy}"));
        executes(&p);
    }
}

fn native_package(body: &str) {
    native_package_builder(body).publish();
}

fn native_package_builder(body: &str) -> Package {
    let mut package = Package::new("generated", "1.0.0");
    package
        .links("native")
        .file(
            "Cargo.toml",
            "[package]\nname='generated'\nversion='1.0.0'\nlinks='native'\nedition='2021'",
        )
        .file(
            "build.rs",
            &format!(
                r#"
            fn main() {{
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("location"), out.as_os_str().as_encoded_bytes()).unwrap();
                {body}
            }}
        "#
            ),
        )
        .file(
            "src/lib.rs",
            r#"pub const DIR: &str = include_str!(concat!(env!("OUT_DIR"), "/location"));"#,
        );
    package
}

fn native_worktree(root: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            &format!("{MANIFEST}\n[dependencies]\ngenerated = '1.0'"),
        )
        .file(
            "src/main.rs",
            r#"fn main(){println!("{}", generated::DIR);}"#,
        )
        .build()
}

const NATIVE: &str = "CARGO_STORAGE_BUILD_CACHE_NATIVE_FOLDERS";

#[cargo_test]
fn native_folder_remap_survives_disabling_allocation() {
    native_package(
        r#"
        std::fs::create_dir(out.join("lib")).unwrap();
        println!("cargo::rustc-link-search=native={}",out.join("lib").display());
    "#,
    );
    let p = native_worktree("first");
    cargo(&p, "check").env(NATIVE, "true").run();
    assert_eq!(folders().len(), 1);
    cargo(&p, "build")
        .env(NATIVE, "false")
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_does_not_contain("[..]native-links[..]")
        .with_stderr_does_not_contain(RUN)
        .with_stderr_contains("[RUNNING] `rustc --crate-name generated [..]--remap-path-prefix=[..]/native-out=/cargo/native-out[..]")
        .run();
}

#[cargo_test]
fn native_remap_without_build_cache() {
    native_package("");
    let p = native_worktree("first");
    cargo(&p, "check").env(NATIVE, "true").run();
    assert_eq!(folders().len(), 1);
    p.cargo("build -v")
        .masquerade_as_nightly_cargo(&["trim-paths"])
        .with_stderr_does_not_contain(RUN)
        .with_stderr_contains("[RUNNING] `rustc --crate-name generated [..]--remap-path-prefix=[..]/native-out=/cargo/native-out[..]")
        .run();
}

#[cargo_test]
fn native_folder_off_keeps_remaps_stable_under_unit_locks() {
    let p = worktree("ordinary", GENERATE, INCLUDE);
    for command in ["check", "build"] {
        p.cargo(command)
            .args(&["-v", "-Zbuild-cache", "-Zfine-grain-locking"])
            .masquerade_as_nightly_cargo(&["build-cache", "fine-grain-locking"])
            .env(NATIVE, "false")
            .with_stderr_contains(COMPILE)
            .with_stderr_does_not_contain(
                "[..]--remap-path-prefix=[..]/native-out=/cargo/native-out[..]",
            )
            .run();
    }
}

#[cargo_test]
fn native_producer_rechecks_its_own_sealed_output() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    native_package("");
    let p = native_worktree("producer");
    let build = |cached: bool| {
        if cached {
            let mut cmd = cargo(&p, "build");
            cmd.env(NATIVE, "true");
            cmd
        } else {
            let mut cmd = p.cargo("build -v");
            cmd.masquerade_as_nightly_cargo(&["trim-paths"]);
            cmd
        }
    };
    build(true).with_stderr_contains(RUN).run();
    let record = p
        .glob(p.build_dir().join("debug/build/**/root-output"))
        .next()
        .unwrap()
        .unwrap();
    let output = || PathBuf::from(p.read_file(&record));

    // The cached rebuild produces a second public folder in this same
    // target. Check that folder again with the build cache disabled.
    for cached in [true, false] {
        let original = output();
        assert!(original.starts_with(paths::cargo_home().join("storage/v2/native-out")));
        build(cached)
            .with_stderr_contains("[FRESH] generated [..]")
            .with_stderr_does_not_contain(RUN)
            .run();
        assert_eq!(output(), original);

        let file = original.join("location");
        let metadata = file.metadata().unwrap();
        assert!(metadata.permissions().readonly());
        let time = filetime::FileTime::from_last_modification_time(&metadata);
        let mut damaged = original.as_os_str().as_encoded_bytes().to_vec();
        assert_eq!(fs::read(&file).unwrap(), damaged);
        damaged[0] = b'x';
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&file, &damaged).unwrap();
        fs::set_permissions(&file, metadata.permissions()).unwrap();
        filetime::set_file_mtime(&file, time).unwrap();

        build(cached).with_stderr_contains(RUN).run();
        let replacement = output();
        assert_ne!(replacement, original);
        assert_eq!(
            p.process(p.bin("member")).run().stdout,
            format!("{}\n", replacement.display()).into_bytes()
        );
        assert_eq!(fs::read(file).unwrap(), damaged);
    }
}

#[cargo_test]
fn native_folder_released_after_disabling_allocation() {
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        std::fs::write(out.join("../sibling"),"private").unwrap();
    "#,
    );
    let p = native_worktree("owner");
    cargo(&p, "build").env(NATIVE, "true").run();
    let [dir] = folders().try_into().unwrap();
    assert!(dir.join("../sibling").is_file());
    cargo(&p, "build")
        .env(NATIVE, "false")
        .env("NATIVE_INPUT", "changed")
        .with_stderr_contains(RUN)
        .run();
    assert!(!dir.parent().unwrap().exists());
    let other = native_worktree("uncached");
    cargo(&other, "build").env(NATIVE, "true").run();
    let [dir] = folders().try_into().unwrap();
    assert!(dir.join("../sibling").is_file());
    // A private owner can reuse its writable files without a public receipt.
    other
        .cargo("build -v")
        .masquerade_as_nightly_cargo(&["trim-paths"])
        .with_stderr_contains("[FRESH] generated [..]")
        .with_stderr_does_not_contain(RUN)
        .run();
    assert_eq!(other.read_file(dir.join("../sibling")), "private");
    other
        .cargo("build -v")
        .masquerade_as_nightly_cargo(&["trim-paths"])
        .env("NATIVE_INPUT", "changed")
        .with_stderr_contains(RUN)
        .run();
    assert!(!dir.parent().unwrap().exists());
}

#[cargo_test]
fn virtual_native_folder_private_owner() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        std::fs::write(out.join("../sibling"), "private").unwrap();
    "#,
    );
    let command = |p: &Project| {
        let mut cmd = crate::virtual_paths::virtual_cargo(p, "run");
        cmd.args(&[
            "-v",
            "-Zbuild-cache",
            "--config",
            "virtual-paths.root='/build-vfs'",
        ])
        .env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", "true")
        .env(NATIVE, "true");
        cmd
    };
    let first = native_worktree("first");
    let second = native_worktree("second");
    std::fs::create_dir_all(first.build_dir()).unwrap();
    let other_disk = paths::root().join("debug-disk");
    std::fs::create_dir(&other_disk).unwrap();
    std::os::unix::fs::symlink(&other_disk, first.target_debug_dir()).unwrap();
    let output = command(&first)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name generated [..]--remap-path-prefix=/build-vfs/native-out=/cargo/native-out[..]")
        .with_stdout_contains("/build-vfs/native-out/[..]/out")
        .run()
        .stdout;
    assert_ne!(command(&second).run().stdout, output);
    let collect = || {
        first
            .cargo("clean gc -Zgc --max-shared-storage-size=0")
            .args(&["-Zbuild-cache", "-Zshared-object-storage"])
            .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
            .run();
    };
    collect();
    assert_eq!(folders().len(), 2);
    assert_eq!(command(&first).run().stdout, output);
    assert_ne!(
        command(&first).env("NATIVE_INPUT", "changed").run().stdout,
        output
    );
    assert_eq!(folders().len(), 2);
    second.build_dir().rm_rf();
    collect();
    assert_eq!(folders().len(), 1);
}

#[cargo_test]
fn virtual_native_nested_mount_uses_ordinary_output() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package("");
    let p = native_worktree("first");
    crate::virtual_paths::virtual_cargo(&p, "vfs")
        .env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", "true")
        .env(NATIVE, "true")
        .arg("--")
        .arg(crate::utils::cargo_exe())
        .args(&[
            "run",
            "-Zvirtual-paths",
            "-Zbuild-cache",
            "--target-dir",
            "other",
        ])
        .with_stdout_contains("/cargo/build/[..]/out")
        .run();
    assert!(folders().is_empty());
}

#[cargo_test]
fn virtual_native_adoption_and_toggle() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(r#"std::fs::write(out.join("../local"), "private").unwrap();"#);
    let p = native_worktree("first");
    let output = crate::virtual_paths::virtual_cargo(&p, "vfs")
        .env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", "true")
        .env(NATIVE, "true")
        .arg("--")
        .arg(crate::utils::cargo_exe())
        .args(&["run", "-Zvirtual-paths", "-Zbuild-cache"])
        .with_stdout_contains("/cargo/native-out/[..]/out")
        .run()
        .stdout;
    let run = |enabled| {
        crate::virtual_paths::virtual_cargo(&p, "run -Zbuild-cache")
            .env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", enabled)
            .env(NATIVE, "true")
            .run()
            .stdout
    };
    assert_eq!(run("true"), output);
    let ordinary = run("false");
    assert!(ordinary.starts_with(b"/cargo/build/"), "{ordinary:?}");
    assert_eq!(run("true"), output);
    let [dir] = folders().try_into().unwrap();
    assert!(dir.join("../local").is_file());
}

#[cargo_test]
fn virtual_native_preference_preserves_frozen_inputs() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main(){println!("{}",include_str!("../data"));}"#,
        )
        .file("data", "original")
        .build();
    p.cargo("generate-lockfile").run();
    std::fs::write(
        paths::cargo_home().join("config.toml"),
        "[virtual-paths]\nnative-folders=true\n",
    )
    .unwrap();
    crate::virtual_paths::virtual_cargo(&p, "vfs --session --config virtual-paths.snapshot=true")
        .env("ORIGIN", p.root())
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"printf after > "$ORIGIN/data"
            "$CARGO" run --frozen"#,
        ])
        .with_stdout_data("original\n")
        .run();
    assert_eq!(p.read_file("data"), "after");
    crate::virtual_paths::virtual_cargo(&p,"vfs --config virtual-paths.snapshot=true")
        .env("ORIGIN",p.root())
        .args(&["--","sh","-ec",r#"printf changed > "$ORIGIN/data"
            "$1" run -Zvirtual-paths --target-dir target/alternate --frozen
            "$1" run -Zvirtual-paths --target-dir target/filtered --frozen --config "virtual-paths.commands=['check']""#, "nested"])
        .arg(crate::utils::cargo_exe())
        .with_stdout_data("after\nafter\n").run();
    assert_eq!(p.read_file("data"), "changed");
}

#[cargo_test]
fn virtual_native_outer_preference_preserves_project_settings() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let p = project()
        .file(".cargo/config.toml", "[virtual-paths]\nsnapshot=true")
        .file(
            "src/main.rs",
            r#"fn main(){println!("{}",include_str!("../data"));}"#,
        )
        .file("data", "original")
        .build();
    p.cargo("generate-lockfile").run();
    crate::virtual_paths::virtual_cargo(
        &p,
        "vfs --session --config virtual-paths.native-folders=true",
    )
    .env("ORIGIN", p.root())
    .args(&[
        "--",
        "sh",
        "-ec",
        r#"printf after > "$ORIGIN/data"
            "$CARGO" run --frozen"#,
    ])
    .with_stdout_data("original\n")
    .run();
    crate::virtual_paths::virtual_cargo(&p, "vfs --config virtual-paths.native-folders=true")
        .env("ORIGIN", p.root())
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"printf changed > "$ORIGIN/data"
            "$1" run -Zvirtual-paths --target-dir target/alternate --frozen"#,
            "nested",
        ])
        .arg(crate::utils::cargo_exe())
        .with_stdout_data("after\n")
        .run();
    assert_eq!(p.read_file("data"), "changed");
}

#[cargo_test]
fn virtual_native_outer_preference_preserves_live_mount() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package("");
    let p = native_worktree("first");
    p.change_file(".cargo/config.toml", "[virtual-paths]\nroot='/build-vfs'");
    let outer = |project: &Project, allocate| {
        let mut cmd = crate::virtual_paths::virtual_cargo(
            project,
            "vfs --session --config virtual-paths.native-folders=true",
        );
        cmd.env(NATIVE, allocate).args(&[
            "--",
            "sh",
            "-ec",
            r#"test -d /build-vfs/native-out
                "$CARGO" run -Zbuild-cache"#,
        ]);
        cmd
    };
    outer(&p, "true")
        .with_stdout_contains("/build-vfs/native-out/[..]/out")
        .run();
    let other = native_worktree("other");
    other.change_file(".cargo/config.toml", "[virtual-paths]\nroot='/build-vfs'");
    outer(&other, "false")
        .with_stdout_contains("/build-vfs/build/[..]/out")
        .run();
}

#[cargo_test]
fn virtual_native_folder_policy() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let p = native_worktree("first");
    p.change_file(".cargo/config.toml", "[virtual-paths]\nnative-folders=true");
    crate::virtual_paths::virtual_cargo(&p, "build")
        .env(NATIVE, "true")
        .with_status(101)
        .with_stderr_contains("[ERROR] virtual-paths.native-folders must be configured by the user")
        .run();
    native_package("");
    cargo(&p, "generate-lockfile").run();
    crate::virtual_paths::virtual_cargo(
        &p,
        "run -Zbuild-cache --config virtual-paths.snapshot=true",
    )
    .env(NATIVE, "true")
    .env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", "true")
    .with_stdout_contains("/cargo/build/[..]/out")
    .run();
    crate::virtual_paths::virtual_cargo(&p, "run")
        .args(&["--config", "virtual-paths.runtime='host'"])
        .env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", "true")
        .with_stdout_contains("[ROOT]/first/target/[..]/out")
        .run();
}

const VIRTUAL_RUN: &str = "[RUNNING] `/cargo/build/[..]/build_script_build`";

fn virtual_native(p: &Project, value: &str) -> Execs {
    let mut cmd = crate::virtual_paths::virtual_cargo(p, "run -v -Zbuild-cache");
    cmd.env("NATIVE_INPUT", value);
    cmd
}

#[cargo_test]
fn virtual_native_output_in_build_directory() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        let value = std::env::var("NATIVE_INPUT").unwrap();
        let dir = out.join("lib/pkgconfig");
        std::fs::create_dir_all(&dir).unwrap();
        let pc = dir.join("native.pc");
        if !pc.exists() {
            std::fs::write(pc, format!("prefix={}\n{value}", out.display())).unwrap();
        }
    "#,
    );
    let first = native_worktree("first");
    let output = virtual_native(&first, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .with_stdout_contains("/cargo/build/debug/[..]/out")
        .run()
        .stdout;
    let logical = std::str::from_utf8(&output).unwrap().trim();
    let relative = logical.strip_prefix("/cargo/build/").unwrap();
    let pc = |p: &Project| p.build_dir().join(relative).join("lib/pkgconfig/native.pc");
    let expected = format!("prefix={logical}\none");
    assert_eq!(std::fs::read_to_string(pc(&first)).unwrap(), expected);
    first.cargo("clean").run();
    assert!(!pc(&first).exists());

    // Each checkout gets a writable copy. Editing a restored file must not
    // change the stored object or the next installation.
    let restore = |p: &Project| {
        assert_eq!(
            virtual_native(p, "one")
                .with_stderr_does_not_contain(VIRTUAL_RUN)
                .run()
                .stdout,
            output
        );
        assert_eq!(std::fs::read_to_string(pc(p)).unwrap(), expected);
    };
    let second = native_worktree("second");
    restore(&second);
    std::fs::write(pc(&second), "edited").unwrap();
    restore(&first);
    assert_eq!(std::fs::read_to_string(pc(&second)).unwrap(), "edited");

    let changed = native_worktree("changed");
    virtual_native(&changed, "two")
        .with_stderr_contains(VIRTUAL_RUN)
        .run();
    assert_eq!(
        std::fs::read_to_string(pc(&changed)).unwrap(),
        format!("prefix={logical}\ntwo")
    );

    // A matching cached result must not replace a script's previous files.
    let existing = native_worktree("existing");
    std::fs::create_dir_all(pc(&existing).parent().unwrap()).unwrap();
    std::fs::write(pc(&existing), "private").unwrap();
    virtual_native(&existing, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .with_stderr_contains(
            "[..]was not shared because it did not start with verified empty output and run directories",
        )
        .run();
    assert_eq!(std::fs::read_to_string(pc(&existing)).unwrap(), "private");

    // Empty directories with different modes also prevent installation.
    // Removing their contents cannot fix a permissions mismatch.
    use std::os::unix::fs::PermissionsExt as _;
    let mismatch = native_worktree("different-permissions");
    let out = mismatch.build_dir().join(relative);
    for (dir, mode) in [(out.with_file_name("run"), 0o750), (out, 0o700)] {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    virtual_native(&mismatch, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .with_stderr_contains(
            "[..]was not shared because it had incompatible output or run directory permissions",
        )
        .run();
    assert_eq!(std::fs::read_to_string(pc(&mismatch)).unwrap(), expected);
}

#[cargo_test]
fn virtual_native_output_lists_its_parent() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        let names = std::fs::read_dir(out.parent().unwrap()).unwrap();
        let extra = names.map(|e| e.unwrap().file_name()).any(|n| n == ".tmp-input");
        std::fs::write(out.join("extra"), extra.to_string()).unwrap();
    "#,
    );
    let first = native_worktree("first");
    let output = virtual_native(&first, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .run()
        .stdout;
    let logical = std::str::from_utf8(&output).unwrap().trim();
    let relative = logical.strip_prefix("/cargo/build/").unwrap();
    let second = native_worktree("second");
    virtual_native(&second, "one")
        .with_stderr_does_not_contain(VIRTUAL_RUN)
        .run();
    assert_eq!(
        std::fs::read(second.build_dir().join(relative).join("extra")).unwrap(),
        b"false"
    );

    // A real sibling, even with a temporary-looking name, changes the listing.
    let third = native_worktree("third");
    let out = third.build_dir().join(relative);
    std::fs::create_dir_all(out.parent().unwrap().join(".tmp-input")).unwrap();
    virtual_native(&third, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .run();
    assert_eq!(std::fs::read(out.join("extra")).unwrap(), b"true");
}

#[cargo_test]
fn virtual_native_output_retains_stderr_bytes() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        use std::io::Write as _;
        std::io::stderr().write_all(b"native diagnostic \xff\n").unwrap();
    "#,
    );
    let first = native_worktree("first");
    let output = virtual_native(&first, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .run()
        .stdout;
    let logical = std::str::from_utf8(&output).unwrap().trim();
    let relative = logical.strip_prefix("/cargo/build/").unwrap();
    let stderr = |p: &Project| p.build_dir().join(relative).with_file_name("run/stderr");
    assert_eq!(
        std::fs::read(stderr(&first)).unwrap(),
        b"native diagnostic \xff\n"
    );
    let second = native_worktree("second");
    virtual_native(&second, "one")
        .with_stderr_does_not_contain(VIRTUAL_RUN)
        .run();
    assert_eq!(
        std::fs::read(stderr(&second)).unwrap(),
        b"native diagnostic \xff\n"
    );
}

#[cargo_test]
fn virtual_native_output_explains_unrepresentable_names() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        use std::os::unix::ffi::OsStrExt as _;
        let name = std::ffi::OsStr::from_bytes(b"header-\xff.h");
        std::fs::write(out.join(name), b"header").unwrap();
    "#,
    );
    virtual_native(&native_worktree("first"), "one")
        .with_stderr_contains(
            "[..]was not shared because it produced an unsupported native output tree [..]",
        )
        .run();
}

#[cargo_test]
fn virtual_native_output_explains_unusable_streams() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(r#"eprintln!("private diagnostic\0");"#);
    let p = native_worktree("private");
    virtual_native(&p, "one")
        .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache", "build-analysis"])
        .args(&["-Zbuild-analysis", "--config", "storage.history=true"])
        .with_stderr_contains(
            "[..]was not shared because it wrote stdout or stderr that cannot be replayed safely",
        )
        .with_stderr_does_not_contain("[..]private diagnostic[..]")
        .with_stdout_contains("/cargo/build/debug/[..]/out")
        .run();
    p.cargo("report cache -Zbuild-analysis --all-projects")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_stdout_contains("Results kept local")
        .with_stdout_does_not_contain("Not shared because of a macro")
        .run();
    let output = p
        .cargo("report cache -Zbuild-analysis --format json --redact --all-projects")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .run();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["withheld"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["input"]["native-output"] == "streams" && row["jobs"] == 1 })
    );
    assert!(!report.to_string().contains("private diagnostic"));
}

#[cargo_test]
fn virtual_native_output_preserves_modes_and_internal_links() {
    use std::os::unix::fs::MetadataExt;

    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        use std::os::unix::fs::PermissionsExt;
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        let file = out.join("location");
        match std::env::var("NATIVE_INPUT").unwrap().as_str() {
            "readonly" => std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o400)),
            "private" => {
                let dir = out.join("lib/private");
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
                std::fs::write(dir.join("data"), b"generated")
            }
            "hardlink" => {
                std::fs::hard_link(file, out.join("alias")).unwrap();
                // The symlink names the second hard link in sorted order.
                std::os::unix::fs::symlink("location", out.join("points"))
            }
            "symlink" => std::os::unix::fs::symlink("location", out.join("alias")),
            "cycle" => std::os::unix::fs::symlink(".", out.join("alias")),
            "special" => std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o1600)),
            _ => unreachable!(),
        }.unwrap();
    "#,
    );
    for kind in [
        "readonly", "private", "hardlink", "symlink", "cycle", "special",
    ] {
        for i in 0..2 {
            let p = native_worktree(&format!("{kind}-{i}"));
            let mut cargo = virtual_native(&p, kind);
            if kind == "special" {
                cargo.with_stderr_contains(
                    "[..]was not shared because it produced an unsupported native output tree [..]",
                );
                // The script must rerun, but rustc can still reuse its inputs.
                if i == 1 {
                    cargo.with_stderr_does_not_contain(
                        "[RUNNING] [..]rustc --crate-name generated [..]",
                    );
                }
            }
            if i == 0 || matches!(kind, "cycle" | "special") {
                cargo.with_stderr_contains(VIRTUAL_RUN);
            } else {
                cargo.with_stderr_does_not_contain(VIRTUAL_RUN);
            }
            let output = cargo.run().stdout;
            let logical = std::str::from_utf8(&output).unwrap().trim();
            let out = p
                .build_dir()
                .join(logical.strip_prefix("/cargo/build/").unwrap());
            let file = out.join("location").metadata().unwrap();
            match kind {
                "readonly" => assert_eq!(file.mode() & 0o777, 0o400),
                "private" => {
                    let dir = out.join("lib/private");
                    assert_eq!(dir.metadata().unwrap().mode() & 0o7777, 0o700);
                    assert_eq!(std::fs::read(dir.join("data")).unwrap(), b"generated");
                }
                "special" => assert_eq!(file.mode() & 0o7777, 0o1600),
                "cycle" => assert_eq!(
                    out.join("alias").read_link().unwrap(),
                    std::path::Path::new(".")
                ),
                "hardlink" => {
                    assert_eq!(file.nlink(), 2);
                    assert_eq!(
                        out.join("points").read_link().unwrap(),
                        std::path::Path::new("location")
                    );
                    assert_eq!(file.ino(), out.join("points").metadata().unwrap().ino());
                    assert_eq!(
                        file.ino(),
                        out.join("alias").symlink_metadata().unwrap().ino()
                    );
                }
                "symlink" => assert_eq!(
                    out.join("alias").read_link().unwrap(),
                    std::path::Path::new("location")
                ),
                _ => unreachable!(),
            }
        }
    }
    assert!(folders().is_empty());
}

#[cargo_test]
fn virtual_native_output_restores_large_tree_and_sibling_links() {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r##"
        use std::os::unix::fs::{PermissionsExt, symlink};
        let lib = out.join("lib64");
        std::fs::create_dir(&lib).unwrap();
        let file = lib.join("libdemo.so.1.2");
        std::fs::write(&file, b"library").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o500)).unwrap();
        symlink("libdemo.so.1.2", lib.join("libdemo.so.1")).unwrap();
        symlink("libdemo.so.1", lib.join("libdemo.so")).unwrap();
        symlink("lib64", out.join("lib")).unwrap();
        println!("cargo::rustc-link-search=native={}", out.join("lib").display());
        std::fs::hard_link(&file, lib.join("other")).unwrap();
        // Exceed the regular source inventory limit with actual headers.
        for i in 0..4100 {
            let part = lib.join(format!("part-{i}"));
            std::fs::create_dir(&part).unwrap();
            std::fs::write(part.join("header.h"), b"#pragma once\n").unwrap();
        }
    "##,
    );
    let first = native_worktree("first");
    let output = virtual_native(&first, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name generated [..]")
        .with_stdout_contains("/cargo/build/debug/[..]/out")
        .run()
        .stdout;
    first.build_dir().rm_rf();
    let second = native_worktree("second");
    assert_eq!(
        virtual_native(&second, "one")
            .with_stderr_does_not_contain(VIRTUAL_RUN)
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name generated [..]")
            .run()
            .stdout,
        output
    );
    assert!(folders().is_empty());

    let logical = std::str::from_utf8(&output).unwrap().trim();
    let out = second
        .build_dir()
        .join(logical.strip_prefix("/cargo/build/").unwrap());
    for (name, target) in [
        ("lib", "lib64"),
        ("lib64/libdemo.so", "libdemo.so.1"),
        ("lib64/libdemo.so.1", "libdemo.so.1.2"),
    ] {
        assert_eq!(out.join(name).read_link().unwrap(), Path::new(target));
    }
    assert_eq!(
        std::fs::read(out.join("lib/libdemo.so")).unwrap(),
        b"library"
    );
    let file = out.join("lib64/libdemo.so.1.2").symlink_metadata().unwrap();
    assert!(file.is_file());
    assert_eq!(file.mode() & 0o7777, 0o500);
    assert_eq!(file.nlink(), 2);
    let alias = out.join("lib64/other").symlink_metadata().unwrap();
    assert_eq!(file.ino(), alias.ino());
    assert_eq!(
        std::fs::read(out.join("lib/part-4099/header.h")).unwrap(),
        b"#pragma once\n"
    );
}

#[cargo_test]
fn virtual_native_output_reuses_compilation_through_sibling_link() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        std::fs::rename(out.join("location"), out.join("original")).unwrap();
        for target in ["one", "two"] {
            std::fs::write(out.join(target), format!("{}/{target}", out.display())).unwrap();
        }
        let target = std::env::var("NATIVE_INPUT").unwrap();
        std::os::unix::fs::symlink(target, out.join("location")).unwrap();
    "#,
    );
    for (name, target, hit) in [
        ("first", "one", false),
        ("second", "one", true),
        ("third", "two", false),
        ("fourth", "two", true),
    ] {
        let p = native_worktree(name);
        let mut cmd = virtual_native(&p, target);
        let compile = "[RUNNING] [..]rustc --crate-name generated [..]";
        if hit {
            cmd.with_stderr_does_not_contain(VIRTUAL_RUN)
                .with_stderr_does_not_contain(compile);
        } else {
            cmd.with_stderr_contains(VIRTUAL_RUN)
                .with_stderr_contains(compile);
        }
        cmd.with_stdout_contains(format!("/cargo/build/debug/[..]/out/{target}"))
            .run();
    }
    assert!(folders().is_empty());
}

#[cargo_test]
fn virtual_native_search_directory_of_a_transitive_dependency() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        let input = std::env::var("NATIVE_INPUT").unwrap();
        for dir in ["build", "include", "one", "install", "install/lib"] {
            std::fs::create_dir(out.join(dir)).unwrap();
        }
        let header = if input == "base" { "old" } else { "new" };
        std::fs::write(out.join("include/demo.h"), header).unwrap();
        std::fs::write(out.join("one/libdemo.so"), "original").unwrap();
        let lib = if input == "bytes" { "changed" } else { "original" };
        std::fs::write(out.join("install/lib/libdemo.so"), lib).unwrap();
        let target = match input.as_str() {
            "base" | "header" => "one".into(),
            "absolute" => out.join("install/lib"),
            _ => "install/lib".into(),
        };
        std::os::unix::fs::symlink(target, out.join("lib")).unwrap();
        println!("cargo::rustc-link-search=native={}/build/../lib", out.display());
    "#,
    );
    Package::new("downstream", "1.0.0")
        .edition("2021")
        .dep("generated", "1.0.0")
        .file("src/lib.rs", "pub use generated::DIR;")
        .publish();
    // The dependency metadata stays the same. Only the search path's
    // alias and contents should affect the downstream rlib.
    for (name, input, hit) in [
        ("first", "base", false),
        ("same", "base", true),
        ("header", "header", true),
        ("retarget", "alias", false),
        ("nested", "alias", true),
        ("absolute", "absolute", false),
        ("absolute-repeat", "absolute", true),
        ("library", "bytes", false),
        ("repeat", "bytes", true),
    ] {
        let p = project()
            .at(name)
            .file(
                "Cargo.toml",
                &format!("{MANIFEST}\n[dependencies]\ndownstream='1'"),
            )
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", downstream::DIR); }"#,
            )
            .build();
        let mut cmd = virtual_native(&p, input);
        if input == "header" {
            cmd.with_stderr_contains(VIRTUAL_RUN);
        }
        if hit {
            cmd.with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name downstream [..]");
        } else {
            cmd.with_stderr_contains(
                "[RUNNING] [..]rustc --crate-name downstream [..]-L native=/cargo/build/[..]/out/build/../lib[..]",
            );
        }
        cmd.with_stdout_contains("/cargo/build/debug/[..]/out")
            .run();
    }
}

#[cargo_test]
fn virtual_native_macro_reads_through_sibling_link() {
    if !crate::virtual_paths::supported() {
        return;
    }
    Package::new("probe", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::read_to_string(out.join("current")).unwrap().parse().unwrap()
            }
        "#,
        )
        .publish();
    Package::new("generated", "1.0.0")
        .links("native")
        .dep("probe", "1.0.0")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "generated"
            version = "1.0.0"
            links = "native"
            edition = "2021"
            [dependencies]
            probe = "1.0.0"
        "#,
        )
        .file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
                // Keep the macro's environment identical across all compilations.
                println!("cargo::rustc-env=NATIVE_INPUT=constant");
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::write(out.join("one"), "17").unwrap();
                std::fs::write(out.join("two"), "23").unwrap();
                let target = match std::env::var("NATIVE_INPUT").unwrap().as_str() {
                    "absolute" => out.join("one"),
                    name => name.into(),
                };
                std::os::unix::fs::symlink(target, out.join("current")).unwrap();
            }
        "#,
        )
        .file("src/lib.rs", "pub const DIR: u32 = probe::value!();")
        .publish();
    for (name, target, expected, hit) in [
        ("first", "one", "17", false),
        ("same", "one", "17", true),
        ("changed", "two", "23", false),
        ("repeat", "two", "23", true),
        // An absolute link is readable locally but cannot prove confinement.
        ("absolute", "absolute", "17", false),
        ("absolute-again", "absolute", "17", false),
    ] {
        let p = native_worktree(name);
        let mut cmd = virtual_native(&p, target);
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        let compile = "[RUNNING] [..]rustc --crate-name generated [..]";
        if hit {
            cmd.with_stderr_does_not_contain(compile);
        } else {
            cmd.with_stderr_contains(compile);
        }
        cmd.with_stdout_contains(expected).run();
    }
}

#[cargo_test]
fn virtual_native_output_rejects_large_manifest_before_storing_files() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        std::fs::write(out.join("marker"), b"unpublished native data").unwrap();
        // These three MiB expand to eighteen MiB after JSON escaping.
        eprintln!("{}", "\x01".repeat(3 * 1024 * 1024));
    "#,
    );
    let digest = blake3::hash(b"unpublished native data").to_hex();
    let object = paths::cargo_home()
        .join("storage/v2/objects")
        .join(&digest[..2])
        .join(&digest[2..]);
    for name in ["first", "second"] {
        virtual_native(&native_worktree(name), "one")
            .with_stderr_contains(VIRTUAL_RUN)
            .with_stderr_contains(
                "[..]was not shared because it exceeded the native output manifest size limit",
            )
            .run();
        assert!(!object.exists());
    }
}

#[cargo_test]
fn virtual_native_output_survives_corruption_and_collection() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        // An observed native run may have a large configure log.
        eprintln!("{}", "configure".repeat(120_000));
        // This file sorts before the damaged object. A failed restore must
        // discard it before falling back to the script.
        let marker = out.join("first");
        assert!(!marker.exists());
        std::fs::write(marker, "marker").unwrap();
    "#,
    );
    let first = native_worktree("first");
    let output = virtual_native(&first, "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .run()
        .stdout;
    let logical = std::str::from_utf8(&output).unwrap().trim();
    let relative = logical.strip_prefix("/cargo/build/").unwrap();
    let second = native_worktree("second");
    virtual_native(&second, "one")
        .with_stderr_does_not_contain(VIRTUAL_RUN)
        .run();
    let restored = second.build_dir().join(relative);
    let stored = |bytes: &[u8]| {
        first
            .glob(paths::cargo_home().join("storage/v2/objects/*/*"))
            .map(Result::unwrap)
            .find(|path| std::fs::read(path).unwrap() == bytes)
            .unwrap()
    };
    let object = stored(logical.as_bytes());
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, vec![b'x'; logical.len()]).unwrap();
    let third = native_worktree("third");
    virtual_native(&third, "one")
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(r#"[..]"reason":"stage-error"[..]"mode":"run-custom-build"[..]"#)
        .with_stderr_contains(VIRTUAL_RUN)
        .run();
    let recovered = third.build_dir().join(relative);
    assert_eq!(
        std::fs::read(recovered.join("location")).unwrap(),
        logical.as_bytes()
    );

    let marker = stored(b"marker");
    first
        .cargo("clean gc -Zgc --max-shared-storage-size=0")
        .args(&["-Zbuild-cache", "-Zshared-object-storage"])
        .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
        .run();
    assert!(!marker.exists());
    assert_eq!(
        std::fs::read(restored.join("location")).unwrap(),
        logical.as_bytes()
    );
    std::fs::write(restored.join("first"), "edited").unwrap();
    assert_eq!(std::fs::read(recovered.join("first")).unwrap(), b"marker");
}

#[cargo_test]
fn virtual_native_folder_first_run() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(r#"println!("cargo::rerun-if-env-changed=NATIVE_INPUT");"#);
    let command = |p: &Project| {
        let mut cmd = crate::virtual_paths::virtual_cargo(p, "run");
        cmd.args(&["-v", "-Zbuild-cache"])
            .env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", "true")
            .env(NATIVE, "true");
        cmd
    };
    let first = native_worktree("first");
    let second = native_worktree("second");
    let output = command(&first)
        .with_stdout_contains("/cargo/native-out/[..]/out")
        .run()
        .stdout;
    let [out] = folders().try_into().unwrap();
    assert!(out.metadata().unwrap().permissions().readonly());
    for p in [&first, &second] {
        assert_eq!(
            command(p)
                .with_stderr_does_not_contain("[RUNNING] `/cargo/build/[..]/build_script_build`")
                .run()
                .stdout,
            output
        );
    }
    command(&second).env("NATIVE_INPUT", "changed").run();
    assert_eq!(folders().len(), 2);
}

#[cargo_test]
fn virtual_native_folder_selection_tracks_unselected_search_directory() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package("");
    Package::new("ordinary", "1.0.0")
        .links("other")
        .file(
            "Cargo.toml",
            "[package]\nname='ordinary'\nversion='1.0.0'\nlinks='other'\nedition='2021'",
        )
        .file(
            "build.rs",
            r#"fn main() {
                use std::{env, fs, path::PathBuf};
                let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                fs::write(out.join("location"), out.as_os_str().as_encoded_bytes()).unwrap();
                println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
                let lib = out.join("lib64");
                fs::create_dir(&lib).unwrap();
                fs::write(lib.join("libdemo.so"), env::var("NATIVE_INPUT").unwrap()).unwrap();
                std::os::unix::fs::symlink("lib64", out.join("lib")).unwrap();
                println!("cargo::rustc-link-search=native={}", out.join("lib").display());
            }"#,
        )
        .file(
            "src/lib.rs",
            r#"pub const DIR: &str = include_str!(concat!(env!("OUT_DIR"), "/location"));"#,
        )
        .publish();
    Package::new("downstream", "1.0.0")
        .edition("2021")
        .dep("generated", "1")
        .dep("ordinary", "1")
        .file(
            "src/lib.rs",
            "pub use generated::DIR as SELECTED; pub use ordinary::DIR as ORDINARY;",
        )
        .publish();

    // Only bytes behind the unselected producer's search path change.
    // Both producers expose the same Rust metadata across all four roots.
    for (name, input, hit) in [
        ("first", "one", false),
        ("peer", "one", true),
        ("changed", "two", false),
        ("repeat", "two", true),
    ] {
        let p = project()
            .at(name)
            .file(
                "Cargo.toml",
                &format!("{MANIFEST}\n[dependencies]\ndownstream='1'"),
            )
            .file(
                "src/main.rs",
                r#"fn main() {
                    println!("selected={}", downstream::SELECTED);
                    println!("ordinary={}", downstream::ORDINARY);
                }"#,
            )
            .build();
        let mut cmd = virtual_native(&p, input);
        cmd.env("CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS", "true")
            .args(&[
                "--config",
                "storage.build-cache-native-packages=['generated@1.0.0']",
            ]);
        if hit {
            cmd.with_stderr_does_not_contain(VIRTUAL_RUN)
                .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name downstream [..]");
        } else {
            cmd.with_stderr_contains(VIRTUAL_RUN)
                .with_stderr_contains(
                    "[RUNNING] [..]rustc --crate-name downstream [..]-L native=/cargo/build/[..]/out/lib[..]",
                );
        }
        let output = cmd
            .with_stdout_contains("selected=/cargo/native-out/[..]/out")
            .with_stdout_contains("ordinary=/cargo/build/debug/[..]/out")
            .run()
            .stdout;
        let relative = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("ordinary=/cargo/build/"))
            .unwrap();
        let library = p.build_dir().join(relative).join("lib/libdemo.so");
        assert_eq!(std::fs::read_to_string(library).unwrap(), input);
    }
}

#[cargo_test]
fn native_folder_first_run() {
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=OUT_DIR");
        std::fs::hard_link(out.join("location"), out.join("alias")).unwrap();
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
    "#,
    );
    let first = native_worktree("first");
    cargo(&first, "build")
        .env(NATIVE, "true")
        .with_stderr_contains(RUN)
        .run();
    let path = folders().pop().unwrap();
    assert_eq!(
        std::fs::read(path.join("location")).unwrap(),
        path.as_os_str().as_encoded_bytes()
    );
    let second = native_worktree("second");
    for p in [&first, &second] {
        cargo(p, "build")
            .env(NATIVE, "true")
            .with_stderr_does_not_contain(RUN)
            .run();
        assert_eq!(
            p.process(p.bin("member")).run().stdout,
            format!("{}\n", path.display()).into_bytes()
        );
    }
    cargo(&second, "build")
        .env(NATIVE, "true")
        .env("NATIVE_INPUT", "new")
        .with_stderr_contains(RUN)
        .run();
    assert_eq!(folders().len(), 2);
    cargo(&native_worktree("default"), "build")
        .with_stderr_does_not_contain(
            "[RUNNING] `rustc --crate-name build_script_build [..]--remap-path-prefix=[..]/native-out=/cargo/native-out[..]",
        )
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn native_folder_selects_only_matching_registry_versions() {
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        println!("cargo::metadata=root={}", out.display());
    "#,
    );
    Package::new("relay", "1.0.0")
        .links("bridge")
        .dep("generated", "1")
        .file(
            "Cargo.toml",
            "[package]\nname='relay'\nversion='1.0.0'\nlinks='bridge'\nedition='2021'\n\
             [dependencies]\ngenerated='1'",
        )
        .file(
            "build.rs",
            r#"fn main() {
                use std::hash::{DefaultHasher, Hasher};
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                assert!(out.ancestors().any(|p| p.ends_with("debug/build")), "{out:?}");
                let root = std::env::var("DEP_NATIVE_ROOT").unwrap();
                let mut digest = DefaultHasher::new();
                digest.write(root.as_bytes());
                println!("cargo::rustc-env=ROOT_DIGEST={}", digest.finish());
            }"#,
        )
        .file(
            "src/lib.rs",
            r#"
            pub use generated::DIR;
            pub const DIGEST: &str = env!("ROOT_DIGEST");
        "#,
        )
        .publish();

    let build = |root: &str, value: &str, reuse: bool| {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                &format!("{MANIFEST}\n[dependencies]\nrelay='1'"),
            )
            .file(
                "src/main.rs",
                r#"fn main() {
                use std::hash::{DefaultHasher, Hasher};
                let mut digest = DefaultHasher::new();
                digest.write(relay::DIR.as_bytes());
                assert_eq!(digest.finish().to_string(), relay::DIGEST);
                println!("{}", relay::DIR);
            }"#,
            )
            .build();
        let mut cmd = cargo(&p, "build");
        cmd.arg("--config")
            .arg("storage.build-cache-native-packages=['generated@1.0.0','relay@2.0.0']")
            .env("NATIVE_INPUT", value);
        if reuse {
            cmd.with_stderr_does_not_contain(RUN);
        } else {
            cmd.with_stderr_contains(RUN);
        }
        cmd.run();
        let output = p.process(p.bin("member")).run().stdout;
        let dir = std::path::PathBuf::from(std::str::from_utf8(&output).unwrap().trim_end());
        assert!(
            dir.starts_with(paths::cargo_home().join("storage/v2/native-out")),
            "{dir:?}"
        );
        assert_eq!(
            std::fs::read(dir.join("location")).unwrap(),
            dir.as_os_str().as_encoded_bytes()
        );
        dir
    };
    let first = build("first", "one", false);
    assert_eq!(build("peer", "one", true), first);
    // The forwarded path changes, even though the relay emits only a digest.
    assert_ne!(build("changed", "two", false), first);
}

#[cargo_test]
fn native_folder_preserves_the_first_location_even_for_plain_text() {
    native_package(
        r#"
        std::fs::write(out.join("location"), b"stable").unwrap();
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
    "#,
    );
    let p = native_worktree("first");
    for (count, value) in [(1, "one"), (2, "two")] {
        cargo(&p, "build")
            .env(NATIVE, "true")
            .env("NATIVE_INPUT", value)
            .with_stderr_contains(RUN)
            .run();
        assert_eq!(folders().len(), count);
        assert_eq!(p.process(p.bin("member")).run().stdout, b"stable\n");
        let peer = native_worktree(value);
        cargo(&peer, "build")
            .env(NATIVE, "true")
            .env("NATIVE_INPUT", value)
            .with_stderr_does_not_contain(RUN)
            .run();
        peer.build_dir().rm_rf();
    }
    let collect = || {
        p.cargo("clean gc -Zgc --max-shared-storage-size=0")
            .args(&["-Zbuild-cache", "-Zshared-object-storage"])
            .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
            .run();
    };
    collect();
    assert_eq!(folders().len(), 1);
    p.build_dir().rm_rf();
    collect();
    assert!(folders().is_empty());
}

#[cargo_test]
fn native_folder_provider_restores_the_exact_location() {
    native_package("");
    let shared = paths::root().join("provider");
    let run = |root| {
        let p = native_worktree(root);
        let mut cmd = cargo(&p, "build");
        cmd.env(NATIVE, "true")
            .env("CARGO_STORAGE_DIR", &shared)
            .args(&["--config", "storage.build-cache-wait=15"]);
        (p, cmd)
    };
    let (first, mut cmd) = run("first");
    cmd.with_stderr_contains(RUN).run();
    let original = first.process(first.bin("member")).run().stdout;
    let dir = folders().pop().unwrap();
    first.build_dir().rm_rf();
    paths::cargo_home().join("storage").rm_rf();
    let (second, mut cmd) = run("second");
    cmd.with_stderr_does_not_contain(RUN).run();
    assert_eq!(second.process(second.bin("member")).run().stdout, original);
    assert!(dir.join("location").is_file());
}

#[cargo_test]
fn native_folder_local_outputs_live_until_cleanup() {
    let mark = paths::root().join("mark");
    native_package(&format!(
        r#"
        use std::io::Write;
        println!("cargo::rustc-link-search=native={{}}",out.display());
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        std::fs::OpenOptions::new().append(true).create(true).open({mark:?}).unwrap().write_all(b"x").unwrap();
    "#
    ));
    let first = native_worktree("first");
    let second = native_worktree("second");
    let home = paths::cargo_home().with_file_name("linked-home");
    std::os::unix::fs::symlink(paths::cargo_home(), &home).unwrap();
    let build = |p: &Project| {
        let mut cmd = cargo(p, "build");
        cmd.env("CARGO_HOME", &home);
        cmd
    };
    for p in [&first, &second] {
        build(p)
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .with_stderr_does_not_contain("[..]native-links[..]")
            .env(NATIVE, "true")
            .with_stderr_contains(RUN)
            .run();
        build(p)
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .with_stderr_does_not_contain("[..]native-links[..]")
            .env(NATIVE, "true")
            .with_stderr_does_not_contain(RUN)
            .run();
    }
    assert_eq!(std::fs::read(mark).unwrap(), b"xx");
    assert_eq!(folders().len(), 2);
    build(&first)
        .env(NATIVE, "true")
        .env("NATIVE_INPUT", "changed")
        .with_stderr_contains(RUN)
        .run();
    assert_eq!(folders().len(), 2);
    let collect = || {
        first
            // Collect through the real Cargo home after building via a symlink.
            .cargo("clean gc -Zgc --max-shared-storage-size=0")
            .args(&["-Zbuild-cache", "-Zshared-object-storage"])
            .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
            .run();
    };
    collect();
    assert_eq!(folders().len(), 2);
    first.build_dir().rm_rf();
    collect();
    assert_eq!(folders().len(), 1);
}

#[cargo_test]
fn native_folder_concurrent_builds() {
    native_package(SLEEP);
    let trees: Vec<_> = (0..3)
        .map(|i| native_worktree(&format!("tree{i}")))
        .collect();
    let messages = check_at_once(&trees, |_, cmd| {
        cmd.env(NATIVE, "true");
    });
    assert_eq!(count(&messages, "/build_script_build`"), 1);
    assert_eq!(folders().len(), 1);
}

#[cargo_test]
fn native_folder_failure_runs_once() {
    let mark = paths::root().join("mark");
    native_package(&format!(
        r#"
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).create(true).open({mark:?}).unwrap().write_all(b"x").unwrap();
        std::process::exit(1);
    "#
    ));
    cargo(&native_worktree("failure"), "check")
        .env(NATIVE, "true")
        .with_status(101)
        .with_stderr_contains("[ERROR] failed to run custom build command for `generated [..]`")
        .run();
    assert_eq!(std::fs::read(mark).unwrap(), b"x");
    assert!(folders().is_empty());
}

#[cargo_test]
fn nested_cargo_does_not_pin_a_namespace_local_record() {
    native_package("");
    let p = native_worktree("nested");
    cargo(&p, "build")
        .env(NATIVE, "true")
        .env("__CARGO_VIRTUAL_ROOT", "/virtual")
        .with_stderr_contains(RUN)
        .run();
    assert!(folders().is_empty());
    let out = p.process(p.bin("member")).run().stdout;
    assert!(
        std::path::Path::new(std::str::from_utf8(&out).unwrap().trim()).starts_with(p.build_dir())
    );
}

#[cargo_test]
fn native_folder_replaces_a_symlinked_record() {
    native_package(r#"println!("cargo::rerun-if-env-changed=NATIVE_INPUT");"#);
    let p = native_worktree("linked");
    cargo(&p, "build").env(NATIVE, "true").run();
    let record = p
        .glob(p.build_dir().join("debug/build/**/root-output"))
        .next()
        .unwrap()
        .unwrap();
    let original = paths::root().join("original");
    std::fs::rename(&record, &original).unwrap();
    let contents = std::fs::read(&original).unwrap();
    std::os::unix::fs::symlink(&original, &record).unwrap();
    cargo(&p, "build")
        .env(NATIVE, "true")
        .env("NATIVE_INPUT", "changed")
        .with_stderr_contains(RUN)
        .run();
    assert!(record.symlink_metadata().unwrap().is_file());
    assert_eq!(std::fs::read(original).unwrap(), contents);
    assert_ne!(std::fs::read(record).unwrap(), contents);
}

#[cargo_test]
fn closed_script_cannot_pin_a_namespace_local_record() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(r#"assert!(out.starts_with(std::env::var_os("EXPECTED_ROOT").unwrap()));"#);
    let outer = worktree(
        "closed",
        r#"
        assert!(std::env::var_os("__CARGO_VIRTUAL_ROOT").is_none());
        let status=std::process::Command::new(std::env::var_os("CARGO").unwrap())
            .args(["build","-Zbuild-cache","--manifest-path","nested/Cargo.toml"])
            .env("EXPECTED_ROOT", out.join("nested"))
            .env("CARGO_TARGET_DIR",out.join("nested"))
            .env("CARGO_BUILD_BUILD_DIR",out.join("nested"))
            .env("CARGO_STORAGE_BUILD_CACHE_NATIVE_FOLDERS","true")
            .env("__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS","nightly")
            .status().unwrap();
        assert!(status.success());
    "#,
        "",
    );
    native_worktree("closed/nested");
    crate::virtual_paths::virtual_cargo(&outer, "build")
        .arg("-Zbuild-cache")
        .env(
            "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
            std::env::var_os("PATH").unwrap(),
        )
        .run();
}

#[cargo_test]
fn native_folder_policy_is_trusted() {
    let p = worktree("untrusted", "", "");
    p.change_file(
        ".cargo/config.toml",
        "[storage]\nbuild-cache-native-folders = true",
    );
    cargo(&p, "check")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-native-folders must be configured by the user",
        )
        .run();
}

#[cargo_test]
fn native_folder_selector_combines_trusted_settings() {
    native_package(r#"println!("cargo::rerun-if-env-changed=NATIVE_INPUT");"#);
    let packages = "CARGO_STORAGE_BUILD_CACHE_NATIVE_PACKAGES";
    let build = |name: &str| {
        let p = native_worktree(name);
        let mut cmd = cargo(&p, "build");
        cmd.env("NATIVE_INPUT", name);
        (p, cmd)
    };
    let check = |p: &Project, selected: bool| {
        let output = p.process(p.bin("member")).run().stdout;
        let dir = std::path::Path::new(std::str::from_utf8(&output).unwrap().trim());
        let root = if selected {
            paths::cargo_home().join("storage/v2/native-out")
        } else {
            p.build_dir()
        };
        assert!(dir.starts_with(&root), "{dir:?} outside {root:?}");
    };

    // A list narrows the boolean opt-in, including when it is empty.
    for (name, list) in [
        ("empty", "[]"),
        (
            "other",
            "['registry+https://example.org/index#generated@1.0.0']",
        ),
    ] {
        let (p, mut cmd) = build(name);
        cmd.env(NATIVE, "true")
            .arg("--config")
            .arg(&format!("storage.build-cache-native-packages={list}"))
            .run();
        check(&p, false);
    }
    let (p, mut cmd) = build("env");
    cmd.env(packages, "unrelated generated@1").run();
    check(&p, true);

    cargo_util::paths::append(
        &paths::cargo_home().join("config.toml"),
        b"\n[storage]\nbuild-cache-native-packages = ['generated']\n",
    )
    .unwrap();
    let (p, mut cmd) = build("disabled");
    cmd.env(NATIVE, "true")
        .args(&["--config", "storage.build-cache-native-folders=false"])
        .run();
    check(&p, false);
    let (p, mut cmd) = build("merged");
    cmd.env(packages, "unrelated")
        .env(NATIVE, "false")
        .args(&["--config", "storage.build-cache-native-folders=true"])
        .run();
    check(&p, true);
}

#[cargo_test]
fn local_package_selector_keeps_script_runs_private() {
    let first = worktree("first", GENERATE, INCLUDE);
    executes(&first);
    let local = worktree("local", GENERATE, INCLUDE);
    cargo(&local, "check")
        .args(&[
            "--config",
            "storage.build-cache-local-packages=['member@0.1.0']",
        ])
        .with_stderr_contains(RUN)
        .with_stderr_contains(COMPILE)
        .run();
    reuses(&worktree("shared", GENERATE, INCLUDE));
}

#[cargo_test]
fn local_package_selector_checks_user_input() {
    let p = worktree("invalid", "", "");
    cargo(&p, "check")
        .args(&["--config", "storage.build-cache-local-packages=['member@*']"])
        .with_status(101)
        .with_stderr_contains(
            "[..]invalid package ID specification `member@*` in storage.build-cache-local-packages[..]",
        )
        .run();
    std::fs::create_dir_all(paths::cargo_home()).unwrap();
    std::fs::write(
        paths::cargo_home().join("config.toml"),
        "[storage]\nbuild-cache-local-packages = ['trusted']",
    )
    .unwrap();
    p.change_file(
        ".cargo/config.toml",
        "[storage]\nbuild-cache-local-packages = ['injected']",
    );
    cargo(&p, "check")
        .args(&[
            "--config",
            "storage.build-cache-local-packages=['also-trusted']",
        ])
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-local-packages must be configured by the user",
        )
        .run();
}

#[cargo_test]
fn native_folder_selector_rejects_project_entries_in_trusted_list() {
    let p = worktree("untrusted", "", "");
    std::fs::create_dir_all(paths::cargo_home()).unwrap();
    std::fs::write(
        paths::cargo_home().join("config.toml"),
        "[storage]\nbuild-cache-native-packages = ['trusted']",
    )
    .unwrap();
    p.change_file(
        ".cargo/config.toml",
        "[storage]\nbuild-cache-native-packages = ['injected']",
    );
    // The project entry is between two trusted sources. Checking just the
    // definition of the merged list would allow the project to add packages.
    cargo(&p, "check")
        .arg("--config")
        .arg("storage.build-cache-native-packages=['also-trusted']")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-native-packages must be configured by the user",
        )
        .run();
}

#[cargo_test]
fn native_folder_selector_rejects_wildcards() {
    let p = worktree("invalid", "", "");
    cargo(&p, "check")
        .arg("--config")
        .arg("storage.build-cache-native-packages=['generated@*']")
        .with_status(101)
        .with_stderr_contains(
            "[..]invalid package ID specification `generated@*` in storage.build-cache-native-packages[..]",
        )
        .run();
}

#[cargo_test]
fn registry_package() {
    Package::new("generated", "1.0.0")
        .file("input", "42")
        .file(
            "build.rs",
            &format!(
                r#"
                fn main() {{
                    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                    {GENERATE}
                }}
                "#
            ),
        )
        .file("src/lib.rs", INCLUDE)
        .publish();
    let worktree = |root: &str| {
        project()
            .at(root)
            .file(
                "Cargo.toml",
                &format!("{MANIFEST}\n[dependencies]\ngenerated = '1.0'"),
            )
            .file("src/lib.rs", "pub use generated::VALUE;")
            .build()
    };
    cargo(&worktree("first"), "check")
        .with_stderr_contains(RUN)
        .run();
    cargo(&worktree("second"), "check")
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain("[RUNNING] `rustc --crate-name generated [..]")
        .run();
}

#[cargo_test]
fn program_and_tests_see_the_folder() {
    let main = r#"
        fn main() {
            let path = std::path::Path::new(env!("OUT_DIR")).join("dir/value.rs");
            assert!(path.exists(), "{path:?}");
            println!("{}", std::fs::read_to_string(path).unwrap());
        }
    "#;
    let documentation = r#"
        /// ```
        /// mod generated {
        ///     include!(concat!(env!("OUT_DIR"), "/dir/value.rs"));
        /// }
        /// assert_eq!(generated::VALUE, member::VALUE);
        /// ```
        pub fn documented() {}
    "#;
    for root in ["first", "second"] {
        let p = worktree(root, GENERATE, INCLUDE);
        p.change_file("src/main.rs", main);
        p.change_file("src/lib.rs", &format!("{INCLUDE}\n{documentation}"));
        cargo(&p, "run")
            .with_stdout_data("pub const VALUE: u32 = 42;\n")
            .run();
        cargo(&p, "test")
            .with_stdout_contains("test src/lib.rs - documented (line 3) ... ok")
            .run();
    }
}

#[cargo_test]
fn garbage_collection() {
    let first = worktree("first", GENERATE, INCLUDE);
    executes(&first);
    let collect = || {
        first
            .cargo("clean gc -Zgc --max-shared-storage-size=0")
            .args(&["-Zbuild-cache", "-Zshared-object-storage"])
            .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
            .run();
    };
    let [folder] = folders().try_into().unwrap();
    collect();
    // The worktree still uses the folder.
    assert_eq!(folders(), [folder]);
    cargo(&first, "check")
        .with_stderr_contains("[FRESH] member v0.1.0 ([ROOT]/first)")
        .run();
    first.build_dir().rm_rf();
    collect();
    assert!(folders().is_empty());
}

/// Create a directory with a program that exits with `code`.
fn tool(directory: &str, code: u32, mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let directory = paths::root().join(directory);
    std::fs::create_dir_all(&directory).unwrap();
    let program = directory.join("fixture-tool");
    std::fs::write(&program, format!("#!/bin/sh\nexit {code}\n")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(mode)).unwrap();
    directory
}

/// Return `PATH` with other directories in front.
fn path_with(directories: &[&std::path::Path]) -> std::ffi::OsString {
    let inherited = std::env::var_os("PATH").unwrap();
    let directories = directories.iter().map(|path| path.to_path_buf());
    std::env::join_paths(directories.chain(std::env::split_paths(&inherited))).unwrap()
}

/// Write the exit code of a program that the script finds through `PATH`.
const START_TOOL: &str = r#"
    let status = std::process::Command::new("fixture-tool").status();
    let code = status.map_or(0, |status| status.code().unwrap());
    std::fs::write(out.join("value.rs"), format!("pub const VALUE: i32 = {code};")).unwrap();
"#;
const TOOL_VALUE: &str = r#"include!(concat!(env!("OUT_DIR"), "/value.rs"));"#;

/// Build a worktree and return the value that its script generated.
fn value_with_path(root: &str, script: &str, path: &std::ffi::OsStr) -> String {
    let p = worktree(root, script, TOOL_VALUE);
    p.change_file(
        "src/main.rs",
        r#"fn main() { println!("{}", member::VALUE); }"#,
    );
    cargo(&p, "build").env("PATH", path).run();
    let output = p.process(p.bin("member")).run();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[cargo_test]
fn program_found_earlier_on_path() {
    let old = tool("old", 11, 0o755);
    let new = tool("new", 22, 0o755);
    let build =
        |root, path: &[&std::path::Path]| value_with_path(root, START_TOOL, &path_with(path));
    assert_eq!(build("first", &[&old]), "11");
    assert_eq!(build("second", &[&new, &old]), "22");
    assert_eq!(build("third", &[&old, &new]), "11");
}

#[cargo_test]
fn program_that_was_missing_from_path() {
    let new = tool("new", 22, 0o755);
    let build =
        |root, path: &[&std::path::Path]| value_with_path(root, START_TOOL, &path_with(path));
    assert_eq!(build("first", &[]), "0");
    assert_eq!(build("second", &[&new]), "22");
}

/// The contents of the files and `PATH` stay the same.
#[cargo_test]
fn program_that_becomes_executable() {
    let front = tool("front", 22, 0o644);
    let back = tool("back", 11, 0o755);
    let path = path_with(&[&front, &back]);
    assert_eq!(value_with_path("first", START_TOOL, &path), "11");
    tool("front", 22, 0o755);
    assert_eq!(value_with_path("second", START_TOOL, &path), "22");
    tool("front", 22, 0o644);
    assert_eq!(value_with_path("third", START_TOOL, &path), "11");
}

/// A script can use the text of `PATH` without starting a program.
#[cargo_test]
fn text_of_path() {
    let script = r#"
        let path = std::env::var("PATH").unwrap();
        let code = path.contains("/some-marker") as u32;
        std::fs::write(out.join("value.rs"), format!("pub const VALUE: u32 = {code};")).unwrap();
    "#;
    let marker = paths::root().join("some-marker");
    assert_eq!(value_with_path("first", script, &path_with(&[])), "0");
    assert_eq!(
        value_with_path("second", script, &path_with(&[&marker])),
        "1"
    );
    assert_eq!(value_with_path("third", script, &path_with(&[])), "0");
}

/// This file reveals variables without naming them.
#[cargo_test]
fn environment_from_the_kernel() {
    let script = r#"
        let environment = std::fs::read("/proc/self/environ").unwrap();
        let name = ["SOME", "OPTION="].join("_");
        let code = environment.windows(name.len()).any(|part| part == name.as_bytes()) as u32;
        std::fs::write(out.join("value"), code.to_string()).unwrap();
    "#;
    cargo(&worktree("first", script, ""), "check")
        .with_stderr_contains(RUN)
        .run();
    cargo(&worktree("second", script, ""), "check")
        .env("SOME_OPTION", "1")
        .with_stderr_contains(RUN)
        .run();
}

/// A shell can add a directory of the worktree to `PATH`.
#[cargo_test]
fn path_with_the_worktree() {
    let build = |root: &str, expected: &str| {
        let own = tool(&format!("{root}/tools"), 11, 0o755);
        let p = worktree(root, START_TOOL, TOOL_VALUE);
        // Creating the project removed the tool.
        assert_eq!(tool(&format!("{root}/tools"), 11, 0o755), own);
        let mut cmd = cargo(&p, "check");
        cmd.env("PATH", path_with(&[&own]));
        match expected {
            "runs" => cmd.with_stderr_contains(RUN),
            _ => cmd.with_stderr_does_not_contain(RUN),
        };
        cmd.run();
    };
    build("first", "runs");
    build("second", "reuses");
}

#[cargo_test]
fn damaged_native_folder_retries_an_intact_producer() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    native_package("");
    let check = |root: &str, runs: bool| {
        let p = native_worktree(root);
        let mut cmd = cargo(&p, "check");
        cmd.env(NATIVE, "true");
        if runs {
            cmd.with_stderr_contains(RUN);
        } else {
            cmd.env("CARGO_LOG", "cargo::compiler::custom_build=debug")
                .with_stderr_contains("[..]ignoring the shared run of a build script[..]")
                .with_stderr_does_not_contain(RUN);
        }
        cmd.run();
        let record = p
            .glob(p.build_dir().join("debug/build/**/root-output"))
            .next()
            .unwrap()
            .unwrap();
        let out = std::path::PathBuf::from(p.read_file(record));
        assert!(out.starts_with(paths::cargo_home().join("storage/v2/native-out")));
        assert_eq!(
            fs::read(out.join("location")).unwrap(),
            out.as_os_str().as_encoded_bytes()
        );
        out
    };
    let overwrite = |out: &Path, bytes: &[u8]| {
        let file = out.join("location");
        let mode = file.metadata().unwrap().permissions();
        assert!(mode.readonly());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, mode).unwrap();
    };

    // Leave the cached objects intact and both native directories sealed.
    let first = check("first", true);
    overwrite(&first, b"damaged");
    let second = check("second", true);
    assert_ne!(second, first);
    assert_eq!(fs::read(first.join("location")).unwrap(), b"damaged");

    // The newer result is preferred. Reject it before pinning its path and
    // recover the first producer without running the script again.
    overwrite(&first, first.as_os_str().as_encoded_bytes());
    overwrite(&second, b"damaged");
    assert_eq!(check("third", false), first);
    assert_eq!(fs::read(second.join("location")).unwrap(), b"damaged");
    assert_eq!(folders().len(), 2);
}

#[cargo_test]
fn damaged_native_object_recovers_in_a_new_folder() {
    use std::os::unix::fs::PermissionsExt;

    native_package("");
    let first = native_worktree("first");
    cargo(&first, "build").env(NATIVE, "true").run();
    let [folder] = folders().try_into().unwrap();
    let storage = paths::cargo_home().join("storage/v2");
    let object = first
        .glob(storage.join("objects/*/*"))
        .map(Result::unwrap)
        .find(|path| std::fs::read(path).unwrap() == folder.as_os_str().as_encoded_bytes())
        .unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(
        folder.parent().unwrap(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::remove_dir_all(folder.parent().unwrap()).unwrap();
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, b"damaged").unwrap();

    let second = native_worktree("second");
    cargo(&second, "build")
        .env(NATIVE, "true")
        .with_stderr_contains(RUN)
        .run();
    let [replacement] = folders().try_into().unwrap();
    assert_ne!(replacement, folder);
    assert_eq!(
        second.process(second.bin("member")).run().stdout,
        format!("{}\n", replacement.display()).into_bytes()
    );
    cargo(&native_worktree("third"), "build")
        .env(NATIVE, "true")
        .with_stderr_does_not_contain(RUN)
        .run();

    // Repair the older object and damage the most recent candidate.
    // Recovery must consume the other verified producer before rebuilding.
    let newer = first
        .glob(storage.join("objects/*/*"))
        .map(Result::unwrap)
        .find(|path| std::fs::read(path).unwrap() == replacement.as_os_str().as_encoded_bytes())
        .unwrap();
    std::fs::write(&object, folder.as_os_str().as_encoded_bytes()).unwrap();
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(
        replacement.parent().unwrap(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::remove_dir_all(replacement.parent().unwrap()).unwrap();
    std::fs::remove_file(&newer).unwrap();
    std::fs::write(newer, b"damaged").unwrap();
    let fourth = native_worktree("fourth");
    cargo(&fourth, "build")
        .env(NATIVE, "true")
        .env("CARGO_LOG", "cargo::compiler::custom_build=debug")
        .with_stderr_contains("[..]ignoring the shared run of a build script[..]")
        .with_stderr_does_not_contain(RUN)
        .run();
    assert_eq!(
        fourth.process(fourth.bin("member")).run().stdout,
        format!("{}\n", folder.display()).into_bytes()
    );
}

#[cargo_test]
fn shared_script_folder_requires_a_pin_for_each_target() {
    let p = worktree("first", GENERATE, INCLUDE);
    executes(&p);
    let [folder] = folders().try_into().unwrap();
    let users = folder
        .parent()
        .unwrap()
        .with_file_name("out-users")
        .join(folder.file_name().unwrap());
    let mut pins = std::fs::read_dir(users).unwrap();
    let pin = pins.next().unwrap().unwrap().path();
    assert!(pins.next().is_none());

    // Leave a live pin to the same bytes from a different target.
    let peer = worktree("peer", GENERATE, INCLUDE);
    reuses(&peer);
    std::fs::remove_file(pin).unwrap();

    // Without a cache lookup, only running the script can recover its output.
    p.cargo("check -v")
        .masquerade_as_nightly_cargo(&["trim-paths"])
        .with_stderr_contains(RUN)
        .run();
    cargo(&peer, "check")
        .with_stderr_contains("[FRESH] member v0.1.0 ([ROOT]/peer)")
        .run();
}

#[cargo_test]
fn copied_target_needs_its_own_private_folder() {
    let mark = paths::root().join("mark");
    native_package(&format!(
        r#"std::fs::write({mark:?}, b"side effect").unwrap();"#
    ));
    let p = native_worktree("original");
    cargo(&p, "build").env(NATIVE, "true").run();
    let [original] = folders().try_into().unwrap();
    let copy = paths::root().join("copy");
    p.process("cp")
        .arg("-a")
        .arg(p.build_dir())
        .arg(&copy)
        .run();
    cargo(&p, "build")
        .env(NATIVE, "true")
        .env("CARGO_TARGET_DIR", &copy)
        .with_stderr_contains(RUN)
        .run();
    assert_eq!(folders().len(), 2);
    assert!(original.join("location").exists());
    assert_ne!(
        p.process(copy.join("debug/member")).run().stdout,
        p.process(p.bin("member")).run().stdout
    );
    cargo(&p, "build")
        .env(NATIVE, "true")
        .with_stderr_does_not_contain(RUN)
        .run();
}

#[cargo_test]
fn writable_custom_layout_has_no_durable_private_pin() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let help = std::process::Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"))
        .arg("--help")
        .output()
        .unwrap();
    if !String::from_utf8_lossy(&help.stdout).contains("--tmp-overlay") {
        return;
    }
    native_package(r#"assert!(out.starts_with("/native-vfs/build"));"#);
    let p = native_worktree("writable");
    cargo(&p, "generate-lockfile").run();
    crate::virtual_paths::virtual_cargo(&p, "vfs --writable --config virtual-paths.snapshot=true")
        .env(NATIVE, "true")
        .args(&["--config", "virtual-paths.root='/native-vfs'", "--"])
        .arg(crate::utils::cargo_exe())
        .args(&[
            "build",
            "-Zbuild-cache",
            "--target-dir",
            "/native-vfs/build",
        ])
        .run();
}

#[cargo_test]
fn native_runtime_search_uses_the_declared_locations() {
    native_package(
        r#"
        let case = std::env::var("CASE").unwrap();
        let external = match case.as_str() {
            "sdk" => {
                let external = std::path::PathBuf::from(std::env::var_os("EXTERNAL_LIBS").unwrap());
                std::fs::create_dir_all(external.join("headers")).unwrap();
                std::os::unix::fs::symlink(external.join("headers"),out.join("a-sdk")).unwrap();
                out.join("a-sdk/../lib")
            }
            "sibling" => out.join("../lib"),
            "direct" => out.parent().unwrap().join("lib"),
            _ => std::path::PathBuf::from(std::env::var_os("EXTERNAL_LIBS").unwrap()),
        };
        let src = out.join("answer.c");
        for (dir, value) in [(out.join("m"), 1), (out.join("z"), 2), (external.clone(), 3)] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&src, format!("int answer(void){{return {value};}}")).unwrap();
            assert!(std::process::Command::new("cc")
                .args(["-shared","-fPIC","-o"]).arg(dir.join("libscript_answer.so"))
                .arg(&src).status().unwrap().success());
        }
        match std::env::var("CASE").unwrap().as_str() {
            "external" => std::os::unix::fs::symlink(&external, out.join("a")).unwrap(),
            "sdk" | "sibling" | "direct" => (),
            "internal" => std::os::unix::fs::symlink("z", out.join("a")).unwrap(),
            _ => std::fs::create_dir(out.join("a")).unwrap(),
        }
        let first = match case.as_str() {
            "parent" => out.join("a/../z"),
            "sdk" | "sibling" | "direct" => external,
            _ => out.join("a"),
        };
        println!("cargo::rustc-link-search=native={}",first.display());
        println!("cargo::rustc-link-search=native={}",out.join("m").display());
        println!("cargo::rustc-link-lib=dylib=script_answer");
    "#,
    );
    for (case, expected) in [
        ("external", "3\n"),
        ("internal", "2\n"),
        ("parent", "2\n"),
        ("sdk", "3\n"),
        ("sibling", "3\n"),
        ("direct", "3\n"),
    ] {
        for opt in ["false", "true"] {
            let p = native_worktree(&format!("{case}-{opt}"));
            p.change_file(
                "src/main.rs",
                r#"
                extern crate generated;
                extern "C" { fn answer() -> i32; }
                fn main() { println!("{}", unsafe { answer() }); }
            "#,
            );
            cargo(&p, "run")
                .env("EXTERNAL_LIBS", p.root().join("external"))
                .env("CASE", case)
                .env(NATIVE, opt)
                .with_stdout_data(expected)
                .run();
        }
    }
}

#[cargo_test]
fn private_native_library_is_available_at_runtime() {
    native_package(
        r#"
        let libs = out.join("lib");
        std::fs::create_dir_all(&libs).unwrap();
        let src = out.join("answer.c");
        std::fs::write(&src, "int answer(void){return 42;}").unwrap();
        assert!(std::process::Command::new("cc")
            .args(["-shared","-fPIC","-o"]).arg(libs.join("libscript_answer.so"))
            .arg(src).status().unwrap().success());
        println!("cargo::rustc-link-search=native={}",libs.display());
        println!("cargo::rustc-link-lib=dylib=script_answer");
        std::fs::write(out.join("../effect"),b"private").unwrap();
    "#,
    );
    let p = native_worktree("dynamic");
    p.change_file("src/main.rs",r#"
        extern "C" { fn answer() -> i32; }
        fn main() {
            let dir = std::path::Path::new(generated::DIR).join("lib");
            assert!(std::env::split_paths(&std::env::var_os("LD_LIBRARY_PATH").unwrap()).any(|p|p==dir));
            println!("{}",unsafe { answer() });
        }
        #[test]
        fn check_answer() { main(); }
    "#);
    cargo(&p, "run")
        .env(NATIVE, "true")
        .with_stdout_data("42\n")
        .run();
    cargo(&p, "run")
        .env(NATIVE, "true")
        .with_stderr_does_not_contain(RUN)
        .with_stdout_data("42\n")
        .run();
    cargo(&p, "test")
        .env(NATIVE, "true")
        .with_stdout_contains("[..]1 passed[..]")
        .run();
}

#[cargo_test]
fn native_effect_outside_initial_folder_retains_its_location() {
    native_package(
        r#"
        std::fs::write(out.join("location"),b"relocatable").unwrap();
        let effect = std::env::var_os("EFFECT").map(std::path::PathBuf::from)
            .unwrap_or_else(||out.join("../effect"));
        std::fs::write(effect,out.as_os_str().as_encoded_bytes()).unwrap();
    "#,
    );
    cargo(&native_worktree("a"), "build")
        .env(NATIVE, "true")
        .run();
    let [original] = folders().try_into().unwrap();
    cargo(&native_worktree("peer"), "build")
        .env(NATIVE, "true")
        .run();
    let p = native_worktree("gc");
    p.cargo("clean gc -Zgc --max-shared-storage-size=0")
        .args(&["-Zbuild-cache", "-Zshared-object-storage"])
        .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
        .run();
    assert_eq!(folders().len(), 2);
    for folder in folders() {
        assert_eq!(
            std::fs::read(folder.join("../effect")).unwrap(),
            folder.as_os_str().as_encoded_bytes()
        );
    }
    assert_eq!(
        std::fs::read(original.join("location")).unwrap(),
        b"relocatable"
    );
    let effect = original.join("second");
    cargo(&native_worktree("b"), "build")
        .env(NATIVE, "true")
        .env("EFFECT", &effect)
        .run();
    let second = std::path::PathBuf::from(std::fs::read_to_string(effect).unwrap());
    assert_ne!(original, second);
    assert_eq!(
        std::fs::read(second.join("location")).unwrap(),
        b"relocatable"
    );
}

#[cargo_test]
fn native_search_path_from_dependency_metadata() {
    native_package(
        r#"
        std::fs::create_dir(out.join("build")).unwrap();
        std::fs::create_dir(out.join("lib")).unwrap();
        let src = out.join("answer.c");
        std::fs::write(&src, "int answer(void){return 42;}").unwrap();
        assert!(std::process::Command::new("cc")
            .args(["-shared","-fPIC","-o"]).arg(out.join("lib/libdep_answer.so"))
            .arg(src).status().unwrap().success());
        println!("cargo::metadata=root={}",out.canonicalize().unwrap().display());
        std::fs::write(out.join("../effect"),b"private").unwrap();
    "#,
    );
    let p = native_worktree("consumer");
    p.change_file(
        "build.rs",
        r#"
        fn main() {
            let dep = std::env::var("DEP_NATIVE_ROOT").unwrap();
            let out = std::env::var("OUT_DIR").unwrap();
            println!("cargo::rustc-link-search=native={dep}/build/../lib");
            println!("cargo::rustc-link-search=native={out}");
            println!("cargo::rustc-link-search={out}/first");
            std::fs::create_dir_all(format!("{out}/first")).unwrap();
            std::fs::write("local", b"ordinary").unwrap();
            println!("cargo::rustc-link-lib=dylib=dep_answer");
        }
    "#,
    );
    p.change_file("src/main.rs",r#"
        extern "C" { fn answer() -> i32; }
        fn main() {
            let dirs = std::env::split_paths(&std::env::var_os("LD_LIBRARY_PATH").unwrap()).collect::<Vec<_>>();
            let dep = std::path::Path::new(generated::DIR).canonicalize().unwrap().join("build/../lib");
            let own = std::path::Path::new(env!("OUT_DIR"));
            let pos = |dir:&std::path::Path| dirs.iter().position(|p|p==dir).unwrap();
            assert!(pos(&own.join("first")) < pos(&dep) && pos(&dep) < pos(own), "{dirs:?}");
            println!("{}",unsafe { answer() });
        }
    "#);
    let home = paths::cargo_home().with_file_name("linked-home");
    std::os::unix::fs::symlink(paths::cargo_home(), &home).unwrap();
    cargo(&p, "run")
        .env("CARGO_HOME", &home)
        .env(NATIVE, "true")
        .with_stdout_data("42\n")
        .run();
}

#[cargo_test]
fn native_parent_in_generated_file() {
    native_package(
        r#"
        let parent = out.parent().unwrap().canonicalize().unwrap();
        std::fs::write(out.join("location"), parent.as_os_str().as_encoded_bytes()).unwrap();
    "#,
    );
    let p = native_worktree("first");
    cargo(&p, "build").env(NATIVE, "true").run();
    let output = p.process(p.bin("member")).run().stdout;
    let parent = std::path::PathBuf::from(String::from_utf8(output).unwrap().trim());
    assert!(parent.join("out/location").is_file(), "{parent:?}");
    cargo(&native_worktree("second"), "build")
        .env(NATIVE, "true")
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn native_parent_in_directive() {
    native_package(
        r#"
        std::fs::write(out.join("location"), "relocatable").unwrap();
        println!("cargo::rustc-env=PRIVATE_ROOT={}",out.parent().unwrap().display());
    "#,
    );
    let p = native_worktree("first");
    cargo(&p, "build").env(NATIVE, "true").run();
    let [folder] = folders().try_into().unwrap();
    assert!(folder.ends_with("out"), "{folder:?}");
    cargo(&native_worktree("second"), "build")
        .env(NATIVE, "true")
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn native_parent_in_stderr() {
    native_package(
        r#"
        std::fs::write(out.join("location"), "relocatable").unwrap();
        eprintln!("generated in {}",out.parent().unwrap().display());
    "#,
    );
    cargo(&native_worktree("first"), "build")
        .env(NATIVE, "true")
        .run();
    let [folder] = folders().try_into().unwrap();
    assert!(folder.ends_with("out"), "{folder:?}");
    cargo(&native_worktree("second"), "build")
        .env(NATIVE, "true")
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn native_parent_spellings_stay_private() {
    native_package(
        r#"
        std::fs::write(out.join("location"), "relocatable").unwrap();
        println!("cargo::rerun-if-env-changed=CASE");
        match std::env::var("CASE").unwrap().as_str() {
            "directive" => println!("cargo::rustc-env=PRIVATE_ROOT={}/..", out.display()),
            "stderr" => eprintln!("parent={}/./../out", out.display()),
            "quoted" => eprintln!("\"{}/..\"", out.display()),
            "space" => {
                std::fs::create_dir(out.join("a b")).unwrap();
                eprintln!("path={}/a b/../..",out.display());
            }
            "newline" => {
                std::fs::create_dir(out.join("a\nb")).unwrap();
                std::fs::write(out.join("walk"),format!("{}/a\nb/../..",out.display())).unwrap();
            }
            "typographic" => eprintln!("‘{}/..’",out.display()),
            "delimiter" => std::fs::write(out.join("uri"),format!("{}/..;",out.display())).unwrap(),
            "file" => std::fs::write(out.join("uri"), out.display().to_string().replace('+', "%2B")).unwrap(),
            "escaped" => println!("cargo::rustc-env=PATTERN={}", out.display().to_string().replace('+', "\\+")),
            _ => unreachable!(),
        }
    "#,
    );
    for case in [
        "directive",
        "stderr",
        "file",
        "escaped",
        "quoted",
        "delimiter",
        "space",
        "typographic",
        "newline",
    ] {
        for n in 0..2 {
            cargo(&native_worktree(&format!("{case}-{n}")), "build")
                .env(NATIVE, "true")
                .env("CASE", case)
                .with_stderr_contains(RUN)
                .run();
        }
    }
    assert_eq!(folders().len(), 18);
    assert!(
        folders()
            .iter()
            .all(|dir| !dir.metadata().unwrap().permissions().readonly())
    );
}

#[cargo_test]
fn native_relative_paths_inside_the_folder_are_shared() {
    native_package(
        r#"
        std::fs::create_dir(out.join("build")).unwrap();
        std::fs::create_dir(out.join("lib")).unwrap();
        std::fs::create_dir(out.join("...")).unwrap();
        let dir = out.join("build/../lib");
        std::fs::write(out.join("search"),dir.as_os_str().as_encoded_bytes()).unwrap();
        println!("cargo::rustc-link-search=native={}",dir.display());
        eprintln!("\"{}\"",dir.display());
        println!("OUT_DIR = Some({})\n-Ivendor/../include",out.display());
        let record = format!("-I{}/lib ",out.display()).repeat(10000);
        std::fs::write(out.join("log"),format!("{record}\n-Ivendor/../include")).unwrap();
        eprintln!("{}",out.join("...").display());
    "#,
    );
    cargo(&native_worktree("first"), "build")
        .env(NATIVE, "true")
        .run();
    cargo(&native_worktree("second"), "build")
        .env(NATIVE, "true")
        .with_stderr_does_not_contain(RUN)
        .run();
}

#[cargo_test]
fn native_parent_through_a_link_stays_private() {
    native_package(
        r#"
        std::os::unix::fs::symlink(".", out.join("alias")).unwrap();
        println!("cargo::rustc-env=ROOT={}/alias/..",out.display());
    "#,
    );
    for name in ["first", "second"] {
        cargo(&native_worktree(name), "build")
            .env(NATIVE, "true")
            .with_stderr_contains(RUN)
            .run();
    }
}

/// Set CARGO_TEST_PREVIOUS_COLLECTOR to exercise an older v2 collector.
#[cargo_test]
fn native_folders_survive_collection_by_another_client() {
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=PRIVATE");
        if std::env::var_os("PRIVATE").is_some() {
            std::fs::write(out.join("../local"),"local").unwrap();
        }
    "#,
    );
    let published = native_worktree("published");
    let private = native_worktree("private");
    cargo(&published, "build").env(NATIVE, "true").run();
    cargo(&private, "build")
        .env(NATIVE, "true")
        .env("PRIVATE", "1")
        .run();
    let collect = |limit: &str| {
        let mut cmd = match std::env::var_os("CARGO_TEST_PREVIOUS_COLLECTOR") {
            Some(bin) => published.process(bin),
            None => published.cargo(""),
        };
        cmd.args(&[
            "clean",
            "gc",
            "-Zgc",
            "-Zbuild-cache",
            "-Zshared-object-storage",
        ])
        .arg(format!("--max-shared-storage-size={limit}"))
        .masquerade_as_nightly_cargo(&["gc", "build-cache", "shared-object-storage"])
        .run();
    };
    let paths = folders();
    assert_eq!(paths.len(), 2);
    collect("1GB");
    cargo(&native_worktree("reuse"), "build")
        .env(NATIVE, "true")
        .with_stderr_does_not_contain(RUN)
        .run();
    collect("0");
    for folder in paths {
        assert!(folder.join("location").is_file(), "{folder:?}");
    }
    cargo(&private, "build")
        .env(NATIVE, "true")
        .env("PRIVATE", "1")
        .with_stderr_does_not_contain(RUN)
        .run();
}
#[cargo_test]
fn virtual_native_output_reuses_relocatable_reruns() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        std::fs::write(out.join("location"), std::env::var("NATIVE_INPUT").unwrap()).unwrap();
    "#,
    );
    let p = native_worktree("member");
    // Relocatable files move to permanent folders. The ordinary OUT_DIR is
    // empty again but the adjacent run directory contains the last result.
    for value in ["one", "two"] {
        virtual_native(&p, value)
            .with_stderr_contains(VIRTUAL_RUN)
            .with_stdout_data(format!("{value}\n"))
            .run();
    }
    assert_eq!(folders().len(), 2);
    virtual_native(&p, "one")
        .with_stderr_does_not_contain(VIRTUAL_RUN)
        .with_stdout_data("one\n")
        .run();
}

#[cargo_test]
fn virtual_native_output_consumer_ignores_metadata() {
    virtual_consumer_folder(true);
}

#[cargo_test]
fn virtual_native_output_consumer_without_metadata() {
    virtual_consumer_folder(false);
}

fn virtual_consumer_folder(advertise: bool) {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(if advertise {
        r#"println!("cargo::metadata=root={}", out.display());"#
    } else {
        ""
    });
    let consumer = |root: &str| {
        let p = native_worktree(root);
        p.change_file("trigger", "first");
        p.change_file(
            "build.rs",
            &format!(
                r#"fn main() {{
                    println!("cargo::rerun-if-changed=trigger");
                    assert_eq!(std::env::var_os("DEP_NATIVE_ROOT").is_some(), {advertise});
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(format!("{{out}}/location"), out).unwrap();
                }}"#
            ),
        );
        p.change_file(
            "src/main.rs",
            r#"fn main() {
                assert!(generated::DIR.starts_with("/cargo/build/debug/"));
                let location = include_str!(concat!(env!("OUT_DIR"), "/location"));
                assert_eq!(location, env!("OUT_DIR"));
                println!("{location}");
            }"#,
        );
        p
    };

    // Only the consumer's own path is embedded. The next run should promote
    // its output to a permanent folder, even when DEP_NATIVE_ROOT was set.
    let first = consumer("first");
    let ordinary = virtual_native(&first, "one")
        .with_stdout_contains("/cargo/build/debug/[..]/out")
        .run()
        .stdout;
    assert!(folders().is_empty());
    let promoted = virtual_native(&consumer("second"), "one")
        .with_stderr_contains(VIRTUAL_RUN)
        .with_stdout_contains("/cargo/generated/[..]")
        .run()
        .stdout;
    assert_eq!(folders().len(), 1);
    let reuse = |p: &Project| {
        let output = virtual_native(p, "one")
            .with_stderr_does_not_contain(VIRTUAL_RUN)
            .run();
        assert_eq!(output.stdout, promoted);
    };
    reuse(&consumer("third"));

    // Simulate a different umask for this consumer only. Its own build
    // directories are empty, and the promoted folder has the same inputs.
    {
        use std::os::unix::fs::PermissionsExt as _;
        let p = consumer("other-mode");
        let relative = std::str::from_utf8(&ordinary)
            .unwrap()
            .trim()
            .strip_prefix("/cargo/build/")
            .unwrap();
        let before = first.build_dir().join(relative);
        let mode = before.metadata().unwrap().permissions().mode() & 0o777;
        let other = if mode == 0o700 { 0o750 } else { 0o700 };
        let out = p.build_dir().join(relative);
        for dir in [out.with_file_name("run"), out] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(other)).unwrap();
        }
        reuse(&p);
    }
    // Invalidate the local fingerprint without changing any observed input.
    // The first worktree still has the original, nonempty OUT_DIR.
    first.change_file("trigger", "rerun");
    reuse(&first);
}

#[cargo_test]
fn virtual_native_output_explains_occupied_consumer_run() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(r#"println!("cargo::metadata=root={}", out.display());"#);
    let p = native_worktree("consumer");
    p.change_file(
        "build.rs",
        r#"fn main() {
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        if std::env::var("NATIVE_INPUT").unwrap() == "write" {
            let out = std::env::var("OUT_DIR").unwrap();
            let root = std::env::var("DEP_NATIVE_ROOT").unwrap();
            std::fs::write(format!("{out}/root"), root).unwrap();
        }
    }"#,
    );
    // Only the run record remains after the first invocation.
    virtual_native(&p, "empty").run();
    virtual_native(&p, "write")
        .with_stderr_contains(
            "[..]build script of `member [..]was not shared because it did not start with verified empty output and run directories",
        )
        .with_stderr_does_not_contain("[..]wrote the location `/cargo/build`[..]")
        .run();
}

#[cargo_test]
fn virtual_native_output_reports_unavailable_destination() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(r#"println!("cargo::metadata=root={}", out.display());"#);
    let consumer = |name| {
        let p = native_worktree(name);
        p.change_file(
            "build.rs",
            r#"fn main() {
                println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
                let out = std::env::var("OUT_DIR").unwrap();
                let root = std::env::var("DEP_NATIVE_ROOT").unwrap();
                std::fs::write(format!("{out}/root"), root).unwrap();
            }"#,
        );
        p
    };
    let decision = |p: &Project, value: &str| {
        let output = virtual_native(p, value)
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .run();
        let stderr = String::from_utf8(output.stderr).unwrap();
        member_script_record(&stderr)["decision"].clone()
    };
    let first = consumer("first");
    assert_eq!(decision(&first, "one")["reason"], "empty-index");
    assert_eq!(decision(&consumer("other"), "one")["outcome"], "installed");
    // The stored tree is valid. The first checkout already has outputs,
    // so Cargo cannot recompute the destination-bound request there.
    assert_eq!(
        decision(&first, "two"),
        serde_json::json!({"outcome":"miss","reason":"no-match"})
    );
}

#[cargo_test]
fn virtual_native_output_follows_forwarded_metadata() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        println!("cargo::metadata=root={}", out.display());
        std::fs::write(out.join("value"), std::env::var("NATIVE_INPUT").unwrap()).unwrap();
    "#,
    );
    Package::new("relay", "1.0.0")
        .links("bridge")
        .dep("generated", "1")
        .file(
            "Cargo.toml",
            "[package]\nname='relay'\nversion='1.0.0'\nlinks='bridge'\nedition='2021'\n\
             [dependencies]\ngenerated='1'",
        )
        .file(
            "build.rs",
            r#"fn main() {
                let root = std::env::var("DEP_NATIVE_ROOT").unwrap();
                println!("cargo::metadata=root={root}");
                std::fs::write(std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap())
                    .join("relay"), root).unwrap();
            }"#,
        )
        .file("src/lib.rs", "pub use generated::DIR;")
        .publish();
    // Neither consumer needs a links key to use another package's metadata.
    let script = r#"fn main() {
        let dep = std::env::var("DEP_NATIVE_ROOT").unwrap();
        let value = std::fs::read_to_string(format!("{dep}/value")).unwrap();
        let out = std::env::var("OUT_DIR").unwrap();
        std::fs::write(format!("{out}/input"), format!("root={dep}\nvalue={value}")).unwrap();
    }"#;
    let lib = r#"pub const INPUT: &str = include_str!(concat!(env!("OUT_DIR"), "/input"));"#;
    Package::new("binding", "1.0.0")
        .dep("generated", "1")
        .file("build.rs", script)
        .file("src/lib.rs", lib)
        .publish();
    let (repo, _) = cargo_test_support::git::new_repo("binding-git", |p| {
        p.file(
            "Cargo.toml",
            "[package]\nname='gitbinding'\nversion='1.0.0'\nedition='2021'\n\
             [dependencies]\ngenerated='1'",
        )
        .file("build.rs", script)
        .file("src/lib.rs", lib)
    });

    let run = |root: &str, value: &str, expected: usize| {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                &format!(
                    "{MANIFEST}\n[dependencies]\nrelay='1'\nbinding='1'\ngitbinding={{git='{}'}}",
                    repo.url()
                ),
            )
            // Only the intermediate crate can give the workspace this path.
            .file(
                "build.rs",
                &script.replace("DEP_NATIVE_ROOT", "DEP_BRIDGE_ROOT"),
            )
            .file(
                "src/main.rs",
                r#"fn main() {
                    let data = include_str!(concat!(env!("OUT_DIR"), "/input"));
                    assert_eq!(binding::INPUT, data);
                    assert_eq!(gitbinding::INPUT, data);
                    let (path, value) = data.strip_prefix("root=").unwrap()
                        .split_once("\nvalue=").unwrap();
                    assert_eq!(relay::DIR, path);
                    assert_eq!(std::fs::read_to_string(format!("{path}/value")).unwrap(), value);
                    println!("{value}");
                }"#,
            )
            .build();
        let output = virtual_native(&p, value)
            .with_stdout_data(format!("{value}\n"))
            .run();
        let log = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            log.matches("/build_script_build`").count(),
            expected,
            "{log}"
        );
        p.build_dir().rm_rf();
    };
    run("producer", "one", 5);
    run("restored", "one", 0);
    // Same metadata path, new bytes. The relay only forwards the name.
    run("changed", "two", 4);
}

#[cargo_test]
fn virtual_native_output_rechecks_observed_permissions() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(
        r#"
        use std::os::unix::fs::PermissionsExt;
        println!("cargo::rerun-if-env-changed=NATIVE_INPUT");
        println!("cargo::metadata=root={}", out.display());
        let mode = std::env::var("NATIVE_INPUT").unwrap();
        let file = out.join("file");
        std::fs::write(&file, "unchanged").unwrap();
        let bits = if mode == "original" { 0o600 } else { 0o400 };
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(bits)).unwrap();
        let dir = out.join("dir");
        std::fs::create_dir(&dir).unwrap();
        if mode == "private" {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let probe = out.join("probe");
        let bytes = if matches!(mode.as_str(), "longer" | "linked") { "longer" } else { "x" };
        std::fs::write(&probe, bytes).unwrap();
        if mode == "linked" {
            std::fs::hard_link(probe, out.join("alias")).unwrap();
        }
    "#,
    );
    Package::new("relay", "1.0.0")
        .links("bridge")
        .dep("generated", "1")
        .file(
            "Cargo.toml",
            "[package]\nname='relay'\nversion='1.0.0'\nlinks='bridge'\nedition='2021'\n\
             [dependencies]\ngenerated='1'",
        )
        .file(
            "build.rs",
            r#"fn main() {
                use std::{env, fs, path::PathBuf};
                let root = PathBuf::from(env::var_os("DEP_NATIVE_ROOT").unwrap());
                let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                println!("cargo::metadata=root={}", root.display());
                fs::write(out.join("root"), root.as_os_str().as_encoded_bytes()).unwrap();
                fs::copy(root.join("file"), out.join("file")).unwrap();
                fs::create_dir(out.join("dir")).unwrap();
                fs::set_permissions(out.join("dir"), fs::metadata(root.join("dir")).unwrap().permissions()).unwrap();
            }"#,
        )
        .file("src/lib.rs", r#"pub const OUT: &str = env!("OUT_DIR");"#)
        .publish();
    let run = |root: &str, value: &str, expected: usize| {
        let p = project()
            .at(root)
            .file("Cargo.toml", &format!("{MANIFEST}\n[dependencies]\nrelay='1'"))
            // This consumer sees only the forwarded path and embeds no paths.
            .file(
                "build.rs",
                r#"fn main() {
                    use std::{env, fs, os::unix::fs::MetadataExt};
                    let root = env::var("DEP_BRIDGE_ROOT").unwrap();
                    let mode = |name| fs::metadata(format!("{root}/{name}")).unwrap().mode() & 0o777;
                    let out = env::var("OUT_DIR").unwrap();
                    fs::write(format!("{out}/modes"), format!("{} {}", mode("file"), mode("dir"))).unwrap();
                    let probe = fs::metadata(format!("{root}/probe")).unwrap();
                    fs::write(format!("{out}/stat"), format!("{} {}", probe.len(), probe.nlink())).unwrap();
                }"#,
            )
            .file(
                "src/main.rs",
                r#"fn main() {
                    use std::{fs, os::unix::fs::MetadataExt};
                    let root = fs::read_to_string(format!("{}/root", relay::OUT)).unwrap();
                    let modes = |dir: &str| {
                        let mode = |name| fs::metadata(format!("{dir}/{name}")).unwrap().mode() & 0o777;
                        format!("{} {}", mode("file"), mode("dir"))
                    };
                    assert_eq!(modes(relay::OUT), modes(&root));
                    assert_eq!(include_str!(concat!(env!("OUT_DIR"), "/modes")), modes(&root));
                    let probe = fs::metadata(format!("{root}/probe")).unwrap();
                    assert_eq!(include_str!(concat!(env!("OUT_DIR"), "/stat")),
                        format!("{} {}", probe.len(), probe.nlink()));
                    println!("{}", modes(&root));
                }"#,
            )
            .build();
        let output = virtual_native(&p, value).run();
        let log = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            log.matches("/build_script_build`").count(),
            expected,
            "{log}"
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let original = run("first", "original", 3);
    assert_eq!(run("restored", "original", 0), original);
    let readonly = run("readonly", "readonly", 3);
    assert_ne!(readonly, original);
    // Only the final consumer inspects probe, without opening it.
    assert_eq!(run("longer", "longer", 2), readonly);
    assert_eq!(run("linked", "linked", 2), readonly);
    assert_eq!(run("linked-again", "linked", 0), readonly);
    // With a restrictive umask the directory can already be private.
    if !readonly.ends_with(&format!(" {}\n", 0o700)) {
        let private = run("private", "private", 3);
        assert_ne!(private, readonly);
        assert_eq!(run("again", "private", 0), private);
    }
}

#[cargo_test]
fn virtual_native_output_restores_dependency_metadata_from_provider() {
    if !crate::virtual_paths::supported() {
        return;
    }
    native_package(r#"println!("cargo::metadata=root={}", out.display());"#);
    Package::new("binding", "1.0.0")
        .links("binding")
        .dep("generated", "1")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "binding"
                version = "1.0.0"
                edition = "2021"
                links = "binding"
                [dependencies]
                generated = "1"
            "#,
        )
        .file(
            "build.rs",
            r#"
            fn main() {
                let out = std::env::var("OUT_DIR").unwrap();
                let dep = std::env::var("DEP_NATIVE_ROOT").unwrap();
                std::fs::create_dir_all(format!("{out}/lib/pkgconfig")).unwrap();
                std::fs::write(
                    format!("{out}/lib/pkgconfig/binding.pc"),
                    format!("prefix={out}\nrequires={dep}"),
                ).unwrap();
            }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"pub const OUT: &str = env!("OUT_DIR"); pub use generated::DIR;"#,
        )
        .publish();
    let shared = paths::root().join("provider");
    let run = |root: &str, expected: usize| {
        let p = project()
            .at(root)
            .file("Cargo.toml", &format!("{MANIFEST}\n[dependencies]\nbinding = '1'"))
            .file(
                "src/main.rs",
                r#"
                fn main() {
                    use binding::{DIR, OUT};
                    assert_ne!(OUT, DIR);
                    for path in [OUT, DIR] {
                        assert!(path.starts_with("/cargo/build/debug/") && path.ends_with("/out"));
                    }
                    // Read both installed trees, even if every Rust artifact was restored.
                    let pc = std::fs::read_to_string(format!("{OUT}/lib/pkgconfig/binding.pc")).unwrap();
                    assert_eq!(pc, format!("prefix={OUT}\nrequires={DIR}"));
                    assert_eq!(std::fs::read_to_string(format!("{DIR}/location")).unwrap(), DIR);
                    println!("{pc}");
                }
                "#,
            )
            .build();
        let output = virtual_native(&p, "one")
            .env("CARGO_STORAGE_DIR", &shared)
            .args(&["--config", "storage.build-cache-wait=15"])
            .run();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            stderr.matches("/build_script_build`").count(),
            expected,
            "{stderr}"
        );
        assert!(folders().is_empty());
        p.build_dir().rm_rf();
        output.stdout
    };
    let original = run("first", 2);
    paths::cargo_home().join("storage").rm_rf();
    assert_eq!(run("second", 0), original);
}

fn native_provider_build(p: &Project, socket: &std::path::Path) -> Execs {
    let mut cmd = cargo(p, "build");
    cmd.env(NATIVE, "true")
        .env("CARGO_STORAGE_ENDPOINT", socket)
        .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "10000")
        .env("CARGO_LOG", "cargo::shared_storage::tier=debug")
        .args(&["--config", "storage.request-timeout-ms=5000"]);
    cmd
}

fn native_directory(p: &Project) -> std::path::PathBuf {
    let stdout = p.process(p.bin("member")).run().stdout;
    let out = std::path::PathBuf::from(std::str::from_utf8(&stdout).unwrap().trim());
    assert!(folders().contains(&out));
    out
}

/// Only the content digest connects a loose object to an archive member.
/// The archive deliberately assigns every member the wrong loose name.
#[cargo_test]
fn native_archive_supplies_verified_objects_from_the_provider() {
    use super::provider::{Fault, Server};
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    native_package(
        r#"
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};
        let lib = out.join("lib");
        fs::create_dir(&lib).unwrap();
        let mut archive = b"!<arch>\n".to_vec();
        for i in 0..=16u8 {
            let bytes = vec![i; 4097];
            let path = lib.join(format!("piece{i}.o"));
            fs::write(&path, &bytes).unwrap();
            let mode = if i % 2 == 0 { 0o600 } else { 0o700 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            if i < 16 {
                // System V short names and odd-length payloads with newline padding.
                let name = format!("piece{}.o/", i + 1);
                let header = format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", 0, 0, 0, 100644, bytes.len());
                assert_eq!(header.len(), 60);
                archive.extend_from_slice(header.as_bytes());
                archive.extend_from_slice(&bytes);
                archive.push(b'\n');
            }
        }
        fs::write(lib.join("libdemo.a"), archive).unwrap();
        symlink("piece1.o", lib.join("alias")).unwrap();
        "#,
    );
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("provider"));
    server.allow_timeout_ms(5000);
    let build = |p: &Project| native_provider_build(p, &socket);
    let seed = native_worktree("seed");
    build(&seed)
        .args(&["--config", "storage.build-cache-wait=10"])
        .with_stderr_contains(RUN)
        .run();
    let original = native_directory(&seed);
    let archive = fs::read(original.join("lib/libdemo.a")).unwrap();
    let hash = blake3::hash(&archive);
    let key = |bytes: &[u8]| format!("object/{}", blake3::hash(bytes));
    let check = |out: &Path| {
        let lib = out.join("lib");
        assert_eq!(fs::read(lib.join("libdemo.a")).unwrap(), archive);
        assert_eq!(
            fs::read_link(lib.join("alias")).unwrap(),
            Path::new("piece1.o")
        );
        assert_eq!(fs::read(lib.join("alias")).unwrap(), vec![1; 4097]);
        for i in 0..=16u8 {
            let path = lib.join(format!("piece{i}.o"));
            let metadata = path.symlink_metadata().unwrap();
            assert!(metadata.is_file());
            let mode = if i % 2 == 0 { 0o400 } else { 0o500 };
            assert_eq!(metadata.mode() & 0o7777, mode);
            assert_eq!(fs::read(path).unwrap(), vec![i; 4097]);
        }
    };
    check(&original);
    // Keep publication compatible with older clients. Every loose object
    // must be present even though this client needs to fetch only one.
    assert_eq!(server.read(&key(&archive)), archive);
    for i in 0..=16u8 {
        let bytes = vec![i; 4097];
        assert_eq!(server.read(&key(&bytes)), bytes);
    }
    let evict = |p: &Project| {
        p.build_dir().rm_rf();
        paths::cargo_home().join("storage").rm_rf();
        assert!(!original.exists());
    };
    evict(&seed);
    let reader = native_worktree("reader");
    server.fault(Fault::ReadOnly);
    assert!(server.take_gets().is_empty());
    build(&reader).with_stderr_does_not_contain(RUN).run();
    let gets = server.take_gets();
    let count = |key: String| gets.iter().filter(|item| **item == key).count();
    assert_eq!(count(key(&archive)), 1, "{gets:?}");
    for i in 0..=16u8 {
        // piece16.o appears by name in the archive but its bytes do not.
        assert_eq!(
            count(key(&vec![i; 4097])),
            usize::from(i == 16),
            "piece{i}: {gets:?}"
        );
    }
    assert_eq!(native_directory(&reader), original);
    check(&original);

    // A damaged archive must fail whole-object verification before any
    // restored folder can become visible. A fresh script gets a new folder.
    evict(&reader);
    server.fault(Fault::CorruptObject(hash));
    let damaged = native_worktree("damaged");
    build(&damaged)
        .with_stderr_contains("[..]storage lookup failed[..]")
        .with_stderr_contains(RUN)
        .run();
    assert!(server.take_gets().contains(&key(&archive)));
    assert!(!original.exists());
    let rebuilt = native_directory(&damaged);
    assert_ne!(rebuilt, original);
    check(&rebuilt);
}

#[cargo_test]
fn native_headers_from_checked_registry_archive() {
    use super::provider::{Fault, Server};
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    // Keep one input with the right name and length but different contents.
    let mut package = native_package_builder(
        r#"
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let include = out.join("include");
        fs::create_dir(&include).unwrap();
        for i in 0..=33 {
            let name = format!("feature{i}.h");
            let mut bytes = fs::read(std::path::Path::new("vendor").join(&name)).unwrap();
            if i == 32 {
                let pos = bytes.len() - 2;
                assert_eq!(bytes[pos], b'0');
                bytes[pos] = b'1';
            }
            let file = include.join(name);
            fs::write(&file, bytes).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        "#,
    );
    let header = |i, value| format!("#define FEATURE_{i} {value}\n");
    for i in 0..=32 {
        package.file(&format!("vendor/feature{i}.h"), &header(i, 0));
    }
    // After 32 matches, the generated header and this unrelated one
    // exhaust the budget. A later exact match still comes from the provider.
    package.file("vendor/unused.h", "unused");
    package.file("vendor/feature33.h", &header(33, 0));
    let checksum = package.publish();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("provider"));
    server.allow_timeout_ms(5000);
    let seed = native_worktree("seed");
    assert!(server.take_gets().is_empty());
    native_provider_build(&seed, &socket)
        .args(&["--config", "storage.build-cache-wait=10"])
        .with_stderr_contains(RUN)
        .run();
    let original = native_directory(&seed);
    assert!(seed.read_file("Cargo.lock").contains(&checksum));
    let [archive] = seed
        .glob(paths::cargo_home().join("registry/cache/*/generated-1.0.0.crate"))
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let compressed = fs::read(&archive).unwrap();
    assert_eq!(compressed, fs::read(package.archive_dst()).unwrap());
    let key = |bytes: &[u8]| format!("object/{}", blake3::hash(bytes));
    let check = |out: &Path, gets: &[String], copied: usize, downloaded: usize| {
        let count = |key: String| gets.iter().filter(|item| **item == key).count();
        assert_eq!(out, original);
        assert_eq!(count(key(out.as_os_str().as_encoded_bytes())), downloaded);
        let include = out.join("include");
        assert_eq!(fs::read_dir(&include).unwrap().count(), 34);
        for i in 0..=33 {
            let path = include.join(format!("feature{i}.h"));
            let metadata = path.symlink_metadata().unwrap();
            assert!(metadata.is_file());
            assert_eq!(metadata.mode() & 0o7777, 0o400);
            let bytes = header(i, if i == 32 { 1 } else { 0 }).into_bytes();
            assert_eq!(fs::read(&path).unwrap(), bytes);
            let object = key(&bytes);
            assert_eq!(server.read(&object), bytes);
            let expected = if i >= 32 { downloaded } else { copied };
            assert_eq!(count(object), expected, "{path:?}: {gets:?}");
        }
        assert_eq!(count(key(header(32, 0).as_bytes())), 0);
    };
    check(&original, &server.take_gets(), 0, 0);
    server.fault(Fault::ReadOnly);
    seed.build_dir().rm_rf();
    // Exercise the ordinary fallback first, even on the old implementation.
    for (name, damaged) in [("fallback", true), ("reader", false)] {
        paths::cargo_home().join("storage").rm_rf();
        assert!(!original.exists());
        let mut cached = compressed.clone();
        if damaged {
            // Change only gzip MTIME. The tar stream is identical, but the
            // archive no longer matches the registry checksum in Cargo.lock.
            assert_eq!(&compressed[..3], &[0x1f, 0x8b, 8]);
            assert_eq!(compressed[3] & 2, 0); // no header CRC
            cached[4] ^= 1;
        }
        fs::remove_file(&archive).unwrap();
        fs::write(&archive, &cached).unwrap();
        let reader = native_worktree(name);
        native_provider_build(&reader, &socket)
            .with_stderr_does_not_contain(RUN)
            .run();
        assert_eq!(fs::read(&archive).unwrap(), cached);
        assert!(reader.read_file("Cargo.lock").contains(&checksum));
        check(
            &native_directory(&reader),
            &server.take_gets(),
            usize::from(damaged),
            1,
        );
        reader.build_dir().rm_rf();
    }
}
