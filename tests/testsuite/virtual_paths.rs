//! Linux mount namespaces, including paths which escape a build in either
//! direction. These tests need unprivileged user namespaces.

use std::path::Path;
use std::process::Command;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, project};

fn roots_available() -> bool {
    !Path::new("/cargo").try_exists().unwrap_or(true)
}

pub(super) fn supported() -> bool {
    // A container may have bwrap installed but deny unshare.
    let available = roots_available()
        && Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"))
            .args([
                "--unshare-user",
                "--unshare-pid",
                "--dev-bind",
                "/",
                "/",
                "--proc",
                "/proc",
                "--",
                "true",
            ])
            .status()
            .is_ok_and(|s| s.success());
    #[allow(clippy::disallowed_methods)]
    if std::env::var_os("CARGO_TEST_REQUIRE_VIRTUAL_PATHS").is_some() {
        assert!(
            available,
            "virtual path tests require a free /cargo and user namespaces"
        );
    }
    available
}

pub(super) fn virtual_cargo(p: &Project, args: &str) -> Execs {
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
                assert_eq!(std::env::current_dir().unwrap().to_str(), Some("/cargo/source/nested"));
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
            .with_stdout_data(format!(
                "/cargo/source/nested {value} /cargo/build/debug/[..]/out\n"
            ))
            .run();
    };
    run("first");
    virtual_cargo(&p, "test")
        .with_stdout_contains("test available_at_runtime ... ok")
        .run();
    let deps = p.read_file("target/debug/example.d");
    assert!(!deps.contains("/cargo/source/"), "{deps}");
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
fn cache_report_describes_the_adopted_layout() {
    if !supported() {
        return;
    }
    let p = package("checkout");
    let result = p
        .cargo("build -Zvirtual-paths -Zbuild-cache -Zbuild-cache-report")
        .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache", "build-cache-report"])
        .env_remove("CARGO_LOG")
        .run();
    let stderr = String::from_utf8(result.stderr).unwrap();
    let mut records = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("build-cache-layout-v1 "));
    let layout: serde_json::Value = serde_json::from_str(records.next().unwrap()).unwrap();
    assert_eq!(layout["virtual_paths"], true);
    assert!(records.next().is_none());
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
                    assert!(
                        !msg["package_id"]
                            .as_str()
                            .unwrap()
                            .contains("/cargo/source/")
                    );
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

fn archive_chain(root: &str) -> Project {
    project()
        .at(root)
        .file("Cargo.toml",
            "[package]\nname='leaf'\nversion='0.1.0'\nedition='2024'\n[workspace]\n[dependencies]\nmiddle={path='middle'}\n[profile.dev]\nincremental=false")
        .file("src/lib.rs", "pub fn value() -> u8 { middle::value() }")
        .file("middle/Cargo.toml",
            "[package]\nname='middle'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nbase={path='../base'}")
        .file("middle/src/lib.rs", "pub fn value() -> u8 { base::DATA[0] }")
        .file("base/Cargo.toml", "[package]\nname='base'\nversion='0.1.0'\nedition='2024'")
        .file("base/src/lib.rs", "pub static DATA: [u8; 9 << 20] = [19; 9 << 20];")
        .build()
}

fn metadata_build(p: &Project, args: &str) -> Execs {
    let mut cmd = virtual_cargo(p, args);
    cmd.arg("-Zbuild-cache")
        .args(&["--config", "build-cache.metadata-only-dependencies=true"])
        .env("CARGO_LOG", "cargo::shared_storage=debug");
    cmd
}

fn base_archive(p: &Project) -> Option<std::path::PathBuf> {
    p.glob("target/debug/build/base/*/out/*.rlib")
        .next()
        .map(Result::unwrap)
}

#[cargo_test]
fn metadata_dependencies_skip_transfer_and_require_complete_json_outputs() {
    if !supported() {
        return;
    }
    let provider = cargo_test_support::paths::root().join("library-provider");
    let build = |p: &Project, args| {
        let mut cmd = metadata_build(p, args);
        cmd.env("CARGO_STORAGE_DIR", &provider)
            .env("CARGO_STORAGE_BUILD_CACHE_WAIT", "20")
            .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "5000");
        cmd
    };
    let first = archive_chain("initial");
    build(&first, "build -v").run();
    let archive = std::fs::read(base_archive(&first).unwrap()).unwrap();
    let library = std::fs::read(
        first
            .glob("target/debug/build/leaf/*/out/*.rlib")
            .next()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let hash = blake3::hash(&archive).to_hex();
    let home = cargo_test_support::paths::root().join("receiver");
    let object = home
        .join("storage/v2/objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    let second = archive_chain("consumer");
    build(&second, "build -v")
        .env("CARGO_HOME", &home)
        .with_stderr_contains("[..]compiler_hits=3 compiler_misses=0[..]")
        .with_stderr_contains("[..]skipped intermediate library archive[..]")
        .run();
    assert!(!object.exists());
    assert!(base_archive(&second).is_none());
    assert_eq!(
        std::fs::read(
            second
                .glob("target/debug/build/leaf/*/out/*.rlib")
                .next()
                .unwrap()
                .unwrap()
        )
        .unwrap(),
        library
    );
    let metadata = second
        .glob("target/debug/build/base/*/out/*.rmeta")
        .next()
        .unwrap()
        .unwrap();
    assert!(metadata.is_file());
    let dep_info = metadata
        .parent()
        .unwrap()
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "d"))
        .unwrap();
    assert!(
        !std::fs::read_to_string(dep_info)
            .unwrap()
            .contains(".rlib:")
    );
    // Evict all local objects. A partial restoration has no durable
    // candidate and the next invocation must recover from the provider.
    second
        .cargo("clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=0")
        .env("CARGO_HOME", &home)
        .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
        .run();
    // The same target must reacquire all the omitted files and must
    // never describe an incomplete dependency as fresh.
    for fresh in [false, true] {
        let output = build(&second, "build --message-format=json")
            .env("CARGO_HOME", &home)
            .exec_with_output()
            .unwrap();
        let mut deps = 0;
        for line in std::str::from_utf8(&output.stdout).unwrap().lines() {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            if value["reason"] == "compiler-artifact" && value["target"]["name"] != "leaf" {
                assert_eq!(value["fresh"], fresh);
                let paths = value["filenames"].as_array().unwrap();
                assert!(
                    paths
                        .iter()
                        .any(|path| path.as_str().unwrap().ends_with(".rlib"))
                );
                assert!(
                    paths
                        .iter()
                        .all(|path| Path::new(path.as_str().unwrap()).is_file())
                );
                deps += 1;
            }
        }
        assert_eq!(deps, 2);
        assert_eq!(std::fs::read(&object).unwrap(), archive);
        assert_eq!(
            std::fs::read(base_archive(&second).unwrap()).unwrap(),
            archive
        );
    }
}

#[cargo_test]
fn metadata_dependencies_allow_local_misses_and_restore_before_linking() {
    if !supported() {
        return;
    }
    let build = |p: &Project| {
        let mut cmd = metadata_build(p, "build -v");
        cmd.args(&["--config", "build-cache.local-archives=true"]);
        cmd
    };
    let first = archive_chain("initial");
    build(&first)
        .with_stderr_contains("[..]captured local library archive[..]")
        .run();
    let archive = std::fs::read(base_archive(&first).unwrap()).unwrap();
    // Seed an equivalent whole library from a separate home. A partial
    // download must leave the complete local recipe available for linking.
    let provider = cargo_test_support::paths::root().join("provider");
    build(&archive_chain("whole-writer"))
        .env("CARGO_STORAGE_DIR", &provider)
        .env(
            "CARGO_HOME",
            cargo_test_support::paths::root().join("writer"),
        )
        .env("CARGO_STORAGE_BUILD_CACHE_WAIT", "15")
        .run();
    let partial = archive_chain("metadata-reader");
    build(&partial)
        .env("CARGO_STORAGE_DIR", &provider)
        .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "5000")
        .with_stderr_contains("[..]prefetched: 1,[..]")
        .with_stderr_contains("[..]compiler_hits=3 compiler_misses=0[..]")
        .with_stderr_contains("[..]skipped intermediate library archive[..]")
        .run();
    assert!(base_archive(&partial).is_none());
    let hash = blake3::hash(&archive).to_hex();
    let objects = cargo_test_support::paths::home().join(".cargo/storage/v2/objects");
    assert!(!objects.join(&hash[..2]).join(&hash[2..]).exists());
    let second = archive_chain("edited");
    second.change_file("src/lib.rs", "pub fn value() -> u8 { middle::value() + 1 }");
    build(&second)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name leaf [..]")
        .with_stderr_contains("[..]compiler_hits=2 compiler_misses=1[..]")
        .run();
    assert!(base_archive(&second).is_none());
    second.change_file("src/main.rs", r#"fn main(){println!("{}",leaf::value())}"#);
    metadata_build(&second, "run -v")
        .with_stdout_data("20\n")
        .with_stderr_does_not_contain("[..]skipped intermediate library archive[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name base [..]")
        .run();
    assert_eq!(
        std::fs::read(base_archive(&second).unwrap()).unwrap(),
        archive
    );
}

#[cargo_test]
fn metadata_dependencies_do_not_apply_to_object_or_custom_consumers() {
    if !supported() {
        return;
    }
    let first = archive_chain("first");
    metadata_build(&first, "build").run();
    for (name, cmd) in [
        ("all-roots", "build --workspace"),
        ("compiler", "rustc --lib"),
        ("json", "build --message-format=json"),
        ("verify", "build"),
        ("script", "build"),
        ("linker", "build"),
        ("flags", "build"),
    ] {
        let p = archive_chain(name);
        if name == "script" {
            p.change_file("build.rs", "fn main() {}");
        }
        let mut command = metadata_build(&p, cmd);
        if name == "compiler" {
            command.args(&["--", "-Copt-level=1"]);
        }
        if name == "linker" {
            command.args(&["--config", "target.'cfg(unix)'.linker='cc'"]);
        }
        if name == "flags" {
            command.env("RUSTFLAGS", "--cfg other");
        }
        if name == "verify" {
            command.args(&["--config", "build-cache.verify='macros'"]);
        }
        command
            .with_stderr_does_not_contain("[..]skipped intermediate library archive[..]")
            .run();
        assert!(base_archive(&p).is_some(), "{name}");
    }
}

#[cargo_test]
fn local_archives_preserve_library_bytes_through_collection_and_repair() {
    if !supported() {
        return;
    }
    check_local_archive(true);
}

#[cargo_test]
fn local_archives_preserve_physical_workspace_libraries() {
    check_local_archive(false);
}

#[cargo_test]
fn local_archives_leave_physical_registry_dependencies_whole() {
    Package::new("large_registry", "1.0.0")
        .file(
            "src/lib.rs",
            "pub static DATA: [u8; 9 << 20] = [19; 9 << 20];",
        )
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='small'\nversion='0.1.0'\nedition='2024'\n\
            [dependencies]\nlarge_registry='1'\n\
            [profile.dev]\ndebug=0\nincremental=false\ntrim-paths='all'",
        )
        .file("src/lib.rs", "pub use large_registry::DATA;")
        .build();
    p.cargo("build -Zbuild-cache --config build-cache.local-archives=true")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::shared_storage=debug")
        .with_stderr_does_not_contain("[..]captured local library archive[..]")
        .run();
    let library = p
        .glob("target/debug/build/large_registry/*/out/*.rlib")
        .next()
        .unwrap()
        .unwrap();
    let bytes = std::fs::read(library).unwrap();
    assert!(bytes.len() > 8 << 20);
    let hash = blake3::hash(&bytes).to_hex();
    let objects = cargo_test_support::paths::home().join(".cargo/storage/v2/objects");
    assert!(objects.join(&hash[..2]).join(&hash[2..]).is_file());
}

fn check_local_archive(virtual_paths: bool) {
    let lib = |root| {
        project()
            .at(root)
            .file(
                "Cargo.toml",
                "[package]\nname='large'\nversion='0.1.0'\nedition='2024'\n[profile.dev]\nincremental=false",
            )
            .file("src/lib.rs", "pub static DATA: [u8; 9 << 20] = [19; 9 << 20];")
            .build()
    };
    let command = |p: &Project| {
        let args = "build -v -Zbuild-cache";
        let mut cmd = if virtual_paths {
            virtual_cargo(p, args)
        } else {
            let mut cmd = p.cargo(args);
            cmd.masquerade_as_nightly_cargo(&["build-cache"])
                .args(&["--config", "profile.dev.trim-paths='all'"])
                .args(&["--config", "profile.dev.debug=0"]);
            cmd
        };
        cmd.env("CARGO_LOG", "cargo::shared_storage=debug");
        cmd
    };
    let build = |p: &Project| {
        let mut cmd = command(p);
        cmd.args(&["--config", "build-cache.local-archives=true"]);
        cmd
    };
    let first = lib("archive-first");
    build(&first)
        .with_stderr_contains("[..]captured local library archive[..]")
        .run();
    let bytes = |p: &Project| {
        let library = p
            .glob("target/debug/build/large/*/out/*.rlib")
            .next()
            .unwrap()
            .unwrap();
        std::fs::read(library).unwrap()
    };
    let expected = bytes(&first);
    let objects = cargo_test_support::paths::home().join(".cargo/storage/v2/objects");
    let hash = blake3::hash(&expected).to_hex();
    assert!(!objects.join(&hash[..2]).join(&hash[2..]).exists());
    let collect = |limit| {
        first
            .cargo("clean gc -Zgc -Zshared-object-storage")
            .arg(format!("--max-shared-storage-size={limit}"))
            .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
            .run();
    };
    collect("1GB");
    let second = lib("archive-second");
    // Turning off new captures must not disable an existing local recipe.
    command(&second)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    assert_eq!(blake3::hash(&bytes(&second)), blake3::hash(&expected));
    let chunk = walkdir::WalkDir::new(&objects)
        .into_iter()
        .map(Result::unwrap)
        .find(|f| f.file_type().is_file() && f.metadata().unwrap().len() == 8 << 20)
        .unwrap();
    std::fs::write(chunk.path(), b"damaged").unwrap();
    let third = lib("archive-third");
    build(&third)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name large [..]")
        .run();
    assert_eq!(blake3::hash(&bytes(&third)), blake3::hash(&expected));
    build(&lib("archive-fourth"))
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    let service = cargo_test_support::paths::root().join("unreachable.sock");
    let local = lib("archive-offline-reader");
    build(&local)
        .arg("--offline")
        .env("CARGO_STORAGE_ENDPOINT", &service)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    assert_eq!(bytes(&local), expected);
    if !virtual_paths {
        // A configured provider needs whole objects even when the same
        // outputs are already available as a local recipe.
        let provider = cargo_test_support::paths::root().join("provider");
        let fifth = lib("archive-fifth");
        build(&fifth)
            .env("CARGO_STORAGE_DIR", &provider)
            .env("CARGO_STORAGE_BUILD_CACHE_WAIT", "15")
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name large [..]")
            .with_stderr_does_not_contain("[..]captured local library archive[..]")
            .run();
        assert_eq!(bytes(&fifth), expected);
        assert!(objects.join(&hash[..2]).join(&hash[2..]).is_file());

        // Recreate a local-only recipe. An already populated provider
        // can supply the equivalent whole library without invoking rustc.
        collect("0");
        build(&lib("archive-local"))
            .with_stderr_contains("[..]captured local library archive[..]")
            .run();
        assert!(!objects.join(&hash[..2]).join(&hash[2..]).exists());
        let sixth = lib("archive-sixth");
        build(&sixth)
            .env("CARGO_STORAGE_DIR", &provider)
            .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "5000")
            .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name large [..]")
            .run();
        assert_eq!(bytes(&sixth), expected);
        assert!(objects.join(&hash[..2]).join(&hash[2..]).is_file());
    }
    collect("0");
    assert!(!chunk.path().exists());
    let offline = lib("archive-offline");
    build(&offline)
        .arg("--offline")
        .env("CARGO_STORAGE_ENDPOINT", &service)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name large [..]")
        .with_stderr_does_not_contain("[..]captured local library archive[..]")
        .run();
    assert_eq!(bytes(&offline), expected);
    assert!(objects.join(&hash[..2]).join(&hash[2..]).is_file());
}

#[cargo_test]
#[cfg(unix)]
fn workspace_file_alias_to_untagged_output_is_not_shared() {
    if !supported() {
        return;
    }
    for root in ["first", "second"] {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                "[workspace]\nmembers=['member']\nresolver='3'",
            )
            .file(
                "member/Cargo.toml",
                "[package]\nname='member'\nversion='0.1.0'\nedition='2024'",
            )
            .file("member/src/lib.rs", "pub fn member() {}")
            .file("target/untagged", "data")
            .build();
        std::os::unix::fs::symlink("../target/untagged", p.root().join("member/alias")).unwrap();
        virtual_cargo(&p, "check -v -Zbuild-cache")
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name member [..]")
            .run();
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
                    .args(["-c", r#"test "$PWD" = /cargo/source && test "$(pwd -P)" = /cargo/source &&
                        test -d /cargo/toolchain/lib/rustlib && test "$TMPDIR" = /cargo/tmp &&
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
                assert!(dep::ROOT.starts_with("/cargo/registry/src/"), "{}", dep::ROOT);
                assert_eq!(include_str!(concat!(env!("OUT_DIR"), "/result")), "/cargo/source");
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
                assert_eq!(result.stdout, b"/cargo/source/generate.c\n");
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

/// A configure log can contain the path of a temporary file and a tool
/// can look in every ancestor for its configuration (as rustfmt does).
#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn native_configuration_and_ancestor_search() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='configure'\nversion='0.1.0'\nedition='2024'",
        )
        .file(
            "build.rs",
            r#"
            fn main() {
                let config = std::env::current_dir().unwrap().ancestors()
                    .find_map(|dir| std::fs::read_to_string(dir.join(".configure-test")).ok())
                    .unwrap_or_else(|| "default".into());
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                let tmp = std::env::temp_dir().join("check.c");
                std::fs::write(out.join("log"), tmp.as_os_str().as_encoded_bytes()).unwrap();
                std::fs::write(out.join("result"), config).unwrap();
            }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() {
                assert!(include_str!(concat!(env!("OUT_DIR"), "/log")).starts_with("/cargo/tmp/"));
                println!("{}", include_str!(concat!(env!("OUT_DIR"), "/result")));
            }"#,
        )
        .build();
    let run = |target: &str| {
        let mut cmd = virtual_cargo(&p, "run -v -Zbuild-cache");
        cmd.arg("--target-dir")
            .arg(target)
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    // Discover that the path matters, then run in the permanent folder.
    run("target/a").with_stdout_data("default\n").run();
    run("target/b").with_stdout_data("default\n").run();
    run("target/c")
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .with_stdout_data("default\n")
        .run();
    p.change_file(".configure-test", "changed");
    run("target/d")
        .with_stderr_contains("[..]script_hits=0 script_misses=1[..]")
        .with_stdout_data("changed\n")
        .run();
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
        .with_stderr_contains("[RUNNING] [..]--remap-path-prefix=/cargo/source=. [..]--remap-path-prefix=/cargo/build=/cargo/build-dir [..]")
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
                assert_eq!(lib::ROOT, "/cargo/source/lib");
                assert_eq!(env!("CARGO_MANIFEST_DIR"), "/cargo/source/app");
                assert_eq!(std::env::current_dir().unwrap().to_str(), Some("/cargo/source/app/src"));
            }
        "#)
        .build();
    virtual_cargo(&p, "check")
        .cwd(p.root().join("app"))
        .with_stderr_contains("[CHECKING] lib v1.0.0 (/cargo/dependencies/lib)")
        .run();
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .cwd(p.root().join("app"))
        .with_status(101)
        .with_stderr_contains("[..]leaves the virtual sources[..]")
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
                std::fs::write(name, "fn main() { let unused = \"/cargo/source/literal\"; }").unwrap();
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
                .contains("/cargo/source/literal")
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
            .any(|m| m["from"] == "/cargo/source" && m["to"] == sidecar["workspace_root"])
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
            .with_stdout_data(format!(
                "/cargo/source/nested {value} /cargo/generated/[..]\n"
            ));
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
                .starts_with("/cargo/generated/")
        );
    }
    let changed = package("changed");
    changed.change_file("nested/data", "other");
    run(&changed, "other").run();
}

#[cargo_test]
fn selectable_root_private_snapshots_and_run_existing() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "app/Cargo.toml",
            "[package]\nname='layout'\nversion='0.1.0'\nedition='2024'",
        )
        .file(
            "app/.cargo/config.toml",
            r#"
            [virtual-paths]
            root="/testing-cargo"
            snapshot=true
            ephemeral=true
            [virtual-paths.inputs]
            schema="../schema"
        "#,
        )
        .file("schema/value", "one")
        .file(
            "app/src/main.rs",
            r#"
            fn main() {
                let dir = env!("CARGO_MANIFEST_DIR");
                let sibling = format!("{dir}/../schema/value");
                assert!(std::fs::write("src/main.rs", "discard").is_err());
                assert!(std::fs::write(&sibling, "discard").is_err());
                let schema = include_str!("../../schema/value");
                assert_eq!(schema, std::fs::read_to_string(sibling).unwrap());
                println!("{dir} {schema}");
            }
        "#,
        )
        .build();
    let invoke = |args| {
        let mut cmd = virtual_cargo(&p, args);
        cmd.cwd(p.root().join("app"));
        cmd
    };
    invoke("run")
        .with_stdout_data("/testing-cargo/source one\n")
        .run();
    invoke("vfs")
        .args(&["--", "/testing-cargo/build/debug/layout"])
        .with_stdout_data("/testing-cargo/source one\n")
        .run();
    let plan = invoke("vfs").exec_with_output().unwrap();
    let info: serde_json::Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(info["root"], "/testing-cargo");
    let mounts = info["entries"].as_array().unwrap();
    assert_eq!(
        mounts.iter().filter(|m| m["snapshot"].is_string()).count(),
        2
    );
    assert!(
        mounts
            .iter()
            .all(|m| !m["backing"].is_string()
                || !Path::new(m["backing"].as_str().unwrap()).exists())
    );
    let saved = p.root().join("layout.json");
    std::fs::write(&saved, plan.stdout).unwrap();
    let launch = || {
        let mut cmd = invoke("vfs");
        cmd.arg("--require-layout")
            .arg(&saved)
            .args(&["--", "/testing-cargo/build/debug/layout"]);
        cmd
    };
    launch()
        .with_stdout_data("/testing-cargo/source one\n")
        .run();
    p.change_file("schema/value", "two");
    launch()
        .with_status(101)
        .with_stderr_contains("[..]immutable inputs have changed[..]")
        .run();
    invoke("run")
        .with_stdout_data("/testing-cargo/source two\n")
        .run();
    p.change_file("app/src/main.rs", "fn main(){println!(\"changed\");}");
    invoke("run").with_stdout_data("changed\n").run();
}

#[cargo_test]
fn capture_restore_and_use_explicit_digest_across_cargo_homes() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='from_store'\nversion='1.0.0'\nedition='2024'",
        )
        .file("schema/table", "supplied")
        .file(
            "src/main.rs",
            r#"fn main(){println!("{}",include_str!("/cargo/dependencies/shared/table"));}"#,
        )
        .build();
    let provider = p.root().join("provider");
    let invoke = |args| {
        let mut cmd = virtual_cargo(&p, args);
        cmd.env("CARGO_STORAGE_DIR", &provider);
        cmd
    };
    let output = invoke("vfs --capture schema --publish")
        .exec_with_output()
        .unwrap();
    let digest = std::str::from_utf8(&output.stdout).unwrap().trim();
    assert_eq!(digest.len(), 64);
    p.change_file("schema/table", "new");
    let other = p.root().join("other-home");
    invoke("vfs")
        .arg("--materialize")
        .arg(digest)
        .args(&["--output", "restored"])
        .env("CARGO_HOME", &other)
        .run();
    assert_eq!(p.read_file("restored/table"), "supplied");
    let config = format!("virtual-paths.snapshots.shared='{digest}'");
    invoke("run")
        .arg("--config")
        .arg(&config)
        .env("CARGO_HOME", other)
        .with_stdout_data("supplied\n")
        .run();
    invoke("vfs")
        .arg("--materialize")
        .arg(digest)
        .args(&["--output", "restored"])
        .with_status(101)
        .with_stderr_contains("[..]destination already exists")
        .run();
}

