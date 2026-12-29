//! Incremental state stays private after a worktree restores a finished unit.
use crate::prelude::*;
use cargo_test_support::{Execs, Project, paths, project};

const BUDGET: &str = "CARGO_STORAGE_BUILD_CACHE_SEED_BYTES";
const CLONED: &str = "[..]cloned private incremental seed[..]";
const CAPTURED: &str = "[..]captured private incremental seed[..]";
const COMPILED: &str = "[RUNNING] [..]rustc --crate-name demo [..]";

pub(crate) fn supported() -> bool {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    let version = std::process::Command::new("rustc")
        .arg("-V")
        .output()
        .unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let version = semver::Version::parse(version.split_whitespace().nth(1).unwrap()).unwrap();
    if (version.major, version.minor) < (1, 102) {
        return false;
    }
    let path = if let Some(tool) = option_env!("CFG_BWRAP") {
        Path::new(tool).to_owned()
    } else {
        let Ok(tool) = cargo_util::paths::resolve_executable(Path::new("bwrap"))
            .and_then(|p| p.canonicalize().map_err(Into::into))
        else {
            return false;
        };
        if tool.file_name().is_none_or(|n| n != "bwrap")
            || !tool.ancestors().all(|p| {
                p.symlink_metadata().is_ok_and(|m| {
                    m.uid() == 0
                        && !m.is_symlink()
                        && (m.mode() & 0o022 == 0 || (m.is_dir() && m.mode() & 0o1000 != 0))
                })
            })
        {
            return false;
        }
        tool
    };
    path.is_absolute()
        && path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.mode() & 0o6000 == 0)
        && crate::virtual_paths::supported()
}

pub(crate) fn checkout(dir: &str, binary: bool) -> Project {
    // Give the compiler enough work for admission to the store.
    let large: String = (0..2048)
        .map(|i| format!("pub fn f{i}(n: u32) -> u32 {{ n + {i} }}\n"))
        .collect();
    let p = project().at(dir)
        .file("Cargo.toml", "[package]\nname='demo'\nversion='1.0.0'\nedition='2024'\n[profile.dev]\ntrim-paths='all'")
        .file("src/large.rs", &large);
    if binary {
        p.file(
            "src/main.rs",
            "pub mod large; fn main(){ println!(\"before\"); }",
        )
        .build()
    } else {
        p.file("src/lib.rs", "pub mod large; pub fn value() -> u32 { 1 }")
            .file(
                "src/main.rs",
                "fn main(){ println!(\"{}\",demo::value()); }",
            )
            .build()
    }
}

