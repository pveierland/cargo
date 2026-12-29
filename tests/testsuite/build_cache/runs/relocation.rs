//! Input identity across build, package and workspace locations.

use super::*;

#[cargo_test]
fn observed_build_root_overlaps_a_package_path() {
    use std::os::unix::fs::PermissionsExt;

    let script = r#"
        use std::os::unix::fs::MetadataExt;
        let build = out.ancestors().find(|p| p.ends_with("debug")).unwrap().parent().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().mode() & 0o777;
        let value = (mode(Path::new("target")) << 12) | mode(build);
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    // Both inspections name the same directory in the producer. Changing
    // either one independently must invalidate the result in another layout.
    for (name, build, literal_mode, build_mode, hit) in [
        ("first", "target", 0o750, 0o750, false),
        ("same", "target", 0o750, 0o750, true),
        ("relocated", "other", 0o750, 0o700, false),
        ("literal", "other", 0o700, 0o750, false),
        ("repeat", "other", 0o750, 0o700, true),
    ] {
        let p = worktree(name, script, INCLUDE);
        for (dir, mode) in [("target", literal_mode), (build, build_mode)] {
            let path = p.root().join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let mut cmd = cargo(&p, "check");
        cmd.args(&["--target-dir", build]);
        if hit {
            cmd.with_stderr_does_not_contain(RUN);
        } else {
            cmd.with_stderr_contains(RUN);
        }
        cmd.run();
    }
}

#[cargo_test]
fn observed_build_parent_and_child_follow_a_target_switch() {
    use std::os::unix::fs::PermissionsExt;

    let script = r#"
        use std::os::unix::fs::MetadataExt;
        let debug = out.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let mode = std::fs::metadata(debug.join("..")).unwrap().mode() & 0o777;
        let marker = std::fs::read(debug.parent().unwrap().join("marker")).unwrap();
        let value = (mode << 8) | u32::from(marker[0]);
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    // Keep all previous targets intact. Checking only their package-relative
    // names would find the old directory mode and marker on every lookup.
    let p = worktree("same-worktree", script, INCLUDE);
    for (target, mode, marker, hit) in [
        ("target", 0o750, "a", false),
        ("other", 0o700, "a", false),
        ("third", 0o750, "b", false),
        ("repeat", 0o750, "a", true),
    ] {
        let dir = p.root().join(target);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::write(dir.join("marker"), marker).unwrap();
        let mut cmd = cargo(&p, "check");
        cmd.args(&["--target-dir", target]);
        if hit {
            cmd.with_stderr_does_not_contain(RUN);
        } else {
            cmd.with_stderr_contains(RUN);
        }
        cmd.run();
    }
}

fn assert_script_output(cmd: &mut Execs, expected: &str, hit: bool) {
    cmd.with_stdout_data(expected.to_owned());
    if hit {
        cmd.with_stderr_does_not_contain(RUN);
    } else {
        cmd.with_stderr_contains(RUN);
    }
    cmd.run();
}

#[cargo_test]
fn observed_read_of_the_launcher_after_exec() {
    let script = r#"
        let exe = std::env::current_exe().unwrap();
        let debug = exe.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let relative = exe.strip_prefix(debug.parent().unwrap()).unwrap();
        // This read names the launcher in the first worktree only.
        let found = std::fs::read(Path::new("target").join(relative)).is_ok();
        std::fs::create_dir(out.join("dir")).unwrap();
        let source = format!("pub const VALUE: bool = {found};");
        std::fs::write(out.join("dir/value.rs"), source).unwrap();
    "#;
    for (name, target, expected, hit) in [
        ("first", "target", "true", false),
        ("relocated", "other", "false", false),
        ("repeat", "other", "false", true),
    ] {
        let p = worktree(name, script, INCLUDE);
        p.change_file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        );
        assert_script_output(
            cargo(&p, "run").args(&["--target-dir", target]),
            expected,
            hit,
        );
    }
}

#[cargo_test]
fn observed_inputs_outside_separate_build_parents() {
    for (name, hit) in [("first", false), ("second", true)] {
        let p = worktree(name, GENERATE, INCLUDE);
        p.change_file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        );
        let target = paths::root().join("scratch").join(name).join("target");
        assert_script_output(cargo(&p, "run").arg("--target-dir").arg(target), "42", hit);
    }
}

#[cargo_test]
fn observed_sibling_of_the_workspace() {
    let script = r#"
        let debug = out.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let workspace = debug.parent().unwrap().parent().unwrap();
        let value = std::fs::read_to_string(workspace.parent().unwrap().join("config")).unwrap();
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    // The original absolute name remains present and unchanged.
    for (name, value, hit) in [
        ("a/ws", "42", false),
        ("b/ws", "43", false),
        ("b/other", "43", true),
    ] {
        let p = worktree(name, script, INCLUDE);
        p.change_file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        );
        if !hit {
            p.change_file("../config", value);
        }
        assert_script_output(&mut cargo(&p, "run"), value, hit);
    }
}