#[cargo_test]
fn nested_cargo_can_build_in_a_separate_target() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='nested'\nversion='0.1.0'\nedition='2024'",
        )
        .file("src/main.rs", "fn main(){}")
        .build();
    let out = virtual_cargo(&p, "vfs")
        .args(&["--"])
        .arg(crate::utils::cargo_exe())
        .args(&[
            "build",
            "-Zvirtual-paths",
            "--target-dir",
            "other",
            "--message-format=json",
        ])
        .exec_with_output()
        .unwrap();
    let artifact = std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|msg| msg["reason"] == "compiler-artifact")
        .unwrap();
    assert_eq!(
        artifact["executable"],
        p.root().join("other/debug/nested").display().to_string()
    );
    assert!(p.root().join("other/debug/nested").is_file());
}

#[cargo_test]
fn linked_worktree_pointers_resolve_without_changing_checkout() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file("db/git/worktrees/task/commondir", "../..\n")
        .file("db/git/config", "test")
        .file("db/jj/repo/data", "test")
        .file("db/jj/repo/store/git_target", "../../../git")
        .file(
            "checkouts/one/.git",
            "gitdir: ../../db/git/worktrees/task\n",
        )
        .file("checkouts/one/.jj/repo", "../../../db/jj/repo")
        .file(
            "checkouts/one/Cargo.toml",
            "[package]\nname='vcs'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "checkouts/one/src/main.rs",
            r#"
            use std::{path::Path,fs::read_to_string as read};
            fn main(){
                let git=read(".git").unwrap();
                let admin=Path::new(git.trim().strip_prefix("gitdir: ").unwrap());
                let common=read(admin.join("commondir")).unwrap();
                assert_eq!(read(admin.join(common.trim()).join("config")).unwrap(),"test");
                let jj=read(".jj/repo").unwrap();
                let repo = Path::new(".jj").join(jj.trim());
                assert_eq!(read(repo.join("data")).unwrap(),"test");
                let store = repo.join("store");
                let target = read(store.join("git_target")).unwrap();
                assert_eq!(read(store.join(target.trim()).join("config")).unwrap(),"test");
            }
        "#,
        )
        .build();
    virtual_cargo(&p, "run")
        .cwd(p.root().join("checkouts/one"))
        .run();
    assert_eq!(
        p.read_file("checkouts/one/.git"),
        "gitdir: ../../db/git/worktrees/task\n"
    );
    assert_eq!(p.read_file("checkouts/one/.jj/repo"), "../../../db/jj/repo");
}

#[cargo_test]
fn root_collision_and_explicit_command_selection() {
    if !supported() {
        return;
    }
    let p = package("collision");
    virtual_cargo(&p, "build")
        .arg("--config")
        .arg("virtual-paths.root='/tmp'")
        .with_status(101)
        .with_stderr_contains("[..]virtual root /tmp already exists[..]")
        .run();
    virtual_cargo(&p, "run")
        .arg("--config")
        .arg("virtual-paths.commands=['check']")
        .with_stdout_data("[ROOT]/collision/nested first [ROOT]/collision/target/debug/[..]/out\n")
        .run();
    virtual_cargo(&p, "build")
        .arg("--config")
        .arg("virtual-paths.root='/a/b'")
        .with_status(101)
        .with_stderr_contains("[..]virtual-paths.root must be a single absolute directory[..]")
        .run();
}

#[cargo_test]
fn restricted_build_keeps_outputs_writable() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='limited'\nversion='0.1.0'\nedition='2024'",
        )
        .file(
            "build.rs",
            r#"fn main(){
            assert!(std::fs::write("modified","no").is_err());
            std::fs::write(std::env::temp_dir().join("private"),"data").unwrap();
        }"#,
        )
        .file("src/main.rs", "fn main(){}")
        .build();
    p.cargo("generate-lockfile").run();
    virtual_cargo(&p, "build --frozen --config virtual-paths.restricted=true").run();
    assert!(p.bin("limited").exists());
    assert!(!p.root().join("modified").exists());
}

#[cargo_test]
fn shared_outputs_do_not_confuse_concurrent_sources() {
    if !supported() {
        return;
    }
    let make = |name: &str, value: u32| {
        project().at(name)
        .file("Cargo.toml", &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ncommon={{path='common'}}"))
        .file("common/Cargo.toml","[package]\nname='common'\nversion='0.1.0'\nedition='2024'")
        .file("common/src/lib.rs",&format!("pub const VALUE: u32 = {value};"))
        .file("src/main.rs","fn main(){println!(\"{}\", common::VALUE);}")
        .build()
    };
    let a = make("first", 1);
    let b = make("second", 2);
    let shared = a.root().parent().unwrap().join("shared");
    let run = |p: &Project| {
        virtual_cargo(
            p,
            "build -Zbuild-cache --config virtual-paths.snapshot=true",
        )
        .arg("--target-dir")
        .arg(&shared)
        .build_command()
        .spawn()
        .unwrap()
    };
    let mut one = run(&a);
    let mut two = run(&b);
    assert!(one.wait().unwrap().success());
    assert!(two.wait().unwrap().success());
    for (name, value) in [("first", b"1\n"), ("second", b"2\n")] {
        let out = Command::new(shared.join("debug").join(name))
            .output()
            .unwrap();
        assert_eq!(out.stdout, value);
    }
}

#[cargo_test]
fn cancellation_releases_private_view_and_returns_status() {
    if !supported() {
        return;
    }
    let p = package("cancel");
    let temporary = p.root().parent().unwrap().join("staging");
    std::fs::create_dir(&temporary).unwrap();
    let mut child = virtual_cargo(&p, "vfs")
        .env("TMPDIR", &temporary)
        .args(&["--", "sh", "-c", "echo ready; exec sleep 60"])
        .build_command()
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 6];
    std::io::Read::read_exact(&mut child.stdout.take().unwrap(), &mut ready).unwrap();
    assert_eq!(&ready, b"ready\n");
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert_eq!(temporary.read_dir().unwrap().count(), 0);
    virtual_cargo(&p, "vfs")
        .args(&["--", "sh", "-c", "echo expected >&2; exit 29"])
        .with_status(29)
        .with_stderr_data("expected\n")
        .run();
}

#[cargo_test]
fn sysroot_and_layout_changes_have_distinct_cache_identities() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='layout'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "src/lib.rs",
            r#"pub const PLACE: &str = env!("CARGO_MANIFEST_DIR");"#,
        )
        .build();
    let check = || virtual_cargo(&p, "check -v -Zbuild-cache");
    check()
        .with_stderr_contains("[RUNNING] [..]--sysroot=/cargo/toolchain[..]")
        .run();
    check()
        .arg("--config")
        .arg("virtual-paths.root='/alternate'")
        .with_stderr_contains("[RUNNING] [..]--sysroot=/alternate/toolchain[..]")
        .run();
    let root = cargo_test_support::paths::sysroot();
    check()
        .env("RUSTFLAGS", format!("--sysroot={root}"))
        .with_stderr_contains("[RUNNING] [..]--sysroot=[..]")
        .with_stderr_does_not_contain("[..]--sysroot=/cargo/toolchain[..]")
        .run();
    for (kind, pattern) in [
        ("gdb", "set substitute-path"),
        ("lldb", "settings append target.source-map"),
        ("llvm-cov", "-path-equivalence="),
    ] {
        let output = virtual_cargo(&p, "vfs")
            .args(&["--map", kind])
            .exec_with_output()
            .unwrap();
        let mapping = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .find(|line| line.contains("/cargo/source"))
            .unwrap();
        assert!(
            mapping.starts_with(pattern) && mapping.contains(p.root().to_str().unwrap()),
            "{mapping}"
        );
    }
}

#[cargo_test]
fn wrapper_options_and_user_options_both_take_effect() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() {
            assert!(std::fs::write("src/main.rs","oops").is_err());
            println!("{}",env!("CARGO_MANIFEST_DIR"));
        }"#,
        )
        .build();
    p.cargo("-Zvirtual-paths")
        .arg("--config")
        .arg("virtual-paths.root='/wrapper'")
        .args(&[
            "run",
            "-Zbuild-cache",
            "--config",
            "virtual-paths.snapshot=true",
        ])
        .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"])
        .with_stdout_data("/wrapper/source\n")
        .run();
}

#[cargo_test]
fn pinned_path_dependency_does_not_need_its_checkout() {
    if !supported() {
        return;
    }
    let p=project().at("app")
        .file("Cargo.toml","[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nschema={path='../schema'}")
        .file("src/main.rs",r#"fn main(){
            assert_eq!(include_str!("../../schema/data"),schema::DATA);
            println!("{}",schema::DATA);
        }"#)
        .file("from_store/Cargo.toml","[package]\nname='schema'\nversion='1.0.0'\nedition='2024'")
        .file("from_store/src/lib.rs",r#"pub const DATA:&str=include_str!("../data");"#)
        .file("from_store/data","pinned").build();
    let home = p.root().join(".cargo");
    let snapshot = virtual_cargo(&p, "vfs --capture from_store")
        .env("CARGO_HOME", &home)
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&snapshot.stdout).unwrap().trim();
    let invoke = |args| {
        let mut cmd = virtual_cargo(&p, args);
        cmd.env("CARGO_HOME", &home)
            .arg("--config")
            .arg(format!("virtual-paths.snapshots.schema='{id}'"));
        cmd
    };
    p.change_file("from_store/data", "edited");
    invoke("run").with_stdout_data("pinned\n").run();
    let origin = url::Url::from_file_path(p.root().parent().unwrap().join("schema")).unwrap();
    for prefix in ["", "path+"] {
        invoke("check")
            .arg("-p")
            .arg(format!("{prefix}{origin}#1.0.0"))
            .run();
    }
    // Pass the exact ID seen by editor clients back to Cargo. Its source
    // is the projection under the nested home, not the declared sibling.
    let output = invoke("check --message-format=json")
        .exec_with_output()
        .unwrap();
    let message = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "schema")
        .unwrap();
    let emitted = message["package_id"].as_str().unwrap();
    let home_url = url::Url::from_directory_path(&home).unwrap();
    assert!(
        emitted.starts_with(&format!("path+{home_url}")),
        "{emitted}"
    );
    invoke("check").arg("-p").arg(emitted).run();
    assert!(!p.root().parent().unwrap().join("schema").exists());
}

#[cargo_test]
fn replay_graph_in_an_empty_checkout_with_a_cold_home() {
    if !supported() {
        return;
    }
    let p=project().no_manifest()
        .file("original/app/Cargo.toml","[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[workspace]\n[dependencies]\nschema={path='../schema'}")
        .file("original/app/src/main.rs",r#"fn main(){
            assert!(std::fs::write("src/main.rs","oops").is_err());
            println!("{} {}", env!("CARGO_MANIFEST_DIR"),schema::DATA);
        }"#)
        .file("original/schema/Cargo.toml","[package]\nname='schema'\nversion='1.0.0'\nedition='2024'")
        .file("original/schema/src/lib.rs",r#"pub const DATA:&str=include_str!("../data");"#)
        .file("original/schema/data","portable").build();
    let source = p.root().join("original/app");
    let store = p.root().join("storage");
    p.cargo("generate-lockfile").cwd(&source).run();
    let exported = virtual_cargo(&p, "vfs --export --publish")
        .env("CARGO_STORAGE_DIR", &store)
        .cwd(&source)
        .exec_with_output()
        .unwrap();
    let digest = std::str::from_utf8(&exported.stdout).unwrap().trim();
    std::fs::remove_dir_all(p.root().join("original")).unwrap();
    let replay = || {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.env("CARGO_HOME", p.root().join("cold"))
            .env("CARGO_STORAGE_DIR", &store)
            .arg("--replay")
            .arg(digest)
            .args(&["--", "run"]);
        cmd
    };
    replay().with_stdout_data("/cargo/source portable\n").run();
    std::fs::rename(&store, p.root().join("unavailable")).unwrap();
    replay().with_stdout_data("/cargo/source portable\n").run();
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn script_outputs_can_embed_the_logical_package_path() {
    if !supported() {
        return;
    }
    let script = |name| {
        project()
            .at(name)
            .file(
                "Cargo.toml",
                "[package]\nname='stable'\nversion='1.0.0'\nedition='2024'",
            )
            .file(
                "build.rs",
                r#"fn main(){
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            let tmp = std::env::var("TMPDIR").unwrap();
            assert!(tmp.starts_with("/cargo/tmp/cargo-script-"),"{tmp}");
            std::fs::write(out.join("place"),std::env::var("CARGO_MANIFEST_DIR").unwrap()).unwrap();
            println!("cargo::rerun-if-changed=build.rs");
        }"#,
            )
            .file(
                "src/main.rs",
                r#"fn main(){println!("{}", include_str!(concat!(env!("OUT_DIR"),"/place")));}"#,
            )
            .build()
    };
    let run = |p: &Project| {
        let mut cmd = virtual_cargo(
            p,
            "run -v -Zbuild-cache --config virtual-paths.snapshot=true",
        );
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug")
            .with_stdout_data("/cargo/source\n");
        cmd
    };
    run(&script("a")).run();
    run(&script("b"))
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .run();
}

#[cargo_test]
fn nested_macro_expansions_use_host_files() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "src/main.rs",
            r#"include!(concat!(env!("CARGO_MANIFEST_DIR"),"/macros.rs"));
            fn main(){outer!()}"#,
        )
        .file(
            "macros.rs",
            r#"macro_rules! inner { () => { missing() } }
            macro_rules! outer { () => { inner!() } }"#,
        )
        .build();
    let output = virtual_cargo(&p, "check --message-format=json")
        .build_command()
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(101));
    let error = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
        .find(|msg| msg["message"]["code"]["code"] == "E0425")
        .unwrap();
    let span = &error["message"]["spans"][0];
    let path = p.root().join("macros.rs").display().to_string();
    assert_eq!(span["file_name"], path);
    assert_eq!(span["expansion"]["span"]["file_name"], path);
    assert_eq!(
        span["expansion"]["span"]["expansion"]["def_site_span"]["file_name"],
        path
    );
}

#[cargo_test]
fn relative_environment_is_a_path_and_literal_environment_is_text() {
    if !supported() {
        return;
    }
    let p = project().build();
    let text = p.root().display().to_string();
    p.change_file(
        ".cargo/config.toml",
        &format!(
            r#"
        [env]
        PROJECT_ROOT = {{ value="", relative=true }}
        LITERAL = '{text}'
    "#
        ),
    );
    p.change_file(
        "src/main.rs",
        r#"fn main() {
        assert_eq!(env!("PROJECT_ROOT"), "/cargo/source");
        assert_eq!(std::env::var("PROJECT_ROOT").unwrap(),env!("CARGO_MANIFEST_DIR"));
        println!("{}", env!("LITERAL"));
    }"#,
    );
    virtual_cargo(&p, "run")
        .with_stdout_data("[ROOT]/foo\n")
        .run();
}

#[cargo_test]
fn projection_is_shared_across_roots_rechecked_and_collectable() {
    if !supported() {
        return;
    }
    use std::os::unix::fs::MetadataExt as _;
    let app = |name| {
        project()
            .at(name)
            .file(
                "Cargo.toml",
                "[workspace]\n[package]\nname='same'\nversion='1.0.0'\nedition='2024'\n",
            )
            .file("src/lib.rs", "pub const N: u32 = 7;")
            .file("notes/unused", "secret")
            .build()
    };
    let first = app("first");
    let second = app("second");
    let plan = |p: &Project| {
        let result = virtual_cargo(p, "vfs")
            .args(&[
                "--config",
                "virtual-paths.snapshot=true",
                "--config",
                "virtual-paths.exclude=['notes']",
            ])
            .exec_with_output()
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        let path = Path::new(json["entries"][0]["backing"].as_str().unwrap()).to_owned();
        assert!(!path.join("notes").exists());
        (path, json["preparation"]["reused"].as_u64().unwrap())
    };
    let (view, reused) = plan(&first);
    assert_eq!(reused, 0);
    let file = view.join("src/lib.rs");
    let original = file.metadata().unwrap().ino();
    assert_ne!(
        original,
        first.root().join("src/lib.rs").metadata().unwrap().ino()
    );
    assert_eq!(plan(&second), (view.clone(), 1));
    assert_eq!(file.metadata().unwrap().ino(), original);
    std::fs::write(&file, "pub const N: u32 = 9;").unwrap();
    assert_eq!(plan(&second), (view.clone(), 0));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "pub const N: u32 = 7;"
    );
    first
        .cargo("clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=0")
        .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
        .run();
    assert!(!view.exists());
    assert_eq!(plan(&first), (view, 0));
}

#[cargo_test]
fn declared_live_and_immutable_inputs_do_not_install_objects() {
    if !supported() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let p = project()
        .file("src/lib.rs", "")
        .file("schema/src", "old")
        .file("sdk/version", "7")
        .build();
    let sdk = p.root().join("sdk");
    let version = sdk.join("version");
    let plan = || {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.args(&[
            "--config",
            "virtual-paths.live.schema='schema'",
            "--config",
            "virtual-paths.immutable.sdk='sdk/version'",
        ])
        .arg("--config")
        .arg(format!("storage.immutable-roots=['{}']", sdk.display()));
        cmd
    };
    plan()
        .with_status(101)
        .with_stderr_contains("[..]canonical read-only entry[..]")
        .run();
    std::fs::set_permissions(&version, std::fs::Permissions::from_mode(0o444)).unwrap();
    let out = plan().exec_with_output().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let entries = json["entries"].as_array().unwrap();
    for policy in ["live", "immutable"] {
        let m = entries.iter().find(|m| m["policy"] == policy).unwrap();
        assert!(m.get("backing").is_none());
        assert_eq!(m.get("snapshot").is_some(), policy == "immutable");
    }
    plan()
        .args(&[
            "--",
            "cat",
            "/cargo/dependencies/schema/src",
            "/cargo/dependencies/sdk",
        ])
        .with_stdout_data("old7")
        .run();
    p.change_file("schema/src", "new");
    plan()
        .args(&["--", "cat", "/cargo/dependencies/schema/src"])
        .with_stdout_data("new")
        .run();
    plan()
        .args(&["--config", "virtual-paths.restricted=true"])
        .with_status(101)
        .with_stderr_contains("[..]cannot use live external inputs[..]")
        .run();
    plan()
        .args(&["--config", "virtual-paths.exclude=['../outside']"])
        .with_status(101)
        .with_stderr_contains("[..]without parent traversal[..]")
        .run();
}

#[cargo_test]
fn observed_data_includes_follow_selection_freshness_and_restore() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='asset'\nversion='1.0.0'\nedition='2024'\n[workspace]",
        )
        .file("src/lib.rs", "pub mod inner;")
        .file(
            "src/inner.rs",
            r#"pub const BYTES:&[u8;3]=include_bytes!("data/blob");
            pub const TEXT:&str=include_str!("text");"#,
        )
        .file("src/data/blob", "one")
        .file("src/text", "value")
        .file("src/other", "irrelevant")
        .build();
    p.cargo("generate-lockfile").run();
    let export = || {
        virtual_cargo(&p, "vfs --export --library-inputs")
            .exec_with_output()
            .unwrap()
            .stdout
    };
    let check = || {
        let mut cmd = virtual_cargo(&p, "check --lib -v --frozen -Zbuild-cache");
        cmd.args(&["--config", "virtual-paths.snapshot=true"])
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    let original = export();
    check().run();
    p.change_file("src/other", "another");
    assert_eq!(export(), original);
    check().with_stderr_contains("[FRESH] asset [..]").run();
    p.cargo("clean").run();
    check()
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    p.change_file("src/text", "changed");
    assert_ne!(export(), original);
    check()
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    p.change_file("src/data/blob", "four");
    check()
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
    p.change_file(
        "src/inner.rs",
        r#"use core::include as include_str;
        pub const N:u32=include_str!("text");"#,
    );
    virtual_cargo(&p, "vfs --export --library-inputs")
        .with_status(101)
        .with_stderr_contains("[..]plain Rust libraries[..]")
        .run();
}

#[cargo_test]
fn frozen_library_probes_both_module_locations_on_reuse() {
    if !supported() {
        return;
    }
    let package = |name| {
        let p = project()
            .at(name)
            .file(
                "Cargo.toml",
                "[package]\nname='scope'\nversion='1.0.0'\nedition='2024'\n[workspace]",
            )
            .file("src/lib.rs", "pub mod inner;")
            .file("src/inner.rs", "pub mod item;")
            .file("src/inner/item/mod.rs", "pub const V:u8=1;")
            .file("src/unloaded.rs", name)
            .file("unrelated", name)
            .build();
        p.cargo("generate-lockfile").run();
        p
    };
    let a = package("a");
    let b = package("b");
    let check = |p: &Project| {
        let mut cmd = virtual_cargo(p, "check --lib -v --frozen -Zbuild-cache");
        cmd.args(&["--config", "virtual-paths.snapshot=true"])
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    check(&a).run();
    a.change_file("src/unloaded.rs", "compile_error!(\"unreachable\");");
    check(&a)
        .with_stderr_contains("[FRESH] scope v1.0.0 [..]")
        .run();
    check(&b)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    b.change_file("src/inner/item.rs", "pub const V:u8=2;");
    check(&b)
        .with_status(101)
        .with_stderr_contains("[..]file for module [..] found at both [..]")
        .run();
    std::fs::remove_file(b.root().join("src/inner/item.rs")).unwrap();
    b.change_file("src/inner/item/mod.rs", "pub const V:u8=300;");
    check(&b)
        .with_status(101)
        .with_stderr_contains("[ERROR] literal out of range for [..]")
        .run();
    b.change_file("src/inner/item/mod.rs", "pub const V:u8=1;");
    check(&b).run();
    b.change_file("src/inner.rs", "pub mod /* comment */ item;");
    check(&b).run();
    b.change_file("src/inner/item.rs", "pub const V:u8=2;");
    check(&b)
        .with_status(101)
        .with_stderr_contains("[..]file for module [..] found at both [..]")
        .run();
}

#[cargo_test]
fn narrow_checks_keep_implicit_module_and_macro_reads() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['simple','included','modules']\nresolver='3'",
        )
        .file(
            "simple/Cargo.toml",
            "[package]\nname='simple'\nversion='1.0.0'\nedition='2024'",
        )
        .file("simple/src/lib.rs", "pub const X: u8 = 1;")
        .file(
            "modules/Cargo.toml",
            "[package]\nname='modules'\nversion='1.0.0'\nedition='2024'",
        )
        .file("modules/src/lib.rs", "pub mod nested;")
        .file("modules/src/nested.rs", "pub const Y: u8 = 1;")
        .file(
            "included/Cargo.toml",
            "[package]\nname='included'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "included/src/lib.rs",
            r#"pub const Z: &str = include_str!("../../data");"#,
        )
        .file("data", "one")
        .build();
    p.cargo("generate-lockfile").run();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check --workspace --frozen -Zbuild-cache -v");
        cmd.args(&["--config", "virtual-paths.snapshot=true"])
            .env("CARGO_INCREMENTAL", "0");
        cmd
    };
    check().run();
    p.change_file("data", "two");
    check()
        .with_stderr_contains("[FRESH] simple v1.0.0 [..]")
        .with_stderr_contains("[FRESH] modules v1.0.0 [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name included [..]")
        .run();
    p.change_file(
        "simple/src/lib.rs",
        "compile_error!(\"attribute or macro\");",
    );
    check()
        .with_status(101)
        .with_stderr_contains("[ERROR] attribute or macro")
        .run();
    p.change_file("simple/src/lib.rs", "pub const X: u8 = 1;");
    p.change_file("modules/src/nested/mod.rs", "pub const Y:u8=2;");
    check()
        .with_status(101)
        .with_stderr_contains("[..]file for module [..] found at both [..]")
        .run();
    std::fs::remove_file(p.root().join("modules/src/nested/mod.rs")).unwrap();
    p.change_file(
        "modules/src/nested.rs",
        "compile_error!(\"module dependency\");",
    );
    check()
        .with_status(101)
        .with_stderr_contains("[ERROR] module dependency")
        .run();
}

