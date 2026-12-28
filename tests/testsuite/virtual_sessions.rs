use super::virtual_paths::{library_workspace, supported, virtual_cargo};
use crate::prelude::*;
use cargo_test_support::project;

#[cargo_test]
fn private_session_evidence_survives_accounting_reset() {
    if !supported() {
        return;
    }
    let p = library_workspace();
    let trace = "cargo::context::virtual_paths::generation=trace,cargo::context::virtual_paths::library=trace";
    let script = r#"
            "$CARGO" check --workspace --lib --frozen -Zbuild-cache
            echo "pub const X:u16=9;" > "$ORIGIN/base/src/sub.rs"
            "$CARGO" check --workspace --lib --frozen -Zbuild-cache
        "#;
    let out = virtual_cargo(
        &p,
        "vfs --session --config virtual-paths.private-budget=8388608",
    )
    .env("CARGO_INCREMENTAL", "0")
    .env("CARGO_LOG", trace)
    .env("ORIGIN", p.root())
    .args(&["--", "sh", "-ec", script])
    .exec_with_output()
    .unwrap();
    let logs = String::from_utf8(out.stderr).unwrap();
    assert!(
        logs.matches("adopted private session evidence").count() >= 2,
        "{logs}"
    );
    assert!(logs.contains("reused private library inputs"), "{logs}");
    virtual_cargo(
        &p,
        "check --workspace --lib --frozen --config virtual-paths.private-budget=8388608",
    )
    .with_status(101)
    .with_stderr_contains("[..]mismatched types[..]")
    .run();
}

#[cargo_test]
fn live_session_refuses_stale_sibling_input_and_frozen_escape() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "app/Cargo.toml",
            "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n\
             [dependencies]\nsibling={path='../sibling'}",
        )
        .file("app/src/lib.rs", "pub fn f(){}")
        .file(
            "sibling/Cargo.toml",
            "[workspace]\n[package]\nname='sibling'\nversion='1.0.0'\nedition='2024'",
        )
        .file("sibling/src/lib.rs", "pub fn f(){}")
        .build();
    virtual_cargo(&p, "vfs --session")
        .cwd("app")
        .env("ORIGIN", p.root())
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
            echo 'pub fn changed(){}' > "$ORIGIN/sibling/src/lib.rs"
            "$CARGO" check
        "#,
        ])
        .with_status(101)
        .with_stderr_contains(
            "[..]external virtual input [..] changed, start a new virtual session[..]",
        )
        .run();
    virtual_cargo(&p, "vfs --session --config virtual-paths.snapshot=true")
        .cwd("app")
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"cd /cargo/dependencies/sibling && "$CARGO" check"#,
        ])
        .with_status(101)
        .with_stderr_contains("[..]would replace a frozen virtual session[..]")
        .run();
}

#[cargo_test]
fn changing_sysroot_in_an_editor_session_requires_restart() {
    if !supported() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let p = project()
        .file("src/lib.rs", "")
        .file(
            "rustc-script",
            "#!/bin/sh\nif test \"$1\" = --print=sysroot; then echo /; else exec rustc \"$@\"; fi\n",
        )
        .build();
    let fake = p.root().join("rustc-script");
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    virtual_cargo(&p, "vfs --session")
        .env("SELECTED", fake)
        .args(&["--", "sh", "-ec", r#"RUSTC="$SELECTED" "$CARGO" check"#])
        .with_status(101)
        .with_stderr_contains("[..]compiler sysroot changed[..]")
        .run();
}

#[cargo_test]
fn frozen_session_inherits_cli_options_and_physical_workspace_hash() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file(
            ".cargo/config.toml",
            "[build]\nbuild-dir='build/{workspace-path-hash}/out'",
        )
        .build();
    p.cargo("generate-lockfile").run();
    virtual_cargo(&p, "vfs --session --config virtual-paths.snapshot=true")
        .args(&["--", "sh", "-ec", r#""$CARGO" check --lib --frozen"#])
        .run();
    assert!(p.root().join("build").is_dir());
}

#[cargo_test]
fn editor_with_a_nested_file_mount_cannot_adopt_old_module_evidence() {
    if !supported() {
        return;
    }
    let p = library_workspace();
    p.change_file("replacement.rs", "pub const X:u16=2;");
    let script = r#"
        "$CARGO" check --workspace --lib --frozen
        exec "$BWRAP" --unshare-user --dev-bind / / --ro-bind /cargo/source/replacement.rs /cargo/source/base/src/sub.rs -- "$CARGO" check --workspace --lib --frozen
    "#;
    virtual_cargo(
        &p,
        "vfs --session --config virtual-paths.private-budget=8388608",
    )
    .env("BWRAP", option_env!("CFG_BWRAP").unwrap_or("bwrap"))
    .args(&["--", "sh", "-ec", script])
    .with_status(101)
    .with_stderr_contains("[..]mismatched types[..]")
    .run();
}

#[cargo_test]
fn editor_can_start_nested_commands_in_an_independent_workspace() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "app/Cargo.toml",
            "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'",
        )
        .file("app/src/lib.rs", "")
        .file(
            "other/Cargo.toml",
            "[workspace]\n[package]\nname='other'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "other/src/main.rs",
            r#"fn main(){println!("{}",env!("CARGO_MANIFEST_DIR"));}"#,
        )
        .file(
            "other/.cargo/config.toml",
            "[virtual-paths]\ncommands=['check']\n",
        )
        .build();
    virtual_cargo(&p, "vfs --session --config virtual-paths.snapshot=true")
        .cwd("app")
        .env("OTHER", p.root().join("other"))
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"cd "$OTHER"; "$CARGO" check; "$CARGO" run"#,
        ])
        .with_stdout_data("[ROOT]/foo/other\n")
        .run();
}

#[cargo_test]
fn live_sessions_refuse_added_external_roots_and_unmapped_absolute_dependencies() {
    if !supported() {
        return;
    }
    let p = project()
        .no_manifest()
        .file(
            "app/Cargo.toml",
            "[workspace]\n[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n",
        )
        .file("app/src/lib.rs", "")
        .file(
            "dep/Cargo.toml",
            "[workspace]\n[package]\nname='dep'\nversion='1.0.0'\nedition='2024'",
        )
        .file("dep/src/lib.rs", "")
        .build();
    virtual_cargo(&p, "vfs --session")
        .cwd("app")
        .env("DEP", p.root().join("dep"))
        .args(&[
            "--",
            "sh",
            "-ec",
            r#"
            printf "[dependencies]\ndep={path='%s'}\n" "$DEP" >>Cargo.toml
            "$CARGO" check
        "#,
        ])
        .with_status(101)
        .with_stderr_contains("[..]external dependencies changed, start a new virtual session[..]")
        .run();
    virtual_cargo(&p, "check --config virtual-paths.discover=false")
        .cwd("app")
        .with_status(101)
        .with_stderr_contains("[..]leaves the virtual sources[..]")
        .run();
    virtual_cargo(&p, "check").cwd("app").run();
}