#[cargo_test]
fn observed_config_above_a_nested_workspace() {
    let script = r#"
        let root = std::env::current_dir().unwrap();
        let config = root.ancestors().nth(2).unwrap().join("proto/value");
        let value = std::fs::read_to_string(config).unwrap();
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    for (name, value, hit) in [
        ("first/backend/rust", "42", false),
        ("second/backend/rust", "43", false),
        ("second/other/rust", "43", true),
    ] {
        let p = worktree(name, script, INCLUDE);
        p.change_file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        );
        if !hit {
            p.change_file("../../proto/value", value);
        }
        assert_script_output(&mut cargo(&p, "run"), value, hit);
    }
}

#[cargo_test]
fn observed_marker_in_the_output_profile() {
    let script = r#"
        let profile = out.ancestors().find(|p| p.ends_with("build")).unwrap().parent().unwrap();
        let value = std::fs::read_to_string(profile.join("marker")).unwrap();
        std::fs::write(out.join("value"), value).unwrap();
    "#;
    let p = worktree("app", script, "");
    p.change_file(
        "Cargo.toml",
        &format!("{MANIFEST}\n[profile.ci]\ninherits = 'dev'\n"),
    );
    p.change_file(
        "src/main.rs",
        r#"fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/value"))); }"#,
    );
    // Both profiles have the same settings and PROFILE=debug. Leave the
    // original launcher and marker intact when switching to ci.
    p.change_file("target/debug/marker", "first");
    p.change_file("target/ci/marker", "second");
    assert_script_output(&mut cargo(&p, "run"), "first", false);
    assert_script_output(&mut cargo(&p, "run --profile ci"), "second", false);

    // The same layout under another build root can still reuse the run.
    p.change_file("other/ci/marker", "second");
    assert_script_output(
        &mut cargo(&p, "run --profile ci --target-dir other"),
        "second",
        true,
    );
}

#[cargo_test]
fn observed_sibling_of_the_build_directory() {
    let script = r#"
        let debug = out.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let parent = debug.parent().unwrap().parent().unwrap();
        let value = std::fs::read_to_string(parent.join("config")).unwrap();
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    let p = worktree("app", script, INCLUDE);
    p.change_file(
        "src/main.rs",
        r#"fn main() { print!("{}", member::VALUE); }"#,
    );
    p.change_file("config", "42");
    std::fs::create_dir(p.root().join("elsewhere")).unwrap();
    p.change_file("elsewhere/config", "43");
    // Leave the original config and targets intact throughout.
    for (target, value, hit) in [
        ("target", "42", false),
        ("elsewhere/target", "43", false),
        ("elsewhere/other", "43", true),
    ] {
        assert_script_output(cargo(&p, "run").args(&["--target-dir", target]), value, hit);
    }
}

#[cargo_test]
fn observed_input_under_a_build_directory_reached_from_its_parent() {
    read_from_build_parent("a/target", "b/other", "b/again", "target");
}

#[cargo_test]
fn observed_input_under_an_external_build_directory_reached_from_its_parent() {
    read_from_build_parent("../a/target", "../b/other", "../b/again", "target");
}

#[cargo_test]
fn observed_input_when_the_workspace_is_the_build_directory() {
    read_from_build_parent(".", "b/other", "b/again", "app");
}

fn build_parent_reader(name: &str) -> Project {
    let script = r#"
        let debug = out.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let parent = debug.parent().unwrap().parent().unwrap();
        let value = std::fs::read_to_string(parent.join("NAME/marker")).unwrap();
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    let p = worktree("app", &script.replace("NAME", name), INCLUDE);
    p.change_file(
        "src/main.rs",
        r#"fn main() { print!("{}", member::VALUE); }"#,
    );
    p
}

fn read_from_build_parent(first: &str, second: &str, third: &str, name: &str) {
    let p = build_parent_reader(name);
    // The original workspace name and the new build-relative name both
    // still contain 42. Only the parent-relative lookup can see the edit.
    for target in [first, second, third] {
        let path = p.root().join(target);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("marker"), "42").unwrap();
    }
    let sibling = p.root().join(second).parent().unwrap().join(name);
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("marker"), "43").unwrap();
    for (target, value, hit) in [
        (first, "42", false),
        (second, "43", false),
        (third, "43", true),
    ] {
        // Pass external targets as absolute names, without a workspace
        // prefix followed by a parent traversal.
        let target = p.root().join(target).canonicalize().unwrap();
        assert_script_output(cargo(&p, "run").arg("--target-dir").arg(target), value, hit);
    }
}