#[cargo_test]
fn preview_and_select_a_closed_subtree_without_unrelated_objects() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("tree/selected/file", "one")
        .file("tree/other/file", "another")
        .file("tree/target/private", "ignored")
        .build();
    let store = p.root().join("provider");
    let consumer = p.root().join("consumer");
    let json = |output: &[u8]| serde_json::from_slice::<serde_json::Value>(output).unwrap();
    let preview = |path: &str| {
        let o = virtual_cargo(&p, "vfs")
            .arg("--preview")
            .arg(path)
            .exec_with_output()
            .unwrap();
        json(&o.stdout)
    };
    let before = preview("tree");
    assert_eq!(before["paths"][hex::encode("selected")], "selected");
    assert_eq!(before["bytes"], 10);
    assert_eq!(
        before["directory_ids"][hex::encode("selected")],
        preview("tree/selected")["directory_ids"][""]
    );
    let result = virtual_cargo(&p, "vfs --capture tree --publish")
        .env("CARGO_STORAGE_DIR", &store)
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&result.stdout).unwrap().trim();
    assert_eq!(before["snapshot"], id);
    let hash = before["manifest"]["files"][hex::encode("other/file")]["hash"]
        .as_str()
        .unwrap();
    let unwanted = walkdir::WalkDir::new(&store)
        .into_iter()
        .map(Result::unwrap)
        .find(|e| e.file_name().to_str() == Some(&hash[2..]))
        .unwrap();
    std::fs::remove_file(unwanted.path()).unwrap();
    let invoke = |action| {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.arg(action)
            .arg(id)
            .env("CARGO_HOME", &consumer)
            .env("CARGO_STORAGE_DIR", &store);
        cmd
    };
    assert_eq!(
        json(&invoke("--inspect").exec_with_output().unwrap().stdout),
        before
    );
    invoke("--materialize")
        .args(&["--subtree", "selected", "--output", "out"])
        .run();
    assert_eq!(p.read_file("out/file"), "one");
    invoke("--materialize")
        .args(&["--subtree", "selected/file", "--output", "single"])
        .run();
    assert_eq!(p.read_file("single"), "one");
    invoke("--materialize")
        .args(&["--subtree", "../selected", "--output", "failed"])
        .with_status(101)
        .with_stderr_contains("[ERROR] invalid tree path")
        .run();
    invoke("--materialize")
        .args(&["--output", "failed"])
        .with_status(101)
        .with_stderr_contains("[ERROR] virtual snapshot is missing member [..]")
        .run();
    assert!(!p.root().join("failed").exists());
    std::os::unix::fs::symlink("../other/file", p.root().join("tree/selected/link")).unwrap();
    let link = virtual_cargo(&p, "vfs --capture tree")
        .exec_with_output()
        .unwrap();
    virtual_cargo(&p, "vfs")
        .arg("--materialize")
        .arg(std::str::from_utf8(&link.stdout).unwrap().trim())
        .args(&["--subtree", "selected", "--output", "failed"])
        .with_status(101)
        .with_stderr_contains("[..]escapes the tree[..]")
        .run();
}

#[cargo_test]
fn exported_common_root_preserves_relative_source_relationships() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "root/dir/app/Cargo.toml",
            "[workspace]\n[package]\nname='nested'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "root/dir/app/src/main.rs",
            r#"fn main(){
            assert!(!std::path::Path::new("../../other/private").exists());
            assert!(!std::path::Path::new("../../unrelated").exists());
            println!("{} {}",env!("CARGO_MANIFEST_DIR"),include_str!("../../../other/value"));
        }"#,
        )
        .file("root/other/value", "selected")
        .file("root/other/private", "omit me")
        .file("root/unrelated", "omit me")
        .build();
    let path = p.root().join("root/dir/app");
    p.cargo("generate-lockfile").cwd(&path).run();
    let select = ["--include", "dir/app", "--include", "other/value"];
    let preview = virtual_cargo(&p, "vfs --preview root")
        .args(&select)
        .exec_with_output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert!(json["paths"].get(hex::encode("other/private")).is_none());
    assert!(json["paths"].get(hex::encode("unrelated")).is_none());
    for bad in ["../outside", "dir//app", "/tmp"] {
        virtual_cargo(&p, "vfs --preview root")
            .args(&["--include", bad])
            .with_status(101)
            .with_stderr_contains("[..]tree path[..]")
            .run();
    }
    virtual_cargo(&p, "vfs --preview root")
        .args(&select)
        .args(&["--include", "dir"])
        .with_status(101)
        .with_stderr_contains("[..]overlapping virtual snapshot selections[..]")
        .run();
    virtual_cargo(&p, "vfs --export -Zroot-dir=../.. --include other/value")
        .cwd(&path)
        .with_status(101)
        .with_stderr_contains("[..]cannot exclude required file[..]")
        .run();
    let output = virtual_cargo(&p, "vfs --export -Zroot-dir=../..")
        .args(&select)
        .cwd(&path)
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&output.stdout).unwrap().trim();
    std::fs::remove_dir_all(p.root().join("root")).unwrap();
    virtual_cargo(&p, "vfs")
        .args(&["--replay", id, "--", "run"])
        .with_stdout_data("/cargo/source/dir/app selected\n")
        .run();
}

#[cargo_test]
fn virtual_session_preserves_the_selected_generation_and_host_maps() {
    if !supported() {
        return;
    }
    let p = project()
        .file(".cargo/config.toml", "[virtual-paths]\nsnapshot=true\n")
        .file("src/lib.rs", "pub const N:u8=1;")
        .file("data", "first")
        .build();
    p.cargo("generate-lockfile").run();
    let output = virtual_cargo(&p, "vfs --map json")
        .exec_with_output()
        .unwrap();
    let maps: Vec<(String, String)> = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        maps.iter()
            .any(|(from, to)| from == "/cargo/source" && Path::new(to) == p.root())
    );
    virtual_cargo(&p, "vfs --session")
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
            test "$CARGO_UNSTABLE_VIRTUAL_PATHS" = true
            "$CARGO" check --frozen
            printf second > "$ORIGIN/data"
            "$CARGO" vfs -- cat /cargo/source/data
        "#,
        ])
        .env("ORIGIN", p.root())
        .with_stdout_data("first")
        .run();
    virtual_cargo(&p, "vfs")
        .args(&["--", "cat", "/cargo/source/data"])
        .with_stdout_data("second")
        .run();
}

fn overlay_supported() -> bool {
    let help = Command::new(option_env!("CFG_BWRAP").unwrap_or("bwrap"))
        .arg("--help")
        .output()
        .unwrap();
    String::from_utf8_lossy(&help.stdout).contains("--tmp-overlay")
}

#[cargo_test]
fn writable_source_is_private_to_the_requested_process() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("input", "original")
        .build();
    virtual_cargo(&p, "vfs --writable")
        .args(&["--", "true"])
        .with_status(101)
        .with_stderr_contains("[..]requires virtual-paths.snapshot=true[..]")
        .run();
    if !overlay_supported() {
        return;
    }
    virtual_cargo(&p, "vfs --writable --config virtual-paths.snapshot=true")
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
            test "$(cat input)" = original
            mv input renamed
            printf replacement > input
            cat renamed input
        "#,
        ])
        .with_stdout_data("originalreplacement")
        .run();
    assert!(!p.root().join("renamed").exists());
    assert_eq!(p.read_file("input"), "original");
    virtual_cargo(&p, "vfs --config virtual-paths.snapshot=true")
        .args(&["--", "cat", "input"])
        .with_stdout_data("original")
        .run();
}

#[cargo_test]
fn streaming_capture_preserves_identity_and_private_staging() {
    if !supported() {
        return;
    }
    let bytes = "large-input".repeat(16384);
    let p = project()
        .file("src/lib.rs", "")
        .file("large", &bytes)
        .build();
    let id = virtual_cargo(&p, "vfs --capture large --stream")
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&id.stdout).unwrap();
    let regular = virtual_cargo(&p, "vfs --capture large")
        .exec_with_output()
        .unwrap();
    assert_eq!(regular.stdout, id.as_bytes());
    virtual_cargo(&p, "vfs")
        .args(&["--materialize", id.trim(), "--output", "restored"])
        .run();
    assert_eq!(p.read_file("restored"), bytes);
    for budget in ["1", "8388608"] {
        virtual_cargo(
            &p,
            "vfs --config virtual-paths.snapshot=true --config virtual-paths.ephemeral=true",
        )
        .args(&[
            "--config",
            &format!("virtual-paths.memory-budget={budget}"),
            "--",
            "cmp",
            "large",
            "restored",
        ])
        .run();
    }
}

#[cargo_test]
fn live_session_launches_the_requested_program_once() {
    if !supported() {
        return;
    }
    let p = package("session");
    let cmd = || {
        let mut cmd = virtual_cargo(&p, "vfs --session");
        cmd.cwd("nested")
            .args(&["--config", "virtual-paths.root='/session-test'"]);
        cmd
    };
    cmd()
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
            test "$PWD" = /session-test/source/nested
            test "$(pwd -P)" = "$PWD"
            test "$TMPDIR" = /session-test/tmp
            test "$1" = "spaces and *"
            test "$2" = "--help"
            test "$CARGO_UNSTABLE_VIRTUAL_PATHS" = true
            "$CARGO" vfs -- cat data
            exit 42
            "#,
            "probe",
            "spaces and *",
            "--help",
        ])
        .env("CARGO_LOG", "cargo::context::virtual_paths=debug")
        .with_status(42)
        .with_stdout_data("first")
        .with_stderr_contains("[..]launching live virtual session directly[..]")
        .run();

    let plan = virtual_cargo(&p, "vfs").exec_with_output().unwrap();
    let path = p.root().join("layout.json");
    std::fs::write(&path, plan.stdout).unwrap();
    cmd()
        .arg("--require-layout")
        .arg(path)
        .args(&["--", "sh", "-c", "echo should-never-run"])
        .with_status(101)
        .with_stderr_contains("[..]layout or its immutable inputs have changed[..]")
        .with_stdout_data("")
        .run();
}

#[cargo_test]
fn command_line_session_inherits_the_original_generation() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("data", "before")
        .build();
    p.cargo("generate-lockfile").run();
    let out = virtual_cargo(&p, "vfs --session --config virtual-paths.snapshot=true")
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
            printf after > "$ORIGIN/data"
            "$CARGO" vfs -- sh -ec 'test "$(cat data)" = before'
            "$CARGO" vfs
        "#,
        ])
        .env("ORIGIN", p.root())
        .exec_with_output()
        .unwrap();
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["session_reused"], true);
    assert_eq!(plan["setup_us"], 0);
    assert_eq!(plan["preparation"]["files"], 0);
    assert_eq!(p.read_file("data"), "after");
    virtual_cargo(&p, "vfs --session --config virtual-paths.snapshot=true")
        .args(&["--", "sh", "-ec", r#""$CARGO" check --target-dir another"#])
        .with_status(101)
        .with_stderr_contains("[..]would replace a frozen virtual session[..]")
        .run();
}

#[cargo_test]
fn graph_publication_waits_for_the_entire_reviewed_input_set() {
    if !supported() {
        return;
    }
    let p = project()
        .at("original/app")
        .file("src/lib.rs", "pub fn current() {}")
        .build();
    p.cargo("generate-lockfile").run();
    let root = p.root();
    let parent = root.parent().unwrap();
    let provider = parent.join("provider");
    let external = parent.join("schema");
    let export = || {
        let mut cmd = virtual_cargo(&p, "vfs --export");
        cmd.args(&["--config", "virtual-paths.inputs.schema='../schema'"])
            .env("CARGO_STORAGE_DIR", &provider);
        cmd
    };
    // The workspace is readable. A later invalid sibling must not leak
    // any workspace files to a provider.
    export()
        .arg("--publish")
        .with_status(101)
        .with_stderr_contains("[..]failed to snapshot [..]schema[..]")
        .run();
    assert!(!provider.exists());
    std::fs::write(&external, "one").unwrap();
    export()
        .arg("--publish")
        .args(&["--config", "virtual-paths.exclude=['Cargo.lock']"])
        .with_status(101)
        .with_stderr_contains("[..]cannot exclude[..]Cargo.lock[..]")
        .run();
    assert!(!provider.exists());
    let output = export().exec_with_output().unwrap();
    let id = std::str::from_utf8(&output.stdout).unwrap().trim();
    let reviewed = virtual_cargo(&p, "vfs")
        .args(&["--inspect-graph", id])
        .exec_with_output()
        .unwrap();
    let graph: serde_json::Value = serde_json::from_slice(&reviewed.stdout).unwrap();
    assert_eq!(graph["root"], "/cargo");
    assert_eq!(graph["source"].as_str().unwrap().len(), 64);
    let sibling = graph["siblings"]["schema"].as_str().unwrap();
    assert_eq!(sibling.len(), 64);
    assert!(!graph.to_string().contains(&root.display().to_string()));
    std::fs::write(&external, "two").unwrap();
    export()
        .args(&["--publish", "--expect", id])
        .with_status(101)
        .with_stderr_contains("[..]differs from the reviewed ID[..]")
        .run();
    virtual_cargo(&p, "vfs --capture ../schema --publish")
        .env("CARGO_STORAGE_DIR", &provider)
        .args(&["--expect", sibling])
        .with_status(101)
        .with_stderr_contains("[..]differs from the reviewed ID[..]")
        .run();
    assert!(!provider.exists());
    std::fs::write(&external, "one").unwrap();
    let published = export()
        .args(&["--publish", "--expect", id])
        .exec_with_output()
        .unwrap();
    assert_eq!(output.stdout, published.stdout);
    let cold = parent.join("cold");
    let fetched = virtual_cargo(&p, "vfs")
        .env("CARGO_STORAGE_DIR", &provider)
        .env("CARGO_HOME", &cold)
        .args(&["--inspect-graph", id])
        .exec_with_output()
        .unwrap();
    assert_eq!(reviewed.stdout, fetched.stdout);
    let dest = parent.join("restored");
    virtual_cargo(&p, "vfs")
        .env("CARGO_STORAGE_DIR", &provider)
        .env("CARGO_HOME", &cold)
        .args(&["--materialize", sibling, "--output"])
        .arg(&dest)
        .run();
    assert_eq!(std::fs::read(&dest).unwrap(), b"one");
}

#[cargo_test]
fn derive_requires_the_complete_reviewed_generation_before_installing_the_manifest() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("base/file", "old")
        .file("base/gone", "remove")
        .file("partial/file", "new")
        .file("partial/gone", "remove")
        .file("target-tree/file", "new")
        .build();
    let run = |args: &[&str]| {
        let out = virtual_cargo(&p, "vfs")
            .args(args)
            .exec_with_output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let patch = run(&["--capture", "target-tree/file"]);
    let change = format!("file={patch}");
    for format in [&[][..], &["--directory-objects"][..]] {
        let base = run(&[&["--capture", "base"][..], format].concat());
        let preview = |name: &str| {
            let output = run(&[&["--preview", name][..], format].concat());
            let info: serde_json::Value = serde_json::from_str(&output).unwrap();
            info["snapshot"].as_str().unwrap().to_owned()
        };
        let target = preview("target-tree");
        let partial = preview("partial");
        let derive = ["--derive", &base, "--put", &change, "--expect", &target];
        virtual_cargo(&p, "vfs")
            .args(&derive)
            .with_status(101)
            .with_stderr_contains(&format!("[..]{partial} differs from the reviewed ID[..]"))
            .run();
        // A failed update must not leave even an unindexed partial manifest.
        virtual_cargo(&p, "vfs")
            .args(&["--inspect", &partial])
            .with_status(101)
            .with_stderr_contains("[..]virtual snapshot missing locally[..]")
            .run();
        assert_eq!(run(&[&derive[..], &["--remove", "gone"]].concat()), target);
        run(&["--inspect", &target]);
    }
}

#[cargo_test]
fn derive_snapshots_from_verified_generations_and_compare_live_edits() {
    use std::os::unix::fs::symlink;
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("tree/dir/value", "old")
        .file("tree/other/file", "same")
        .file("tree/gone", "bye")
        .file("patch", "new")
        .build();
    symlink("dir/value", p.root().join("tree/pointer")).unwrap();
    let output = |args: &[&str]| {
        let out = virtual_cargo(&p, "vfs")
            .args(args)
            .exec_with_output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let baseline = output(&["--capture", "tree"]);
    let patch = output(&["--capture", "patch"]);
    let change = format!("dir/value={patch}");
    let insert = format!("added={patch}");
    let next = output(&[
        "--derive", &baseline, "--put", &change, "--put", &insert, "--remove", "gone",
    ]);
    assert_ne!(next, baseline);
    let read = |args: &[&str]| serde_json::from_str::<serde_json::Value>(&output(args)).unwrap();
    let previous = read(&["--inspect", &baseline]);
    let updated = read(&["--inspect", &next, "--changes-from", &baseline]);
    assert_eq!(updated["changes"]["modified"][0], hex::encode("dir/value"));
    assert_eq!(updated["changes"]["removed"][0], hex::encode("gone"));
    assert_eq!(updated["changes"]["added"][0], hex::encode("added"));
    assert_eq!(updated["changes"]["added_bytes"], 3);
    assert_eq!(
        previous["directory_ids"][hex::encode("other")],
        updated["directory_ids"][hex::encode("other")]
    );
    let value = p.root().join("tree/dir/value");
    let old_time = value.metadata().unwrap().modified().unwrap();
    std::fs::hard_link(&value, p.root().join("alias")).unwrap();
    std::fs::write(p.root().join("alias"), "new").unwrap();
    std::fs::File::open(&value)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    std::fs::remove_file(p.root().join("tree/gone")).unwrap();
    std::fs::copy(p.root().join("patch"), p.root().join("tree/added")).unwrap();
    assert_eq!(
        read(&["--preview", "tree", "--changes-from", &baseline]),
        updated
    );
    assert_eq!(output(&["--capture", "tree"]), next);
    for (id, dest, want) in [(&baseline, "before", "old"), (&next, "after", "new")] {
        virtual_cargo(&p, "vfs")
            .args(&["--materialize", id, "--output", dest])
            .run();
        assert_eq!(p.read_file(&format!("{dest}/pointer")), want);
    }
    for (name, error) in [
        ("../file", "invalid tree path"),
        ("dir", "overlapping updates"),
        ("dir/value", "duplicate virtual snapshot update"),
        ("missing", "missing virtual snapshot member"),
    ] {
        virtual_cargo(&p, "vfs")
            .args(&["--derive", &baseline, "--put", &change, "--remove", name])
            .with_status(101)
            .with_stderr_contains(&format!("[..]{error}[..]"))
            .run();
    }
}

#[cargo_test]
fn check_receipt_requires_a_silent_command_and_unchanged_products() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='proof'\nversion='1.0.0'\nedition='2024'\n[workspace]",
        )
        .file("src/lib.rs", "pub fn value()->u8{1}")
        .build();
    p.cargo("generate-lockfile").run();
    let home = p.root().parent().unwrap().join("receipt-home");
    let graph = virtual_cargo(&p, "vfs --export")
        .env("CARGO_HOME", &home)
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&graph.stdout).unwrap().trim();
    let check = || {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.env("CARGO_HOME", &home)
            .env("CARGO_LOG", "cargo::context::virtual_paths::proof=debug")
            .args(&[
                "--replay",
                id,
                "--reuse-check",
                "--",
                "check",
                "--lib",
                "--quiet",
                "--frozen",
            ]);
        cmd
    };
    let first = check().exec_with_output().unwrap();
    let recorded = String::from_utf8(first.stderr)
        .unwrap()
        .contains("recorded virtual command receipt");
    let again = check().exec_with_output().unwrap();
    assert_eq!(
        String::from_utf8(again.stderr)
            .unwrap()
            .contains("hit=true"),
        recorded
    );
    // Toolchains outside immutable roots always use normal Cargo.
    let changed = check()
        .env("NEW_PROOF_INPUT", "different")
        .exec_with_output()
        .unwrap();
    assert!(
        !String::from_utf8(changed.stderr)
            .unwrap()
            .contains("hit=true")
    );
    let product = walkdir::WalkDir::new(p.root().join("target"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.path().extension().is_some_and(|ext| ext == "rmeta"))
        .unwrap()
        .into_path();
    let time = product.metadata().unwrap().modified().unwrap();
    let old = std::fs::read(&product).unwrap();
    let mut corrupt = old.clone();
    corrupt[0] ^= 1;
    std::fs::write(&product, &corrupt).unwrap();
    std::fs::File::open(&product)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let changed = check().exec_with_output().unwrap();
    assert!(
        !String::from_utf8(changed.stderr)
            .unwrap()
            .contains("hit=true")
    );
    std::fs::remove_file(&product).unwrap();
    check().run();
    assert_eq!(std::fs::read(&product).unwrap(), old);
    std::fs::write(home.join("config.toml"), "[invalid").unwrap();
    check()
        .with_status(101)
        .with_stderr_contains("[..]could not parse TOML configuration[..]")
        .run();
}

#[cargo_test]
fn private_snapshots_have_no_writable_backing_in_the_host_checkout() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "pub fn f() {}")
        .file("data", "original")
        .file("external/file", "outside")
        .build();
    p.cargo("generate-lockfile").run();
    let command = |size| {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.arg("--config")
            .arg(format!("virtual-paths.private-budget={size}"))
            .args(&["--config", "virtual-paths.inputs.extra='external'"]);
        cmd
    };
    let result = command(1048576).exec_with_output().unwrap();
    let plan: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let mut private = 0;
    for entry in plan["entries"].as_array().unwrap() {
        if let Some(name) = entry["backing"].as_str() {
            assert!(!Path::new(name).exists());
            private += 1;
        }
    }
    assert_eq!(private, 2);
    command(1048576)
        .env("HOST", p.root())
        .args(&[
            "--session",
            "--",
            "sh",
            "-ec",
            r#"
        test -z "$__CARGO_VIRTUAL_PRIVATE"
        echo edited >"$HOST/data"
        echo changed >"$HOST/external/file"
        test "$(cat data)" = original
        test "$(cat /cargo/dependencies/extra/file)" = outside
        if touch data 2>/dev/null; then exit 1; fi
        "$CARGO" check --lib --frozen
    "#,
        ])
        .run();
    assert_eq!(p.read_file("data"), "edited\n");
    command(4096)
        .with_status(101)
        .with_stderr_contains("[..]failed to populate private snapshot[..]")
        .run();
    command(1048576)
        .args(&["--config", "virtual-paths.live.extra='external'"])
        .with_status(101)
        .with_stderr_contains("[..]private snapshots cannot use live external inputs[..]")
        .run();
}

#[cargo_test]
fn launch_by_artifact_map_after_removing_the_exporting_checkout() {
    if !supported() {
        return;
    }
    let p = project().no_manifest()
        .file("app/Cargo.toml","[package]\nname='saved'\nversion='1.0.0'\nedition='2024'\n[workspace]")
        .file("app/data","portable")
        .file("app/src/main.rs",r#"fn main(){
            println!("{}",std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"),"/data")).unwrap());
        }"#).build();
    let root = p.root().join("app");
    p.cargo("generate-lockfile").cwd(&root).run();
    let out = virtual_cargo(&p, "vfs --export")
        .cwd(&root)
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&out.stdout).unwrap().trim();
    let replay = || {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.args(&["--replay", id, "--"]);
        cmd
    };
    replay().arg("build").run();
    let artifact = "/cargo/build/debug/saved";
    let metadata = replay()
        .args(&["vfs", "--map", "json", "--artifact", artifact])
        .exec_with_output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["identity"]["executable"], artifact);
    assert_eq!(json["identity"]["digest"].as_str().unwrap().len(), 64);
    let map = p.root().join("saved map.json");
    std::fs::write(&map, &metadata.stdout).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    let run = || {
        let mut cmd = replay();
        cmd.args(&["vfs", "--require-map"])
            .arg(&map)
            .args(&["--", artifact]);
        cmd
    };
    run().with_stdout_data("portable\n").run();
    let binary = p.root().join("target/debug/saved");
    let mut data = std::fs::read(&binary).unwrap();
    data.push(0);
    std::fs::write(binary, data).unwrap();
    run()
        .with_status(101)
        .with_stderr_contains("[..]virtual artifact or input identity changed[..]")
        .run();
}

