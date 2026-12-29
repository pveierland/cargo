use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::process::Stdio;

use super::virtual_paths::{library_workspace, supported, virtual_cargo};
use crate::prelude::*;
use cargo_test_support::{Execs, Project, project};

fn receipts_supported() -> bool {
    if !supported() {
        return false;
    }
    for tool in ["rustc", option_env!("CFG_BWRAP").unwrap_or("bwrap")] {
        let path = cargo_util::paths::resolve_executable(Path::new(tool))
            .unwrap()
            .canonicalize()
            .unwrap();
        if !path.starts_with("/nix/store") || !path.metadata().unwrap().permissions().readonly() {
            return false;
        }
        if tool == "rustc" {
            let mut magic = [0; 4];
            fs::File::open(&path)
                .unwrap()
                .read_exact(&mut magic)
                .unwrap();
            if &magic != b"\x7fELF"
                || !path
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("lib/rustlib")
                    .is_dir()
            {
                return false;
            }
        }
    }
    true
}

fn replay(p: &Project, cwd: &Path, id: &str, budget: &str, flags: &[&str]) -> Execs {
    let mut cmd = virtual_cargo(p, "vfs");
    for (name, _) in std::env::vars_os() {
        if let Some(key) = name.to_str()
            && (key.starts_with("LD_") || key.starts_with("RUSTC") || key == "RUST_TARGET_PATH")
        {
            cmd.env_remove(key);
        }
    }
    cmd.cwd(cwd)
        .env("CARGO_HOME", cwd.join("home"))
        .env_remove("RUSTUP_TOOLCHAIN")
        .env("CARGO_INCREMENTAL", "1")
        .env("CARGO_LOG", "cargo::context::virtual_paths::proof=debug")
        .args(&[
            "--config",
            &format!("virtual-paths.private-budget={budget}"),
            "--replay",
            id,
            "--reuse-check",
            "--",
            "check",
            "-q",
            "--frozen",
        ])
        .args(flags);
    cmd
}

