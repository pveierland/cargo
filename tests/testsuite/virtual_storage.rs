//! Cargo's shared stores and long-lived providers use the host filesystem.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cargo_test_support::paths::{self, CargoPathExt};
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, project};
use same_file::is_same_file;

use crate::prelude::*;
use crate::virtual_paths::supported;

fn app() -> Project {
    Package::new("dep", "1.0.0")
        .file("src/lib.rs", "pub const VALUE: u32 = 42;")
        .publish();
    project()
        .file(
            "Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ndep='1'",
        )
        .file(
            "src/main.rs",
            r#"fn main() {
                assert_eq!(dep::VALUE, 42);
                println!("{}", env!("CARGO_MANIFEST_DIR"));
            }"#,
        )
        .build()
}

fn objects(p: &Project) -> (PathBuf, PathBuf) {
    let artifact = p
        .glob("intermediate/debug/build/dep/*/out/libdep-*.rlib")
        .next()
        .unwrap()
        .unwrap();
    let contents = fs::read(&artifact).unwrap();
    let digest = blake3::hash(&contents).to_hex();
    let object = paths::cargo_home()
        .join("storage/v2/objects")
        .join(&digest[..2])
        .join(&digest[2..]);
    assert_eq!(fs::read(&object).unwrap(), contents);
    (artifact, object)
}

fn build(cmd: &mut Execs) -> &mut Execs {
    cmd.args(&["build", "-v", "-Zvirtual-paths", "-Zshared-object-storage"])
        .args(&[
            "--target-dir",
            "final",
            "--artifact-dir",
            "exported",
            "-Zunstable-options",
        ])
        .masquerade_as_nightly_cargo(&["virtual-paths", "shared-object-storage", "artifact-dir"])
        .env("CARGO_BUILD_BUILD_DIR", "intermediate")
        .env("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK", "1")
}

#[cargo_test]
fn hard_links_across_virtual_build_target_and_storage_mounts() {
    if !supported() {
        return;
    }
    let p = app();
    build(&mut p.cargo("")).run();
    let (artifact, object) = objects(&p);
    assert!(is_same_file(artifact, object).unwrap());
    let binary = p
        .glob("intermediate/debug/build/app/*/out/app*")
        .map(Result::unwrap)
        .find(|path| path.extension().is_none())
        .unwrap();
    for dest in ["final/debug/app", "exported/app"] {
        let path = p.root().join(dest);
        assert!(is_same_file(&binary, &path).unwrap());
        p.process(path).with_stdout_data("/cargo/source\n").run();
        fs::remove_file(p.root().join(dest)).unwrap();
    }
    build(&mut p.cargo(""))
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    for dest in ["final/debug/app", "exported/app"] {
        assert!(is_same_file(&binary, p.root().join(dest)).unwrap());
    }
}

#[cargo_test]
fn separate_host_mounts_keep_the_build_usable() {
    if !supported() {
        return;
    }
    let p = app();
    let storage = paths::cargo_home().join("storage");
    fs::create_dir_all(&storage).unwrap();
    let outer = || {
        let mut cmd = p.process(option_env!("CFG_BWRAP").unwrap_or("bwrap"));
        cmd.args(&["--unshare-user", "--dev-bind", "/", "/"]);
        cmd
    };

    // Even the physical paths are on different mounts of the same device.
    // The kernel must reject the hard link, leaving a verified private copy.
    build(
        outer()
            .arg("--bind")
            .arg(&storage)
            .arg(&storage)
            .arg("--")
            .arg(crate::utils::cargo_exe()),
    )
    .env("CARGO_LOG", "cargo::compiler::shared_storage=trace")
    .with_stderr_contains("[..]copying object across mounts[..]")
    .run();
    let (artifact, object) = objects(&p);
    assert!(!is_same_file(artifact, object).unwrap());

    // A genuinely different device is detected before attempting deduplication.
    p.root().join("intermediate").rm_rf();
    build(
        outer()
            .arg("--tmpfs")
            .arg(&storage)
            .arg("--")
            .arg(crate::utils::cargo_exe()),
    )
    .env(
        "CARGO_LOG",
        "cargo::compiler::build_runner::compilation_files=warn",
    )
    .with_stderr_contains("[..]object storage and build-dir are on different file systems[..]")
    .run();
    p.process(p.root().join("exported/app"))
        .with_stdout_data("/cargo/source\n")
        .run();
}

