//! Concurrent builds under `-Zfine-grain-locking` (rust-lang/cargo#17508).

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::prelude::*;
use cargo_test_support::{basic_manifest, project};

const WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Kills and reaps a spawned child process if a test panics before waiting.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        Self {
            child: Some(cmd.spawn().expect("failed to spawn cargo")),
        }
    }

    fn take_stderr(&mut self) -> std::process::ChildStderr {
        self.child
            .as_mut()
            .expect("child already waited")
            .stderr
            .take()
            .expect("stderr was not piped")
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child
            .as_mut()
            .expect("child already waited")
            .try_wait()
            .expect("try_wait failed")
    }

    fn wait_with_output(mut self) -> Output {
        self.child
            .take()
            .expect("child already waited")
            .wait_with_output()
            .expect("wait_with_output failed")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Spawns a reader thread that forwards every stderr line over a channel while
/// allowing the caller to collect the full stderr once the child exits.
struct StderrStream {
    rx: mpsc::Receiver<String>,
    handle: thread::JoinHandle<String>,
}

impl StderrStream {
    fn start(stderr: std::process::ChildStderr) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut full = String::new();
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                full.push_str(&line);
                full.push('\n');
                let _ = tx.send(line);
            }
            full
        });
        Self { rx, handle }
    }

    fn wait_for_contains(&self, needle: &str, desc: &str) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        let mut seen = String::new();
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for stderr containing `{needle}` ({desc}); saw:\n{seen}");
            };
            match self.rx.recv_timeout(remaining) {
                Ok(line) => {
                    seen.push_str(&line);
                    seen.push('\n');
                    if line.contains(needle) {
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!(
                        "timed out waiting for stderr containing `{needle}` ({desc}); saw:\n{seen}"
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("stderr closed before seeing `{needle}` ({desc}); saw:\n{seen}");
                }
            }
        }
    }

    fn finish(self) -> String {
        self.handle.join().expect("stderr reader thread panicked")
    }
}

/// Restores write permissions on drop so temporary test directories always
/// clean up cleanly, even if an assertion fails.
struct RestoreWritable(PathBuf);

impl Drop for RestoreWritable {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::metadata(&self.0) {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&self.0, perms);
        }
    }
}

