"""Fetch one pinned project and all dependencies before disabling networking."""

import hashlib
import os
import runpy
import shutil
import subprocess
import sys
from pathlib import Path

from fixtures import FIXTURES
from suite import CLIENT_FILES, PROJECTS, REGEX_CLIENT, REUSE


def run(*command):
    subprocess.run(command, check=True, cwd="source")


def fetch_dependencies(case):
    # Some tools resolve the entire lockfile even for a single host binary.
    # Keep the original matrix's Linux-only inputs stable for historical runs.
    target = () if case in REUSE else ("--target", "x86_64-unknown-linux-gnu")
    run("cargo", "fetch", "-q", "--locked", *target)


def prepare(name, case):
    project = PROJECTS[name]
    os.environ.update(
        HOME=str(Path.cwd()),
        CARGO_HOME=str(Path.cwd() / "cargo"),
        HELIX_DISABLE_AUTO_GRAMMAR_BUILD="1",
    )
    Path("source").mkdir()
    run("git", "init", "-q")
    if name in FIXTURES:
        FIXTURES[name](Path("source"))
        run("cargo", "generate-lockfile", "--offline")
    elif name == "regex-client":
        for path in CLIENT_FILES:
            dest = Path("source") / path
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(REGEX_CLIENT / path, dest)
    elif name == "worktree-stress":
        url = f"https://raw.githubusercontent.com/{project.repo}/{project.revision}/bench/bench.py"
        subprocess.run(
            ["curl", "-fsSL", "--retry", "3", url, "-o", "forge.py"], check=True
        )
        digest = hashlib.sha256(Path("forge.py").read_bytes()).hexdigest()
        if digest != "b813920e4a3992fc5a27f8a92389b69df7de8322cf5e1f48ce12da035c901f9a":
            raise ValueError("Forge fixture generator changed")
        runpy.run_path("forge.py")["prepare_worktree_stress_workspace"](Path("source"))
        shutil.copyfile(Path(__file__).with_name("stress.lock"), "source/Cargo.lock")
    if name in FIXTURES or name in ("worktree-stress", "regex-client"):
        run("git", "add", "-f", ".")
        run(
            "git",
            "-c",
            "user.name=Benchmark",
            "-c",
            "user.email=bench@example.org",
            "commit",
            "-qm",
            f"Benchmark fixture {name}",
        )
    else:
        run(
            "git",
            "fetch",
            "-q",
            "--depth=1",
            f"https://github.com/{project.repo}.git",
            project.revision,
        )
        run("git", "checkout", "-q", "--detach", "FETCH_HEAD")
    fetch_dependencies(case)


if __name__ == "__main__":
    prepare(sys.argv[1], sys.argv[2])
