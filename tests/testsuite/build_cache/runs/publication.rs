//! Publication, retry and refusal of observed build script runs.

use super::*;

// Leave the scratch name for Cargo to remove. Embedding OUT_DIR makes
// the first ordinary run request a trial at a permanent location.
const TEMPORARY_LINK: &str = r#"
    let scratch = std::env::temp_dir().join("generated");
    std::fs::write(&scratch, out.as_os_str().as_encoded_bytes()).unwrap();
    std::fs::hard_link(&scratch, out.join("linked")).unwrap();
"#;

fn temporary_link_check(p: &Project) -> Execs {
    let mut cmd = cargo(p, "check");
    // Keep Cargo's temporary directory on the same filesystem as both
    // the local target and the permanent folders under Cargo home.
    cmd.env("TMPDIR", paths::root());
    cmd
}

fn assert_temporary_link_installed(p: &Project) -> std::path::PathBuf {
    use std::os::unix::fs::MetadataExt;

    let [out] = folders().try_into().unwrap();
    let record = p
        .glob(p.build_dir().join("debug/build/**/root-output"))
        .next()
        .unwrap()
        .unwrap();
    let location = out.as_os_str().as_encoded_bytes();
    assert_eq!(std::fs::read(record).unwrap(), location);
    let linked = out.join("linked");
    let metadata = linked.metadata().unwrap();
    assert_eq!(metadata.nlink(), 1);
    assert!(metadata.permissions().readonly());
    assert_eq!(std::fs::read(linked).unwrap(), location);
    out
}

#[cargo_test]
fn temporary_link_in_native_initial_folder() {
    native_package(TEMPORARY_LINK);
    let first = native_worktree("first");
    temporary_link_check(&first)
        .env(NATIVE, "true")
        .with_stderr_contains(RUN)
        .run();
    let native = assert_temporary_link_installed(&first);
    assert!(native.ends_with("out"));
    let second = native_worktree("second");
    temporary_link_check(&second)
        .env(NATIVE, "true")
        .with_stderr_does_not_contain(RUN)
        .run();
    assert_eq!(assert_temporary_link_installed(&second), native);
}

#[cargo_test]
fn temporary_link_in_permanent_folder_trial() {
    let library = r#"pub const DIR: &str = include_str!(concat!(env!("OUT_DIR"), "/linked"));"#;
    let project = |name| worktree(name, TEMPORARY_LINK, library);
    temporary_link_check(&project("first"))
        .with_stderr_contains(RUN)
        .run();
    assert!(folders().is_empty());

    let trial = project("trial");
    temporary_link_check(&trial)
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::runs=debug",
        )
        .with_stderr_contains("[..]starting a build script trial[..]")
        .with_stderr_contains(RUN)
        .run();
    let permanent = assert_temporary_link_installed(&trial);

    let third = project("third");
    temporary_link_check(&third)
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain(COMPILE)
        .run();
    assert_eq!(assert_temporary_link_installed(&third), permanent);
}

#[cargo_test]
fn trial_can_inspect_the_parent_of_its_temporary_directory() {
    temporary_parent_trial("", false);
}

#[cargo_test]
fn trial_can_use_an_external_target_as_its_temporary_parent() {
    temporary_parent_trial("", true);
}

