//! A cache hit is cheap. Only the next compatible leaf miss clones a seed.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::prelude::*;
use crate::virtual_paths::supported;
use cargo_test_support::{Execs, Project, paths, project};

const BUDGET: u64 = 268_435_456;
const PRODUCED: &str = "[..]captured private incremental seed[..]";
const CLONED: &str = "[..]cloned private incremental seed[..]";
const COMPILED: &str = "[RUNNING] [..]rustc --crate-name leaf [..]--crate-type lib [..]";
const ORIGINAL: &str = "pub mod large; pub const VALUE: usize = 1;";
const EDIT: &str = "pub mod large; pub const VALUE: usize = 2;";

fn checkout(name: &str) -> Project {
    // Give the cold checker enough work to clear the admission threshold.
    let large: String = (0..8192)
        .map(|i| format!("pub fn f{i}(n: u32) -> u32 {{ n + {i} }}\n"))
        .collect();
    project()
        .at(name)
        .file(
            "Cargo.toml",
            "[package]\nname='leaf'\nversion='1.0.0'\nedition='2024'",
        )
        .file("src/lib.rs", ORIGINAL)
        .file("src/large.rs", &large)
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", leaf::VALUE); }",
        )
        .build()
}

fn check(p: &Project, budget: u64) -> Execs {
    let mut command = p.cargo("check -v -Zvirtual-paths -Zbuild-cache");
    command
        .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"])
        .arg("--config")
        .arg(format!("virtual-paths.seed-budget={budget}"))
        .env("CARGO_INCREMENTAL", "1")
        .env(
            "CARGO_LOG",
            "cargo::compiler::seed=debug,cargo::shared_storage::build_cache=debug",
        );
    command
}

fn store() -> PathBuf {
    paths::cargo_home().join(".virtual-check-seeds-v1")
}

fn graph(root: &Path) -> PathBuf {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "dep-graph.bin")
        .unwrap()
        .into_path()
}

