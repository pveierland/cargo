//! Local member reuse needs a separate opt-in on both commands.
#![cfg(target_os = "linux")]

use super::*;

fn members() -> Project {
    Package::new("base", "1.0.0")
        .file("src/lib.rs", "pub const N: usize = 1;")
        .publish();
    project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["leaf", "middle"]

                [package]
                name = "app"
                version = "1.0.0"
                edition = "2021"

                [dependencies]
                bridge = { package = "middle", path = "middle" }
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { let _: [(); 2] = [(); bridge::N]; }",
        )
        .file(
            "middle/Cargo.toml",
            r#"
                [package]
                name = "middle"
                version = "1.0.0"
                edition = "2021"

                [features]
                extra = ["data/extra"]

                [dependencies]
                data = { package = "leaf", path = "../leaf", features = ["enabled"] }
            "#,
        )
        .file("middle/src/lib.rs", "pub use data::N;")
        .file(
            "leaf/Cargo.toml",
            r#"
                [package]
                name = "leaf"
                version = "1.0.0"
                edition = "2021"

                [features]
                enabled = []
                extra = []

                [dependencies]
                base = "1"
            "#,
        )
        .file(
            "leaf/src/lib.rs",
            r#"mod value;
            #[cfg(feature = "enabled")]
            pub const N: usize = base::N + value::OFFSET;"#,
        )
        .file("leaf/src/value.rs", "pub const OFFSET: usize = 1;")
        .build()
}

fn trial(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(command);
    cmd.masquerade_as_nightly_cargo(&["check-reuse-build", "check-reuse-workspace"])
        .arg("-Zcheck-reuse-build")
        .arg("-Zcheck-reuse-workspace");
    cmd
}

fn build(p: &Project) -> BTreeMap<String, Value> {
    artifacts(&mut trial(p, "build --bin app"))
}

fn registry_only(p: &Project, built: &BTreeMap<String, Value>) {
    let selected = artifacts(&mut trial(p, "check --bin app"));
    assert_reused(&built["base"], &selected["base"]);
    for name in ["leaf", "middle", "app"] {
        checked(&selected[name], false);
    }
}

#[cargo_test]
fn renamed_chain_reuses_only_nonprimary_members() {
    let p = members();
    let built = build(&p);
    let first = artifacts(&mut trial(&p, "check --bin app"));
    for name in ["base", "leaf", "middle"] {
        assert_reused(&built[name], &first[name]);
    }
    checked(&first["app"], false);
    let repeat = artifacts(&mut trial(&p, "check --bin app"));
    checked(&repeat["app"], true);
    assert_eq!(repeat["app"]["filenames"], first["app"]["filenames"]);

    p.change_file("src/main.rs", "fn main() { assert_eq!(bridge::N, 2); }");
    let edited = artifacts(&mut trial(&p, "check --bin app"));
    assert_reused(&built["middle"], &edited["middle"]);
    checked(&edited["app"], false);

    let registry = artifacts(&mut reuse(&p, "check"));
    assert_reused(&built["base"], &registry["base"]);
    for name in ["leaf", "middle", "app"] {
        checked(&registry[name], false);
    }
}

#[cargo_test]
fn output_format_can_change_for_silent_members() {
    let p = members();
    trial(&p, "build --bin app --message-format=short").run();
    let selected = artifacts(&mut trial(&p, "check --bin app"));
    for name in ["leaf", "middle"] {
        assert_eq!(selected[name]["fresh"], true);
        assert_eq!(selected[name]["filenames"].as_array().unwrap().len(), 2);
    }
    checked(&selected["app"], false);
}

#[cargo_test]
fn member_reuse_requires_registry_opt_in() {
    members()
        .cargo("check -Zcheck-reuse-workspace")
        .masquerade_as_nightly_cargo(&["check-reuse-workspace"])
        .with_status(101)
        .with_stderr_contains("[ERROR] -Zcheck-reuse-workspace requires -Zcheck-reuse-build")
        .run();
}

#[cargo_test]
fn fresh_build_cannot_add_missing_member_proof() {
    let p = members();
    let built = artifacts(&mut reuse(&p, "build"));
    let fresh = build(&p);
    assert_eq!(fresh["leaf"]["fresh"], true);
    registry_only(&p, &built);
}