fn wait_for_file(path: &Path, mut child: Option<&mut ChildGuard>, desc: &str) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !path.exists() {
        if let Some(child) = child.as_deref_mut() {
            if let Some(status) = child.try_wait() {
                panic!(
                    "child exited early ({status}) while waiting for {desc} ({})",
                    path.display()
                );
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {desc} ({})",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn find_file_named(root: &Path, name: &str) -> Option<PathBuf> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .flatten()
        .find(|entry| entry.file_type().is_file() && entry.file_name() == name)
        .map(|entry| entry.into_path())
}

/// Concurrent builds of one workspace must all finish (no lock-order
/// deadlock) and leave every unit fresh.
#[cargo_test]
fn concurrent_builds_of_one_workspace_finish() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["app", "core", "mid"]
                resolver = "3"
            "#,
        )
        .file("core/Cargo.toml", &basic_manifest("core", "0.1.0"))
        .file(
            "core/build.rs",
            r#"fn main() { println!("cargo::rustc-env=CORE_BUILT=1"); }"#,
        )
        .file(
            "core/src/lib.rs",
            r#"pub const MARKER: &str = "one"; pub const BUILT: &str = env!("CORE_BUILT");"#,
        )
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                edition = "2021"
                [dependencies]
                core = { path = "../core" }
            "#,
        )
        .file(
            "mid/src/lib.rs",
            "pub fn marker() -> &'static str { core::MARKER }",
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                edition = "2021"
                [dependencies]
                mid = { path = "../mid" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", mid::marker()); }"#,
        )
        .build();

    let (sender, receiver) = mpsc::channel();
    let builds = 6;
    for index in 0..builds {
        let mut command = p
            .cargo(if index % 2 == 0 { "check" } else { "build" })
            .arg("-Zfine-grain-locking")
            .masquerade_as_nightly_cargo(&["fine grain locking"])
            .build_command();
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = ChildGuard::spawn(&mut command);
        let sender = sender.clone();
        thread::spawn(move || {
            let _ = sender.send(child.wait_with_output());
        });
    }
    for _ in 0..builds {
        let output = receiver
            .recv_timeout(Duration::from_secs(180))
            .expect("a concurrent build hung on unit locks");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    p.cargo("build")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
    p.process(p.bin("app")).with_stdout_data("one\n").run();
}

/// If a pre-worker step (such as fingerprint invalidation) fails after
/// acquiring a dirty unit's exclusive lock, the lock must be released
/// immediately rather than staying held for the rest of a `--keep-going` build.
#[cargo_test]
fn pre_worker_invalidation_error_releases_unit_lock() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["target_crate", "slow"]
                resolver = "3"
            "#,
        )
        .file(
            "target_crate/Cargo.toml",
            &basic_manifest("target_crate", "0.1.0"),
        )
        .file("target_crate/src/lib.rs", "pub fn val() -> u32 { 1 }")
        .file("slow/Cargo.toml", &basic_manifest("slow", "0.1.0"))
        .file(
            "slow/build.rs",
            r#"
                use std::path::Path;
                use std::time::{Duration, Instant};
                fn main() {
                    println!("cargo::rerun-if-env-changed=SLOW_WAIT");
                    if std::env::var_os("SLOW_WAIT").is_some() {
                        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                        std::fs::write(root.join("slow.started"), "1").unwrap();
                        let release = root.join("slow.release");
                        let deadline = Instant::now() + Duration::from_secs(60);
                        while !release.exists() && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            "#,
        )
        .file("slow/src/lib.rs", "")
        .build();

    // First build so `target_crate` has an existing fingerprint file.
    p.cargo("check -p target_crate")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .run();

    // Dirty `target_crate` and make its fingerprint file read-only so
    // `fingerprint::invalidate` fails after the exclusive unit lock is taken.
    p.change_file("target_crate/src/lib.rs", "pub fn val() -> u32 { 2 }");
    let fp_path = find_file_named(
        &p.build_dir().join("debug/build/target_crate"),
        "lib-target_crate",
    )
    .expect("expected fingerprint file for target_crate");
    let _restore = RestoreWritable(fp_path.clone());
    let mut perms = std::fs::metadata(&fp_path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&fp_path, perms).unwrap();
    if std::fs::OpenOptions::new()
        .write(true)
        .open(&fp_path)
        .is_ok()
    {
        // Running as a privileged user (e.g. root) that ignores read-only mode.
        return;
    }

    let started_marker = p.root().join("slow.started");
    let release_marker = p.root().join("slow.release");

    let mut cmd = p
        .cargo("check --workspace --keep-going -j 2")
        .arg("-Zfine-grain-locking")
        .env("SLOW_WAIT", "1")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .build_command();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = ChildGuard::spawn(&mut cmd);
    let stderr = StderrStream::start(child.take_stderr());

    wait_for_file(&started_marker, Some(&mut child), "slow build script start");
    stderr.wait_for_contains("failed to write", "fingerprint invalidation error");
    assert!(
        child.try_wait().is_none(),
        "cargo exited before `slow.release` was written"
    );

    let lock_path = find_file_named(&p.build_dir().join("debug/build/target_crate"), ".lock")
        .expect("expected lock file for target_crate");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    let acquired = file.try_lock().is_ok();
    drop(file);
    assert!(
        child.try_wait().is_none(),
        "cargo exited while checking whether `target_crate`'s lock was released"
    );

    std::fs::write(&release_marker, "1").unwrap();
    let out = child.wait_with_output();
    let full_stderr = stderr.finish();
    assert!(
        !out.status.success(),
        "expected invalidation error to fail build:\n{full_stderr}"
    );
    assert!(
        acquired,
        "target_crate's exclusive unit lock stayed held after pre-worker invalidation error"
    );
}

/// When a concurrent build holds a shared lock on a unit built with different
/// inputs, a conflicting build must not reuse the mismatched unit: it falls
/// back to an exclusive build-directory retry, rebuilds with its own inputs,
/// and leaves a follow-up build fresh.
#[cargo_test]
fn conflict_fallback_retries_exclusively_without_reusing_mismatched_unit() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["shared", "holder", "app"]
                resolver = "3"
            "#,
        )
        .file(
            "shared/Cargo.toml",
            r#"
                [package]
                name = "shared"
                version = "0.1.0"
                edition = "2021"
                links = "shared_link"
            "#,
        )
        .file(
            "shared/build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=VARIANT");
                    let variant = std::env::var("VARIANT").unwrap_or_default();
                    println!("cargo::rustc-env=VARIANT_OUT={variant}");
                }
            "#,
        )
        .file(
            "shared/src/lib.rs",
            r#"pub const VARIANT: &str = env!("VARIANT_OUT");"#,
        )
        .file(
            "holder/Cargo.toml",
            r#"
                [package]
                name = "holder"
                edition = "2021"
                [dependencies]
                shared = { path = "../shared" }
            "#,
        )
        .file(
            "holder/build.rs",
            r#"
                use std::path::Path;
                use std::time::{Duration, Instant};
                fn main() {
                    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                    std::fs::write(root.join("holder.started"), "1").unwrap();
                    let release = root.join("holder.release");
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !release.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            "#,
        )
        .file(
            "holder/src/lib.rs",
            "pub fn variant() -> &'static str { shared::VARIANT }",
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                edition = "2021"
                [dependencies]
                shared = { path = "../shared" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", shared::VARIANT); }"#,
        )
        .build();

    let holder_started = p.root().join("holder.started");
    let holder_release = p.root().join("holder.release");
    let shared_build_dir = p.root().join("shared-build-dir");
    let target_a = p.root().join("target-a");
    let target_b = p.root().join("target-b");

    // Process A builds `shared` with VARIANT=alpha, downgrades `shared`'s lock
    // to shared, and then pauses inside `holder`'s build script while keeping
    // that shared lock alive.
    let mut first_cmd = p
        .cargo("build -p holder")
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg(&target_a)
        .env("CARGO_BUILD_BUILD_DIR", &shared_build_dir)
        .env("VARIANT", "alpha")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .build_command();
    first_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut first = ChildGuard::spawn(&mut first_cmd);
    wait_for_file(
        &holder_started,
        Some(&mut first),
        "holder build script start after building shared(alpha)",
    );

    // Process B wants `shared` with VARIANT=beta. Because process A holds a
    // shared lock on `shared` built from `alpha`, process B must hit the
    // conflict fallback and block waiting for process A rather than hanging or
    // reusing `alpha`.
    let mut second_cmd = p
        .cargo("build -p app")
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg(&target_b)
        .env("CARGO_BUILD_BUILD_DIR", &shared_build_dir)
        .env("VARIANT", "beta")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .build_command();
    second_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut second = ChildGuard::spawn(&mut second_cmd);
    let second_stderr = StderrStream::start(second.take_stderr());

    second_stderr.wait_for_contains(
        "waiting for other builds using conflicting units to finish",
        "conflict fallback status",
    );
    assert!(
        first.try_wait().is_none(),
        "process A exited before `holder.release` was written"
    );

    // Release process A so process B's exclusive retry proceeds and builds
    // `shared` with VARIANT=beta.
    std::fs::write(&holder_release, "1").unwrap();
    let first_out = first.wait_with_output();
    let second_out = second.wait_with_output();
    let second_stderr = second_stderr.finish();
    assert!(
        first_out.status.success(),
        "first failed: {}",
        String::from_utf8_lossy(&first_out.stderr)
    );
    assert!(
        second_out.status.success(),
        "second failed:\n{second_stderr}"
    );

    p.process(
        target_b
            .join("debug")
            .join(format!("app{}", std::env::consts::EXE_SUFFIX)),
    )
    .with_stdout_data("beta\n")
    .run();

    // A follow-up build with VARIANT=beta must be completely fresh.
    p.cargo("build -p app")
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg(&target_b)
        .env("CARGO_BUILD_BUILD_DIR", &shared_build_dir)
        .env("VARIANT", "beta")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
}

/// Multiple `cargo doc` targets in the same package share one `LockKey`
/// (`use_pkg_dir` is false for doc units). Building them in parallel under
/// `-Zfine-grain-locking` must not self-block or trigger conflict fallback.
#[cargo_test]
fn multi_target_cargo_doc_sharing_lock_key_succeeds() {
    let p = project()
        .file("Cargo.toml", &basic_manifest("docpkg", "0.1.0"))
        .file("src/lib.rs", "/// Lib doc.\npub fn lib_fn() {}\n")
        .file("src/main.rs", "/// Main doc.\nfn main() {}\n")
        .file("src/bin/other.rs", "/// Other doc.\nfn main() {}\n")
        .build();

    p.cargo("doc --no-deps -j 3")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .with_stderr_does_not_contain("waiting for other builds using conflicting units")
        .run();

    p.cargo("doc --no-deps -j 3")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .with_stderr_does_not_contain("[DOCUMENTING] [..]")
        .run();
}

/// Changing a build script's `rerun-if-env-changed` directives between builds
/// must not panic on a stale memoized fingerprint hash cached during
/// `recheck_fresh`, and a follow-up build must be fresh.
#[cargo_test]
fn changed_build_script_rerun_directives_do_not_panic() {
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=OLD");
                }
            "#,
        )
        .file("src/lib.rs", "pub fn ok() {}")
        .build();

    p.cargo("build")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .run();

    p.change_file(
        "build.rs",
        r#"
            fn main() {
                println!("cargo::rerun-if-env-changed=NEW");
            }
        "#,
    );

    p.cargo("build")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .run();

    p.cargo("build")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
}

