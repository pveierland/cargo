//! Reuse of packages that include files of other directories.

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

const MEMBER: &str = "[RUNNING] [..]rustc --crate-name member [..]";

/// Create a workspace whose member contains `source`.
fn workspace(root: &str, source: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["app", "member"]
            resolver = "2"
            [profile.dev]
            trim-paths = "all"
            incremental = false
            "#,
        )
        .file(
            "app/Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            member = { path = "../member" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", member::value().trim()); }"#,
        )
        .file(
            "member/Cargo.toml",
            r#"
            [package]
            name = "member"
            version = "0.1.0"
            edition = "2021"
            "#,
        )
        .file("member/src/lib.rs", source)
        .build()
}

fn cargo(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{command} -v -Zbuild-cache"));
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
    cmd
}

fn compiles(p: &Project) {
    cargo(p, "build").with_stderr_contains(MEMBER).run();
}

fn reuses(p: &Project) {
    cargo(p, "build").with_stderr_does_not_contain(MEMBER).run();
}

fn assert_value(p: &Project, value: &str) {
    p.process(p.bin("app"))
        .with_stdout_data(&format!("{value}\n"))
        .run();
}

fn external_module_ambiguity(command: &str, selected: &str, alternative: &str) {
    let make = |name: &str| {
        let p = workspace(name, r#"#[path = "../../shared/mod.rs"] pub mod shared;"#);
        p.change_file("shared/mod.rs", "pub mod util;");
        p.change_file(selected, "pub const VALUE: u8 = 42;");
        p
    };
    cargo(&make("first"), command)
        .with_stderr_contains(MEMBER)
        .run();
    cargo(&make("same"), command)
        .with_stderr_does_not_contain(MEMBER)
        .run();

    // The package and every file in the original dep-info still match.
    let both = make("both");
    both.change_file(alternative, "pub const VALUE: u8 = 17;");
    cargo(&both, command)
        .with_status(101)
        .with_stderr_contains(MEMBER)
        .with_stderr_contains("error[E0761]: file for module `util` found at both [..]")
        .run();
}

#[cargo_test]
fn competing_external_directory_module() {
    external_module_ambiguity("build -p member", "shared/util.rs", "shared/util/mod.rs");
}

#[cargo_test]
fn competing_external_file_module() {
    external_module_ambiguity("check -p member", "shared/util/mod.rs", "shared/util.rs");
}

#[cargo_test]
fn external_module_selects_the_package_root() {
    let source = paths::root().join("workspace/shared.rs");
    let p = workspace(
        "workspace",
        &format!("#[path = {source:?}] pub mod shared;"),
    );
    p.change_file("shared.rs", "pub mod member;");
    p.change_file("member/mod.rs", "");
    reuse_until_competing_file(&p, "member", || p.root().join("member.rs"));
}

#[cargo_test]
fn generated_module_selects_the_output_root_through_a_parent() {
    let p = workspace(
        "workspace",
        r#"include!(concat!(env!("OUT_DIR"), "/parent.rs"));"#,
    );
    p.change_file(
        "member/build.rs",
        r##"
        fn main() {
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            // Keep the files in the local build directory.
            assert!(out.ends_with("out"));
            std::fs::write(out.join("path"), out.to_str().unwrap()).unwrap();
            let source = r#"#[path = ".."] pub mod parent { pub mod out; }"#;
            std::fs::write(out.join("parent.rs"), source).unwrap();
            std::fs::write(out.join("mod.rs"), "").unwrap();
        }
    "##,
    );
    reuse_until_competing_file(&p, "out", || {
        let module = p
            .glob("target/debug/build/member/*/out/mod.rs")
            .next()
            .unwrap()
            .unwrap();
        module.parent().unwrap().with_extension("rs")
    });
}

fn reuse_until_competing_file(
    p: &Project,
    name: &str,
    alternative: impl FnOnce() -> std::path::PathBuf,
) {
    // Keep the absolute path constant and require a cache lookup each time.
    cargo(p, "check -p member")
        .with_stderr_contains(MEMBER)
        .run();
    p.build_dir().rm_rf();
    cargo(p, "check -p member")
        .with_stderr_does_not_contain(MEMBER)
        .run();
    let alternative = alternative();
    p.build_dir().rm_rf();
    p.change_file(alternative, "");
    cargo(p, "check -p member")
        .with_status(101)
        .with_stderr_contains(MEMBER)
        .with_stderr_contains(format!(
            "error[E0761]: file for module `{name}` found at both [..]"
        ))
        .run();
}

#[cargo_test]
fn explicit_external_module_can_coexist_with_an_alternative() {
    let p = workspace("both", r#"#[path = "../../shared/mod.rs"] pub mod shared;"#);
    p.change_file("shared/mod.rs", r#"#[path = "util.rs"] pub mod util;"#);
    p.change_file("shared/util.rs", "");
    p.change_file("shared/util/mod.rs", r#"compile_error!("unused");"#);
    cargo(&p, "check -p member")
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(MEMBER)
        .with_stderr_contains(r#"[..]"publication":"unverified-input"[..]"#)
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn cache_rechecks_external_input_after_compiler_exit() {
    let p = workspace(
        "producer",
        r#"pub const DATA: &str = include_str!("../../data");"#,
    );
    p.change_file("data", "original");
    let driver = project()
        .at("driver")
        .executable(
            "rustc",
            r#"#!/bin/sh
set -eu
case " $* " in
    *" --crate-name member "*)
        rustc "$@"
        cp -p data stamp
        printf '%s' modified > data
        touch -r stamp data
        ;;
    *) exec rustc "$@" ;;
esac
"#,
        )
        .build();
    cargo(&p, "check -p member")
        .env("RUSTC", driver.root().join("rustc"))
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(r#"[..]"publication":"changed-inputs"[..]"#)
        .run();
    assert_eq!(p.read_file("data"), "modified");
}

/// Each worktree has its own version of the file.
#[cargo_test]
fn file_of_the_workspace() {
    const SOURCE: &str = r#"pub fn value() -> &'static str { include_str!("../../notes/a b") }"#;
    let make = |root: &str, value: &str| {
        let p = workspace(root, SOURCE);
        p.change_file("notes/a b", value);
        p
    };
    compiles(&make("first", "old"));
    let changed = make("changed", "new");
    compiles(&changed);
    assert_value(&changed, "new");
    let same = make("same", "old");
    reuses(&same);
    assert_value(&same, "old");
    cargo(&same, "build")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();

    // The restored result depends on the file like a compiled one.
    same.change_file("notes/a b", "edited");
    compiles(&same);
    assert_value(&same, "edited");
}

/// A path through a missing directory names no file.
#[cargo_test]
fn path_through_another_directory() {
    const SOURCE: &str =
        r#"pub fn value() -> &'static str { include_str!("../../other/../notes") }"#;
    let make = |root: &str| {
        let p = workspace(root, SOURCE);
        p.change_file("notes", "42");
        p
    };
    let first = make("first");
    first.change_file("other/file", "");
    compiles(&first);
    cargo(&make("missing"), "build")
        .with_status(101)
        .with_stderr_contains(MEMBER)
        .run();
}

#[cargo_test]
fn absolute_path() {
    let input = paths::root().join("shared/value");
    std::fs::create_dir_all(input.parent().unwrap()).unwrap();
    std::fs::write(&input, "42").unwrap();
    let source = format!("pub fn value() -> &'static str {{ include_str!({input:?}) }}");
    compiles(&workspace("first", &source));
    let second = workspace("second", &source);
    reuses(&second);
    assert_value(&second, "42");

    std::fs::write(&input, "17").unwrap();
    compiles(&second);
    assert_value(&second, "17");
    std::fs::remove_file(&input).unwrap();
    cargo(&second, "build")
        .with_status(101)
        .with_stderr_contains("[ERROR] couldn't read [..]shared/value[..]")
        .run();
}

/// The path of another worktree in the source keeps its meaning.
#[cargo_test]
fn absolute_path_into_another_worktree() {
    let input = paths::root().join("first/notes");
    let source = format!("pub fn value() -> &'static str {{ include_str!({input:?}) }}");
    let make = |root: &str, value: &str| {
        let p = workspace(root, &source);
        p.change_file("notes", value);
        p
    };
    let first = make("first", "42");
    compiles(&first);
    let second = make("second", "42");
    cargo(&second, "build").run();
    assert_value(&second, "42");
    first.change_file("notes", "17");
    cargo(&second, "build").run();
    assert_value(&second, "17");
}

#[cargo_test]
fn registry_package() {
    Package::new("member", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { include_str!(env!("EXTERNAL_INPUT")) }"#,
        )
        .publish();
    let input = paths::root().join("external input.txt");
    for (root, value) in [("first", "42"), ("same", "42"), ("changed", "17")] {
        let p = project()
            .at(root)
            .file(
                "Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                member = "0.1.0"
                "#,
            )
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", member::value()); }"#,
            )
            .build();
        std::fs::write(&input, value).unwrap();
        let mut cmd = cargo(&p, "build");
        cmd.env("EXTERNAL_INPUT", &input);
        if root == "same" {
            cmd.with_stderr_does_not_contain(MEMBER);
        } else {
            cmd.with_stderr_contains(MEMBER);
        }
        cmd.run();
        assert_value(&p, value);
    }
}

/// Another compilation can still be writing to the build directory.
#[cargo_test]
fn file_in_the_build_directory() {
    const SOURCE: &str = r#"pub fn value() -> &'static str { include_str!("../../target/value") }"#;
    for root in ["first", "second"] {
        let p = workspace(root, SOURCE);
        p.change_file("target/value", "42");
        compiles(&p);
        assert_value(&p, "42");
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod macros {
    use super::*;

    /// Create a workspace whose member expands to the code that `body`
    /// returns as a string.
    fn with_macro(root: &str, body: &str) -> Project {
        let p = workspace(
            root,
            "pub fn value() -> &'static str { probe::expression!() }",
        );
        let manifest = p.read_file("member/Cargo.toml");
        p.change_file(
            "member/Cargo.toml",
            &format!("{manifest}\n[dependencies]\nprobe = {{ path = '../probe' }}\n"),
        );
        p.change_file(
            "probe/Cargo.toml",
            r#"
            [package]
            name = "probe"
            version = "0.1.0"
            edition = "2021"
            [lib]
            proc-macro = true
            "#,
        );
        p.change_file(
            "probe/src/lib.rs",
            &format!(
                r#"
                use proc_macro::TokenStream;
                use std::path::Path;
                #[proc_macro]
                pub fn expression(_: TokenStream) -> TokenStream {{
                    let code: String = {{ {body} }};
                    code.parse().unwrap()
                }}
                "#
            ),
        );
        p
    }

    /// Dep-info only contains the computed path.
    #[cargo_test]
    fn path_computed_from_the_location() {
        const BODY: &str = r#"
            let package = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let path = Path::new(&package).parent().unwrap().parent().unwrap().join("value");
            format!("include_str!({path:?})")
        "#;
        let make = |parent: &str, value: &str| {
            let p = with_macro(&format!("{parent}/workspace"), BODY);
            std::fs::write(p.root().parent().unwrap().join("value"), value).unwrap();
            p
        };
        let first = make("first", "42");
        compiles(&first);
        let second = make("second", "17");
        compiles(&second);
        assert_value(&second, "17");

        // The same location has the same file.
        first.cargo("clean").run();
        reuses(&first);
        assert_value(&first, "42");
    }

    #[cargo_test]
    fn literal_path_outside_of_all_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let first_name =
            |path: &std::path::Path| path.components().nth(1).map(|c| c.as_os_str().to_owned());
        if first_name(dir.path()) == first_name(&paths::root()) {
            return;
        }
        let input = dir.path().join("value");
        std::fs::write(&input, "42").unwrap();
        // The macro reads the file as well.
        let body = format!(
            r##"
            assert!(!std::fs::read({input:?}).unwrap().is_empty());
            String::from(r#"include_str!({input:?})"#)
            "##
        );
        compiles(&with_macro("first", &body));
        let second = with_macro("second", &body);
        reuses(&second);
        assert_value(&second, "42");
        std::fs::write(&input, "17").unwrap();
        compiles(&second);
        assert_value(&second, "17");
    }

    #[cargo_test]
    fn verification_recreates_workspace_file_links() {
        const BODY: &str = r##"
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let local = Path::new(&dir).join("src/local");
            let shared = Path::new(&dir).join("src/shared");
            assert_eq!(std::fs::read_link(local).unwrap(), Path::new("../value"));
            assert_eq!(std::fs::read_link(&shared).unwrap(), Path::new("../../data"));
            let target = shared.canonicalize().unwrap();
            assert!(!std::fs::read_to_string(target).unwrap().is_empty());
            String::from(r#"concat!(include_str!("local"), include_str!("shared"))"#)
        "##;
        let make = |root: &str, value: &str| {
            let p = with_macro(root, BODY);
            p.change_file("member/value", "4");
            p.change_file("data", value);
            std::os::unix::fs::symlink("../value", p.root().join("member/src/local")).unwrap();
            std::os::unix::fs::symlink("../../data", p.root().join("member/src/shared")).unwrap();
            std::os::unix::fs::symlink("../../data", p.root().join("member/src/also")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                p.root().join("data"),
                std::fs::Permissions::from_mode(0o444),
            )
            .unwrap();
            p
        };
        compiles(&make("first", "2"));
        let same = make("same", "2");
        cargo(&same, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
        assert_value(&same, "42");
        let changed = make("changed", "3");
        compiles(&changed);
        assert_value(&changed, "43");
    }

    #[cargo_test]
    fn verification_follows_package_directory_aliases() {
        const BODY: &str = r##"String::from(r#"include_str!("../alias/../data")"#)"##;
        let make = |root: &str, value: &str| {
            let p = with_macro(root, BODY);
            std::fs::create_dir_all(p.root().join("member/pkg/sub")).unwrap();
            p.change_file("member/pkg/data", value);
            std::os::unix::fs::symlink("pkg/sub", p.root().join("member/alias")).unwrap();
            p
        };
        compiles(&make("first", "42"));
        let same = make("same", "42");
        cargo(&same, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
        assert_value(&same, "42");
        let changed = make("changed", "17");
        compiles(&changed);
        assert_value(&changed, "17");
    }

    #[cargo_test]
    fn verification_follows_alias_to_workspace_file() {
        const BODY: &str = r##"String::from(r#"include_str!("../alias/../../../notes")"#)"##;
        let make = |root: &str| {
            let p = with_macro(root, BODY);
            std::fs::create_dir_all(p.root().join("member/pkg/sub")).unwrap();
            p.change_file("notes", "42");
            std::os::unix::fs::symlink("pkg/sub", p.root().join("member/alias")).unwrap();
            p
        };
        compiles(&make("first"));
        let same = make("second");
        cargo(&same, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
        assert_value(&same, "42");
    }

    #[cargo_test]
    fn verification_keeps_workspace_links_next_to_package_aliases() {
        const BODY: &str = r##"String::from(r#"concat!(include_str!("../../shared/notes"), include_str!("../../result"), include_str!("../../back/extra"))"#)"##;
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("answer");
        std::fs::write(&file, "2").unwrap();
        let make = |root: &str| {
            let p = with_macro(root, BODY);
            p.change_file("real/notes", "4");
            p.change_file("member/extra", "");
            std::os::unix::fs::symlink("member", p.root().join("back")).unwrap();
            std::os::unix::fs::symlink("missing", p.root().join("member/docs")).unwrap();
            std::os::unix::fs::symlink("real", p.root().join("shared")).unwrap();
            std::os::unix::fs::symlink(&file, p.root().join("result")).unwrap();
            p
        };
        compiles(&make("first"));
        let same = make("second");
        cargo(&same, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
        assert_value(&same, "42");
    }

    #[cargo_test]
    fn verification_merges_dependency_with_a_relative_file_link() {
        const BODY: &str = r##"String::from(r#"concat!(include_str!("inside"), include_str!("../../probe/notes"))"#)"##;
        let make = |root: &str| {
            let p = with_macro(root, BODY);
            p.change_file("probe/data", "4");
            p.change_file("notes", "2");
            std::os::unix::fs::symlink("../../probe/data", p.root().join("member/src/inside"))
                .unwrap();
            std::os::unix::fs::symlink("../notes", p.root().join("probe/notes")).unwrap();
            p
        };
        compiles(&make("first"));
        let same = make("second");
        cargo(&same, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
        assert_value(&same, "42");
    }

    #[cargo_test]
    fn verification_never_writes_through_dependency_links() {
        const BODY: &str = r##"String::from(r#"concat!(include_str!("../../probe/alias/../data"), include_str!("../../shared/../tail"))"#)"##;
        let make = |root: &str| {
            let p = with_macro(root, BODY);
            p.change_file("probe/pkg/data", "4");
            p.change_file("real/tail", "2");
            std::fs::create_dir_all(p.root().join("probe/pkg/sub")).unwrap();
            std::fs::create_dir_all(p.root().join("real/sub")).unwrap();
            std::os::unix::fs::symlink("missing", p.root().join("member/docs")).unwrap();
            std::os::unix::fs::symlink("pkg/sub", p.root().join("probe/alias")).unwrap();
            std::os::unix::fs::symlink("real/sub", p.root().join("shared")).unwrap();
            p
        };
        compiles(&make("first"));
        let same = make("second");
        cargo(&same, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
        assert!(!same.root().join("probe/data").exists());
        assert!(!same.root().join("tail").exists());
        assert_value(&same, "42");
    }

    #[cargo_test]
    fn verification_stages_nested_and_missing_aliases() {
        const BODY: &str = r##"String::from(r#"include_str!("../docs/ref/../data")"#)"##;
        let make = |root: &str| {
            let p = with_macro(root, BODY);
            let member = p.root().join("member");
            p.change_file(
                "member/Cargo.toml",
                &format!(
                    "{}\npart = {{ path = 'part' }}\n",
                    p.read_file("member/Cargo.toml")
                ),
            );
            p.change_file(
                "member/part/Cargo.toml",
                "[package]\nname='part'\nversion='1.0.0'\nedition='2021'\n",
            );
            p.change_file("member/part/src/lib.rs", "");
            for dir in ["docs", "pkg/empty", "pkg/sub"] {
                std::fs::create_dir_all(member.join(dir)).unwrap();
            }
            p.change_file("member/pkg/data", "42");
            std::os::unix::fs::symlink("../pkg/empty/../sub", member.join("docs/ref")).unwrap();
            std::os::unix::fs::symlink("generated/html", member.join("part/manual")).unwrap();
            p
        };
        compiles(&make("first"));
        let same = make("second");
        cargo(&same, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
        assert_value(&same, "42");
    }

    #[cargo_test]
    fn verification_finds_the_file() {
        const BODY: &str = r##"String::from(r#"include_str!("../../notes")"#)"##;
        let make = |root: &str| {
            let p = with_macro(root, BODY);
            p.change_file("notes", "42");
            p
        };
        compiles(&make("first"));
        cargo(&make("second"), "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .with_stderr_does_not_contain(MEMBER)
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
            )
            .run();
    }
}

#[cargo_test(nightly, reason = "requires -Zchecksum-hash-algorithm")]
fn restored_external_binary_checksum() {
    let make = |root| {
        let p = workspace(
            root,
            r#"pub const DATA: &[u8] = include_bytes!("../../asset");"#,
        );
        std::fs::write(p.root().join("asset"), [0xff, 0, 0xfe]).unwrap();
        p
    };
    let check = |p: &Project| {
        let mut cmd = p.cargo("check -p member -v -Zbuild-cache -Zchecksum-freshness");
        cmd.masquerade_as_nightly_cargo(&["build-cache", "checksum-freshness"])
            .env("CARGO_BUILD_FINGERPRINT", "content");
        cmd
    };
    check(&make("seed")).with_stderr_contains(MEMBER).run();
    let p = make("consumer");
    check(&p).with_stderr_does_not_contain(MEMBER).run();
    check(&p).with_stderr_contains("[FRESH] member [..]").run();
    let file = p.root().join("asset");
    let old = filetime::FileTime::from_last_modification_time(&file.metadata().unwrap());
    std::fs::write(&file, [0xff, 1, 0xfe]).unwrap();
    filetime::set_file_mtime(file, old).unwrap();
    check(&p).with_stderr_contains(MEMBER).run();
}

#[cfg(unix)]
#[cargo_test(nightly, reason = "requires -Zchecksum-hash-algorithm")]
fn compiler_read_a_transient_input() {
    // Replace the file for rustc only. Both Cargo snapshots see the same
    // inode, contents and mtime, so only the compiler's checksum differs.
    for (dir, input, source) in [
        ("package", "member/src/data", r#"include_str!("data");"#),
        ("external", "data", r#"include_str!("../../data");"#),
    ] {
        let p = workspace(dir, &format!("pub const DATA: &str = {source}"));
        p.change_file(input, "original");
        let driver = project()
            .at(format!("{dir}-driver"))
            .executable(
                "rustc",
                &format!(
                    r#"#!/bin/sh
set -eu
case " $* " in
    *" --crate-name member "*)
        mv {input} {input}.saved
        trap 'mv {input}.saved {input}' EXIT
        printf '%s' modified > {input}
        rustc "$@"
        ;;
    *) exec rustc "$@" ;;
esac
"#
                ),
            )
            .build();
        p.cargo("check -p member -Zbuild-cache -Zchecksum-freshness")
            .masquerade_as_nightly_cargo(&["build-cache", "checksum-freshness"])
            .env("CARGO_BUILD_FINGERPRINT", "content")
            .env("RUSTC", driver.root().join("rustc"))
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .with_stderr_contains(r#"[..]"publication":"changed-inputs"[..]"#)
            .run();
        assert_eq!(p.read_file(input), "original");
    }
}