#[cargo_test]
fn rejected_trial_can_inspect_the_parent_of_its_temporary_directory() {
    temporary_parent_trial(r#"panic!("ordinary output required");"#, false);
}

#[cargo_test]
fn unsupported_trial_mode_preserves_the_temporary_parent_until_rejection() {
    temporary_parent_trial(
        r#"use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(out.join("mode"), std::fs::Permissions::from_mode(0o1644)).unwrap();"#,
        false,
    );
}

fn temporary_parent_trial(refusal: &str, external: bool) {
    let inspect = if external {
        "std::env::temp_dir().parent().unwrap()"
    } else {
        r#""scratch""#
    };
    let script = format!(
        r#"{EMBED}
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata({inspect}).unwrap().mode();
        std::fs::write(out.join("mode"), mode.to_string()).unwrap();
        if !out.ends_with("out") {{
            {refusal}
        }}
    "#
    );
    let check = |name| {
        let p = worktree(name, &script, EMBEDDED);
        let (scratch, target) = if external {
            let dir = paths::root().join("scratch").join(name);
            (dir.clone(), dir)
        } else {
            let dir = p.root().join("scratch");
            (dir.clone(), dir.join("target"))
        };
        std::fs::create_dir_all(&scratch).unwrap();
        let mut cmd = cargo(&p, "check");
        cmd.env("TMPDIR", &scratch)
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug")
            .arg("--target-dir")
            .arg(target);
        cmd
    };
    let trial = "starting a build script trial";
    let tied = "temporary parent and publication probe share a timestamp";
    let run = |name| {
        let output = check(name).with_stderr_contains(RUN).run();
        String::from_utf8(output.stderr).unwrap()
    };
    // A coarse clock can make the parent indistinguishable from an edit
    // during the run. In that case the only safe action is a local run.
    let first = run("first");
    if first.contains(tied) {
        assert!(
            first.contains("observed an input") && first.contains("scratch"),
            "{first}"
        );
        assert!(folders().is_empty());
        return;
    }
    let second = run("trial");
    if !second.contains(trial) {
        assert!(second.contains(tied), "{second}");
        assert!(folders().is_empty());
        return;
    }
    if !refusal.is_empty() {
        assert!(folders().is_empty());
        let last = run("last");
        assert!(!last.contains(trial), "{last}");
    } else {
        assert_eq!(folders().len(), 1);
        check("last").with_stderr_does_not_contain(RUN).run();
    }
}

#[cargo_test]
fn trial_retries_after_object_storage_recovers() {
    let script = format!(
        r#"{EMBED}
        if !out.ends_with("out") {{
            std::fs::write(out.join("extra"), "unique trial object").unwrap();
        }}
    "#
    );
    let project = |name| worktree(name, &script, EMBEDDED);
    executes(&project("initial"));
    // Block just this object write, leaving the index and manifests writable.
    // A mistaken permanent rejection would survive removal of the obstacle.
    let digest = blake3::hash(b"unique trial object").to_hex();
    let object = paths::cargo_home()
        .join("storage/v2/objects")
        .join(&digest[..2])
        .join(&digest[2..]);
    std::fs::create_dir_all(&object).unwrap();
    cargo(&project("blocked"), "check")
        .env("CARGO_LOG", "cargo::compiler::custom_build=debug")
        .with_stderr_contains("[..]failed to share a build script trial[..]")
        .with_stderr_contains(RUN)
        .run();
    assert!(folders().is_empty());
    std::fs::remove_dir(object).unwrap();
    cargo(&project("retry"), "check")
        .with_stderr_contains(RUN)
        .run();
    let [folder] = folders().try_into().unwrap();
    assert_eq!(
        std::fs::read_to_string(folder.join("extra")).unwrap(),
        "unique trial object"
    );
    reuses(&project("restored"));
}

#[cargo_test]
fn rejected_trial_does_not_leave_a_sealed_folder() {
    // Generalization rejects a NUL even when execution and output capture
    // succeeded. The trial never announced a result that needs its folder.
    permanent_trial_refusal(r#"eprintln!("unshareable\0message");"#);
}

#[cargo_test]
fn unrepresentable_trial_output_is_not_retried() {
    permanent_trial_refusal(
        r#"
        use std::os::unix::ffi::OsStrExt;
        std::fs::write(out.join(std::ffi::OsStr::from_bytes(b"\xff")), "extra").unwrap();
        "#,
    );
}

#[cargo_test]
fn unreadable_output_does_not_disable_later_turns() {
    // Removing an empty OUT_DIR makes the post-run scan fail even when
    // running as root. The script itself and the observer both succeed.
    let script = r#"
        if Path::new("remove").exists() {
            std::fs::remove_dir(&out).unwrap();
        }
    "#;
    let p = worktree("missing", script, "");
    p.change_file("remove", "");
    let output = cargo(&p, "check")
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains("[..]produced output that Cargo could not read[..]")
        .with_stderr_contains(RUN)
        .run();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        member_script_record(&stderr)["publication"],
        "record-error",
        "{stderr}"
    );
    assert!(
        p.glob(paths::cargo_home().join("storage/v2/.locks/leases/*/*.lock"))
            .all(|lock| lock.unwrap().metadata().unwrap().len() == 0)
    );
    cargo(&worktree("present", script, ""), "check")
        .with_stderr_contains(RUN)
        .run();
    reuses(&worktree("restored", script, ""));
}

#[cargo_test]
fn unrepresentable_symlink_target_suppresses_future_turns() {
    let script = r#"
        use std::os::unix::ffi::OsStrExt;
        let target = std::ffi::OsStr::from_bytes(b"\xff");
        std::os::unix::fs::symlink(target, out.join("link")).unwrap();
    "#;
    let p = worktree("first", script, "");
    executes(&p);
    assert!(
        p.glob(paths::cargo_home().join("storage/v2/.locks/leases/*/*.lock"))
            .any(|lock| lock.unwrap().metadata().unwrap().len() != 0)
    );
    executes(&worktree("second", script, ""));
    assert!(folders().is_empty());
}

fn permanent_trial_refusal(body: &str) {
    let script = format!(r#"{EMBED} if !out.ends_with("out") {{ {body} }}"#);
    let check = |name| {
        let mut cmd = cargo(&worktree(name, &script, EMBEDDED), "check");
        cmd.env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::runs=debug",
        );
        cmd
    };
    let trial = "[..]starting a build script trial[..]";
    check("first").with_stderr_contains(RUN).run();
    check("second")
        .with_stderr_contains(trial)
        .with_stderr_contains(RUN)
        .run();
    assert!(folders().is_empty());
    check("third")
        .with_stderr_does_not_contain(trial)
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn interrupted_and_unobserved_trials_are_retried() {
    let trial = r#"
        if !out.ends_with("out") {
            match std::fs::read_to_string("action").as_deref() {
                Ok("interrupt") => std::process::abort(),
                Ok(action) => {
                    // A path longer than PATH_MAX cannot be observed.
                    assert!(std::fs::metadata("x".repeat(8192)).is_err());
                    if action == "fail" {
                        std::process::exit(1);
                    }
                }
                Err(_) => {}
            }
        }
    "#;
    let script = format!("{EMBED} {trial}");
    let project = |name| worktree(name, &script, EMBEDDED);
    executes(&project("initial"));
    for action in ["interrupt", "incomplete", "fail"] {
        let p = project(action);
        p.change_file("action", action);
        cargo(&p, "check")
            .env(
                "CARGO_LOG",
                "cargo::shared_storage::build_cache::runs=debug",
            )
            .with_stderr_contains("[..]starting a build script trial[..]")
            .with_stderr_contains(RUN)
            .run();
        assert!(folders().is_empty());
    }
    cargo(&project("retry"), "check")
        .with_stderr_contains(RUN)
        .run();
    assert_eq!(folders().len(), 1);
    reuses(&project("restored"));
}

#[cargo_test]
fn changed_input_allows_another_attempt_in_a_permanent_folder() {
    let trial = r#"
        std::fs::read("input").unwrap();
        if !out.ends_with("out") && Path::new("action").exists() {
            let ready = out.join("ready");
            std::fs::write(&ready, "").unwrap();
            let start = std::time::Instant::now();
            while ready.exists() {
                assert!(start.elapsed().as_secs() < 30);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            match std::fs::read_to_string("action").unwrap().as_str() {
                "fail" => panic!("trial failed"),
                "location" => {
                    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                    std::fs::write(out.join("local"), dir).unwrap();
                }
                "change" => {}
                _ => unreachable!(),
            }
        }
    "#;
    let script = format!("{EMBED} {trial}");
    let project = |name| worktree(name, &script, EMBEDDED);
    let check = |p: &Project| {
        let mut cmd = cargo(p, "check");
        cmd.env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::runs=debug",
        );
        cmd
    };
    // The bytes stay identical for lookup, but publication must fail.
    let change = |p: &Project| {
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::open(p.root().join("input"))
            .unwrap()
            .set_modified(future)
            .unwrap();
    };
    let first = project("ordinary");
    change(&first);
    let transient = "[..]was not shared because it observed an input[..]/input[..]";
    let output = check(&first)
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(transient)
        .run();
    let log = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        member_script_record(&log)["publication"],
        "changed-inputs",
        "{log}"
    );
    // A race must not disable coordination on the next attempt.
    assert!(
        first
            .glob(paths::cargo_home().join("storage/v2/.locks/leases/*/*.lock"))
            .all(|lock| lock.unwrap().metadata().unwrap().len() == 0)
    );
    check(&project("stable")).with_stderr_contains(RUN).run();
    assert!(folders().is_empty());

    // A known future timestamp skips the provisional run altogether.
    let recurring = project("recurring");
    change(&recurring);
    check(&recurring)
        .with_stderr_does_not_contain("[..]discarding the folder of a build script[..]")
        .with_stderr_contains(transient)
        .run();
    assert!(folders().is_empty());

    // Wait for the provisional script to read its input before changing
    // the timestamp. Even failures must not reject the original inputs.
    for action in ["change", "location", "fail"] {
        let p = project(action);
        p.change_file("action", action);
        let mut cmd = check(&p).build_command();
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let worker = std::thread::spawn(move || cmd.output().unwrap());
        let mut changed = false;
        while !worker.is_finished() {
            let mut ready = folders().into_iter().map(|dir| dir.join("ready"));
            if let Some(ready) = ready.find(|p| p.exists()) {
                change(&p);
                std::fs::remove_file(ready).unwrap();
                changed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let output = worker.join().unwrap();
        let reason = if action == "change" {
            "[..]discarding the folder of a build script[..]"
        } else {
            "[..]discarding a rejected folder after its inputs changed[..]"
        };
        execs()
            .with_stderr_contains(reason)
            .with_stderr_contains(transient)
            .run_output(&output);
        assert!(changed);
        assert!(folders().is_empty());
    }
    check(&project("retry")).with_stderr_contains(RUN).run();
    assert_eq!(folders().len(), 1);
    check(&project("restored"))
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain(COMPILE)
        .run();
    // A completed result still compares bytes without the publication guard.
    let hit = project("future-hit");
    change(&hit);
    check(&hit).with_stderr_does_not_contain(RUN).run();
}

#[cargo_test]
fn waiters_fall_back_after_a_trial_input_changes() {
    let hold = r#"
        std::fs::read("input").unwrap();
        if !out.ends_with("out") && Path::new("hold").exists() {
            let ready = out.join("ready");
            std::fs::write(&ready, "").unwrap();
            let start = std::time::Instant::now();
            while ready.exists() {
                assert!(start.elapsed().as_secs() < 60);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    "#;
    let script = format!("{EMBED} {hold}");
    let project = |name| worktree(name, &script, EMBEDDED);
    executes(&project("initial"));
    let owner = project("owner");
    owner.change_file("hold", "");
    let waiters = [project("left"), project("right")];
    let spawn = |p: &Project| {
        let log = p.root().with_extension("log");
        let child = cargo(p, "check")
            .masquerade_as_nightly_cargo(&["build-analysis", "build-cache"])
            .args(&["-Zbuild-analysis", "--config", "storage.history=true"])
            .env(
                "CARGO_LOG",
                "cargo::shared_storage::build_cache::runs=debug",
            )
            .build_command()
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        (child, log)
    };
    let start = std::time::Instant::now();
    let poll = || {
        assert!(start.elapsed().as_secs() < 45);
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let trial = spawn(&owner);
    let ready = loop {
        if let Some(path) = folders()
            .into_iter()
            .map(|dir| dir.join("ready"))
            .find(|p| p.exists())
        {
            break path;
        }
        poll();
    };
    let pending = waiters.each_ref().map(|p| {
        let mut worker = spawn(p);
        loop {
            let log = std::fs::read(&worker.1).unwrap();
            let log = String::from_utf8_lossy(&log);
            if log.contains("waiting for a concurrent build script trial") {
                break;
            }
            assert!(worker.0.try_wait().unwrap().is_none(), "{log}");
            poll();
        }
        worker
    });
    // An identical edit during the wait precedes the ordinary execution.
    // Keep the trial's own input in the future to prevent publication.
    waiters[0].change_file("input", "42");
    // Wait for the filesystem itself to leave the edited second. This
    // works even if the source timestamp has only whole-second precision.
    let seconds = |path: &std::path::Path| {
        filetime::FileTime::from_last_modification_time(&path.metadata().unwrap()).unix_seconds()
    };
    let edited = seconds(&waiters[0].root().join("input"));
    let clock = paths::root().join("clock");
    loop {
        std::fs::write(&clock, "").unwrap();
        if seconds(&clock) > edited {
            break;
        }
        poll();
    }
    std::fs::File::open(owner.root().join("input"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .unwrap();
    std::fs::remove_file(ready).unwrap();
    let mut attempts = 0;
    for (p, (mut child, log)) in std::iter::once((&owner, trial)).chain(waiters.iter().zip(pending))
    {
        let status = child.wait().unwrap();
        let log = std::fs::read_to_string(log).unwrap();
        assert!(status.success(), "{log}");
        attempts += log.matches("starting a build script trial").count();
        let waited = p.root() != owner.root();
        assert_eq!(log.matches(WAITS).count(), usize::from(waited), "{log}");
        let output = p
            .cargo("report cache -Zbuild-analysis --format json --group-by mode")
            .masquerade_as_nightly_cargo(&["build-analysis"])
            .run();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let script = report["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["name"] == "run-custom-build")
            .unwrap();
        assert_eq!(
            script["totals"]["lease_wait_us"].as_u64().unwrap() > 0,
            waited,
            "{report}"
        );
        assert_eq!(
            log.contains("was not shared because it observed an input"),
            p.root() == owner.root(),
            "{log}"
        );
        let outputs = p
            .glob("target/debug/build/member/*/out/data")
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        let [data] = outputs.as_slice() else {
            panic!(
                "expected one ordinary OUT_DIR for {:?}, found {outputs:?}\n{log}",
                p.root()
            );
        };
        // The generated code must reference the ordinary output too.
        let source = std::fs::read_to_string(data.with_file_name("lib.rs")).unwrap();
        assert!(
            source.contains(&format!("include_str!({data:?})")),
            "{source}\n{log}"
        );
        assert_eq!(std::fs::read_to_string(data).unwrap(), "text");
    }
    assert_eq!(attempts, 1);
    assert!(folders().is_empty());
    cargo(&project("retry"), "check")
        .with_stderr_contains(RUN)
        .run();
    assert_eq!(folders().len(), 1);
    reuses(&project("restored"));
}

#[cargo_test]
fn unchanged_parent_listing_allows_rejection_of_a_trial() {
    parent_probe_trial(
        r#"
        let parent = Path::new("target/debug/build");
        assert!(std::fs::read_dir(parent).unwrap().count() > 0);
    "#,
        false,
    );
}

#[cargo_test]
fn unchanged_absolute_listing_allows_rejection_of_a_trial() {
    parent_probe_trial(
        r#"
        let parent = std::env::current_dir().unwrap().join("target/debug/build");
        assert!(std::fs::read_dir(&parent).unwrap().count() > 0);
    "#,
        false,
    );
}

#[cargo_test]
fn unchanged_link_probe_allows_rejection_of_a_trial() {
    parent_probe_trial(
        r#"
        let parent = std::env::current_dir().unwrap().join("target/debug/build");
        assert!(std::fs::read_link(&parent).is_err());
    "#,
        false,
    );
}

#[cargo_test]
fn relative_stat_keeps_the_guard_on_an_absolute_listing() {
    parent_probe_trial(
        r#"
        let parent = std::env::current_dir().unwrap().join("target/debug/build");
        assert!(std::fs::read_dir(&parent).unwrap().count() > 0);
        assert!(std::fs::metadata("target/debug/build/").unwrap().is_dir());
    "#,
        true,
    );
}

fn parent_probe_trial(probe: &str, retry: bool) {
    let fail = r#"
        std::fs::write(out.join("path"), out.to_str().unwrap()).unwrap();
        if !out.ends_with("out") {
            // Advance ctime without changing the names or permissions.
            let file = parent.join("temporary");
            std::fs::write(&file, "").unwrap();
            std::fs::remove_file(file).unwrap();
            panic!("requires an ordinary OUT_DIR");
        }
    "#;
    let script = format!("{probe} {fail}");
    let check = |name| {
        let mut cmd = cargo(&worktree(name, &script, ""), "check");
        cmd.env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::runs=debug",
        );
        cmd
    };
    let trial = "[..]starting a build script trial[..]";
    check("first").with_stderr_contains(RUN).run();
    check("second")
        .with_stderr_contains(trial)
        .with_stderr_contains(RUN)
        .run();
    let mut third = check("third");
    if retry {
        third.with_stderr_contains(trial);
    } else {
        third.with_stderr_does_not_contain(trial);
    }
    third.with_stderr_contains(RUN).run();
}

#[cargo_test]
fn permanent_input_failure_after_a_timestamp_change() {
    let script = r#"
        std::fs::read("input").unwrap();
        std::fs::metadata("z-device").unwrap();
    "#;
    let p = worktree("mixed", script, "");
    std::os::unix::fs::symlink("/dev/null", p.root().join("z-device")).unwrap();
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    std::fs::File::open(p.root().join("input"))
        .unwrap()
        .set_modified(future)
        .unwrap();
    cargo(&p, "check")
        .with_stderr_contains("[..]runs in every worktree because it used `[..]/z-device`")
        .run();
}
