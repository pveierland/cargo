//! Tests for the `cargo fetch` command.

use cargo_test_support::registry::Package;
use cargo_test_support::rustc_host;
use cargo_test_support::{basic_manifest, cross_compile, project, str};

use crate::prelude::*;
use crate::utils::cross_compile::disabled as cross_compile_disabled;

#[cargo_test]
fn no_deps() {
    let p = project()
        .file("src/main.rs", "mod a; fn main() {}")
        .file("src/a.rs", "")
        .build();

    p.cargo("fetch").with_stderr_data("").run();
}

#[cargo_test]
fn fetch_all_platform_dependencies_when_no_target_is_given() {
    if cross_compile_disabled() {
        return;
    }

    Package::new("d1", "1.2.3")
        .file("Cargo.toml", &basic_manifest("d1", "1.2.3"))
        .file("src/lib.rs", "")
        .publish();

    Package::new("d2", "0.1.2")
        .file("Cargo.toml", &basic_manifest("d2", "0.1.2"))
        .file("src/lib.rs", "")
        .publish();

    let target = cross_compile::alternate();
    let host = rustc_host();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                r#"
                    [package]
                    name = "foo"
                    version = "0.0.1"
                    edition = "2015"
                    authors = []

                    [target.{host}.dependencies]
                    d1 = "1.2.3"

                    [target.{target}.dependencies]
                    d2 = "0.1.2"
                "#,
                host = host,
                target = target
            ),
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("fetch")
        .with_stderr_data(
            str![[r#"
...
[DOWNLOADED] d2 v0.1.2 (registry `dummy-registry`)
[DOWNLOADED] d1 v1.2.3 (registry `dummy-registry`)
...
"#]]
            .unordered(),
        )
        .run();
}

#[cargo_test]
fn fetch_platform_specific_dependencies() {
    if cross_compile_disabled() {
        return;
    }

    Package::new("d1", "1.2.3")
        .file("Cargo.toml", &basic_manifest("d1", "1.2.3"))
        .file("src/lib.rs", "")
        .publish();

    Package::new("d2", "0.1.2")
        .file("Cargo.toml", &basic_manifest("d2", "0.1.2"))
        .file("src/lib.rs", "")
        .publish();

    let target = cross_compile::alternate();
    let host = rustc_host();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                r#"
                    [package]
                    name = "foo"
                    version = "0.0.1"
                    edition = "2015"
                    authors = []

                    [target.{host}.dependencies]
                    d1 = "1.2.3"

                    [target.{target}.dependencies]
                    d2 = "0.1.2"
                "#,
                host = host,
                target = target
            ),
        )
        .file("src/lib.rs", "")
        .build();

    p.cargo("fetch --target")
        .arg(&host)
        .with_stderr_contains("[DOWNLOADED] d1 v1.2.3 [..]")
        .with_stderr_does_not_contain("[DOWNLOADED] d2 v0.1.2 [..]")
        .run();

    p.cargo("fetch --target")
        .arg(&target)
        .with_stderr_contains("[DOWNLOADED] d2 v0.1.2[..]")
        .with_stderr_does_not_contain("[DOWNLOADED] d1 v1.2.3 [..]")
        .run();
}

