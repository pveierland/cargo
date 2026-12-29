"""One network-isolated systemd service per tool, round, project and sequence."""

import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from suite import CASITA, LARGE, PROJECTS, REPEATS, REPLAY

ROOT = Path("/work")
HOME = ROOT / "home"
TOOLS = Path("/tools")
INPUT = Path("/input")


class InvalidResult(Exception):
    """The command succeeded but the output did not reflect the source."""


def configure(tool):
    """Keep the registry, compiler and environment constant across a sequence."""
    cargo_home = HOME / ".cargo"
    cargo_home.mkdir(parents=True)
    for name in ("git", "registry"):
        if (INPUT / "cargo" / name).exists():
            (cargo_home / name).symlink_to(INPUT / "cargo" / name)
    os.environ.update(
        HOME=str(HOME),
        CARGO_HOME=str(cargo_home),
        CARGO_TERM_COLOR="never",
        PATH=f"{TOOLS}/upstream:{os.environ['PATH']}",
        HELIX_DISABLE_AUTO_GRAMMAR_BUILD="1",
        XDG_CACHE_HOME=str(HOME / "cache"),
        XDG_STATE_HOME=str(HOME / "state"),
    )
    cargo = TOOLS / "upstream/cargo"
    if tool in CASITA:
        os.environ["CARGO_PROFILE_DEV_TRIM_PATHS"] = "all"
        return TOOLS / "cargo-casita"
    if tool in REPLAY:
        # Only a plain local check is eligible for command receipts. Keep
        # the same service CPU quota and environment for both replay arms.
        del os.environ["CARGO_BUILD_JOBS"], os.environ["CARGO_TERM_COLOR"]
        os.environ["CARGO_LOG"] = "cargo::context::virtual_paths::proof=debug"
        return TOOLS / "fork/cargo"
    if tool in ("kache", "trucker", "sccache"):
        (wrapper,) = (TOOLS / tool).rglob(tool)
        os.environ["RUSTC_WRAPPER"] = str(wrapper)
    if tool in ("mbx", "mitts"):
        return TOOLS / tool / tool
    if tool in ("whizzler", "forge"):
        # The release layout doubles as the installation. No installers in timed runs.
        root = HOME / tool
        root.mkdir(mode=0o700)
        for item in ("bin", "backend", "manifest.json"):
            (root / item).symlink_to(TOOLS / tool / item)
        if tool == "forge":
            os.environ.update(
                FORGE_HOME=str(root),
                FORGE_CARGO=str(cargo),
                FORGE_RUSTC=shutil.which("rustc"),
                FORGE_OFFLINE="1",
                FORGE_NO_LLVM_FALLBACK="1",
                FORGE_BACKEND=str(
                    root / "backend/nightly-2026-11-13/librustc_codegen_forge.so"
                ),
            )
        else:
            os.environ.update(
                WHIZZLER_HOME=str(root),
                WHIZZLER_PIN_CARGO=str(cargo),
                WHIZZLER_PIN_RUSTC=shutil.which("rustc"),
                WHIZZLER_STRICT="1",
            )
        return root / "bin" / tool
    return cargo


def trial_cgroup():
    # A service shares the host's cgroup mount. Never charge the entire host.
    membership = Path("/proc/self/cgroup").read_text().splitlines()
    path = next(
        (line.removeprefix("0::/") for line in membership if line.startswith("0::/")),
        "",
    )
    group = Path("/sys/fs/cgroup") / path
    if not group.name.endswith(".service"):
        raise RuntimeError("worker must run in a dedicated systemd service")
    quota, period = (group / "cpu.max").read_text().split()
    jobs = int(os.environ["CARGO_BUILD_JOBS"])
    if quota == "max" or int(quota) != int(period) * jobs:
        raise RuntimeError("trial CPU quota was not applied")
    if any(name != "lo" for _, name in socket.if_nameindex()):
        raise RuntimeError("trial network was not isolated")
    return group


def cpu_seconds(group):
    # cgroup v2 includes detached compiler and cache services, unlike RUSAGE_CHILDREN.
    counters = dict(
        line.split() for line in (group / "cpu.stat").read_text().splitlines()
    )
    return int(counters["usage_usec"]) / 1e6


def checked(command, cwd, *, env=None):
    result = subprocess.run(
        command,
        check=False,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
    )
    if result.returncode:
        print(result.stdout[-3000:], file=sys.stderr)
        raise subprocess.CalledProcessError(result.returncode, command)
    return result.stdout


