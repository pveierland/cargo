//! A lookup inside the producer can name that exact checkout after relocation.

use super::*;

fn probe(name: &str, body: &str, expected: &str, hit: bool) -> Project {
    let script = format!(
        r#"
        let cwd = std::env::current_dir().unwrap();
        let first = cwd.parent().unwrap().join("first");
        {body}
        std::fs::write(out.join("value"), value).unwrap();
        "#
    );
    let p = worktree(name, &script, "");
    p.change_file(
        "src/main.rs",
        r#"fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/value"))); }"#,
    );
    let mut cmd = cargo(&p, "run");
    cmd.with_stdout_data(expected.to_owned());
    if hit {
        cmd.with_stderr_does_not_contain(RUN);
    } else {
        cmd.with_stderr_contains(RUN);
    }
    cmd.run();
    p
}

#[cargo_test]
fn absolute_read_of_the_original_checkout() {
    let script = r#"
        let value = std::fs::read_to_string(first.join("input"))
            .unwrap_or_else(|_| "missing".to_owned());
    "#;
    let original = probe("first", script, "42", false);
    probe("retained", script, "42", true);
    original.change_file("input", "43");
    probe("modified", script, "43", false);
    std::fs::remove_dir_all(original.root()).unwrap();
    probe("deleted", script, "missing", false);
}

#[cargo_test]
fn relative_read_survives_removing_the_original_checkout() {
    let script = r#"let value = std::fs::read_to_string("input").unwrap();"#;
    let original = probe("first", script, "42", false);
    std::fs::remove_dir_all(original.root()).unwrap();
    probe("second", script, "42", true);
}

#[cargo_test]
fn relative_listing_survives_removing_the_original_checkout() {
    relative_listing_after("", true);
}

#[cargo_test]
fn fork_before_a_relative_listing_requires_the_original_directory() {
    // The filter must observe the process split itself. Opening another
    // directory in either process would independently rule out reuse.
    relative_listing_after(
        r#"
        unsafe extern "C" {
            fn fork() -> i32;
            fn _exit(status: i32) -> !;
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        }
        // SAFETY: the child immediately calls the async-signal-safe _exit.
        let pid = unsafe { fork() };
        if pid == 0 {
            unsafe { _exit(0) }
        }
        assert!(pid > 0);
        let mut status = 0;
        loop {
            // SAFETY: status remains writable until waitpid returns.
            let result = unsafe { waitpid(pid, &mut status, 0) };
            if result == pid {
                break;
            }
            assert_eq!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::Interrupted);
        }
        assert_eq!(status, 0);
        "#,
        false,
    );
}

fn relative_listing_after(before: &str, hit_after_removal: bool) {
    let script = format!(
        r#"{before}
        let value = std::fs::read_dir("src").unwrap().count().to_string();
    "#
    );
    let original = probe("first", &script, "2", false);
    probe("retained", &script, "2", true);
    std::fs::remove_dir_all(original.root()).unwrap();
    probe("second", &script, "2", hit_after_removal);
}

#[cargo_test]
fn relative_and_absolute_listings_of_the_same_directory() {
    let script = r#"
        let absolute = std::fs::read_dir(first.join("src")).unwrap().count();
        let relative = std::fs::read_dir("src").unwrap().count();
        let value = format!("{absolute},{relative}");
    "#;
    let original = probe("first", script, "2,2", false);
    probe("retained", script, "2,2", true);
    original.change_file("src/extra", "");
    probe("second", script, "3,2", false);
}

#[cargo_test]
fn relative_listing_followed_by_a_temporary_link_to_the_original_directory() {
    let script = r#"
        let relative = std::fs::read_dir("src").unwrap().count();
        let link = out.join("alias");
        std::os::unix::fs::symlink(first.join("src"), &link).unwrap();
        let linked = std::fs::read_dir(&link).unwrap().count();
        std::fs::remove_file(&link).unwrap();
        let value = format!("{relative},{linked}");
    "#;
    let original = probe("first", script, "2,2", false);
    probe("retained", script, "2,2", true);
    original.change_file("src/extra", "");
    probe("second", script, "2,3", false);
}

