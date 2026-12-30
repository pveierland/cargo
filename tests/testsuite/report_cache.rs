//! Historical cache reports across builds sharing one Cargo home.

use std::fs;

use cargo_test_support::registry::Package;
use cargo_test_support::{Project, paths, project};
use serde_json::Value;

use crate::prelude::*;
use crate::utils::cargo_process;

fn report(p: &Project, args: &[&str]) -> Value {
    let output = p
        .cargo("report cache -Zbuild-analysis --format json")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(args)
        .run();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[cargo_test]
fn requires_build_analysis() {
    cargo_process("report cache")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_status(101)
        .with_stderr_contains("[ERROR] [..]unstable[..]build-analysis[..]")
        .run();
}

#[cargo_test]
fn macro_inputs_require_unredacted_json() {
    for flags in [
        "",
        "--misses",
        "--format text",
        "--format html",
        "--format json --redact",
    ] {
        cargo_process(&format!(
            "report cache -Zbuild-analysis --macro-inputs {flags}"
        ))
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_status(101)
        .with_stderr_contains("[ERROR] --macro-inputs requires --format json without --redact")
        .run();
    }
}

#[cargo_test]
fn reuse_across_worktrees() {
    Package::new("private_dep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let app = |dir: &str| {
        project()
            .at(dir)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "private_app"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                private_dep = "0.1.0"
                "#,
            )
            .file(
                "src/main.rs",
                "fn main() { assert_eq!(private_dep::value(), 42); }",
            )
            .build()
    };
    let producer = app("private-producer");
    let consumer = app("private-consumer");
    for p in [&producer, &consumer, &consumer] {
        p.cargo("build -Zbuild-analysis -Zbuild-cache")
            .masquerade_as_nightly_cargo(&["build-analysis", "build-cache"])
            .args(&["--config", "storage.history=true"])
            .args(&["--config", "storage.history-project='team'"])
            .run();
    }

    // Without a configured project, identical manifests still have distinct histories.
    let local = report(&consumer, &["--group-by", "command"]);
    assert_eq!(local["totals"]["runs"], 2);
    assert_eq!(local["totals"]["installed"], 1);
    assert_eq!(local["totals"]["misses"], 0);
    assert_eq!(local["groups"][0]["name"], "build");

    let team = report(
        &producer,
        &[
            "--config",
            "storage.history-project='team'",
            "--since",
            "7d",
            "--group-by",
            "package",
            "--misses",
        ],
    );
    assert_eq!(team["schema"], 1);
    assert_eq!(team["days"], 7);
    assert_eq!(team["group_by"], "package");
    assert_eq!(team["skipped"], 0);
    let totals = &team["totals"];
    assert_eq!(totals["runs"], 3);
    assert_eq!(totals["failed_runs"], 0);
    assert_eq!(totals["dropped"], 0);
    assert_eq!(totals["fresh"], 2);
    assert_eq!(totals["bypassed"], 2);
    assert_eq!(totals["misses"], 1);
    assert_eq!(totals["installed"], 1);
    assert_eq!(totals["other_worktree"], 1);
    assert!(totals["restored_bytes"].as_u64().unwrap() > 0);
    assert!(totals["command_us"].as_u64().unwrap() > 0);
    #[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
    assert_eq!(totals["cpu_samples"], 3);
    let dependency = team["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["name"] == "private_dep@0.1.0")
        .unwrap();
    assert_eq!(dependency["totals"]["installed"], 1);
    assert_eq!(dependency["totals"]["misses"], 1);
    assert_eq!(dependency["totals"]["fresh"], 1);
    assert!(!team["misses"].as_array().unwrap().is_empty());
    // Builds can straddle midnight.
    let runs: u64 = team["daily"]
        .as_array()
        .unwrap()
        .iter()
        .map(|day| day["totals"]["runs"].as_u64().unwrap())
        .sum();
    assert_eq!(runs, 3);

    assert!(team.get("storage").is_none());
    assert!(team.get("health").is_none());
    let detail = report(&producer, &["--all-projects", "--storage", "--health"]);
    assert_eq!(detail["health_runs"], 3);
    assert_eq!(detail["health"]["object_corruptions"], 0);
    assert_eq!(detail["storage"]["missing_records"], 0);
    assert!(
        detail["storage"]["storage"]["content_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(team.get("estimates").is_none());
    let modeled = report(&producer, &["--project", "team", "--estimates"]);
    assert_eq!(modeled["estimates"]["restored"], 1);
    assert_eq!(modeled["estimates"]["wall_matches"], 1);
    assert_eq!(modeled["estimates"]["single_wall_matches"], 1);
    assert!(modeled["estimates"]["elapsed_us"]["median"].is_i64());
    #[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
    {
        assert_eq!(modeled["estimates"]["cpu_matches"], 1);
        assert_eq!(
            modeled["totals"]["estimated_gross_cpu_us"],
            modeled["estimates"]["cpu_us"]["median"]
        );
    }
    let isolated = report(&consumer, &["--estimates"]);
    assert_eq!(isolated["estimates"]["restored"], 1);
    assert_eq!(isolated["estimates"]["wall_matches"], 0);
    assert!(isolated["estimates"]["cpu_us"].is_null());
    assert!(isolated["estimates"]["elapsed_us"].is_null());
    let worktrees = report(&producer, &["--project", "team", "--group-by", "worktree"]);
    assert_eq!(worktrees["groups"].as_array().unwrap().len(), 2);
    assert_eq!(worktrees["totals"], *totals);
    let redacted = report(
        &producer,
        &[
            "--all-projects",
            "--group-by",
            "package",
            "--misses",
            "--redact",
        ],
    );
    assert_eq!(redacted["totals"], *totals);
    assert!(!redacted.to_string().contains("private"));
}

#[cargo_test]
fn project_selection_without_build_cache() {
    let p = project().file("src/lib.rs", "").build();
    for name in ["team", "unrelated"] {
        p.cargo("check -Zbuild-analysis")
            .masquerade_as_nightly_cargo(&["build-analysis"])
            .args(&["--config", "storage.history=true"])
            .arg("--config")
            .arg(format!("storage.history-project='{name}'"))
            .run();
    }
    let team = report(&p, &["--project", "team", "--group-by", "mode"]);
    assert!(team.get("virtual_paths").is_none());
    assert_eq!(team["totals"]["runs"], 1);
    assert_eq!(team["misses"][0]["name"], "bypass/cache-disabled");
    assert!(team["totals"]["command_us"].as_u64().unwrap() > 0);
    let args = ["--all-projects", "--group-by", "project"];
    let all = report(&p, &args);
    assert_eq!(all["totals"]["runs"], 2);
    assert_eq!(all["groups"].as_array().unwrap().len(), 2);
    assert!(all.to_string().contains("unrelated"));
    let output = p
        .cargo("report cache -Zbuild-analysis --format text --redact")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&args)
        .run();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.is_empty());
    assert!(!text.contains("unrelated"));
    assert!(!text.contains("team"));
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn virtual_paths_count_only_the_selected_layouts() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let p = project().at("private-tree").file("src/lib.rs", "").build();
    let check = || {
        let mut cmd = p.cargo("check -Zbuild-analysis --config storage.history=true");
        cmd.masquerade_as_nightly_cargo(&["build-analysis", "virtual-paths"]);
        cmd
    };
    check().run();
    check().arg("-Zvirtual-paths").run();
    check()
        .args(&["-Zvirtual-paths", "--config", "virtual-paths.snapshot=true"])
        .run();

    let summary = report(&p, &["--redact"]);
    assert_eq!(summary["totals"]["runs"], 3);
    let layouts = &summary["virtual_paths"];
    assert_eq!(layouts["runs"], 2);
    assert_eq!(layouts["session_runs"], 0);
    assert_eq!(layouts["snapshots"], 1);
    assert_eq!(layouts["modes"]["live"], 1);
    assert_eq!(layouts["modes"]["snapshot"], 1);
    assert_eq!(layouts["work"]["provider_requests"], 0);
    assert_eq!(layouts["work"]["streamed_files"], layouts["files"]);
    assert_eq!(layouts["work"]["streamed_bytes"], layouts["bytes"]);
    assert_eq!(layouts["reused"], 0);
    assert!(layouts["files"].as_u64().unwrap() >= 2);
    assert!(layouts["bytes"].as_u64().unwrap() > 0);
    assert!(layouts["capture_us"].as_u64().unwrap() > 0);
    assert!(layouts["projection_us"].as_u64().unwrap() > 0);
    assert!(layouts["setup_us"].as_u64().unwrap() > 0);
    assert!(layouts["entry_us"].as_u64().unwrap() > 0);
    assert_eq!(layouts["cleanup_runs"], 2);
    assert!(layouts["cleanup_us"].as_u64().unwrap() > 0);
    assert!(
        layouts["affected"]["bypass/cache-disabled"]
            .as_object()
            .unwrap()
            .keys()
            .all(|label| label.starts_with("package-"))
    );
    assert!(!layouts.to_string().contains(".vfs"));
    assert!(!summary.to_string().contains("private-tree"));
    p.cargo("report cache -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_stdout_contains("Virtual paths · runs 2, host setup [..]s, input snapshots 1, [..]")
        .with_stdout_contains(
            "Namespace entry and Cargo startup [..]s, cleanup [..]s across 2 completed launches",
        )
        .run();
    let history = paths::log_dir().join("cache");
    let timings = fs::read_dir(&history)
        .unwrap()
        .map(|f| f.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "vfs"))
        .collect::<Vec<_>>();
    assert_eq!(timings.len(), 2);
    fs::remove_file(&timings[0]).unwrap();
    fs::write(&timings[1], [0]).unwrap();
    let damaged = report(&p, &["--redact"]);
    assert_eq!(damaged["totals"]["runs"], 3);
    assert_eq!(damaged["virtual_paths"]["cleanup_runs"], 0);
}

#[cargo_test]
fn date_window_and_incomplete_history() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&["--config", "storage.history=true"])
        .run();

    let dir = paths::log_dir().join("cache");
    let path = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let log = fs::read_to_string(path).unwrap();
    let (header, events) = log.split_once('\n').unwrap();
    let mut start: Value = serde_json::from_str(header).unwrap();
    let timestamp = start["timestamp_ms"].as_i64().unwrap();
    // A valid start without the rest of the run must not affect totals.
    fs::write(dir.join(format!("{timestamp}-broken.jsonl")), header).unwrap();
    let earlier = timestamp - 10 * 86_400_000;
    start["timestamp_ms"] = earlier.into();
    fs::write(
        dir.join(format!("{earlier}-oldlog.jsonl")),
        format!("{start}\n{events}"),
    )
    .unwrap();

    let recent = report(&p, &["--since", "7d", "--group-by", "day"]);
    assert_eq!(recent["skipped"], 1);
    assert_eq!(recent["totals"]["runs"], 1);
    let month = report(&p, &["--since", "30d", "--group-by", "day"]);
    assert_eq!(month["skipped"], 1);
    assert_eq!(month["totals"]["runs"], 2);
    assert_eq!(month["groups"].as_array().unwrap().len(), 2);
    assert_eq!(month["daily"].as_array().unwrap().len(), 2);
}

