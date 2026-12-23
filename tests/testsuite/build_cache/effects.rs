//! What Cargo observes about build scripts.

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

/// Create a package with a build script that runs `body`.
fn package(root: &str, body: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "member"
            version = "0.1.0"
            edition = "2021"
            [profile.dev]
            trim-paths = "all"
            "#,
        )
        .file("src/lib.rs", "")
        .file("input", "42")
        .file("build.rs", &script(body))
        .build()
}

fn script(body: &str) -> String {
    format!(
        r#"
        #![allow(unused_imports, unused_variables)]
        use std::path::{{Path, PathBuf}};
        use std::process::Command;
        fn main() {{
            println!("cargo::rerun-if-changed=build.rs");
            let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            {body}
        }}
        "#
    )
}

fn cargo(p: &Project) -> Execs {
    let mut cmd = p.cargo("check -v -Zbuild-cache");
    cmd.masquerade_as_nightly_cargo(&["build-cache"]);
    cmd
}

const NOTE: &str =
    "[NOTE] the build script of `member v0.1.0 ([ROOT]/[..])` runs in every worktree because it";

fn accepts(name: &str, body: &str) {
    cargo(&package(name, body))
        .with_stderr_does_not_contain("[..]runs in every worktree because[..]")
        .run();
}

fn withholds(name: &str, body: &str, reason: &str) {
    cargo(&package(name, body))
        .with_stderr_contains(format!("{NOTE} {reason}"))
        .run();
}

#[cargo_test]
fn inputs_that_can_be_compared() {
    accepts("nothing", "");
    accepts(
        "package",
        r#"
        std::fs::read("input").unwrap();
        assert!(!Path::new("missing").exists());
        assert_eq!(std::fs::read_dir("src").unwrap().count(), 1);
        "#,
    );
    accepts(
        "output",
        r#"
        assert!(Command::new("mkdir").arg("-p").arg(out.join("dir")).status().unwrap().success());
        let echo = "echo text > /dev/fd/3";
        let file = std::fs::File::create(out.join("shell")).unwrap();
        let status = Command::new("sh").args(["-c", &format!("exec 3>&1; {echo}")]).stdout(file).status();
        assert!(status.unwrap().success());
        std::fs::write(out.join("a"), "text").unwrap();
        std::fs::rename(out.join("a"), out.join("dir/b")).unwrap();
        std::fs::read(out.join("dir/b")).unwrap();
        "#,
    );
    accepts(
        "temporary",
        r#"
        let file = std::env::temp_dir().join("scratch");
        std::fs::write(&file, "text").unwrap();
        std::fs::remove_file(file).unwrap();
        "#,
    );
    accepts(
        "program",
        r#"
        let rustc = std::env::var_os("RUSTC").unwrap();
        assert!(Command::new(rustc).arg("-vV").output().unwrap().status.success());
        assert!(Command::new("true").status().unwrap().success());
        "#,
    );
    std::fs::write(paths::root().join("elsewhere"), "").unwrap();
    accepts(
        "elsewhere-user",
        &format!(
            "std::fs::read({:?}).unwrap();",
            paths::root().join("elsewhere")
        ),
    );
}

#[cargo_test]
fn report_names_the_build_script() {
    let p = package("private", r#"std::fs::write("generated", "").unwrap();"#);
    let output = cargo(&p)
        .masquerade_as_nightly_cargo(&["build-analysis", "build-cache"])
        .args(&["-Zbuild-analysis", "--config", "storage.history=true"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .run();
    let log = String::from_utf8(output.stderr).unwrap();
    let mut units = log.lines().filter_map(|line| {
        let json = line.split_once("build-cache-unit-v1 ")?.1;
        Some(serde_json::from_str::<serde_json::Value>(json).unwrap())
    });
    assert!(
        units.any(|unit| unit["publication"] == "unsupported-script"),
        "{log}"
    );
    p.cargo("report cache -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_stdout_contains("Results kept local")
        .with_stdout_does_not_contain("Not shared because of a macro")
        .with_stdout_contains("[..]member@0.1.0: its build script changed [..]generated[..]")
        .run();
}

#[cargo_test]
fn effects_on_other_programs() {
    withholds(
        "write",
        r#"std::fs::write("generated", "").unwrap();"#,
        "changed `[ROOT]/write/generated`",
    );
    withholds(
        "directory",
        r#"std::fs::create_dir("generated").unwrap();"#,
        "changed `[ROOT]/directory/generated`",
    );
    withholds(
        "link",
        r#"
        std::os::unix::fs::symlink(std::env::current_dir().unwrap(), out.join("link")).unwrap();
        std::fs::write(out.join("link/generated"), "").unwrap();
        "#,
        "changed `[ROOT]/link/target/debug/build/[..]/out/link/generated`",
    );
    withholds(
        "socket",
        r#"std::net::UdpSocket::bind("127.0.0.1:0").unwrap();"#,
        "opened a socket",
    );
}

#[cargo_test]
fn dependence_on_the_worktree() {
    // Cargo adapts the output to the next worktree.
    accepts(
        "stdout",
        r#"println!("cargo::rustc-env=DIR={}", std::env::var("CARGO_MANIFEST_DIR").unwrap());"#,
    );
    withholds(
        "file",
        r#"std::fs::write(out.join("a"), std::env::var("CARGO_MANIFEST_DIR").unwrap()).unwrap();"#,
        "wrote the location `[ROOT]/file`",
    );
    withholds(
        "search",
        r#"
        let start = std::env::current_dir().unwrap();
        assert!(start.ancestors().all(|dir| !dir.join("marker").exists()));
        "#,
        "searched above the worktree for `marker`",
    );
    withholds(
        "siblings",
        r#"std::fs::read_dir("..").unwrap().count();"#,
        "searched above the worktree for `[ROOT]`",
    );
}

#[cargo_test]
fn incomplete_observation() {
    withholds(
        "background",
        r#"
        use std::process::Stdio;
        Command::new("sleep").arg("5")
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().unwrap();
        "#,
        "could not be observed",
    );
}

/// The checksum already identifies the files of the package.
#[cargo_test]
fn registry_package() {
    Package::new("regdep", "0.1.0")
        .file(
            "build.rs",
            &script(
                r#"
                std::fs::read("src/lib.rs").unwrap();
                std::fs::write(out.join("a"), std::env::var("CARGO_MANIFEST_DIR").unwrap()).unwrap();
                "#,
            ),
        )
        .file("src/lib.rs", "")
        .publish();
    let p = package("app", "");
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[dependencies]\nregdep = \"0.1\"\n"),
    );
    cargo(&p)
        .with_stderr_does_not_contain("[..]runs in every worktree because[..]")
        .run();
}

#[cargo_test]
fn policy_of_the_workspace() {
    let p = package("app", r#"std::fs::write("generated", "").unwrap();"#);
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.member]\nshare = false\n"),
    );
    cargo(&p)
        .with_stderr_does_not_contain("[..]runs in every worktree because[..]")
        .run();
}
