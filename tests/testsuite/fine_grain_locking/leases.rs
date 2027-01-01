//! Cross-directory coordination through the local build cache.

use super::*;

fn library() {
    Package::new("bar", "1.0.0")
        .file("src/lib.rs", r#"pub const VALUE: &str = env!("VARIANT");"#)
        .publish();
}

fn app(dir: &str) -> Project {
    project()
        .at(dir)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            bar = "1"
        "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", bar::VALUE); }"#,
        )
        .build()
}

fn build(p: &Project, controls: &WrapperControls, value: &str) -> Execs {
    command(p, controls, value, "build")
}

fn command(p: &Project, controls: &WrapperControls, value: &str, action: &str) -> Execs {
    // Use a recording driver so the compiler identity is the same for
    // both peers and the wrapper exclusion is still exercised elsewhere.
    let mut command = p.cargo(&format!("{action} -v -Zbuild-cache"));
    command
        .masquerade_as_nightly_cargo(&["build-cache", "fine-grain-locking"])
        .env("RUSTC", recording_wrapper())
        .env(
            "WRAPPER_DRIVER",
            std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()),
        )
        .env("WRAPPER_DIR", &controls.dir)
        .env("VARIANT", value)
        .env("CARGO_LOG", "cargo::compiler::job_queue=debug")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#);
    command
}