#[cargo_test]
fn backdated_member_edit_reaches_first_check() {
    let p = members();
    let value = p.root().join("leaf/src/value.rs");
    // An existing Check fingerprint could itself pass an mtime comparison.
    // Start both arms with only a Build, then break the downstream array type.
    for (target, mut check) in [
        ("control", ordinary(&p, "check")),
        ("guarded", trial(&p, "check --bin app")),
    ] {
        p.change_file("leaf/src/value.rs", "pub const OFFSET: usize = 1;");
        trial(&p, "build --bin app")
            .args(&["--target-dir", target])
            .run();
        let before = value.metadata().unwrap();
        p.change_file("leaf/src/value.rs", "pub const OFFSET: usize = 2;");
        fs::File::options()
            .write(true)
            .open(&value)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        let after = value.metadata().unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        check
            .args(&["--target-dir", target])
            .with_status(101)
            .with_stderr_contains("[CHECKING] leaf v1.0.0 [..]")
            .with_stderr_contains("error[E0308]: mismatched types")
            .run();
    }
}

#[cargo_test]
fn new_module_candidate_requires_check() {
    let p = members();
    build(&p);
    // No file in the original dep-info has changed.
    p.change_file("leaf/src/value/mod.rs", "");
    trial(&p, "check --bin app")
        .with_status(101)
        .with_stderr_contains("error[E0761]: file for module `value` found at both [..]")
        .run();
}

#[cargo_test]
fn missing_member_metadata_is_never_rebuilt() {
    let p = members();
    let built = build(&p);
    let metadata = metadata_path(&built["middle"]);
    fs::remove_file(metadata).unwrap();
    registry_only(&p, &built);
    assert!(!metadata.exists());

    // The next fallback has warm Check artifacts. Recheck the whole chain
    // when the source changes without restoring missing Build products.
    p.change_file("leaf/src/value.rs", "pub const OFFSET: usize = 2;");
    trial(&p, "check --bin app")
        .with_status(101)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
    assert!(!metadata.exists());
}

#[cargo_test]
fn member_env_read_is_rejected_before_dep_info_filtering() {
    let p = members();
    p.change_file(
        "leaf/src/value.rs",
        r#"pub const OFFSET: usize = env!("CARGO_PKG_NAME").len() - 3;"#,
    );
    let built = build(&p);
    registry_only(&p, &built);
}