#[cargo_test]
fn observed_build_parent_differs_from_the_resolved_parent() {
    use std::os::unix::fs::symlink;

    let p = build_parent_reader("target");
    for (dir, value) in [("a/target", "42"), ("a/other", "42"), ("b/target", "43")] {
        let path = p.root().join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("marker"), value).unwrap();
    }
    // The old read is below the resolved target. Its logical parent
    // moves independently of both the old and new resolved targets.
    symlink("target", p.root().join("a/link")).unwrap();
    symlink("../a/other", p.root().join("b/link")).unwrap();
    for (target, value) in [("a/link", "42"), ("b/link", "43")] {
        assert_script_output(
            cargo(&p, "run").args(&["--target-dir", target]),
            value,
            false,
        );
    }
}

#[cargo_test]
fn observed_build_parent_link_to_workspace() {
    let script = format!(
        r#"
        let debug = out.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let parent = debug.parent().unwrap().parent().unwrap();
        assert!(std::fs::metadata(parent).unwrap().is_dir());
        {GENERATE}
        "#
    );
    for (name, hit) in [("first", false), ("second", true)] {
        let p = worktree(name, &script, INCLUDE);
        p.change_file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        );
        std::os::unix::fs::symlink(".", p.root().join("current")).unwrap();
        assert_script_output(
            cargo(&p, "run").args(&["--target-dir", "current/target"]),
            "42",
            hit,
        );
    }
}

#[cargo_test]
fn workspace_member_reads_literal_target_after_relocation() {
    let run = |name: &str, target: &str, literal: &str, hit| {
        let p = project()
            .at(name)
            .file(
                "Cargo.toml",
                "[workspace]\nmembers=['member']\nresolver='2'\n[profile.dev]\ntrim-paths='all'",
            )
            .file(
                "member/Cargo.toml",
                "[package]\nname='member'\nversion='0.1.0'\nedition='2021'",
            )
            .file(
                "member/build.rs",
                r#"fn main() {
                    use std::{env, fs, path::PathBuf};
                    let member = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
                    let path = member.parent().unwrap().join("target/marker");
                    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
                    fs::write(out.join("value"), fs::read(path).unwrap()).unwrap();
                }"#,
            )
            .file(
                "member/src/main.rs",
                r#"fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/value"))); }"#,
            )
            .file("target/marker", literal)
            .file("other/marker", "first")
            .build();
        assert_script_output(
            cargo(&p, "run").args(&["--target-dir", target]),
            literal,
            hit,
        );
    };
    run("first", "target", "first", false);
    run("relocated", "other", "first", true);
    run("changed", "other", "second", false);
    run("repeat", "other", "second", true);
}

fn dependency_app(name: &str, path: &str) -> Project {
    let app = MANIFEST.replace("member", "app");
    project()
        .at(name)
        .file(
            "Cargo.toml",
            &format!("{app}\n[dependencies]\nmember={{path='{path}'}}"),
        )
        .file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        )
        .build()
}