#[cargo_test]
fn private_receipts_bind_packages_features_diagnostics_and_products() {
    if !receipts_supported() {
        return;
    }
    let p = library_workspace();
    p.change_file(
        "Cargo.toml",
        "[workspace]\nmembers=['app','base','other']\nresolver='3'",
    );
    p.change_file(
        "other/Cargo.toml",
        "[package]\nname='other'\nversion='1.0.0'\nedition='2024'",
    );
    p.change_file("other/src/lib.rs", "pub const VALUE:u8=1;");
    p.change_file(
        "app/Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nbase={path='../base',optional=true}\n[features]\nfull=['dep:base']\nextra=[]",
    );
    p.change_file(
        "app/src/lib.rs",
        "pub fn f()->u8{base::sub::X} fn unused(){}",
    );
    p.cargo("generate-lockfile").run();
    // Cargo's own checkout contains .cargo/config.toml. Keep the source
    // projection and the replay cwd outside those configured ancestors.
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let home = temp.path().join("home");
    let export = || {
        let output = virtual_cargo(&p, "vfs --export --library-inputs")
            .env("CARGO_HOME", &home)
            .exec_with_output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let check = |id: &str, budget: &str, flags: &[&str]| replay(&p, temp.path(), id, budget, flags);
    let graph = export();
    let args = &["-p", "app", "--features", "full"];
    let run = || {
        let output = check(&graph, "8388608", args).exec_with_output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("function `unused` is never used"),
            "{stderr}"
        );
        stderr
    };
    // Both supervisors start with the same empty profile. Only the first
    // should compile. The second must observe the first one's receipt.
    let start = || {
        check(&graph, "8388608", args)
            .build_command()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let results = [start(), start()].map(|child| {
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        stderr
    });
    for trace in ["recorded virtual command receipt", "hit=true"] {
        assert_eq!(
            results.iter().filter(|out| out.contains(trace)).count(),
            1,
            "{results:?}"
        );
    }
    assert!(run().contains("hit=true"));
    let expect = |graph: &str, flags: &[&str], trace: &str| {
        let out = check(graph, "8388608", flags).exec_with_output().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains(trace), "missing {trace} in {stderr}");
    };
    expect(
        &graph,
        &["-p", "app", "-F", "full,extra"],
        "recorded virtual command receipt",
    );
    assert!(run().contains("hit=true"));
    let json = [
        "-p",
        "app",
        "-F",
        "full",
        "--release",
        "--message-format=json",
    ];
    let first = check(&graph, "8388608", &json).exec_with_output().unwrap();
    assert!(
        !String::from_utf8(first.stderr)
            .unwrap()
            .contains("hit=true")
    );
    let second = check(&graph, "8388608", &json).exec_with_output().unwrap();
    let observed = String::from_utf8(second.stderr).unwrap();
    assert!(observed.contains("hit=true"), "{observed}");
    assert_eq!(
        String::from_utf8(first.stdout)
            .unwrap()
            .replace(r#""fresh":false}"#, r#""fresh":true}"#)
            .as_bytes(),
        second.stdout
    );
    let mut artifacts = 0;
    let mut warning = false;
    for line in std::str::from_utf8(&second.stdout).unwrap().lines() {
        let message: serde_json::Value = serde_json::from_str(line).unwrap();
        match message["reason"].as_str().unwrap() {
            "compiler-artifact" => {
                artifacts += 1;
                assert_eq!(message["fresh"], true);
                assert!(Path::new(message["filenames"][0].as_str().unwrap()).is_file());
            }
            "compiler-message" => warning |= message["message"]["level"] == "warning",
            "build-finished" => assert_eq!(message["success"], true),
            other => panic!("unexpected event {other}"),
        }
    }
    assert_eq!(artifacts, 2);
    assert!(warning);
    let expect_unrecorded = |graph: &str, flags: &[&str]| {
        for _ in 0..2 {
            let output = check(graph, "8388608", flags).exec_with_output().unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains("hit=false"), "{stderr}");
            assert!(
                !stderr.contains("recorded virtual command receipt"),
                "{stderr}"
            );
        }
    };
    // An ordinary write to the release profile breaks its history. A
    // later supervisor must not adopt that generation from disk.
    virtual_cargo(&p, "vfs")
        .cwd(temp.path())
        .env("CARGO_HOME", &home)
        .env("CARGO_INCREMENTAL", "1")
        .args(&[
            "--config",
            "virtual-paths.private-budget=8388608",
            "--replay",
            &graph,
            "--",
            "check",
            "-q",
            "--frozen",
            "--release",
            "-p",
            "other",
        ])
        .run();
    expect_unrecorded(&graph, &["--release", "-p", "other"]);
    check(&graph, "0", args)
        .with_status(101)
        .with_stderr_contains("[..]private-budget requires[..]")
        .run();
    check(&graph, "8388608", &["-p", "app", "--no-default-features"])
        .with_status(101)
        .with_stderr_contains("[..]unresolved module or unlinked crate `base`[..]")
        .run();
    p.change_file("base/src/sub.rs", "pub const X:u16=9;");
    check(&export(), "8388608", args)
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
    p.change_file("base/src/sub.rs", "pub const X:u8=17;");
    let fixed = export();
    expect(&fixed, args, "recorded virtual command receipt");
    expect(&fixed, args, "hit=true");
    p.change_file("other/src/lib.rs", "pub const VALUE:u8=2;");
    let changed = export();
    expect(&changed, args, "recorded virtual command receipt");
    expect(
        &changed,
        &["-p", "other"],
        "recorded virtual command receipt",
    );
    expect(&changed, args, "hit=true");
    let product = walkdir::WalkDir::new(temp.path().join("target/debug/build/base"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.path().extension().is_some_and(|ext| ext == "rmeta"))
        .unwrap()
        .into_path();
    let stamp = product.metadata().unwrap().modified().unwrap();
    let mut bytes = fs::read(&product).unwrap();
    bytes[0] ^= 1;
    fs::write(&product, bytes).unwrap();
    fs::File::open(&product)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    expect_unrecorded(&changed, args);
    expect(&changed, &["-p", "other"], "hit=true");
}

#[cargo_test]
fn binary_receipt_requires_the_root_and_its_library() {
    if !receipts_supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", "[workspace]\nmembers=['base']\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nbase={path='base'}")
        .file("src/main.rs", "fn main(){let _:u8=base::sub::X;} fn unused(){}")
        .file("base/Cargo.toml", "[package]\nname='base'\nversion='1.0.0'\nedition='2024'")
        .file("base/src/lib.rs", "pub mod sub;")
        .file("base/src/sub.rs", "pub const X:u8=1;")
        .build();
    p.cargo("generate-lockfile").run();
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let export = || {
        let output = virtual_cargo(&p, "vfs --export")
            .env("CARGO_HOME", temp.path().join("home"))
            .exec_with_output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let graph = export();
    let check = |id: &str| replay(&p, temp.path(), id, "8388608", &["--bin", "app"]);
    let run = || {
        let output = check(&graph).exec_with_output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert!(output.stdout.is_empty(), "{:?}", output.stdout);
        assert!(
            stderr.contains("function `unused` is never used"),
            "{stderr}"
        );
        stderr
    };
    let cold = run();
    let hit = run();
    assert!(cold.contains("recorded virtual command receipt"), "{cold}");
    assert!(hit.contains("hit=true"), "{hit}");
    let diagnostics = |stderr: &str| {
        stderr
            .split_inclusive('\n')
            .filter(|line| !line.contains("cargo::context::virtual_paths::proof"))
            .collect::<String>()
    };
    assert_eq!(diagnostics(&cold), diagnostics(&hit));

    // Start a separate profile with a valid library generation. Only build
    // base so the binary check would have exactly the expected two units.
    let occupied = temp.path().join("occupied");
    p.change_file("src/lib.rs", "");
    let library = export();
    fs::remove_file(p.root().join("src/lib.rs")).unwrap();
    let existing = |id: &str, flags: &[&str]| {
        let output = replay(&p, temp.path(), id, "8388608", flags)
            .env("CARGO_TARGET_DIR", &occupied)
            .env("CARGO_INCREMENTAL", "0")
            .exec_with_output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        stderr
    };
    let prior = existing(&library, &["--lib", "-p", "base"]);
    assert!(
        prior.contains("recorded virtual command receipt"),
        "{prior}"
    );
    let declined = existing(&graph, &["--bin", "app"]);
    assert!(declined.contains("hit=false"), "{declined}");
    assert!(
        !declined.contains("recorded virtual command receipt"),
        "{declined}"
    );
    for package in ["app", "base"] {
        let units = occupied.join("debug/build").join(package);
        assert_eq!(fs::read_dir(units).unwrap().count(), 1, "{package}");
    }

    let product = walkdir::WalkDir::new(temp.path().join("target/debug/build/app"))
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.path().extension().is_some_and(|ext| ext == "rmeta"))
        .unwrap()
        .into_path();
    fs::remove_file(product).unwrap();
    let repaired = run();
    assert!(repaired.contains("hit=false"), "{repaired}");
    assert!(!repaired.contains("recorded virtual command receipt"));
    p.change_file("base/src/sub.rs", "pub const X:u16=1;");
    check(&export())
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
}