#[cargo_test]
fn offline_report_embeds_only_the_selected_redacted_summary() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&[
            "--config",
            "storage.history=true",
            "--config",
            "storage.history-project='private-group'",
        ])
        .run();
    let args = [
        "--format",
        "html",
        "--group-by",
        "project",
        "--all-projects",
        "--health",
        "--estimates",
        "--redact",
    ];
    let output = p
        .cargo("report cache -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&args)
        .run();
    let page = String::from_utf8(output.stdout).unwrap();
    assert!(page.starts_with("<!doctype html>"));
    assert!(!page.contains("private-group"));
    assert!(!page.contains(&p.root().display().to_string()));
    let (_, data) = page
        .split_once(r#"<script type="application/json" id="report">"#)
        .unwrap();
    let (data, _) = data.split_once("</script>").unwrap();
    let embedded: Value = serde_json::from_str(data).unwrap();
    assert_eq!(embedded, report(&p, &args[2..]));
}

#[cfg(target_os = "linux")]
#[cargo_test]
fn virtual_paths_report_only_proven_local_source_differences() {
    if !crate::virtual_paths::supported() {
        return;
    }
    let p = project()
        .at("private-checkout")
        .file("src/lib.rs", "pub mod private_module;")
        .file("src/private_module.rs", "pub const N:u32=1;")
        .build();
    let check = |target: &str| {
        p.cargo("check --lib -Zvirtual-paths -Zbuild-cache -Zbuild-analysis --config storage.history=true")
            .masquerade_as_nightly_cargo(&["build-analysis", "build-cache", "virtual-paths"])
            .env("CARGO_INCREMENTAL", "0")
            .arg("--target-dir")
            .arg(paths::root().join(target))
            .run();
    };
    check("one");
    p.change_file("src/private_module.rs", "pub const N:u32=2;");
    check("two");
    let summary = report(&p, &[]);
    let layout = &summary["virtual_paths"];
    assert_eq!(
        layout["changed_sources"]["foo@0.0.1"]["src/private_module.rs"], 1,
        "{layout}"
    );
    assert!(!layout.to_string().contains("private-checkout"));
    let redacted = report(&p, &["--redact"]);
    assert!(!redacted.to_string().contains("private_module"));
    assert!(
        redacted["virtual_paths"]["changed_sources"]
            .to_string()
            .contains("input-")
    );
    p.cargo("report cache -Zbuild-analysis --misses")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_stdout_contains("[..]foo@0.0.1  src/private_module.rs")
        .run();
}
