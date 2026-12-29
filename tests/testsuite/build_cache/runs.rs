//! Reuse of build script runs between worktrees.

use std::process::Stdio;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, execs, paths, project};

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
    let Ok(folders) = std::fs::read_dir(version.path().join("out")) else {
        return Vec::new();
    };
    folders.map(|entry| entry.unwrap().path()).collect()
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

#[cargo_test]
fn same_files_from_another_script() {
    executes(&worktree("first", GENERATE, INCLUDE));
    let script = format!("{GENERATE} eprintln!(\"message\");");
    executes(&worktree("second", &script, INCLUDE));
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
    executes(&second);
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
    let count = |p: &Project| {
        cargo(p, "check").with_stderr_contains(RUN).run();
        assert!(folders().is_empty());
    };
    count(&worktree("first", script, ""));
    count(&worktree("second", script, ""));
    count(&worktree("third", script, ""));
}

#[cargo_test]
fn environment() {
    let script = r#"
        if let Ok(value) = std::env::var("SCRIPT_OPTION") {
            std::fs::write(out.join("option"), value).unwrap();
        }
    "#;
    let check = |root: &str, value: Option<&str>| {
        let mut cmd = cargo(&worktree(root, script, ""), "check");
        cmd.env("UNRELATED_OPTION", root);
        if let Some(value) = value {
            cmd.env("SCRIPT_OPTION", value);
        }
        cmd
    };
    check("first", None).with_stderr_contains(RUN).run();
    check("same", None).with_stderr_does_not_contain(RUN).run();
    // The script never told Cargo about the variable.
    check("new", Some("1")).with_stderr_contains(RUN).run();
    check("same-value", Some("1"))
        .with_stderr_does_not_contain(RUN)
        .run();
    check("other-value", Some("2"))
        .with_stderr_contains(RUN)
        .run();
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
fn sharing_policy() {
    let policy = "[workspace.build-cache.package.member]\nshare = false";
    for root in ["first", "second"] {
        let p = worktree(root, GENERATE, INCLUDE);
        p.change_file("Cargo.toml", &format!("{MANIFEST}\n{policy}"));
        executes(&p);
    }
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
