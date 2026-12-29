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
from pathlib import Path

import suite

HERE = Path(__file__).resolve().parent


def output(*cmd):
    return subprocess.check_output(cmd, text=True).strip()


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
        if row.get("output") != baseline["output"]:
            if "reason" in row:
                row["prior_failure"] = row["reason"]
            row.update(status="invalid", reason="output differs from Cargo", samples={})


def run(args, inputs):
    probe_namespace(args, inputs)
    job = metadata(args, inputs)
    selected = suite.tools(args.tier, args.project)
    count = args.rounds or suite.rounds(args.tier, args.project, args.case)
    args.output.mkdir(parents=True, exist_ok=True)
    path = args.output / f"{args.project}-{args.case}.json"
    for i in range(count):
        rows = []
        # Rotate the starting tool. Spread the replay controls across slots.
        shift = (i * (2 if args.case == "repeat" else 1)) % len(selected)
        order = selected[shift:] + selected[:shift]
        for tool in order:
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
            subprocess.run(
                [os.environ["BENCH_ENV"], "python3", HERE / "prepare.py", args.project],
                cwd=temp,
                env={"PATH": "", "LANG": "C.UTF-8"},
                check=True,
            )
        run(args, args.input.resolve() if args.input else Path(temp))
