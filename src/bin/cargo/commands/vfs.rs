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
                "Capture the workspace and mapped inputs as a portable source graph",
            )
            .conflicts_with_all(["capture", "materialize", "map", "program", "replay"]),
        )
        .arg(
            flag(
                "bundle",
                "Pin host tools and bundle locked registry and Git sources",
            )
            .requires_all(["export", "include"]),
        )
        .group(clap::ArgGroup::new("bundle-action").args(["bundle", "replay"]))
        .arg(
            opt(
                "sdk",
                "Check a local tool or SDK by content without uploading it",
            )
            .value_name("NAME=PATH")
            .action(clap::ArgAction::Append)
            .requires("bundle-action"),
        )
        .arg(
            opt("replay", "Run a Cargo command from a verified source graph")
                .value_name("ID")
                .requires("program")
                .conflicts_with_all(["require-layout", "manifest-path"]),
        )
        .arg(
            opt(
                "vendor-from",
                "Seed a bundled dependency tree from a matching local directory",
            )
            .value_name("PATH")
            .value_parser(value_parser!(PathBuf))
            .requires("replay"),
        )
        .arg(
            flag(
                "reuse-check",
                "Reuse a verified silent check of a closed library graph when possible",
            )
            .requires("replay"),
        )
        .group(clap::ArgGroup::new("source").args(["capture", "export"]))
        .group(clap::ArgGroup::new("reviewed-source").args(["capture", "export", "derive"]))
        .arg(
            opt(
                "expect",
                "Require the reviewed ID before derivation or publication",
            )
            .value_name("ID")
            .requires("reviewed-source"),
        )
        .arg(
            opt(
                "inspect-graph",
                "Show the source and input IDs of a verified graph",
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
        .group(clap::ArgGroup::new("review").args(["preview", "inspect"]))
        .arg(
            opt(
                "changes-from",
                "Compare the reviewed tree with a baseline snapshot",
            )
            .value_name("ID")
            .requires("review"),
        )
        .arg(
            opt(
                "derive",
                "Apply disjoint updates to a directory snapshot and print the new ID",
            )
            .value_name("ID")
            .conflicts_with_all([
                "source",
                "review",
                "inspect-graph",
                "materialize",
                "replay",
                "program",
                "map",
                "manifest-path",
            ]),
        )
        .arg(
            opt("put", "Replace a file or subtree with an existing snapshot")
                .value_name("PATH=ID")
                .action(clap::ArgAction::Append)
                .value_parser(value_parser!(OsString))
                .requires("derive"),
        )
        .arg(
            opt("remove", "Omit a file or subtree from the new generation")
                .value_name("PATH")
                .action(clap::ArgAction::Append)
                .value_parser(value_parser!(PathBuf))
                .requires("derive"),
        )
        .group(clap::ArgGroup::new("selectable").args(["preview", "capture", "export"]))
        .arg(
            opt(
                "include",
                "Capture this relative file or subtree and its ancestors",
            )
            .value_name("PATH")
            .value_parser(value_parser!(PathBuf))
            .action(clap::ArgAction::Append)
            .requires("selectable"),
        )
        .arg(
            flag(
                "library-inputs",
                "Select only the locked workspace inputs for plain Rust library checks",
            )
            .requires("selectable")
            .conflicts_with("include"),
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
        .group(clap::ArgGroup::new("directory-source").args(["preview", "capture"]))
        .arg(
            flag(
                "directory-objects",
                "Store a directory as content-addressed directory pages",
            )
            .requires("directory-source"),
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
            opt(
                "map",
                "Print source mappings or inspect runtime paths in an executable",
            )
            .value_parser(["gdb", "lldb", "llvm-cov", "json", "runtime"])
            .conflicts_with_all(["capture", "materialize", "program"]),
        )
        .arg(
            opt(
                "artifact",
                "Choose the virtual executable for a JSON map or runtime inspection",
            )
            .value_name("PATH")
            .requires("map")
            .value_parser(value_parser!(PathBuf)),
        )
        .arg(
            opt(
                "require-map",
                "Check a saved artifact map before running this executable",
            )
            .value_name("FILE")
            .requires("program")
            .value_parser(value_parser!(PathBuf))
            .conflicts_with_all(["replay", "writable", "session"]),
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
    let include = args
        .get_many::<PathBuf>("include")
        .into_iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    let selection = if args.flag("library-inputs") {
        cargo::context::VirtualSelection::LibraryChecks
    } else {
        cargo::context::VirtualSelection::Include(&include)
    };
    let sdks = args
        .get_many::<String>("sdk")
        .into_iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    let expected = args.get_one::<String>("expect").map(String::as_str);
    let from = args.get_one::<String>("changes-from").map(String::as_str);
    if let Some(id) = args.get_one::<String>("derive") {
        let put = args
            .get_many::<OsString>("put")
            .into_iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        let remove = args
            .get_many::<PathBuf>("remove")
            .into_iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        let updated = gctx.derive_virtual_input(id, &put, &remove, expected)?;
        cargo::drop_println!(gctx, "{updated}");
    } else if let Some(id) = args.get_one::<String>("inspect-graph") {
        let info = gctx.inspect_virtual_graph(id)?;
        cargo::drop_println!(gctx, "{info}");
    } else if let Some(path) = args.get_one::<PathBuf>("preview") {
        let info =
            gctx.preview_virtual_input(path, selection, from, args.flag("directory-objects"))?;
        cargo::drop_println!(gctx, "{info}");
    } else if let Some(id) = args.get_one::<String>("inspect") {
        let info = gctx.inspect_virtual_input(id, from)?;
        cargo::drop_println!(gctx, "{info}");
    } else if args.flag("export") {
        let id = gctx.export_virtual_graph(
            &args.root_manifest(gctx)?,
            args.flag("publish"),
            expected,
            selection,
            args.flag("bundle").then_some(&sdks),
        )?;
        cargo::drop_println!(gctx, "{id}");
    } else if let Some(path) = args.get_one::<PathBuf>("capture") {
        let id = gctx.capture_virtual_input(
            path,
            args.flag("publish"),
            args.flag("stream"),
            args.flag("directory-objects"),
            expected,
            selection,
        )?;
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
            return Ok(gctx.replay_virtual_graph(
                id,
                &program,
                args.flag("reuse-check"),
                &sdks,
                args.get_one::<PathBuf>("vendor-from").map(PathBuf::as_path),
            )?);
        }
        let expected = args
            .get_one::<PathBuf>("require-layout")
            .map(PathBuf::as_path);
        if let Some(tool) = args.get_one::<String>("map") {
            if tool == "runtime" {
                let path = args
                    .get_one::<PathBuf>("artifact")
                    .ok_or_else(|| anyhow::anyhow!("--map runtime requires --artifact PATH"))?;
                let report = gctx.virtual_runtime_paths(path)?;
                cargo::drop_println!(gctx, "{report}");
                return Ok(());
            }
            if let Some(path) = args.get_one::<PathBuf>("artifact") {
                if tool != "json" {
                    return Err(
                        anyhow::anyhow!("--artifact requires --map json or --map runtime").into(),
                    );
                }
                let map = gctx.virtual_artifact_map(path)?;
                cargo::drop_println!(gctx, "{map}");
                return Ok(());
            }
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
                            .any(|p| p.to_str().is_none_or(|s| s.contains([',', '\n', '\r'])))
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
                args.get_one::<PathBuf>("require-map").map(PathBuf::as_path),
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
