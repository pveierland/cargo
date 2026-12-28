//! Physical runtime builds and advisory executable inspection.

use crate::prelude::*;
use crate::virtual_paths::supported;
use cargo_test_support::{Execs, Project, project};

fn cargo(p: &Project, args: &str) -> Execs {
    let mut cmd = p.cargo(args);
    cmd.arg("-Zvirtual-paths")
        .masquerade_as_nightly_cargo(&["virtual-paths"]);
    cmd
}

fn host(p: &Project, args: &str) -> Execs {
    let mut cmd = cargo(p, args);
    cmd.args(&["--config", "virtual-paths.runtime='host'"]);
    cmd
}

fn executable() -> Project {
    project().at("runtime paths")
        .file("Cargo.toml","[package]\nname='probe'\nversion='1.0.0'\nedition='2024'\n[workspace]")
        .file("data","hello")
        .file("src/main.rs", r#"
            fn main() {
                let dir = env!("CARGO_MANIFEST_DIR");
                let text = std::fs::read_to_string(format!("{dir}/data")).unwrap();
                println!("{dir} {text}");
                if let Some(arg) = std::env::args().nth(1) { println!("{arg}"); }
            }
            #[test]
            fn runtime_read() {
                assert_eq!(std::env::current_dir().unwrap(), std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
                main();
            }
        "#).build()
}

#[cargo_test]
fn host_rebuilds_for_standalone_launch_and_preserves_arguments() {
    if !supported() {
        return;
    }
    let p = executable();
    cargo(&p, "run")
        .with_stdout_data("/cargo/source hello\n")
        .run();
    host(&p, "run")
        .args(&["--", "/cargo/source/unchanged"])
        .with_stdout_data("[ROOT]/runtime paths hello\n/cargo/source/unchanged\n")
        .run();
    p.process(p.bin("probe"))
        .with_stdout_data("[ROOT]/runtime paths hello\n")
        .run();
    host(&p, "test")
        .with_stdout_contains("test runtime_read ... ok")
        .run();
    host(&p, "bench --no-run").run();
    cargo(&p, "run")
        .args(&["--config", "virtual-paths.runtime='layout'"])
        .with_stdout_data("/cargo/source hello\n")
        .run();
    host(&p, "build").run();
    p.change_file("data", "new");
    p.process(p.bin("probe"))
        .with_stdout_data("[ROOT]/runtime paths new\n")
        .run();
}

#[cargo_test]
fn host_does_not_bypass_virtual_constraints() {
    if !supported() {
        return;
    }
    let p = executable();
    for option in [
        "snapshot=true",
        "restricted=true",
        "inputs.data='data'",
        "source-id='invalid'",
    ] {
        let key = option.split(['=', '.']).next().unwrap();
        host(&p, "build")
            .arg("--config")
            .arg(format!("virtual-paths.{option}"))
            .with_status(101)
            .with_stderr_contains(&format!(
                "[..]cannot be combined with virtual-paths.{key}[..]"
            ))
            .run();
    }
    host(&p, "vfs")
        .with_status(101)
        .with_stderr_contains("[..]select virtual-paths.runtime = 'layout'[..]")
        .run();
    host(&p, "vfs --replay invalid")
        .args(&["--", "build"])
        .with_status(101)
        .with_stderr_contains("[..]cannot replay a virtual graph[..]")
        .run();
    cargo(&p, "vfs --session")
        .arg("--")
        .arg(crate::utils::cargo_exe())
        .args(&[
            "build",
            "-Zvirtual-paths",
            "--config",
            "virtual-paths.runtime='host'",
        ])
        .with_status(101)
        .with_stderr_contains("[..]requires a top-level build outside a virtual layout[..]")
        .run();
    cargo(&p, "build")
        .args(&["--config", "virtual-paths.runtime='rewrite'"])
        .with_stderr_contains("[..]unknown variant `rewrite`, expected `layout` or `host`[..]")
        .with_status(101)
        .run();
}

#[cargo_test]
fn inspect_loadable_prefixes_without_executing_or_rewriting() {
    if !supported() {
        return;
    }
    let p = executable();
    let cmd = |args| {
        let mut c = cargo(&p, args);
        c.args(&["--config", "virtual-paths.root='/custom-vfs'"]);
        c
    };
    cmd("build").run();
    let path = p.bin("probe");
    let before = std::fs::read(&path).unwrap();
    let inspect = || {
        let out = cmd("vfs --map runtime --artifact /custom-vfs/build/debug/probe")
            .exec_with_output()
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        report["matched_prefixes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == "/custom-vfs/source")
    };
    assert!(inspect());
    assert_eq!(before, std::fs::read(&path).unwrap());
    host(&p, "build").run();
    assert!(!inspect());
    cmd("vfs --map runtime")
        .with_status(101)
        .with_stderr_contains("[..]requires --artifact PATH[..]")
        .run();
    cmd("vfs --map runtime --artifact /custom-vfs/source/data")
        .with_status(101)
        .with_stderr_contains("[..]expected a canonical virtual path[..]")
        .run();
}

#[cargo_test]
fn host_override_accepts_workspace_tuning() {
    if !supported() {
        return;
    }
    let p = executable();
    p.change_file(
        ".cargo/config.toml",
        r#"
        [virtual-paths]
        root = "/cargo"
        runtime = "layout"
        discover = true
        workers = 2
        seed-budget = 65536
        commands = ["run"]
    "#,
    );
    host(&p, "run")
        .with_stdout_data("[ROOT]/runtime paths hello\n")
        .run();
}

#[cargo_test]
fn layout_session_overrides_workspace_runtime_for_nested_cargo() {
    if !supported() {
        return;
    }
    let p = executable();
    p.change_file(".cargo/config.toml", "[virtual-paths]\nruntime='host'");
    cargo(&p, "vfs --session")
        .args(&["--config", "virtual-paths.runtime='layout'", "--"])
        .arg(crate::utils::cargo_exe())
        .arg("run")
        .with_stdout_data("/cargo/source hello\n")
        .run();
}

#[cargo_test]
fn replay_forwards_layout_override_to_captured_and_inherited_config() {
    if !supported() {
        return;
    }
    let p = executable();
    p.change_file(".cargo/config.toml", "[virtual-paths]\nruntime='host'");
    p.cargo("generate-lockfile").run();
    let id = cargo(&p, "vfs --export").exec_with_output().unwrap().stdout;
    for inherited in [false, true] {
        let mut replay = cargo(&p, "vfs");
        replay.arg("--replay");
        if inherited {
            replay.env("CARGO_VIRTUAL_PATHS_RUNTIME", "host");
        }
        replay
            .arg(std::str::from_utf8(&id).unwrap().trim())
            .args(&["--config", "virtual-paths.runtime='layout'", "--", "run"])
            .with_stdout_data("/cargo/source hello\n")
            .run();
    }
}
