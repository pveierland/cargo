//! Launch Cargo with its build cache and a private Casita repository.
//! Compile this file directly with rustc in both packaging environments.

use std::env;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

fn main() -> ExitCode {
    let mut cargo = Command::new(env!("LAUNCHER_CARGO"));
    configure(&mut cargo);
    let error = cargo.args(env::args_os().skip(1)).exec();
    eprintln!("error: could not execute Cargo: {error}");
    ExitCode::FAILURE
}

fn default(cargo: &mut Command, name: &str, value: &str) {
    if env::var_os(name).is_none() {
        cargo.env(name, value);
    }
}

fn configure(cargo: &mut Command) {
    default(cargo, "CARGO_UNSTABLE_BUILD_CACHE", "true");
    cargo.env("__CARGO_CASITA_OBSERVE_LINKS", "1");
    // An explicit destination wins. With no other destination, an empty
    // provider selects the local storage in the Cargo home.
    if env::var_os("CARGO_STORAGE_DIR").is_some() || env::var_os("CARGO_STORAGE_ENDPOINT").is_some()
    {
        return;
    }
    if let Some(provider) = env::var_os("CARGO_STORAGE_PROVIDER") {
        if provider.is_empty() {
            cargo.env_remove("CARGO_STORAGE_PROVIDER");
        }
        return;
    }

    let mut state = env::var_os("XDG_STATE_HOME")
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| {
            let mut home = env::var_os("HOME").unwrap_or_default();
            home.push("/.local/state");
            home
        });
    state.push("/cargo-casita");
    // The path becomes part of a quoted TOML string.
    let Some(state) = state.to_str().filter(|path| {
        path.starts_with('/')
            && !path.contains(['"', '\\'])
            && !path.chars().any(char::is_control)
            && prepare(path)
    }) else {
        eprintln!(
            "warning: building without Casita because its directory is not usable: {}",
            state.to_string_lossy()
        );
        return;
    };
    cargo.env("CARGO_STORAGE_PROVIDER", "casita");
    cargo.env(
        "CARGO_STORAGE_PROVIDERS_CASITA_ENDPOINT",
        format!("{state}/socket/cargo.sock"),
    );
    default(cargo, "CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "10000");
    default(cargo, "CARGO_STORAGE_REQUEST_TIMEOUT_MS", "5000");
    let provider = env!("LAUNCHER_PROVIDER");
    cargo.arg("--config").arg(format!(
        r#"storage.providers.casita.command = ["{provider}", "--repository", "{state}/repository", "--max-timeout-ms", "5000"]"#
    ));
}

fn prepare(state: &str) -> bool {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: Linux geteuid has no arguments and always returns a uid_t.
    let uid = unsafe { geteuid() };
    let root = Path::new(state);
    let dirs = [
        root.to_owned(),
        root.join("repository"),
        root.join("socket"),
    ];
    // Never repair a symlink target or a directory owned by somebody
    // else. Consult the parent before inspecting either child.
    let private = || {
        let mut ready = true;
        for dir in &dirs {
            match dir.symlink_metadata() {
                Ok(m) if m.is_dir() && m.uid() == uid => ready &= m.mode() & 0o777 == 0o700,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => ready = false,
                _ => return None,
            }
        }
        Some(ready)
    };
    match private() {
        Some(true) => true,
        None => false,
        Some(false) => {
            Command::new(env!("LAUNCHER_INSTALL"))
                .args(["-d", "-m", "700"])
                .args(&dirs)
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
                && private() == Some(true)
        }
    }
}