// A failed script leaves no reusable result. Lock its turn while
// repeating the identical command from a simulated parent script.
#[cfg(target_arch = "x86_64")]
#[cargo_test]
fn restricted_recursive_script_skips_busy_turn() {
    if !supported() {
        return;
    }
    let p = project()
        .at("source")
        .file("src/lib.rs", "")
        .file("build.rs", r#"fn main() { panic!("script reached"); }"#)
        .build();
    p.cargo("generate-lockfile").run();
    let roots = ["/nix/store", "/usr", "/bin", "/lib", "/lib64"]
        .into_iter()
        .filter(|s| Path::new(s).exists())
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(",");
    for (dir, args) in [
        ("adopted", "check --frozen -Zbuild-cache"),
        ("plain", "vfs --frozen"),
        (
            "overlay",
            "vfs --frozen --writable --config virtual-paths.snapshot=true",
        ),
    ] {
        if dir == "overlay" && !overlay_supported() {
            continue;
        }
        let command = || {
            let mut cmd = virtual_cargo(&p, args);
            cmd.env("CARGO_TARGET_DIR", p.root().parent().unwrap().join(dir))
                .env("CARGO_LOG", "cargo::shared_storage::build_cache::lease=debug")
                .env_remove("OUT_DIR")
                .args(&["--config", "virtual-paths.restricted=true", "--config",
                    "virtual-paths.pass-env=['CARGO_LOG','__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS']",
                    "--config"])
                .arg(format!("virtual-paths.host-inputs=[{roots}]"));
            if dir != "adopted" {
                cmd.arg("--").arg(crate::utils::cargo_exe()).args(&[
                    "check",
                    "--frozen",
                    "-Zbuild-cache",
                ]);
            }
            cmd.with_status(101)
                .with_stderr_contains("[..]script reached[..]");
            cmd
        };
        command().run();
        let home = cargo_test_support::paths::cargo_home();
        let held = walkdir::WalkDir::new(home.join("storage"))
            .into_iter()
            .map(Result::unwrap)
            .filter(|e| {
                e.file_type().is_file()
                    && e.path()
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .ends_with("leases")
            })
            .map(|entry| {
                let file = std::fs::File::open(entry.path()).unwrap();
                file.try_lock().unwrap();
                file
            })
            .collect::<Vec<_>>();
        assert!(!held.is_empty());
        // Cap a regression's wait. Releasing early cannot make the test
        // pass, as each case requires observing contention.
        let (done, release) = std::sync::mpsc::channel();
        let unlock = std::thread::spawn(move || {
            let _ = release.recv_timeout(std::time::Duration::from_secs(60));
            drop(held);
        });
        command()
            .env("OUT_DIR", p.root().join("parent-output"))
            .with_stderr_contains(
                "[..]running recursive build script without waiting for a busy turn[..]",
            )
            .run();
        let _ = done.send(());
        unlock.join().unwrap();
    }
}

#[cargo_test]
fn restricted_host_inputs_are_explicit_and_read_only() {
    if !supported() {
        return;
    }
    let p = project()
        .at("source")
        .file("src/lib.rs", "pub fn f() {}")
        .build();
    p.cargo("generate-lockfile").run();
    let outside = p.root().parent().unwrap().to_owned();
    let visible = outside.join("declared");
    let hidden = outside.join("hidden");
    std::fs::write(&visible, "selected").unwrap();
    std::fs::write(&hidden, "outside").unwrap();
    // A container's loader and the test runner may be installed in /usr
    // or the Nix store. Pass only roots actually present on this system.
    let mut roots = ["/nix/store", "/usr", "/bin", "/lib", "/lib64"]
        .into_iter()
        .filter(|s| Path::new(s).exists())
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>();
    roots.push(format!("'{}'", visible.display()));
    let command = || {
        let mut cmd = virtual_cargo(&p, "vfs --frozen");
        cmd.env("HIDDEN_TOKEN", "should-not-leak")
            .env("INPUT", "expected")
            .env("CARGO_TARGET_DIR", outside.join("outputs"))
            .args(&[
                "--config",
                "virtual-paths.restricted=true",
                "--config",
                "virtual-paths.pass-env=['INPUT','__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS']",
                "--config",
            ])
            .arg(format!("virtual-paths.host-inputs=[{}]", roots.join(",")));
        cmd
    };
    command()
        .args(&[
            "--",
            "/bin/sh",
            "-ec",
            r#"
        test "$INPUT" = expected
        test -z "$HIDDEN_TOKEN"
        test -z "${__CARGO_VIRTUAL_NESTED_SCRIPT+x}"
        test -f "$1" && test ! -e "$2"
        if (echo modified > "$1") 2>/dev/null; then exit 1; fi
        test ! -e /sys/kernel
        echo isolated
    "#,
            "sh",
        ])
        .arg(&visible)
        .arg(&hidden)
        .with_stdout_data("isolated\n")
        .run();
    // Either marker must survive as a hint without exposing the path.
    for marker in ["OUT_DIR", "__CARGO_VIRTUAL_ACTIVE_OUTPUTS"] {
        command()
            .env_remove("OUT_DIR")
            .env_remove("__CARGO_VIRTUAL_ACTIVE_OUTPUTS")
            .env(marker, &hidden)
            .args(&[
                "--",
                "/bin/sh",
                "-ec",
                r#"
                test -z "${OUT_DIR+x}"
                test -z "${__CARGO_VIRTUAL_ACTIVE_OUTPUTS+x}"
                test "$__CARGO_VIRTUAL_NESTED_SCRIPT" = 1
            "#,
            ])
            .run();
    }
    virtual_cargo(&p, "vfs --config virtual-paths.host-inputs=[]")
        .with_status(101)
        .with_stderr_contains("[..]requires restricted=true[..]")
        .run();
    virtual_cargo(&p, "vfs --frozen --config virtual-paths.restricted=true")
        .args(&["--config", "virtual-paths.host-inputs=['/']"])
        .with_status(101)
        .with_stderr_contains("[..]invalid restricted host input[..]")
        .run();
}

#[cargo_test]
fn parallel_snapshot_members_are_verified_before_installation() {
    if !supported() {
        return;
    }
    let p = project().file("src/lib.rs", "").build();
    std::fs::create_dir(p.root().join("tree")).unwrap();
    for n in 0..64 {
        std::fs::write(p.root().join(format!("tree/{n}")), vec![n as u8; 4096]).unwrap();
    }
    let id = virtual_cargo(&p, "vfs --capture tree")
        .exec_with_output()
        .unwrap();
    for count in [1, 2, 4] {
        let output = virtual_cargo(&p, "vfs --capture tree")
            .arg("--config")
            .arg(format!("virtual-paths.workers={count}"))
            .exec_with_output()
            .unwrap();
        assert_eq!(id.stdout, output.stdout);
    }
    virtual_cargo(&p, "vfs --capture tree --config virtual-paths.workers=0")
        .with_status(101)
        .with_stderr_contains("[..]workers must be between 1 and 4[..]")
        .run();
    let materialize = |count| {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.arg("--config")
            .arg(format!("virtual-paths.workers={count}"))
            .arg("--materialize")
            .arg(std::str::from_utf8(&id.stdout).unwrap().trim())
            .args(&["--output", "restored"]);
        cmd
    };
    materialize(5)
        .with_status(101)
        .with_stderr_contains("[..]workers must be between 1 and 4[..]")
        .run();
    assert!(!p.root().join("restored").exists());
    materialize(4).run();
    for n in 0..64 {
        assert_eq!(
            std::fs::read(p.root().join(format!("restored/{n}"))).unwrap(),
            vec![n as u8; 4096]
        );
    }
}

#[cargo_test]
fn paged_directory_snapshots_survive_edits_gc_and_sparse_provider_reads() {
    if !supported() {
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let p = project()
        .file("src/lib.rs", "")
        .file("tree/live/item", "first")
        .file("tree/copy/item", "first")
        .file("tree/unwanted", "private")
        .file("patch", "second")
        .build();
    let raw = std::ffi::OsStr::from_bytes(b"name-\xff");
    let root = p.root().join("tree");
    std::fs::write(root.join(raw), "raw").unwrap();
    for name in ["live", "copy"] {
        symlink("item", root.join(name).join("link")).unwrap();
        std::fs::create_dir(root.join(name).join("empty")).unwrap();
    }
    for i in 0..520 {
        std::fs::write(root.join(format!("extra-{i}")), format!("content {i}")).unwrap();
    }
    let provider = p.root().join("provider");
    let run = |args: &[&str]| {
        let o = virtual_cargo(&p, "vfs")
            .args(args)
            .env("CARGO_STORAGE_DIR", &provider)
            .exec_with_output()
            .unwrap();
        String::from_utf8(o.stdout).unwrap().trim().to_owned()
    };
    let preview = run(&["--preview", "tree", "--directory-objects"]);
    let details: serde_json::Value = serde_json::from_str(&preview).unwrap();
    assert_eq!(details["flat_snapshot"], run(&["--capture", "tree"]));
    // Root, three pages, one copy of the identical directories and the empty directory.
    let graph = &details["directory_graph"]["cargo.virtual-directories.v1"];
    assert_eq!(graph["nodes"], 6);
    let id = run(&[
        "--capture",
        "tree",
        "--directory-objects",
        "--publish",
        "--expect",
        details["snapshot"].as_str().unwrap(),
    ]);
    assert_eq!(preview, run(&["--inspect", &id]));
    let consumer = p.root().join("consumer");
    let remote = |args: &[&str]| {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.args(args)
            .env("CARGO_STORAGE_DIR", &provider)
            .env("CARGO_HOME", &consumer);
        cmd
    };
    remote(&[
        "--materialize",
        &id,
        "--subtree",
        "live",
        "--output",
        "subset",
    ])
    .run();
    assert_eq!(p.read_file("subset/link"), "first");
    assert!(p.root().join("subset/empty").is_dir());
    let hash = blake3::hash(b"private").to_hex();
    let objects = consumer.join("storage/v2/objects");
    assert!(!objects.join(&hash[..2]).join(&hash[2..]).exists());
    remote(&["--materialize", &id, "--output", "complete"]).run();
    assert_eq!(
        std::fs::read(p.root().join("complete").join(raw)).unwrap(),
        b"raw"
    );
    let patch = run(&["--capture", "patch"]);
    let update = run(&["--derive", &id, "--put", &format!("live/item={patch}")]);
    p.change_file("tree/live/item", "second");
    assert_eq!(update, run(&["--capture", "tree", "--directory-objects"]));
    p.cargo("clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=1GB")
        .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
        .run();
    virtual_cargo(&p, "vfs")
        .args(&["--materialize", &update, "--output", "edited"])
        .run();
    assert_eq!(p.read_file("edited/live/link"), "second");
    assert_eq!(p.read_file("edited/copy/link"), "first");
    let hash = graph["root"].as_str().unwrap();
    let object = objects.join(&hash[..2]).join(&hash[2..]);
    let mut bytes = std::fs::read(&object).unwrap();
    bytes[0] ^= 1;
    std::fs::write(&object, bytes).unwrap();
    remote(&["--materialize", &id, "--output", "bad"])
        .with_status(101)
        .with_stderr_contains("[..]invalid directory object[..]")
        .run();
    assert!(!p.root().join("bad").exists());
    virtual_cargo(&p, "vfs --capture patch --directory-objects")
        .with_status(101)
        .with_stderr_contains("[..]directory objects require a directory[..]")
        .run();
}

#[cargo_test]
fn bundle_replays_locked_registry_and_git_without_the_checkout_or_package_cache() {
    if !supported() {
        return;
    }
    use cargo_test_support::git;
    let dep = git::new("upstream", |p| {
        p.file(
            "Cargo.toml",
            "[package]\nname='fromgit'\nversion='1.0.0'\nedition='2024'",
        )
        .file("src/lib.rs", "pub const DATA: u32 = 20;")
    });
    Package::new("fromregistry", "1.2.3")
        .file("src/lib.rs", "pub const DATA: u32 = 22;")
        .publish();
    let p = project()
        .no_manifest()
        .file(
            "app/Cargo.toml",
            &format!(
                r#"
            [package]
            name = "app"
            version = "1.0.0"
            edition = "2024"
            [workspace]
            [dependencies]
            fromregistry = "1"
            fromgit = {{ git = "{}" }}
        "#,
                dep.url()
            ),
        )
        .file(
            "app/src/main.rs",
            r#"fn main() {{ println!("{}", fromgit::DATA + fromregistry::DATA); }}"#,
        )
        .file("app/.env", "must not be published")
        .file("sdk one/header", "header")
        .file("sdk two/header", "header")
        .build();
    let source = p.root().join("app");
    let provider = p.root().join("provider");
    p.cargo("generate-lockfile").cwd(&source).run();
    let export = || {
        let mut cmd = virtual_cargo(
            &p,
            "vfs --export --bundle --locked --include Cargo.toml --include Cargo.lock --include src",
        );
        cmd.cwd(&source)
            .env("CARGO_STORAGE_DIR", &provider)
            .args(&["--sdk", "headers=../sdk one"]);
        cmd
    };
    let exported = export().exec_with_output().unwrap();
    let id = std::str::from_utf8(&exported.stdout).unwrap().trim();
    assert!(!provider.exists());
    let inspected = virtual_cargo(&p, "vfs")
        .args(&["--inspect-graph", id])
        .exec_with_output()
        .unwrap();
    let graph: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(graph["version"], 3);
    let lock = &graph["bundle"]["lock"]["packages"];
    assert_eq!(
        lock["fromregistry-1.2.3"]["registry"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(lock["fromgit-1.0.0"]["git"].as_str().unwrap().len(), 40);
    assert!(!graph.to_string().contains("file://"));
    assert!(!graph.to_string().contains("sdk one"));
    assert!(!graph.to_string().contains(&p.root().display().to_string()));
    let vendor = graph["bundle"]["vendor"].as_str().unwrap();
    virtual_cargo(&p, "vfs")
        .args(&["--materialize", vendor, "--output", "seed"])
        .run();
    let checkout = cargo_test_support::paths::cargo_home().join("git/checkouts");
    let cached = glob::glob(checkout.join("*/*/src/lib.rs").to_str().unwrap())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let mtime = cached.metadata().unwrap().modified().unwrap();
    let original = std::fs::read_to_string(&cached).unwrap();
    std::fs::write(&cached, original.replace("20", "21")).unwrap();
    std::fs::File::open(&cached)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    export()
        .args(&["--publish", "--expect", id])
        .with_status(101)
        .with_stderr_contains("[..]bundled Git input differs from its locked revision[..]")
        .run();
    assert!(!provider.exists());
    std::fs::write(&cached, original).unwrap();
    let confirmed = export()
        .args(&["--publish", "--expect", id])
        .exec_with_output()
        .unwrap();
    assert_eq!(confirmed.stdout, exported.stdout);
    std::fs::remove_dir_all(&source).unwrap();
    std::fs::remove_dir_all(dep.root()).unwrap();
    let home = p.root().join("cold");
    let replay = || {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.env("CARGO_HOME", &home)
            .env("CARGO_STORAGE_DIR", &provider)
            .args(&["--replay", id, "--sdk", "headers=sdk two", "--", "run"]);
        cmd
    };
    replay().with_stdout_data("42\n").run();
    assert!(!home.join("registry/cache").exists());
    assert!(!home.join("git/db").exists());
    // Fetch only the graph and main source into another empty home.
    let second = p.root().join("second");
    for (digest, output) in [
        (id, "graph"),
        (graph["source"].as_str().unwrap(), "src-seed"),
    ] {
        virtual_cargo(&p, "vfs")
            .env("CARGO_HOME", &second)
            .env("CARGO_STORAGE_DIR", &provider)
            .args(&["--materialize", digest, "--output", output])
            .run();
    }
    std::fs::rename(&provider, p.root().join("unavailable")).unwrap();
    let local = |path: &str| {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.env("CARGO_HOME", &second).args(&[
            "--target-dir",
            "second-target",
            "--replay",
            id,
            "--sdk",
            "headers=sdk two",
            "--vendor-from",
            path,
            "--",
            "run",
        ]);
        cmd
    };
    local("src-seed")
        .with_status(101)
        .with_stderr_contains("[..]local vendor tree differs[..]")
        .run();
    local("seed").with_stdout_data("42\n").run();
    replay().with_stdout_data("42\n").run();
    replay()
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "changed")
        .with_status(101)
        .with_stderr_contains(
            "[..]portable graph compiler, wrapper, sysroot or native tools differ[..]",
        )
        .run();
    let file = p.root().join("sdk two/header");
    let mtime = file.metadata().unwrap().modified().unwrap();
    std::fs::write(&file, "edited").unwrap();
    std::fs::File::open(&file)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    replay()
        .with_status(101)
        .with_stderr_contains("[..]portable graph SDK inputs differ[..]")
        .run();
}

#[cargo_test]
fn bundle_requires_explicit_review_and_rejects_ignored_or_private_members() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("src/secret", "ignored")
        .file(".gitignore", "src/secret\n")
        .file(".cargo/config.toml", "[env]\nPRIVATE='secret'")
        .file(".env", "private")
        .build();
    p.cargo("generate-lockfile").run();
    let provider = p.root().join("provider");
    let export = || {
        let mut cmd = virtual_cargo(
            &p,
            "vfs --export --bundle --include Cargo.toml --include Cargo.lock --include src/lib.rs",
        );
        cmd.env("CARGO_STORAGE_DIR", &provider);
        cmd
    };
    export()
        .with_status(101)
        .with_stderr_contains("[..]bundle export requires --locked[..]")
        .run();
    export()
        .args(&["--locked", "--publish"])
        .with_status(101)
        .with_stderr_contains("[..]requires --expect[..]")
        .run();
    for (name, error) in [
        ("src/secret", "refusing ignored"),
        (".env", "refusing private"),
        (".cargo/config.toml", "refusing private"),
    ] {
        export()
            .args(&["--locked", "--include", name])
            .with_status(101)
            .with_stderr_contains(&format!("[..]{error}[..]"))
            .run();
    }
    export().arg("--locked").run();
    assert!(!provider.exists());
}

#[cargo_test]
fn bundle_checks_a_warm_registry_archive_before_unpacking() {
    if !supported() {
        return;
    }
    Package::new("fromregistry", "1.0.0").publish();
    let p = project()
        .file("Cargo.toml", "[package]\nname='test'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nfromregistry='1'")
        .file("src/lib.rs", "")
        .build();
    p.cargo("fetch").run();
    let cache = cargo_test_support::paths::cargo_home().join("registry/cache");
    let archive = std::fs::read_dir(cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("fromregistry-1.0.0.crate");
    let mut data = std::fs::read(&archive).unwrap();
    data.push(0);
    std::fs::write(&archive, data).unwrap();
    virtual_cargo(
        &p,
        "vfs --export --bundle --frozen --include Cargo.toml --include Cargo.lock --include src",
    )
    .with_status(101)
    .with_stderr_contains("[..]bundled archive checksum mismatch[..]")
    .run();
}

#[cargo_test]
fn bundle_checks_the_effective_wrapper_and_keys_builds_on_sdk_content() {
    use std::os::unix::fs::PermissionsExt;
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "workspace/Cargo.toml",
            "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "workspace/src/main.rs",
            r#"fn main(){ println!("{}", env!("VALUE")); }"#,
        )
        .file(
            "workspace/build.rs",
            r#"fn main(){
            println!("cargo::rerun-if-changed=build.rs");
            let input = std::env::var_os("SDK_HEADER").unwrap();
            println!("cargo::rustc-env=VALUE={}", std::fs::read_to_string(input).unwrap());
        }"#,
        )
        .file("wrapper", "#!/bin/sh\nexec \"$@\"\n#1\n")
        .file("header", "one")
        .build();
    let wrapper = p.root().join("wrapper");
    let header = p.root().join("header");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.cargo("generate-lockfile").cwd("workspace").run();
    let export = || {
        let out = virtual_cargo(&p, "vfs --export --bundle --locked --include workspace -Zroot-dir=.. --sdk header=../header")
            .cwd("workspace")
            .env("RUSTC_WRAPPER", &wrapper)
            .exec_with_output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let replay = |id: &str| {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.env("RUSTC_WRAPPER", &wrapper)
            .env("SDK_HEADER", &header)
            .args(&["--replay", id, "--sdk", "header=header", "--", "run"]);
        cmd
    };
    let first = export();
    replay(&first).with_stdout_data("one\n").run();
    std::fs::write(&header, "two").unwrap();
    let second = export();
    assert_ne!(first, second);
    replay(&second).with_stdout_data("two\n").run();
    let time = wrapper.metadata().unwrap().modified().unwrap();
    std::fs::write(&wrapper, "#!/bin/sh\nexec \"$@\"\n#2\n").unwrap();
    std::fs::File::open(&wrapper)
        .unwrap()
        .set_modified(time)
        .unwrap();
    replay(&second)
        .with_status(101)
        .with_stderr_contains(
            "[..]portable graph compiler, wrapper, sysroot or native tools differ[..]",
        )
        .run();
}

pub(super) fn library_workspace() -> Project {
    let p = project()
        .file("Cargo.toml", "[workspace]\nmembers=['app','base']\nresolver='3'")
        .file("app/Cargo.toml", "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nbase={path='../base'}")
        .file("app/src/lib.rs", "pub fn f()->u8{base::sub::X}")
        .file("base/Cargo.toml", "[package]\nname='base'\nversion='1.0.0'\nedition='2024'")
        .file("base/src/lib.rs", "pub mod sub;")
        .file("base/src/sub.rs", "pub const X:u8=1;")
        .file("base/src/unrelated.rs", "compile_error!(\"unused\");")
        .file("app/private", "unrelated")
        .build();
    p.cargo("generate-lockfile").run();
    p
}

#[cargo_test]
fn frozen_library_dependencies_keep_their_own_freshness_evidence() {
    if !supported() {
        return;
    }
    let p = library_workspace();
    let check = |private: bool| {
        let mut cmd = virtual_cargo(&p, "check --workspace --lib -v --frozen -Zbuild-cache");
        cmd.env("CARGO_INCREMENTAL", "0")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug,cargo::context::virtual_paths::library=trace")
            .args(&["--config", "virtual-paths.snapshot=true"]);
        if private {
            cmd.args(&["--config", "virtual-paths.private-budget=8388608"]);
        }
        cmd
    };
    check(false).run();
    p.change_file("app/private", "outside the graph");
    check(false)
        .with_stderr_contains("[FRESH] base [..]")
        .with_stderr_contains("[FRESH] app [..]")
        .run();
    p.cargo("clean").run();
    p.change_file("base/src/unrelated.rs", "unused");
    check(true)
        .with_stderr_contains("[..]reused private library inputs[..]")
        .with_stderr_contains("[..]compiler_hits=2 compiler_misses=0[..]")
        .run();
    p.change_file("base/src/sub.rs", "pub const X:u16=1;");
    check(true)
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
    p.change_file("base/src/sub.rs", "pub const X:u8=1;");
    check(false).run();
    p.change_file("base/src/sub/mod.rs", "pub const X:u8=2;");
    check(false)
        .with_status(101)
        .with_stderr_contains("[..]file for module [..] found at both [..]")
        .run();
}

#[cargo_test]
fn workspace_receipt_checks_local_dependencies_and_the_command_scope() {
    if !supported() {
        return;
    }
    let p = library_workspace();
    let home = p.root().parent().unwrap().join("workspace-home");
    let export = || {
        let mut cmd = virtual_cargo(&p, "vfs --export --library-inputs");
        let output = cmd.env("CARGO_HOME", &home).exec_with_output().unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let check = |id: &str, workspace: bool| {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.env("CARGO_HOME", &home)
            .env("CARGO_LOG", "cargo::context::virtual_paths::proof=debug")
            .args(&["--replay", id, "--reuse-check", "--", "check"]);
        if workspace {
            cmd.arg("--workspace");
        }
        cmd.args(&["--lib", "--quiet", "--frozen"]);
        cmd
    };
    let original = export();
    let output = check(&original, true).exec_with_output().unwrap();
    let recorded = String::from_utf8(output.stderr)
        .unwrap()
        .contains("recorded virtual command receipt");
    let again = check(&original, true).exec_with_output().unwrap();
    assert_eq!(
        String::from_utf8(again.stderr)
            .unwrap()
            .contains("hit=true"),
        recorded
    );
    let package = check(&original, false).exec_with_output().unwrap();
    assert!(
        !String::from_utf8(package.stderr)
            .unwrap()
            .contains("hit=true")
    );
    p.change_file("base/src/sub.rs", "pub const X:u16=9;");
    let changed = export();
    assert_ne!(changed, original);
    check(&changed, true)
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
}

#[cargo_test]
fn automatic_library_selection_checks_the_workspace_and_module_alternatives() {
    if !supported() {
        return;
    }
    let p = library_workspace();
    let preview = || virtual_cargo(&p, "vfs --preview . --library-inputs --directory-objects");
    let review: serde_json::Value =
        serde_json::from_slice(&preview().exec_with_output().unwrap().stdout).unwrap();
    let paths = review["paths"].as_object().unwrap();
    assert!(paths.values().any(|name| name == "base/src/sub.rs"));
    assert!(
        !paths
            .values()
            .any(|name| name == "base/src/unrelated.rs" || name == "app/private")
    );
    let capture = || virtual_cargo(&p, "vfs --capture . --library-inputs --directory-objects");
    let id = review["snapshot"].as_str().unwrap();
    capture().arg("--expect").arg(id).run();
    capture()
        .arg("--publish")
        .with_status(101)
        .with_stderr_contains("[..]requires --expect[..]")
        .run();
    let graph = || virtual_cargo(&p, "vfs --export --library-inputs");
    let original = graph().exec_with_output().unwrap().stdout;
    p.change_file("base/src/unrelated.rs", "different");
    assert_eq!(graph().exec_with_output().unwrap().stdout, original);
    virtual_cargo(&p, "vfs")
        .arg("--replay")
        .arg(std::str::from_utf8(&original).unwrap().trim())
        .args(&["--", "check", "--workspace", "--lib", "--frozen"])
        .run();
    p.change_file("base/src/sub.rs", "pub const X:u8=2;");
    assert_ne!(graph().exec_with_output().unwrap().stdout, original);
    p.change_file("base/src/sub/mod.rs", "");
    preview()
        .with_status(101)
        .with_stderr_contains("[..]plain Rust libraries[..]")
        .run();
    std::fs::remove_file(p.root().join("base/src/sub/mod.rs")).unwrap();
    p.change_file("base/src/sub.rs", "pub const X:u8=1;");
    p.change_file(
        "app/src/lib.rs",
        "pub const S:&str = include_str!(\"../private\");",
    );
    capture()
        .with_status(101)
        .with_stderr_contains("[..]plain Rust libraries[..]")
        .run();
    p.change_file("app/src/lib.rs", "");
    p.change_file("base/build.rs", "fn main() {}");
    graph()
        .with_status(101)
        .with_stderr_contains("[..]plain Rust libraries[..]")
        .run();
    std::fs::remove_file(p.root().join("base/build.rs")).unwrap();
    p.change_file(
        "app/Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n[dependencies]\nbase={path='../../outside'}",
    );
    preview()
        .with_status(101)
        .with_stderr_contains("[..]plain Rust libraries[..]")
        .run();
}

#[cargo_test]
fn compressed_physical_paths_are_not_published_in_virtual_libraries() {
    if !supported() {
        return;
    }
    use flate2::write::ZlibEncoder;
    use std::io::Write as _;
    let lib = |name| {
        project()
            .at(name)
            .file(
                "Cargo.toml",
                "[package]\nname='hidden'\nversion='1.0.0'\nedition='2024'",
            )
            .file("src/lib.rs", "")
            .build()
    };
    let a = lib("from");
    let b = lib("to");
    let run = |p: &Project| {
        let mut cmd = virtual_cargo(p, "build --lib -Zbuild-cache");
        cmd.env("CARGO_LOG", "cargo::shared_storage::build_cache=debug")
            .env("CARGO_INCREMENTAL", "0");
        cmd
    };
    for (source, status) in [
        (a.root(), "[..]compiler_hits=0 compiler_misses=1[..]"),
        (
            "/cargo/source".into(),
            "[..]compiler_hits=1 compiler_misses=0[..]",
        ),
    ] {
        let mut data = vec![0; 65_533];
        data.extend_from_slice(source.as_os_str().as_encoded_bytes());
        let mut zlib = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(&data).unwrap();
        let mut section = b"ZLIB".to_vec();
        section.extend_from_slice(&(data.len() as u64).to_be_bytes());
        section.extend(zlib.finish().unwrap());
        let code = format!(
            "#[used]\n#[unsafe(link_section=\".zdebug_paths\")]\npub static PART: [u8; {}] = {section:?};",
            section.len()
        );
        a.change_file("src/lib.rs", &code);
        b.change_file("src/lib.rs", &code);
        run(&a).run();
        run(&b).with_stderr_contains(status).run();
    }
}

#[cargo_test]
fn restricted_clean_home_masks_credentials_caches_and_aliases() {
    if !supported() {
        return;
    }
    let p = project()
        .at("crate")
        .file(
            "Cargo.toml",
            "[package]\nname='isolated'\nversion='1.0.0'\nedition='2024'\n[workspace]",
        )
        .file("src/lib.rs", "pub fn value()->u8{7}")
        .build();
    p.cargo("generate-lockfile").run();
    let base = p.root().parent().unwrap().to_owned();
    let home = base.join("external-home");
    let outputs = base.join("outputs");
    for name in [
        "credentials.toml",
        "registry/marker",
        "git/checkouts/marker",
        "storage/v2/out/marker",
    ] {
        let path = home.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "# fixture\n").unwrap();
    }
    let roots = ["/nix/store", "/usr", "/bin", "/lib", "/lib64"]
        .into_iter()
        .filter(|s| Path::new(s).exists())
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(",");
    let run = |command: &str, extra: &str| {
        let mut cmd = virtual_cargo(&p, command);
        cmd.env("CARGO_HOME", &home)
            .env("CARGO_TARGET_DIR", &outputs)
            .args(&[
                "--frozen",
                "--config",
                "virtual-paths.restricted=true",
                "--config",
                "virtual-paths.clean-home=true",
                "--config",
                "virtual-paths.pass-env=['__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS']",
                "--config",
            ])
            .arg(format!("virtual-paths.host-inputs=[{roots}{extra}]"));
        cmd
    };
    for _ in 0..2 {
        run("vfs", "")
            .args(&[
                "--",
                "/bin/sh",
                "-ec",
                r#"
            test ! -e "$CARGO_HOME/credentials.toml"
            test ! -e "$CARGO_HOME/created"
            test ! -e /cargo/registry/marker
            test ! -e /cargo/git/marker
            test ! -e /cargo/generated/marker
            echo local >"$CARGO_HOME/created"
            echo local >/cargo/registry/created
            test -f "$CARGO_HOME/registry/created"
        "#,
            ])
            .run();
    }
    run("check --lib", "").run();
    assert!(!home.join("created").exists());
    assert!(!home.join("registry/created").exists());
    assert_eq!(
        std::fs::read_to_string(home.join("credentials.toml")).unwrap(),
        "# fixture\n"
    );
    for (name, path) in [
        ("home", home.clone()),
        ("root", "/".into()),
        ("proc", "/proc".into()),
        ("output", outputs.clone()),
        ("source", p.root()),
    ] {
        let alias = base.join(format!("alias-{name}"));
        std::os::unix::fs::symlink(path, &alias).unwrap();
        run("vfs", &format!(",'{}'", alias.display()))
            .with_status(101)
            .with_stderr_contains("[..]overlaps a managed mount[..]")
            .run();
    }
    run("vfs", "")
        .env("CARGO_TARGET_DIR", home.join("out"))
        .with_status(101)
        .with_stderr_contains("[..]must be separate[..]")
        .run();
}

#[cargo_test]
fn relative_mounts_keep_multiple_ancestor_levels_after_export_and_relaunch() {
    if !supported() {
        return;
    }
    let p=project().no_manifest()
        .file("root/apps/team/app/Cargo.toml","[workspace]\n[package]\nname='scoped'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nutil={path='../../../libs/util'}")
        .file("root/apps/team/app/.cargo/config.toml","[virtual-paths]\nrelative-depth=3\nsnapshot=true\n[virtual-paths.inputs]\nspec='../../../assets/docs with spaces/schema'\n")
        .file("root/apps/team/app/build.rs",r#"fn main() {
            assert_eq!(std::fs::read_to_string("../../../assets/docs with spaces/schema").unwrap(), "one");
            assert!(!std::path::Path::new("../../../other").exists());
            assert!(!std::path::Path::new("../../admin").exists());
        }"#)
        .file("root/apps/team/app/src/main.rs",r#"fn main(){
            let data = include_str!("../../../../assets/docs with spaces/schema");
            assert_eq!(data, std::fs::read_to_string("/cargo/dependencies/spec").unwrap());
            assert_eq!(data, util::SCHEMA);
            assert_eq!(util::VALUE, 42);
            assert!(!std::path::Path::new("/cargo/source/assets/docs with spaces/private").exists());
            assert!(!std::path::Path::new("/cargo/source/apps/team/sibling").exists());
            println!("{} {}",env!("CARGO_MANIFEST_DIR"),data);
        }"#)
        .file("root/libs/util/Cargo.toml","[package]\nname='util'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nother={path='../../packages/other'}")
        .file("root/libs/util/src/lib.rs",r#"pub const SCHEMA:&str=include_str!("../../../assets/docs with spaces/schema"); pub use other::VALUE;"#)
        .file("root/packages/other/Cargo.toml","[package]\nname='other'\nversion='1.0.0'\nedition='2024'")
        .file("root/packages/other/src/lib.rs","pub const VALUE:u32=42;")
        .file("root/assets/docs with spaces/schema","one")
        .file("root/assets/docs with spaces/private","no")
        .file("root/apps/team/sibling","no")
        .file("root/apps/admin","no")
        .file("root/other","no")
        .build();
    let source = p.root().join("root/apps/team/app");
    let result = "/cargo/source/apps/team/app one\n";
    p.cargo("generate-lockfile").cwd(&source).run();
    virtual_cargo(&p, "run")
        .cwd(&source)
        .with_stdout_data(result)
        .run();
    let out = virtual_cargo(&p, "vfs --export")
        .cwd(&source)
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&out.stdout).unwrap().trim();
    let graph = virtual_cargo(&p, "vfs")
        .args(&["--inspect-graph", id])
        .exec_with_output()
        .unwrap();
    let graph: serde_json::Value = serde_json::from_slice(&graph.stdout).unwrap();
    assert_eq!(graph["version"], 4);
    assert_eq!(graph["relative"]["source"], "apps/team/app");
    assert_eq!(
        graph["relative"]["inputs"]["spec"],
        "assets/docs with spaces/schema"
    );
    assert!(graph["relative"]["inputs"].get("private").is_none());
    std::fs::remove_dir_all(p.root().join("root")).unwrap();
    let replay = || {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.args(&["--replay", id, "--"]);
        cmd
    };
    replay().arg("run").with_stdout_data(result).run();
    let artifact = "/cargo/build/debug/scoped";
    let out = replay()
        .args(&["vfs", "--map", "json", "--artifact", artifact])
        .exec_with_output()
        .unwrap();
    let mut map: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(map["version"], 2);
    let file = p.root().join("app.map");
    std::fs::write(&file, &out.stdout).unwrap();
    let run = || {
        let mut cmd = replay();
        cmd.args(&["vfs", "--require-map"])
            .arg(&file)
            .args(&["--", artifact]);
        cmd
    };
    run().with_stdout_data(result).run();
    map["identity"]["relative"]["inputs"]["spec"] = serde_json::json!("other");
    std::fs::write(&file, serde_json::to_vec(&map).unwrap()).unwrap();
    run()
        .with_status(101)
        .with_stderr_contains("[..]virtual artifact or input identity changed[..]")
        .run();
}

#[cargo_test]
fn relative_mounts_reject_undeclared_ancestors_collisions_and_symlinks() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "root/dir/app/Cargo.toml",
            "[workspace]\n[package]\nname='scoped'\nversion='1.0.0'\nedition='2024'",
        )
        .file("root/dir/app/src/lib.rs", "pub const X:u32=1;")
        .file("root/data/value", "value")
        .file("outside", "outside")
        .build();
    let source = p.root().join("root/dir/app");
    std::os::unix::fs::symlink("data", p.root().join("root/alias")).unwrap();
    for (depth, first, second, expected) in [
        (0, "../../data", None, "relative-depth requires"),
        (1, "../../data", None, "outside the selected ancestor"),
        (2, "../../../outside", None, "outside the selected ancestor"),
        (2, "../../alias/value", None, "must be canonical"),
        (
            2,
            "../../data",
            Some("../../data/value"),
            "overlapping relative virtual input",
        ),
        (
            2,
            "../../data",
            Some("../../data"),
            "duplicate virtual input",
        ),
        (2, "src", None, "overlapping relative virtual input"),
    ] {
        let mut cmd = virtual_cargo(&p, "vfs");
        cmd.cwd(&source)
            .arg("--config")
            .arg(format!("virtual-paths.relative-depth={depth}"))
            .arg("--config")
            .arg(format!("virtual-paths.inputs.one='{first}'"));
        if let Some(second) = second {
            cmd.arg("--config")
                .arg(format!("virtual-paths.inputs.two='{second}'"));
        }
        cmd.with_status(101)
            .with_stderr_contains(format!("[..]{expected}[..]"))
            .run();
    }
}

