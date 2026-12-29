"""Run one matrix cell. Keep all tools for a given comparison on one host."""

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

import suite

HERE = Path(__file__).resolve().parent


def output(*cmd):
    return subprocess.check_output(cmd, text=True).strip()


def prepare_inputs(directory, project, case):
    subprocess.run(
        [os.environ["BENCH_ENV"], "python3", HERE / "prepare.py", project, case],
        cwd=directory,
        env={"PATH": "", "LANG": "C.UTF-8"},
        check=True,
    )


def verify_reuse_inputs(inputs, project):
    source = inputs / "source"
    git = ["git", "--no-optional-locks", "-C", source]
    if output(*git, "status", "--porcelain"):
        raise ValueError("prepared benchmark source has local changes")
    if project == "regex-client":
        if set(output(*git, "ls-files").splitlines()) != set(suite.CLIENT_FILES):
            raise ValueError("wrong regex client files")
        revision = suite.client_revision(source)
    else:
        revision = output(*git, "rev-parse", "HEAD")
    if revision != suite.PROJECTS[project].revision:
        raise ValueError(f"wrong prepared source revision for {project}")
    return verify_archives(inputs)


def verify_archives(inputs):
    """Reject incomplete offline inputs before timing either command order."""
    registry = inputs / "cargo/registry"
    archives = {p.name: p for p in (registry / "cache").glob("*/*.crate")}
    packages = tomllib.loads((inputs / "source/Cargo.lock").read_text())["package"]
    count = 0
    for package in packages:
        if "checksum" not in package:
            continue
        name = f"{package['name']}-{package['version']}"
        path = archives.get(name + ".crate")
        if not path or not (registry / "src" / path.parent.name / name / ".cargo-ok").is_file():
            raise ValueError(f"missing {name}, prepare dependencies for all targets")
        with path.open("rb") as file:
            if hashlib.file_digest(file, "sha256").hexdigest() != package["checksum"]:
                raise ValueError(f"incorrect checksum for {name}")
        count += 1
    return count


def service_command(args, root, inputs, *command):
    """Run the same unprivileged worker under the user or system manager."""
    if args.system:
        manager = [
            "sudo",
            "-n",
            "systemd-run",
            f"--uid={os.getuid()}",
            f"--gid={os.getgid()}",
        ]
    else:
        manager = ["systemd-run", "--user"]

    # Each trial owns a minimal root with short, stable paths for Unix sockets.
    # Pre-create mount points as the caller, even with the system manager.
    mounts = {"suite": HERE, "input": inputs, "tools": args.tools}
    for name in (
        "work",
        "tmp",
        "bin",
        "usr/bin",
        "nix/store",
        "proc",
        "sys",
        "dev",
        "etc",
        "run",
        "var",
        "root",
        *mounts,
    ):
        (root / name).mkdir(parents=True)
    (root / "bin/sh").symlink_to(shutil.which("bash"))
    (root / "usr/bin/env").symlink_to(shutil.which("env"))
    return [
        *manager,
        "--quiet",
        "--collect",
        "--wait",
        "--pipe",
        "--property=RuntimeMaxSec=30min",
        "--property=TimeoutStopSec=5s",
        "--property=KillMode=control-group",
        f"--property=CPUQuota={args.jobs * 100}%",
        "--property=PrivateNetwork=yes",
        "--property=PrivateDevices=yes",
        "--property=NoNewPrivileges=yes",
        "--property=ProtectSystem=strict",
        f"--property=RootDirectory={root}",
        "--property=ReadWritePaths=+/work +/tmp",
        # Bubblewrap needs writable uid_map and gid_map in its new user namespace.
        "--property=MountAPIVFS=yes",
        "--property=BindReadOnlyPaths=/nix/store /sys",
        *(
            f"--property=BindReadOnlyPaths={src}:/{name}"
            for name, src in mounts.items()
        ),
        "--working-directory=/work",
        "/usr/bin/env",
        "-i",
        "PATH=",
        "LANG=C.UTF-8",
        f"CARGO_BUILD_JOBS={args.jobs}",
        os.environ["BENCH_ENV"],
        *command,
    ]


def probe_namespace(args, inputs):
    """Exercise the pinned bwrap under trial restrictions before timing any tools."""
    with tempfile.TemporaryDirectory() as root:
        command = service_command(
            args,
            Path(root),
            inputs,
            "bwrap",
            "--unshare-user",
            "--unshare-pid",
            "--ro-bind",
            "/nix/store",
            "/nix/store",
            "--proc",
            "/proc",
            "--ro-bind",
            "/work",
            "/cargo/source",
            "--chdir",
            "/cargo/source",
            "--",
            "true",
        )
        if subprocess.run(command, check=False).returncode:
            sys.exit(
                "Cannot enter user, PID and mount namespaces in the benchmark service"
            )


def measure(args, inputs, tool):
    with tempfile.TemporaryDirectory() as root:
        command = service_command(
            args,
            Path(root),
            inputs,
            "python3",
            "/suite/worker.py",
            args.project,
            args.case,
            tool,
        )
        # systemd enforces the deadline and reaps even detached cache services.
        result = subprocess.run(command, check=False, stdout=subprocess.PIPE, text=True)
        if result.returncode:
            return {
                "status": "error",
                "reason": f"trial service exited with status {result.returncode}",
                "samples": {},
            }
        return json.loads(result.stdout)