fn restored(name: &str) -> Project {
    let p = checkout(name);
    check(&p, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain(CLONED)
        .run();
    assert!(
        fs::read_dir(p.target_debug_dir().join("incremental"))
            .unwrap()
            .next()
            .is_none()
    );
    p
}

#[cargo_test]
fn metadata_only_test_harness_keeps_ordinary_identity() {
    if !supported() {
        return;
    }
    let p = checkout("check-harness");
    let run = |budget| {
        let mut cmd = check(&p, budget);
        cmd.arg("--tests")
            .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all");
        cmd
    };
    const HARNESS: &str = "[RUNNING] [..]rustc --crate-name leaf [..]--test [..]";
    run(BUDGET).with_stderr_contains(HARNESS).run();
    run(0).with_stderr_does_not_contain(HARNESS).run();
}

#[cargo_test]
fn excluded_primary_check_keeps_the_ordinary_incremental_directory() {
    if !supported() {
        return;
    }
    let p = checkout("excluded");
    check(&p, BUDGET)
        .arg("--lib")
        .env("CARGO_BUILD_CACHE_CHECK_SCOPE", "dependencies")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    assert!(
        !graph(&p.target_debug_dir().join("incremental"))
            .to_string_lossy()
            .contains("leaf-leaf-")
    );
    check(&p, 0)
        .arg("--lib")
        .env("CARGO_BUILD_CACHE_CHECK_SCOPE", "dependencies")
        .with_stderr_does_not_contain(COMPILED)
        .run();
}

#[cargo_test]
fn first_edit_and_following_session_stay_private() {
    if !supported() {
        return;
    }
    let history = |p: &Project| {
        let mut cmd = check(p, BUDGET);
        cmd.masquerade_as_nightly_cargo(&["virtual-paths", "build-cache", "build-analysis"])
            .args(&["-Zbuild-analysis", "--config", "storage.history=true"]);
        cmd
    };
    let producer = checkout("producer");
    history(&producer)
        .arg("--lib")
        .with_stderr_contains(PRODUCED)
        .run();
    let frozen = graph(&store());
    let live = graph(&producer.target_debug_dir().join("incremental"));
    assert_ne!(
        fs::metadata(live).unwrap().ino(),
        fs::metadata(&frozen).unwrap().ino()
    );
    assert_eq!(fs::metadata(&frozen).unwrap().nlink(), 1);
    let original = fs::read(&frozen).unwrap();
    let consumer = restored("consumer");
    consumer.change_file("src/lib.rs", EDIT);
    history(&consumer)
        .arg("--lib")
        .with_stderr_contains(CLONED)
        .with_stderr_contains("[..]measured first incremental seed edit[..]")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    let next = "pub mod large; pub const VALUE: usize = 3;";
    consumer.change_file("src/lib.rs", next);
    check(&consumer, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]keeping existing leaf session private[..]")
        .with_stderr_does_not_contain(CLONED)
        .run();
    assert!(fs::read(&frozen).unwrap() == original);

    // Neither edit should be a shared product, even for another leaf.
    let other = checkout("other");
    for source in [EDIT, next] {
        other.change_file("src/lib.rs", source);
        check(&other, BUDGET)
            .arg("--lib")
            .with_stderr_contains(COMPILED)
            .run();
    }
    // The same library now has a consumer in the graph. Its fresh private
    // fingerprint must not satisfy this request.
    history(&consumer)
        .with_stderr_contains("[..]measured downstream incremental seed rebuild[..]")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();
    let output = consumer
        .cargo("report cache -Zbuild-analysis --format json --redact --all-projects")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .exec_with_output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let seeds = &report["virtual_paths"]["seeds"];
    for name in ["captures", "edits", "downstream_rebuilds"] {
        assert_eq!(seeds[name], 1, "{seeds}");
    }
    for name in [
        "capture_us",
        "restore_us",
        "edit_us",
        "cold_reference_us",
        "downstream_us",
    ] {
        assert!(seeds[name].as_u64().unwrap() > 0, "{seeds}");
    }
    consumer.change_file("src/lib.rs", ORIGINAL);
    check(&consumer, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
}

#[cargo_test]
fn corruption_and_a_smaller_budget_fall_back_to_cold_checks() {
    if !supported() {
        return;
    }
    check(&checkout("producer"), BUDGET)
        .arg("--lib")
        .with_stderr_contains(PRODUCED)
        .run();
    let consumer = restored("corrupt");
    let file = graph(&store());
    let mut data = fs::read(&file).unwrap();
    data[0] ^= 1;
    fs::write(file, data).unwrap();
    consumer.change_file("src/lib.rs", EDIT);
    check(&consumer, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]incremental seed checksum mismatch[..]")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();

    let small = restored("small");
    small.change_file("src/lib.rs", "pub mod large; pub const VALUE: usize = 9;");
    check(&small, 1)
        .arg("--lib")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    assert!(
        fs::read_dir(store())
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == ".lock")
    );
}

#[cargo_test]
fn dependency_content_is_part_of_the_seed_identity() {
    if !supported() {
        return;
    }
    let with_dep = |name| {
        let p = checkout(name);
        let manifest = p.read_file("Cargo.toml");
        p.change_file(
            "Cargo.toml",
            &format!("{manifest}\n[dependencies]\nhelper={{path='helper'}}\n"),
        );
        p.change_file(
            "helper/Cargo.toml",
            "[package]\nname='helper'\nversion='1.0.0'\nedition='2024'",
        );
        p.change_file("helper/src/lib.rs", "pub const N: usize = 1;");
        p.change_file(
            "src/lib.rs",
            "pub mod large; pub const VALUE: usize = helper::N;",
        );
        p
    };
    check(&with_dep("producer"), BUDGET)
        .arg("--lib")
        .with_stderr_contains(PRODUCED)
        .run();
    let consumer = with_dep("consumer");
    check(&consumer, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]compiler_hits=2 compiler_misses=0[..]")
        .run();
    // The artifact path and every --extern argument are still identical.
    consumer.change_file("helper/src/lib.rs", "pub const N: usize = 2;");
    check(&consumer, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]no compatible incremental seed[..]")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();
}

#[cargo_test]
fn busy_store_and_disabling_the_experiment_are_safe() {
    if !supported() {
        return;
    }
    check(&checkout("producer"), BUDGET)
        .arg("--lib")
        .with_stderr_contains(PRODUCED)
        .run();
    let p = restored("busy");
    let lock = fs::File::open(store().join(".lock")).unwrap();
    lock.try_lock().unwrap();
    p.change_file("src/lib.rs", EDIT);
    check(&p, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]incremental seed busy[..]")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();
    drop(lock);
    check(&p, 0)
        .arg("--lib")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
}

#[cargo_test]
fn a_failed_first_edit_can_retry_cold_and_links_are_never_imported() {
    if !supported() {
        return;
    }
    check(&checkout("producer"), BUDGET)
        .arg("--lib")
        .with_stderr_contains(PRODUCED)
        .run();
    let broken = restored("broken");
    broken.change_file("src/lib.rs", r#"compile_error!("broken edit");"#);
    check(&broken, BUDGET)
        .arg("--lib")
        .with_status(101)
        .with_stderr_contains(CLONED)
        .with_stderr_contains("[ERROR] broken edit")
        .with_stderr_does_not_contain("[..]measured first incremental seed edit[..]")
        .run();
    assert!(
        fs::read_dir(broken.target_debug_dir().join("incremental"))
            .unwrap()
            .next()
            .is_none()
    );
    broken.change_file("src/lib.rs", EDIT);
    check(&broken, BUDGET)
        .arg("--lib")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();

    let linked = restored("linked");
    // A writable alias of an otherwise valid frozen file must be rejected
    // even though its checksum is still correct.
    for entry in fs::read_dir(store()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            fs::hard_link(graph(&path), paths::root().join(path.file_name().unwrap())).unwrap();
        }
    }
    linked.change_file("src/lib.rs", "pub mod large; pub const VALUE: usize = 4;");
    check(&linked, BUDGET)
        .arg("--lib")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();
}

#[cargo_test]
fn unused_captures_let_future_checkouts_share_the_ordinary_identity() {
    if !supported() {
        return;
    }
    for i in 0..4 {
        let p = checkout(&format!("producer{i}"));
        p.change_file(
            "src/lib.rs",
            &format!("pub mod large; pub const VALUE: usize = {i};"),
        );
        check(&p, BUDGET)
            .arg("--lib")
            .with_stderr_contains(PRODUCED)
            .run();
    }
    // Even though a leaf result for this exact source already exists, the
    // first ordinary check needs its own product. A consumer can then reuse it.
    let ordinary = checkout("ordinary");
    check(&ordinary, BUDGET)
        .arg("--lib")
        .with_stderr_contains("[..]skipping unprofitable incremental seed[..]")
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    check(&ordinary, BUDGET)
        .with_stderr_does_not_contain(COMPILED)
        .run();
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
fn codegen_build(p: &Project, budget: u64) -> Execs {
    codegen_command(p, budget, "build")
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
pub(crate) fn codegen_command(p: &Project, budget: u64, mode: &str) -> Execs {
    let mut command = p.cargo(&format!("{mode} -v -Zvirtual-paths -Zbuild-cache"));
    command
        .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"])
        .env("CARGO_VIRTUAL_PATHS_SEED_BUDGET", budget.to_string())
        .env("CARGO_INCREMENTAL", "1")
        .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
        .env(
            "CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID",
            "virtual-seed-test",
        )
        .env(
            "CARGO_LOG",
            "cargo::compiler::seed=debug,cargo::shared_storage::build_cache=debug",
        );
    command
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn upstream_edit_rejects_a_seed_with_an_assembler_input() {
    if !supported() {
        return;
    }
    let with_helper = |name| {
        let p = checkout(name);
        // Only leaf can capture or clone a codegen seed during --lib.
        let manifest = p.read_file("Cargo.toml");
        p.change_file(
            "Cargo.toml",
            &format!(
                "{manifest}
                [workspace]
                members = ['helper']
                [dependencies]
                helper = {{ path = 'helper' }}
                [profile.dev.package.helper]
                opt-level = 1
                "
            ),
        );
        p.change_file(
            "helper/Cargo.toml",
            "[package]\nname='helper'\nversion='1.0.0'\nedition='2024'",
        );
        p.change_file("helper/src/lib.rs", "//1\npub const VALUE: u8 = b'1';");
        // The assembler reads byte two of the same source that defines VALUE.
        // This read is absent from rustc dep-info. With a reused object the
        // constant can update while the assembled byte remains stale.
        p.change_file(
            "src/lib.rs",
            r##"
                pub mod large;
                mod side {
                    core::arch::global_asm!(r#"
                        .section .rodata.probe,"a",@progbits
                        .global probe_byte
                        probe_byte:
                        .incbin "helper/src/lib.rs", 2, 1
                    "#);
                    unsafe extern "C" { static probe_byte: u8; }
                    #[inline(never)]
                    pub fn value() -> u8 {
                        // SAFETY: probe_byte is one initialized immutable byte.
                        unsafe { probe_byte }
                    }
                }
                pub fn pair() -> (u8, u8) { (helper::VALUE, side::value()) }
            "##,
        );
        p.change_file(
            "src/main.rs",
            r#"fn main() { let (a, b) = leaf::pair(); println!("{} {}", a as char, b as char); }"#,
        );
        p
    };
    let library = |p: &Project| {
        let mut cmd = codegen_build(p, BUDGET);
        cmd.args(&["--lib", "-j1"]);
        cmd
    };
    library(&with_helper("producer"))
        .with_stderr_contains(PRODUCED)
        .run();
    let consumer = with_helper("consumer");
    library(&consumer)
        .with_stderr_contains("[..]compiler_hits=2 compiler_misses=0[..]")
        .with_stderr_does_not_contain(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();
    consumer.change_file("helper/src/lib.rs", "//2\npub const VALUE: u8 = b'2';");
    library(&consumer)
        .with_stderr_contains(COMPILED)
        .with_stderr_contains("[..]no compatible incremental seed[..]")
        .with_stderr_does_not_contain(CLONED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    codegen_build(&consumer, BUDGET)
        .with_stderr_does_not_contain(COMPILED)
        .run();
    consumer
        .process(consumer.bin("leaf"))
        .with_stdout_data("2 2\n")
        .run();
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn virtual_codegen_edits_rebuild_consumers_and_stay_private() {
    if !supported() {
        return;
    }
    let producer = checkout("build-producer");
    codegen_build(&producer, BUDGET)
        .env("__CARGO_TEST_TTY_WIDTH_DO_NOT_USE_THIS", "80")
        .with_stderr_contains(PRODUCED)
        .run();
    let consumer = checkout("build-consumer");
    codegen_build(&consumer, BUDGET)
        .with_stderr_does_not_contain(CLONED)
        .with_stderr_does_not_contain(COMPILED)
        .run();
    consumer.change_file("src/lib.rs", EDIT);
    codegen_build(&consumer, BUDGET)
        .env("__CARGO_TEST_TTY_WIDTH_DO_NOT_USE_THIS", "120")
        .with_stderr_contains(CLONED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    consumer
        .process(consumer.bin("leaf"))
        .with_stdout_data("2\n")
        .run();
    consumer.change_file("src/lib.rs", "pub mod large; pub const VALUE: usize = 3;");
    codegen_build(&consumer, BUDGET)
        .with_stderr_contains("[..]keeping existing leaf session private[..]")
        .with_stderr_does_not_contain(CLONED)
        .run();
    consumer
        .process(consumer.bin("leaf"))
        .with_stdout_data("3\n")
        .run();
    let another = checkout("build-other");
    another.change_file("src/lib.rs", EDIT);
    codegen_build(&another, BUDGET)
        .with_stderr_contains(COMPILED)
        .run();
    // Disabling the budget selects the ordinary identity again.
    codegen_build(&consumer, 0)
        .with_stderr_contains(COMPILED)
        .with_stderr_does_not_contain(CLONED)
        .run();
    consumer
        .process(consumer.bin("leaf"))
        .with_stdout_data("3\n")
        .run();
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn virtual_binary_object_corruption_forces_a_cold_edit() {
    if !supported() {
        return;
    }
    let binary = |name: &str| {
        let p = checkout(name);
        fs::remove_file(p.root().join("src/lib.rs")).unwrap();
        p.change_file(
            "src/main.rs",
            "pub mod large; fn main(){println!(\"one\");}",
        );
        p
    };
    codegen_build(&binary("exe-producer"), BUDGET)
        .with_stderr_contains(PRODUCED)
        .run();
    let p = binary("exe-consumer");
    codegen_build(&p, BUDGET)
        .with_stderr_does_not_contain(CLONED)
        .run();
    let object = walkdir::WalkDir::new(store())
        .into_iter()
        .map(Result::unwrap)
        .find(|entry| entry.path().extension().is_some_and(|e| e == "o"))
        .unwrap();
    let mut bytes = fs::read(object.path()).unwrap();
    bytes[0] ^= 1;
    fs::write(object.path(), bytes).unwrap();
    p.change_file(
        "src/main.rs",
        "pub mod large; fn main(){println!(\"two\");}",
    );
    codegen_build(&p, BUDGET)
        .with_stderr_contains("[..]incremental seed checksum mismatch[..]")
        .with_stderr_does_not_contain(CLONED)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    p.process(p.bin("leaf")).with_stdout_data("two\n").run();
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn virtual_test_with_unpacked_debuginfo_and_an_empty_output_directory() {
    if !supported() {
        return;
    }
    let initial = |name| {
        let p = checkout(name);
        p.change_file(
            "build.rs",
            r#"fn main(){println!("cargo::rustc-env=WHAT=one");}"#,
        );
        p.change_file(
            "src/lib.rs",
            r#"pub mod large; #[test] fn before(){assert_eq!(env!("WHAT"),"one");}"#,
        );
        p
    };
    let run = |p: &Project| {
        let mut cmd = codegen_command(p, BUDGET, "test --lib");
        cmd.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "unpacked");
        cmd
    };
    run(&initial("test-producer"))
        .with_stderr_contains(PRODUCED)
        .run();
    let p = initial("test-consumer");
    run(&p).with_stderr_does_not_contain(CLONED).run();
    let companions: Vec<_> = p
        .glob("target/debug/build/leaf/*/out/*.dwo")
        .map(|p| p.unwrap().file_name().unwrap().to_owned())
        .collect();
    p.change_file(
        "src/lib.rs",
        r#"pub mod large; #[test] fn after(){assert_eq!(large::f42(1),43);}"#,
    );
    run(&p)
        .with_stderr_contains(CLONED)
        .with_stdout_contains("test after ... ok")
        .run();
    let binary = p
        .glob("target/debug/build/leaf/*/out/leaf-*")
        .map(Result::unwrap)
        .find(|p| p.extension().is_none())
        .unwrap();
    let bytes = fs::read(binary).unwrap();
    assert!(
        companions
            .iter()
            .any(|name| memchr::memmem::find(&bytes, name.as_encoded_bytes()).is_some())
    );
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn virtual_codegen_excludes_generated_files() {
    if !supported() {
        return;
    }
    let p = checkout("generated");
    p.change_file(
        "build.rs",
        r#"fn main(){
        let file=std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("value");
        std::fs::write(file,"ok").unwrap();
    }"#,
    );
    p.change_file(
        "src/main.rs",
        r#"fn main(){println!("{}",include_str!(concat!(env!("OUT_DIR"),"/value")));}"#,
    );
    codegen_build(&p, BUDGET)
        .with_stderr_does_not_contain(PRODUCED)
        .run();
    p.process(p.bin("leaf")).with_stdout_data("ok\n").run();
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn virtual_generated_edits_stay_private() {
    if supported() {
        generated_edits(true);
    }
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test(nightly, reason = "physical seeds require nightly")]
fn physical_generated_edits_stay_private() {
    if crate::build_cache::physical_seeds::supported() {
        generated_edits(false);
    }
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
fn generated_edits(virtual_paths: bool) {
    const BINARY: &str = "[RUNNING] [..]rustc --crate-name leaf [..]--crate-type bin [..]";
    let make = |name: &str| {
        let p = checkout(name);
        p.change_file("schema", "first");
        p.change_file(
            "src/lib.rs",
            r#"pub const VALUE:&str=include_str!(concat!(env!("OUT_DIR"),"/value"));"#,
        );
        p.change_file(
            "build.rs",
            r#"fn main(){
            println!("cargo::rerun-if-changed=schema");
            let dir=std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            std::fs::write(dir.join("value"),std::fs::read("schema").unwrap()).unwrap();
        }"#,
        );
        p.change_file(
            "src/main.rs",
            r#"fn main(){
                let value=include_str!(concat!(env!("OUT_DIR"),"/value"));
                assert_eq!(leaf::VALUE,value);
                println!("{value}");
            }"#,
        );
        p
    };
    let run = |p: &Project| {
        let mut cmd = if virtual_paths {
            codegen_build(p, BUDGET)
        } else {
            let mut cmd = p.cargo("build -v -Zbuild-cache");
            cmd.masquerade_as_nightly_cargo(&["build-cache"])
                .env("CARGO_STORAGE_BUILD_CACHE_SEED_BYTES", BUDGET.to_string())
                .env("CARGO_INCREMENTAL", "1")
                .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
                .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "physical-test");
            cmd
        };
        cmd.env(
            "CARGO_LOG",
            "cargo::compiler=debug,cargo::shared_storage::build_cache=debug",
        )
        .with_stderr_does_not_contain(CLONED)
        .with_stderr_does_not_contain(PRODUCED);
        cmd
    };
    let producer = make(&format!("producer-{virtual_paths}"));
    run(&producer).run();
    let p = make(&format!("consumer-{virtual_paths}"));
    run(&p)
        .with_stderr_does_not_contain(COMPILED)
        .with_stderr_does_not_contain(BINARY)
        .run();
    p.process(p.bin("leaf")).with_stdout_data("first\n").run();
    let source = p.read_file("src/main.rs");
    p.change_file("src/main.rs", "fn main( {");
    run(&p).with_status(101).with_stderr_contains(BINARY).run();
    let corrected = source.replace("{value}", "retry {value}");
    p.change_file("src/main.rs", &corrected);
    run(&p)
        .with_stderr_does_not_contain(COMPILED)
        .with_stderr_contains(BINARY)
        .with_stderr_contains("[..]keeping generated source edit private[..]")
        .run();
    p.process(p.bin("leaf"))
        .with_stdout_data("retry first\n")
        .run();
    let retry = make("retry");
    // The cache initially fingerprints the whole package, including
    // src/main.rs. Restore the exact same rlib before changing only the
    // binary so a different library digest cannot hide a published retry.
    run(&retry)
        .with_stderr_does_not_contain(COMPILED)
        .with_stderr_does_not_contain(BINARY)
        .run();
    retry.change_file("src/main.rs", &corrected);
    run(&retry)
        .with_stderr_does_not_contain(COMPILED)
        .with_stderr_contains(BINARY)
        .run();
    retry
        .process(retry.bin("leaf"))
        .with_stdout_data("retry first\n")
        .run();
    p.change_file("src/main.rs", &source);
    for value in ["second", "third"] {
        p.change_file("schema", value);
        run(&p)
            .with_stderr_contains("[..]keeping generated source edit private[..]")
            .run();
        p.process(p.bin("leaf"))
            .with_stdout_data(format!("{value}\n"))
            .run();
    }
    p.change_file("schema", "first");
    run(&p)
        .with_stderr_does_not_contain(COMPILED)
        .with_stderr_does_not_contain(BINARY)
        .run();
    p.process(p.bin("leaf")).with_stdout_data("first\n").run();
    let other = make(&format!("other-{virtual_paths}"));
    other.change_file("schema", "second");
    run(&other)
        .with_stderr_contains(COMPILED)
        .with_stderr_contains(BINARY)
        .run();
    other
        .process(other.bin("leaf"))
        .with_stdout_data("second\n")
        .run();
}
