//! Linux mount namespaces, including paths which escape a build in either
//! direction. These tests need unprivileged user namespaces.

use std::path::Path;
use std::process::Command;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, project};

fn roots_available() -> bool {
    [
        "/workspace",
        "/build",
        "/target",
        "/registry",
        "/git-checkouts",
        "/generated",
        "/toolchain",
    ]
    .iter()
    .all(|root| Path::new(root).symlink_metadata().is_err())
}

fn supported() -> bool {
    // A container may have bwrap installed but deny unshare.
    roots_available()
        && Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"))
            .args(["--unshare-user", "--dev-bind", "/", "/", "--", "true"])
            .status()
            .is_ok_and(|s| s.success())
}

fn virtual_cargo(p: &Project, args: &str) -> Execs {
    let mut cmd = p.cargo(args);
    cmd.arg("-Zvirtual-paths")
        .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"]);
    cmd
}

fn package(root: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["nested"]
            resolver = "3"
        "#,
        )
        .file(
            "nested/Cargo.toml",
            r#"
            [package]
            name = "example"
            version = "0.1.0"
            edition = "2024"
        "#,
        )
        .file("nested/data", "first")
        .file(
            "nested/build.rs",
            r#"
            use std::{env, fs, path::PathBuf};
            fn main() {
                let here = env::current_dir().unwrap();
                assert_eq!(here, PathBuf::from(env!("CARGO_MANIFEST_DIR")));
                assert_eq!(here, PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()));
                let file = here.join("data");
                println!("cargo::rerun-if-changed={}", file.display());
                let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                fs::write(out.join("generated"), fs::read(file).unwrap()).unwrap();
            }
        "#,
        )
        .file(
            "nested/src/main.rs",
            r#"
            const DATA: &str = include_str!(concat!(env!("OUT_DIR"), "/generated"));
            fn main() {
                let dir = env!("CARGO_MANIFEST_DIR");
                assert_eq!(std::env::var("CARGO_MANIFEST_DIR").unwrap(), dir);
                assert_eq!(std::fs::read_to_string(format!("{dir}/data")).unwrap(), DATA);
                println!("{dir} {DATA} {}", env!("OUT_DIR"));
            }
            #[test]
            fn available_at_runtime() {
                assert_eq!(std::env::current_dir().unwrap().to_str(), Some("/workspace/nested"));
                main();
            }
        "#,
        )
        .build()
}

#[cargo_test]
fn paths_are_visible_during_build_and_run_and_separate_from_host_artifacts() {
    if !supported() {
        return;
    }
    let p = package("tree with spaces");
    let run = |value: &str| {
        virtual_cargo(&p, "run")
            .with_stdout_data(format!("/workspace/nested {value} /build/debug/[..]/out\n"))
            .run();
    };
    run("first");
    virtual_cargo(&p, "test")
        .with_stdout_contains("test available_at_runtime ... ok")
        .run();
    let deps = p.read_file("target/debug/example.d");
    assert!(!deps.contains("/workspace/"), "{deps}");
    assert!(
        deps.contains("tree\\ with\\ spaces/nested/src/main.rs"),
        "{deps}"
    );
    p.cargo("run")
        .with_stdout_data(
            "[ROOT]/tree with spaces/nested first [ROOT]/tree with spaces/target/debug/[..]/out\n",
        )
        .run();
    run("first");
    p.change_file("nested/data", "second");
    run("second");
    virtual_cargo(&p, "build -v")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
}

#[cargo_test]
fn json_names_host_files_even_on_fresh_builds() {
    if !supported() {
        return;
    }
    let p = package("checkout");
    for fresh in [false, true] {
        let out = virtual_cargo(&p, "build --message-format=json --target-dir final")
            .env("CARGO_BUILD_BUILD_DIR", "intermediate")
            .arg("--manifest-path")
            .arg(p.root().join("nested/Cargo.toml"))
            .exec_with_output()
            .unwrap();
        let mut binary = false;
        let mut script = false;
        for line in std::str::from_utf8(&out.stdout).unwrap().lines() {
            let msg: serde_json::Value = serde_json::from_str(line).unwrap();
            let file = |name: &str| Path::new(msg[name].as_str().unwrap());
            match msg["reason"].as_str().unwrap() {
                "compiler-artifact" => {
                    assert_eq!(msg["fresh"], fresh);
                    assert_eq!(file("manifest_path"), p.root().join("nested/Cargo.toml"));
                    assert!(Path::new(msg["target"]["src_path"].as_str().unwrap()).is_file());
                    assert!(!msg["package_id"].as_str().unwrap().contains("/workspace/"));
                    if msg["executable"].is_string() {
                        assert_eq!(file("executable"), p.root().join("final/debug/example"));
                        assert!(file("executable").is_file());
                        binary = true;
                    }
                }
                "build-script-executed" => {
                    assert!(file("out_dir").starts_with(p.root().join("intermediate")));
                    assert!(file("out_dir").join("generated").is_file());
                    script = true;
                }
                _ => {}
            }
        }
        assert!(binary && script);
    }
}