#[cargo_test]
fn fetch_warning() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "1.0.0"
            edition = "2015"
            misspelled = "wut"
            "#,
        )
        .file("src/lib.rs", "")
        .build();
    p.cargo("fetch")
        .with_stderr_data(str![[r#"
[WARNING] Cargo.toml: unused manifest key: package.misspelled
[WARNING] `foo` (manifest) generated 1 warning

"#]])
        .run();
}

#[cargo_test]
fn offline_extraction_preserves_completion_markers() {
    use cargo_test_support::paths;
    use std::fs;

    let mut manifest = basic_manifest("client", "1.0.0");
    manifest.push_str("\n[dependencies]\n");
    for i in 0..12 {
        let name = format!("dep{i}");
        Package::new(&name, "1.0.0")
            .file("src/lib.rs", &format!("// {name}"))
            .publish();
        manifest.push_str(&format!("{name} = '1'\n"));
    }
    let p = project()
        .file("Cargo.toml", &manifest)
        .file("src/lib.rs", "")
        .build();
    p.cargo("fetch").run();
    let registry = paths::cargo_home().join("registry");
    let cache = fs::read_dir(registry.join("cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let src = registry.join("src").join(cache.file_name());
    fs::remove_dir_all(&src).unwrap();

    // No marker on failure, even if other extractions were in flight.
    let archive = cache.path().join("dep4-1.0.0.crate");
    let original = fs::read(&archive).unwrap();
    fs::write(&archive, b"truncated archive").unwrap();
    p.cargo("fetch --frozen")
        .env("CARGO_NET_EXTRACT_WORKERS", "4")
        .env("CARGO_BUILD_JOBS", "4")
        .with_status(101)
        .with_stderr_contains("[..]failed to unpack package `dep4 v1.0.0 [..]")
        .run();
    assert!(!src.join("dep4-1.0.0/.cargo-ok").exists());

    fs::write(&archive, original).unwrap();
    let mut fetch = p.cargo("fetch --offline");
    fetch
        .env_remove("CARGO_MAKEFLAGS")
        .env_remove("MAKEFLAGS")
        .env_remove("MFLAGS")
        .env("CARGO_LOG", "cargo::sources::registry::extract=debug")
        .env("CARGO_NET_EXTRACT_WORKERS", "4")
        .env("CARGO_BUILD_JOBS", "2");
    if std::thread::available_parallelism().is_ok_and(|cpus| cpus.get() >= 2) {
        fetch.with_stderr_contains("[..]started offline registry extraction helpers=1[..]");
    }
    fetch.run();
    for i in 0..12 {
        let dir = src.join(format!("dep{i}-1.0.0"));
        assert_eq!(
            fs::read_to_string(dir.join(".cargo-ok")).unwrap(),
            r#"{"v":1}"#
        );
        assert_eq!(
            fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
            format!("// dep{i}")
        );
    }
    // A fully unpacked registry should never start a thread or take a token.
    p.cargo("fetch --offline")
        .env("CARGO_NET_EXTRACT_WORKERS", "4")
        .env("CARGO_BUILD_JOBS", "2")
        .env("CARGO_LOG", "cargo::sources::registry::extract=debug")
        .with_stderr_does_not_contain("[..]started offline registry extraction[..]")
        .run();
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn offline_extraction_obeys_the_inherited_jobserver() {
    use cargo_test_support::paths;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::OpenOptionsExt;

    if std::thread::available_parallelism().map_or(true, |n| n.get() < 2) {
        return;
    }
    Package::new("dep", "1.0.0").publish();
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[dependencies]\ndep='1'\n",
                basic_manifest("client", "1.0.0")
            ),
        )
        .file("src/lib.rs", "")
        .build();
    p.cargo("fetch").run();
    let slots = p.root().join("tokens");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&slots)
            .status()
            .unwrap()
            .success()
    );
    let mut fifo = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(slots)
        .unwrap();
    let cold = |helpers| {
        fs::remove_dir_all(paths::cargo_home().join("registry/src")).unwrap();
        p.cargo("fetch --frozen")
            .env("CARGO_MAKEFLAGS", "--jobserver-auth=fifo:tokens")
            .env("CARGO_BUILD_JOBS", "2")
            .env("CARGO_NET_EXTRACT_WORKERS", "2")
            .env("CARGO_LOG", "cargo::sources::registry::extract=debug")
            .with_stderr_does_not_contain("[..]a `-j` argument was passed to Cargo[..]")
            .with_stderr_contains(&format!(
                "[..]started offline registry extraction helpers={helpers}[..]"
            ))
            .run();
    };
    // With no spare token the calling thread must finish the fetch.
    cold(0);
    fifo.write_all(b"+").unwrap();
    cold(1);
    let mut token = [0];
    fifo.read_exact(&mut token).unwrap();
    assert_eq!(&token, b"+");
}

#[cargo_test]
fn offline_extraction_rejects_invalid_worker_count() {
    let p = project().file("src/lib.rs", "").build();
    for command in ["fetch", "fetch --offline"] {
        for count in ["0", "5"] {
            p.cargo(command)
                .env("CARGO_NET_EXTRACT_WORKERS", count)
                .with_status(101)
                .with_stderr_contains("[ERROR] net.extract-workers must be between 1 and 4")
                .run();
        }
    }
}

#[cargo_test]
fn offline_extraction_validates_build_jobs_when_enabled() {
    let p = project().file("src/lib.rs", "").build();

    // Serial fetch keeps its historical single-job override.
    p.cargo("fetch --offline")
        .env("CARGO_BUILD_JOBS", "0")
        .run();
    // Invalid job limits must fail even on a no-op fetch.
    for command in ["fetch", "fetch --frozen"] {
        p.cargo(command)
            .env("CARGO_NET_EXTRACT_WORKERS", "2")
            .env("CARGO_BUILD_JOBS", "0")
            .with_status(101)
            .with_stderr_contains("[ERROR] jobs may not be 0")
            .run();
        p.cargo(command)
            .env("CARGO_NET_EXTRACT_WORKERS", "2")
            .env("CARGO_BUILD_JOBS", "abc")
            .with_status(101)
            .with_stderr_contains(
                "[ERROR] could not parse `abc`. Number of parallel jobs should be `default` or a number.",
            )
            .run();
    }
    for jobs in ["default", "-1", "1"] {
        p.cargo("fetch --frozen")
            .env("CARGO_NET_EXTRACT_WORKERS", "2")
            .env("CARGO_BUILD_JOBS", jobs)
            .run();
    }
}
