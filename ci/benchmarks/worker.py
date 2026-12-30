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

import fixtures
from suite import (
    CACHED,
    CASITA,
    CORE,
    LARGE,
    LOCAL,
    PROJECTS,
    REPEATS,
    REPLAY,
    REUSE,
    VIRTUAL,
    reuse_sequence,
)

ROOT = Path("/work")
HOME = ROOT / "home"
TOOLS = Path("/tools")
INPUT = Path("/input")


class InvalidResult(Exception):
    """The command succeeded but the output did not reflect the source."""


def configure(tool):
    """Keep the registry, compiler and environment constant across a sequence."""
    if tool in CORE + REPLAY and any(
        key.startswith(("CARGO_STORAGE_", "CARGO_UNSTABLE_BUILD_CACHE", "__CARGO_CASITA_"))
        or key in ("CARGO_PROFILE_DEV_TRIM_PATHS", "RUSTC_WRAPPER", "CARGO_LOG")
        for key in os.environ
    ):
        raise InvalidResult("unexpected inherited storage, trim, wrapper or tracing override")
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
    if tool == "bare":
        return TOOLS / "fork/cargo"
    if tool in CACHED:
        os.environ["CARGO_PROFILE_DEV_TRIM_PATHS"] = "all"
        if tool in LOCAL:
            # Keep the launcher's compiler cache and link observation.
            # The empty provider selects only Cargo's built-in store.
            os.environ["CARGO_STORAGE_PROVIDER"] = ""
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


def checked(command, cwd, *, env=None, diagnostics=False):
    # A progress or trace write can land between a JSON object and its
    # newline if both streams share a pipe. Reports also need stderr alone.
    separate = diagnostics or "--message-format=json" in command
    result = subprocess.run(
        command,
        check=False,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE if separate else subprocess.STDOUT,
        text=True,
        errors="replace",
    )
    if result.returncode:
        print(result.stdout[-3000:], file=sys.stderr)
        if result.stderr:
            print(result.stderr[-3000:], file=sys.stderr)
        raise subprocess.CalledProcessError(result.returncode, command)
    return result.stderr if diagnostics else result.stdout


def diagnostic_records(output, name):
    """Only accept unprefixed stderr records at the start of a line."""
    def unique_fields(pairs):
        fields = dict(pairs)
        if len(fields) != len(pairs):
            raise InvalidResult(f"duplicate field in {name}")
        return fields

    records = []
    for line in output.split("\n"):
        if line == name:
            raise InvalidResult(f"missing payload for {name}")
        if line.startswith(name + " "):
            record = json.loads(line[len(name) + 1:], object_pairs_hook=unique_fields)
            if not isinstance(record, dict):
                raise InvalidResult(f"malformed {name} record")
            records.append(record)
    return records


def cargo_messages(output, reason):
    """Cargo and wrappers also write progress lines to the captured stream."""
    for line in output.splitlines():
        if line.startswith("{"):
            try:
                event = json.loads(line)
            except ValueError as error:
                raise InvalidResult("invalid Cargo JSON") from error
            if isinstance(event, dict) and event.get("reason") == reason:
                yield event


def saw_error_probe(probe):
    for event in cargo_messages(probe.stdout, "compiler-message"):
        message = event.get("message")
        if (
            probe.returncode != 0
            and isinstance(message, dict)
            and message.get("level") == "error"
            and message.get("message") == "command-reuse-probe"
        ):
            return True
    return False