#[cargo_test]
fn relative_mounts_relaunch_non_utf8_artifact_names_exactly() {
    if !supported() {
        return;
    }
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    let p = project()
        .file("src/main.rs", "fn main(){println!(\"saved\");}")
        .build();
    p.cargo("generate-lockfile").run();
    let cargo = |command: &str| {
        let mut cmd = virtual_cargo(&p, command);
        cmd.arg("--config").arg("virtual-paths.snapshot=true");
        cmd
    };
    cargo("build").run();
    let name = OsStr::from_bytes(b"saved-\xff");
    let artifact = Path::new("/cargo/build/debug").join(name);
    std::fs::copy(p.bin("foo"), p.root().join("target/debug").join(name)).unwrap();
    let output = cargo("vfs --map json")
        .arg("--artifact")
        .arg(&artifact)
        .exec_with_output()
        .unwrap();
    let map: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(map["version"], 2);
    assert_eq!(
        map["identity"]["executable"]["unix_bytes"],
        hex::encode(artifact.as_os_str().as_bytes())
    );
    let file = p.root().join("target/app.map");
    std::fs::write(&file, output.stdout).unwrap();
    cargo("vfs")
        .arg("--require-map")
        .arg(file)
        .arg("--")
        .arg(artifact)
        .with_stdout_data("saved\n")
        .run();
}

#[cargo_test]
fn relative_mounts_translate_deep_expansions_without_editing_literals() {
    if !supported() {
        return;
    }
    let mut macros = String::from("macro_rules! m0 { () => { missing() } }\n");
    for i in 1..=80 {
        macros.push_str(&format!(
            "macro_rules! m{i} {{ () => {{ m{}!() }} }}\n",
            i - 1
        ));
    }
    let p = project()
        .no_manifest()
        .file(
            "root/dir/app/Cargo.toml",
            "[workspace]\n[package]\nname='deep'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "root/dir/app/src/main.rs",
            r#"
            include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../macros/all.rs"));
            fn main() { m80!() }
        "#,
        )
        .file("root/macros/all.rs", &macros)
        .build();
    let out = virtual_cargo(&p, "check --message-format=json")
        .arg("--config")
        .arg("virtual-paths.relative-depth=2")
        .arg("--config")
        .arg("virtual-paths.inputs.macros='../../macros'")
        .cwd(p.root().join("root/dir/app"))
        .build_command()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(101));
    let raw = std::str::from_utf8(&out.stdout).unwrap();
    let host = p.root().join("root/macros/all.rs");
    let field = format!(r#""file_name":{}"#, serde_json::to_string(&host).unwrap());
    assert!(
        raw.matches(&field).count() >= 80,
        "host spans in deep diagnostic: {}",
        raw.matches(&field).count()
    );
    assert!(!raw.contains(r#""file_name":"/cargo/source/dir/app/../../macros"#));
}

#[cargo_test]
fn relative_mounts_replay_a_bundle_from_a_cold_home() {
    if !supported() {
        return;
    }
    Package::new("locked", "1.0.0")
        .file("src/lib.rs", "pub const VALUE:u32=42;")
        .publish();
    let p=project().no_manifest()
        .file("tree/group/app/Cargo.toml","[workspace]\n[package]\nname='scoped'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nlocked='1'")
        .file("tree/group/app/src/main.rs",r#"fn main(){
            println!("{} {}",include_str!("../../../values/message"),locked::VALUE);
        }"#)
        .file("tree/values/message","answer")
        .file("tree/values/private","unrelated")
        .build();
    let source = p.root().join("tree/group/app");
    let store = p.root().join("provider");
    p.cargo("generate-lockfile").cwd(&source).run();
    let export = || {
        let mut cmd = virtual_cargo(
            &p,
            "vfs --export --bundle --locked --include Cargo.toml --include Cargo.lock --include src",
        );
        cmd.cwd(&source).env("CARGO_STORAGE_DIR", &store).args(&[
            "--config",
            "virtual-paths.relative-depth=2",
            "--config",
            "virtual-paths.inputs.message='../../values/message'",
        ]);
        cmd
    };
    let out = export().exec_with_output().unwrap();
    let id = std::str::from_utf8(&out.stdout).unwrap().trim();
    export().args(&["--publish", "--expect", id]).run();
    std::fs::remove_dir_all(p.root().join("tree")).unwrap();
    let home = p.root().join("cold");
    virtual_cargo(&p, "vfs")
        .env("CARGO_STORAGE_DIR", &store)
        .env("CARGO_HOME", &home)
        .args(&["--replay", id, "--", "run"])
        .with_stdout_data("answer 42\n")
        .run();
    assert!(!home.join("registry/cache").exists());
}

#[cargo_test]
fn nested_target_keeps_the_outer_generation_and_input_bindings() {
    if !supported() {
        return;
    }
    for (name, policy) in [
        ("cached", None),
        ("private", Some("virtual-paths.private-budget=8388608")),
        ("ephemeral", Some("virtual-paths.ephemeral=true")),
    ] {
        check_nested_target(name, policy);
    }
}

fn check_nested_target(name: &str, policy: Option<&str>) {
    let p = project()
        .at(name)
        .file("app/Cargo.toml","[package]\nname='nested'\nversion='1.0.0'\nedition='2024'\n[workspace]")
        .file("app/src/main.rs", r#"
            fn main() {
                println!("{} {}", include_str!("../data"), include_str!("/cargo/dependencies/asset/value"));
            }
        "#)
        .file("app/data", "original")
        .file("asset/value", "captured")
        .build();
    p.cargo("generate-lockfile --manifest-path app/Cargo.toml")
        .run();
    let mut settings = vec![
        "--config",
        "virtual-paths.snapshot=true",
        "--config",
        "virtual-paths.inputs.asset='../asset'",
    ];
    if let Some(policy) = policy {
        settings.extend(["--config", policy]);
    }
    let outer = || {
        let mut c = virtual_cargo(&p, "vfs --manifest-path app/Cargo.toml");
        c.args(&settings).env("ORIGIN", p.root());
        c
    };
    outer()
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
        printf changed > "$ORIGIN/app/data"
        printf changed > "$ORIGIN/asset/value"
        cd /cargo/source
        "$1" run -Zvirtual-paths --target-dir target/alternate --frozen
        "$1" run -Zvirtual-paths --target-dir target/filtered --frozen --config "virtual-paths.commands=['check']"
        cargo=$1
        shift
        "$cargo" run -Zvirtual-paths --target-dir target/explicit --frozen "$@"
    "#,
            "nested",
        ])
        .arg(crate::utils::cargo_exe())
        .args(&settings)
        .with_stdout_data("original captured\noriginal captured\noriginal captured\n")
        .run();
    assert!(p.root().join("app/target/alternate/debug/nested").is_file());
    outer()
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
        cd /cargo/source
        "$1" check -Zvirtual-paths --target-dir other --config "virtual-paths.live.asset='../asset'"
    "#,
            "nested",
        ])
        .arg(crate::utils::cargo_exe())
        .with_status(101)
        .with_stderr_contains("[..]would replace a frozen virtual session[..]")
        .run();
}

#[cargo_test]
fn nested_fixture_under_excluded_target_obeys_the_command_filter() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file(
            "target/tests/fixture/Cargo.toml",
            "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n[workspace]",
        )
        .file(
            "target/tests/fixture/src/main.rs",
            r#"fn main(){println!("{}",env!("CARGO_MANIFEST_DIR"));}"#,
        )
        .build();
    // The snapshot root itself must be a real directory. Reach that
    // directory through a symlinked ancestor in the manifest path.
    let link = p.root().parent().unwrap().join("linked-parent");
    std::os::unix::fs::symlink(p.root().parent().unwrap(), &link).unwrap();
    let link = link.join(p.root().file_name().unwrap());
    for (command, workspace) in [
        ("vfs", p.root()),
        ("vfs --session", p.root()),
        ("vfs", link.clone()),
        ("vfs --session", link),
    ] {
        virtual_cargo(&p, command)
            .args(&["--config", "virtual-paths.snapshot=true", "--manifest-path"])
            .arg(workspace.join("Cargo.toml"))
            .args(&[
                "--",
                "sh",
                "-ec",
                r#"
            cd "$FIXTURE"
            "$1" run -Zvirtual-paths
            "$1" run -Zvirtual-paths --config "virtual-paths.commands=['check']"
        "#,
                "nested",
            ])
            .arg(crate::utils::cargo_exe())
            .env("FIXTURE", p.root().join("target/tests/fixture"))
            .with_stdout_data("/cargo/source\n[ROOT]/foo/target/tests/fixture\n")
            .run();
    }
    // An independent fixture cannot bring back the outer workspace's
    // captured source as a live input, even through a sibling symlink.
    let alias = p.root().parent().unwrap().join("alias");
    std::os::unix::fs::symlink(p.root().join("src"), &alias).unwrap();
    let escape = p.root().join("target/tests/escape");
    std::os::unix::fs::symlink(p.root().join("src"), &escape).unwrap();
    for original in [p.root().join("src"), alias, escape] {
        virtual_cargo(&p, "vfs --config virtual-paths.snapshot=true")
            .args(&[
                "--",
                "sh",
                "-ec",
                r#"
            cd "$FIXTURE"
            "$1" check -Zvirtual-paths --config "virtual-paths.live.original='$ORIGINAL'"
        "#,
                "nested",
            ])
            .arg(crate::utils::cargo_exe())
            .env("FIXTURE", p.root().join("target/tests/fixture"))
            .env("ORIGINAL", original)
            .with_status(101)
            .with_stderr_contains("[..]would replace a frozen virtual input[..]")
            .run();
    }
}