#[cargo_test]
fn observed_intermediate_directory_modes() {
    use std::os::unix::fs::PermissionsExt;

    let script = r#"
        use std::os::unix::fs::MetadataExt;
        let dep = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        let debug = out.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let build = debug.parent().unwrap();
        let mode = |p: &Path| std::fs::metadata(p.parent().unwrap()).unwrap().mode() & 0o777;
        let value = (mode(&dep) << 12) | mode(build);
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    for (name, crates, products, hit) in [
        ("first", 0o755, 0o755, false),
        ("same", 0o755, 0o755, true),
        ("package", 0o750, 0o755, false),
        ("build", 0o755, 0o750, false),
        ("again", 0o755, 0o750, true),
    ] {
        let p = dependency_app(name, "crates/member");
        worktree(&format!("{name}/crates/member"), script, INCLUDE);
        std::fs::create_dir(p.root().join("products")).unwrap();
        for (dir, mode) in [("crates", crates), ("products", products)] {
            std::fs::set_permissions(p.root().join(dir), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let value = (crates << 12) | products;
        assert_script_output(
            cargo(&p, "run").args(&["--target-dir", "products/target"]),
            &value.to_string(),
            hit,
        );
    }
}

fn registry_app(name: &str) -> Project {
    let app = MANIFEST.replace("member", "app");
    project()
        .at(name)
        .file(
            "Cargo.toml",
            &format!("{app}\n[dependencies]\nmember='0.1'"),
        )
        .file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        )
        .build()
}

fn vendor_app(name: &str) -> Project {
    let p = registry_app(name);
    p.change_file(
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with='local'\n[source.local]\ndirectory='vendor'",
    );
    p
}

fn publish_member(body: &str) -> (String, String) {
    let script = format!(
        r#"
        fn main() {{
            {body}
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            std::fs::create_dir(out.join("dir")).unwrap();
            std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {{value}};")).unwrap();
        }}
    "#
    );
    let checksum = Package::new("member", "0.1.0")
        .file("build.rs", &script)
        .file("src/lib.rs", INCLUDE)
        .publish();
    (script, checksum)
}

/// Install the same package with different files alongside it.
fn vendor_member(body: &str) -> impl Fn(&str, &str) {
    let (script, checksum) = publish_member(body);
    move |dir, value| {
        project()
            .at(dir)
            .file("config", value)
            .file("member/Cargo.toml", MANIFEST)
            .file("member/build.rs", &script)
            .file("member/src/lib.rs", INCLUDE)
            .file(
                "member/.cargo-checksum.json",
                &format!(r#"{{"files":{{}},"package":"{checksum}"}}"#),
            )
            .build();
    }
}

#[cargo_test]
fn observed_sibling_of_a_linked_vendor_package() {
    let install = vendor_member(r#"let value = std::fs::read_to_string("../config").unwrap();"#);
    install("deps/one", "42");
    install("deps/two", "43");
    // Both original configurations remain readable. The package checksum
    // and the workspace-relative manifest directory are identical.
    for (name, entry, value, hit) in [
        ("first", "one", "42", false),
        ("same", "one", "42", true),
        ("changed", "two", "43", false),
        ("again", "two", "43", true),
    ] {
        let p = vendor_app(name);
        let vendor = paths::root().join("deps").join(entry);
        std::os::unix::fs::symlink(vendor, p.root().join("vendor")).unwrap();
        assert_script_output(&mut cargo(&p, "run"), value, hit);
    }
}

#[cargo_test]
fn observed_old_checkout_name_from_a_vendored_package() {
    let install = vendor_member(
        r#"
        let real = std::env::current_dir().unwrap();
        let old = real.ancestors().nth(3).unwrap().join("linked/vendor/member/build.rs");
        let value = if old.is_file() { 42 } else { 43 };
        "#,
    );
    install("deps/one", "42");
    let vendor = paths::root().join("deps/one");
    for (name, value, hit) in [
        ("linked", "42", false),
        ("before", "42", true),
        ("after", "43", false),
        ("again", "43", true),
    ] {
        let p = vendor_app(name);
        std::os::unix::fs::symlink(&vendor, p.root().join("vendor")).unwrap();
        assert_script_output(&mut cargo(&p, "run"), value, hit);
        if name == "before" {
            std::fs::remove_file(paths::root().join("linked/vendor")).unwrap();
        }
    }
}

#[cargo_test]
fn observed_fixed_vendor_package_reaches_a_sibling_workspace() {
    fixed_vendor_package_reaches_a_sibling_workspace("deps/one");
}

#[cargo_test]
fn observed_linked_fixed_vendor_package_reaches_a_sibling_workspace() {
    std::os::unix::fs::symlink(paths::root().join("deps/one"), paths::root().join("shared"))
        .unwrap();
    fixed_vendor_package_reaches_a_sibling_workspace("shared");
}

fn fixed_vendor_package_reaches_a_sibling_workspace(directory: &str) {
    let install = vendor_member(
        r#"
        let cwd = std::env::current_dir().unwrap();
        let path = cwd.ancestors().nth(3).unwrap().join("first/local.toml");
        let value = if path.exists() { 43 } else { 42 };
        "#,
    );
    install("deps/one", "42");
    let vendor = paths::root().join(directory);
    for (name, value, hit) in [
        ("first", "42", false),
        ("before", "42", true),
        ("second", "43", false),
        ("again", "43", true),
    ] {
        let p = vendor_app(name);
        let mut cmd = cargo(&p, "run");
        cmd.arg("--config")
            .arg(format!("source.local.directory={vendor:?}"));
        assert_script_output(&mut cmd, value, hit);
        if name == "before" {
            p.change_file("../first/local.toml", "changed");
        }
    }
}

#[cargo_test]
fn observed_fixed_vendor_unlisted_file() {
    unlisted_vendor_input("deps/one", false);
}

#[cargo_test]
fn observed_linked_fixed_vendor_unlisted_file() {
    unlisted_vendor_input("shared", false);
}

#[cargo_test]
fn observed_fixed_vendor_unlisted_mode() {
    unlisted_vendor_input("deps/one", true);
}

#[cargo_test]
fn observed_linked_fixed_vendor_unlisted_mode() {
    unlisted_vendor_input("shared", true);
}

fn unlisted_vendor_input(directory: &str, mode: bool) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    // Inspect metadata separately so a content read cannot supply evidence
    // for a script which only checks the executable bits.
    let read = if mode {
        r#"
        use std::os::unix::fs::PermissionsExt;
        let value = if path.metadata().unwrap().permissions().mode() & 0o111 != 0 { 43 } else { 42 };
        "#
    } else {
        "let value = std::fs::read_to_string(path).unwrap();"
    };
    let script = format!(
        r#"
        let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
            .join("local.cfg");
        {read}
        "#
    );
    let install = vendor_member(&script);
    install("deps/one", "42");
    let real = paths::root().join("deps/one");
    let vendor = paths::root().join(directory);
    if vendor != real {
        symlink(&real, &vendor).unwrap();
    }
    let input = real.join("member/local.cfg");
    std::fs::write(&input, "42").unwrap();
    std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Only the unlisted input changes. Keep the package checksum, directory
    // listing, vendor path and file length identical across all four clients.
    for (name, value, hit) in [
        ("first", "42", false),
        ("same", "42", true),
        ("changed", "43", false),
        ("again", "43", true),
    ] {
        if name == "changed" {
            if mode {
                std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o755)).unwrap();
            } else {
                std::fs::write(&input, "43").unwrap();
            }
        }
        let p = vendor_app(name);
        let mut cmd = cargo(&p, "run");
        cmd.arg("--config")
            .arg(format!("source.local.directory={vendor:?}"));
        assert_script_output(&mut cmd, value, hit);
    }
}

