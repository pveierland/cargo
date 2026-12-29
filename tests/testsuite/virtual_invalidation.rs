//! Compare local freshness and shared reuse against changes to reachable inputs.

use crate::prelude::*;
use crate::virtual_paths::{supported, virtual_cargo};
use cargo_test_support::{Project, project};

#[cargo_test]
fn frozen_checks_follow_modules_macros_and_binary_roots() {
    if !supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[workspace]",
        )
        .file(
            "src/lib.rs",
            r#"
            #![forbid(unsafe_code)]
            /// Not a declaration: mod missing;
            #[derive(Clone, Debug)]
            pub struct Value(pub u8);
            #[cfg(test)]
            mod tests {
                use super::*;
                use std::panic::catch_unwind;
                use std::vec::{IntoIter, Vec as List};
                #[test] fn positive() { assert_eq!(value().0, 42); }
            }
            #[cfg(not(test))]
            pub mod outer { pub mod /* still reachable */ inner; }
            #[path = "platform/unix.rs"] pub(crate) mod platform;
            pub fn value() -> Value {
                assert!(platform::OK);
                Value(outer::inner::N)
            }
        "#,
        )
        .file("src/platform/unix.rs", "pub const OK: bool = true;")
        .file("src/outer/inner.rs", r#"include!("constants.rs");"#)
        .file("src/outer/constants.rs", "pub const N:u8 = 42;")
        .file(
            "src/main.rs",
            r#"use app::value; fn main(){ println!("{:?}", value()); }"#,
        )
        .file("src/unloaded.rs", "")
        .build();
    p.cargo("generate-lockfile").run();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check -v --frozen -Zbuild-cache");
        cmd.args(&["--config", "virtual-paths.snapshot=true"])
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=debug");
        cmd
    };
    check().run();
    p.change_file("src/unloaded.rs", "broken");
    check()
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    p.cargo("clean").run();
    check()
        .with_stderr_contains("[..]compiler_hits=[..]compiler_misses=0[..]")
        .run();
    p.change_file("src/outer/constants.rs", "pub const N:u8 = 300;");
    check()
        .with_status(101)
        .with_stderr_contains("[ERROR] literal out of range [..]")
        .run();
    p.change_file("src/outer/constants.rs", "pub const N:u8 = 42;");
    p.change_file("src/platform/unix.rs", "pub const OK: bool = 0;");
    check()
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
    p.change_file("src/platform/unix.rs", "pub const OK: bool = true;");
    p.change_file("src/outer/inner/mod.rs", "");
    check()
        .with_status(101)
        .with_stderr_contains("[..]file for module [..] found at both [..]")
        .run();
}

fn generator() -> Project {
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['generator']\nresolver='3'\n[profile.dev]\nincremental=false",
        )
        .file(
            "generator/Cargo.toml",
            "[package]\nname='generator'\nversion='1.0.0'\nedition='2024'",
        )
        .file(
            "generator/build.rs",
            r#"
            fn main() {
                println!("cargo:rerun-if-changed=../first");
                println!("cargo:rerun-if-changed=../second");
                let value = std::fs::read_to_string("../first/value.h")
                    .or_else(|_| std::fs::read_to_string("../second/value.h")).unwrap();
                println!("cargo:rustc-env=VALUE={value}");
            }
        "#,
        )
        .file(
            "generator/src/main.rs",
            r#"fn main(){ println!("{}",env!("VALUE")); }"#,
        )
        .file("first/other.h", "")
        .file("second/value.h", "one")
        .file("irrelevant", "")
        .build();
    p.cargo("generate-lockfile").run();
    p
}

#[cargo_test]
fn planned_script_rechecks_search_directories_in_a_retained_target() {
    if !supported() {
        return;
    }
    let p = generator();
    let run = |target: &str| {
        let mut cmd = virtual_cargo(&p, "run -v --frozen -Zbuild-cache");
        let pin = blake3::hash(b"header generator");
        cmd.arg(format!(
            "-Zbuild-cache-script=generator@closure-{pin}:first:second"
        ))
        .masquerade_as_nightly_cargo(&["virtual-paths", "build-cache", "build-cache-script"])
        .args(&[
            "--target-dir",
            target,
            "--config",
            "virtual-paths.snapshot=true",
        ])
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        );
        cmd
    };
    run("target/seed").with_stdout_data("one\n").run();
    let check = || run("target/retained");
    let planned = "[..]verified generator plan[..]";
    check()
        .with_stderr_contains(planned)
        .with_stdout_data("one\n")
        .run();
    p.change_file("irrelevant", "different");
    check()
        .with_stderr_contains(planned)
        .with_stdout_data("one\n")
        .run();
    p.change_file("first/value.h", "two");
    check().with_stdout_data("two\n").run();
    p.change_file("first/value.h", "new");
    check().with_stdout_data("new\n").run();
    std::fs::remove_file(p.root().join("first/value.h")).unwrap();
    check().with_stdout_data("one\n").run();
}