def metadata(args, inputs):
    project = suite.PROJECTS[args.project]
    cpu = next(
        s.split(":", 1)[1].strip()
        for s in Path("/proc/cpuinfo").read_text().splitlines()
        if s.startswith("model name")
    )
    return {
        "tier": args.tier,
        "project": args.project,
        "case": args.case,
        "sha": os.getenv("GITHUB_SHA", "local"),
        "run": os.getenv("GITHUB_RUN_ID", "0"),
        "repo": project.repo,
        "revision": project.revision,
        "lock": hashlib.sha256((inputs / "source/Cargo.lock").read_bytes()).hexdigest(),
        **(
            {"all_target_archives": verify_reuse_inputs(inputs, args.project)}
            if args.case in suite.REUSE
            else {}
        ),
        "cpu": cpu,
        "jobs": args.jobs,
        "kernel": platform.release(),
        "filesystem": output("stat", "-f", "-c", "%T", inputs),
        "environment": str(Path(os.environ["BENCH_ENV"]).parents[1]),
        "rustc": output("rustc", "-vV"),
        "versions": {
            "cargo": output(args.tools / "upstream/cargo", "-V"),
            "fork": output(args.tools / "fork/cargo", "-V"),
            "casita": (args.tools / "provider/revision").read_text().strip(),
            "bwrap": output("bwrap", "--version"),
            **{
                p.parent.name: p.read_text().strip()
                for p in args.tools.glob("*/version")
            },
        },
        "rows": [],
    }


def compare(rows):
    """Compare observable outputs within each round even when Cargo ran last."""
    baseline = next(row for row in rows if row["tool"] == "cargo")
    # Check and repeat have no executable output. A later diagnostic or
    # probe failure can leave a usable digest on either side of a comparison.
    if "output" not in baseline:
        return
    for row in rows:
        if row["status"] != "ok" and "output" not in row:
            continue
        if row.get("output") != baseline["output"] or (
            row["status"] == "ok" and row.get("test_inventory") != baseline.get("test_inventory")
        ):
            if "reason" in row:
                row["prior_failure"] = row["reason"]
            row.update(status="invalid", reason="output differs from Cargo", samples={})


def trial_order(selected, case, i, count):
    if case in suite.REUSE:
        # Spread the short series across the field. Reverse the order for
        # the reciprocal sequence so each tool gets opposite positions.
        slots = min(count, len(selected))
        shift = (i % slots) * len(selected) // slots
        order = selected[shift:] + selected[:shift]
        return order[::-1] if case == "check-build" else order
    # Preserve the historical rotations, including the replay controls.
    shift = (i * (2 if case == "repeat" else 1)) % len(selected)
    return selected[shift:] + selected[:shift]


def run(args, inputs):
    probe_namespace(args, inputs)
    job = metadata(args, inputs)
    selected = suite.tools(args.tier, args.project, args.case)
    count = args.rounds or suite.rounds(args.tier, args.project, args.case)
    args.output.mkdir(parents=True, exist_ok=True)
    path = args.output / f"{args.project}-{args.case}.json"
    for i in range(count):
        rows = []
        for tool in trial_order(selected, args.case, i, count):
            print(f"{args.project} {args.case} / round {i + 1} / {tool}", flush=True)
            row = measure(args, inputs, tool)
            rows.append(dict(row, tool=tool, round=i + 1))
        compare(rows)
        for row in rows:
            print(
                f"{args.project} {args.case} / round {i + 1} / {row['tool']}",
                row["status"],
                row.get("reason", ""),
                flush=True,
            )
        job["rows"].extend(rows)
        path.write_text(json.dumps(job, allow_nan=False, indent=2) + "\n")
    if any(
        row["status"] != "ok" and row["tool"] in suite.CORE + suite.REPLAY
        for row in job["rows"]
    ):
        sys.exit("Core trial failed, see the raw artifact")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tier", choices=("quick", "weekly"))
    parser.add_argument("project", choices=suite.PROJECTS)
    parser.add_argument("case")
    parser.add_argument("--tools", type=Path, default=Path("tools"))
    parser.add_argument("--output", type=Path, default=Path("samples"))
    parser.add_argument(
        "--system",
        action="store_true",
        help="Use sudo -n to start an unprivileged system service instead of a user service",
    )
    parser.add_argument("--jobs", type=int, default=len(os.sched_getaffinity(0)))
    parser.add_argument("--rounds", type=int, help="Override for local smoke tests")
    parser.add_argument(
        "--input", type=Path, help="Reuse a prepared directory for local tests"
    )
    args = parser.parse_args()
    if args.case not in suite.cases(args.tier, args.project):
        parser.error("case not available for this tier and project")
    if "BENCH_ENV" not in os.environ:
        parser.error("run through the Nix benchmark-env launcher (see README.md)")
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    args.tools = args.tools.resolve()
    with tempfile.TemporaryDirectory() as temp:
        if not args.input:
            prepare_inputs(temp, args.project, args.case)
        run(args, args.input.resolve() if args.input else Path(temp))
