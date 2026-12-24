//! Reuse of linked results in shells with another `PATH`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::environment::{program, script};
use super::macros::{assert_value, cargo as cached, worktree};
use crate::prelude::*;
use cargo_test_support::{Execs, Project, paths};

const PROBE: &str = "[RUNNING] [..]rustc --crate-name probe [..]";
const APP: &str = "[RUNNING] [..]rustc --crate-name app [..]";

/// Worktrees are next to this directory.
fn tools(name: &str) -> PathBuf {
    paths::root().join("tools").join(name)
}

/// Create a linker driver that runs `body` before the actual one.
fn driver(body: &str) -> PathBuf {
    let directory = tools("driver");
    let cc = cargo_util::paths::resolve_executable(Path::new("cc")).unwrap();
    let body = format!("{body}\nexec {} \"$@\"", cc.display());
    script(&directory, "cc", &body);
    directory
}

fn build(root: &str, front: &[&Path]) -> (Project, Execs) {
    let p = worktree(root, "42");
    let inherited = std::env::var_os("PATH").unwrap();
    let front = front.iter().map(|directory| directory.to_path_buf());
    let path: OsString =
        std::env::join_paths(front.chain(std::env::split_paths(&inherited))).unwrap();
    let mut cmd = cached(&p, "build");
    cmd.env("PATH", path);
    (p, cmd)
}

/// Build a worktree and expect whether it links its own programs.
fn check(root: &str, front: &[&Path], links: bool) {
    let (p, mut cmd) = build(root, front);
    if links {
        cmd.with_stderr_contains(PROBE).with_stderr_contains(APP);
    } else {
        cmd.with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]");
    }
    cmd.run();
    assert_value(&p, 42);
}

/// Neither an unrelated directory nor the order of others matters.
#[cargo_test]
fn unrelated_directory() {
    let unrelated = program(&tools("unrelated"), "some-tool", 0);
    let missing = tools("missing");
    check("first", &[], true);
    check("second", &[&unrelated], false);
    check("third", &[&missing, &unrelated], false);
}

/// The driver runs another program if it exists.
#[cargo_test]
fn program_of_the_linker() {
    let driver = driver("link-helper >/dev/null 2>&1");
    let unrelated = program(&tools("unrelated"), "some-tool", 0);
    let helper = program(&tools("helper"), "link-helper", 0);
    let other = program(&tools("other"), "link-helper", 0);
    check("without", &[&driver], true);
    check("still-without", &[&unrelated, &driver], false);
    check("with", &[&helper, &driver], true);
    check("same", &[&unrelated, &helper, &driver], false);
    check("same-first", &[&driver, &helper, &other], false);
    check("other", &[&other, &helper, &driver], true);
    std::fs::remove_file(helper.join("link-helper")).unwrap();
    check("removed", &[&helper, &driver], false);
}

/// Cargo cannot tell which names matter to a program that lists a directory.
#[cargo_test]
fn listed_directory() {
    let listed = program(&tools("listed"), "some-tool", 0);
    let driver = driver(&format!("ls {} >/dev/null", listed.display()));
    let unrelated = program(&tools("unrelated"), "another-tool", 0);
    check("first", &[&driver, &listed], true);
    check("same", &[&driver, &listed], false);
    check("other", &[&unrelated, &driver, &listed], true);
}

/// Another driver is another input, wherever it is found.
#[cargo_test]
fn another_driver() {
    let driver = driver("");
    check("first", &[], true);
    check("second", &[&driver], true);
    check("third", &[&driver], false);
}