#[cargo_test]
fn trusted_script_covers_both_header_search_directories() {
    if !supported() {
        return;
    }
    let p = generator();
    let check = || {
        let mut cmd = virtual_cargo(
            &p,
            "run -v --frozen -Zbuild-cache -Zbuild-cache-script=generator:first:second",
        );
        cmd.masquerade_as_nightly_cargo(&["virtual-paths", "build-cache", "build-cache-script"])
           .args(&["--config","virtual-paths.snapshot=true"])
           .env("CARGO_LOG","cargo::shared_storage::build_cache=debug,cargo::shared_storage::build_cache::script=trace");
        cmd
    };
    let miss = "[..]script_hits=0 script_misses=1[..]";
    let hit = "[..]script_hits=1 script_misses=0[..]";
    check()
        .with_stderr_contains(miss)
        .with_stdout_data("one\n")
        .run();
    p.change_file("irrelevant", "different");
    p.cargo("clean").run();
    check()
        .with_stderr_contains(hit)
        .with_stdout_data("one\n")
        .run();
    p.change_file("first/value.h", "two");
    p.cargo("clean").run();
    check()
        .with_stderr_contains(miss)
        .with_stdout_data("two\n")
        .run();
    std::fs::remove_file(p.root().join("first/value.h")).unwrap();
    p.cargo("clean").run();
    check()
        .with_stderr_contains(hit)
        .with_stdout_data("one\n")
        .run();
    // Retain normalized output timestamps across addition, edit and removal.
    p.change_file("first/value.h", "new");
    check().with_stdout_data("new\n").run();
    p.change_file("first/value.h", "alt");
    check().with_stdout_data("alt\n").run();
    std::fs::remove_file(p.root().join("first/value.h")).unwrap();
    check().with_stdout_data("one\n").run();
}

#[cargo_test]
fn procedural_derive_keeps_unreported_negative_reads() {
    if !supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", "[package]\nname='consumer'\nversion='1.0.0'\nedition='2024'\n[workspace]\nmembers=['derive']\n[dependencies]\nprobe={path='derive'}")
        .file("src/lib.rs", "use probe::Probe; #[derive(Probe)] pub struct Value;")
        .file("derive/Cargo.toml", "[package]\nname='probe'\nversion='1.0.0'\nedition='2024'\n[lib]\nproc-macro=true")
        .file("derive/src/lib.rs", r#"
            extern crate proc_macro;
            use proc_macro::TokenStream;
            #[proc_macro_derive(Probe)]
            pub fn probe(_: TokenStream) -> TokenStream {
                let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
                if path.join("trigger").exists() {
                    "compile_error!(\"observed trigger\");".parse().unwrap()
                } else {
                    TokenStream::new()
                }
            }
        "#)
        .build();
    p.cargo("generate-lockfile").run();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check --lib --frozen -Zbuild-cache");
        cmd.args(&["--config", "virtual-paths.snapshot=true"])
            .env("CARGO_INCREMENTAL", "0");
        cmd
    };
    check().run();
    p.change_file("trigger", "present");
    check()
        .with_status(101)
        .with_stderr_contains("[ERROR] observed trigger")
        .run();
}

#[cargo_test]
fn clippy_config_in_compiler_namespace() {
    if !supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("settings/.keep", "")
        .build();
    let check = || {
        let mut cmd = virtual_cargo(&p, "check -v -Zbuild-cache");
        cmd.env(
            "RUSTC_WORKSPACE_WRAPPER",
            crate::utils::tools::wrapped_clippy_driver(),
        )
        .env("CLIPPY_CONF_DIR", "/cargo/source/settings");
        cmd
    };
    check().run();
    check().with_stderr_contains("[FRESH] foo [..]").run();
    p.change_file("settings/.clippy.toml", "");
    check().with_stderr_contains("[CHECKING] foo [..]").run();
    check().with_stderr_contains("[FRESH] foo [..]").run();
}