#[cargo_test]
fn relative_and_absolute_reads_of_the_same_file() {
    // The two opens resolve to the same path in the producer only.
    for (name, reads, expected) in [
        ("relative-first", r#"["input", absolute]"#, "42,43"),
        ("absolute-first", r#"[absolute, "input"]"#, "43,42"),
    ] {
        let script = format!(
            r#"
            let path = first.join("input");
            let absolute = path.to_str().unwrap();
            let value = {reads}.map(|p| std::fs::read_to_string(p).unwrap()).join(",");
            "#
        );
        let original = probe(&format!("{name}/first"), &script, "42,42", false);
        probe(&format!("{name}/retained"), &script, "42,42", true);
        original.change_file("input", "43");
        probe(&format!("{name}/second"), &script, expected, false);
    }
}

#[cargo_test]
fn repeated_inspection_keeps_a_later_content_read() {
    let script = r#"
        let path = first.join("input");
        for _ in 0..3 {
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 2);
        }
        let value = std::fs::read_to_string(&path).unwrap();
    "#;
    let original = probe("first", script, "42", false);
    probe("retained", script, "42", true);
    // The file still has the same size, type and permissions.
    original.change_file("input", "43");
    probe("modified", script, "43", false);
}

#[cargo_test]
fn negative_metadata_in_the_original_checkout() {
    let script = r#"
        let value = std::fs::metadata(first.join("optional")).is_ok().to_string();
    "#;
    let original = probe("first", script, "false", false);
    probe("retained", script, "false", true);
    original.change_file("optional", "");
    probe("second", script, "true", false);
}

#[cargo_test]
fn moving_two_components_can_select_a_third_file() {
    let script = r#"let value = std::fs::read_to_string(first.join("input")).unwrap();"#;
    let original = probe("a/first", script, "42", false);
    // Both a/first/input and b/second/input still contain 42.
    original.change_file("../second/input", "42");
    original.change_file("../../b/first/input", "43");
    probe("b/second", script, "43", false);
}

#[cargo_test]
fn moving_two_components_keeps_the_original_parent() {
    let script = r#"
        let parent = cwd.parent().unwrap().with_file_name("a");
        let path = parent.join(cwd.file_name().unwrap()).join("input");
        let value = std::fs::read_to_string(path).unwrap();
    "#;
    let original = probe("a/first", script, "42", false);
    original.change_file("../second/input", "43");
    original.change_file("../../b/first/input", "42");
    probe("b/second", script, "43", false);
}

#[cargo_test]
fn moving_two_components_still_shares_when_every_name_matches() {
    let script = r#"let value = std::fs::read_to_string(first.join("input")).unwrap();"#;
    let original = probe("a/first", script, "42", false);
    original.change_file("../second/input", "42");
    original.change_file("../../b/first/input", "42");
    probe("b/second", script, "42", true);
}

#[cargo_test]
fn a_script_can_inspect_the_same_profile_directory_as_the_loader() {
    let script = r#"let value = first.join("target/debug/").is_dir().to_string();"#;
    let original = probe("first", script, "true", false);
    probe("retained", script, "true", true);
    std::fs::remove_dir_all(original.root().join("target")).unwrap();
    probe("second", script, "false", false);
}

#[cargo_test]
fn relative_read_after_changing_directory() {
    let script = r#"
        std::env::set_current_dir(first).unwrap();
        let value = std::fs::read_to_string("input").unwrap();
    "#;
    let original = probe("first", script, "42", false);
    original.change_file("input", "43");
    probe("second", script, "43", false);
}

#[cargo_test]
fn relative_read_through_a_directory_descriptor() {
    let script = r#"
        use std::os::fd::{AsRawFd, FromRawFd};
        unsafe extern "C" {
            fn openat(dirfd: i32, path: *const i8, flags: i32, ...) -> i32;
        }
        let dir = std::fs::File::open(first).unwrap();
        let fd = unsafe { openat(dir.as_raw_fd(), c"input".as_ptr(), 0) };
        assert!(fd >= 0);
        let value = std::io::read_to_string(unsafe { std::fs::File::from_raw_fd(fd) }).unwrap();
    "#;
    let original = probe("first", script, "42", false);
    original.change_file("input", "43");
    probe("second", script, "43", false);
}