// Record the actual namespace before transferring control to the test suite's
// storage service. The provider's startup environment is deliberately empty.
#[test]
fn provider() {
    use std::io::Write as _;
    use std::os::unix::process::CommandExt as _;

    if !std::env::args().any(|arg| arg == "virtual_storage::provider")
        || std::env::var_os("CARGO_STORAGE_ENDPOINT").is_none()
    {
        return;
    }
    let ns = fs::read_link("/proc/self/ns/mnt").unwrap();
    let mut log = fs::File::options()
        .create(true)
        .append(true)
        .open("namespaces")
        .unwrap();
    writeln!(log, "{}", ns.display()).unwrap();
    if Path::new("fail").exists() {
        return;
    }
    let error = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "build_cache::ipc::startup::provider_process"])
        .exec();
    panic!("failed to launch provider: {error}");
}

fn configured(p: &Project, runtime: &Path) -> Execs {
    let endpoint = runtime.join("socket");
    let exe = std::env::current_exe().unwrap();
    let mut cmd = p.cargo("check -Zvirtual-paths");
    cmd.masquerade_as_nightly_cargo(&["virtual-paths", "build-cache", "source-cache"])
        .env("CARGO_STORAGE_PROVIDER", "local")
        .arg("--config")
        .arg(format!("storage.providers.local.endpoint={endpoint:?}"))
        .arg("--config")
        .arg(format!(
            "storage.providers.local.command=[{exe:?},'--exact','virtual_storage::provider']"
        ));
    cmd
}

fn stop(runtime: &Path) {
    fs::write(runtime.join("stop"), "").unwrap();
    let start = Instant::now();
    while !runtime.join("stopped").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::remove_file(runtime.join("stop")).unwrap();
    fs::remove_file(runtime.join("stopped")).unwrap();
}