#[cargo_test]
fn untrimmed_library_is_shared_only_with_matching_virtual_builds() {
    if !supported() {
        return;
    }
    let lib = |root| {
        project()
            .at(root)
            .file(
                "Cargo.toml",
                "[package]\nname='member'\nversion='0.1.0'\nedition='2024'",
            )
            .file(
                "src/lib.rs",
                r#"pub const DIR: &str = env!("CARGO_MANIFEST_DIR");"#,
            )
            .build()
    };
    let check = |p: &Project| {
        let mut cmd = virtual_cargo(p, "check -v -Zbuild-cache");
        cmd.env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    let first = lib("first");
    check(&first)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name member [..]")
        .run();
    let second = lib("second");
    check(&second)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    second
        .cargo("check -v -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name member [..]")
        .run();
    second.change_file("src/lib.rs", "pub const DIR: &str = \"changed\";");
    check(&second)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name member [..]")
        .run();
}

#[cargo_test]
fn registry_and_native_children() {
    if !supported() {
        return;
    }
    Package::new("dep", "1.0.0")
        .file(
            "src/lib.rs",
            r#"pub const ROOT: &str = env!("CARGO_MANIFEST_DIR");"#,
        )
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ndep='1'",
        )
        .file(
            "build.rs",
            r##"
            fn main() {
                let status = std::process::Command::new("sh")
                    .args(["-c", r#"test "$PWD" = /workspace && test "$(pwd -P)" = /workspace &&
                        test -d /toolchain/lib/rustlib && test "$TMPDIR" = /tmp &&
                        printf '%s' "$PWD" > "$OUT_DIR/result""#])
                    .status().unwrap();
                assert!(status.success());
            }
        "##,
        )
        .file(
            "src/main.rs",
            r#"
            fn main() {
                assert!(dep::ROOT.starts_with("/registry/src/"), "{}", dep::ROOT);
                assert_eq!(include_str!(concat!(env!("OUT_DIR"), "/result")), "/workspace");
            }
        "#,
        )
        .build();
    virtual_cargo(&p, "run").run();
}

#[cargo_test(requires = "cc")]
fn native_generator_and_link_search_paths() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='native'\nversion='0.1.0'\nedition='2024'",
        )
        .file(
            "generate.c",
            r#"
            #include <stdio.h>
            int main(void) { puts(__FILE__); return 0; }
        "#,
        )
        .file(
            "build.rs",
            r#"
            fn main() {
                let out = std::env::var("OUT_DIR").unwrap();
                let generator = format!("{out}/generator");
                let source = concat!(env!("CARGO_MANIFEST_DIR"), "/generate.c");
                assert!(std::process::Command::new("cc")
                    .args([source, "-o", &generator]).status().unwrap().success());
                let result = std::process::Command::new(generator).output().unwrap();
                assert!(result.status.success());
                assert_eq!(result.stdout, b"/workspace/generate.c\n");
                println!("cargo::rustc-link-search=native={out}");
            }
        "#,
        )
        .file("src/lib.rs", "")
        .build();
    let out = virtual_cargo(&p, "build --message-format=json")
        .exec_with_output()
        .unwrap();
    let script = std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|msg| msg["reason"] == "build-script-executed")
        .unwrap();
    let directory = script["out_dir"].as_str().unwrap();
    assert!(Path::new(directory).join("generator").is_file());
    assert_eq!(script["linked_paths"][0], format!("native={directory}"));
}

#[cargo_test]
fn package_local_outputs_prevent_trusted_script_reuse() {
    if !supported() {
        return;
    }
    let p = package("checkout");
    virtual_cargo(
        &p,
        "build -Zbuild-cache -Zbuild-cache-script=example --target-dir nested/target",
    )
    .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache", "build-cache-script"])
    .env(
        "CARGO_LOG",
        "cargo::shared_storage::build_cache::script=trace",
    )
    .with_stderr_contains("[..]script cache bypass: unsupported script[..]")
    .run();
}