/// A staggered second build must not block in planning on a unit another Cargo
/// process is actively compiling: it must compile independent units immediately
/// and reuse the busy unit once its peer finishes.
#[cargo_test]
fn staggered_build_does_not_block_in_planning_on_busy_unit() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["app", "slow", "fast"]
                resolver = "3"
            "#,
        )
        .file("slow/Cargo.toml", &basic_manifest("slow", "0.1.0"))
        .file(
            "slow/build.rs",
            r#"
                use std::io::Write as _;
                use std::path::Path;
                use std::time::{Duration, Instant};
                fn main() {
                    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                    let mut runs = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(root.join("slow.runs"))
                        .unwrap();
                    writeln!(runs, "1").unwrap();
                    drop(runs);
                    std::fs::write(root.join("slow.started"), "1").unwrap();
                    let release = root.join("slow.release");
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !release.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    println!("cargo::rustc-env=SLOW_OK=1");
                }
            "#,
        )
        .file(
            "slow/src/lib.rs",
            r#"pub const SLOW: &str = env!("SLOW_OK");"#,
        )
        .file("fast/Cargo.toml", &basic_manifest("fast", "0.1.0"))
        .file(
            "fast/build.rs",
            r#"
                use std::path::Path;
                fn main() {
                    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                    std::fs::write(root.join("fast.ran"), "1").unwrap();
                    println!("cargo::rustc-env=FAST_OK=1");
                }
            "#,
        )
        .file(
            "fast/src/lib.rs",
            r#"pub const FAST: &str = env!("FAST_OK");"#,
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                edition = "2021"
                [dependencies]
                slow = { path = "../slow" }
                fast = { path = "../fast" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}-{}", slow::SLOW, fast::FAST); }"#,
        )
        .build();

    let started_marker = p.root().join("slow.started");
    let release_marker = p.root().join("slow.release");
    let fast_marker = p.root().join("fast.ran");
    let runs_marker = p.root().join("slow.runs");
    let shared_build_dir = p.root().join("shared-build-dir");
    let target_a = p.root().join("target-a");
    let target_b = p.root().join("target-b");

    let mut first_cmd = p
        .cargo("build -p slow")
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg(&target_a)
        .env("CARGO_BUILD_BUILD_DIR", &shared_build_dir)
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .build_command();
    first_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut first = ChildGuard::spawn(&mut first_cmd);

    // Wait until process A is actively executing `slow`'s build script (holding
    // its exclusive unit lock).
    wait_for_file(&started_marker, Some(&mut first), "slow build script start");

    // Start process B while `slow` is locked exclusively by process A.
    let mut second_cmd = p
        .cargo("build -p app")
        .arg("-Zfine-grain-locking")
        .arg("--target-dir")
        .arg(&target_b)
        .env("CARGO_BUILD_BUILD_DIR", &shared_build_dir)
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .build_command();
    second_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut second = ChildGuard::spawn(&mut second_cmd);

    // Process B must NOT block in planning on `slow`: it must finish planning
    // and run `fast` while `slow` is still held by process A.
    wait_for_file(
        &fast_marker,
        Some(&mut second),
        "independent `fast` build script while `slow` is busy",
    );
    assert!(
        first.try_wait().is_none(),
        "process A exited before `slow.release` was written"
    );

    // Release `slow` so both builds finish cleanly.
    std::fs::write(&release_marker, "1").unwrap();
    let first_out = first.wait_with_output();
    let second_out = second.wait_with_output();
    assert!(
        first_out.status.success(),
        "first failed: {}",
        String::from_utf8_lossy(&first_out.stderr)
    );
    let second_stderr = String::from_utf8_lossy(&second_out.stderr);
    assert!(
        second_out.status.success(),
        "second failed: {second_stderr}"
    );
    assert!(
        !second_stderr.contains("Blocking waiting for file lock"),
        "staggered build unexpectedly blocked on a unit lock:\n{second_stderr}"
    );
    // Confirm process B reused `slow`'s build script output from process A
    // instead of running it a second time.
    let runs = std::fs::read_to_string(&runs_marker).unwrap();
    assert_eq!(
        runs.lines().count(),
        1,
        "expected `slow` build script to run once and be reused by process B, got:\n{runs}"
    );
    p.process(
        target_b
            .join("debug")
            .join(format!("app{}", std::env::consts::EXE_SUFFIX)),
    )
    .with_stdout_data("1-1\n")
    .run();
}

