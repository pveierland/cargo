//! Inspect and use an opt-in build layout without scheduling a compilation.
use crate::command_prelude::*;
use std::ffi::OsString;
use std::path::PathBuf;

pub fn cli() -> Command {
    subcommand("vfs")
        .about("Inspect a virtual build layout or transfer a snapshot (unstable)")
        .hide(true)
        .arg_manifest_path()
        .arg(
            flag(
                "export",
                "Capture the workspace and sibling inputs as a portable source graph",
            )
            .conflicts_with_all(["capture", "materialize", "map", "program", "replay"]),
        )
        .arg(
            opt("replay", "Run a Cargo command from a verified source graph")
                .value_name("ID")
                .requires("program")
                .conflicts_with_all(["require-layout", "manifest-path"]),
        )
        .group(clap::ArgGroup::new("source").args(["capture", "export"]))
        .arg(
            opt(
                "expect",
                "Require the reviewed snapshot or source graph ID before publication",
            )
            .value_name("ID")
            .requires("source"),
        )
        .arg(
            opt(
                "inspect-graph",
                "Show the source and sibling IDs of a verified graph",
            )
            .value_name("ID")
            .conflicts_with_all([
                "source",
                "preview",
                "inspect",
                "materialize",
                "replay",
                "program",
                "map",
                "manifest-path",
            ]),
        )
        .arg_target_dir()
        .arg(
            opt(
                "preview",
                "Preview the files and byte counts of an explicit capture",
            )
            .value_name("PATH")
            .value_parser(value_parser!(PathBuf))
            .conflicts_with_all([
                "source",
                "publish",
                "inspect",
                "materialize",
                "replay",
                "program",
                "map",
                "manifest-path",
            ]),
        )
        .arg(
            opt(
                "inspect",
                "Read the manifest without downloading file contents",
            )
            .value_name("ID")
            .conflicts_with_all([
                "source",
                "publish",
                "materialize",
                "replay",
                "program",
                "map",
                "manifest-path",
            ]),
        )
        .arg(
            opt(
                "subtree",
                "Restore only a selected file or closed directory",
            )
            .value_name("PATH")
            .value_parser(value_parser!(PathBuf))
            .requires("materialize"),
        )
        .arg(
            opt(
                "capture",
                "Capture a file or directory and print its content ID",
            )
            .value_name("PATH")
            .value_parser(value_parser!(PathBuf)),
        )
        .arg(flag("stream", "Stage large files while hashing a cold capture").requires("capture"))
        .arg(
            flag(
                "publish",
                "Also publish this snapshot to the configured provider",
            )
            .requires("source"),
        )
        .arg(
            opt("materialize", "Reconstruct a snapshot by content ID")
                .value_name("ID")
                .requires("output")
                .conflicts_with("capture"),
        )
        .arg(
            opt("output", "Destination for a restored input")
                .value_name("PATH")
                .value_parser(value_parser!(PathBuf))
                .requires("materialize"),
        )
        .arg(
            flag(
                "writable",
                "Run a program with a disposable writable layer over the source snapshot",
            )
            .requires("program")
            .conflicts_with_all(["session", "replay"]),
        )
        .arg(
            flag(
                "session",
                "Enable this layout for Cargo commands run by the program",
            )
            .requires("program")
            .conflicts_with("replay"),
        )
        .arg(
            opt("map", "Print source mappings for an external tool")
                .value_parser(["gdb", "lldb", "llvm-cov", "json"])
                .conflicts_with_all(["capture", "materialize", "program"]),
        )
        .arg(
            opt("require-layout", "Check the saved layout before launching")
                .value_name("FILE")
                .value_parser(value_parser!(PathBuf))
                .requires("program"),
        )
        .arg(
            Arg::new("program")
                .last(true)
                .num_args(1..)
                .value_name("PROGRAM [ARGS]...")
                .value_parser(value_parser!(OsString))
                .conflicts_with_all(["capture", "materialize"]),
        )
}

#[cfg(target_os = "linux")]
pub fn exec(gctx: &mut GlobalContext, args: &ArgMatches) -> CliResult {
    if !gctx.cli_unstable().virtual_paths {
        return Err(anyhow::anyhow!("cargo vfs requires -Zvirtual-paths").into());
    }
    let expected = args.get_one::<String>("expect").map(String::as_str);
    if let Some(id) = args.get_one::<String>("inspect-graph") {
        let info = gctx.inspect_virtual_graph(id)?;
        cargo::drop_println!(gctx, "{info}");
    } else if let Some(path) = args.get_one::<PathBuf>("preview") {
        let info = gctx.preview_virtual_input(path)?;
        cargo::drop_println!(gctx, "{info}");
    } else if let Some(id) = args.get_one::<String>("inspect") {
        let info = gctx.inspect_virtual_input(id)?;
        cargo::drop_println!(gctx, "{info}");
    } else if args.flag("export") {
        let id =
            gctx.export_virtual_graph(&args.root_manifest(gctx)?, args.flag("publish"), expected)?;
        cargo::drop_println!(gctx, "{id}");
    } else if let Some(path) = args.get_one::<PathBuf>("capture") {
        let id =
            gctx.capture_virtual_input(path, args.flag("publish"), args.flag("stream"), expected)?;
        cargo::drop_println!(gctx, "{id}");
    } else if let Some(id) = args.get_one::<String>("materialize") {
        gctx.restore_virtual_input(
            id,
            args.get_one::<PathBuf>("output").unwrap(),
            args.get_one::<PathBuf>("subtree").map(PathBuf::as_path),
        )?;
    } else {
        let program = args
            .get_many::<OsString>("program")
            .into_iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(id) = args.get_one::<String>("replay") {
            return Ok(gctx.replay_virtual_graph(id, &program)?);
        }
        let expected = args
            .get_one::<PathBuf>("require-layout")
            .map(PathBuf::as_path);
        if let Some(tool) = args.get_one::<String>("map") {
            if tool == "json" {
                let map = gctx.virtual_source_mappings()?.collect::<Vec<_>>();
                cargo::drop_println!(
                    gctx,
                    "{}",
                    serde_json::to_string_pretty(&map).map_err(anyhow::Error::from)?
                );
                return Ok(());
            }
            for (from, to) in gctx.virtual_source_mappings()? {
                let quote = |path: &std::path::Path| -> anyhow::Result<String> {
                    let text = path
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 debugger path"))?;
                    anyhow::ensure!(
                        !text.contains(char::is_control) && !text.contains('`'),
                        "invalid debugger path"
                    );
                    Ok(format!(
                        "\"{}\"",
                        text.replace('\\', "\\\\").replace('"', "\\\"")
                    ))
                };
                let line = match tool.as_str() {
                    "gdb" => format!("set substitute-path {} {}", quote(from)?, quote(to)?),
                    "lldb" => format!(
                        "settings append target.source-map {} {}",
                        quote(from)?,
                        quote(to)?
                    ),
                    "llvm-cov" => {
                        if [from, to]
                            .iter()
                            .any(|p| p.to_string_lossy().contains([',', '\n', '\r']))
                        {
                            return Err(anyhow::anyhow!("invalid coverage path").into());
                        }
                        format!("-path-equivalence={},{}", from.display(), to.display())
                    }
                    _ => unreachable!(),
                };
                cargo::drop_println!(gctx, "{line}");
            }
        } else {
            gctx.use_virtual_layout(
                &program,
                expected,
                args.flag("session"),
                args.flag("writable"),
            )?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn exec(_: &mut GlobalContext, _: &ArgMatches) -> CliResult {
    Err(anyhow::anyhow!("cargo vfs requires Linux mount namespaces").into())
}