#[cargo_test]
fn frozen_session_caches_compiler_probes_in_the_build_mount() {
    if !supported() {
        return;
    }
    let p = project().file("src/lib.rs", "").build();
    virtual_cargo(&p, "vfs --session --config virtual-paths.snapshot=true")
        .env("CARGO_CACHE_RUSTC_INFO", "1")
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
            "$CARGO" vfs >/dev/null
            test -s /cargo/build/.rustc_info.json
            CARGO_LOG=cargo::util::rustc=debug "$CARGO" vfs >/dev/null
        "#,
        ])
        .with_stderr_contains("[..]rustc info cache hit[..]")
        .with_stderr_does_not_contain("[..]rustc info cache miss[..]")
        .run();
}

#[cargo_test]
fn physical_path_package_ids_select_virtual_workspace_members() {
    if !supported() {
        return;
    }
    let p = project()
        .at("editor #100%")
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['member', 'broken']\nresolver='3'",
        )
        .file(
            "member/Cargo.toml",
            "[package]\nname='editor'\nversion='0.1.0'\nedition='2024'",
        )
        .file("member/src/lib.rs", "pub fn answer() {}")
        .file(
            "broken/Cargo.toml",
            "[package]\nname='broken'\nversion='0.1.0'\nedition='2024'",
        )
        .file(
            "broken/src/lib.rs",
            "compile_error!(\"unselected member\");",
        )
        .build();
    let url = url::Url::from_file_path(p.root().join("member")).unwrap();
    let excluded = url::Url::from_file_path(p.root().join("broken")).unwrap();
    let spec = format!("path+{url}#editor@0.1.0");
    virtual_cargo(&p, "vfs --session")
        .args(&[
            "--",
            "sh",
            "-ec",
            r#""$CARGO" check -p "$1" --lib --offline"#,
            "editor",
            &spec,
        ])
        .run();
    virtual_cargo(&p, "check --workspace")
        .arg("--exclude")
        .arg(format!("path+{excluded}#0.1.0"))
        .run();
    for invalid in [
        format!("path+{url}#editor@0.2.0"),
        format!("git+{url}#editor@0.1.0"),
        spec.replace("/member#", "%2Fmember#"),
    ] {
        virtual_cargo(&p, "check")
            .arg("-p")
            .arg(&invalid)
            .with_status(101)
            .with_stderr_contains("[..]did not match any packages[..]")
            .run();
    }
}

#[cargo_test]
fn physical_root_package_id_keeps_its_inferred_name() {
    if !supported() {
        return;
    }
    let p = project()
        .at("app")
        .file(
            "Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'",
        )
        .file("src/main.rs", r#"fn main(){println!("selected");}"#)
        .build();
    let url = url::Url::from_file_path(p.root()).unwrap();
    // The logical URL ends in "source", but the inferred package is "app".
    for spec in [format!("path+{url}#0.1.0"), format!("{url}#0.1.0")] {
        virtual_cargo(&p, "run")
            .arg("-p")
            .arg(spec)
            .with_stdout_data("selected\n")
            .run();
    }
}

#[cargo_test]
fn physical_file_url_requires_a_kind_when_both_path_and_git_match() {
    if !supported() {
        return;
    }
    for (name, workspace) in [("member", "[workspace]"), ("external", "")] {
        let p = project().at(name).file("src/lib.rs", "").build();
        let dep = cargo_test_support::git::repo(&p.root().join("upstream"))
            .file(
                "Cargo.toml",
                "[package]\nname='upstream'\nversion='1.0.0'\nedition='2024'",
            )
            .file("src/lib.rs", "")
            .build();
        let url = dep.url();
        p.change_file(
            "Cargo.toml",
            &format!(
                r#"
            {workspace}
            [package]
            name = "app"
            version = "1.0.0"
            edition = "2024"
            [dependencies]
            upstream = {{ git = "{url}" }}
            local = {{ package = "upstream", path = "upstream" }}
        "#
            ),
        );
        // Keep the Git package in the selected graph even when Cargo
        // narrows resolution to the upstream workspace member.
        if name == "member" {
            let manifest = p.read_file("upstream/Cargo.toml");
            p.change_file(
                "upstream/Cargo.toml",
                &format!("{manifest}\n[dependencies]\nprevious={{package='upstream',git='{url}'}}"),
            );
        }
        let bare = format!("{url}#upstream@1.0.0");
        p.cargo("check")
            .arg("-p")
            .arg(&bare)
            .with_status(101)
            .with_stderr_contains("[..]is ambiguous[..]")
            .run();
        virtual_cargo(&p, "check")
            .arg("-p")
            .arg(&bare)
            .with_status(101)
            .with_stderr_contains("[..]is ambiguous[..]")
            .run();
        virtual_cargo(&p, "check")
            .arg("-p")
            .arg(format!("path+{bare}"))
            .run();
        // Only the path package sees this dirty edit.
        p.change_file(
            "upstream/src/lib.rs",
            r#"compile_error!("path not selected");"#,
        );
        virtual_cargo(&p, "check")
            .arg("-p")
            .arg(format!("git+{bare}"))
            .run();
    }
}

#[cargo_test]
fn physical_file_url_selects_transitive_nonmember_path_dependency() {
    if !supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nmiddle={path='middle'}")
        .file("src/lib.rs", "compile_error!(\"app not selected\");")
        .file("middle/Cargo.toml", "[package]\nname='middle'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nleaf={path='../leaf'}")
        .file("middle/src/lib.rs", "compile_error!(\"middle not selected\");")
        .file("leaf/Cargo.toml", "[package]\nname='leaf'\nversion='1.0.0'\nedition='2024'")
        .file("leaf/src/lib.rs", "pub fn leaf() {}")
        .build();
    let url = url::Url::from_file_path(p.root().join("leaf")).unwrap();
    virtual_cargo(&p, "check")
        .arg("-p")
        .arg(format!("{url}#1.0.0"))
        .run();
}

#[cargo_test]
fn live_members_discover_changed_paths_and_globs() {
    if !supported() {
        return;
    }
    let member = "[package]\nname='member'\nversion='1.0.0'\nedition='2024'";
    let outside = "[package]\nname='outside'\nversion='1.0.0'\nedition='2024'";
    let p = project()
        .no_manifest()
        .file(
            "app/Cargo.toml",
            "[workspace]\nmembers=['member','dep']\nresolver='3'",
        )
        .file(
            "app/member/Cargo.toml",
            &format!("{member}\n[dependencies]\ndep={{path='../dep'}}"),
        )
        .file("app/member/src/lib.rs", "")
        .file(
            "app/dep/Cargo.toml",
            "[package]\nname='dep'\nversion='1.0.0'\nedition='2024'",
        )
        .file("app/dep/src/lib.rs", "")
        .file("outside/Cargo.toml", outside)
        .file("outside/src/lib.rs", "")
        .build();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check");
        cmd.cwd(p.root().join("app"))
            .env("CARGO_LOG", "cargo::context::virtual_paths=debug");
        cmd
    };
    let fast = "[..]deferred local member loading to the virtual workspace[..]";
    check().with_stderr_contains(fast).run();
    // Even the short discovery pass must process patches from configuration.
    p.change_file(
        "app/.cargo/config.toml",
        "[patch.crates-io]\noutside={path='../outside'}",
    );
    check()
        .with_stderr_contains(fast)
        .with_stderr_contains("[WARNING] [..]outside[..]/cargo/dependencies/outside[..]")
        .run();
    p.change_file("app/.cargo/config.toml", "");
    p.change_file(
        "app/member/Cargo.toml",
        &format!("{member}\n[dependencies]\noutside={{path='../../outside'}}"),
    );
    check()
        .with_stderr_does_not_contain(fast)
        .with_stderr_contains("[CHECKING] outside v1.0.0 (/cargo/dependencies/outside)")
        .run();
    p.change_file(
        "app/member/Cargo.toml",
        &format!("{member}\n[target.'cfg(unix)'.dependencies]\noutside={{path='../../outside'}}"),
    );
    check().with_stderr_does_not_contain(fast).run();
    p.change_file("app/Cargo.toml","[workspace]\nmembers=['member','dep']\nresolver='3'\n[workspace.dependencies]\noutside={path='../outside'}");
    p.change_file(
        "app/member/Cargo.toml",
        &format!("{member}\n[dependencies]\noutside.workspace=true"),
    );
    check().with_stderr_does_not_contain(fast).run();
    p.change_file(
        "app/Cargo.toml",
        "[workspace]\nmembers=['nested/member','dep']\nresolver='3'",
    );
    p.change_file(
        "app/nested/member/Cargo.toml",
        &format!("{member}\n[dependencies]\noutside={{path='../../../outside'}}"),
    );
    p.change_file("app/nested/member/src/lib.rs", "");
    check().with_stderr_does_not_contain(fast).run();
    p.change_file("app/member/Cargo.toml", member);
    p.change_file(
        "app/Cargo.toml",
        "[workspace]\nmembers=['mem*','dep']\nresolver='3'",
    );
    check().with_stderr_does_not_contain(fast).run();
    p.change_file(
        "app/Cargo.toml",
        "[workspace]\nmembers=['member','alias']\nresolver='3'",
    );
    std::os::unix::fs::symlink("dep", p.root().join("app/alias")).unwrap();
    check().with_stderr_does_not_contain(fast).run();
}

#[cargo_test]
fn live_members_discover_inherited_nested_paths() {
    if !supported() {
        return;
    }
    let root = "[workspace]\nmembers=['crates/app','crates/vendor/dep']\nresolver='3'\n[workspace.dependencies]";
    let local = format!("{root}\ndep={{path='crates/vendor/dep'}}");
    let app = "[package]\nname='app'\nversion='1.0.0'\nedition='2024'";
    let target = "[target.'cfg(unix)'.dependencies]";
    let p = project()
        .no_manifest()
        .file("ws/Cargo.toml", &local)
        .file(
            "ws/crates/app/Cargo.toml",
            &format!("{app}\n{target}\ndep.workspace=true"),
        )
        .file("ws/crates/app/src/lib.rs", "pub use dep::VALUE;")
        .file(
            "ws/crates/vendor/dep/Cargo.toml",
            "[package]\nname='dep'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "ws/crates/vendor/dep/src/lib.rs",
            "pub const VALUE: u32 = 1;",
        )
        .file(
            "outside/Cargo.toml",
            "[package]\nname='dep'\nversion='2.0.0'\nedition='2024'",
        )
        .file("outside/src/lib.rs", "pub const VALUE: u32 = 2;")
        .build();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check -p app");
        cmd.cwd(p.root().join("ws"))
            .env("CARGO_LOG", "cargo::context::virtual_paths=debug");
        cmd
    };
    let fast = "[..]deferred local member loading to the virtual workspace[..]";
    check().with_stderr_contains(fast).run();

    // An invalid default must be diagnosed before the missing external patch.
    p.change_file(
        "ws/Cargo.toml",
        &format!(
            "{}\n[patch.crates-io]\nmissing={{path='../missing'}}",
            local.replace(
                "[workspace]",
                "[workspace]\ndefault-members=['crates/typo']"
            )
        ),
    );
    check()
        .with_status(101)
        .with_stderr_does_not_contain(fast)
        .with_stderr_contains("[..]`[ROOT]/foo/ws/crates/typo` is listed in default-members[..]")
        .with_stderr_does_not_contain("[..]missing/Cargo.toml[..]")
        .run();

    // The member did not change. Its inherited path now needs another mount.
    p.change_file(
        "ws/Cargo.toml",
        &format!("{root}\ndep={{path='../outside'}}"),
    );
    p.change_file("ws/crates/app/src/lib.rs", "const _: u32 = dep::VALUE - 2;");
    check()
        .with_stderr_does_not_contain(fast)
        .with_stderr_contains("[CHECKING] dep v2.0.0 (/cargo/dependencies/outside)")
        .run();

    // A direct target-specific path is relative to the member instead.
    p.change_file("ws/Cargo.toml", &local);
    p.change_file(
        "ws/crates/app/Cargo.toml",
        &format!("{app}\n{target}\ndep={{path='../../../outside'}}"),
    );
    check().with_stderr_does_not_contain(fast).run();
}

#[cargo_test]
fn live_members_errors_refer_to_the_checkout() {
    if !supported() {
        return;
    }
    let member = "[package]\nname='member'\nversion='1.0.0'\nedition='2024'";
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['member']\nresolver='3'",
        )
        .file("member/Cargo.toml", member)
        .build();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check");
        cmd.env("CARGO_LOG", "cargo::context::virtual_paths=debug")
            .with_stderr_contains("[..]deferred local member loading to the virtual workspace[..]");
        cmd
    };
    let fails = || {
        let mut cmd = check();
        cmd.with_status(101)
            .with_stderr_does_not_contain("[..]/cargo/source[..]");
        cmd
    };
    fails()
        .with_stderr_contains("[..]failed to parse manifest at `[ROOT]/foo/member/Cargo.toml`")
        .with_stderr_contains("[..]no targets specified in the manifest[..]")
        .run();
    p.change_file("member/src/lib.rs", "");
    p.change_file(
        "member/Cargo.toml",
        &format!("{member}\n[features]\nx=['missing/feat']"),
    );
    fails()
        .with_stderr_contains("[..]--> member/Cargo.toml:[..]")
        .run();
    p.change_file(
        "member/Cargo.toml",
        &format!("{member}\n[profile.dev]\ndebug=false"),
    );
    check()
        .with_stderr_contains("[..]package:   [ROOT]/foo/member/Cargo.toml")
        .with_stderr_contains("[..]workspace: [ROOT]/foo/Cargo.toml")
        .with_stderr_does_not_contain("[..]package:   /cargo/source[..]")
        .with_stderr_does_not_contain("[..]workspace: /cargo/source[..]")
        .run();
    p.change_file("member/src/main.rs", "fn main() {}");
    p.change_file("member/Cargo.toml", &format!("{member}\nunused=1\n[[bin]]\nname='a'\npath='src/main.rs'\n[[bin]]\nname='b'\npath='src/main.rs'"));
    check()
        .arg("-Zroot-dir=.")
        .with_stderr_contains("[WARNING] member/Cargo.toml: unused manifest key: package.unused")
        .with_stderr_contains("[..]file `[ROOT]/foo/member/src/main.rs` found to be present in multiple build targets:")
        .run();
    // The inner Cargo reports target-table warnings at the checkout path.
    p.change_file(
        "member/Cargo.toml",
        &format!("{member}\n[target.'cfg(true = \"yes\")'.dependencies]"),
    );
    check()
        .with_stderr_contains("[..][[ROOT]/foo/member/Cargo.toml] future-incompatibility: [..]")
        .run();
    p.change_file("member/Cargo.toml", member);
    fails()
        .args(&["-p", "typo*"])
        .with_stderr_contains("[..]not found in workspace `[ROOT]/foo`")
        .run();
    p.change_file(
        "Cargo.toml",
        "[workspace]\nmembers=['member']\nresolver='3'\ndefault-members=['../outside']",
    );
    virtual_cargo(&p, "check")
        .with_status(101)
        .with_stderr_contains("[..]`[ROOT]/foo/../outside` is listed in default-members[..]")
        .with_stderr_does_not_contain("[..]/cargo/source[..]")
        .run();
    p.change_file("Cargo.toml", "[workspace]\nmembers=['m*']\nresolver='3'");
    p.change_file(
        "member/Cargo.toml",
        &format!("{member}\n[profile.dev]\ndebug=false"),
    );
    let output = virtual_cargo(&p, "check").run();
    assert_eq!(
        String::from_utf8_lossy(&output.stderr)
            .matches("profiles for the non root package")
            .count(),
        1
    );
    p.change_file("member/Cargo.toml", member);
    p.change_file("other/Cargo.toml", member);
    p.change_file("other/src/lib.rs", "");
    p.change_file(
        "Cargo.toml",
        "[workspace]\nmembers=['member','other']\nresolver='3'",
    );
    fails()
        .with_stderr_contains("[..]two packages named `member`[..]")
        .with_stderr_contains("[..]- [ROOT]/foo/member/Cargo.toml")
        .with_stderr_contains("[..]- [ROOT]/foo/other/Cargo.toml")
        .run();
    p.change_file(
        "Cargo.toml",
        "[workspace]\nmembers=['member']\nresolver='3'\ndefault-members=['other']",
    );
    virtual_cargo(&p, "check")
        .with_status(101)
        .with_stderr_contains("[..]`[ROOT]/foo/other` is listed in default-members[..]")
        .with_stderr_contains("for workspace at `[ROOT]/foo/Cargo.toml`.")
        .with_stderr_does_not_contain("[..]/cargo/source[..]")
        .run();
}

#[cargo_test]
fn live_members_nested_syntax_error() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['member']\nresolver='3'",
        )
        .file(
            "member/Cargo.toml",
            "[package]\nname='member'\nversion='1.0.0'\nedition='2024'",
        )
        .file("member/src/lib.rs", "")
        .build();
    virtual_cargo(&p,"vfs")
        .args(&["--","sh","-c",r#"echo '[invalid' > member/Cargo.toml && exec "$1" check -Zvirtual-paths --config "virtual-paths.commands=['build']""#,"nested"])
        .arg(crate::utils::cargo_exe())
        .with_status(101)
        .with_stderr_contains("[..]--> member/Cargo.toml:1:[..]")
        .run();
    p.change_file(
        "member/Cargo.toml",
        "[package]\nname='member'\nversion='1.0.0'\nedition='2024'",
    );
    virtual_cargo(&p, "vfs")
        .args(&[
            "--",
            "sh",
            "-c",
            r#"cd member && echo '[invalid' > Cargo.toml && exec "$1" check -Zvirtual-paths"#,
            "nested",
        ])
        .arg(crate::utils::cargo_exe())
        .with_status(101)
        .with_stderr_contains("[..]--> Cargo.toml:1:[..]")
        .run();
}

#[cargo_test]
fn live_members_validation_uses_checkout_paths() {
    if !supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", "[workspace]\nmembers=[]\nresolver='3'")
        .file(
            "other/Cargo.toml",
            "[package]\nname='other'\nversion='1.0.0'\nedition='2024'",
        )
        .file("other/src/lib.rs", "")
        .build();
    virtual_cargo(&p, "vfs")
        .args(&[
            "--",
            "sh",
            "-c",
            r#"cd other && exec "$1" check -Zvirtual-paths"#,
            "nested",
        ])
        .arg(crate::utils::cargo_exe())
        .with_status(101)
        .with_stderr_contains("[..]current:   [ROOT]/foo/other/Cargo.toml")
        .with_stderr_contains("[..]workspace: [ROOT]/foo/Cargo.toml")
        .with_stderr_does_not_contain("[..]/cargo/source[..]")
        .run();
    p.change_file(
        "Cargo.toml",
        "[workspace]\nmembers=['missing']\nresolver='3'",
    );
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains("[..]failed to read `[ROOT]/foo/missing/Cargo.toml`")
        .with_stderr_does_not_contain("[..]/cargo/source[..]")
        .run();
}

#[cargo_test]
fn live_members_parent_errors_keep_the_reference() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['../missing']\nresolver='3'",
        )
        .build();
    for name in ["missing", "build"] {
        p.change_file(
            "Cargo.toml",
            &format!("[workspace]\nmembers=['../{name}']\nresolver='3'"),
        );
        virtual_cargo(&p, "check --config virtual-paths.discover=false")
            .with_status(101)
            .with_stderr_contains(&format!(
                "[..]failed to load manifest for workspace member `../{name}` in the virtual workspace"
            ))
            .with_stderr_contains("[..]referenced by workspace at `[ROOT]/foo/Cargo.toml`")
            .with_stderr_contains(&format!(
                "[..]failed to read `../{name}/Cargo.toml` in the virtual workspace"
            ))
            .with_stderr_does_not_contain("[..]/cargo/[..]")
            .run();
    }
    p.change_file(
        "Cargo.toml",
        "[workspace]\nmembers=[]\nresolver='3'\ndefault-members=['../missing']",
    );
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains(
            "[..]`../missing` in the virtual workspace is listed in default-members[..]",
        )
        .with_stderr_does_not_contain("[..]/cargo/source[..]")
        .run();
}

#[cargo_test]
fn live_members_invalid_manifests_use_checkout_paths() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['member']\nresolver='3'",
        )
        .file("member/Cargo.toml", "")
        .file("member/src/lib.rs", "")
        .file(
            "other/Cargo.toml",
            "[package]\nname='other'\nversion='1.0.0'\nedition='2024'\nworkspace='.'",
        )
        .file("other/src/lib.rs", "")
        .build();
    let fails = || {
        let mut cmd = virtual_cargo(&p, "check --config virtual-paths.discover=false");
        cmd.with_status(101)
            .with_stderr_does_not_contain("[..]/cargo/source[..]");
        cmd
    };
    std::fs::write(p.root().join("member/Cargo.toml"), [0xff]).unwrap();
    fails()
        .with_stderr_contains("[..]path at `[ROOT]/foo/member/Cargo.toml` was not valid utf-8")
        .run();

    let package = "[package]\nname='member'\nversion='1.0.0'\nedition='2024'";
    p.change_file("member/Cargo.toml", &format!("{package}\n[workspace]"));
    fails()
        .with_stderr_contains("[..]multiple workspace roots found in the same workspace:")
        .with_stderr_contains("[..]  [ROOT]/foo/member")
        .run();

    p.change_file(
        "member/Cargo.toml",
        &format!("{package}\nworkspace='../other'"),
    );
    fails()
        .with_stderr_contains(
            "[..]package `[ROOT]/foo/member/Cargo.toml` is a member of the wrong workspace",
        )
        .with_stderr_contains("actual:   [ROOT]/foo/other/Cargo.toml")
        .run();

    p.change_file(
        "member/Cargo.toml",
        &format!("{package}\nworkspace='../other'\ndescription.workspace=true"),
    );
    fails()
        .with_stderr_contains(
            "[..]root of a workspace inferred but wasn't a root: [ROOT]/foo/other/Cargo.toml",
        )
        .run();
}

#[cargo_test]
fn live_members_common_root_errors() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "app/Cargo.toml",
            "[workspace]\nmembers=['../lib']\nresolver='3'",
        )
        .no_manifest()
        .build();
    let check = || {
        let mut cmd = virtual_cargo(
            &p,
            "check -Zroot-dir=.. --config virtual-paths.discover=false",
        );
        cmd.cwd(p.root().join("app"))
            .with_status(101)
            .with_stderr_does_not_contain("[..]/cargo/source[..]");
        cmd
    };
    check()
        .with_stderr_contains("[..]failed to load manifest for workspace member `[ROOT]/foo/lib`")
        .with_stderr_contains("[..]failed to read `[ROOT]/foo/lib/Cargo.toml`")
        .run();
    // A separately declared input may occupy the same sibling alias.
    p.change_file("lib/data", "content");
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .cwd(p.root().join("app"))
        .args(&["--config", "virtual-paths.inputs.lib='../lib'"])
        .with_status(101)
        .with_stderr_contains("[..]failed to load manifest for workspace member `[ROOT]/foo/lib`")
        .with_stderr_contains("[..]failed to read `[ROOT]/foo/lib/Cargo.toml`")
        .run();
    p.change_file("lib/Cargo.toml", "");
    std::fs::write(p.root().join("lib/Cargo.toml"), [0xff]).unwrap();
    check()
        .with_stderr_contains("[..]path at `[ROOT]/foo/lib/Cargo.toml` was not valid utf-8")
        .run();
    p.change_file(
        "app/Cargo.toml",
        "[workspace]\nmembers=[]\nresolver='3'\ndefault-members=['../lib']",
    );
    check()
        .with_stderr_contains("[..]`[ROOT]/foo/lib` is listed in default-members[..]")
        .run();
    p.change_file("app/src/lib.rs", "");
    p.change_file("app/Cargo.toml","[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[workspace]\n[dependencies]\nlib={path='../lib'}");
    p.change_file(
        "lib/Cargo.toml",
        "[package]\nname='lib'\nversion='1.0.0'\nedition='2024'",
    );
    p.change_file("lib/src/lib.rs", "");
    p.change_file("Cargo.toml", "[invalid");
    check()
        .with_stderr_contains("[..]package manifest: `[ROOT]/foo/lib/Cargo.toml`")
        .with_stderr_contains("[..]invalid potential workspace manifest: `[ROOT]/foo/Cargo.toml`")
        .run();
}