#[cargo_test]
fn silent_unused_dependency_report_is_preserved() {
    let p = members();
    p.change_file("leaf/src/lib.rs", "pub const N: usize = 2;");
    let built = build(&p);
    let path = metadata_path(&built["leaf"])
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("fingerprint/output-lib-leaf");
    let report = fs::read(&path).unwrap();
    let message: Value = serde_json::from_slice(&report).unwrap();
    assert_eq!(message["unused_extern_names"], serde_json::json!(["base"]));
    let selected = artifacts(
        trial(&p, "check --bin app")
            .with_stderr_does_not_contain("[WARNING] [..]")
            .with_stdout_does_not_contain(r#"[..]"reason":"compiler-message"[..]"#),
    );
    assert_reused(&built["leaf"], &selected["leaf"]);
    assert_reused(&built["middle"], &selected["middle"]);
    assert_eq!(report, fs::read(path).unwrap());
}

#[cargo_test]
fn sibling_input_is_outside_the_package_snapshot() {
    let p = members();
    p.change_file("size.rs", "1");
    p.change_file(
        "leaf/src/value.rs",
        // Avoid rejection for an ambiguous '..' traversal. The proof
        // must reject a direct workspace-relative dependency itself.
        &format!(
            "pub const OFFSET: usize = include!({:?});",
            p.root().join("size.rs")
        ),
    );
    let built = build(&p);
    registry_only(&p, &built);
}

#[cargo_test]
fn untracked_file_requires_the_original_snapshot() {
    let p = members();
    p.change_file("leaf/README", "first");
    let built = build(&p);
    p.change_file("leaf/README", "second");
    let fresh = build(&p);
    assert_eq!(fresh["leaf"]["fresh"], true);
    registry_only(&p, &built);
    p.change_file("leaf/README", "first");
    let selected = artifacts(&mut trial(&p, "check --bin app"));
    assert_reused(&built["leaf"], &selected["leaf"]);
    assert_reused(&built["middle"], &selected["middle"]);
}

#[cargo_test]
fn member_warning_is_reported_by_check() {
    let p = members();
    p.change_file(
        "leaf/src/value.rs",
        "pub const OFFSET: usize = 1; fn unused() {}",
    );
    build(&p);
    trial(&p, "check --bin app")
        .with_stderr_contains("[CHECKING] leaf v1.0.0 [..]")
        .with_stderr_contains("[WARNING] function `unused` is never used")
        .run();
}

#[cargo_test]
fn binary_package_library_stays_in_check_mode() {
    let p = members();
    p.change_file("src/lib.rs", "pub use bridge::N;");
    p.change_file(
        "src/main.rs",
        "fn main() { assert_eq!(app::N, bridge::N); }",
    );
    let run = |verb| {
        collect_artifacts(
            &mut trial(&p, verb),
            |_| {},
            |message, name| {
                if message["target"]["kind"][0] == "bin" {
                    name.push_str("-bin");
                }
            },
        )
    };
    let built = run("build --bin app");
    let selected = run("check --bin app");
    assert_reused(&built["middle"], &selected["middle"]);
    checked(&selected["app"], false);
    checked(&selected["app-bin"], false);
}

#[cargo_test]
fn workspace_roots_are_not_producers_or_consumers_of_member_proof() {
    let p = members();
    let built = build(&p);
    let selected = artifacts(&mut trial(&p, "check --workspace"));
    assert_reused(&built["base"], &selected["base"]);
    for name in ["leaf", "middle", "app"] {
        checked(&selected[name], false);
    }

    let built = artifacts(&mut trial(&p, "build --workspace --target-dir primary"));
    let selected = artifacts(&mut trial(&p, "check --bin app --target-dir primary"));
    assert_reused(&built["base"], &selected["base"]);
    checked(&selected["leaf"], false);
    checked(&selected["middle"], false);
}

#[cargo_test]
fn member_macro_reachability_is_specific_to_the_built_features() {
    publish_mode_macro();
    let p = members();
    let manifest = p
        .read_file("leaf/Cargo.toml")
        .replace("extra = []", "extra = ['dep:mode']");
    p.change_file(
        "leaf/Cargo.toml",
        &format!("{manifest}\nmode = {{ version = '1', optional = true }}\n"),
    );
    p.change_file(
        "leaf/src/lib.rs",
        r#"#[cfg(feature = "extra")]
        pub const N: usize = base::N + mode::require_link!();
        #[cfg(not(feature = "extra"))]
        pub const N: usize = base::N + 1;"#,
    );
    trial(&p, "build --bin app --features bridge/extra").run();
    assert_no_evidence(&p, "target", "leaf", "lib-leaf");
    assert_no_evidence(&p, "target", "middle", "lib-middle");
    trial(&p, "check --bin app --features bridge/extra")
        .with_status(101)
        .with_stderr_contains("[ERROR] mode-dependent expansion")
        .run();

    let built = build(&p);
    let selected = artifacts(&mut trial(&p, "check --bin app"));
    for name in ["base", "leaf", "middle"] {
        assert_reused(&built[name], &selected[name]);
    }
}

#[cargo_test]
fn different_member_features_require_check() {
    let p = members();
    let built = build(&p);
    let selected = artifacts(&mut trial(&p, "check --bin app --features bridge/extra"));
    assert_eq!(
        selected["leaf"]["features"],
        serde_json::json!(["enabled", "extra"])
    );
    checked(&selected["leaf"], false);
    checked(&selected["middle"], false);
    assert_reused(&built["base"], &selected["base"]);
}

#[cargo_test]
fn test_harness_cannot_substitute_members() {
    let p = members();
    build(&p);
    let selected = artifacts(&mut trial(&p, "check --tests"));
    checked(&selected["leaf"], false);
    checked(&selected["middle"], false);
    assert_eq!(selected["app"]["profile"]["test"], true);
}

#[cargo_test]
fn identical_source_behind_a_link_requires_check() {
    let p = members();
    let built = build(&p);
    let value = p.root().join("leaf/src/value.rs");
    let moved = p.root().join("outside.rs");
    fs::rename(&value, &moved).unwrap();
    std::os::unix::fs::symlink(moved, value).unwrap();
    registry_only(&p, &built);
}

fn with_independent_members() -> Project {
    let p = members();
    let mut manifest = p.read_file("Cargo.toml").replace(
        r#"members = ["leaf", "middle"]"#,
        r#"members = ["leaf", "middle", "first", "second", "primer"]"#,
    );
    for name in ["first", "second"] {
        p.change_file(
            format!("{name}/Cargo.toml"),
            &format!("[package]\nname = '{name}'\nversion = '1.0.0'\nedition = '2021'\n"),
        );
        p.change_file(format!("{name}/src/lib.rs"), "pub const N: usize = 1;");
        manifest.push_str(&format!("\n{name} = {{ path = '{name}' }}\n"));
    }
    p.change_file("Cargo.toml", &manifest);
    p.change_file(
        "primer/Cargo.toml",
        "[package]\nname = 'primer'\nversion = '1.0.0'\nedition = '2021'\n[dependencies]\nbase = '1'\n",
    );
    p.change_file("primer/src/lib.rs", "pub use base::N;");
    p.change_file(
        "src/main.rs",
        "fn main() { let _: [(); 4] = [(); bridge::N + first::N + second::N]; }",
    );
    p
}

fn check_partial_members(p: &Project, built: &BTreeMap<String, Value>, keep_base: bool) {
    assert_eq!(built.len(), 6);
    let snapshot = || {
        built
            .iter()
            .filter(|(name, _)| name.as_str() != "app")
            .flat_map(|(_, artifact)| artifact["filenames"].as_array().unwrap())
            .map(|file| {
                let path = Path::new(file.as_str().unwrap());
                (
                    path.metadata().unwrap().modified().unwrap(),
                    fs::read(path).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = snapshot();
    for fresh in [false, true] {
        let mut cmd = trial(p, "check --bin app -v");
        cmd.with_stderr_does_not_contain("[COMPILING] [..]")
            .with_stderr_does_not_contain("[WARNING] [..]")
            .with_stdout_does_not_contain(r#"[..]"reason":"compiler-message"[..]"#);
        if fresh {
            cmd.with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]");
        } else {
            cmd.with_stderr_contains("[CHECKING] leaf v1.0.0 [..]")
                .with_stderr_contains("[CHECKING] middle v1.0.0 [..]");
        }
        let selected = artifacts(&mut cmd);
        assert_eq!(selected.len(), built.len());
        for name in ["first", "second"] {
            assert_reused(&built[name], &selected[name]);
        }
        for name in ["leaf", "middle", "app"] {
            checked(&selected[name], fresh);
        }
        if keep_base {
            assert_reused(&built["base"], &selected["base"]);
        } else {
            checked(&selected["base"], fresh);
        }
        assert!(
            snapshot() == before,
            "Check changed a Build dependency product"
        );
    }
}

#[cargo_test]
fn missing_member_evidence_keeps_independent_members() {
    let p = with_independent_members();
    p.change_file(
        "leaf/src/value.rs",
        r#"pub const OFFSET: usize = env!("CARGO_PKG_NAME").len() - 3;"#,
    );
    let built = build(&p);
    assert_no_evidence(&p, "target", "leaf", "lib-leaf");
    check_partial_members(&p, &built, true);
}

#[cargo_test]
fn missing_registry_evidence_keeps_independent_members() {
    let p = with_independent_members();
    let primed = artifacts(
        p.cargo("build -p primer")
            .masquerade_as_nightly_cargo(&["check-reuse-build", "check-reuse-workspace"]),
    );
    let built = build(&p);
    assert_reused(&primed["base"], &built["base"]);
    assert_no_evidence(&p, "target", "base", "lib-base");
    check_partial_members(&p, &built, false);
}

#[cargo_test]
fn missing_member_then_damaged_sibling_keeps_registry_only() {
    let p = with_independent_members();
    p.change_file(
        "leaf/src/value.rs",
        r#"pub const OFFSET: usize = env!("CARGO_PKG_NAME").len() - 3;"#,
    );
    let built = build(&p);
    assert_no_evidence(&p, "target", "leaf", "lib-leaf");
    // First exclude leaf and middle. The smaller graph must still
    // verify first before giving the registry-only graph a chance.
    let path = metadata_path(&built["first"])
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("fingerprint/lib-first.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(record["check_reuse_build_v1"].is_string());
    record["check_reuse_build_v1"] = Value::String("00".repeat(32));
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let selected = artifacts(
        trial(&p, "check --bin app")
            .env("CARGO_LOG", "cargo::check_reuse=debug")
            .with_stderr_contains("[..]inputs without local evidence[..]")
            .with_stderr_contains("[..]build output digest changed[..]")
            .with_stderr_does_not_contain("[COMPILING] [..]"),
    );
    assert_reused(&built["base"], &selected["base"]);
    for name in ["first", "second", "leaf", "middle", "app"] {
        checked(&selected[name], false);
    }
}

#[cargo_test]
fn unavailable_member_then_missing_registry_evidence_keeps_verified_library() {
    Package::new("sibling", "1.0.0").publish();
    let p = with_independent_members();
    p.change_file(
        "Cargo.toml",
        &format!("{}\nsibling = '1'\n", p.read_file("Cargo.toml")),
    );
    let primed = artifacts(
        p.cargo("build -p primer")
            .masquerade_as_nightly_cargo(&["check-reuse-build", "check-reuse-workspace"]),
    );
    let built = build(&p);
    assert_reused(&primed["base"], &built["base"]);
    assert_no_evidence(&p, "target", "base", "lib-base");
    // This time the ordinary freshness probe fails before any receipt
    // checks, so the registry-only retry must still handle a missing proof.
    let metadata = metadata_path(&built["first"]);
    fs::remove_file(metadata).unwrap();
    let selected = artifacts(
        trial(&p, "check --bin app")
            .env("CARGO_LOG", "cargo::check_reuse=debug")
            .with_stderr_contains("[..]stale first v1.0.0 [..]")
            .with_stderr_contains("[..]inputs without local evidence[..]")
            .with_stderr_does_not_contain("[COMPILING] [..]"),
    );
    assert_reused(&built["sibling"], &selected["sibling"]);
    for name in ["base", "first", "second", "leaf", "middle", "app"] {
        checked(&selected[name], false);
    }
    assert!(!metadata.exists());
}
