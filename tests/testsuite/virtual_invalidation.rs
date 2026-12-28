//! Compare local freshness and shared reuse against changes to reachable inputs.

use crate::prelude::*;
use crate::virtual_paths::{supported, virtual_cargo};
use cargo_test_support::project;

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