#[cargo_test]
fn observed_fixed_vendor_root_mode() {
    fixed_vendor_root_mode("deps/one", false);
}

#[cargo_test]
fn observed_linked_fixed_vendor_root_mode() {
    fixed_vendor_root_mode("shared", false);
}

#[cargo_test]
fn observed_linked_fixed_vendor_root_mode_from_cwd() {
    fixed_vendor_root_mode("shared", true);
}

fn fixed_vendor_root_mode(directory: &str, from_cwd: bool) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    // Keep the two spellings in separate scripts. An observation of the real
    // working directory must not hide a dropped stat of the manifest path.
    let lookup = if from_cwd {
        "std::env::current_dir().unwrap()"
    } else {
        r#"std::env::var_os("CARGO_MANIFEST_DIR").unwrap()"#
    };
    let script = format!(
        r#"
        use std::os::unix::fs::PermissionsExt;
        let value = std::fs::metadata({lookup}).unwrap().permissions().mode() & 0o777;
        "#
    );
    let install = vendor_member(&script);
    install("deps/one", "42");
    let real = paths::root().join("deps/one");
    let vendor = paths::root().join(directory);
    if vendor != real {
        symlink(&real, &vendor).unwrap();
    }
    let package = real.join("member");
    let original = package.metadata().unwrap().permissions();
    for (name, mode, hit) in [
        ("first", 0o700, false),
        ("same", 0o700, true),
        ("changed", 0o750, false),
        ("again", 0o750, true),
    ] {
        if !hit {
            std::fs::set_permissions(&package, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let p = vendor_app(name);
        let mut cmd = cargo(&p, "run");
        cmd.arg("--config")
            .arg(format!("source.local.directory={vendor:?}"));
        assert_script_output(&mut cmd, &mode.to_string(), hit);
    }
    std::fs::set_permissions(package, original).unwrap();
}

fn linked_workspace(install: &impl Fn(&str, &str)) -> impl Fn(&str, &str, bool) {
    let p = vendor_app("linked");
    install("linked/vendor", "42");
    for name in ["current", "other"] {
        std::os::unix::fs::symlink(p.root(), paths::root().join(name)).unwrap();
    }
    move |name, expected, hit| {
        let link = paths::root().join(name);
        p.build_dir().rm_rf();
        let mut cmd = cargo(&p, "run");
        cmd.arg("--manifest-path").arg(link.join("Cargo.toml"));
        // Resolve the directory source using the same workspace name.
        cmd.arg("--config")
            .arg(format!("source.local.directory={:?}", link.join("vendor")));
        assert_script_output(&mut cmd, expected, hit);
    }
}

#[cargo_test]
fn observed_package_under_a_link_to_the_workspace() {
    let install = vendor_member(
        r#"
        let dir = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        assert!(dir.join("build.rs").is_file());
        let value = 42;
        "#,
    );
    let run = linked_workspace(&install);
    run("current", "42", false);
    run("current", "42", true);

    // Switching to ordinary compiler paths can also change the script binary.
    let ordinary = vendor_app("ordinary");
    install("ordinary/vendor", "42");
    cargo(&ordinary, "run").with_stdout_data("42").run();
    let sibling = vendor_app("sibling");
    install("sibling/vendor", "42");
    assert_script_output(&mut cargo(&sibling, "run"), "42", true);
}

#[cargo_test]
fn observed_old_link_to_the_workspace_from_a_vendored_package() {
    let install = vendor_member(
        r#"
        let real = std::env::current_dir().unwrap();
        let old = real.ancestors().nth(3).unwrap().join("current/vendor/member/build.rs");
        let value = if old.is_file() { 42 } else { 43 };
        "#,
    );
    let run = linked_workspace(&install);
    run("current", "42", false);
    run("other", "42", true);
    // Keep the second request and the real package unchanged. Only
    // the original absolute lookup now fails.
    std::fs::remove_file(paths::root().join("current")).unwrap();
    run("other", "43", false);
    run("other", "43", true);
}

#[cargo_test]
fn registry_script_reuses_a_permanent_folder_after_target_removal() {
    publish_member(
        r#"
        let out = std::env::var("OUT_DIR").unwrap();
        std::fs::write(std::path::Path::new(&out).join("location"), &out).unwrap();
        let value = 42;
        "#,
    );
    // The first run discovers the embedded path. The next run publishes
    // a permanent folder outside the target directories searched by the loader.
    for name in ["initial", "producer"] {
        let p = registry_app(name);
        assert_script_output(&mut cargo(&p, "run"), "42", false);
        p.build_dir().rm_rf();
    }
    assert_eq!(folders().len(), 1);
    assert_script_output(&mut cargo(&registry_app("consumer"), "run"), "42", true);
}

#[cargo_test]
fn observed_registry_package_under_a_link_to_cargo_home() {
    use std::os::unix::fs::symlink;

    publish_member(
        r#"
        let dir = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        assert!(dir.ancestors().any(|p| p.ends_with("linked-home")));
        assert!(dir.join("build.rs").is_file());
        let real = std::env::current_dir().unwrap();
        let value = if real.ancestors().any(|p| p.ends_with("other-home")) { 43 } else { 42 };
        "#,
    );
    let home = paths::cargo_home();
    let link = home.with_file_name("linked-home");
    let other = home.with_file_name("other-home");
    std::fs::create_dir(&other).unwrap();
    std::fs::copy(home.join("config.toml"), other.join("config.toml")).unwrap();
    // Independent registry extractions, but exactly the same stored results.
    symlink(home.join("storage"), other.join("storage")).unwrap();
    symlink(&home, &link).unwrap();
    for (name, expected, hit) in [
        ("first", "42", false),
        ("same", "42", true),
        ("changed", "43", false),
        ("again", "43", true),
        ("back", "42", true),
    ] {
        if name == "changed" || name == "back" {
            std::fs::remove_file(&link).unwrap();
            symlink(if name == "changed" { &other } else { &home }, &link).unwrap();
        }
        let p = registry_app(name);
        assert_script_output(cargo(&p, "run").env("CARGO_HOME", &link), expected, hit);
        p.build_dir().rm_rf();
    }
}

#[cargo_test]
fn observed_vendor_link_inside_the_workspace() {
    let install = vendor_member(r#"let value = std::fs::read_to_string("../config").unwrap();"#);
    for (name, link, value, hit) in [
        ("first", "one", "42", false),
        ("same", "one", "42", true),
        ("changed", "two", "43", false),
        ("again", "two", "43", true),
    ] {
        let p = vendor_app(name);
        // The earlier workspace-relative input still exists and matches.
        install(&format!("{name}/one"), "42");
        install(&format!("{name}/two"), "43");
        std::os::unix::fs::symlink(link, p.root().join("vendor")).unwrap();
        assert_script_output(&mut cargo(&p, "run"), value, hit);
    }
}

#[cargo_test]
fn observed_listing_above_a_vendored_package() {
    let install = vendor_member(
        r#"
        let dir = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        let found = std::fs::read_dir(dir.parent().unwrap()).unwrap()
            .any(|entry| entry.unwrap().file_name() == "extra");
        let value = u32::from(found);
    "#,
    );
    for (name, extra, hit) in [
        ("first", false, false),
        ("same", false, true),
        ("changed", true, false),
        ("again", true, true),
    ] {
        let p = vendor_app(name);
        install(&format!("{name}/vendor"), "42");
        if extra {
            p.change_file("vendor/extra", "");
        }
        assert_script_output(&mut cargo(&p, "run"), if extra { "1" } else { "0" }, hit);
    }
}

#[cargo_test]
fn observed_workspace_nested_in_the_dependency() {
    let script = r#"
        let debug = out.ancestors().find(|p| p.ends_with("debug")).unwrap();
        let workspace = debug.parent().unwrap().parent().unwrap();
        let value = std::fs::read_to_string(workspace.join("marker")).unwrap();
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    worktree("dep", script, INCLUDE);
    // The old package-relative marker remains available unchanged.
    for (name, value, hit) in [
        ("dep/example", "42", false),
        ("dep/other", "43", false),
        ("dep/again", "43", true),
    ] {
        let p = dependency_app(name, "..");
        p.change_file("marker", value);
        assert_script_output(&mut cargo(&p, "run"), value, hit);
    }
}

#[cargo_test]
fn observed_dependency_reaches_a_sibling_workspace() {
    let script = r#"
        let dep = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        let path = dep.parent().unwrap().join("first/local.toml");
        let found = path.exists();
        std::fs::create_dir(out.join("dir")).unwrap();
        let source = format!("pub const VALUE: bool = {found};");
        std::fs::write(out.join("dir/value.rs"), source).unwrap();
    "#;
    worktree("dep", script, INCLUDE);
    let first = dependency_app("first", "../dep");
    assert_script_output(&mut cargo(&first, "run"), "false", false);
    // The second workspace lacks this file, but the dependency still
    // reaches it through the common parent.
    first.change_file("local.toml", "changed");
    for (name, hit) in [("second", false), ("third", true)] {
        let p = dependency_app(name, "../dep");
        assert_script_output(&mut cargo(&p, "run"), "true", hit);
    }
}

#[cargo_test]
fn observed_config_beside_a_linked_dependency() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let script = r#"
        let cwd = std::env::current_dir().unwrap();
        let value = std::fs::read_to_string(cwd.parent().unwrap().join("config")).unwrap();
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    // The script never opens anything inside the dependency. Leave each
    // previous version available, including its original config.
    let root = paths::root().join("versions");
    let config = format!("storage.immutable-roots=[{root:?}]");
    for (entry, value) in [("one", "42"), ("two", "43"), ("sealed", "44")] {
        let dep = worktree(&format!("versions/{entry}/dep"), script, INCLUDE);
        dep.change_file("../config", value);
    }
    let sealed = root.join("sealed");
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o555)).unwrap();
    for (name, entry, value, hit) in [
        ("first", "one", "42", false),
        ("same", "one", "42", true),
        ("changed", "two", "43", false),
        ("protected", "sealed", "44", false),
        ("protected-again", "sealed", "44", true),
        ("back", "two", "43", true),
    ] {
        let p = dependency_app(name, "dep");
        symlink(root.join(entry).join("dep"), p.root().join("dep")).unwrap();
        assert_script_output(cargo(&p, "run").args(&["--config", &config]), value, hit);
    }
    std::fs::set_permissions(sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cargo_test]