/// When a dirty unit fails (for example under `--keep-going`), its exclusive
/// unit lock must be released immediately while peer units are still running.
#[cargo_test]
fn failed_dirty_unit_releases_exclusive_lock_immediately() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["broken", "slow"]
                resolver = "3"
            "#,
        )
        .file("broken/Cargo.toml", &basic_manifest("broken", "0.1.0"))
        .file("broken/src/lib.rs", "this is a syntax error;")
        .file("slow/Cargo.toml", &basic_manifest("slow", "0.1.0"))
        .file(
            "slow/build.rs",
            r#"
                use std::path::Path;
                use std::time::{Duration, Instant};
                fn main() {
                    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                    std::fs::write(root.join("slow.started"), "1").unwrap();
                    let release = root.join("slow.release");
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !release.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            "#,
        )
        .file("slow/src/lib.rs", "")
        .build();

    let started_marker = p.root().join("slow.started");
    let release_marker = p.root().join("slow.release");

    let mut cmd = p
        .cargo("check --workspace --keep-going -j 2")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .build_command();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = ChildGuard::spawn(&mut cmd);
    let stderr = StderrStream::start(child.take_stderr());

    // Wait until `slow` is actively blocked AND `broken` has already failed.
    wait_for_file(&started_marker, Some(&mut child), "slow build script start");
    stderr.wait_for_contains("could not compile `broken`", "broken crate failure");
    assert!(
        child.try_wait().is_none(),
        "cargo exited before `slow.release` was written"
    );

    let lock_path = find_file_named(&p.build_dir().join("debug/build/broken"), ".lock")
        .expect("expected lock file for broken crate");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    let acquired = file.try_lock().is_ok();
    drop(file);
    assert!(
        child.try_wait().is_none(),
        "cargo exited while checking whether `broken`'s lock was released"
    );

    std::fs::write(&release_marker, "1").unwrap();
    let out = child.wait_with_output();
    let full_stderr = stderr.finish();
    assert!(
        !out.status.success(),
        "expected broken crate to fail:\n{full_stderr}"
    );
    assert!(
        acquired,
        "broken crate's exclusive unit lock stayed held while slow peer unit was still running"
    );
}