#[cargo_test(nightly, reason = "uses rustc -Zassert-incr-state")]
fn stable_remaps_allow_incremental_state_to_move() {
    if !supported() {
        return;
    }
    let create = |root, value| {
        project()
        .at(root)
        .file("Cargo.toml", "[package]\nname='leaf'\nversion='0.1.0'\nedition='2024'\n[profile.dev]\ntrim-paths='all'")
        .file("src/lib.rs", &format!("pub fn value() -> u8 {{ {value} }}"))
        .executable("wrapper", r#"#!/bin/sh
if [ "$3" = leaf ] && [ -n "$PROBE" ]; then
    echo "checking incremental state" >&2
    exec "$@" -Zassert-incr-state=loaded
fi
exec "$@"
"#)
        .build()
    };
    let first = create("one", 1);
    let second = create("two", 2);
    let check = |p: &Project| {
        let mut cmd = virtual_cargo(p, "check -v");
        cmd.env("CARGO_INCREMENTAL", "1")
            .env("RUSTC_WRAPPER", p.root().join("wrapper"));
        cmd
    };
    check(&first)
        .with_stderr_contains("[RUNNING] [..]--remap-path-prefix=/workspace=. [..]--remap-path-prefix=/build=/cargo/build-dir [..]")
        .run();
    // Move just the finished session. No Cargo fingerprint or product follows it.
    std::fs::create_dir_all(second.target_debug_dir()).unwrap();
    std::fs::rename(
        first.target_debug_dir().join("incremental"),
        second.target_debug_dir().join("incremental"),
    )
    .unwrap();
    check(&second)
        .env("PROBE", "1")
        .with_stderr_contains("checking incremental state")
        .run();
}

#[cargo_test]
fn nested_invocation_and_explicit_source_root() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file("app/Cargo.toml", "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nlib={path='../lib'}")
        .file("lib/Cargo.toml", "[package]\nname='lib'\nversion='1.0.0'\nedition='2024'")
        .file("lib/src/lib.rs", "pub const ROOT: &str = env!(\"CARGO_MANIFEST_DIR\");")
        .file("app/src/main.rs", r#"
            fn main() {
                assert_eq!(lib::ROOT, "/workspace/lib");
                assert_eq!(env!("CARGO_MANIFEST_DIR"), "/workspace/app");
                assert_eq!(std::env::current_dir().unwrap().to_str(), Some("/workspace/app/src"));
            }
        "#)
        .build();
    virtual_cargo(&p, "check")
        .cwd(p.root().join("app"))
        .with_status(101)
        .with_stderr_contains("[..]escapes /workspace, use -Zroot-dir to mount a common ancestor")
        .run();
    virtual_cargo(&p, "run -Zroot-dir=../..")
        .cwd(p.root().join("app/src"))
        .run();
}

#[cargo_test]
fn namespace_failure_does_not_fall_back_to_host_paths() {
    if !roots_available() || option_env!("CFG_BWRAP").is_some() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='f'\nversion='1.0.0'\nedition='2024'",
        )
        .file("src/main.rs", "fn main() {}")
        .executable(
            "bin/bwrap",
            "#!/bin/sh\necho failed-to-mount >&2\nexit 42\n",
        )
        .build();
    #[allow(clippy::disallowed_methods)]
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        [p.root().join("bin")]
            .into_iter()
            .chain(std::env::split_paths(&path)),
    )
    .unwrap();
    virtual_cargo(&p, "build")
        .env("PATH", path)
        .with_status(42)
        .with_stderr_contains("failed-to-mount")
        .run();
    assert!(!p.bin("f").exists());
}

#[cargo_test]
fn maps_debug_sources_and_generated_diagnostics() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='maps'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "build.rs",
            r#"
            fn main() {
                let name = format!("{}/generated.rs", std::env::var("OUT_DIR").unwrap());
                std::fs::write(name, "fn main() { let unused = \"/workspace/literal\"; }").unwrap();
            }
        "#,
        )
        .file(
            "src/main.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));"#,
        )
        .build();
    for _ in 0..2 {
        let out = virtual_cargo(&p, "build --message-format=json")
            .env("CARGO_PROFILE_DEV_DEBUG", "2")
            .exec_with_output()
            .unwrap();
        let warning = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|msg| msg["reason"] == "compiler-message")
            .unwrap();
        let span = &warning["message"]["spans"][0];
        assert!(
            Path::new(span["file_name"].as_str().unwrap()).is_file(),
            "{warning}"
        );
        assert!(
            span["text"][0]["text"]
                .as_str()
                .unwrap()
                .contains("/workspace/literal")
        );
    }
    let sidecar: serde_json::Value =
        serde_json::from_str(&p.read_file("target/debug/maps.trim-paths.json")).unwrap();
    assert_eq!(sidecar["workspace_root"], p.root().display().to_string());
    assert!(
        sidecar["remaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["from"] == "/workspace" && m["to"] == sidecar["workspace_root"])
    );
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn shared_generated_outputs_have_one_physical_pin_per_worktree() {
    if !supported() {
        return;
    }
    let run = |p: &Project, value: &str| {
        let mut cmd = virtual_cargo(p, "run -v -Zbuild-cache");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug")
            .with_stdout_data(format!("/workspace/nested {value} /generated/[..]\n"));
        cmd
    };
    let a = package("a");
    let b = package("b");
    run(&a, "first").run();
    run(&b, "first")
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .run();
    let storage = cargo_test_support::paths::cargo_home().join("storage");
    let root = std::fs::read_dir(storage)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let users = std::fs::read_dir(root.join("out-users"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let pins: Vec<_> = std::fs::read_dir(users)
        .unwrap()
        .map(|file| {
            std::path::PathBuf::from(std::fs::read_to_string(file.unwrap().path()).unwrap())
        })
        .collect();
    for tree in [a, b] {
        let record = pins
            .iter()
            .find(|path| path.starts_with(tree.root()))
            .unwrap();
        assert!(
            std::fs::read_to_string(record)
                .unwrap()
                .starts_with("/generated/")
        );
    }
    let changed = package("changed");
    changed.change_file("nested/data", "other");
    run(&changed, "other").run();
}
