use std::path::Path;
use std::time::{Duration, Instant};

use cargo_test_support::Execs;
use cargo_test_support::paths::{self, CargoPathExt};

use super::provider::{Fault, Server};
use super::*;

fn library() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("LIB_INPUT") }"#,
        )
        .publish();
}

fn build(p: &Project, endpoint: &Path) -> Execs {
    let mut cmd = p.cargo("build -v -Zbuild-cache");
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_ENDPOINT", endpoint)
        .env("LIB_INPUT", "alpha")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#);
    cmd
}

fn evict() {
    paths::cargo_home().join("storage").rm_rf();
}

// Exact request counts require the initial lookup to finish before the
// prefetch deadline, even on a busy test host.
fn publish_cold(server: &Server, socket: &Path) {
    server.allow_timeout_ms(5000);
    build(&app("seed"), socket)
        .arg("--config")
        .arg("storage.request-timeout-ms=5000")
        .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "10000")
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .run();
    server.allow_timeout_ms(200);
}

#[cargo_test]
fn reuse_after_provider_restart() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let first = app("first");
    first
        .cargo("build")
        .env("LIB_INPUT", "alpha")
        .env("CARGO_STORAGE_ENDPOINT", &socket)
        .run();
    assert_eq!(server.count("GetCapabilities"), 0);
    server.fault(Fault::Conflict);
    build(&app("seed"), &socket)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert_eq!(server.count("PutIf"), 2);
    assert!(server.count("Put") >= 2);
    let index = server
        .keys()
        .into_iter()
        .find(|key| key.starts_with("index/"))
        .unwrap();
    drop(server);
    evict();

    let server = Server::start(&socket, &repo);
    server.fault(Fault::Disconnect);
    let consumer = app("consumer");
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    // The HTTP client may transparently reconnect on an idle socket.
    // The retried request must carry the same repository identity.
    assert!(server.count("GetCapabilities") >= 1);
    assert!(server.count("Get") >= 5);
    assert_eq!(server.count("PutIf"), 0);
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();

    // The new environment produces a distinct candidate. Lose the response
    // to its successful update and require an index reread.
    server.fault(Fault::LostReply);
    let changed = app("changed");
    let reads = server.count("Get");
    build(&changed, &socket)
        .env("LIB_INPUT", "beta")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    changed
        .process(changed.bin("app"))
        .with_stdout_data("beta\n")
        .run();
    assert!(server.count("Get") >= reads + 3);
    let root: serde_json::Value = serde_json::from_slice(&server.read(&index)).unwrap();
    assert_eq!(root["candidates"].as_array().unwrap().len(), 2);

    evict();
    server.fault(Fault::ReadOnly);
    let writes = server.count("PutIf");
    let puts = server.count("Put");
    build(&app("reader"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&app("writer"), &socket)
        .env("LIB_INPUT", "gamma")
        .env(
            "CARGO_LOG",
            "cargo::build_cache_report=debug,cargo::storage_summary=debug",
        )
        .with_stderr_contains(r#"[..]"publication":"queue-error"[..]"#)
        .with_stderr_contains(r#"[..]"unqueued":1[..]"#)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert_eq!(server.count("PutIf"), writes);
    assert_eq!(server.count("Put"), puts);
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn snapshot_restore_requires_a_compatible_provider() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let p = project().file("src/lib.rs", "pub fn original() {}").build();
    let vfs = || {
        let mut cmd = p.cargo("vfs -Zvirtual-paths");
        cmd.masquerade_as_nightly_cargo(&["virtual-paths"])
            .env("CARGO_STORAGE_ENDPOINT", &socket);
        cmd
    };
    let captured = vfs()
        .args(&["--capture", "src", "--publish"])
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&captured.stdout).unwrap().trim();
    let restore = |out: &str| {
        let mut cmd = vfs();
        cmd.args(&["--materialize", id, "--output", out]);
        cmd
    };
    restore("good").run();
    drop(server);
    evict();

    for (fault, message) in [
        (Fault::NoCapabilities, "[ERROR] storage request rejected"),
        (Fault::WrongService, "[ERROR] incompatible storage service"),
    ] {
        let server = Server::start(&socket, &repo);
        server.fault(fault);
        restore("retry")
            .with_status(101)
            .with_stderr_contains(message)
            .run();
        assert!(server.count("GetCapabilities") > 0);
        for method in ["Get", "Put", "PutIf"] {
            assert_eq!(server.count(method), 0);
        }
        assert!(!p.root().join("retry").exists());
        assert_eq!(p.read_file("good/lib.rs"), "pub fn original() {}");
    }

    let server = Server::start(&socket, &repo);
    restore("retry").run();
    assert!(server.count("Get") > 0);
    assert_eq!(p.read_file("retry/lib.rs"), "pub fn original() {}");
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn snapshot_pack_selection_failure_and_resume() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let p = project().file("src/lib.rs", "").build();
    let src = p.root().join("data");
    fs::create_dir(&src).unwrap();
    // Two packed groups separated by the 256-member v1 limit.
    let bytes = |i: u32| i.to_le_bytes();
    for i in 0..260 {
        fs::write(src.join(format!("{i:03}")), bytes(i)).unwrap();
    }
    let invoke = |args| {
        let mut cmd = p.cargo(args);
        cmd.arg("-Zvirtual-paths")
            .masquerade_as_nightly_cargo(&["virtual-paths"])
            .env("CARGO_STORAGE_ENDPOINT", &socket);
        cmd
    };
    let output = invoke("vfs --capture data --publish")
        .exec_with_output()
        .unwrap();
    let id = std::str::from_utf8(&output.stdout).unwrap().trim();
    src.rm_rf();
    evict();
    let restore = |out| {
        let mut cmd = invoke("vfs");
        cmd.arg("--materialize").arg(id).arg("--output").arg(out);
        cmd
    };
    let gets = server.count("Get");
    restore("file").args(&["--subtree", "003"]).run();
    assert_eq!(fs::read(p.root().join("file")).unwrap(), bytes(3));
    // Index, catalog, snapshot manifest and exactly one data pack.
    assert_eq!(server.count("Get") - gets, 4);
    let first = blake3::hash(&(0..256).flat_map(bytes).collect::<Vec<_>>());
    let first_path = repo.join("object").join(first.to_hex().as_str());
    let pack = fs::read(&first_path).unwrap();
    fs::remove_file(&first_path).unwrap();
    let member = bytes(4);
    fs::write(
        repo.join("object")
            .join(blake3::hash(&member).to_hex().as_str()),
        member,
    )
    .unwrap();
    let gets = server.count("Get");
    restore("loose").args(&["--subtree", "004"]).run();
    assert_eq!(fs::read(p.root().join("loose")).unwrap(), member);
    // The previous selection did not admit this sibling. Probe the
    // missing pack only once, then use the loose copy of this slice.
    assert_eq!(server.count("Get") - gets, 4);
    fs::write(first_path, pack).unwrap();
    server.fault(Fault::CorruptObject(first));
    restore("bad")
        .with_status(101)
        .with_stderr_contains("[ERROR] invalid virtual snapshot pack size")
        .run();
    assert!(!p.root().join("bad").exists());
    drop(server);
    let server = Server::start(&socket, &repo);
    server.fault(Fault::Disconnect);
    restore("good").run();
    for i in 0..260 {
        assert_eq!(
            fs::read(p.root().join(format!("good/{i:03}"))).unwrap(),
            bytes(i)
        );
    }
    let gets = server.count("Get");
    restore("warm").run();
    assert_eq!(server.count("Get"), gets);
}

#[cargo_test]
fn lost_create_reply_rereads_the_index_without_rewriting_it() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.fault(Fault::TruncatedReply);
    publish_cold(&server, &socket);
    // The first lookup missed. The second sees the committed create.
    assert_eq!(server.count("Get"), 2);
    assert_eq!(server.count("PutIf"), 1);
    evict();
    build(&app("fresh"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn transient_upload_failure_recovers_in_one_command() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.fault(Fault::BusyOnce);
    build(&app("producer"), &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .run();
    assert!(server.count("Put") >= 2);
    assert_eq!(server.count("PutIf"), 1);
    evict();
    build(&app("fresh"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn registry_library_waits_for_an_incoming_payload() {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    // Fill the foreground batch with the four leaves. Only regdep can be
    // fetched in the background. Its private dependency keeps it from
    // becoming runnable until the provider has the rlib ready to return.
    let mut dep = Package::new("regdep", "0.1.0");
    for name in ["a", "b", "c", "d"] {
        Package::new(name, "0.1.0").file("src/lib.rs", "").publish();
        dep.dep(name, "0.1.0");
    }
    Package::new("gate", "0.1.0")
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            r#"
            fn main() {
                let staged = std::path::PathBuf::from(std::env::var_os("STAGED").unwrap());
                println!("cargo:rerun-if-changed={}", staged.display());
                let start = std::time::Instant::now();
                while !staged.exists() {
                    assert!(start.elapsed().as_secs() < 10, "library was never staged");
                    std::thread::yield_now();
                }
            }
            "#,
        )
        .publish();
    dep.dep("gate", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("LIB_INPUT") }"#,
        )
        .publish();
    let project = |name: &str| {
        let p = app(name);
        let manifest = p.read_file("Cargo.toml");
        p.change_file(
            "Cargo.toml",
            &format!(
                "{manifest}\n[workspace.build-cache.package.gate]\nshare=false\n\
                [workspace.build-cache.package.app]\nshare=false\n"
            ),
        );
        p
    };
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let staged = temp.path().join("staged");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.allow_timeout_ms(5000);
    let command = |p: &Project, jobs: &str| {
        let mut cmd = build(p, &socket);
        cmd.arg(jobs)
            .arg("--config")
            .arg("profile.dev.debug=0")
            .arg("--config")
            .arg("storage.build-cache-wait=10")
            .arg("--config")
            .arg("storage.request-timeout-ms=5000")
            .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "10000")
            .env("STAGED", &staged)
            .env(
                "CARGO_LOG",
                "cargo::shared_storage::tier::persistence=trace,cargo::build_cache_report=debug",
            );
        cmd
    };
    let rlib = |p: &Project| {
        let mut files = p.glob("target/debug/build/regdep/*/out/*.rlib");
        let path = files.next().unwrap().unwrap();
        assert!(files.next().is_none());
        blake3::hash(&fs::read(path).unwrap())
    };
    let p = project("seed");
    fs::write(&staged, b"").unwrap();
    command(&p, "-j1").run();
    let hash = rlib(&p);
    for (jobs, expire) in [("-j1", false), ("-j2", false), ("-j1", true)] {
        for attempt in 1..=3 {
            // Keep the gate compiled. Its watched marker is removed on
            // every attempt so the script runs after the provider pauses.
            p.cargo("clean -p app -p regdep -p a -p b -p c -p d").run();
            evict();
            fs::remove_file(&staged).unwrap();
            let resume = server.pause_object(hash, staged.clone());
            let mut resumed = None;
            let mut child = command(&p, jobs)
                .build_command()
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut log = String::new();
            let waiting = "waiting for incoming library";
            let compiling = "--crate-name regdep ";
            for line in BufReader::new(child.stderr.take().unwrap()).lines() {
                let line = line.unwrap();
                // Force expiry by withholding the response until the ordinary
                // compilation starts, not by guessing how long it will take.
                if resumed.is_none() && line.contains(if expire { compiling } else { waiting }) {
                    resumed = Some(resume.send(()));
                }
                log.push_str(&line);
                log.push('\n');
            }
            assert!(child.wait().unwrap().success(), "{log}");
            assert!(matches!(resumed, Some(Ok(()))), "{log}");
            assert_eq!(log.matches(waiting).count(), 1, "{log}");
            let finished = "incoming library wait finished";
            assert_eq!(log.matches(finished).count(), 1, "{log}");
            let (before, after) = log.split_once(finished).unwrap();
            assert!(
                before.contains(waiting) && !before.contains(compiling),
                "{log}"
            );
            let release = log.lines().find(|line| line.contains(finished)).unwrap();
            p.process(p.bin("app")).with_stdout_data("alpha\n").run();
            assert_eq!(rlib(&p), hash);
            // Retry a prompt release only on confirmed budget expiry.
            if !expire && release.contains("expired=true") && attempt < 3 {
                continue;
            }
            assert!(release.contains(&format!("expired={expire}")), "{log}");
            assert_eq!(after.contains(compiling), expire, "{log}");
            let outcome = if expire { "miss" } else { "installed" };
            assert!(
                log.lines().any(|line| line.contains(r#""target":"regdep""#)
                    && line.contains(&format!(r#""outcome":"{outcome}""#))),
                "{log}"
            );
            break;
        }
    }
}

// Like the run-cache tests, this needs build script observation.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cargo_test]
fn native_script_yields_to_an_incoming_payload_while_work_is_ready() {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    // Fill foreground prefetch with ready units. The two links edges
    // order the script runs gate -> regdep -> app. When gate returns,
    // regdep's run has one more consumer (app's run) than gate's library.
    // It gets the single slot first and can yield it to that compilation.
    let mut dep = Package::new("regdep", "0.1.0");
    let mut manifest = String::from(
        "[package]\nname='regdep'\nversion='0.1.0'\nedition='2021'\nlinks='native'\n\
         [dependencies]\ngate='0.1.0'\n",
    );
    for name in ["a", "b", "c", "d"] {
        Package::new(name, "0.1.0").file("src/lib.rs", "").publish();
        dep.dep(name, "0.1.0");
        manifest.push_str(&format!("{name}='0.1.0'\n"));
    }
    Package::new("gate", "0.1.0")
        .links("gate")
        .file(
            "Cargo.toml",
            "[package]\nname='gate'\nversion='0.1.0'\nedition='2021'\nlinks='gate'",
        )
        .file(
            "src/lib.rs",
            r#"#[cfg(fail_gate)] compile_error!("gate failed while native script was queued");"#,
        )
        .file(
            "build.rs",
            r#"
            fn main() {
                let staged = std::path::PathBuf::from(std::env::var_os("STAGED").unwrap());
                println!("cargo:rerun-if-changed={}", staged.display());
                println!("cargo:rustc-check-cfg=cfg(fail_gate)");
                if staged.with_extension("fail").exists() {
                    println!("cargo:rustc-cfg=fail_gate");
                }
                let start = std::time::Instant::now();
                while !staged.exists() {
                    assert!(start.elapsed().as_secs() < 10, "native output was never staged");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            "#,
        )
        .publish();
    dep.dep("gate", "0.1.0")
        .links("native")
        .file("Cargo.toml", &manifest)
        .file(
            "build.rs",
            r#"
            fn main() {
                let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("value");
                std::fs::write(&path, "native output").unwrap();
                println!("cargo:value={}", path.display());
            }
            "#,
        )
        .file("src/lib.rs", r#"pub fn value() -> &'static str { "ok" }"#)
        .publish();
    let p = app("seed");
    p.change_file(
        "Cargo.toml",
        &format!(
            "{}\n[workspace.build-cache.package.gate]\nshare=false\n\
             [workspace.build-cache.package.app]\nshare=false\n",
            p.read_file("Cargo.toml")
        ),
    );
    // Check the restored file through the real downstream metadata path.
    p.change_file(
        "build.rs",
        r#"
        fn main() {
            let path = std::env::var_os("DEP_NATIVE_VALUE").unwrap();
            assert_eq!(std::fs::read(path).unwrap(), b"native output");
        }
        "#,
    );

    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let staged = temp.path().join("staged");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.allow_timeout_ms(5000);
    let command = |jobs: &str| {
        let mut cmd = build(&p, &socket);
        cmd.arg(jobs)
            .arg("--config")
            .arg("profile.dev.debug=0")
            .arg("--config")
            .arg("storage.build-cache-wait=10")
            .arg("--config")
            .arg("storage.request-timeout-ms=5000")
            .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "10000")
            .env("CARGO_STORAGE_BUILD_CACHE_NATIVE_FOLDERS", "true")
            .env("STAGED", &staged)
            .env(
                "CARGO_LOG",
                "cargo::compiler::job_queue=trace,cargo::build_cache_report=debug",
            );
        cmd
    };

    let runs_native = |line: &str| {
        line.contains("Running `")
            && line.contains("/build/regdep/")
            && line.contains("/out/build_script_build")
    };
    let yielding = "yielding native script to an incoming payload";
    let hash = blake3::hash(b"native output");
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Scenario {
        Cancel,
        Deliver,
        Drain,
        Spare,
    }
    use Scenario::*;
    let run = |jobs: &str, scenario: Scenario| {
        let cancel = scenario == Cancel;
        let fail = staged.with_extension("fail");
        let cancelled = "cancelling build cache waits";
        let needed = "resuming native script to fill a worker slot";
        for attempt in 1..=3 {
            // Retain the compiled scripts. Removing the watched marker
            // reruns gate and its links dependent for each reader.
            p.cargo("clean -p a -p b -p c -p d").run();
            evict();
            fs::remove_file(&staged).unwrap();
            if cancel {
                fs::write(&fail, b"").unwrap();
            }
            let mut resume = Some(server.pause_object(hash, staged.clone()));
            let mut released = None;
            let mut child = command(jobs)
                .build_command()
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut log = String::new();
            for line in BufReader::new(child.stderr.take().unwrap()).lines() {
                let line = line.unwrap();
                let release = match scenario {
                    Cancel => line.contains(cancelled),
                    Deliver => line.contains(yielding),
                    // Force fallback by withholding the response until the
                    // script starts, regardless of machine speed.
                    Drain | Spare => runs_native(&line),
                };
                if release && let Some(send) = resume.take() {
                    released = Some(send.send(()));
                }
                log.push_str(&line);
                log.push('\n');
            }
            let status = child.wait().unwrap();
            if cancel {
                fs::remove_file(&fail).unwrap();
                assert_eq!(status.code(), Some(101), "{log}");
                assert!(
                    log.contains("gate failed while native script was queued"),
                    "{log}"
                );
            } else {
                assert!(status.success(), "{log}");
            }
            // Retry only on confirmed server pause expiry, or when the
            // runner descheduled us until the backfill was exhausted.
            let timed_out = released.is_some_and(|result| result.is_err())
                || resume.as_ref().is_some_and(|send| send.send(()).is_err());
            let expired =
                scenario != Spare && (log.contains("expired=true") || !log.contains(yielding));
            if attempt < 3
                && (timed_out || expired || (scenario == Deliver && log.contains(needed)))
            {
                continue;
            }
            assert!(resume.is_none() && !timed_out, "{log}");
            assert!(!log.contains("--crate-name build_script_build "), "{log}");
            assert_eq!(
                log.matches(yielding).count(),
                usize::from(scenario != Spare),
                "{log}"
            );
            if scenario != Spare {
                let (_, after) = log.split_once(yielding).unwrap();
                assert!(after.contains("--crate-name gate "), "{log}");
            }
            let mut reports = log.lines().filter(|line| {
                line.contains(r#""package":"regdep""#)
                    && line.contains(r#""mode":"run-custom-build""#)
            });
            if cancel {
                assert!(!log.lines().any(runs_native), "{log}");
                assert!(
                    !log.contains(needed)
                        && !log.contains("finished yielding to a storage transfer"),
                    "{log}"
                );
                assert!(reports.next().is_none(), "{log}");
            } else {
                let outcome = if scenario == Deliver {
                    "installed"
                } else {
                    "miss"
                };
                assert!(
                    reports.any(|line| line.contains(&format!(r#""outcome":"{outcome}""#))),
                    "{log}"
                );
                if scenario == Drain {
                    assert!(log.contains(needed), "{log}");
                }
            }
            return;
        }
    };
    for jobs in ["-j1", "-j12"] {
        fs::write(&staged, b"").unwrap();
        p.cargo("clean").run();
        command(jobs).run();
        if jobs == "-j1" {
            run(jobs, Cancel);
            // The same target must recover, fetching the native output anew.
            run(jobs, Deliver);
            run(jobs, Drain);
        } else {
            run(jobs, Spare);
        }
    }
}

#[cargo_test]
fn terminal_link_waits_for_an_incoming_executable() {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    // Four library lookups fill the foreground batch. The executable is
    // the only background lookup. A private dependency keeps the link
    // from becoming runnable until the provider has staged that object.
    let mut manifest = String::from(
        "[package]\nname='app'\nversion='1.0.0'\nedition='2021'\n\
         [workspace.build-cache.package.gate]\nshare=false\n[dependencies]\n",
    );
    let mut project = project();
    for name in ["a", "b", "c", "d", "gate"] {
        manifest.push_str(&format!("{name}={{path='{name}'}}\n"));
        project = project
            .file(
                format!("{name}/Cargo.toml"),
                &cargo_test_support::basic_manifest(name, "1.0.0"),
            )
            .file(format!("{name}/src/lib.rs"), "pub fn value() -> i32 { 42 }");
    }
    let p = project
        .file("Cargo.toml", &manifest)
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", gate::value()); }"#,
        )
        .file(
            "gate/build.rs",
            r#"
            fn main() {
                let ready = std::env::var_os("STAGED").unwrap();
                println!("cargo:rerun-if-changed={}", std::path::Path::new(&ready).display());
                let start = std::time::Instant::now();
                while !std::path::Path::new(&ready).exists() {
                    assert!(start.elapsed().as_secs() < 10, "executable was never staged");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        "#,
        )
        .build();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let staged = temp.path().join("staged");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.allow_timeout_ms(5000);
    let command = || {
        let mut cmd = build(&p, &socket);
        cmd.arg("-j1")
            .arg("--config")
            .arg("profile.dev.incremental=false")
            .arg("--config")
            .arg("profile.dev.debug=0")
            .arg("--config")
            .arg("storage.build-cache-wait=10")
            .arg("--config")
            .arg("storage.request-timeout-ms=5000")
            .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "10000")
            .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
            .env(
                "CARGO_LOG",
                "cargo::compiler::job_queue::leases=trace,cargo::build_cache_report=debug",
            )
            .env("STAGED", &staged);
        cmd
    };
    fs::write(&staged, b"").unwrap();
    command().run();
    let hash = blake3::hash(&fs::read(p.bin("app")).unwrap());
    for attempt in 1..=3 {
        // Keep the gate script compiled. Removing its watched marker
        // reruns it without spending the transfer deadline linking it.
        p.cargo("clean -p app -p a -p b -p c -p d").run();
        fs::remove_file(&staged).unwrap();
        evict();

        let mut resume = Some(server.pause_object(hash, staged.clone()));
        let mut child = command()
            .build_command()
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = String::new();
        for line in BufReader::new(child.stderr.take().unwrap()).lines() {
            let line = line.unwrap();
            if line.contains("yielding to an active storage lookup")
                && line.contains("until=Some")
                && let Some(send) = resume.take()
            {
                let _ = send.send(());
            }
            log.push_str(&line);
            log.push('\n');
        }
        assert!(child.wait().unwrap().success(), "{log}");
        assert!(resume.is_none(), "{log}");
        assert!(!log.contains("--crate-name build_script_build "), "{log}");
        p.process(p.bin("app")).with_stdout_data("42\n").run();
        let release = log
            .lines()
            .find(|line| line.contains("finished yielding to a storage transfer"))
            .unwrap_or_else(|| panic!("missing transfer release: {log}"));
        // The host can deschedule the test after Cargo starts its clock.
        // A compiler fallback is legitimate only on confirmed expiry.
        if release.contains("expired=true") && attempt < 3 {
            continue;
        }
        assert!(release.contains("expired=false"), "{log}");
        assert!(!log.contains("--crate-name app "), "{log}");
        assert!(
            log.lines().any(|line| line.contains(r#""target":"app""#)
                && line.contains(r#""outcome":"installed""#)),
            "{log}"
        );
        break;
    }
}

#[cargo_test]
fn unavailable_conditional_writes_preserve_the_transport_retry_limit() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.fault(Fault::RejectIndexes);
    build(&app("producer"), &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage publication incomplete [..]")
        .run();
    assert_eq!(server.count("PutIf"), 3);
}

#[cargo_test]
fn standalone_flush_replays_without_loading_a_project() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let producer = app("producer");
    let server = Server::start(&socket, &repo);
    server.fault(Fault::RejectWrites);
    build(&producer, &socket).run();
    assert_eq!(server.count("PutIf"), 0);
    drop(server);
    let server = Server::start(&socket, &repo);
    let flush = || {
        let mut cmd = producer.cargo("clean gc -Zgc -Zshared-object-storage --storage-flush");
        cmd.masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
            .cwd(paths::root())
            .env("CARGO_STORAGE_ENDPOINT", &socket);
        cmd
    };
    flush()
        .arg("--offline")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage publication requires an enabled storage destination")
        .run();
    flush()
        .arg("--dry-run")
        .with_status(101)
        .with_stderr_contains("[ERROR] `--storage-flush` cannot be combined with `--dry-run`")
        .run();
    assert_eq!(server.count("GetCapabilities"), 0);
    flush().run();
    assert_eq!(server.count("PutIf"), 1);
    flush().run();
    assert_eq!(server.count("PutIf"), 1);
    evict();
    build(&app("fresh"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn requested_publication_reports_failure_and_replays_after_restart() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    server.fault(Fault::RejectWrites);
    let producer = app("producer");
    build(&producer, &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage publication incomplete [..]")
        .run();
    assert!(server.count("Put") > 0);
    assert_eq!(server.count("PutIf"), 0);
    drop(server);

    // A fresh command has no new results. Its explicit wait still
    // covers durable intents left by the previous invocation.
    let server = Server::start(&socket, &repo);
    build(&producer, &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    assert_eq!(server.count("PutIf"), 1);
    evict();
    let consumer = app("fresh");
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
}

#[cargo_test]
fn failed_transfers_fall_back_to_the_compiler() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    publish_cold(&server, &socket);
    // The cold lookup already established that the index was missing.
    assert_eq!(server.count("Get"), 1);
    assert_eq!(server.count("PutIf"), 1);
    for (name, fault) in [
        ("damaged", Fault::Corrupt),
        ("missing", Fault::Missing),
        ("malformed", Fault::Malformed),
        ("wrong-type", Fault::WrongType),
        ("oversized", Fault::Oversized),
        ("unavailable-service", Fault::Unavailable),
        ("late", Fault::Delay(Duration::from_secs(30))),
        ("incompatible", Fault::WrongService),
        ("legacy", Fault::NoCapabilities),
    ] {
        evict();
        server.fault(fault);
        let p = app(name);
        let start = Instant::now();
        build(&p, &socket)
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
            .run();
        assert!(start.elapsed() < Duration::from_secs(15));
        p.process(p.bin("app")).with_stdout_data("alpha\n").run();
        build(&p, &socket)
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
            .run();
    }
    drop(server);
    evict();
    build(&app("unavailable"), &socket)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&app("local"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn ambiguous_or_offline_endpoints_get_no_requests() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    build(&app("ambiguous"), &socket)
        .env("CARGO_STORAGE_DIR", paths::root().join("other"))
        .with_status(101)
        .with_stderr_contains("[ERROR] configure only one of storage.dir and storage.endpoint")
        .run();
    build(&app("offline"), &socket).arg("--offline").run();
    assert_eq!(server.count("GetCapabilities"), 0);
}

#[cargo_test]
fn user_can_allow_more_time_for_a_slow_service() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    build(&app("producer"), &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .run();
    evict();
    server.allow_timeout_ms(2000);
    server.fault(Fault::Delay(Duration::from_millis(350)));
    build(&app("consumer"), &socket)
        .arg("--config")
        .arg("storage.request-timeout-ms=2000")
        .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "5000")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn project_cannot_extend_storage_deadlines() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    let p = app("untrusted");
    for (key, maximum) in [("request-timeout-ms", 5000), ("prefetch-timeout-ms", 10000)] {
        p.change_file(".cargo/config.toml", &format!("[storage]\n{key} = 1000\n"));
        build(&p, &socket)
            .with_status(101)
            .with_stderr_contains(&format!(
                "[ERROR] storage.{key} must be configured by the user"
            ))
            .run();
        p.change_file(".cargo/config.toml", "");
        for bad in [0, maximum + 1] {
            build(&p, &socket)
                .arg("--config")
                .arg(format!("storage.{key}={bad}"))
                .with_status(101)
                .with_stderr_contains(&format!(
                    "[ERROR] storage.{key} must be between 1 and {maximum} milliseconds"
                ))
                .run();
        }
    }
    assert_eq!(server.count("GetCapabilities"), 0);
}

#[cargo_test]
fn provider_name_and_arguments_require_user_authority() {
    library();
    let p = app("untrusted");
    p.change_file(".cargo/config.toml", "[storage]\nprovider = 'local'\n");
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.provider must be configured by the user")
        .run();

    p.change_file(
        ".cargo/config.toml",
        r#"
        [alias]
        indirect = "redirect"
        redirect = ["build", "-Zbuild-cache", "--config", "destination.toml"]
    "#,
    );
    p.change_file("destination.toml", "[storage]\nprovider = 'local'\n");
    p.cargo("indirect")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] cannot select storage through `--config` in command alias `redirect`",
        )
        .run();

    // Cargo normally concatenates arrays found at different config levels.
    // A trusted executable must never receive a project-supplied argument.
    p.change_file(
        ".cargo/config.toml",
        "[storage.providers.local]\ncommand = ['--extra']\n",
    );
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_PROVIDER", "local")
        .arg("--config")
        .arg("storage.providers.local.endpoint='/tmp/unused'")
        .arg("--config")
        .arg("storage.providers.local.command=['/unused']")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage provider command must be configured by the user [..]",
        )
        .run();

    p.change_file(".cargo/config.toml", "");
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_PROVIDER", "local")
        .env("CARGO_STORAGE_ENDPOINT", "/tmp/unused")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.provider conflicts with [..]")
        .run();
}

#[cfg(target_os = "linux")]
mod startup {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::thread;

    // This test binary doubles as a standalone provider. There is no
    // executable to discover in PATH and no interpreter dependency.
    #[test]
    fn provider_process() {
        if !std::env::args().any(|arg| arg == "build_cache::ipc::startup::provider_process") {
            return;
        }
        let Some(socket) = std::env::var_os("CARGO_STORAGE_ENDPOINT") else {
            return;
        };
        let socket = Path::new(&socket);
        let runtime = socket.parent().unwrap();
        assert_eq!(std::env::current_dir().unwrap(), runtime);
        assert!(std::env::var_os("CARGO_MAKEFLAGS").is_none());
        assert!(std::env::var_os("CARGO_HOME").is_none());
        assert!(std::env::var_os("PRIVATE_INPUT").is_none());
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("starts")
            .unwrap()
            .write_all(b"+")
            .unwrap();
        if runtime.ends_with("slow") {
            thread::sleep(Duration::from_secs(30));
        }
        let server = Server::start(socket, &runtime.join("repository"));
        let start = Instant::now();
        while !runtime.join("stop").exists() && start.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(10));
        }
        drop(server);
        fs::write("stopped", "").unwrap();
    }

    fn configured(p: &Project, runtime: &Path) -> Execs {
        let endpoint = runtime.join("socket");
        let executable = std::env::current_exe().unwrap();
        let command = format!(
            "storage.providers.local.command=[{executable:?},'--exact','build_cache::ipc::startup::provider_process']"
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_STORAGE_PROVIDER", "local")
            .env("LIB_INPUT", "alpha")
            .env("PRIVATE_INPUT", "not inherited")
            .arg("--config")
            .arg(r#"profile.dev.trim-paths="all""#)
            .arg("--config")
            .arg(format!("storage.providers.local.endpoint={endpoint:?}"))
            .arg("--config")
            .arg(command);
        cmd
    }

    #[cargo_test]
    fn explicit_startup_and_reuse() {
        library();
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("private");
        let first = app("first");
        first.cargo("fetch").run();
        configured(&first, &runtime).arg("--offline").run();
        assert!(!runtime.exists());
        evict();
        configured(&app("seed"), &runtime).run();
        assert_eq!(fs::read(runtime.join("starts")).unwrap(), b"+");
        evict();
        let consumer = app("consumer");
        configured(&consumer, &runtime)
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
            .run();
        consumer
            .process(consumer.bin("app"))
            .with_stdout_data("alpha\n")
            .run();
        assert_eq!(fs::read(runtime.join("starts")).unwrap(), b"+");
        fs::write(runtime.join("stop"), "").unwrap();
        let start = Instant::now();
        while !runtime.join("stopped").exists() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cargo_test]
    fn unsafe_runtime_and_stale_endpoint_are_left_alone() {
        library();
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path();
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o755)).unwrap();
        configured(&app("unsafe"), runtime).run();
        assert!(!runtime.join("starts").exists());
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = runtime.join("socket");
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        configured(&app("stale"), runtime).run();
        assert!(socket.exists());
        assert!(!runtime.join("starts").exists());
    }

    #[cargo_test]
    fn slow_start_and_incompatible_service_leave_local_builds_usable() {
        library();
        let temp = tempfile::tempdir().unwrap();
        let slow = temp.path().join("slow");
        let start = Instant::now();
        configured(&app("slow"), &slow).run();
        assert!(start.elapsed() < Duration::from_secs(15));
        assert_eq!(fs::read(slow.join("starts")).unwrap(), b"+");
        assert!(!slow.join("socket").exists());

        let runtime = temp.path().join("other");
        let server = Server::start(&runtime.join("socket"), &temp.path().join("repo"));
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        server.fault(Fault::WrongService);
        configured(&app("other"), &runtime).run();
        assert!(server.count("GetCapabilities") > 0);
        assert_eq!(server.count("Put"), 0);
        assert!(!runtime.join("starts").exists());
    }
}

#[cargo_test]
fn prefetch_skips_other_environment_variants() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    for value in ["alpha", "beta", "gamma"] {
        build(&app(value), &socket).env("LIB_INPUT", value).run();
    }
    evict();
    let before = server.count("Get");
    let consumer = app("consumer");
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    // One index, one selected manifest and its two members.
    assert_eq!(server.count("Get") - before, 4);

    evict();
    let before = server.count("Get");
    let other = app("configured");
    build(&other, &socket)
        .env_remove("LIB_INPUT")
        .arg("--config")
        .arg("env.LIB_INPUT='beta'")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    other
        .process(other.bin("app"))
        .with_stdout_data("beta\n")
        .run();
    if !cfg!(windows) {
        assert_eq!(server.count("Get") - before, 4);
    }
}

#[cargo_test]
fn source_publication_verifies_existing_snapshots_and_repairs_eviction() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let p = app("producer");
    let fetch = || {
        let mut cmd = p.cargo("fetch -Zsource-cache --config storage.build-cache-wait=10");
        cmd.masquerade_as_nightly_cargo(&["source-cache"])
            .env("CARGO_STORAGE_ENDPOINT", &socket)
            .env("CARGO_LOG", "cargo::shared_storage=trace");
        cmd
    };
    fetch().run();
    let puts = server.count("Put");
    assert_eq!(server.count("PutIf"), 2);
    fetch()
        .with_stderr_contains("[..]verified published source snapshot[..]")
        .run();
    assert_eq!(server.count("Put"), puts);
    // Preserve the repository identity and the indexes while losing payloads.
    repo.join("object").rm_rf();
    fetch().run();
    assert!(server.count("Put") > puts);
    repo.join("index").rm_rf();
    fetch().run();
    assert!(server.count("PutIf") > 2);
}

#[cargo_test]
fn combined_wait_reports_source_failure_even_with_fresh_compiler_outputs() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let p = app("producer");
    build(&p, &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .run();
    server.fault(Fault::RejectWrites);
    p.cargo("build -v -Zbuild-cache -Zsource-cache --config storage.build-cache-wait=10")
        .masquerade_as_nightly_cargo(&["build-cache", "source-cache"])
        .env("CARGO_STORAGE_ENDPOINT", &socket)
        .env("LIB_INPUT", "alpha")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#)
        .with_status(101)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .with_stderr_contains("[ERROR] storage publication incomplete [..]")
        .run();
    let status = || {
        let mut cmd = p.cargo("clean gc -Zgc -Zshared-object-storage --storage-report");
        cmd.masquerade_as_nightly_cargo(&["gc", "shared-object-storage"]);
        cmd
    };
    status()
        .with_stdout_contains(r#"[..]"pending_uploads":2[..]"#)
        .run();
    drop(server);
    let server = Server::start(&socket, &repo);
    p.cargo("clean gc -Zgc -Zshared-object-storage --storage-flush")
        .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
        .env("CARGO_STORAGE_ENDPOINT", &socket)
        .run();
    assert_eq!(server.count("PutIf"), 2);
    status()
        .with_stdout_contains(r#"[..]"pending_uploads":0[..]"#)
        .run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn manifest_build(project: &Project, socket: &Path) -> Execs {
    let mut cmd = build(project, socket);
    cmd.arg("--config")
        .arg("profile.dev.incremental=false")
        .arg("--config")
        .arg("profile.dev.debug=0")
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .arg("--config")
        .arg("storage.request-timeout-ms=5000")
        .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "10000")
        .env("CARGO_LOG", "cargo::shared_storage::tier=trace")
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
    cmd
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn prefetch_manifest_paths_skip_only_the_other_binary() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.allow_timeout_ms(5000);
    let binary = |root: &str| {
        project()
            .at(root)
            .file(
                "Cargo.toml",
                "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
            )
            .file(
                "src/main.rs",
                r#"
                // Keep the location in dep-info but no literal source path in the binary.
                const LENGTH: usize = env!("CARGO_MANIFEST_PATH").len();
                fn main() {
                    let manifest = std::env::current_dir().unwrap().join("Cargo.toml");
                    assert_eq!(LENGTH, manifest.as_os_str().len());
                }
            "#,
            )
            .build()
    };
    let first = binary("first");
    let second = binary("second");
    let hash = |p: &Project| blake3::hash(&std::fs::read(p.bin("app")).unwrap());
    manifest_build(&first, &socket).run();
    let original = hash(&first);
    assert!(server.keys().contains(&format!("object/{original}")));
    evict();
    // Pre-release the response. The marker records a GET without delaying it.
    let staged = temp.path().join("first-get");
    server
        .pause_object(original, staged.clone())
        .send(())
        .unwrap();
    manifest_build(&second, &socket)
        .with_stderr_contains("[..]storage lookup missed[..]filtered=1[..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    assert!(!staged.exists());
    second.process(second.bin("app")).cwd(second.root()).run();
    let other = hash(&second);
    assert_ne!(original, other);
    assert!(server.keys().contains(&format!("object/{other}")));
    let keys = server.keys();
    let indexes = keys
        .iter()
        .filter(|k| k.starts_with("index/"))
        .collect::<Vec<_>>();
    assert_eq!(indexes.len(), 1);
    let index: serde_json::Value = serde_json::from_slice(&server.read(indexes[0])).unwrap();
    assert_eq!(index["candidates"].as_array().unwrap().len(), 2);

    first.cargo("clean").run();
    evict();
    let staged = temp.path().join("second-get");
    server.pause_object(other, staged.clone()).send(()).unwrap();
    manifest_build(&first, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    assert!(!staged.exists());
    assert_eq!(hash(&first), original);
    first.process(first.bin("app")).cwd(first.root()).run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[cargo_test]
fn prefetch_manifest_paths_preserve_script_override() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.allow_timeout_ms(5000);
    let p = project()
        .at("scripted")
        .file(
            "Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        )
        .file(
            "src/main.rs",
            r#"fn main(){println!("{}",env!("CARGO_MANIFEST_DIR"));}"#,
        )
        .file(
            "build.rs",
            r#"fn main(){println!("cargo:rustc-env=CARGO_MANIFEST_DIR=custom");}"#,
        )
        .build();
    manifest_build(&p, &socket).run();
    let hash = blake3::hash(&std::fs::read(p.bin("app")).unwrap());
    assert!(server.keys().contains(&format!("object/{hash}")));
    p.cargo("clean").run();
    evict();
    let staged = temp.path().join("override-get");
    server.pause_object(hash, staged.clone()).send(()).unwrap();
    manifest_build(&p, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    assert!(staged.exists());
    p.process(p.bin("app")).with_stdout_data("custom\n").run();
}