fn observed_nested_immutable_dependency() {
    nested_immutable_dependency(false);
}

#[cargo_test]
fn observed_manifest_path_in_a_nested_immutable_dependency() {
    nested_immutable_dependency(true);
}

fn nested_immutable_dependency(read_link: bool) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = paths::root().join("store");
    let config = format!("storage.immutable-roots=[{root:?}]");
    let inspect = if read_link {
        r#"
        let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        assert_eq!(std::fs::read(dir.join("input")).unwrap(), std::fs::read("input").unwrap());
        "#
    } else {
        ""
    };
    let script = format!(
        r#"
        assert!(std::fs::metadata(".").unwrap().is_dir());
        {inspect}
        {GENERATE}
        "#
    );
    for (entry, value) in [("one", "42"), ("two", "43")] {
        let dep = worktree(&format!("store/{entry}/crates/dep"), &script, INCLUDE);
        dep.change_file("input", value);
        std::fs::set_permissions(root.join(entry), std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    // The protected ancestor is above the package. Retain both versions
    // while a movable link switches between them.
    for (name, entry, value, hit) in [
        ("nested", "one", "42", false),
        ("nested-again", "one", "42", true),
        ("linked", "one", "42", false),
        ("linked-again", "one", "42", true),
        ("unlinked", "one", "42", !read_link),
        ("changed", "two", "43", false),
        ("changed-again", "two", "43", true),
    ] {
        let p = if name.starts_with("nested") {
            dependency_app(name, "../store/one/crates/dep")
        } else {
            let p = dependency_app(name, "dep");
            symlink(root.join(entry).join("crates/dep"), p.root().join("dep")).unwrap();
            p
        };
        assert_script_output(cargo(&p, "run").args(&["--config", &config]), value, hit);
        if name == "linked-again" {
            // Reads relative to the resolved cwd survive removal of a
            // producer. A read naming its link can also have come from a
            // search above the real package, as the next test illustrates.
            std::fs::remove_file(paths::root().join("linked/dep")).unwrap();
        }
    }
    for entry in ["one", "two"] {
        std::fs::set_permissions(root.join(entry), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[cargo_test]
fn observed_old_checkout_name_from_an_immutable_package() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = paths::root().join("store");
    let config = format!("storage.immutable-roots=[{root:?}]");
    let script = r#"
        let real = std::env::current_dir().unwrap();
        let old = real.ancestors().nth(4).unwrap().join("linked/dep/input");
        let value = std::fs::read_to_string(old).unwrap_or_else(|_| "43".to_owned());
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    let dep = worktree("store/one/crates/dep", script, INCLUDE);
    let entry = root.join("one");
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o555)).unwrap();
    for (name, value, hit) in [
        ("linked", "42", false),
        ("before", "42", true),
        ("after", "43", false),
        ("again", "43", true),
    ] {
        let p = dependency_app(name, "dep");
        symlink(dep.root(), p.root().join("dep")).unwrap();
        assert_script_output(cargo(&p, "run").args(&["--config", &config]), value, hit);
        if name == "before" {
            std::fs::remove_file(paths::root().join("linked/dep")).unwrap();
        }
    }
    std::fs::set_permissions(entry, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cargo_test]
fn observed_child_of_a_symlinked_dependency() {
    // The observer resolves a relative read using the real cwd. Leave
    // every previous destination available with its original bytes.
    for (name, value, hit) in [
        ("first", "42", false),
        ("same", "42", true),
        ("changed", "43", false),
        ("again", "43", true),
    ] {
        let dep = worktree(&format!("{name}-disk"), GENERATE, INCLUDE);
        dep.change_file("input", value);
        let p = dependency_app(name, "dep");
        std::os::unix::fs::symlink(dep.root(), p.root().join("dep")).unwrap();
        assert_script_output(&mut cargo(&p, "run"), value, hit);
    }
}

#[cargo_test]
fn directory_spelling_does_not_hide_a_link_probe() {
    let script = r#"
        assert!(std::fs::symlink_metadata("target/.").unwrap().is_dir());
        assert!(std::fs::symlink_metadata("target/").unwrap().is_dir());
        let linked = std::fs::symlink_metadata("target").unwrap().is_symlink();
        std::fs::create_dir(out.join("dir")).unwrap();
        let source = format!("pub const VALUE: bool = {linked};");
        std::fs::write(out.join("dir/value.rs"), source).unwrap();
    "#;
    let tree = |name, linked| {
        let p = worktree(name, script, INCLUDE);
        if linked {
            std::fs::create_dir(p.root().join("disk")).unwrap();
            std::os::unix::fs::symlink("disk", p.build_dir()).unwrap();
        } else {
            std::fs::create_dir(p.build_dir()).unwrap();
        }
        p
    };
    for (name, linked, hit) in [
        ("link", true, false),
        ("same-link", true, true),
        ("plain", false, false),
        ("same-plain", false, true),
    ] {
        let p = tree(name, linked);
        p.change_file(
            "src/main.rs",
            r#"fn main() { print!("{}", member::VALUE); }"#,
        );
        assert_script_output(&mut cargo(&p, "run"), &linked.to_string(), hit);
    }
}

#[cargo_test]
fn observed_build_root_through_its_real_path() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let script = r#"
        use std::os::unix::fs::MetadataExt;
        // Linux reports the real path, without reading the target symlink.
        let exe = std::env::current_exe().unwrap();
        let build = exe.ancestors().find(|p| p.ends_with("debug")).unwrap().parent().unwrap();
        let value = std::fs::metadata(build).unwrap().mode() & 0o777;
        std::fs::create_dir(out.join("dir")).unwrap();
        std::fs::write(out.join("dir/value.rs"), format!("pub const VALUE: u32 = {value};")).unwrap();
    "#;
    let tree = |name: &str, target: &str| {
        let p = worktree(name, script, INCLUDE);
        if target.starts_with("disk-") {
            // The canonical remap supplied to the script can distinguish
            // external paths. Repeat with the same remap and a fresh build.
            let dir = paths::root().join(target);
            if dir.exists() {
                std::fs::rename(&dir, paths::root().join("previous-disk")).unwrap();
            }
            std::fs::create_dir(&dir).unwrap();
            let mode = if target == "disk-a" { 0o751 } else { 0o755 };
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            symlink(dir, p.build_dir()).unwrap();
            return p;
        }
        // Keep the old destination around, unchanged, after retargeting.
        for (dir, mode) in [("one", 0o750), ("two", 0o700)] {
            let path = p.root().join(dir);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        symlink(target, p.build_dir()).unwrap();
        p
    };
    for (name, target, hit) in [
        ("first", "one", false),
        ("same", "one", true),
        ("changed", "two", false),
        ("again", "two", true),
        ("absolute-first", "disk-a", false),
        ("absolute-next", "disk-b", false),
        ("absolute-again", "disk-b", true),
    ] {
        let mut cmd = cargo(&tree(name, target), "check");
        if hit {
            cmd.with_stderr_does_not_contain(RUN);
        } else {
            cmd.with_stderr_contains(RUN);
        }
        cmd.run();
    }
}

#[cargo_test]
fn relative_listing_inside_a_vendored_package() {
    let install = vendor_member(r#"let value = std::fs::read_dir("src").unwrap().count();"#);
    // The source checksum does not cover the extra directory entry.
    for (name, value, hit) in [
        ("first", "1", false),
        ("same", "1", true),
        ("changed", "2", false),
        ("again", "2", true),
    ] {
        let p = vendor_app(name);
        install(&format!("{name}/vendor"), "42");
        if value == "2" {
            p.change_file("vendor/member/src/extra", "");
        }
        assert_script_output(&mut cargo(&p, "run"), value, hit);
    }
}