#[cargo_test]
fn live_members_workspace_pointer_keeps_unmapped_reference() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['member']\nresolver='3'",
        )
        .file("member/Cargo.toml", "")
        .file("member/src/lib.rs", "")
        .build();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check --config virtual-paths.discover=false");
        cmd.with_status(101)
            .with_stderr_does_not_contain("[..]/cargo/[..]")
            .with_stderr_does_not_contain("[..][ROOT]/foo/target/Cargo.toml[..]");
        cmd
    };
    for name in ["outside", "build"] {
        let member = format!(
            "[package]\nname='member'\nversion='1.0.0'\nedition='2024'\nworkspace='../../{name}'"
        );
        p.change_file("member/Cargo.toml", &member);
        check()
            .with_stderr_contains("expected: [ROOT]/foo/Cargo.toml")
            .with_stderr_contains(format!("actual:   ../../{name}/Cargo.toml in the virtual workspace (from `[ROOT]/foo/member/Cargo.toml`)"))
            .run();
        p.change_file(
            "member/Cargo.toml",
            &format!("{member}\ndescription.workspace=true"),
        );
        check()
            .with_stderr_contains(format!(
                "[..]failed to read `../../{name}/Cargo.toml` in the virtual workspace (from `[ROOT]/foo/member/Cargo.toml`)"
            ))
            .run();
    }
}

#[cargo_test]
fn live_members_ancestor_workspace_pointer() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "app/sub/Cargo.toml",
            "[workspace]\nmembers=['../../member/nested']\nresolver='3'",
        )
        .file(
            "member/Cargo.toml",
            "[package]\nname='parent'\nversion='1.0.0'\nedition='2024'\nworkspace='../../outside'",
        )
        .file("member/src/lib.rs", "")
        .file("member/nested/Cargo.toml", "")
        .file("member/nested/src/lib.rs", "")
        .build();
    let check = || {
        let mut cmd = virtual_cargo(
            &p,
            "check -Zroot-dir=../.. --config virtual-paths.discover=false",
        );
        cmd.cwd(p.root().join("app/sub")).with_status(101);
        cmd
    };
    let nested = "[package]\nname='nested'\nversion='1.0.0'\nedition='2024'";
    p.change_file("member/nested/Cargo.toml", nested);
    check()
        .with_stderr_contains("actual:   ../../outside/Cargo.toml in the virtual workspace (from `[ROOT]/foo/member/Cargo.toml`)")
        .run();
    p.change_file(
        "member/nested/Cargo.toml",
        &format!("{nested}\ndescription.workspace=true"),
    );
    check()
        .with_stderr_contains(
            "[..]failed to read `../../outside/Cargo.toml` in the virtual workspace (from `[ROOT]/foo/member/Cargo.toml`)",
        )
        .run();
}

#[cargo_test]
fn live_members_unmapped_dependencies_are_rejected_before_loading() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['member']\nresolver='3'",
        )
        .file("member/Cargo.toml", "")
        .file("member/src/lib.rs", "")
        .build();
    for name in ["outside", "build"] {
        p.change_file("member/Cargo.toml",&format!("[package]\nname='member'\nversion='1.0.0'\nedition='2024'\n[dependencies]\ndep={{path='../../{name}'}}"));
        virtual_cargo(&p, "check --config virtual-paths.discover=false")
            .with_status(101)
            .with_stderr_contains(format!(
                "[..]path dependency ../../{name} leaves the virtual sources[..]"
            ))
            .run();
    }
}

#[cargo_test]
fn live_members_git_pointer_uses_the_checkout() {
    if !supported() {
        return;
    }
    let p = project().file("src/lib.rs", "").build();
    let dep = cargo_test_support::git::repo(&p.root().join("upstream"))
        .file(
            "Cargo.toml",
            "[package]\nname='upstream'\nversion='1.0.0'\nedition='2024'\nworkspace='missing'\ndescription.workspace=true",
        )
        .file("src/lib.rs", "")
        .build();
    p.change_file(
        "Cargo.toml",
        &format!(
            "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nupstream={{git='{}'}}",
            dep.url()
        ),
    );
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains(
            "[..]failed to read `[ROOT]/home/.cargo/git/checkouts/[..]/missing/Cargo.toml`",
        )
        .with_stderr_does_not_contain("[..]in the virtual workspace[..]")
        .run();
}

#[cargo_test]
fn live_members_output_manifest_keeps_the_reference() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['../build']\nresolver='3'",
        )
        .file("target/Cargo.toml", "[invalid")
        .file("target/src/lib.rs", "")
        .build();
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains("[..]virtual workspace: ../build/Cargo.toml:1:[..]")
        .run();
    p.change_file("target/Cargo.toml", "");
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains(
            "[..]failed to parse manifest at `../build/Cargo.toml` in the virtual workspace",
        )
        .run();
    p.change_file(
        "target/Cargo.toml",
        "[package]\nname='outside'\nversion='1.0.0'\nedition='2024'",
    );
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains(
            "[..]workspace member `../build/Cargo.toml` in the virtual workspace is not hierarchically below[..]",
        )
        .run();
}

#[cargo_test]
fn live_members_output_feature_error() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['../build']\nresolver='3'",
        )
        .file(
            "target/Cargo.toml",
            "[package]\nname='outside'\nversion='1.0.0'\nedition='2024'\n[features]\nx=['missing/feat']",
        )
        .file("target/src/lib.rs", "")
        .build();
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains("[..]--> virtual workspace: ../build/Cargo.toml:6:[..]")
        .with_stderr_does_not_contain("[..]target/Cargo.toml[..]")
        .run();
}

#[cargo_test]
fn live_members_output_warnings() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['../build']\nresolver='3'",
        )
        .file(
            "target/Cargo.toml",
            r#"[package]
name='outside'
version='1.0.0'
edition='2024'
workspace='../source'
unused=1
[profile.dev]
debug=false
[target.'cfg(true = "yes")'.dependencies]
[[bin]]
name='a'
path='src/main.rs'
[[bin]]
name='b'
path='src/main.rs'
"#,
        )
        .file("target/src/main.rs", "fn main() {}")
        .build();
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_stderr_contains("[..]package:   ../build/Cargo.toml in the virtual workspace")
        .with_stderr_contains("[..]workspace: [ROOT]/foo/Cargo.toml")
        .with_stderr_contains("[WARNING] virtual workspace: ../build/Cargo.toml: unused manifest key: package.unused")
        .with_stderr_contains("[..][virtual workspace: ../build/Cargo.toml] future-incompatibility: [..]")
        .with_stderr_contains("[..]file `../build/src/main.rs` in the virtual workspace found to be present in multiple build targets:")
        .with_stderr_does_not_contain("[..]target/Cargo.toml[..]")
        .run();
}

#[cargo_test]
fn live_members_output_ancestor_keeps_the_reference() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['../build/nested']\nresolver='3'",
        )
        .file("target/Cargo.toml", "[invalid")
        .file(
            "target/nested/Cargo.toml",
            "[package]\nname='nested'\nversion='1.0.0'\nedition='2024'",
        )
        .file("target/nested/src/lib.rs", "")
        .build();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check --config virtual-paths.discover=false");
        cmd.with_status(101)
            .with_stderr_does_not_contain("[..]target/[..]");
        cmd
    };
    check()
        .with_stderr_contains("[..]virtual workspace: ../build/Cargo.toml:1:[..]")
        .with_stderr_contains("[..]package manifest: `../build/nested/Cargo.toml` in the virtual workspace")
        .with_stderr_contains("[..]invalid potential workspace manifest: `../build/Cargo.toml` in the virtual workspace")
        .run();
    p.change_file(
        "target/Cargo.toml",
        "[workspace]\nmembers=['nested']\nresolver='3'",
    );
    check()
        .with_stderr_contains("actual:   ../build/Cargo.toml in the virtual workspace")
        .run();
    p.change_file(
        "target/nested/Cargo.toml",
        "[package]\nname='nested'\nversion='1.0.0'\nedition='2024'\ndescription.workspace=true",
    );
    p.change_file("target/Cargo.toml", "[invalid");
    check()
        .with_stderr_contains("[..]virtual workspace: ../build/Cargo.toml:1:[..]")
        .run();
    p.change_file("target/nested/Cargo.toml", "[package]\nname='nested'\nversion='1.0.0'\nedition='2024'\nworkspace='..'\ndescription.workspace=true");
    check()
        .with_stderr_contains("[..]virtual workspace: ../build/Cargo.toml:1:[..]")
        .run();
}

#[cargo_test]
fn live_members_selected_root_is_checked_before_mounting() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\nworkspace='../build'",
        )
        .file("src/lib.rs", "")
        .file("target/Cargo.toml", "[workspace]\nmembers=[]\nresolver='3'")
        .build();
    // The selected package and root are located before the deferred
    // membership walk. An output mount cannot stand in for a host sibling.
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains("[..]failed to read `[ROOT]/build/Cargo.toml`")
        .run();
    p.change_file(
        "../build/Cargo.toml",
        "[workspace]\nmembers=[]\nresolver='3'",
    );
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .with_status(101)
        .with_stderr_contains(
            "[..]requires a source directory containing the workspace and selected package",
        )
        .run();
    virtual_cargo(
        &p,
        "check -Zroot-dir=.. --config virtual-paths.discover=false",
    )
    .with_status(101)
    .with_stderr_contains("workspace: [ROOT]/build/Cargo.toml")
    .with_stderr_does_not_contain("[..]target/Cargo.toml[..]")
    .run();
}

#[cfg(target_arch = "x86_64")]
#[cargo_test]
fn virtual_layout_adopts_matching_output_policy() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() {
                println!("{} {}", env!("CARGO_TARGET_DIR"), std::env::var("CARGO_TARGET_DIR").unwrap());
            }"#,
        )
        .build();
    let target = cargo_test_support::paths::root().join("artifacts");
    let nested = || {
        let mut cmd = virtual_cargo(&p, "vfs -Zbuild-cache");
        cmd.env("CARGO_VIRTUAL_PATHS_OUTPUT_ENV", "true")
            .env("CARGO_TARGET_DIR", &target)
            .arg("--")
            .arg(crate::utils::cargo_exe())
            .args(&["run", "-Zvirtual-paths", "-Zbuild-cache"]);
        cmd
    };
    for flags in [&[][..], &["--config", "virtual-paths.output-env=true"]] {
        nested()
            .args(flags)
            .with_stdout_data("/cargo/build [ROOT]/artifacts\n")
            .run();
    }
    for flags in [
        ["--target-dir", "other"],
        ["--config", "virtual-paths.output-env=false"],
    ] {
        nested()
            .args(&flags)
            .with_status(101)
            .with_stderr_contains("[..]virtual-paths.output-env requires a fixed layout[..]")
            .run();
    }
}

#[cargo_test]
fn session_respects_explicit_output_opt_out() {
    if !supported() {
        return;
    }
    let p = project().file("src/lib.rs", "").build();
    let nested = || {
        let mut cmd = virtual_cargo(&p, "vfs --session --config virtual-paths.output-env=true");
        cmd.arg("--")
            .arg(crate::utils::cargo_exe())
            .args(&["check", "-Zvirtual-paths"]);
        cmd
    };
    nested().run();
    nested()
        .args(&["--config", "virtual-paths.output-env=false"])
        .with_status(101)
        .with_stderr_contains("[..]virtual-paths.output-env requires a fixed layout[..]")
        .run();
}

#[cargo_test]
fn virtual_output_opt_out_preserves_frozen_inputs() {
    if !supported() {
        return;
    }
    let p = project()
        .file(".cargo/config.toml", "[virtual-paths]\nsnapshot=true\n")
        .file("src/lib.rs", "")
        .build();
    p.cargo("generate-lockfile").run();
    for outer in [true, false] {
        let mut cmd = virtual_cargo(&p, "vfs");
        let flags = &["--config", "virtual-paths.output-env=false"];
        if outer {
            cmd.args(flags);
        }
        cmd.arg("--").arg(crate::utils::cargo_exe()).args(&[
            "check",
            "--frozen",
            "-Zvirtual-paths",
        ]);
        if !outer {
            cmd.args(flags);
        }
        cmd.run();
    }
}

#[cargo_test]
fn nested_output_mapping_preserves_frozen_inputs() {
    if !supported() {
        return;
    }
    let p = project()
        .file("data", "captured")
        .file(
            "src/main.rs",
            r#"fn main() {
                println!("{} {}", include_str!("../data"), env!("CARGO_TARGET_DIR"));
            }"#,
        )
        .build();
    p.cargo("generate-lockfile").run();
    virtual_cargo(&p, "vfs --config virtual-paths.snapshot=true")
        .env("ORIGIN", p.root())
        .env("OTHER_TARGET", cargo_test_support::paths::root().join("other"))
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"printf changed > "$ORIGIN/data"
            CARGO_TARGET_DIR="$OTHER_TARGET" "$1" run --frozen -Zvirtual-paths --config virtual-paths.output-env=true"#,
            "nested",
        ])
        .arg(crate::utils::cargo_exe())
        .with_stdout_data("captured /cargo/build\n")
        .run();
    assert_eq!(p.read_file("data"), "changed");
}

#[cargo_test]
fn nested_script_observes_exact_output_directories() {
    if !supported() {
        return;
    }
    // Relocating a guard can corrupt a derived value without leaving
    // an absolute path for the output scanner to find.
    let p = project()
        .file(
            "build.rs",
            r#"
            fn main() {
                let guard = std::env::vars_os().find(|(key, _)|
                    key.to_string_lossy().starts_with("__CARGO_VIRTUAL_ACTIVE")
                ).unwrap().1;
                let dest = std::env::split_paths(&guard)
                    .find(|dir| dir.ends_with("debug")).unwrap();
                let label = dest.parent().unwrap().file_name().unwrap();
                println!("cargo::rustc-env=VALUE={}", label.to_str().unwrap());
            }
            "#,
        )
        .file("src/main.rs", r#"fn main(){println!("{}",env!("VALUE"));}"#)
        .build();
    for dest in ["alpha", "beta"] {
        p.cargo("run -Zbuild-cache")
            .masquerade_as_nightly_cargo(&["build-cache"])
            .env("__CARGO_VIRTUAL_ACTIVE_OUTPUTS", "/ancestor")
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .arg("--target-dir")
            .arg(cargo_test_support::paths::root().join(dest))
            .with_stdout_data(&format!("{dest}\n"))
            .run();
    }
}

#[cargo_test]
fn nested_build_script_takes_a_separate_turn() {
    if !supported() {
        return;
    }
    // A plain descendant of a virtual command inherits its output guard.
    // Let its script start Cargo on the same package with a separate target.
    let p = project()
        .file(
            "build.rs",
            r#"
            use std::time::{Duration, Instant};
            fn main() {
                if std::env::var("OUT_DIR").unwrap().contains("/other/") {
                    return;
                }
                let mut child = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .args(["check", "-Zbuild-cache", "--target-dir", "other"])
                    .spawn().unwrap();
                let start = Instant::now();
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        assert!(status.success());
                        break;
                    }
                    if start.elapsed() >= Duration::from_secs(20) {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("nested Cargo is waiting for its own build script");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            "#,
        )
        .file("src/lib.rs", "")
        .build();
    // -vv forwards the inner Cargo's stderr from the build script.
    // Finishing before the timeout isn't sufficient. A recursive worker
    // can always run locally when the parent's turn is busy.
    let output = p
        .cargo("check -vv -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("__CARGO_VIRTUAL_ACTIVE_OUTPUTS", "/ancestor")
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::lease=debug",
        )
        .exec_with_output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("acquired a build script turn").count(),
        2,
        "{stderr}"
    );
}

#[cfg(target_arch = "x86_64")]
#[cargo_test]
fn virtual_layout_reuses_scripts_for_identical_output_guards() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "build.rs",
            r#"fn main(){println!("cargo::rerun-if-changed=build.rs");}"#,
        )
        .file("src/lib.rs", "")
        .build();
    let build = |name: &str, inherited: bool| {
        let mut cmd = virtual_cargo(&p, "build -Zbuild-cache");
        cmd.env("CARGO_LOG", "cargo::shared_storage::build_cache=debug")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR");
        let target = cargo_test_support::paths::root().join(name);
        if inherited {
            cmd.env("CARGO_VIRTUAL_PATHS_OUTPUT_ENV", "true")
                .env("CARGO_TARGET_DIR", target);
        } else {
            cmd.arg("--target-dir").arg(target);
        }
        cmd
    };
    build("inherited", true).run();
    // Matching output settings share the script even if the target
    // was selected differently. Different guards need separate runs.
    build("explicit-matching", false)
        .args(&["--config", "virtual-paths.output-env=true"])
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .run();
    build("explicit", false)
        .with_stderr_contains("[..]script_hits=0 script_misses=1[..]")
        .run();
    build("explicit-again", false)
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .run();
    build("inherited-again", true)
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .run();
}

#[cfg(target_arch = "x86_64")]
#[cargo_test]
fn virtual_layout_only_maps_selected_open_outputs() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "build.rs",
            r#"fn main() {
                println!("cargo::rerun-if-env-changed=CARGO_TARGET_DIR");
                println!("cargo::rustc-env=SCRIPT_TARGET={}", std::env::var("CARGO_TARGET_DIR").unwrap());
            }"#,
        )
        .file(
            "src/main.rs",
            r#"fn main() {
                assert_eq!(env!("CARGO_TARGET_DIR"), env!("SCRIPT_TARGET"));
                println!("{} {}", env!("SCRIPT_TARGET"), std::env::var("CARGO_TARGET_DIR").unwrap());
            }"#,
        )
        .build();
    let target = cargo_test_support::paths::root().join("artifacts");
    let command = || {
        let mut cmd = virtual_cargo(&p, "run -Zbuild-cache");
        cmd.env("CARGO_TARGET_DIR", &target);
        cmd
    };
    let host = "[ROOT]/artifacts [ROOT]/artifacts\n";
    let mapped = "/cargo/build [ROOT]/artifacts\n";
    command()
        .env("CARGO_VIRTUAL_PATHS_OUTPUT_ENV", "true")
        .with_stdout_data(mapped)
        .run();
    command()
        .env("CARGO_VIRTUAL_PATHS_OUTPUT_ENV", "false")
        .with_stdout_data(host)
        .run();
    command()
        .env("CARGO_VIRTUAL_PATHS_OUTPUT_ENV", "true")
        .with_stdout_data(mapped)
        .run();
    command().with_stdout_data(host).run();
    command()
        .args(&["--config", "virtual-paths.snapshot=true"])
        .with_stdout_data(host)
        .run();
    command()
        .args(&["--config", "virtual-paths.runtime='host'"])
        .with_stdout_data(host)
        .run();
    command()
        .env("CARGO_VIRTUAL_PATHS_OUTPUT_ENV", "true")
        .args(&["--config", "virtual-paths.root='/custom'"])
        .with_stdout_data("/custom/build [ROOT]/artifacts\n")
        .run();
    // Without mapping, a script's nested virtual build keeps its usual
    // freedom to select a different output directory.
    p.change_file(
        "build.rs",
        r#"fn main() {
            assert!(std::env::var_os("__CARGO_VIRTUAL_ACTIVE_OUTPUTS").is_none());
            println!("cargo::rustc-env=SCRIPT_TARGET={}", std::env::var("CARGO_TARGET_DIR").unwrap());
        }"#,
    );
    command()
        .arg("--target-dir")
        .arg(cargo_test_support::paths::root().join("other"))
        .with_stdout_data(host)
        .run();
}

#[cargo_test]
fn virtual_script_output_environment() {
    if !supported() {
        return;
    }
    let p=project()
        .file("build.rs",r#"
            fn main(){
                for key in ["CARGO_TARGET_DIR","CARGO_BUILD_TARGET_DIR","CARGO_BUILD_BUILD_DIR"] {
                    println!("cargo::rerun-if-env-changed={key}");
                    println!("cargo::rustc-env=SCRIPT_{key}={}",std::env::var(key).unwrap());
                }
            }
        "#)
        .file("src/main.rs",r#"
            fn main(){
                assert_eq!(env!("CARGO_TARGET_DIR"),env!("SCRIPT_CARGO_TARGET_DIR"));
                println!("{} {} {}",env!("SCRIPT_CARGO_TARGET_DIR"),env!("SCRIPT_CARGO_BUILD_TARGET_DIR"),env!("SCRIPT_CARGO_BUILD_BUILD_DIR"));
            }
        "#).build();
    let run = |name: &str| {
        let mut cmd = virtual_cargo(&p, "run -Zbuild-cache");
        let root = cargo_test_support::paths::root().join(name);
        cmd.args(&[
            "--config",
            "virtual-paths.output-env=true",
            "--config",
            "virtual-paths.root='/custom-output'",
        ])
        .env("CARGO_TARGET_DIR", root.join("final"))
        .env("CARGO_BUILD_TARGET_DIR", root.join("final"))
        .env("CARGO_BUILD_BUILD_DIR", root.join("intermediate"))
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    let expected = "/custom-output/target /custom-output/target /custom-output/build\n";
    run("a").with_stdout_data(expected).run();
    run("b")
        .with_stdout_data(expected)
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .run();
    run("b")
        .arg("--target-dir")
        .arg(cargo_test_support::paths::root().join("override"))
        .with_stdout_data("[ROOT]/b/final [ROOT]/b/final /custom-output/build\n")
        .run();
    p.change_file(
        ".cargo/config.toml",
        "[env]\nCARGO_TARGET_DIR = { value='literal', force=true }",
    );
    run("b")
        .with_stdout_data("literal /custom-output/target /custom-output/build\n")
        .run();
}

#[cargo_test]
fn virtual_output_parent_uses_the_mounted_layout() {
    if !supported() {
        return;
    }
    let p = project()
        .file("probe", "workspace")
        .file(
            "nested/Cargo.toml",
            "[workspace]\n[package]\nname='inner'\nversion='0.1.0'\nedition='2024'",
        )
        .file(
            "nested/build.rs",
            r#"
            fn main() {
                let target = std::path::PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
                let value = std::fs::read_to_string(target.join("../source/probe")).unwrap();
                println!("cargo::rustc-env=FROM_CHILD={value}");
            }
            "#,
        )
        .file("nested/src/main.rs", r#"fn main() { print!("{}", env!("FROM_CHILD")); }"#)
        .file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo::rerun-if-env-changed=CARGO_TARGET_DIR");
                let target = std::path::PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
                let value = std::fs::read_to_string(target.join("../source/probe")).unwrap();
                let output = target.join("../dist");
                let child = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .current_dir("nested")
                    .args(["run", "--quiet", "--offline", "--target-dir"])
                    .arg(&output)
                    .output()
                    .unwrap();
                assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stderr));
                assert_eq!(child.stdout, value.as_bytes());
                assert!(output.join("debug/inner").is_file());
                println!("cargo::rustc-env=FROM_SCRIPT={value}");
            }
            "#,
        )
        .file(
            "src/main.rs",
            r#"
            fn main() {
                let target = std::path::PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
                let value = std::fs::read_to_string(target.join("../source/probe")).unwrap();
                println!("{} {value}", env!("FROM_SCRIPT"));
            }
            "#,
        )
        .build();
    let outputs = cargo_test_support::paths::root().join("outputs");
    std::fs::create_dir_all(outputs.join("source")).unwrap();
    std::fs::write(outputs.join("source/probe"), "host").unwrap();
    for (enabled, expected) in [(true, "workspace host\n"), (false, "host host\n")] {
        virtual_cargo(&p, "run -Zbuild-cache")
            .arg("--config")
            .arg(format!("virtual-paths.output-env={enabled}"))
            .env("CARGO_TARGET_DIR", outputs.join("artifacts"))
            .with_stdout_data(expected)
            .run();
        assert_eq!(outputs.join("dist/debug/inner").is_file(), !enabled);
    }
}

