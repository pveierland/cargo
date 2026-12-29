//! Tests for the cache file for the rustc version info.

use std::env;

use cargo_test_support::basic_bin_manifest;
use cargo_test_support::{basic_manifest, project};

use crate::prelude::*;

const MISS: &str = "[..] rustc info cache miss[..]";
const HIT: &str = "[..]rustc info cache hit[..]";
const UPDATE: &str = "[..]updated rustc info cache[..]";

#[cargo_test]
fn resolver_uses_the_compiler_from_target_discovery() {
    // Resolver 3 falls back to the current compiler when the workspace has
    // no explicit rust-version. Both passes must use the same compiler.
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "probe"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("src/lib.rs", "")
        .build();
    for command in ["tree", "metadata --format-version=1", "check"] {
        let output = p
            .cargo(command)
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .env("CARGO_CACHE_RUSTC_INFO", "0")
            .run();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.matches(" -vV`").count(), 1, "{command}: {stderr}");
    }
}

// An external dependency makes Cargo report changes even for a path-only
// graph. Give each command its own missing lockfile.
fn lockfile_project(dir: &str, root_msrv: &str, member_msrv: &str) -> cargo_test_support::Project {
    project()
        .at(dir)
        .file(
            "Cargo.toml",
            &format!(
                r#"
            [package]
            name = "root"
            version = "0.1.0"
            edition = "2024"
            {root_msrv}
            [workspace]
            members = ["member"]
            exclude = ["dep"]
            [dependencies]
            dep = {{ path = "dep" }}
        "#
            ),
        )
        .file("src/lib.rs", "")
        .file(
            "member/Cargo.toml",
            &format!(
                r#"
            [package]
            name = "member"
            version = "0.1.0"
            edition = "2024"
            {member_msrv}
        "#
            ),
        )
        .file("member/src/lib.rs", "")
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file("dep/src/lib.rs", "")
        .build()
}

#[cargo_test]
fn lockfile_reporting_reuses_compiler_version() {
    for (dir, command) in [
        ("tree", "tree"),
        ("metadata", "metadata --format-version=1"),
        ("fetch", "fetch"),
        ("generate", "generate-lockfile"),
    ] {
        let p = lockfile_project(dir, "", "");
        for cmd in [command, "update"] {
            let output = p
                .cargo(cmd)
                .env("CARGO_LOG", "cargo::util::rustc=debug")
                .env("CARGO_CACHE_RUSTC_INFO", "0")
                .run();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains("to highest Rust "), "{cmd}: {stderr}");
            assert_eq!(stderr.matches(" -vV`").count(), 1, "{cmd}: {stderr}");
        }
    }
}

#[cargo_test]
fn lockfile_reporting_uses_member_rust_versions() {
    let msrv = r#"rust-version = "1.85.0""#;
    for (dir, member_msrv, probes) in [("declared", msrv, 0), ("mixed", "", 1)] {
        let p = lockfile_project(dir, msrv, member_msrv);
        let output = p
            .cargo("generate-lockfile")
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .env("CARGO_CACHE_RUSTC_INFO", "0")
            .run();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("to highest Rust 1.85.0 compatible version"),
            "{stderr}"
        );
        assert_eq!(stderr.matches(" -vV`").count(), probes, "{stderr}");
    }
}

#[cargo_test]
fn fetch_still_discovers_targets_after_resolving_the_lockfile() {
    let msrv = r#"rust-version = "1.85.0""#;
    let p = lockfile_project("fetch-msrv", msrv, msrv);
    p.cargo("generate-lockfile").run();
    let output = p
        .cargo("fetch --locked")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .env("CARGO_CACHE_RUSTC_INFO", "0")
        .run();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.matches(" -vV`").count(), 1, "{stderr}");
    assert!(stderr.contains("--print=cfg"), "{stderr}");

    // A failed optional probe during reporting cannot satisfy target discovery.
    let p = lockfile_project("fetch-mixed", msrv, "");
    p.cargo("fetch")
        .env("RUSTC", "missing-rustc-for-fetch")
        .with_status(101)
        .with_stderr_contains("[..]to highest Rust 1.85.0 compatible version")
        .with_stderr_contains("[..]missing-rustc-for-fetch -vV[..]")
        .run();
}