class Trial:
    def __init__(self, name, case, tool):
        self.name, self.case, self.tool = name, case, tool
        self.cgroup = trial_cgroup()
        self.project = PROJECTS[name]
        if name in LARGE:
            os.environ["CARGO_PROFILE_DEV_DEBUG"] = "0"
        self.cargo = [str(configure(tool))]
        if tool in ("virtual", *REPLAY):
            self.cargo.append("-Zvirtual-paths")
        self.command = [*self.cargo, *self.project.command(case)]
        # Graph replay always supplies --locked itself. --frozen would
        # disable the local storage provider on the live Casita arms.
        if tool not in REPLAY:
            self.command.append("--locked")
        self.repo = ROOT / "repo"
        checked(
            [
                "git",
                "clone",
                "-q",
                "--shared",
                "--no-checkout",
                INPUT / "source",
                "repo",
            ],
            ROOT,
        )
        self.samples = {}
        self.result = {"samples": self.samples}
        self.original = (INPUT / "source" / self.project.source).read_bytes()

    def export(self, tree):
        # Both controls use the same closed graph. Report the one-off setup
        # cost separately from the first check and each repeated invocation.
        start = time.perf_counter()
        graph = checked(
            [*self.cargo, "vfs", "--export", "--library-inputs"], tree
        ).strip()
        self.result["export_seconds"] = time.perf_counter() - start
        self.result["graph"] = graph
        replay = ["vfs", "--replay", graph]
        if self.tool == "receipt":
            replay.append("--reuse-check")
        self.command = [*self.cargo, *replay, "--", *self.project.command(self.case)]

    def tree(self, name):
        tree = self.repo / ".worktrees" / name
        checked(["git", "worktree", "add", "--detach", "-q", tree, "HEAD"], self.repo)
        return tree

    def target(self, tree):
        return ROOT / "targets" / ("shared" if self.tool == "shared" else tree.name)

    def measure(self, phase, trees):
        def build(tree):
            env = dict(os.environ, CARGO_TARGET_DIR=str(self.target(tree)))
            start = time.perf_counter()
            output = checked(self.command, tree, env=env)
            elapsed = time.perf_counter() - start
            if self.tool == "receipt":
                if phase == "noop":
                    if (
                        "checked virtual command receipt" not in output
                        or "hit=true" not in output
                    ):
                        raise InvalidResult("verified check fell back to compilation")
                elif "recorded virtual command receipt" not in output:
                    raise InvalidResult("check did not record a receipt")
            return elapsed

        with ThreadPoolExecutor(len(trees)) as pool:
            cpu = cpu_seconds(self.cgroup)
            start = time.perf_counter()
            repeats = REPEATS if self.case == "repeat" and phase == "noop" else 1
            if repeats > 1:
                checks = [build(trees[0]) for _ in range(repeats)]
                workers = [sum(checks) / repeats]
            else:
                workers = (
                    list(pool.map(build, trees))
                    if len(trees) > 1
                    else [build(trees[0])]
                )
            wall = time.perf_counter() - start
            used = cpu_seconds(self.cgroup) - cpu
        sample = {"wall": wall / repeats, "cpu": used / repeats, "workers": workers}
        if repeats > 1:
            sample["checks"] = checks
            if self.tool == "receipt":
                sample["receipt_hits"] = repeats
        self.samples[phase] = sample

    def disk(self, phase):
        # One traversal counts hard-linked files once. Reflinks can still share blocks.
        paths = [HOME, ROOT / "targets"]
        paths = [p for p in paths if p.exists()]
        used = checked(["du", "-sc", "-B1", *paths], ROOT)
        self.samples[phase]["disk"] = int(used.splitlines()[-1].split()[0])

    def edit(self, tree, tag):
        path = tree / self.project.source
        data = self.original
        if tag:
            if self.project.test_filter:
                data += (
                    f'\n#[test]\nfn bench_edit() {{ println!("{tag}"); }}\n'.encode()
                )
            elif self.name == "worktree-stress":
                data = data.replace(b"wt-engine-body-base", tag.encode())
            elif self.name == "path-generator":
                data = tag.encode()
            else:
                # Observable body change, leaving the rest of main reachable.
                body = (
                    b'\nif std::env::var_os("BENCH_PROBE").is_some() { println!("'
                    + tag.encode()
                )
                body += b'"); std::process::exit(0); }\n'
                data = re.sub(
                    rb"(?m)^fn main\(\)[^{]*\{", lambda m: m[0] + body, data, count=1
                )
            if data == self.original:
                raise InvalidResult("edit anchor missing")
        path.write_bytes(data)

    def test_binary(self, tree):
        # Cargo versions differ in the layout under debug/build and debug/deps.
        files = [
            p
            for p in (self.target(tree) / "debug").rglob(self.project.binary + "-*")
            if p.is_file() and os.access(p, os.X_OK) and not p.suffix
        ]
        if len(files) != 1:
            raise InvalidResult(f"expected one test executable, found {len(files)}")
        return files[0]

    def verify(self, tree, tag=""):
        """Verify the produced files directly. Invoking Cargo here could repair stale output."""
        target = self.target(tree)
        if self.case in ("check", "repeat"):
            metadata = (target / "debug").rglob(f"lib{self.project.binary}-*.rmeta")
            if not any(
                p.is_file() and (self.case == "check" or p.stat().st_size)
                for p in metadata
            ):
                raise InvalidResult(f"missing {self.project.binary} metadata")
            return
        if self.project.test_filter and self.case != "release":
            exe = self.test_binary(tree)
            listing = checked([exe, "--list"], tree)
            if tag:
                out = checked([exe, "bench_edit", "--exact", "--nocapture"], tree)
                if tag not in out.splitlines() or "1 passed" not in out:
                    raise InvalidResult("wrong edit in test executable")
            else:
                out = checked([exe, self.project.test_filter], tree)
                if "1 passed" not in out or "bench_edit: test" in listing:
                    raise InvalidResult("wrong test selection or stale revert")
                self.fingerprint(listing)
            return

        exe = (
            target
            / ("release" if self.case == "release" else "debug")
            / self.project.binary
        )
        if self.name == "path-generator":
            location = "/cargo/source" if self.tool == "virtual" else str(tree)
            expected = tag or "base"
            if checked([exe], tree).strip() != f"{location} {expected} 42":
                raise InvalidResult("wrong generated manifest path or stale schema")
            if not tag:
                self.fingerprint(f"{expected} 42")
        elif self.name == "worktree-stress":
            banner, digest = checked([exe], tree).strip().rsplit(" ", 1)
            if banner != "wt-engine: " + (tag or "wt-engine-body-base"):
                raise InvalidResult("stale engine banner")
            self.fingerprint(digest)
        elif self.name == "ripgrep":
            out = checked(
                [exe, "--no-config", "-c", "fn main", "crates/core/main.rs"], tree
            )
            if int(out) <= 0:
                raise InvalidResult("unexpected search result")
            self.fingerprint(out)
        else:
            out = checked(
                [exe, "--version"], tree, env=dict(os.environ, BENCH_PROBE="1")
            ).strip()
            if tag and out != tag:
                raise InvalidResult("wrong edit in CLI")
            if not tag:
                if not out or out.startswith("edit-"):
                    raise InvalidResult("missing version or stale revert")
                self.fingerprint(out)

    def fingerprint(self, text):
        digest = hashlib.sha256(text.encode()).hexdigest()
        if self.result.setdefault("output", digest) != digest:
            raise InvalidResult("inconsistent output across worktrees or revisions")

    def freshness(self, tree):
        # A separate correctness probe after timing. Preserve nanosecond mtime exactly.
        if self.name == "ripgrep":
            path = tree / "crates/core/flags/config.rs"
            old, new = b'["--context=0"', b'["--context=9"'
        else:
            path = tree / self.project.source
            old, new = (
                b"let old = [1, 2, 3, 4, 5, 6, 7, 8];",
                b"let old = [1, 2, 3, 4, 5, 6, 7, 9];",
            )
        original, stat = path.read_bytes(), path.stat()
        if original.count(old) != 1:
            raise InvalidResult("missing freshness probe anchor")
        passed = True
        for edited in (True, False):
            path.write_bytes(original.replace(old, new) if edited else original)
            os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))
            checked(
                self.command,
                tree,
                env=dict(os.environ, CARGO_TARGET_DIR=str(self.target(tree))),
            )
            test = subprocess.run(
                [self.test_binary(tree), self.project.test_filter],
                check=False,
                cwd=tree,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            expected = (101, "1 failed") if edited else (0, "1 passed")
            passed &= test.returncode == expected[0] and expected[1] in test.stdout
        self.result["preserved_mtime"] = passed

    def run(self):
        count = int(self.case) if self.case.isdigit() else 1
        trees = [self.tree(f"start-{i}") for i in range(count)]
        if self.tool in REPLAY:
            self.export(trees[0])
        self.result["command"] = self.command
        self.measure("cold", trees)
        if (
            self.tool in CASITA
            and not (HOME / "state/cargo-casita/socket/cargo.sock").is_socket()
        ):
            raise InvalidResult("Casita socket missing after cold build")
        self.disk("cold")
        for tree in trees:
            self.verify(tree)
        if self.case == "release":
            return
        if count > 1 and self.tool != "shared":
            for i, tree in enumerate(trees):
                self.edit(tree, f"parallel-{i}")
            self.measure("parallel_edit", trees)
            for i, tree in enumerate(trees):
                self.verify(tree, f"parallel-{i}")
                self.edit(tree, "")
            self.measure("parallel_revert", trees)
            for tree in trees:
                self.verify(tree)
        fresh = self.tree("fresh")
        self.measure("fresh", [fresh])
        self.disk("fresh")
        self.verify(fresh)
        if self.case not in ("check", "repeat"):
            for phase, tag in (
                ("first", "edit-1"),
                ("second", "edit-2"),
                ("revert", ""),
            ):
                self.edit(fresh, tag)
                self.measure(phase, [fresh])
                self.verify(fresh, tag)
        self.measure("noop", [fresh])
        self.verify(fresh)
        if self.project.test_filter and self.case == "worktree":
            try:
                self.freshness(fresh)
            except (InvalidResult, subprocess.CalledProcessError, OSError) as error:
                self.result["preserved_mtime_error"] = str(error)[:240]
                raise
        if self.tool in CASITA:
            self.diagnose()

    def diagnose(self):
        # No tracing or extra wrappers in timed runs. Require evidence the provider ran.
        tree = self.tree("diagnostic")
        env = dict(
            os.environ,
            CARGO_TARGET_DIR=str(self.target(tree)),
            CARGO_LOG="cargo::storage_summary=debug,cargo::build_cache_report=debug,"
            "cargo::context::virtual_paths::launch=debug",
        )
        output = checked(self.command, tree, env=env)
        try:
            self.check_diagnostics(output)
        except (AttributeError, KeyError, TypeError, ValueError) as error:
            raise InvalidResult(f"malformed cache diagnostics: {error}") from error

    def check_diagnostics(self, output):
        records = [
            json.loads(line.split("build-cache-unit-v1 ", 1)[1])
            for line in output.splitlines()
            if "build-cache-unit-v1 " in line
        ]
        counts = {}
        reasons = {}
        for record in records:
            outcome = record["decision"]["outcome"]
            counts[outcome] = counts.get(outcome, 0) + 1
            if reason := record["decision"].get("reason"):
                reasons[reason] = reasons.get(reason, 0) + 1
        self.result["diagnostics"] = counts
        self.result["reasons"] = reasons
        compiler_installs = sum(
            record["decision"]["outcome"] == "installed"
            and record["identity"]["mode"] != "run-custom-build"
            for record in records
        )
        self.result["compiler_installs"] = compiler_installs
        summaries = [
            json.loads(line.split("storage-summary-v1 ", 1)[1])
            for line in output.splitlines()
            if "storage-summary-v1 " in line
        ]
        if ("adopted virtual layout" in output) != (self.tool == "virtual"):
            raise InvalidResult("diagnostic build used the wrong filesystem layout")
        if not summaries or not summaries[-1]["writable"] or not counts:
            print(output[-1500:], file=sys.stderr)
            raise InvalidResult("missing cache diagnostics or read-only Casita")
        if not compiler_installs:
            raise InvalidResult("no compiler installations in diagnostic checkout")


def trial_result(args):
    trial = None
    try:
        trial = Trial(*args)
        trial.run()
        return {"status": "ok", **trial.result}
    except (InvalidResult, subprocess.CalledProcessError, OSError) as error:
        print(error, file=sys.stderr)
        # Keep completed timings for diagnosis. Failed rows remain excluded.
        evidence = {"samples": {}}
        if trial is not None and (
            trial.tool in CASITA or "preserved_mtime_error" in trial.result
        ):
            evidence = trial.result
        return {
            **evidence,
            "status": "invalid" if isinstance(error, InvalidResult) else "error",
            "reason": str(error)[:240],
        }


if __name__ == "__main__":
    print(json.dumps(trial_result(sys.argv[1:])))