#[cargo_test]
fn virtual_script_nested_profile_locks() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("nested/Cargo.toml", "[workspace]\n[package]\nname='inner'\nversion='0.1.0'\nedition='2024'")
        .file("nested/src/lib.rs", "")
        .file("nested/build.rs", r#"
            fn main() {
                let guard = std::env::var_os("__CARGO_VIRTUAL_ACTIVE_OUTPUTS").unwrap();
                for path in ["/cargo/build/debug", "/cargo/build/release"] {
                    assert!(std::env::split_paths(&guard).any(|p| p == std::path::Path::new(path)), "{guard:?}");
                }
                let result = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .args(["check", "--release"]).output().unwrap();
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(!result.status.success() && stderr.contains("active parent's output directory"), "{stderr}");
            }
        "#)
        .file("build.rs", r#"
            fn main() {
                let child = |args: &[&str]| {
                    std::process::Command::new(std::env::var_os("CARGO").unwrap())
                        .current_dir("nested").args(args).output().unwrap()
                };
                let result = child(&["check", "--release"]);
                assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
                let active = std::env::var_os("__CARGO_VIRTUAL_ACTIVE_OUTPUTS").unwrap();
                for dir in ["/cargo/build/debug", "/cargo/target/debug"] {
                    assert!(std::env::split_paths(&active).any(|path| path == std::path::Path::new(dir)), "{:?}", active);
                }
                for root in ["/cargo/build", "/cargo/target"] {
                    let cross = std::path::Path::new(root).join(std::env::var_os("TARGET").unwrap()).join("debug");
                    assert!(std::env::split_paths(&active).any(|path| path == cross), "{:?}", active);
                }
                for args in [
                    &["check", "--target-dir", "other"][..],
                    &["check", "--config", "build.build-dir='other'"],
                    &["check", "--target-dir", "../alias", "--config", "build.build-dir='other'"],
                ] {
                    let busy = child(args);
                    let stderr = String::from_utf8_lossy(&busy.stderr);
                    assert!(!busy.status.success() && stderr.contains("active parent's output directory"), "{}", stderr);
                }
            }
        "#)
        .build();
    let root = cargo_test_support::paths::root();
    let output = root.join("artifacts");
    std::os::unix::fs::symlink(&output, p.root().join("alias")).unwrap();
    virtual_cargo(&p, "check")
        .args(&["--config", "virtual-paths.output-env=true", "--target"])
        .arg(cargo_test_support::rustc_host())
        .env("CARGO_TARGET_DIR", output)
        .env("CARGO_BUILD_BUILD_DIR", root.join("build"))
        .run();
}

#[cargo_test]
fn virtual_script_inherited_guard_with_path_separator() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("build.rs", r#"
            fn main() {
                let result = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .arg("check").output().unwrap();
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(!result.status.success() && stderr.contains("active parent's output directory"), "{}", stderr);
            }
        "#)
        .build();
    // The inherited marker belongs to an ancestor in a virtual layout.
    // Both commands here are ordinary Cargo. The target is a real Unix path.
    p.cargo("check")
        .env("__CARGO_VIRTUAL_ACTIVE_OUTPUTS", "/cargo/build/debug")
        .env("CARGO_TARGET_DIR", p.root().join("some:other"))
        .run();
}

#[cargo_test]
fn virtual_script_requires_fixed_outputs() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs","")
        .file("nested/Cargo.toml","[workspace]\n[package]\nname='inner'\nversion='0.1.0'\nedition='2024'")
        .file("nested/src/main.rs","fn main() {}")
        .file("build.rs",r#"
            fn main() {
                assert_eq!(std::env::var("CARGO_TARGET_DIR").unwrap(), "/cargo/build");
                let child = |args: &[&str]| {
                    std::process::Command::new(std::env::var_os("CARGO").unwrap()).args(args).output().unwrap()
                };
                let rejected = |args: &[&str], expected: &str| {
                    let result = child(args);
                    let stderr = String::from_utf8_lossy(&result.stderr);
                    assert!(!result.status.success() && stderr.contains(expected),"{}",stderr);
                };
                let fixed = "virtual-paths.output-env requires a fixed layout";
                rejected(&["check","-Zvirtual-paths","--manifest-path","nested/Cargo.toml","--target-dir","other"],fixed);
                rejected(&["check","-Zvirtual-paths","--target-dir","../build/generated"],fixed);
                rejected(&["check","-Zvirtual-paths","--config","build.build-dir='/cargo/build/generated'"],fixed);
                rejected(&["check","-Zvirtual-paths"],"virtual-paths settings");
                let filtered = child(&["build","-Zvirtual-paths","--config","virtual-paths.commands=['check']","--manifest-path","nested/Cargo.toml","--target-dir","filtered"]);
                assert!(filtered.status.success(),"{}",String::from_utf8_lossy(&filtered.stderr));
                let busy = "nested Cargo would use the active parent's output directory";
                rejected(&["check","-Zvirtual-paths","--config","virtual-paths.output-env=true"],busy);
                rejected(&["check","--manifest-path","nested/Cargo.toml"],busy);
                let result=child(&["check","--manifest-path","nested/Cargo.toml","--target-dir","other"]);
                assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr));
            }
        "#)
        .build();
    virtual_cargo(&p, "check")
        .args(&["--config", "virtual-paths.output-env=true"])
        .env("CARGO_TARGET_DIR", p.build_dir())
        .run();
}

#[cargo_test]
fn virtual_compiler_rustdoc_tracks_output_environment() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", r#"#![doc = env!("CARGO_TARGET_DIR")]"#)
        .build();
    for enabled in [false, true, false] {
        virtual_cargo(&p, "doc")
            .arg("--config")
            .arg(format!("virtual-paths.output-env={enabled}"))
            .env("CARGO_TARGET_DIR", p.build_dir())
            .run();
        let html = p.read_file("target/doc/foo/index.html");
        assert_eq!(html.contains("/cargo/build"), enabled);
    }
}

#[cargo_test]
fn virtual_script_ignores_unread_output_settings() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "build.rs",
            r#"fn main(){println!("cargo::rerun-if-changed=build.rs");}"#,
        )
        .file("src/lib.rs", "")
        .build();
    let first = cargo_test_support::paths::root().join("one");
    let second = cargo_test_support::paths::root().join("two");
    let check = |enabled| {
        let mut cmd = virtual_cargo(&p, "check -Zbuild-cache");
        cmd.arg("--config")
            .arg(format!("virtual-paths.output-env={enabled}"))
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR");
        cmd
    };
    check(true).env("CARGO_TARGET_DIR", &first).run();
    check(true)
        .arg("--target-dir")
        .arg(&first)
        .with_stderr_does_not_contain("[COMPILING] foo [..]")
        .run();
    check(true)
        .arg("--target-dir")
        .arg(&second)
        .with_stderr_contains("[..]script_hits=1 script_misses=0[..]")
        .run();
    check(false)
        .arg("--target-dir")
        .arg(cargo_test_support::paths::root().join("unguarded"))
        .with_stderr_contains("[..]script_hits=0 script_misses=1[..]")
        .run();
}

#[cargo_test]
fn virtual_script_tracks_output_guard_reads_and_declarations() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/main.rs", r#"fn main(){println!("{}",env!("VALUE"));}"#)
        .build();
    let run = |name: &str, enabled: bool, ancestor: bool, closed: bool, hit: bool, value: &str| {
        let mut cmd = virtual_cargo(&p, "run -Zbuild-cache");
        cmd.arg("--config")
            .arg(format!("virtual-paths.output-env={enabled}"))
            .arg("--target-dir")
            .arg(cargo_test_support::paths::root().join(name))
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug")
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("__CARGO_VIRTUAL_ACTIVE_OUTPUTS");
        if ancestor {
            cmd.env("__CARGO_VIRTUAL_ACTIVE_OUTPUTS", "/ancestor");
        }
        if closed {
            cmd.env(
                "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
                std::env::var_os("PATH").unwrap(),
            );
        }
        cmd.with_stderr_contains(if hit {
            "[..]script_hits=1 script_misses=0[..]"
        } else {
            "[..]script_hits=0 script_misses=1[..]"
        })
        .with_stdout_data(&format!("{value}\n"))
        .run();
    };

    p.change_file(
        "build.rs",
        r#"
        fn main(){
            let value = match std::env::var("__CARGO_VIRTUAL_ACTIVE_OUTPUTS") {
                Err(_) => "absent",
                Ok(v) if v.contains("/ancestor") => "nested",
                Ok(_) => "present",
            };
            println!("cargo::rustc-env=VALUE={value}");
        }
    "#,
    );
    run("read1", false, false, false, false, "absent");
    run("read2", true, false, false, false, "present");
    run("read3", true, true, false, false, "nested");
    run("read4", false, false, false, true, "absent");
    run("read5", true, false, false, true, "present");

    // Even a direct script can inspect an environment name without
    // putting its entire spelling in the binary.
    p.change_file(
        "build.rs",
        r#"
        fn main(){
            let count = std::env::vars_os().filter(|(key, _)|
                key.to_string_lossy().starts_with("__CARGO_VIRTUAL_ACTIVE")
            ).count();
            println!("cargo::rustc-env=VALUE={count}");
        }
    "#,
    );
    run("enum1", false, false, false, false, "0");
    run("enum2", true, false, false, false, "1");
    run("enum3", false, false, false, true, "0");

    p.change_file(
        "build.rs",
        r#"
        fn main(){
            let key = std::hint::black_box("__CARGO_VIRTUAL_");
            println!("cargo::rerun-if-env-changed={key}ACTIVE_OUTPUTS");
            println!("cargo::rustc-env=VALUE=declared");
        }
    "#,
    );
    run("declare1", true, false, false, false, "declared");
    run("declare2", false, false, false, false, "declared");
    run("declare3", true, true, false, false, "declared");
    run("declare4", true, false, false, true, "declared");

    p.change_file(
        "build.rs",
        r#"fn main(){println!("cargo::rustc-env=VALUE=unused");}"#,
    );
    run("open1", false, false, false, false, "unused");
    run("open2", true, false, false, false, "unused");
    run("open3", true, true, false, false, "unused");
    run("closed1", false, false, true, false, "unused");
    run("closed2", true, false, true, false, "unused");
    run("closed3", true, true, true, false, "unused");
    run("closed4", true, false, true, true, "unused");
    // Only the helper knows the name. The script can invoke it directly,
    // execute a private copy, or pass it as data to an interpreter.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.change_file(
            "tool.sh",
            r#"#!/bin/sh
case "$__CARGO_VIRTUAL_ACTIVE_OUTPUTS" in
  *ancestor*) echo nested ;;
  "") echo absent ;;
  *) echo present ;;
esac
"#,
        );
        std::fs::set_permissions(
            p.root().join("tool.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        for (kind, command) in [
            ("direct", r#"Command::new("./tool.sh")"#),
            (
                "copy",
                r#"{
                let copy = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("copy.sh");
                std::fs::copy("tool.sh", &copy).unwrap();
                Command::new(copy)
            }"#,
            ),
            ("shell", r#"Command::new("sh").arg("tool.sh")"#),
        ] {
            p.change_file("build.rs",&format!(r#"
                use std::process::Command;
                fn main() {{
                    let output = {command}.output().unwrap();
                    assert!(output.status.success());
                    println!("cargo::rustc-env=VALUE={{}}", String::from_utf8(output.stdout).unwrap().trim());
                }}
            "#));
            run(&format!("{kind}1"), false, false, false, false, "absent");
            run(&format!("{kind}2"), true, false, false, false, "present");
            run(&format!("{kind}3"), true, true, false, false, "nested");
            run(&format!("{kind}4"), true, false, false, true, "present");
        }
    }
}

#[cargo_test]
fn virtual_compiler_output_environment() {
    if !supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", "[package]\nname='foo'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nreader={path='reader'}")
        .file("reader/Cargo.toml", "[package]\nname='reader'\nversion='1.0.0'\nedition='2024'\n[lib]\nproc-macro=true")
        .file("reader/src/lib.rs", r#"
            extern crate proc_macro;
            #[proc_macro]
            pub fn target(_:proc_macro::TokenStream)->proc_macro::TokenStream {
                format!("{:?}",std::env::var("CARGO_TARGET_DIR").unwrap()).parse().unwrap()
            }
        "#)
        .file("src/main.rs", r#"
            fn main() {
                println!("{} {} {} {} {}", reader::target!(), env!("CARGO_TARGET_DIR"),
                    env!("CARGO_BUILD_TARGET_DIR"), env!("CARGO_BUILD_BUILD_DIR"),
                    std::env::var("CARGO_TARGET_DIR").unwrap());
            }
        "#)
        .build();
    let run = |name: &str, enabled: bool| {
        let mut cmd = virtual_cargo(&p, "run -Zbuild-cache");
        let root = cargo_test_support::paths::root().join(name);
        cmd.arg("--config")
            .arg(format!("virtual-paths.output-env={enabled}"))
            .env("CARGO_TARGET_DIR", root.join("final"))
            .env("CARGO_BUILD_TARGET_DIR", root.join("final"))
            .env("CARGO_BUILD_BUILD_DIR", root.join("intermediate"));
        cmd
    };
    let host =
        "[ROOT]/a/final [ROOT]/a/final [ROOT]/a/final [ROOT]/a/intermediate [ROOT]/a/final\n";
    let logical = "/cargo/target /cargo/target /cargo/target /cargo/build [ROOT]/a/final\n";
    run("a", false).with_stdout_data(host).run();
    run("a", true).with_stdout_data(logical).run();
    run("a", true)
        .with_stderr_does_not_contain("[COMPILING] foo [..]")
        .with_stdout_data(logical)
        .run();
    run("b", true)
        .with_stdout_data("/cargo/target /cargo/target /cargo/target /cargo/build [ROOT]/b/final\n")
        .run();
    run("a", false).with_stdout_data(host).run();

    let root = cargo_test_support::paths::root();
    std::os::unix::fs::symlink(root.join("a/final"), root.join("alias")).unwrap();
    run("a", true)
        .arg("--target-dir")
        .arg(root.join("a/final"))
        .env("CARGO_TARGET_DIR", root.join("alias"))
        .with_stdout_data("[ROOT]/alias [ROOT]/alias /cargo/target /cargo/build [ROOT]/alias\n")
        .run();
    p.change_file(
        ".cargo/config.toml",
        "[env]\nCARGO_TARGET_DIR = { value='literal', force=true }",
    );
    run("a", true)
        .with_stdout_data("literal literal /cargo/target /cargo/build literal\n")
        .run();
}

#[cargo_test]
fn virtual_compiler_tracks_mapped_env_without_linker() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "src/lib.rs",
            r#"pub const OUTPUT: &str = env!("CARGO_BUILD_TARGET_DIR");"#,
        )
        .build();
    let target = p.build_dir();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check");
        cmd.args(&["--config", "virtual-paths.output-env=true"])
            .arg("--target-dir")
            .arg(&target)
            .env_remove("CARGO_TARGET_DIR");
        cmd
    };
    check().env("CARGO_BUILD_TARGET_DIR", &target).run();
    check()
        .env("CARGO_BUILD_TARGET_DIR", &target)
        .with_stderr_does_not_contain("[CHECKING] foo [..]")
        .run();
    check()
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] environment variable `CARGO_BUILD_TARGET_DIR` not defined at compile time",
        )
        .run();
}

#[cargo_test]
fn virtual_compiler_respects_script_environment() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "build.rs",
            r#"fn main(){
            println!("cargo::rerun-if-changed=build.rs");
            println!("cargo::rustc-env=CARGO_TARGET_DIR=script-value");
        }"#,
        )
        .file(
            "src/lib.rs",
            r#"
            /// ```
            /// assert_eq!(env!("CARGO_TARGET_DIR"),"script-value");
            /// assert_eq!(foo::VALUE,"script-value");
            /// ```
            pub const VALUE: &str = env!("CARGO_TARGET_DIR");
        "#,
        )
        .build();
    let doc = || {
        let mut cmd = virtual_cargo(&p, "test --doc");
        cmd.args(&["--config", "virtual-paths.output-env=true"])
            .env("CARGO_TARGET_DIR", p.build_dir())
            .with_stdout_contains("[..]1 passed[..]");
        cmd
    };
    doc().run();
    doc()
        .with_stderr_does_not_contain("[COMPILING] foo [..]")
        .run();
}

#[cargo_test]
fn virtual_compiler_output_environment_for_host_linker() {
    if !supported() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let p = project()
        .file(
            "build.rs",
            r#"fn main(){println!("cargo::rerun-if-changed=build.rs");}"#,
        )
        .file("src/lib.rs", "")
        .file(
            "host-linker",
            "#!/bin/sh\necho \"$CARGO_TARGET_DIR\" >> host-trace\nexec cc \"$@\"\n",
        )
        .build();
    let linker = p.root().join("host-linker");
    std::fs::set_permissions(&linker, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.change_file(
        ".cargo/config.toml",
        &format!("target-applies-to-host=false\n[host]\nlinker={linker:?}"),
    );
    let check = || {
        let mut cmd = virtual_cargo(&p, "check -Ztarget-applies-to-host -Zhost-config");
        cmd.masquerade_as_nightly_cargo(&[
            "virtual-paths",
            "target-applies-to-host",
            "host-config",
        ])
        .args(&["--config", "virtual-paths.output-env=true"])
        .arg("--target-dir")
        .arg(p.build_dir());
        cmd
    };
    check().env("CARGO_TARGET_DIR", p.build_dir()).run();
    check().env_remove("CARGO_TARGET_DIR").run();
    assert_eq!(p.read_file("host-trace"), "/cargo/build\n\n");
}

#[cargo_test]
fn virtual_compiler_output_environment_for_extra_linkers() {
    if !supported() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    for selection in ["profile", "rustc"] {
        let p = project()
            .at(selection)
            .file("src/main.rs", "fn main() {}")
            .file(
                "linker",
                "#!/bin/sh\necho \"$CARGO_TARGET_DIR\" >> trace\nexec cc \"$@\"\n",
            )
            .build();
        let linker = p.root().join("linker");
        std::fs::set_permissions(&linker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let flag = format!("-Clinker={}", linker.display());
        if selection == "profile" {
            p.change_file("Cargo.toml", &format!("cargo-features=['profile-rustflags']\n[package]\nname='foo'\nversion='1.0.0'\nedition='2024'\n[profile.dev]\nrustflags=[{flag:?}]"));
        }
        for present in [true, false] {
            let mut cmd = virtual_cargo(&p, "rustc");
            cmd.masquerade_as_nightly_cargo(&["virtual-paths", "profile-rustflags"])
                .args(&["--config", "virtual-paths.output-env=true"])
                .arg("--target-dir")
                .arg(p.build_dir());
            if selection == "rustc" {
                cmd.arg("--").arg(&flag);
            }
            if present {
                cmd.env("CARGO_TARGET_DIR", p.build_dir());
            } else {
                cmd.env_remove("CARGO_TARGET_DIR");
            }
            cmd.run();
        }
        assert_eq!(p.read_file("trace"), "/cargo/build\n\n");
    }
}

#[cargo_test]
fn virtual_compiler_session_accepts_already_logical_output() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() {assert_eq!(env!("CARGO_TARGET_DIR"),"/cargo/build");}"#,
        )
        .build();
    virtual_cargo(&p, "vfs --session")
        .args(&[
            "--config",
            "virtual-paths.output-env=true",
            "--",
            "sh",
            "-ec",
            r#"
            "$CARGO" run
            CARGO_TARGET_DIR=/cargo/build "$CARGO" run
        "#,
        ])
        .env("CARGO_TARGET_DIR", p.build_dir())
        .run();
}

#[cargo_test]
fn virtual_script_frozen_filtered_commands_require_remount() {
    if !supported() {
        return;
    }
    let p = project().file("src/lib.rs", "").build();
    virtual_cargo(&p, "vfs")
        .args(&[
            "--config",
            "virtual-paths.output-env=true",
            "--config",
            "virtual-paths.snapshot=true",
            "--",
        ])
        .arg(crate::utils::cargo_exe())
        .args(&[
            "build",
            "-Zvirtual-paths",
            "--target-dir",
            "other",
            "--config",
            "virtual-paths.commands=['check']",
        ])
        .with_status(101)
        .with_stderr_contains(
            "[..]an excluded command needs a remount to preserve the frozen workspace[..]",
        )
        .run();
}

#[cargo_test]
fn virtual_script_closed_outputs_keep_physical_defaults_and_guard_active_locks() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/main.rs",r#"fn main(){println!("{}",env!("CARGO_TARGET_DIR"));}"#)
        .file("build.rs",r#"
            fn main() {
                assert_eq!(std::env::var("CARGO_TARGET_DIR").unwrap(), std::env::var("EXPECTED").unwrap());
                assert!(std::env::var_os("__CARGO_VIRTUAL_ACTIVE_OUTPUTS").is_some());
                let child = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .args(["check","--target-dir","/cargo/build"]).output().unwrap();
                let stderr = String::from_utf8_lossy(&child.stderr);
                assert!(!child.status.success() && stderr.contains("active parent's output directory"),"{stderr}");
            }
        "#)
        .build();
    virtual_cargo(&p, "run -Zbuild-cache")
        .args(&["--config", "virtual-paths.output-env=true"])
        .env(
            "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
            std::env::var_os("PATH").unwrap(),
        )
        .env(
            "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PASS",
            "CARGO_TARGET_DIR EXPECTED",
        )
        .env("EXPECTED", p.build_dir())
        .env("CARGO_TARGET_DIR", p.build_dir())
        .with_stdout_data("[ROOT]/foo/target\n")
        .run();
}

#[cargo_test]
fn closed_child_preserves_ancestor_output_locks() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("nested/Cargo.toml", "[workspace]\n[package]\nname='inner'\nversion='0.1.0'\nedition='2024'")
        .file("nested/src/lib.rs", "")
        .file("build.rs", r#"
            fn main() {
                let result = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .current_dir("nested")
                    .args(["check", "-Zbuild-cache", "--target-dir", "other"])
                    .env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH", std::env::var_os("PATH").unwrap())
                    .output().unwrap();
                assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
            }
        "#)
        .file("nested/build.rs", r#"
            fn main() {
                // Check first so a lost guard fails the test instead of hanging.
                let paths = std::env::var_os("__CARGO_VIRTUAL_ACTIVE_OUTPUTS").unwrap();
                assert!(std::env::split_paths(&paths).any(|p| p == std::path::Path::new("/cargo/build/debug")));
                let result = std::process::Command::new(std::env::var_os("CARGO").unwrap())
                    .args(["check", "--target-dir", "/cargo/build"]).output().unwrap();
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(!result.status.success() && stderr.contains("active parent's output directory"), "{stderr}");
            }
        "#)
        .build();
    virtual_cargo(&p, "check")
        .args(&["--config", "virtual-paths.output-env=true"])
        .env("CARGO_TARGET_DIR", p.build_dir())
        .run();
}

#[cargo_test]
fn closed_macro_cache_includes_active_outputs() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "consumer"
            version = "1.0.0"
            edition = "2024"
            [dependencies]
            probe = { path = "probe" }
            [profile.dev]
            debug = false
            incremental = false
            trim-paths = "all"
        "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", probe::present!()); }"#,
        )
        .file(
            "probe/Cargo.toml",
            r#"
            [package]
            name = "probe"
            version = "1.0.0"
            edition = "2024"
            [lib]
            proc-macro = true
        "#,
        )
        .file(
            "probe/src/lib.rs",
            r#"
            #[proc_macro]
            pub fn present(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                let found = std::env::vars_os()
                    .any(|(name, _)| name.to_string_lossy().ends_with("ACTIVE_OUTPUTS"));
                found.to_string().parse().unwrap()
            }
        "#,
        )
        .build();
    for (dir, enabled, expected) in [
        ("first", false, "false\n"),
        ("second", true, "true\n"),
        ("third", false, "false\n"),
    ] {
        virtual_cargo(&p, "run -Zbuild-cache")
            .arg("--target-dir")
            .arg(cargo_test_support::paths::root().join(dir))
            .arg("--config")
            .arg(format!("virtual-paths.output-env={enabled}"))
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env(
                "CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH",
                std::env::var_os("PATH").unwrap(),
            )
            .with_stdout_data(expected)
            .run();
    }
}