fn large_library(files: usize) {
    // Exceed both source-evidence limits. A registry package has a
    // checksum even when the scheduler cannot walk its full tree.
    let mut package = Package::new("bar", "1.0.0");
    package
        .file("src/lib.rs", r#"pub const VALUE: &str = env!("VARIANT");"#)
        .file("data.bin", &"x".repeat(300 * 1024));
    for i in 0..files {
        package.file(&format!("files/{i}"), "");
    }
    package.publish();
}

#[cargo_test]
fn rejected_snapshot_does_not_hold_up_other_compilers() {
    if !locking_supported() {
        return;
    }
    // The worker rejects packages with more than 4,096 entries.
    large_library(4097);
    let first = app("first");
    let second = app("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "same");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "same");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut other = CargoProcess::spawn(cmd, &follower);
    other.wait_entered("bar");
    assert!(!other.stderr().contains("lease wait expired"));
    follower.resume("bar");
    leader.resume("bar");
    owner.wait_success();
    other.wait_success();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test(nightly, reason = "uses -Zremap-cwd-prefix")]
fn private_incremental_edits_do_not_wait_for_each_other() {
    use crate::build_cache::physical_seeds::{checkout, supported};

    if !locking_supported() || !supported() {
        return;
    }
    // Keep targets outside each package so lease admission can hash
    // both complete source trees and see the same edit.
    let compile = |project: &Project, controls: &WrapperControls, target: &str| {
        let mut cmd = build(project, controls, "same");
        cmd.env("CARGO_TARGET_DIR", paths::root().join(target))
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env("CARGO_STORAGE_BUILD_CACHE_SEED_BYTES", "268435456")
            .env("CARGO_INCREMENTAL", "1")
            .env(
                "CARGO_LOG",
                "cargo::compiler::seed=debug,cargo::compiler::job_queue=debug",
            );
        cmd
    };
    // A cold publisher must keep its lease until its peer can restore.
    let producer = WrapperControls::new();
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let a = checkout("first", true);
    let b = checkout("second", true);
    let mut cmd = compile(&checkout("producer", true), &producer, "producer-target");
    cmd.env("WRAPPER_PAUSE", "demo");
    let mut owner = CargoProcess::spawn(cmd, &producer);
    owner.wait_entered("demo");
    let mut waiting = CargoProcess::spawn(compile(&a, &leader, "first-target"), &leader);
    waiting.wait_for_stderr("waiting for build cache lease");
    producer.resume("demo");
    owner.wait_success();
    waiting.wait_success();
    compile(&b, &follower, "second-target").run();
    assert!(!leader.compiled("demo"));
    assert!(!follower.compiled("demo"));

    let start = |project: &Project, target: &str, controls: &WrapperControls| {
        project.change_file(
            "src/main.rs",
            r#"pub mod large; fn main(){ println!("edited"); }"#,
        );
        let mut cmd = compile(project, controls, target);
        cmd.env("WRAPPER_PAUSE", "demo");
        let mut process = CargoProcess::spawn(cmd, controls);
        process.wait_entered("demo");
        let log = process.stderr();
        assert!(log.contains("cloned private incremental seed"), "{log}");
        assert!(!log.contains("lease wait expired"), "{log}");
        process
    };

    let first = start(&a, "first-target", &leader);
    // Both compilers must enter before either resumes. Neither publishes.
    let second = start(&b, "second-target", &follower);
    follower.resume("demo");
    leader.resume("demo");
    first.wait_success();
    second.wait_success();
    for target in ["first-target", "second-target"] {
        let output = Command::new(paths::root().join(target).join("debug/demo"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"edited\n");
    }
}

#[cargo_test]
fn threshold_checks_do_not_serialize_across_worktrees() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("leader");
    let second = app("follower");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let check = |p, controls| {
        let mut cmd = command(p, controls, "same", "check");
        cmd.arg("-Zfine-grain-locking")
            .arg("-j1")
            .env("CARGO_BUILD_CACHE_CHECK_MIN_MS", "600000")
            .env("WRAPPER_PAUSE", "bar");
        cmd
    };
    let mut owner = CargoProcess::spawn(check(&first, &leader), &leader);
    owner.wait_entered("bar");
    let mut other = CargoProcess::spawn(check(&second, &follower), &follower);
    other.wait_entered("bar");
    assert!(!other.stderr().contains("waiting for build cache lease"));
    follower.resume("bar");
    leader.resume("bar");
    other.wait_success();
    owner.wait_success();
}

#[cargo_test]
fn cold_worktrees_share_a_compilation() {
    if !locking_supported() {
        return;
    }
    large_library(130);
    let first = app("first");
    let second = app("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "same");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");

    let mut cmd = build(&second, &follower, "same");
    cmd.arg("-j1").arg("-Zfine-grain-locking");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    assert!(!follower.compiled("bar"));
    leader.resume("bar");
    owner.wait_success();
    waiter.wait_success();

    assert!(leader.compiled("bar"));
    assert!(!follower.compiled("bar"));
    for p in [&first, &second] {
        p.process(p.bin("app")).with_stdout_data("same\n").run();
        let controls = WrapperControls::new();
        build(p, &controls, "same").run();
        assert!(controls.invocations().is_empty());
    }
}

#[cargo_test]
fn contender_rechecks_environment_after_owner_publication() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "alpha");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut waiter = CargoProcess::spawn(build(&second, &follower, "beta"), &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    leader.resume("bar");
    owner.wait_success();
    waiter.wait_success();
    assert!(follower.compiled("bar"));
    first
        .process(first.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("beta\n")
        .run();
}

#[cargo_test]
fn known_environment_variants_make_independent_progress() {
    if !locking_supported() {
        return;
    }
    large_library(130);
    let seed = WrapperControls::new();
    build(&app("seed"), &seed, "seed").run();
    let first = app("first");
    let second = app("second");
    let third = app("third");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let independent = WrapperControls::new();
    let mut cmd = build(&first, &leader, "alpha");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut waiter = CargoProcess::spawn(build(&second, &follower, "alpha"), &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    let mut cmd = build(&third, &independent, "beta");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut other = CargoProcess::spawn(cmd, &independent);
    other.wait_entered("bar");
    assert!(!other.stderr().contains("waiting for build cache lease"));
    independent.resume("bar");
    leader.resume("bar");
    owner.wait_success();
    other.wait_success();
    waiter.wait_success();
    assert!(!follower.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    third
        .process(third.bin("app"))
        .with_stdout_data("beta\n")
        .run();
}

// A macro's input need not have appeared in any previous compiler dep-info.
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn tracked_macro_variants_make_independent_progress() {
    macro_variants(MacroInput::Tracked);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn configured_macro_variants_make_independent_progress() {
    macro_variants(MacroInput::Configured);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn macro_leases_use_the_script_override() {
    macro_variants(MacroInput::Script);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
enum MacroInput {
    Tracked,
    Configured,
    Script,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn macro_variants(input: MacroInput) {
    if !locking_supported() {
        return;
    }
    Package::new("probe", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                let value = std::env::var(["VAR", "IANT"].concat()).unwrap();
                format!("{value:?}").parse().unwrap()
            }
            "#,
        )
        .publish();
    let mut bar = Package::new("bar", "1.0.0");
    bar.edition("2021")
        .dep("probe", "1.0.0")
        .file("src/lib.rs", "pub const VALUE: &str = probe::value!();");
    if matches!(input, MacroInput::Script) {
        bar.file(
            "build.rs",
            r#"
            fn main() {
                let value = std::env::var("SCRIPT_VALUE").unwrap();
                println!("cargo:rerun-if-env-changed=SCRIPT_VALUE");
                println!("cargo:rustc-env=VARIANT={value}");
            }
            "#,
        );
    }
    bar.publish();
    let run = |p, controls, value| {
        let mut cmd = build(p, controls, value);
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
        if matches!(input, MacroInput::Tracked) {
            cmd.env("CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_TRACK", "VARIANT");
        } else {
            cmd.args(&["--config", "env.VARIANT='default'"]);
        }
        if matches!(input, MacroInput::Script) {
            // The owner and independent build inherit the same value but
            // receive different rustc-env directives.
            cmd.env("VARIANT", "same").env("SCRIPT_VALUE", value);
        }
        cmd
    };
    let first = app("first");
    let second = app("second");
    let third = app("third");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let independent = WrapperControls::new();
    let mut cmd = run(&first, &leader, "alpha");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = run(&third, &follower, "alpha");
    if matches!(input, MacroInput::Script) {
        // A different caller input is immaterial after the same override.
        cmd.env("VARIANT", "peer");
    }
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    let mut cmd = run(&second, &independent, "beta");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut other = CargoProcess::spawn(cmd, &independent);
    other.wait_entered("bar");
    assert!(!other.stderr().contains("waiting for build cache lease"));
    leader.resume("bar");
    independent.resume("bar");
    owner.wait_success();
    other.wait_success();
    waiter.wait_success();
    assert!(!follower.compiled("bar"));
    third
        .process(third.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("beta\n")
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn cold_macro_contract_coordinates_exact_and_relocated_roots() {
    macro_root_lease(true);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn wrong_macro_pin_coordinates_but_cannot_reuse_a_different_root() {
    macro_root_lease(false);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn publish_macro_root_packages(approved: bool) {
    let value = if approved {
        r#""first".to_string()"#
    } else {
        r#"
            let root = std::env::var_os(["PROJECT", "ROOT"].join("_")).unwrap();
            std::path::Path::new(&root).file_name().unwrap().to_str().unwrap().to_string()
        "#
    };
    Package::new("probe", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            &format!(
                r#"
                fn text() -> String {{ {value} }}
                #[proc_macro]
                pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{
                    format!("{{:?}}", text()).parse().unwrap()
                }}
                "#
            ),
        )
        .publish();
    Package::new("bar", "1.0.0")
        .edition("2021")
        .dep("probe", "1.0.0")
        .file("src/lib.rs", "pub const VALUE: &str = probe::value!();")
        .publish();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn audit_probe() -> blake3::Hash {
    let audit = project()
        .at("audit")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "audit"
                version = "1.0.0"
                edition = "2021"
                [dependencies]
                probe = "1"
                "#,
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    build(&audit, &WrapperControls::new(), "same")
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
        .run();
    probe_digest(&audit)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn probe_digest(p: &Project) -> blake3::Hash {
    let file = p
        .glob("target/debug/**/libprobe-*.so")
        .next()
        .unwrap()
        .unwrap();
    blake3::hash(&fs::read(file).unwrap())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn macro_root_app(dir: &str) -> Project {
    let p = app(dir);
    p.change_file(
        ".cargo/config.toml",
        "[env]\nPROJECT_ROOT = { value = '', relative = true }",
    );
    p
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn stale_macro_root_does_not_hide_a_cold_lease() {
    stale_macro_root(false);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn stale_macro_root_still_matters_when_another_root_can_move() {
    stale_macro_root(true);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn stale_macro_root(allow_other: bool) {
    if !locking_supported() {
        return;
    }
    publish_macro_root_packages(false);
    let seed = macro_root_app("seed");
    let first = macro_root_app("first");
    let digest = allow_other.then(audit_probe);
    let pin = digest.map(|digest| {
        for p in [&seed, &first] {
            p.change_file(
                ".cargo/config.toml",
                "[env]\nPROJECT_ROOT = { value = '', relative = true }\nOTHER_ROOT = { value = '', relative = true }",
            );
        }
        format!("storage.build-cache-macro-contracts=['{digest}:independent-of-env:OTHER_ROOT']")
    });
    let run = |p, controls| {
        let mut cmd = build(p, controls, "same");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env(
                "CARGO_LOG",
                "cargo::compiler::job_queue=debug,cargo::shared_storage::build_cache=trace",
            )
            .env_remove("PROJECT_ROOT")
            .env_remove("OTHER_ROOT")
            .arg("-j1");
        if let Some(pin) = &pin {
            cmd.arg("--config").arg(pin);
        }
        cmd
    };

    // Leave bar's record in its slot even if app hashes to the same slot.
    let producer = WrapperControls::new();
    let mut cmd = run(&seed, &producer);
    cmd.env("WRAPPER_PAUSE", "app");
    let mut seeded = CargoProcess::spawn(cmd, &producer);
    seeded.wait_entered("app");
    if let Some(digest) = digest {
        assert_eq!(probe_digest(&seed), digest);
    }

    let leader = WrapperControls::new();
    let mut cmd = run(&first, &leader);
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    if let Some(digest) = digest {
        assert_eq!(probe_digest(&first), digest);
    }
    let log = owner.stderr();
    assert!(log.contains("EnvironmentMismatch"), "{log}");

    let alternate = paths::root().join("alternate");
    let follower = WrapperControls::new();
    let mut cmd = run(&first, &follower);
    cmd.arg("--target-dir").arg(&alternate);
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    assert!(!follower.compiled("bar"));
    leader.resume("bar");
    owner.wait_success();
    waiter.wait_success();
    producer.resume("app");
    seeded.wait_success();

    assert!(producer.compiled("bar"));
    assert!(leader.compiled("bar"));
    assert!(!follower.compiled("bar"));
    seed.process(seed.bin("app"))
        .with_stdout_data("seed\n")
        .run();
    for bin in [first.bin("app"), alternate.join("debug/app")] {
        first.process(bin).with_stdout_data("first\n").run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn macro_root_lease(approved: bool) {
    if !locking_supported() {
        return;
    }
    publish_macro_root_packages(approved);

    // Obtain the library bytes in a separate Cargo process without ever
    // compiling bar. Each scheduler starts with a cold digest cache.
    let digest = if approved {
        audit_probe()
    } else {
        blake3::hash(b"unrelated library")
    };
    let pin =
        format!("storage.build-cache-macro-contracts=['{digest}:independent-of-env:PROJECT_ROOT']");
    let first = macro_root_app("first");
    let second = macro_root_app("second");
    let run = |p, controls| {
        let mut cmd = build(p, controls, "same");
        cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env_remove("PROJECT_ROOT")
            .arg("-j1")
            .arg("--config")
            .arg(&pin);
        cmd
    };

    let leader = WrapperControls::new();
    let exact = WrapperControls::new();
    let relocated = WrapperControls::new();
    let mut cmd = run(&first, &leader);
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");

    // The only unfinished dependency is bar. Start each waiter separately
    // so neither can wait for the other's compilation of probe.
    let alternate = paths::root().join("alternate");
    let mut cmd = run(&first, &exact);
    cmd.arg("--target-dir").arg(&alternate);
    let mut same = CargoProcess::spawn(cmd, &exact);
    same.wait_for_stderr("waiting for build cache lease");
    let mut other = CargoProcess::spawn(run(&second, &relocated), &relocated);
    other.wait_for_stderr("waiting for build cache lease");
    assert!(!exact.compiled("bar"));
    assert!(!relocated.compiled("bar"));
    leader.resume("bar");
    owner.wait_success();
    same.wait_success();
    other.wait_success();

    assert!(leader.compiled("bar"));
    assert!(!exact.compiled("bar"));
    assert_eq!(relocated.compiled("bar"), !approved);
    for bin in [first.bin("app"), alternate.join("debug/app")] {
        first.process(bin).with_stdout_data("first\n").run();
    }
    let expected = if approved { "first\n" } else { "second\n" };
    second
        .process(second.bin("app"))
        .with_stdout_data(expected)
        .run();
}

// The extra edge through middle gives bar priority over other.
fn app_with_independent_work() -> Project {
    Package::new("middle", "1.0.0")
        .dep("bar", "1")
        .file("src/lib.rs", "extern crate bar; pub use bar::VALUE;")
        .publish();
    Package::new("other", "1.0.0")
        .file(
            "src/lib.rs",
            r#"pub const VALUE: u8 = 7; const _: &str = env!("VARIANT");"#,
        )
        .publish();
    project()
        .at("second")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            middle = "1"
            other = "1"
        "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{} {}", middle::VALUE, other::VALUE); }"#,
        )
        .build()
}

#[cargo_test]
fn parked_job_yields_the_only_slot_and_replaces_a_failed_owner() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app_with_independent_work();
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "ok");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "ok");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "other");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    waiter.wait_entered("other");
    assert!(!follower.compiled("bar"));
    follower.resume("other");
    leader.abort("bar");
    assert!(!owner.wait().status.success());
    waiter.wait_success();
    assert_eq!(
        follower
            .invocations()
            .iter()
            .filter(|c| *c == "bar")
            .count(),
        1
    );
    second
        .process(second.bin("app"))
        .with_stdout_data("ok 7\n")
        .run();
    let retry = WrapperControls::new();
    build(&first, &retry, "ok").run();
    assert!(!retry.compiled("bar"));
}

#[cfg(unix)]
#[cargo_test]
fn workspace_link_shares_a_cold_compilation() {
    workspace_link_lease("LICENSE", "../LICENSE", "LICENSE", false);
}

#[cfg(unix)]
#[cargo_test]
fn workspace_link_shares_a_nested_template_compilation() {
    workspace_link_lease(
        "views/greeting",
        "../../templates/greeting",
        "templates/greeting",
        false,
    );
}

#[cfg(unix)]
#[cargo_test]
fn workspace_link_changed_while_waiting_makes_independent_progress() {
    workspace_link_lease("LICENSE", "../LICENSE", "LICENSE", true);
}

#[cfg(unix)]
fn workspace_link_lease(link: &str, payload: &str, target: &str, change_target: bool) {
    if !locking_supported() {
        return;
    }
    let make = |dir| {
        let p = project()
            .at(dir)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [workspace]
                members = ["bar"]
                [dependencies]
                bar = { path = "bar" }
            "#,
            )
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", bar::VALUE); }"#,
            )
            .file(target, "alpha")
            .file(
                "bar/Cargo.toml",
                r#"
                [package]
                name = "bar"
                version = "1.0.0"
                edition = "2021"
                [lib]
                path = "lib.rs"
            "#,
            )
            .file(
                "bar/lib.rs",
                &format!(r#"pub const VALUE: &str = include_str!("{link}");"#),
            )
            .build();
        let path = p.root().join("bar").join(link);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(payload, path).unwrap();
        p
    };
    let compile = |p: &Project, controls: &WrapperControls| {
        let mut cmd = build(p, controls, "same");
        cmd.arg("-j1").env("CARGO_INCREMENTAL", "1");
        cmd
    };
    let first = make("first");
    let second = make("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = compile(&first, &leader);
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");

    let mut cmd = compile(&second, &follower);
    if change_target {
        cmd.env("WRAPPER_PAUSE", "bar");
    }
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    assert!(!follower.compiled("bar"));
    if change_target {
        // Only the bytes outside the member change. The link still names
        // the same file and the owner has not published anything yet.
        second.change_file(target, "bravo");
        waiter.wait_entered("bar");
        assert!(!waiter.stderr().contains("lease wait expired"));
        follower.resume("bar");
    }
    leader.resume("bar");
    owner.wait_success();
    waiter.wait_success();

    let bar_count = |controls: &WrapperControls| {
        controls
            .invocations()
            .iter()
            .filter(|name| name.as_str() == "bar")
            .count()
    };
    assert_eq!(bar_count(&leader), 1);
    assert_eq!(bar_count(&follower), usize::from(change_target));
    let expected = if change_target { "bravo\n" } else { "alpha\n" };
    for (p, value) in [(&first, "alpha\n"), (&second, expected)] {
        p.process(p.bin("app")).with_stdout_data(value).run();
        let controls = WrapperControls::new();
        compile(p, &controls).run();
        assert!(controls.invocations().is_empty());
    }
}

#[cargo_test]
fn changed_module_can_proceed_while_another_worktree_is_building() {
    if !locking_supported() {
        return;
    }
    let make = |dir| {
        project()
            .at(dir)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                bar = { path = "bar" }
                [profile.dev]
                incremental = false
            "#,
            )
            .file("src/main.rs", r#"fn main(){ println!("{}", bar::VALUE); }"#)
            .file("bar/Cargo.toml", &basic_manifest("bar", "1.0.0"))
            .file("bar/src/lib.rs", "mod data; pub use data::VALUE;")
            .file("bar/src/data.rs", "pub const VALUE: u8 = 1;")
            .build()
    };
    let first = make("first");
    let second = make("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "same");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "same");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    second.change_file("bar/src/data.rs", "pub const VALUE: u8 = 2;");
    waiter.wait_entered("bar");
    assert!(!waiter.stderr().contains("lease wait expired"));
    follower.resume("bar");
    waiter.wait_success();
    leader.resume("bar");
    owner.wait_success();
    first
        .process(first.bin("app"))
        .with_stdout_data("1\n")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("2\n")
        .run();
}
// Control files let the test pause the script without editing the package
// or its watched inputs. Only the generated file contributes to the result.
fn generator(root: &str) -> Project {
    project()
        .at(root)
        .file("Cargo.toml", r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [workspace]
            members = ["generator"]
            [dependencies]
            generator = { path = "generator" }
            [profile.dev]
            trim-paths = "all"
            incremental = false
        "#)
        .file("src/main.rs", r#"fn main() { println!("{}", generator::VALUE); }"#)
        .file("generator/Cargo.toml", &basic_manifest("generator", "1.0.0"))
        .file("generator/input", "one")
        .file("generator/src/lib.rs", r#"pub const VALUE: &str = include_str!(concat!(env!("OUT_DIR"), "/value"));"#)
        .file("generator/build.rs", r#"
            use std::{env, fs, path::PathBuf, time::{Duration, Instant}};
            fn main() {
                let dir = PathBuf::from(env::var_os("CONTROL").unwrap());
                fs::write(dir.join("script.entered"), "").unwrap();
                let deadline = Instant::now() + Duration::from_secs(120);
                while !dir.join("script.resume").exists() {
                    if dir.join("script.abort").exists() || dir.join("cancel").exists() || Instant::now() > deadline {
                        fs::write(dir.join("script.stopped"), "").unwrap();
                        std::process::exit(1);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                fs::copy("input", out.join("value")).unwrap();
                println!("cargo:rerun-if-changed=input");
                println!("cargo:warning=generated value");
            }
        "#)
        .build()
}

fn generate(p: &Project, controls: &WrapperControls) -> Execs {
    let mut cmd = p.cargo("build -v -j1 -Zbuild-cache -Zbuild-cache-script=generator");
    cmd.masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env("CONTROL", &controls.dir)
        .env("CARGO_LOG", "cargo::compiler::job_queue=debug");
    cmd
}

#[cargo_test]
fn script_wakes_on_a_changed_input_and_replays_unchanged_output() {
    if !locking_supported() {
        return;
    }
    let first = generator("first");
    let second = generator("second");
    let third = generator("third");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let changed = WrapperControls::new();
    let mut owner = CargoProcess::spawn(generate(&first, &leader), &leader);
    owner.wait_entered("script");
    let mut waiter = CargoProcess::spawn(generate(&second, &follower), &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    let mut other = CargoProcess::spawn(generate(&third, &changed), &changed);
    other.wait_for_stderr("waiting for build cache lease");
    third.change_file("generator/input", "two");
    other.wait_entered("script");
    assert!(!other.stderr().contains("lease wait expired"));
    changed.resume("script");
    other.wait_success();
    leader.resume("script");
    owner.wait_success();
    waiter.wait_success();
    assert!(!follower.entered("script"));
    for (p, expected) in [(&first, "one\n"), (&second, "one\n"), (&third, "two\n")] {
        p.process(p.bin("app")).with_stdout_data(expected).run();
        let fresh = WrapperControls::new();
        fresh.resume("script");
        generate(p, &fresh).run();
        assert!(!fresh.entered("script"));
    }
}

#[cargo_test]
fn cancelling_one_script_waiter_and_failing_the_owner_preserves_a_replacement() {
    if !locking_supported() {
        return;
    }
    let first = generator("first");
    let second = generator("second");
    let third = generator("third");
    let leader = WrapperControls::new();
    let cancelled = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut owner = CargoProcess::spawn(generate(&first, &leader), &leader);
    owner.wait_entered("script");
    let mut waiting = CargoProcess::spawn(generate(&second, &cancelled), &cancelled);
    waiting.wait_for_stderr("waiting for build cache lease");
    let mut replacement = CargoProcess::spawn(generate(&third, &follower), &follower);
    replacement.wait_for_stderr("waiting for build cache lease");
    waiting.kill();
    leader.abort("script");
    assert!(!owner.wait().status.success());
    replacement.wait_entered("script");
    follower.resume("script");
    replacement.wait_success();
    let retry = WrapperControls::new();
    retry.resume("script");
    generate(&second, &retry).run();
    assert!(!retry.entered("script"));
    for p in [&second, &third] {
        p.process(p.bin("app")).with_stdout_data("one\n").run();
    }
}

#[cargo_test]
fn fail_fast_retires_waiters_but_keep_going_dispatches_them() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app_with_independent_work();
    let leader = WrapperControls::new();
    let mut cmd = build(&first, &leader, "ok");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");

    let fail_fast = WrapperControls::new();
    let mut cmd = build(&second, &fail_fast, "ok");
    cmd.arg("-j1").env("WRAPPER_PAUSE", "other");
    let mut failed = CargoProcess::spawn(cmd, &fail_fast);
    failed.wait_for_stderr("waiting for build cache lease");
    failed.wait_entered("other");
    fail_fast.abort("other");
    let result = failed.wait();
    assert!(!result.status.success());
    assert!(!result.stderr.contains("lease wait expired"));
    assert!(!fail_fast.compiled("bar"));

    let keep_going = WrapperControls::new();
    let mut cmd = build(&second, &keep_going, "ok");
    cmd.arg("-j2")
        .arg("--keep-going")
        .env("WRAPPER_PAUSE", "other");
    let mut continuing = CargoProcess::spawn(cmd, &keep_going);
    continuing.wait_for_stderr("waiting for build cache lease");
    continuing.wait_entered("other");
    keep_going.abort("other");
    continuing.wait_for_stderr("could not compile");
    leader.abort("bar");
    assert!(!owner.wait().status.success());
    assert!(!continuing.wait().status.success());
    assert!(keep_going.compiled("bar"));
    let retry = WrapperControls::new();
    build(&second, &retry, "ok").run();
    assert!(!retry.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("ok 7\n")
        .run();
}

#[cargo_test]
fn exclusive_retry_discards_waiters_before_replanning() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app_with_independent_work();
    build(&second, &WrapperControls::new(), "old")
        .arg("-Zfine-grain-locking")
        .run();
    let other = UnitFiles::find(&second.build_dir(), "other");
    let peer = ReadPeer::lock(&second.build_dir(), &other);
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "new");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "new");
    cmd.arg("-j1").arg("-Zfine-grain-locking");
    let mut waiter = CargoProcess::spawn(cmd, &follower);
    waiter.wait_for_stderr("waiting for build cache lease");
    waiter.wait_for_stderr("waiting for file lock on build directory");
    assert!(!follower.compiled("bar"));
    leader.resume("bar");
    owner.wait_success();
    drop(peer);
    let result = waiter.wait();
    assert!(result.status.success(), "{}", result.stderr);
    assert_eq!(
        result
            .stderr
            .matches("build with exclusive directory access")
            .count(),
        1
    );
    assert!(!follower.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("new 7\n")
        .run();
}

#[cargo_test]
fn failed_replacement_cannot_publish_completed_compiler_files() {
    if !locking_supported() {
        return;
    }
    library();
    let first = app("first");
    let second = app("second");
    let leader = WrapperControls::new();
    let follower = WrapperControls::new();
    let mut cmd = build(&first, &leader, "ok");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut owner = CargoProcess::spawn(cmd, &leader);
    owner.wait_entered("bar");
    let mut cmd = build(&second, &follower, "ok");
    cmd.env("WRAPPER_PAUSE", "bar")
        .env("WRAPPER_PAUSE_AFTER", "bar");
    let mut replacement = CargoProcess::spawn(cmd, &follower);
    replacement.wait_for_stderr("waiting for build cache lease");
    leader.abort("bar");
    assert!(!owner.wait().status.success());
    replacement.wait_entered("bar");
    follower.abort("bar");
    assert!(!replacement.wait().status.success());

    let retry = WrapperControls::new();
    build(&first, &retry, "ok").run();
    assert!(retry.compiled("bar"));
    let final_build = WrapperControls::new();
    build(&second, &final_build, "ok").run();
    assert!(!final_build.compiled("bar"));
    second
        .process(second.bin("app"))
        .with_stdout_data("ok\n")
        .run();
}