class Trial:
    def __init__(self, name, case, tool):
        self.name, self.case, self.tool = name, case, tool
        self.cgroup = trial_cgroup()
        self.project = PROJECTS[name]
        if name in LARGE:
            os.environ["CARGO_PROFILE_DEV_DEBUG"] = "0"
        self.cargo = [str(configure(tool))]
        if tool in VIRTUAL:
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

    def measure(self, phase, trees, *, capture=None):
        def build(tree):
            env = dict(os.environ, CARGO_TARGET_DIR=str(self.target(tree)))
            start = time.perf_counter()
            output = checked(self.command, tree, env=env)
            elapsed = time.perf_counter() - start
            if capture is not None:
                capture.append(output)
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
            if self.project.test_filter and self.case not in REUSE:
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
            if self.case == "build-test":
                data += (
                    f'\n#[cfg(test)]\n#[test]\nfn bench_edit() {{ println!("{tag}"); }}\n'.encode()
                )
        path.write_bytes(data)

    def test_binary(self, tree):
        target = self.target(tree)
        debug = target / "debug"
        app = debug / self.project.binary
        # Cargo versions differ in the layout under debug/build and debug/deps.
        # Mitts 0.6.13 emits a package-qualified test name under deps.
        candidates = list(debug.rglob(self.project.binary + "-*"))
        if self.project.worktree_harness:
            candidates.append(debug / "deps" / self.project.worktree_harness)
        files = [
            p
            for p in candidates
            if not p.suffix
            and p.is_file()
            and os.access(p, os.X_OK)
            and p.resolve(strict=True).is_relative_to(target.resolve(strict=True))
            and not (app.exists() and p.samefile(app))
        ]
        if len(files) != 1:
            raise InvalidResult(f"expected one test executable, found {len(files)}")
        return files[0]

    def verify(self, tree, tag="", *, executable=None):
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
        if self.project.test_filter and self.case == "worktree":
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

        exe = executable or (
            target
            / ("release" if self.case == "release" else "debug")
            / self.project.binary
        )
        if self.case in REUSE and (tag or self.name == "regex-client"):
            out = checked([exe], tree, env=dict(os.environ, BENCH_PROBE="1")).strip()
            if tag:
                if out != tag:
                    raise InvalidResult("wrong revision in edited executable")
                return
            if out != "a432":
                raise InvalidResult("wrong regex match")
            self.fingerprint(out)
            return
        if self.name == "path-generator":
            location = "/cargo/source" if self.tool in VIRTUAL else str(tree)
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

    def verify_harness(self, tree, exe, tag):
        listing = checked([exe, "--list"], tree)
        names = [
            line.removesuffix(": test")
            for line in listing.splitlines()
            if line.endswith(": test")
        ]
        if names.count("bench_edit") != int(bool(tag)):
            raise InvalidResult("wrong edit in test listing")
        tests = [name for name in names if self.project.test_filter in name]
        if len(tests) != 1:
            raise InvalidResult("expected one matching ripgrep test")
        if tag:
            tests.append("bench_edit")
            names.remove("bench_edit")
        for name in tests:
            out = checked([exe, name, "--exact", "--show-output"], tree)
            if "test result: ok. 1 passed; 0 failed;" not in out or (
                name == "bench_edit" and tag not in out.splitlines()
            ):
                raise InvalidResult(f"unexpected test result for {name}")
        # The edit adds exactly one test. Compare the rest within and across trials.
        digest = hashlib.sha256("\n".join(sorted(names)).encode()).hexdigest()
        if self.result.setdefault("test_inventory", digest) != digest:
            raise InvalidResult("inconsistent test inventory after edit")

    def reuse_path(self, tree, verb, root):
        if verb == "check":
            # Metadata for a binary can be empty. Verify the exact
            # reported file even if a previous check left other files.
            if root["executable"] is not None:
                raise InvalidResult("check reported an executable")
            (product,) = [p for p in root["filenames"] if p.endswith(".rmeta")]
        else:
            product = root["executable"]
        if self.case == "build-test" and (
            tree / root["manifest_path"] != tree / "Cargo.toml"
            or tree / root["target"]["src_path"] != tree / self.project.source
            or not isinstance(root["filenames"], list)
            or product not in root["filenames"]
        ):
            raise InvalidResult("wrong ripgrep root or executable")
        debug = self.target(tree) / "debug"
        path = tree / product
        if not path.is_file() or not path.resolve(strict=True).is_relative_to(
            debug.resolve(strict=True)
        ):
            raise InvalidResult(f"missing {verb} output in the trial target")
        if verb == "build" and not path.samefile(debug / self.project.binary):
            raise InvalidResult("reported executable differs from the built program")
        if verb == "test":
            app = debug / self.project.binary
            if app.exists() and path.samefile(app):
                raise InvalidResult("test harness aliases the ordinary program")
        return path

    def reuse_artifacts(self, tree, phase, verb, output):
        # JSON freshness is Cargo's view of the artifact. A cache restore
        # can produce a non-fresh artifact without invoking the compiler.
        artifacts = list(cargo_messages(output, "compiler-artifact"))
        try:
            # A test invocation can report the ordinary binary as well as
            # the harness. Each profile must identify at most one product.
            roots = {}
            for artifact in artifacts:
                if not isinstance(artifact["fresh"], bool):
                    raise InvalidResult("missing freshness in Cargo JSON")
                target = artifact["target"]
                if target["kind"] != ["bin"] or target["name"] != self.project.binary:
                    continue
                test = artifact["profile"]["test"]
                if not isinstance(test, bool) or (test and verb != "test"):
                    raise InvalidResult(f"wrong test profile for {verb}")
                if test in roots:
                    raise InvalidResult(f"duplicate binary for {verb} with profile.test={test}")
                roots[test] = artifact
            root = roots.get(verb == "test")
            if root is None:
                raise InvalidResult(f"missing binary for {verb} with profile.test={verb == 'test'}")
            path = self.reuse_path(tree, verb, root)
            if verb == "test" and False in roots:
                program = roots[False]
                self.reuse_path(tree, "build", program)
                if phase == "edit_test" and program["fresh"]:
                    raise InvalidResult("test reported the edited program as fresh")
                self.samples[phase]["program_fresh"] = program["fresh"]
            if root["fresh"] and (
                phase in ("edit_check", "edit_test")
                or (
                    self.case == "build-test"
                    and phase == "edit_build"
                    and self.samples["edit_test"].get("program_fresh") is not False
                )
            ):
                raise InvalidResult(f"{verb} reported the edited binary as fresh")
        except (AttributeError, KeyError, OSError, TypeError, ValueError) as error:
            raise InvalidResult(f"malformed {verb} artifact in Cargo JSON") from error
        if phase is not None:
            self.samples[phase].update(
                artifacts=len(artifacts),
                fresh_artifacts=sum(a["fresh"] for a in artifacts),
                root_fresh=root["fresh"],
            )
        return path

    def reuse(self, tree):
        # Use one target throughout. Checkpoints and probes are untimed.
        commands = self.result["commands"] = {}
        cold_end = None
        tag = ""
        for phase, verb in reuse_sequence(self.case).items():
            if phase in ("edit_check", "edit_test"):
                tag = "edit-1"
                self.edit(tree, tag)
            self.command = [*self.cargo, *self.project.reuse_command(verb), "--locked"]
            commands[phase] = self.command
            output = []
            if phase == "switch":
                wall, cpu = cold_end
                self.result["between_commands"] = {
                    "wall": time.perf_counter() - wall,
                    "cpu": cpu_seconds(self.cgroup) - cpu,
                }
            self.measure(phase, [tree], capture=output)
            if phase == "cold":
                cold_end = time.perf_counter(), cpu_seconds(self.cgroup)
            product = self.reuse_artifacts(tree, phase, verb, output[0])
            if phase == "cold":
                self.check_provider()
            if phase in ("cold", "switch"):
                self.disk(phase)
            if verb == "build":
                self.verify(tree, tag, executable=product)
            elif verb == "test":
                self.verify_harness(tree, product, tag)
                if "program_fresh" in self.samples[phase]:
                    self.verify(tree, tag)

        # A test-only error must leave the ordinary executable usable.
        test = self.case == "build-test"
        with (tree / self.project.source).open("a") as source:
            if test:
                source.write("\n#[cfg(test)]")
            source.write('\ncompile_error!("command-reuse-probe");\n')
        env = dict(os.environ, CARGO_TARGET_DIR=str(self.target(tree)))
        if test:
            output = checked(commands["edit_build"], tree, env=env)
            product = self.reuse_artifacts(tree, None, "build", output)
            self.verify(tree, tag, executable=product)
            self.result["checked_cfg_build"] = True
            self.command = commands["edit_test"]
        probe = subprocess.run(
            commands["edit_test" if test else "edit_check"],
            check=False,
            cwd=tree,
            env=env,
            capture_output=True,
            text=True,
            errors="replace",
        )
        if not saw_error_probe(probe):
            raise InvalidResult("missing intentional compilation error")
        self.result["checked_error"] = True
        if self.tool in CACHED:
            self.diagnose()

    def check_provider(self):
        if self.tool not in CORE + REPLAY:
            return
        state = HOME / "state/cargo-casita"
        socket_present = (state / "socket/cargo.sock").is_socket()
        self.result.update(
            cold_provider_socket=socket_present,
            provider_override=os.environ.get("CARGO_STORAGE_PROVIDER"),
            dev_trim_paths=os.environ.get("CARGO_PROFILE_DEV_TRIM_PATHS"),
        )
        if self.tool in CORE:
            # The launcher can fall back to an uncached build. Check the
            # private Cargo home even on release, which has no second build.
            storage = HOME / ".cargo/storage"
            indexed = any(p.is_file() for p in storage.glob("*/index/*/*.json"))
            self.result["cold_build_cache"] = indexed
            if indexed != (self.tool in CACHED):
                raise InvalidResult("unexpected build cache state after cold build")
        if self.tool in CASITA:
            if not socket_present:
                raise InvalidResult("Casita socket missing after cold build")
        elif state.exists():
            raise InvalidResult("unexpected Casita state after cold build")

    def run(self):
        count = int(self.case) if self.case.isdigit() else 1
        trees = [self.tree(f"start-{i}") for i in range(count)]
        if self.tool in REPLAY:
            self.export(trees[0])
        self.result["command"] = self.command
        if self.case in REUSE:
            self.reuse(trees[0])
            return
        self.measure("cold", trees)
        self.check_provider()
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
        if self.tool in CACHED:
            self.diagnose()
        if self.case == "repeat":
            self.verify_metadata(trees[0])
            self.verify_metadata(fresh)
            self.result["metadata_value"] = fixtures.LIBRARIES

    def verify_metadata(self, tree):
        # Check the actual library chain after all timings, including the
        # unchanged checks. Consume the existing metadata without Cargo.
        debug = self.target(tree) / "debug"
        crate = self.project.binary
        files = sorted(debug.rglob("libcheck*.rmeta"))
        roots = [p for p in files if p.match(f"lib{crate}-*.rmeta")]
        if not roots:
            raise InvalidResult("missing repeat metadata")
        code = f"const _: [(); {fixtures.LIBRARIES}] = [(); {crate}::VALUE as usize];"
        for root in roots:
            command = [
                "rustc", "--edition=2024", "--crate-type=lib", "--emit=metadata",
                "--extern", f"{crate}={root}", "-o", ROOT / "verify.rmeta",
            ]
            for parent in sorted({p.parent for p in files}):
                command.extend(["-L", f"dependency={parent}"])
            subprocess.run([*command, "-"], text=True, input=code, check=True)

    def diagnose(self):
        # Inherited logging settings can change the inputs of linked units.
        tree = self.tree("diagnostic")
        env = dict(os.environ, CARGO_TARGET_DIR=str(self.target(tree)))
        env.pop("CARGO_LOG", None)
        flag = "-Zbuild-cache-report"
        self.result["diagnostic_source"] = flag
        command = [self.command[0], flag, *self.command[1:]]
        output = checked(command, tree, env=env, diagnostics=True)
        try:
            self.check_diagnostics(output)
        except (AttributeError, KeyError, TypeError, ValueError) as error:
            raise InvalidResult(f"malformed cache diagnostics: {error}") from error

    def check_diagnostics(self, output):
        records = diagnostic_records(output, "build-cache-unit-v1")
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
            and record["success"] is True
            and record["identity"]["mode"] in ("build", "test", "check")
            for record in records
        )
        self.result["compiler_installs"] = compiler_installs
        layouts = diagnostic_records(output, "build-cache-layout-v1")
        if len(layouts) != 1 or type(layouts[0].get("virtual_paths")) is not bool:
            raise InvalidResult("expected one explicit cache layout")
        adopted = layouts[0]["virtual_paths"]
        totals = diagnostic_records(output, "build-cache-summary-v1")
        if len(totals) != 1 or totals[0].keys() != counts.keys() or any(
            type(stats.get("jobs")) is not int or stats["jobs"] != counts[outcome]
            for outcome, stats in totals[0].items()
        ):
            raise InvalidResult("cache summary does not match unit decisions")
        # Source and build storage can both report. Keep the final provider check.
        summaries = diagnostic_records(output, "storage-summary-v1")
        if any(type(summary.get("writable")) is not bool for summary in summaries):
            raise InvalidResult("malformed storage summary")
        self.result["adopted_virtual_layout"] = adopted
        self.result["storage_writable"] = summaries[-1]["writable"] if summaries else None
        if adopted != (self.tool in VIRTUAL):
            raise InvalidResult("diagnostic build used the wrong filesystem layout")
        if self.tool in LOCAL:
            if summaries or (HOME / "state/cargo-casita").exists():
                raise InvalidResult("unexpected storage provider in local trial")
        elif not summaries or summaries[-1]["writable"] is not True:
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
            trial.tool in CORE + REPLAY or "preserved_mtime_error" in trial.result
        ):
            evidence = trial.result
        return {
            **evidence,
            "status": "invalid" if isinstance(error, InvalidResult) else "error",
            "reason": str(error)[:240],
        }


if __name__ == "__main__":
    print(json.dumps(trial_result(sys.argv[1:])))