fn build(p: &Project, mode: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{mode} -v -Zbuild-cache"));
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
        .env("CARGO_INCREMENTAL", "1")
        .env(BUDGET, "268435456")
        .env(
            "CARGO_LOG",
            "cargo::compiler::seed=debug,cargo::shared_storage::build_cache=debug",
        );
    cmd
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn private_binary_edit_preserves_real_workspace_paths() {
    if !supported() {
        return;
    }
    build(&checkout("one", true), "build")
        .env("CARGO_TARGET_DIR", paths::root().join("first-target"))
        .with_stderr_contains(CAPTURED)
        .run();
    let other = checkout("two", true);
    let target = paths::root().join("other-target");
    // A concurrent collector must not change this unit's identity.
    let lock = std::fs::File::open(paths::cargo_home().join(".physical-seeds-v1/.lock")).unwrap();
    lock.try_lock().unwrap();
    build(&other, "build")
        .env("CARGO_TARGET_DIR", &target)
        .with_stderr_does_not_contain(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();
    drop(lock);
    other.change_file(
        "src/main.rs",
        r#"
        pub mod large;
        fn main(){println!("{} {}", env!("CARGO_MANIFEST_DIR"), file!());}
    "#,
    );
    build(&other, "build")
        .env("CARGO_TARGET_DIR", &target)
        .env("__CARGO_TEST_FORCE_ARGFILE", "1")
        .with_stderr_contains(CLONED)
        .with_stderr_does_not_contain(CAPTURED)
        .run();
    other
        .process(target.join("debug/demo"))
        .with_stdout_data("[ROOT]/two src/main.rs\n")
        .run();
    let dep = walkdir::WalkDir::new(target.join("debug/build/demo"))
        .into_iter()
        .map(Result::unwrap)
        .find(|e| e.path().extension().is_some_and(|ext| ext == "d"))
        .unwrap();
    let contents = std::fs::read_to_string(dep.path()).unwrap();
    assert!(!contents.contains(".physical-seeds-v1"));
    assert!(contents.contains(target.to_str().unwrap()));
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn physical_pwd_matches_the_compiler_and_remains_fresh() {
    if !supported() {
        return;
    }
    let p = checkout("nested", true);
    p.change_file(
        "src/main.rs",
        r#"pub mod large; fn main(){ println!("{}", env!("PWD")); }"#,
    );
    let run = || {
        let mut cmd = build(&p, "build");
        cmd.cwd(p.root().join("src"))
            .env("PWD", p.root().join("src"));
        cmd
    };
    run()
        .with_stderr_contains("[..]-Zremap-cwd-prefix[..]")
        .run();
    p.process(p.bin("demo"))
        .with_stdout_data("[ROOT]/nested\n")
        .run();
    run().with_stderr_does_not_contain(COMPILED).run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn diagnostic_paths_refer_to_real_output_files() {
    if !supported() {
        return;
    }
    let p = checkout("long-type", true);
    let ty = format!("{}u32{}", "Option<".repeat(100), ">".repeat(100));
    p.change_file(
        "src/main.rs",
        &format!("fn main() {{ let x: {ty} = None; let _: bool = x; }}"),
    );
    build(&p, "build")
        .with_status(101)
        .with_stderr_contains("[..]-Zremap-cwd-prefix[..]")
        .with_stderr_contains(
            "[..]written to '[ROOT]/long-type/target/debug/build/demo/[..].long-type-[..].txt'[..]",
        )
        .run();
    assert!(
        p.glob("target/debug/build/demo/*/out/*.long-type-*.txt")
            .next()
            .unwrap()
            .unwrap()
            .is_file()
    );
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn nested_cargo_home_keeps_the_ordinary_compiler_view() {
    if !supported() {
        return;
    }
    let p = checkout("nested-home", true);
    build(&p, "build")
        .env("CARGO_HOME", p.root().join(".cargo"))
        .with_stderr_does_not_contain("[..]-Zremap-cwd-prefix[..]")
        .with_stderr_does_not_contain(CAPTURED)
        .run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn inherited_out_dir_retains_the_ordinary_cache_identity() {
    if !supported() {
        return;
    }
    build(&checkout("producer", true), "build")
        .env(BUDGET, "0")
        .run();
    build(&checkout("consumer", true), "build")
        .env("OUT_DIR", paths::root())
        .with_stderr_does_not_contain(COMPILED)
        .run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn scripts_with_directives_only_are_bound_to_their_actual_outputs() {
    if !supported() {
        return;
    }
    let app = |name| {
        let p = checkout(name, true);
        p.change_file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo:rerun-if-env-changed=SETTING");
                println!("cargo:rustc-cfg=incremental=\"custom\"");
                println!("cargo:rustc-env=VALUE={}", std::env::var("SETTING").unwrap());
            }
        "#,
        );
        p.change_file(
            "src/main.rs",
            r#"pub mod large; fn main(){ println!("{}", env!("VALUE")); }"#,
        );
        p
    };
    let run = |p: &Project, setting| {
        let mut cmd = build(p, "build");
        cmd.env("SETTING", setting);
        cmd
    };
    run(&app("producer"), "one")
        .with_stderr_contains(CAPTURED)
        .run();
    for (id, value) in [("same", "one"), ("different", "two")] {
        let p = app(id);
        run(&p, "one").with_stderr_does_not_contain(COMPILED).run();
        p.change_file(
            "src/main.rs",
            r#"pub mod large; fn main(){ println!("now {}", env!("VALUE")); }"#,
        );
        let mut edit = run(&p, value);
        if value == "one" {
            edit.with_stderr_contains(CLONED);
        } else {
            edit.with_stderr_does_not_contain(CLONED);
        }
        edit.run();
        p.process(p.bin("demo"))
            .with_stdout_data(format!("now {value}\n"))
            .run();
    }
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn generated_source_uses_the_original_compiler_remaps() {
    if !supported() {
        return;
    }
    let p = checkout("generated", true);
    p.change_file(
        "build.rs",
        r#"
        fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            std::fs::write(out.join("gen.rs"), "file!()").unwrap();
        }
    "#,
    );
    p.change_file("src/main.rs", r#"
        pub mod large;
        fn main() {
            let name = include!(concat!(env!("OUT_DIR"), "/gen.rs"));
            assert!(name.starts_with("/cargo/build-dir/") || name.starts_with("/cargo/out/"), "{name}");
        }
    "#);
    build(&p, "build")
        .with_stderr_does_not_contain("[..]-Zremap-cwd-prefix[..]")
        .with_stderr_does_not_contain(CAPTURED)
        .run();
    p.process(p.bin("demo")).run();
    let original = p.read_file("src/main.rs");
    for n in 1..=2 {
        p.change_file("src/main.rs", &format!("{original}\n// edit {n}"));
        build(&p, "build").with_stderr_contains(COMPILED).run();
    }
    p.change_file("src/main.rs", &original);
    build(&p, "build")
        .with_stderr_does_not_contain(COMPILED)
        .run();
    p.process(p.bin("demo")).run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn scripted_pwd_is_never_replaced_by_the_wrapper() {
    if !supported() {
        return;
    }
    let p = checkout("pwd", true);
    p.change_file(
        "build.rs",
        r#"fn main() { println!("cargo:rustc-env=PWD=from-script"); }"#,
    );
    p.change_file(
        "src/main.rs",
        r#"pub mod large; fn main(){ println!("{}", env!("PWD")); }"#,
    );
    build(&p, "build")
        .with_stderr_does_not_contain("[..]-Zremap-cwd-prefix[..]")
        .run();
    p.process(p.bin("demo"))
        .with_stdout_data("from-script\n")
        .run();
}

#[cargo_test(nightly, reason = "uses multiple-build-scripts")]
fn second_script_has_generated_sources() {
    if !supported() {
        return;
    }
    let p = checkout("multi", true);
    let manifest = p
        .read_file("Cargo.toml")
        .replace("[package]", "[package]\nbuild=['a.rs', 'b.rs']");
    p.change_file(
        "Cargo.toml",
        &format!("cargo-features=['multiple-build-scripts']\n{manifest}"),
    );
    p.change_file("a.rs", "fn main() {}");
    p.change_file(
        "b.rs",
        r#"fn main(){
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        std::fs::write(out.join("gen.rs"), "file!()").unwrap();
    }"#,
    );
    p.change_file(
        "src/main.rs",
        r#"pub mod large; fn main(){
        let path = include!(concat!(env!("b_OUT_DIR"), "/gen.rs"));
        assert!(path.starts_with("/cargo/"), "{path}");
    }"#,
    );
    build(&p, "build")
        .masquerade_as_nightly_cargo(&["build-cache", "multiple-build-scripts"])
        .with_stderr_does_not_contain("[..]-Zremap-cwd-prefix[..]")
        .run();
    p.process(p.bin("demo")).run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn first_library_edit_rebuilds_its_consumer() {
    if !supported() {
        return;
    }
    build(&checkout("first", false), "build")
        .with_stderr_contains(CAPTURED)
        .run();
    let other = checkout("other", false);
    build(&other, "build")
        .with_stderr_does_not_contain(COMPILED)
        .run();
    other.change_file("src/lib.rs", "pub mod large; pub fn value() -> u32 { 2 }");
    build(&other, "build").with_stderr_contains(CLONED).run();
    other
        .process(other.bin("demo"))
        .with_stdout_data("2\n")
        .run();
    other.change_file("src/lib.rs", "pub mod large; pub fn value() -> u32 { 3 }");
    build(&other, "build")
        .with_stderr_does_not_contain(CLONED)
        .run();
    other
        .process(other.bin("demo"))
        .with_stdout_data("3\n")
        .run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn unpacked_test_first_edit_reuses_private_session() {
    if !supported() {
        return;
    }
    let run = |p: &Project| {
        let mut cmd = build(p, "test --lib");
        cmd.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked");
        cmd
    };
    let initial = |name| {
        let p = checkout(name, false);
        p.change_file(
            "src/lib.rs",
            "pub mod large; #[test] fn before() { assert_eq!(large::f5(0),5); }",
        );
        p
    };
    run(&initial("first")).with_stderr_contains(CAPTURED).run();
    let other = initial("other");
    run(&other).with_stderr_does_not_contain(COMPILED).run();
    let companions: Vec<_> = other
        .glob("target/debug/build/demo/*/out/*.dwo")
        .map(|p| p.unwrap().file_name().unwrap().to_owned())
        .collect();
    other.change_file(
        "src/lib.rs",
        "pub mod large; #[test] fn changed() { assert_eq!(large::f5(1),6); }",
    );
    run(&other)
        .with_stderr_contains(CLONED)
        .with_stdout_contains("test changed ... ok")
        .run();
    // rustc gives a rebuilt codegen unit a fresh random suffix. Only a
    // compiler reusing a previous object references the old debug file.
    let program = other
        .glob("target/debug/build/demo/*/out/demo-*")
        .map(Result::unwrap)
        .find(|p| p.extension().is_none())
        .unwrap();
    let binary = std::fs::read(program).unwrap();
    assert!(
        companions
            .iter()
            .any(|name| memchr::memmem::find(&binary, name.as_encoded_bytes()).is_some())
    );
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn macro_consumer_retries_from_an_immutable_seed_after_a_type_error() {
    macro_consumer_retry(build);
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test(nightly, reason = "incremental proc macro builds")]
fn virtual_macro_consumer_retries_after_a_type_error() {
    macro_consumer_retry(|p, mode| crate::virtual_seeds::codegen_command(p, 268_435_456, mode));
}

fn macro_consumer_retry(build: impl Fn(&Project, &str) -> Execs) {
    use super::macros;

    if !supported() {
        return;
    }
    let member = |name| {
        let p = macros::worktree(name, "42");
        let mut manifest = std::fs::read_to_string(p.root().join("Cargo.toml")).unwrap();
        manifest.push_str("\n[workspace]\nmembers=['consumer','probe']\n");
        p.change_file("Cargo.toml", &manifest);
        let large: String = (0..2048)
            .map(|i| format!("pub fn f{i}(n: u32) -> u32 {{ n + {i} }}\n"))
            .collect();
        p.change_file("consumer/src/large.rs", &large);
        p.change_file(
            "consumer/src/lib.rs",
            "pub mod large; pub fn value() -> u32 { probe::value!() }",
        );
        p
    };
    let mode = "build -p consumer";
    build(&member("one"), mode)
        .with_stderr_contains(CAPTURED)
        .run();
    let second = member("two");
    build(&second, mode)
        .with_stderr_does_not_contain(macros::CONSUMER)
        .run();
    second.change_file(
        "consumer/src/lib.rs",
        "pub mod large; pub fn value() -> bool { probe::value!() }",
    );
    build(&second, mode)
        .with_status(101)
        .with_stderr_contains(CLONED)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
    second.change_file(
        "consumer/src/lib.rs",
        "pub mod large; pub fn value() -> u32 { probe::value!() + 1 }",
    );
    build(&second, mode)
        .with_stderr_contains(CLONED)
        .with_stderr_does_not_contain(CAPTURED)
        .run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn failed_first_edit_without_a_seed_keeps_the_retry_private() {
    if !supported() {
        return;
    }
    let run = |p: &Project| {
        let mut cmd = build(p, "build");
        // Deliberately too small for a capture.
        cmd.env(BUDGET, "1024");
        cmd
    };
    run(&checkout("producer", true))
        .with_stderr_does_not_contain(CAPTURED)
        .run();
    let p = checkout("consumer", true);
    run(&p).with_stderr_does_not_contain(COMPILED).run();
    p.change_file("src/main.rs", "fn main( {");
    run(&p)
        .with_status(101)
        .with_stderr_does_not_contain(CLONED)
        .run();
    let corrected = "pub mod large; fn main(){ println!(\"fixed\"); }";
    p.change_file("src/main.rs", corrected);
    run(&p).with_stderr_contains(COMPILED).run();
    p.process(p.bin("demo")).with_stdout_data("fixed\n").run();
    // A fresh worktree cannot hit a local edit, even after the retry.
    let third = checkout("third", true);
    third.change_file("src/main.rs", corrected);
    run(&third).with_stderr_contains(COMPILED).run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn damaged_private_object_is_never_installed() {
    if !supported() {
        return;
    }
    build(&checkout("first", true), "build")
        .with_stderr_contains(CAPTURED)
        .run();
    let other = checkout("other", true);
    build(&other, "build")
        .with_stderr_does_not_contain(COMPILED)
        .run();
    let object = walkdir::WalkDir::new(paths::cargo_home().join(".physical-seeds-v1"))
        .into_iter()
        .map(Result::unwrap)
        .find(|e| e.path().extension().is_some_and(|ext| ext == "o"))
        .unwrap();
    let mut bytes = std::fs::read(object.path()).unwrap();
    bytes[0] ^= 1;
    std::fs::write(object.path(), bytes).unwrap();
    other.change_file(
        "src/main.rs",
        "pub mod large; fn main(){println!(\"edited\");}",
    );
    build(&other, "build")
        .with_stderr_contains("[..]incremental seed checksum mismatch[..]")
        .with_stderr_does_not_contain(CLONED)
        .run();
    other
        .process(other.bin("demo"))
        .with_stdout_data("edited\n")
        .run();
}

#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn untrusted_budget_and_opt_out() {
    if !supported() {
        return;
    }
    let p = checkout("project", true);
    build(&p, "build")
        .env(BUDGET, "0")
        .with_stderr_does_not_contain("[..]-Zremap-cwd-prefix[..]")
        .run();
    assert!(!paths::cargo_home().join(".physical-seeds-v1").exists());
    p.change_file(
        ".cargo/config.toml",
        "[storage]\nbuild-cache-seed-bytes=1024",
    );
    build(&p, "build")
        .env_remove(BUDGET)
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-seed-bytes must be configured by the user",
        )
        .run();
}