#[cargo_test]
fn provider_outlives_the_checkout_in_the_host_namespace() {
    if !supported() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("private");
    let project = |dir| {
        project()
            .at(dir)
            .file("src/lib.rs", "pub fn f() {}")
            .build()
    };
    let producer = project("first");
    let check = |p: &Project| {
        let mut cmd = configured(p, &runtime);
        cmd.args(&["-Zbuild-cache", "--config", "storage.build-cache-wait=10"])
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    configured(&producer, &runtime).run();
    configured(&producer, &runtime)
        .args(&["-Zbuild-cache", "--offline"])
        .run();
    assert!(!runtime.exists());

    producer.target_debug_dir().rm_rf();
    paths::cargo_home().join("storage").rm_rf();
    check(&producer).run();
    let host = format!(
        "{}\n",
        fs::read_link("/proc/self/ns/mnt").unwrap().display()
    );
    let namespaces = || fs::read_to_string(runtime.join("namespaces")).unwrap();
    assert_eq!(namespaces(), host);
    producer.root().rm_rf();
    paths::cargo_home().join("storage").rm_rf();
    check(&project("second"))
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    stop(&runtime);
    assert_eq!(namespaces(), host);

    check(&project("third")).run();
    stop(&runtime);
    assert_eq!(namespaces(), host.repeat(2));

    // A failed launch must not lead to a second attempt from inside the
    // checkout's namespace. Local caching and compilation still work.
    fs::write(runtime.join("fail"), "").unwrap();
    configured(&project("fourth"), &runtime)
        .args(&["-Zsource-cache", "-Zbuild-cache"])
        .run();
    assert_eq!(namespaces(), host.repeat(3));
}

#[cargo_test]
fn competing_snapshot_installers_leave_one_complete_generation() {
    use std::process::Stdio;

    let p = project().file("src/lib.rs", "").build();
    let vfs = || {
        let mut cmd = p.cargo("vfs -Zvirtual-paths");
        cmd.masquerade_as_nightly_cargo(&["virtual-paths"]);
        cmd
    };
    let capture = |tree: &str| {
        let output = vfs().args(&["--capture", tree]).exec_with_output().unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let install = |id: &str| {
        vfs()
            .args(&["--materialize", id, "--output", "result/current"])
            .build_command()
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let prepare = |tree: &str| {
        let dir = p.root().join(tree);
        fs::create_dir(&dir).unwrap();
        for i in 0..64 {
            fs::write(dir.join(i.to_string()), format!("{tree} {i}")).unwrap();
        }
        capture(tree)
    };
    let a = prepare("first");
    let b = prepare("second");
    assert_ne!(a, b);
    fs::create_dir(p.root().join("result")).unwrap();
    let children = [install(&a), install(&b)];
    let [one, two] = children.map(|child| child.wait_with_output().unwrap());
    let expected = match (one.status.code(), two.status.code()) {
        (Some(0), Some(101)) => a,
        (Some(101), Some(0)) => b,
        _ => panic!("unexpected installer results {one:?} {two:?}"),
    };
    assert_eq!(capture("result/current"), expected);
    assert_eq!(fs::read_dir(p.root().join("result")).unwrap().count(), 1);
}

#[cargo_test]
fn deferred_input_cleanup_keeps_one_completed_tree() {
    if !supported() {
        return;
    }
    let p = project().file("src/lib.rs", "first").build();
    for i in 0..128 {
        fs::write(p.root().join(format!("data-{i}")), i.to_string()).unwrap();
    }
    let queue = paths::cargo_home().join(".virtual-retired-v1");
    let tmp = p.root().parent().unwrap().join("temporary");
    fs::create_dir(&tmp).unwrap();
    let run = |budget: u64| {
        let mut cmd = p.cargo("vfs -Zvirtual-paths");
        cmd.masquerade_as_nightly_cargo(&["virtual-paths"])
            .env("TMPDIR", &tmp)
            .args(&["--config", "virtual-paths.snapshot=true"])
            .args(&["--config", "virtual-paths.ephemeral=true"])
            .arg("--config")
            .arg(format!("virtual-paths.cleanup-budget={budget}"));
        cmd
    };
    let one = || {
        let mut items = fs::read_dir(&queue).unwrap();
        let root = items.next().unwrap().unwrap().path();
        assert!(items.next().is_none());
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
        root
    };
    let budget = 4 << 20;
    run(budget).run();
    let first = one();
    assert_eq!(
        fs::read_to_string(first.join("src/lib.rs")).unwrap(),
        "first"
    );

    // Simulate an interrupted drain and an edit before the next launch.
    fs::remove_file(first.join("data-1")).unwrap();
    p.change_file("src/lib.rs", "second");
    run(budget)
        .args(&["--", "cat", "src/lib.rs"])
        .with_stdout_data("second")
        .run();
    assert_eq!(
        fs::read_to_string(one().join("src/lib.rs")).unwrap(),
        "second"
    );

    run(1).run();
    assert_eq!(fs::read_dir(&queue).unwrap().count(), 0);
    run(budget).run();
    run(0).run();
    assert_eq!(fs::read_dir(&queue).unwrap().count(), 0);

    // Never follow a forged queue entry or delete unrelated files.
    std::os::unix::fs::symlink(p.root(), queue.join("input-42")).unwrap();
    run(budget).run();
    assert!(one().is_symlink());
    assert_eq!(p.read_file("src/lib.rs"), "second");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn standalone_generator_with_a_workspace_target_directory() {
    if !supported() {
        return;
    }
    const COMPILE: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";
    for (root, identity, reuse) in [
        ("first", Some("one"), false),
        ("second", Some("one"), true),
        ("missing", None, false),
        ("different", Some("two"), false),
        ("again", Some("two"), true),
    ] {
        let p = project()
            .at(root)
            .file("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\nedition='2024'\n")
            .file(
                "build.rs",
                r#"fn main() {
                    println!("cargo::rustc-env=VALUE={}", std::env::var("CARGO_MANIFEST_DIR").unwrap());
                }"#,
            )
            .file("src/lib.rs", "pub const VALUE: &str = env!(\"VALUE\");")
            .build();
        let mut cmd = p.cargo("check -v -Zvirtual-paths -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"])
            .env("CARGO_INCREMENTAL", "1");
        if let Some(id) = identity {
            cmd.env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", id);
        } else {
            cmd.env_remove("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID");
        }
        if reuse {
            cmd.with_stderr_does_not_contain(COMPILE);
        } else {
            cmd.with_stderr_contains(COMPILE);
        }
        cmd.run();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn generator_assembly_cannot_consume_an_excluded_output() {
    if !supported() {
        return;
    }
    // The same file can be reached through the workspace or the output mount.
    // LLVM opens it while assembling the generator, outside Rust dep-info.
    for (root, byte, path) in [
        ("first", "A", "target/answer"),
        ("second", "B", "target/answer"),
        ("third", "C", "/cargo/build/answer"),
        ("fourth", "D", "/cargo/build/answer"),
    ] {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                "[package]\nname='demo'\nversion='0.1.0'\nedition='2024'\n",
            )
            .file(
                "build.rs",
                &r##"
                std::arch::global_asm!(r#"
                    .section .rodata
                    .global answer
                    answer: .incbin "target/answer"
                "#);
                unsafe extern "C" { static answer: u8; }
                fn main() {
                    println!("cargo::rustc-env=VALUE={}", unsafe { answer } as char);
                }"##
                .replace("target/answer", path),
            )
            .file("target/answer", byte)
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", env!("VALUE")); }"#,
            )
            .build();
        p.cargo("run -v -Zvirtual-paths -Zbuild-cache")
            .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache"])
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name build_script_build [..]")
            .with_stdout_data(&format!("{byte}\n"))
            .run();
    }
}

#[cargo_test]
fn remote_prefetch_orders_long_chains_before_wide_fanout() {
    if !supported() {
        return;
    }
    let mut fixture = project().file(
        "Cargo.toml",
        "[workspace]\nresolver='3'\nmembers=['wide','a','b','c','deep','mid','tip']",
    );
    for (name, dep) in [
        ("wide", None),
        ("a", Some("wide")),
        ("b", Some("wide")),
        ("c", Some("wide")),
        ("deep", None),
        ("mid", Some("deep")),
        ("tip", Some("mid")),
    ] {
        let mut manifest = format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n");
        if let Some(dep) = dep {
            manifest.push_str(&format!("[dependencies]\n{dep}={{path='../{dep}'}}\n"));
        }
        fixture = fixture
            .file(&format!("{name}/Cargo.toml"), &manifest)
            .file(&format!("{name}/src/lib.rs"), "pub const N:u8=1;");
    }
    let p = fixture.build();
    let output = p
        .cargo("check --workspace --lib -Zbuild-cache -Zvirtual-paths")
        .masquerade_as_nightly_cargo(&["build-cache", "virtual-paths"])
        .env("CARGO_STORAGE_DIR", paths::root().join("prefetch"))
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .run();
    let log = String::from_utf8(output.stderr).unwrap();
    let lookups: Vec<_> = log
        .lines()
        .filter_map(|line| {
            let (_, fields) = line.split_once("build cache lookup target=")?;
            Some(fields.split_once(" key=")?.0)
        })
        .collect();
    assert!(lookups.starts_with(&["deep", "wide", "mid"]), "{lookups:?}");
}