#[cargo_test]
fn lockfile_compiler_lookup_is_only_required_for_resolution() {
    let p = lockfile_project("fallback", "", "");
    p.cargo("generate-lockfile")
        .env("RUSTC", "missing-rustc-for-lockfile")
        .with_status(101)
        .with_stderr_contains("[..]missing-rustc-for-lockfile -vV[..]")
        .run();
    // An undeclared member needs the fallback only for diagnostics.
    let p = lockfile_project("mixed", r#"rust-version = "1.85.0""#, "");
    p.cargo("generate-lockfile")
        .env("RUSTC", "missing-rustc-for-lockfile")
        .with_stderr_contains("[..]to highest Rust 1.85.0 compatible version")
        .run();
}

#[cargo_test]
fn rustc_info_cache() {
    let p = project()
        .file("src/main.rs", r#"fn main() { println!("hello"); }"#)
        .build();

    let cold = p
        .cargo("build")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .with_stderr_contains("[..]failed to read rustc info cache[..]")
        .with_stderr_contains(MISS)
        .with_stderr_does_not_contain(HIT)
        .with_stderr_contains(UPDATE)
        .run();
    let stderr = String::from_utf8(cold.stderr).unwrap();
    assert_eq!(stderr.matches(" -vV`").count(), 1, "{stderr}");

    p.cargo("build")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .with_stderr_contains("[..]reusing existing rustc info cache[..]")
        .with_stderr_contains(HIT)
        .with_stderr_does_not_contain(MISS)
        .with_stderr_does_not_contain(UPDATE)
        .run();

    p.cargo("build")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .env("CARGO_CACHE_RUSTC_INFO", "0")
        .with_stderr_contains("[..]rustc info cache disabled[..]")
        .with_stderr_does_not_contain(UPDATE)
        .run();

    let other_rustc = {
        let p = project()
            .at("compiler")
            .file("Cargo.toml", &basic_manifest("compiler", "0.1.0"))
            .file(
                "src/main.rs",
                r#"
                    use std::process::Command;
                    use std::env;

                    fn main() {
                        let mut cmd = Command::new("rustc");
                        for arg in env::args_os().skip(1) {
                            cmd.arg(arg);
                        }
                        std::process::exit(cmd.status().unwrap().code().unwrap());
                    }
                "#,
            )
            .build();
        p.cargo("build").run();

        p.root()
            .join("target/debug/compiler")
            .with_extension(env::consts::EXE_EXTENSION)
    };

    p.cargo("build")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .env("RUSTC", other_rustc.display().to_string())
        .with_stderr_contains("[..]different compiler, creating new rustc info cache[..]")
        .with_stderr_contains(MISS)
        .with_stderr_does_not_contain(HIT)
        .with_stderr_contains(UPDATE)
        .run();

    p.cargo("build")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .env("RUSTC", other_rustc.display().to_string())
        .with_stderr_contains("[..]reusing existing rustc info cache[..]")
        .with_stderr_contains(HIT)
        .with_stderr_does_not_contain(MISS)
        .with_stderr_does_not_contain(UPDATE)
        .run();

    other_rustc.move_into_the_future();

    p.cargo("build")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .env("RUSTC", other_rustc.display().to_string())
        .with_stderr_contains("[..]different compiler, creating new rustc info cache[..]")
        .with_stderr_contains(MISS)
        .with_stderr_does_not_contain(HIT)
        .with_stderr_contains(UPDATE)
        .run();

    p.cargo("build")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .env("RUSTC", other_rustc.display().to_string())
        .with_stderr_contains("[..]reusing existing rustc info cache[..]")
        .with_stderr_contains(HIT)
        .with_stderr_does_not_contain(MISS)
        .with_stderr_does_not_contain(UPDATE)
        .run();
}

#[cargo_test]
fn rustc_info_cache_with_wrappers() {
    let wrapper_project = project()
        .at("wrapper")
        .file("Cargo.toml", &basic_bin_manifest("wrapper"))
        .file("src/main.rs", r#"fn main() { }"#)
        .build();
    let wrapper = wrapper_project.bin("wrapper");

    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "test"
                version = "0.0.0"
                authors = []
                [workspace]
            "#,
        )
        .file("src/main.rs", r#"fn main() { println!("hello"); }"#)
        .build();

    for &wrapper_env in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"].iter() {
        p.cargo("clean").with_status(0).run();
        wrapper_project.change_file(
            "src/main.rs",
            r#"
            fn main() {
                let mut args = std::env::args_os();
                let _me = args.next().unwrap();
                let rustc = args.next().unwrap();
                let status = std::process::Command::new(rustc).args(args).status().unwrap();
                std::process::exit(if status.success() { 0 } else { 1 })
            }
            "#,
        );
        wrapper_project.cargo("build").with_status(0).run();

        p.cargo("build")
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .env(wrapper_env, &wrapper)
            .with_stderr_contains("[..]failed to read rustc info cache[..]")
            .with_stderr_contains(MISS)
            .with_stderr_contains(UPDATE)
            .with_stderr_does_not_contain(HIT)
            .with_status(0)
            .run();
        p.cargo("build")
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .env(wrapper_env, &wrapper)
            .with_stderr_contains("[..]reusing existing rustc info cache[..]")
            .with_stderr_contains(HIT)
            .with_stderr_does_not_contain(UPDATE)
            .with_stderr_does_not_contain(MISS)
            .with_status(0)
            .run();

        wrapper_project.change_file("src/main.rs", r#"fn main() { panic!() }"#);
        wrapper_project.cargo("build").with_status(0).run();

        p.cargo("build")
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .env(wrapper_env, &wrapper)
            .with_stderr_contains("[..]different compiler, creating new rustc info cache[..]")
            .with_stderr_contains(MISS)
            .with_stderr_contains(UPDATE)
            .with_stderr_does_not_contain(HIT)
            .with_status(101)
            .run();
        p.cargo("build")
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .env(wrapper_env, &wrapper)
            .with_stderr_contains("[..]reusing existing rustc info cache[..]")
            .with_stderr_contains(HIT)
            .with_stderr_does_not_contain(UPDATE)
            .with_stderr_does_not_contain(MISS)
            .with_status(101)
            .run();
    }
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn immutable_host_probes_across_build_directories() {
    use cargo_test_support::{Execs, paths};
    use std::os::unix::fs::symlink;
    use std::process::Command;

    // Use a real installed read-only toolchain. Mutable compiler builds,
    // rustup shims and distributions using system LLVM are ineligible.
    let output = Command::new("rustc")
        .arg("--print=sysroot")
        .output()
        .unwrap();
    assert!(output.status.success());
    let root = std::path::Path::new(std::str::from_utf8(&output.stdout).unwrap().trim());
    let compiler = root.join("bin/rustc");
    if !root.metadata().unwrap().permissions().readonly()
        || !compiler.metadata().unwrap().permissions().readonly()
        || compiler.canonicalize().ok().as_ref() != Some(&compiler)
        || !std::fs::read_dir(root.join("lib"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().as_encoded_bytes().starts_with(b"libLLVM"))
    {
        return;
    }
    let path = env::join_paths(
        std::iter::once(root.join("bin")).chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let p = project().file("src/lib.rs", "pub fn f() {}").build();
    std::fs::create_dir_all(paths::cargo_home()).unwrap();
    let command = |n: &str, action: &str| {
        let mut cmd = p.cargo(&format!("{action} -Zbuild-cache"));
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::util::rustc=debug")
            .env("CARGO_STORAGE_IMMUTABLE_ROOTS", root.parent().unwrap())
            .env("CARGO_TARGET_DIR", paths::root().join(n))
            .env("PATH", &path);
        for key in [
            "RUSTC",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUST_TARGET_PATH",
            "LD_LIBRARY_PATH",
            "MAKEFLAGS",
            "MFLAGS",
            "CARGO_MAKEFLAGS",
        ] {
            cmd.env_remove(key);
        }
        cmd
    };
    let check = |n: &str| command(n, "check");
    fn hits(cmd: &mut Execs, expected: &str) {
        let output = cmd.exec_with_output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        let version = log.contains("reused immutable compiler probe cmd=`rustc -vV");
        let target = log.contains("reused immutable compiler probe cmd=`rustc - ");
        match expected {
            "warm" => assert!(
                version && target && !log.contains("running `rustc "),
                "{log}"
            ),
            "cold" => assert!(log.contains("running `rustc -vV") && !target, "{log}"),
            "target" => assert!(
                version
                    && log
                        .lines()
                        .any(|l| l.contains("running `rustc - ") && l.contains("--target")),
                "{log}"
            ),
            "none" => assert!(!version && !target, "{log}"),
            _ => unreachable!(),
        }
    }
    hits(&mut check("cold"), "cold");
    hits(
        check("warm")
            .env("SHLVL", "8")
            .env("TMPDIR", paths::root())
            .env("CARGO_BUILD_TARGET_DIR", paths::root().join("extra")),
        "warm",
    );
    hits(&mut check("warm"), "none");
    hits(check("disabled").env("CARGO_CACHE_RUSTC_INFO", "0"), "none");
    hits(check("explicit").env("RUSTC", &compiler), "none");
    for wrapper in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
        hits(check(wrapper).env(wrapper, "env"), "none");
    }
    hits(
        check("loader").env("LD_LIBRARY_PATH", root.join("lib")),
        "none",
    );
    symlink(&compiler, p.root().join("rustc")).unwrap();
    hits(&mut check("cwd"), "none");
    std::fs::remove_file(p.root().join("rustc")).unwrap();
    hits(&mut check("once_more"), "warm");
    hits(
        check("target")
            .arg("--target")
            .arg(cargo_test_support::rustc_host()),
        "target",
    );
    for (n, key) in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
    ]
    .iter()
    .enumerate()
    {
        check(&format!("flags-{n}"))
            .env(key, "-Ctarget-cpu=native")
            .env(
                "CARGO_LOG",
                "cargo::shared_storage::build_cache=trace,cargo::util::rustc=debug",
            )
            .with_stderr_does_not_contain("[..]reused immutable compiler probe[..]")
            .with_stderr_does_not_contain("[..]build cache input hashed[..]")
            .run();
    }
    hits(check("path").env("PATH", root.join("bin")), "cold");
    if crate::virtual_paths::supported() {
        let virtual_check = |target: &str| {
            let mut cmd = check(target);
            if target.starts_with("existing") {
                std::fs::create_dir_all(paths::root().join(target)).unwrap();
            }
            cmd.arg("-Zvirtual-paths")
                .env(
                    "__CARGO_VIRTUAL_PRIVATE",
                    paths::root().join(format!("private-{target}")),
                )
                .env(
                    "__CARGO_VIRTUAL_CHECK_GENERATION",
                    paths::root().join(format!("channel-{target}")),
                )
                .masquerade_as_nightly_cargo(&["build-cache", "virtual-paths"]);
            cmd
        };
        virtual_check("existing-first").run();
        let output = virtual_check("existing-second").exec_with_output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            log.contains("reused immutable compiler probe cmd=`rustc --print=sysroot`"),
            "{log}"
        );
        assert!(
            log.lines()
                .any(|line| line.contains("reused immutable compiler probe")
                    && line.contains("--sysroot=/cargo/toolchain")),
            "{log}"
        );
        virtual_check("absent-first").run();
        let output = virtual_check("absent-second").exec_with_output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            log.matches("reused immutable compiler probe cmd=`rustc -vV`")
                .count()
                >= 2,
            "{log}"
        );
        assert!(
            log.contains("reused immutable compiler probe cmd=`rustc --print=sysroot`"),
            "{log}"
        );
        assert!(
            log.contains("reused immutable compiler probe cmd=`rustc - "),
            "{log}"
        );
        assert!(!log.contains("running `rustc "), "{log}");
        let output = virtual_check("virtual-prefix")
            .args(&["--config", "virtual-paths.root='/other-cargo'"])
            .exec_with_output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            log.lines().any(|line| line.contains("running `rustc - ")
                && line.contains("--sysroot=/other-cargo/toolchain")),
            "{log}"
        );
        let session = |target: &str| {
            let mut cmd = command(target, "vfs --session");
            cmd.arg("-Zvirtual-paths")
                .masquerade_as_nightly_cargo(&["build-cache", "virtual-paths"])
                .args(&["--", "sh", "-ec", r#"exec "$CARGO" check -Zbuild-cache"#]);
            cmd
        };
        session("session-first").run();
        let output = session("session-second").exec_with_output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            log.matches("reused immutable compiler probe cmd=`rustc --print=sysroot`")
                .count(),
            2,
            "{log}"
        );
        let store = paths::root().join("bundle-store");
        let export = command("export", "vfs --export --bundle --locked --include Cargo.toml --include Cargo.lock --include src")
            .arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["build-cache", "virtual-paths"])
            .env("CARGO_STORAGE_DIR", &store)
            .exec_with_output()
            .unwrap();
        let id = std::str::from_utf8(&export.stdout).unwrap().trim();
        for n in ["one", "two"] {
            command(&format!("bundle-{n}"), "vfs")
                .arg("-Zvirtual-paths")
                .masquerade_as_nightly_cargo(&["build-cache", "virtual-paths"])
                .env("CARGO_STORAGE_DIR", &store)
                .args(&["--replay", id, "--", "check", "-Zbuild-cache"])
                .with_stderr_does_not_contain("[..]reused immutable compiler probe[..]")
                .run();
            virtual_check(&format!("disabled-{n}"))
                .env("CARGO_CACHE_RUSTC_INFO", "0")
                .with_stderr_does_not_contain("[..]reused immutable compiler probe[..]")
                .with_stderr_does_not_contain("[..]rustc info cache hit[..]")
                .run();
            command(&format!("restricted-{n}"), "vfs --session --frozen")
                .args(&[
                    "-Zvirtual-paths",
                    "--config",
                    "virtual-paths.restricted=true",
                ])
                .masquerade_as_nightly_cargo(&["build-cache", "virtual-paths"])
                .args(&[
                    "--",
                    "sh",
                    "-ec",
                    r#"
                    "$CARGO" tree -Zbuild-cache --frozen >/dev/null
                    (
                        mkdir /cargo/build/fixture
                        cp -r Cargo.toml Cargo.lock src /cargo/build/fixture
                        cd /cargo/build/fixture
                        # The restricted parent has a read-only home. Give
                        # these commands a writable one so a leak would hit.
                        export CARGO_HOME=/cargo/build/nested-home
                        mkdir "$CARGO_HOME"
                        for target in /cargo/build/one /cargo/build/two; do
                            "$CARGO" check -Zbuild-cache -Zvirtual-paths --frozen \
                                --config "virtual-paths.commands=['build']" --target-dir "$target"
                            test -s "$target/.rustc_info.json"
                        done
                    )
                    "$CARGO" vfs -Zbuild-cache --frozen >/dev/null
                    test -s /cargo/build/.rustc_info.json
                    "$CARGO" vfs -Zbuild-cache --frozen >/dev/null 2>/cargo/build/log
                    cat /cargo/build/log >&2
                    grep -q 'rustc info cache hit' /cargo/build/log
                    ! grep -q 'rustc info cache miss' /cargo/build/log
                "#,
                ])
                .with_stderr_contains("[..]rustc info cache hit[..]")
                .with_stderr_does_not_contain("[..]reused immutable compiler probe[..]")
                .run();
        }
    }

    // Each distinct configuration can evict an earlier probe in the
    // bounded memo. Finish all checks on the original configuration first.
    // Keep PATH identical while turning a missing candidate into a loop.
    // The normal search fails before it reaches the immutable compiler.
    let earlier = paths::root().join("earlier");
    std::fs::create_dir(&earlier).unwrap();
    let search =
        env::join_paths(std::iter::once(earlier.clone()).chain(env::split_paths(&path))).unwrap();
    hits(check("path-missing").env("PATH", &search), "cold");
    hits(check("path-reuse").env("PATH", &search), "warm");
    symlink("rustc", earlier.join("rustc")).unwrap();
    check("path-loop")
        .env("PATH", &search)
        .with_status(101)
        .with_stderr_contains("[..]could not execute process `rustc -vV` (never executed)[..]")
        .with_stderr_does_not_contain("[..]reused immutable compiler probe[..]")
        .run();

    // The initial host flags and the flags after matching cfg(unix)
    // are both nonempty. Only the latter apply to the compilation.
    let flagged = |dir: &str, first: [&str; 2], second: &str, warm: bool| {
        p.change_file(
            ".cargo/config.toml",
            &format!(
                r#"
            [build]
            rustflags = {first:?}
            [target.'cfg(unix)']
            rustflags = ["--cfg={second}"]
        "#
            ),
        );
        p.change_file(
            "src/lib.rs",
            &format!(
                r#"
            #![allow(unexpected_cfgs)]
            #[cfg(any(initial, not({second})))]
            compile_error!("wrong final flags");
        "#
            ),
        );
        let output = check(dir).exec_with_output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        if warm {
            assert!(
                log.contains("reused immutable compiler probe cmd=`rustc -vV"),
                "{log}"
            );
        }
        let probes: Vec<_> = log
            .lines()
            .filter(|line| line.contains("`rustc - ") && line.contains("--print=cfg"))
            .collect();
        assert_eq!(probes.len(), 2, "{log}");
        let (_, remaining) = probes[0].split_once(first[0]).expect("first rustflag");
        assert!(remaining.contains(first[1]), "{log}");
        assert!(probes[1].contains(&format!("--cfg={second}")), "{log}");
        for line in probes {
            assert_eq!(
                line.contains("reused immutable compiler probe"),
                warm,
                "{log}"
            );
        }
    };
    let flags = ["--cfg=initial", "-Copt-level=1"];
    flagged("flagged-first", flags, "second_a", false);
    flagged("flagged-repeat", flags, "second_a", true);
    let reversed = ["-Copt-level=1", "--cfg=initial"];
    flagged("flagged-changed", reversed, "second_b", false);
    flagged("flagged-changed-repeat", reversed, "second_b", true);
    p.change_file("src/lib.rs", "pub fn f() {}");
    for (i, flag) in ["-Ctarget-cpu=native", "-Clink-arg=-fuse-ld=lld"]
        .iter()
        .enumerate()
    {
        p.change_file(
            ".cargo/config.toml",
            &format!("build.rustflags = ['{flag}']"),
        );
        for attempt in 0..2 {
            hits(&mut check(&format!("unsafe-build-{i}-{attempt}")), "none");
        }
    }
    // A safe first pass must not authorize an unsupported second pass.
    p.change_file(
        ".cargo/config.toml",
        "[target.'cfg(unix)']\nrustflags = ['-Ctarget-cpu=native']",
    );
    for attempt in 0..2 {
        check(&format!("native-target-{attempt}"))
            .with_stderr_contains("[..]running `rustc - [..]-Ctarget-cpu=native[..]--print=cfg[..]")
            .run();
    }
    p.change_file(".cargo/config.toml", "");

    for (dir, value, expected) in [
        ("configured", "one", "cold"),
        ("same-value", "one", "warm"),
        ("other-value", "two", "cold"),
        ("same-other-value", "two", "warm"),
    ] {
        hits(
            check(dir).args(&["--config", &format!("env.PROBE_SETTING='{value}'")]),
            expected,
        );
    }
    for (i, key) in ["PATH", "LD_LIBRARY_PATH", "RUST_TARGET_PATH", "RUSTFLAGS"]
        .iter()
        .enumerate()
    {
        let value = match *key {
            "PATH" => path.to_string_lossy().into_owned(),
            "RUSTFLAGS" => "-Ctarget-cpu=native".to_string(),
            _ => root.join("lib").display().to_string(),
        };
        let value = toml::Value::String(value);
        p.change_file(
            ".cargo/config.toml",
            &format!("[env]\n{key} = {{ value = {value}, force = true }}\n"),
        );
        for attempt in 0..2 {
            hits(&mut check(&format!("configured-{i}-{attempt}")), "none");
        }
    }
}