/// If a pipelined library fails during codegen *after* emitting `.rmeta`, its
/// exclusive unit lock must be downgraded to shared (not fully unlocked) so
/// downstream dependents in this build can keep reading `.rmeta` safely while
/// other processes cannot overwrite it.
#[cfg(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64",
))]
#[cargo_test]
fn failed_unit_after_rmeta_downgrades_lock_to_shared() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["mid", "downstream", "slow"]
                resolver = "3"
            "#,
        )
        .file("mid/Cargo.toml", &basic_manifest("mid", "0.1.0"))
        .file(
            "mid/src/lib.rs",
            r#"
                pub fn trigger() {
                    // Fails in LLVM codegen *after* rustc emits `.rmeta`.
                    unsafe { core::arch::asm!("definitely_not_a_real_opcode_xyz"); }
                }
            "#,
        )
        .file(
            "downstream/Cargo.toml",
            r#"
                [package]
                name = "downstream"
                edition = "2021"
                [dependencies]
                mid = { path = "../mid" }
            "#,
        )
        .file("downstream/src/lib.rs", "pub fn call() { mid::trigger(); }")
        .file("slow/Cargo.toml", &basic_manifest("slow", "0.1.0"))
        .file(
            "slow/build.rs",
            r#"
                use std::path::Path;
                use std::time::{Duration, Instant};
                fn main() {
                    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                    std::fs::write(root.join("slow.started"), "1").unwrap();
                    let release = root.join("slow.release");
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !release.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            "#,
        )
        .file("slow/src/lib.rs", "")
        .build();

    let started_marker = p.root().join("slow.started");
    let release_marker = p.root().join("slow.release");

    let mut cmd = p
        .cargo("build --workspace --keep-going -j 3")
        .arg("-Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine grain locking"])
        .build_command();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = ChildGuard::spawn(&mut cmd);
    let stderr = StderrStream::start(child.take_stderr());

    wait_for_file(&started_marker, Some(&mut child), "slow build script start");
    stderr.wait_for_contains("could not compile `mid`", "post-rmeta mid codegen failure");
    assert!(
        child.try_wait().is_none(),
        "cargo exited before `slow.release` was written"
    );

    let lock_path = find_file_named(&p.build_dir().join("debug/build/mid"), ".lock")
        .expect("expected lock file for mid");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    let exclusive_blocked = matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock));
    let shared_acquired = file.try_lock_shared().is_ok();
    drop(file);
    assert!(
        child.try_wait().is_none(),
        "cargo exited while checking whether `mid`'s lock was downgraded to shared"
    );

    std::fs::write(&release_marker, "1").unwrap();
    let out = child.wait_with_output();
    let full_stderr = stderr.finish();
    assert!(
        !out.status.success(),
        "expected mid codegen failure to fail build:\n{full_stderr}"
    );
    assert!(
        exclusive_blocked,
        "mid's unit lock was fully unlocked after emitting .rmeta instead of staying shared:\n{full_stderr}"
    );
    assert!(
        shared_acquired,
        "mid's exclusive unit lock was not downgraded to shared after post-.rmeta failure:\n{full_stderr}"
    );
}
