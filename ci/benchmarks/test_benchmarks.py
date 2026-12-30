"""Small deterministic tests. No compiler, GitHub token or network required."""

import hashlib
import json
import os
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import prepare
import reference
import report
import run
import suite
import worker
from fixtures import FIXTURES, LIBRARIES


def job_for(project="ripgrep", case="worktree", tier="quick"):
    rows = []
    tools = suite.tools(tier, project, case)
    count = suite.rounds(tier, project, case)
    for i in range(count):
        for tool in run.trial_order(tools, case, i, count):
            phases = ["cold"]
            if case in suite.REUSE:
                phases = list(suite.reuse_sequence(case))
            elif case != "release":
                phases.extend(["fresh", "noop"])
                if case not in ("check", "repeat"):
                    phases.extend(["first", "second", "revert"])
                if case.isdigit() and tool != "shared":
                    phases.extend(["parallel_edit", "parallel_revert"])
            samples = {}
            for phase in phases:
                parallel = phase == "cold" or phase.startswith("parallel")
                workers = int(case) if case.isdigit() and parallel else 1
                samples[phase] = {
                    "wall": 1,
                    "cpu": 1,
                    "workers": [1] * workers,
                    "disk": 4096,
                }
            command = [suite.launcher(tool)]
            if tool in suite.VIRTUAL:
                command.append("-Zvirtual-paths")
            if tool in suite.REPLAY:
                command.extend(["vfs", "--replay", "graph-id"])
                if tool == "receipt":
                    command.append("--reuse-check")
                command.append("--")
            if case == "repeat":
                samples["noop"]["checks"] = [1] * suite.REPEATS
                if tool == "receipt":
                    samples["noop"]["receipt_hits"] = suite.REPEATS
            rows.append(
                {
                    "command": command + suite.PROJECTS[project].command(case)
                    + ([] if tool in suite.REPLAY else ["--locked"]),
                    "graph": "graph-id",
                    "export_seconds": 1,
                    "round": i + 1,
                    "tool": tool,
                    "samples": samples,
                    "output": "same",
                    "status": "ok",
                }
            )
            if case == "worktree" and suite.PROJECTS[project].test_filter:
                rows[-1]["preserved_mtime"] = tool in suite.CACHED
            if tool in suite.CORE:
                rows[-1]["cold_build_cache"] = tool in suite.CACHED
            if tool in suite.CORE + suite.REPLAY:
                rows[-1].update(
                    cold_provider_socket=tool in suite.CASITA,
                    provider_override="" if tool in suite.LOCAL else None,
                    dev_trim_paths="all" if tool in suite.CACHED else None,
                )
            if tool in suite.CACHED and case != "release":
                rows[-1].update(
                    diagnostic_source="-Zbuild-cache-report",
                    compiler_installs=1,
                    diagnostics={"installed": 1},
                    adopted_virtual_layout=tool in suite.VIRTUAL,
                    storage_writable=True if tool in suite.CASITA else None,
                )
            if case == "repeat":
                rows[-1]["metadata_value"] = LIBRARIES
            if case in suite.REUSE:
                commands = {
                    phase: [*command, *suite.PROJECTS[project].reuse_command(verb), "--locked"]
                    for phase, verb in suite.reuse_sequence(case).items()
                }
                rows[-1].update(
                    commands=commands,
                    command=commands["cold"],
                    checked_error=True,
                    between_commands={"wall": 0.01, "cpu": 0.0},
                )
                for sample in samples.values():
                    sample.update(artifacts=6, fresh_artifacts=2, root_fresh=False)
                if case == "build-test":
                    rows[-1].update(test_inventory="a" * 64, checked_cfg_build=True)
    peers = set(tools) - set(suite.CORE + suite.REPLAY) - {"shared"}
    versions = dict.fromkeys({"cargo", "fork", "casita", "bwrap"} | peers, "v1")
    return {
        "project": project,
        "case": case,
        "tier": tier,
        "run": "1",
        "sha": "local",
        "rows": rows,
        "revision": suite.PROJECTS[project].revision,
        "contract": reference.contract(),
        "versions": versions,
        "environment": "/nix/store/test-bench",
        "rustc": "nightly",
        "lock": project,
        "cpu": project,
        "jobs": count,
        **({"all_target_archives": 5} if suite.needs_all_targets(tier, project, case) else {}),
    }


class ServiceTests(unittest.TestCase):
    def test_json_and_diagnostics_use_separate_pipes(self):
        command = [
            sys.executable,
            "-c",
            "import os; os.write(1, b'{}'); os.write(2, b'progress\\n'); os.write(1, b'\\n')",
            "--message-format=json",
        ]
        self.assertEqual(worker.checked(command, "."), "{}\n")
        self.assertEqual(worker.checked(command, ".", diagnostics=True), "progress\n")
        self.assertEqual(worker.checked(command[:-1], ".", diagnostics=True), "progress\n")
        self.assertEqual(worker.checked(command[:-1], "."), "{}progress\n\n")

    @patch.dict(os.environ, BENCH_ENV="/nix/store/test/bin/bench")
    def test_managers_run_as_the_same_user(self):
        for system in (False, True):
            with self.subTest(system=system), tempfile.TemporaryDirectory() as root:
                args = SimpleNamespace(system=system, jobs=3, tools=Path("/artifacts"))
                cmd = run.service_command(
                    args, Path(root), Path("/prepared"), "python3"
                )
                if system:
                    self.assertIn(f"--uid={os.getuid()}", cmd)
                    self.assertIn(f"--gid={os.getgid()}", cmd)
                else:
                    self.assertIn("--user", cmd)
                    self.assertNotIn("sudo", cmd)
                self.assertIn("--property=CPUQuota=300%", cmd)
                self.assertIn("CARGO_BUILD_JOBS=3", cmd)
                self.assertIn("--property=PrivateNetwork=yes", cmd)
                self.assertIn("--property=MountAPIVFS=yes", cmd)
                self.assertIn("--property=BindReadOnlyPaths=/nix/store /sys", cmd)
                self.assertIn("--property=BindReadOnlyPaths=/prepared:/input", cmd)
                self.assertIn("--property=BindReadOnlyPaths=/artifacts:/tools", cmd)

    @patch.dict(os.environ, CARGO_BUILD_JOBS="2")
    @patch("worker.socket.if_nameindex", return_value=[(1, "lo")])
    def test_charge_only_the_service_cgroup(self, interfaces):
        membership = "0::/user.slice/trial.service\n"
        with patch.object(
            Path,
            "read_text",
            side_effect=[membership, "200000 100000", "usage_usec 1500000\n"],
        ):
            group = worker.trial_cgroup()
            self.assertEqual(group, Path("/sys/fs/cgroup/user.slice/trial.service"))
            self.assertEqual(worker.cpu_seconds(group), 1.5)

        for values in (
            ["0::/"],
            [membership, "max 100000"],
            [membership, "100000 100000"],
        ):
            with (
                patch.object(Path, "read_text", side_effect=values),
                self.assertRaises(RuntimeError),
            ):
                worker.trial_cgroup()
        interfaces.return_value.append((2, "eth0"))
        with (
            patch.object(Path, "read_text", side_effect=[membership, "200000 100000"]),
            self.assertRaisesRegex(RuntimeError, "network"),
        ):
            worker.trial_cgroup()

    @patch.dict(os.environ, BENCH_ENV="/nix/store/test/bin/bench")
    @patch("run.subprocess.run")
    def test_namespace_probe_fails_closed(self, invoke):
        args = SimpleNamespace(system=True, jobs=3, tools=Path("/artifacts"))
        invoke.return_value.returncode = 1
        with self.assertRaisesRegex(SystemExit, "namespaces"):
            run.probe_namespace(args, Path("/prepared"))
        command = invoke.call_args.args[0]
        for flag in (
            "--unshare-user",
            "--unshare-pid",
            "--ro-bind",
            "--proc",
            "/cargo/source",
        ):
            self.assertIn(flag, command)


class FixtureTests(unittest.TestCase):
    def test_worktree_harness_layouts(self):
        trial = worker.Trial.__new__(worker.Trial)
        for name, filename in (
            ("ripgrep", "ripgrep-rg_bin_test"),
            ("omp-diff", "omp-diff-omp_diff_unit_test"),
        ):
            with self.subTest(project=name), tempfile.TemporaryDirectory() as directory:
                tree = Path(directory) / "via-link"
                tree.symlink_to(Path(directory), target_is_directory=True)
                trial.project = suite.PROJECTS[name]
                trial.target = lambda tree: tree / "target"
                debug = trial.target(tree) / "debug"
                deps = debug / "deps"
                deps.mkdir(parents=True)
                app = debug / trial.project.binary
                outside = tree / filename
                for other in (app, outside, debug / filename, deps / (filename + "_other")):
                    other.touch(mode=0o755)
                harness = deps / filename
                harness.touch(mode=0o644)
                with self.assertRaisesRegex(worker.InvalidResult, "found 0"):
                    trial.test_binary(tree)
                harness.chmod(0o755)
                self.assertEqual(trial.test_binary(tree), harness)
                hashed = deps / (trial.project.binary + "-0123456789abcdef")
                hashed.touch(mode=0o755)
                with self.assertRaisesRegex(worker.InvalidResult, "found 2"):
                    trial.test_binary(tree)
                harness.unlink()
                self.assertEqual(trial.test_binary(tree), hashed)
                hashed.unlink()
                hashed.hardlink_to(app)
                with self.assertRaisesRegex(worker.InvalidResult, "found 0"):
                    trial.test_binary(tree)
                harness.touch(mode=0o755)
                self.assertEqual(trial.test_binary(tree), harness)
                harness.unlink()
                hashed.unlink()
                for candidate in (harness, hashed):
                    for invalid in (app, outside):
                        candidate.symlink_to(invalid)
                        with self.assertRaisesRegex(worker.InvalidResult, "found 0"):
                            trial.test_binary(tree)
                        candidate.unlink()

    def test_local_rejects_provider_state_and_failed_installs(self):
        trial = worker.Trial.__new__(worker.Trial)
        trial.tool, trial.result = "local-virtual", {}
        output = (
            'build-cache-layout-v1 {"virtual_paths":true}\n'
            'build-cache-summary-v1 {"installed":{"jobs":1}}\n'
            'build-cache-unit-v1 {"success":true,'
            '"decision":{"outcome":"installed"},"identity":{"mode":"check"}}'
        )
        home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        with patch.object(worker, "HOME", home):
            with self.assertRaisesRegex(worker.InvalidResult, "unexpected build cache state"):
                trial.check_provider()
            index = home / ".cargo/storage/v2/index/ab/example.json"
            index.parent.mkdir(parents=True)
            index.write_text("{}")
            trial.check_provider()
            self.assertIs(trial.result["cold_build_cache"], True)
            self.assertIs(trial.result["cold_provider_socket"], False)
            trial.check_diagnostics(output)
            self.assertEqual(trial.result["compiler_installs"], 1)
            with self.assertRaisesRegex(worker.InvalidResult, "no compiler installations"):
                trial.check_diagnostics(output.replace('"success":true', '"success":false'))
            with self.assertRaisesRegex(worker.InvalidResult, "unexpected storage provider"):
                trial.check_diagnostics(output + '\nstorage-summary-v1 {"writable":true}')
            (home / "state/cargo-casita").mkdir(parents=True)
            with self.assertRaisesRegex(worker.InvalidResult, "unexpected Casita state"):
                trial.check_provider()

    @patch("worker.subprocess.run")
    def test_repeat_uses_the_measured_metadata(self, invoke):
        trial = worker.Trial.__new__(worker.Trial)
        trial.tool, trial.project = "receipt", suite.PROJECTS["repeat-check"]
        tree = Path("fresh")
        with patch.object(worker, "ROOT", Path(self.enterContext(tempfile.TemporaryDirectory()))):
            with self.assertRaisesRegex(worker.InvalidResult, "missing repeat metadata"):
                trial.verify_metadata(tree)
            root = trial.target(tree) / "debug/deps" / f"lib{trial.project.binary}-abc.rmeta"
            root.parent.mkdir(parents=True)
            root.write_bytes(b"metadata")
            trial.verify_metadata(tree)
            self.assertIn(f"{trial.project.binary}={root}", invoke.call_args.args[0])
            self.assertIn(f"[(); {LIBRARIES}]", invoke.call_args.kwargs["input"])
            self.assertTrue(invoke.call_args.kwargs["check"])

    @patch("worker.checked")
    @patch.dict(os.environ, CARGO_LOG="trace")
    def test_report_is_only_requested_on_the_diagnostic_command(self, checked):
        trial = worker.Trial.__new__(worker.Trial)
        trial.tool, trial.result = "virtual", {}
        command = ["/tools/cargo-casita", "-Zvirtual-paths", "check", "--locked"]
        trial.command = command.copy()
        tree = Path("/work/diagnostic")
        checked.return_value = (
            'build-cache-layout-v1 {"virtual_paths":true}\n'
            'build-cache-unit-v1 {"success":true,"decision":{"outcome":"installed"},'
            '"identity":{"mode":"check"}}\n'
            'build-cache-summary-v1 {"installed":{"jobs":1}}\n'
            'storage-summary-v1 {"writable":false}\n'
            'storage-summary-v1 {"writable":true}\n'
            'warning: build-cache-layout-v1 {}\n'
            'DEBUG cargo::build_cache_report: build-cache-unit-v1 {}'
        )
        with patch.object(trial, "tree", return_value=tree):
            trial.diagnose()
        self.assertEqual(trial.command, command)
        expected = [command[0], "-Zbuild-cache-report", *command[1:]]
        env = dict(os.environ, CARGO_TARGET_DIR=str(trial.target(tree)))
        del env["CARGO_LOG"]
        checked.assert_called_once_with(expected, tree, env=env, diagnostics=True)
        self.assertEqual(trial.result["diagnostic_source"], "-Zbuild-cache-report")
        self.assertEqual(trial.result["diagnostics"], {"installed": 1})
        self.assertIs(trial.result["storage_writable"], True)

    @patch("worker.checked")
    def test_report_requires_one_layout_and_matching_job_counts(self, checked):
        trial = worker.Trial.__new__(worker.Trial)
        trial.tool, trial.command = "casita", ["cargo", "build"]
        layout = 'build-cache-layout-v1 {"virtual_paths":false}'
        summary = 'build-cache-summary-v1 {"installed":{"jobs":1}}'
        base = (
            'build-cache-unit-v1 {"success":true,"decision":{"outcome":"installed"},'
            '"identity":{"mode":"build"}}\n'
            'storage-summary-v1 {"writable":true}\n'
        )
        with patch.object(trial, "tree", return_value=Path("/work/diagnostic")):
            for records in (
                summary,
                "adopted virtual layout\n" + summary,
                f"{layout}\n{layout}\n{summary}",
                f"{layout}\n{summary}\nbuild-cache-layout-v1 {{",
                'build-cache-layout-v1 {}\n' + summary,
                'build-cache-layout-v1 {"virtual_paths":true,"virtual_paths":false}\n' + summary,
                layout.replace("false", "0") + "\n" + summary,
                layout,
                f"{layout}\n{summary}\n{summary}",
                layout + "\n" + summary.replace('"jobs":1', '"jobs":2'),
            ):
                trial.result = {}
                checked.return_value = base + records
                with self.subTest(records=records), self.assertRaises(worker.InvalidResult):
                    trial.diagnose()

    @patch("worker.checked")
    def test_checksum_diagnostics_require_a_compiler_hit(self, checked):
        trial = worker.Trial.__new__(worker.Trial)
        trial.name, trial.tool, trial.case = "omp-diff", "casita", "worktree"
        trial.command, trial.result = ["cargo"], {}
        script = {
            "success": True,
            "decision": {"outcome": "installed"},
            "identity": {"mode": "run-custom-build"},
        }
        unit = {"success": True, "decision": {"outcome": "miss"}, "identity": {"mode": "build"}}
        with patch.object(trial, "tree", return_value=Path("/work/diagnostic")):
            for outcome in ("miss", "bypass", "installed"):
                unit["decision"]["outcome"] = outcome
                counts = {"installed": {"jobs": 1 + int(outcome == "installed")}}
                if outcome != "installed":
                    counts[outcome] = {"jobs": 1}
                checked.return_value = "\n".join([
                    'build-cache-layout-v1 {"virtual_paths":false}',
                    "build-cache-summary-v1 " + json.dumps(counts),
                    "build-cache-unit-v1 " + json.dumps(script),
                    "build-cache-unit-v1 " + json.dumps(unit),
                    'storage-summary-v1 {"writable":true}',
                ])
                if outcome == "installed":
                    trial.diagnose()
                    self.assertEqual(trial.result["compiler_installs"], 1)
                    self.assertEqual(trial.result["diagnostics"]["installed"], 2)
                else:
                    with self.assertRaisesRegex(worker.InvalidResult, "no compiler installations"):
                        trial.diagnose()
                    self.assertEqual(trial.result["compiler_installs"], 0)
                    self.assertEqual(trial.result["diagnostics"], {"installed": 1, outcome: 1})

    @patch("sys.stderr")
    @patch("worker.checked")
    def test_failed_diagnostic_keeps_decisions(self, checked, _stderr):
        trial = worker.Trial.__new__(worker.Trial)
        trial.name, trial.case, trial.command = "ripgrep", "worktree", ["cargo"]
        checked.return_value = (
            'build-cache-layout-v1 {"virtual_paths":false}\n'
            'build-cache-summary-v1 {"installed":{"jobs":1},"miss":{"jobs":1}}\n'
            'build-cache-unit-v1 {"success":true,"decision":{"outcome":"installed"},'
            '"identity":{"mode":"build"}}\n'
            'build-cache-unit-v1 {"decision":{"outcome":"miss","reason":"no-match"}}\n'
            'storage-summary-v1 {"writable":false}'
        )
        with patch.object(trial, "tree", return_value=Path("/work/diagnostic")):
            for tool, error in [("casita", "read-only"), ("virtual", "wrong filesystem")]:
                trial.tool, trial.result = tool, {}
                with self.assertRaisesRegex(worker.InvalidResult, error):
                    trial.diagnose()
                self.assertEqual(trial.result["compiler_installs"], 1)
                self.assertEqual(trial.result["diagnostics"], {"installed": 1, "miss": 1})
                self.assertEqual(trial.result["reasons"], {"no-match": 1})
            checked.return_value += "\nstorage-summary-v1 {"
            trial.tool, trial.result = "casita", {}
            with self.assertRaisesRegex(worker.InvalidResult, "malformed cache diagnostics"):
                trial.diagnose()
            self.assertEqual(trial.result["compiler_installs"], 1)

    @patch("sys.stderr")
    def test_probe_errors_keep_completed_peer_samples_but_exclude_trial(self, _stderr):
        job = job_for(tier="weekly")
        peer = next(row for row in job["rows"] if row["tool"] == "shared")
        # Missing a timestamp-preserving edit alone does not exclude the peer.
        self.assertIs(peer["preserved_mtime"], False)
        report.validate(job, "weekly", "local", "1")
        del peer["preserved_mtime"]
        trial = worker.Trial.__new__(worker.Trial)
        trial.name, trial.case, trial.tool = "ripgrep", "worktree", "shared"
        trial.project, trial.command = suite.PROJECTS[trial.name], peer["command"]
        with (
            patch.object(worker, "Trial", return_value=trial),
            patch.object(trial, "tree", return_value=Path("/work/fresh")),
            patch.object(trial, "measure"),
            patch.object(trial, "disk"),
            patch.object(trial, "verify"),
            patch.object(trial, "edit"),
            patch.object(trial, "freshness") as probe,
        ):
            for error, status in (
                (worker.InvalidResult("expected one test executable"), "invalid"),
                (subprocess.CalledProcessError(1, ["cargo"]), "error"),
                (OSError("missing source"), "error"),
            ):
                trial.result = {"samples": peer["samples"], "output": "same"}
                probe.side_effect = error
                row = worker.trial_result([trial.name, trial.case, trial.tool])
                self.assertEqual(row["status"], status)
                self.assertEqual(row["samples"], peer["samples"])
                self.assertEqual(row["preserved_mtime_error"], str(error))
                self.assertNotIn("preserved_mtime", row)
                peer.update(row)
                report.validate(job, "weekly", "local", "1")

    @patch("sys.stderr")
    @patch("worker.Trial")
    def test_failed_trial_evidence(self, trial, _stderr):
        result = {
            "samples": {"cold": {"wall": 1}},
            "compiler_installs": 0,
            "diagnostics": {"miss": 1},
            "reasons": {"no-match": 1},
        }
        action = trial.return_value
        action.result = result
        action.run.side_effect = worker.InvalidResult("no compiler installations")
        for tool in suite.CORE + suite.REPLAY:
            action.tool = tool
            row = worker.trial_result(["omp-diff", "worktree", tool])
            self.assertEqual(row, dict(result, status="invalid", reason="no compiler installations"))
        action.tool = "shared"
        row = worker.trial_result(["omp-diff", "worktree", "shared"])
        self.assertEqual(row, {"status": "invalid", "reason": "no compiler installations", "samples": {}})
        trial.side_effect = OSError("missing tools")
        row = worker.trial_result(["omp-diff", "worktree", "virtual"])
        self.assertEqual(row, {"status": "error", "reason": "missing tools", "samples": {}})

    @patch("worker.checked")
    def test_generator_requires_the_expected_path_and_current_schema(self, checked):
        trial = worker.Trial.__new__(worker.Trial)
        trial.name = "path-generator"
        trial.project = suite.PROJECTS[trial.name]
        trial.case = "worktree"
        trial.result = {}
        tree = Path("/work/fresh")
        for trial.tool in suite.CORE:
            path = "/cargo/source" if trial.tool in suite.VIRTUAL else str(tree)
            checked.return_value = f"{path} base 42\n"
            trial.verify(tree)
            with self.assertRaises(worker.InvalidResult):
                trial.verify(tree, "edit-1")
            checked.return_value = "/work/other base 42\n"
            with self.assertRaises(worker.InvalidResult):
                trial.verify(tree)

    @patch("worker.cpu_seconds", return_value=1.0)
    @patch("worker.checked")
    def test_one_missed_receipt_invalidates_the_trial(self, checked, _cpu):
        trial = worker.Trial.__new__(worker.Trial)
        trial.tool, trial.case = "receipt", "repeat"
        trial.command, trial.cgroup, trial.samples = ["cargo"], None, {}
        log = "checked virtual command receipt hit="
        checked.side_effect = [log + "true", log + "false"]
        with self.assertRaisesRegex(worker.InvalidResult, "fell back"):
            trial.measure("noop", [Path("/work/fresh")])
        self.assertFalse(trial.samples)


class MatrixTests(unittest.TestCase):
    @patch("run.output")
    def test_reject_stale_source_before_checking_the_registry(self, output):
        output.side_effect = ["dirty", "", "wrong-commit"]
        with self.assertRaisesRegex(ValueError, "local changes"):
            run.verify_all_target_inputs(Path("inputs"), "ripgrep")
        with self.assertRaisesRegex(ValueError, "wrong prepared source"):
            run.verify_all_target_inputs(Path("inputs"), "ripgrep")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in suite.CLIENT_FILES:
                path = root / "source" / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("stale")
            output.side_effect = ["", "\n".join(suite.CLIENT_FILES)]
            with self.assertRaisesRegex(ValueError, "wrong prepared source"):
                run.verify_all_target_inputs(root, "regex-client")

    @patch.dict(os.environ, BENCH_ENV="/nix/store/test/bin/bench")
    @patch("run.subprocess.run")
    def test_preparation_receives_tier_project_and_case(self, invoke):
        run.prepare_inputs("/inputs", "candidate", "ripgrep", "worktree")
        self.assertEqual(
            invoke.call_args.args[0][-4:],
            [run.HERE / "prepare.py", "candidate", "ripgrep", "worktree"],
        )

    def test_reuse_requires_locked_archives_and_extracted_sources(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "source").mkdir()
            checksum = hashlib.sha256(b"archive").hexdigest()
            (root / "source/Cargo.lock").write_text(
                '[[package]]\nname = "client"\nversion = "0.1.0"\n'
                '[[package]]\nname = "platform"\nversion = "1.0.0"\n'
                f'checksum = "{checksum}"\n'
            )
            registry = root / "cargo/registry"
            path = registry / "cache/index/platform-1.0.0.crate"
            marker = registry / "src/index/platform-1.0.0/.cargo-ok"
            path.parent.mkdir(parents=True)
            path.write_bytes(b"archive")
            with self.assertRaisesRegex(ValueError, "all targets"):
                run.verify_archives(root)
            marker.parent.mkdir(parents=True)
            marker.touch()
            self.assertEqual(run.verify_archives(root), 1)
            path.write_bytes(b"damaged")
            with self.assertRaisesRegex(ValueError, "checksum"):
                run.verify_archives(root)
            path.unlink()
            with self.assertRaisesRegex(ValueError, "all targets"):
                run.verify_archives(root)

    @patch("run.output")
    def test_generated_stress_job_verifies_the_tree_before_archives(self, output):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        lock = root / "source/Cargo.lock"
        lock.parent.mkdir()
        lock.write_bytes((run.HERE / "stress.lock").read_bytes())
        output.side_effect = ["", "other-tree", "", suite.STRESS_TREE]
        with self.assertRaisesRegex(ValueError, "wrong generated worktree stress"):
            run.verify_all_target_inputs(root, "worktree-stress")
        with self.assertRaisesRegex(ValueError, "prepare dependencies for all targets"):
            run.verify_all_target_inputs(root, "worktree-stress")
        self.assertEqual(output.call_args.args[-2:], ("rev-parse", "HEAD^{tree}"))

    def test_reject_unverified_git_dependencies(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        lock = root / "source/Cargo.lock"
        lock.parent.mkdir()
        lock.write_text(
            '[[package]]\nname = "other"\nversion = "0.1.0"\n'
            'source = "git+https://example.invalid/other#123456"\n'
        )
        with self.assertRaisesRegex(ValueError, "cannot verify .*other-0.1.0"):
            run.verify_archives(root)

    @patch.dict(os.environ, BENCH_VARIANTS="bare", BENCH_WORKLOADS="")
    def test_missing_or_unexpected_archive_evidence(self):
        for tier in ("weekly", "candidate"):
            for project, case in (
                ("regex-client", "check-build"),
                ("ripgrep", "worktree"),
                ("just", "release"),
                ("helix", "worktree"),
                ("worktree-stress", "4"),
            ):
                with self.subTest(tier=tier, project=project, case=case):
                    job = job_for(project, case, tier)
                    del job["all_target_archives"]
                    with self.assertRaisesRegex(ValueError, "missing all-target inputs"):
                        report.validate(job, tier, "local", "1")
        for tier, project in (("quick", "ripgrep"), ("candidate", "cargo")):
            job = job_for(project, "worktree", tier)
            job["all_target_archives"] = 54
            with self.assertRaisesRegex(ValueError, "unexpected all-target inputs"):
                report.validate(job, tier, "local", "1")

    @patch.dict(os.environ, BENCH_VARIANTS="bare", BENCH_WORKLOADS="")
    @patch("prepare.run")
    def test_prefetch_matches_weekly_for_candidates_and_keeps_quick_linux_only(self, run):
        for tier in suite.TIERS:
            for entry in suite.matrix(tier):
                name, case = entry["project"], entry["case"]
                with self.subTest(tier=tier, project=name, case=case):
                    prepare.fetch_dependencies(tier, name, case)
                    expected = ["cargo", "fetch", "-q", "--locked"]
                    if tier == "quick" or "mitts" not in suite.tools("weekly", name, case):
                        expected += ["--target", "x86_64-unknown-linux-gnu"]
                    run.assert_called_once_with(*expected)
                    run.reset_mock()

    def test_switch_and_worktree_need_the_same_archives(self):
        worktree = job_for("ripgrep", "worktree", "weekly")
        command = job_for("ripgrep", "build-test", "weekly")
        report.validate_collection([worktree, command])
        worktree["all_target_archives"] += 1
        with self.assertRaisesRegex(ValueError, "archives ripgrep"):
            report.validate_collection([worktree, command])

    def test_reuse_sequences_switch_commands_without_switching_projects(self):
        weekly = suite.matrix("weekly")
        extra = [job for job in weekly if job["case"] in suite.REUSE]
        self.assertEqual(len(extra), 5)
        self.assertEqual(
            {(job["project"], job["case"]) for job in extra},
            {(name, case) for name in ("regex-client", "ripgrep") for case in suite.CHECK_PAIRS}
            | {("ripgrep", "build-test")},
        )
        for job in extra:
            case = job["case"]
            project = suite.PROJECTS[job["project"]]
            self.assertIn(job["project"], ("regex-client", "ripgrep"))
            self.assertNotIn(job, suite.matrix("quick"))
            self.assertNotIn("shared", suite.tools("weekly", job["project"], case))
            sequence = suite.reuse_sequence(case)
            if case == "build-test":
                self.assertEqual(list(sequence.items()), [
                    ("cold", "build"), ("switch", "test"), ("build_again", "build"),
                    ("edit_test", "test"), ("edit_build", "build"), ("repeat_build", "build"),
                ])
                self.assertEqual(
                    project.reuse_command("test"),
                    ["test", "--no-run", "--bin", "rg", "--message-format=json"],
                )
                self.assertEqual(suite.rounds("weekly", **job), 3)
                self.assertEqual(
                    suite.tools("weekly", **job),
                    suite.tools("weekly", "ripgrep", "build-check"),
                )
                continue
            self.assertEqual(
                list(sequence.values()),
                [*case.split("-"), "check", "check", "build", "build"],
            )
            self.assertEqual(
                project.command(case),
                [sequence["cold"], "--bin", project.binary, "--message-format=json"],
            )
            self.assertEqual(
                project.reuse_command(sequence["switch"])[1:],
                project.command(case)[1:],
            )

    def test_reuse_rejects_wrong_commands_and_incomplete_evidence(self):
        for alter in (
            lambda r: r["commands"].update(cold=r["commands"].pop("cold")),
            lambda r: r["samples"].update(cold=r["samples"].pop("cold")),
            lambda r: r["commands"].update(switch=r["commands"]["cold"]),
            lambda r: r["commands"]["edit_build"].remove("--locked"),
            lambda r: r["samples"].pop("check_again"),
            lambda r: r["samples"]["edit_check"].update(fresh_artifacts=7),
            lambda r: r["samples"]["edit_check"].update(fresh_artifacts=6),
            lambda r: r["samples"]["cold"].update(artifacts=True),
            lambda r: r["samples"]["cold"].update(root_fresh=0),
            lambda r: r["samples"]["cold"].update(root_fresh=True, fresh_artifacts=0),
            lambda r: r["samples"]["edit_check"].update(root_fresh=True),
            lambda r: r["between_commands"].update(wall=-1),
            lambda r: r["between_commands"].update(cpu=float("inf")),
            lambda r: r.pop("between_commands"),
            lambda r: r["samples"]["switch"].pop("disk"),
            lambda r: r.update(checked_error=False),
        ):
            job = job_for("regex-client", "build-check", "weekly")
            alter(job["rows"][0])
            with self.assertRaises(ValueError):
                report.validate(job, "weekly", "local", "1")

    def test_shared_target_uses_the_upstream_binary_across_worktrees(self):
        self.assertEqual(suite.launcher("shared"), "/tools/upstream/cargo")
        self.assertEqual(suite.launcher("shared"), suite.launcher("cargo"))
        trial = worker.Trial.__new__(worker.Trial)
        a, b = Path("a"), Path("b")
        trial.tool = "cargo"
        self.assertNotEqual(trial.target(a), trial.target(b))
        trial.tool = "shared"
        self.assertEqual(trial.target(a), trial.target(b))

    def test_launcher_matches_worker(self):
        for tool in suite.tools("weekly", "ripgrep", "worktree"):
            with (
                self.subTest(tool=tool),
                patch("worker.os", environ={"PATH": ""}),
                patch("worker.shutil.which", return_value="/bin/rustc"),
                patch.object(Path, "mkdir"),
                patch.object(Path, "exists", return_value=False),
                patch.object(Path, "symlink_to"),
                patch.object(Path, "rglob", return_value=[worker.TOOLS / tool / tool]),
            ):
                self.assertEqual(str(worker.configure(tool)), suite.launcher(tool))
                env = worker.os.environ
                provider = "" if tool in suite.LOCAL else None
                trim = "all" if tool in suite.CACHED else None
                self.assertEqual(env.get("CARGO_STORAGE_PROVIDER"), provider)
                self.assertEqual(env.get("CARGO_PROFILE_DEV_TRIM_PATHS"), trim)

    def test_reuse_verifies_launchers_even_when_all_commands_agree(self):
        for tool in ("bare", *suite.CACHED, "mitts", "mbx", "whizzler", "forge"):
            with self.subTest(tool=tool):
                job = job_for("ripgrep", "build-test", "weekly")
                row = next(r for r in job["rows"] if r["tool"] == tool)
                for command in row["commands"].values():
                    command[0] = "/tools/upstream/cargo"
                with self.assertRaisesRegex(ValueError, "wrong command for cold"):
                    report.validate(job, "weekly", "local", "1")

    def test_build_test_requires_distinct_products_and_probes(self):
        job = job_for("ripgrep", "build-test", "weekly")
        comparison = "\n".join(report.comparison_table({"jobs": [job]}))
        self.assertIn("| ripgrep | Build → test --no-run | 2.000 s |", comparison)
        for alter in (
            lambda r: r["commands"]["switch"].remove("--no-run"),
            lambda r: r["samples"]["edit_test"].update(root_fresh=True),
            lambda r: r["samples"]["edit_test"].update(program_fresh=True),
            lambda r: r["samples"]["edit_test"].update(program_fresh=0),
            lambda r: r["samples"]["switch"].update(program_fresh=False, fresh_artifacts=5),
            lambda r: r["samples"]["switch"].update(program_fresh=True, fresh_artifacts=0),
            lambda r: r["samples"]["edit_build"].update(program_fresh=False),
            lambda r: r["samples"]["edit_build"].update(root_fresh=True),
            lambda r: r.update(test_inventory="b" * 64),
            lambda r: r.pop("test_inventory"),
            lambda r: r.update(checked_cfg_build=False),
            lambda r: r.pop("checked_error"),
        ):
            job = job_for("ripgrep", "build-test", "weekly")
            alter(job["rows"][1])
            with self.assertRaises(ValueError):
                report.validate(job, "weekly", "local", "1")
        rows = job_for("ripgrep", "build-test", "weekly")["rows"][:2]
        rows[1]["test_inventory"] = "b" * 64
        run.compare(rows[::-1])
        self.assertEqual(rows[1]["status"], "invalid")

        job = job_for("ripgrep", "build-test", "weekly")
        samples = job["rows"][1]["samples"]
        samples["switch"]["program_fresh"] = True
        samples["edit_test"]["program_fresh"] = False
        samples["edit_build"]["root_fresh"] = True
        report.validate(job, "weekly", "local", "1")

    def test_reuse_pair_sums_each_round_before_computing_medians(self):
        job = job_for("ripgrep", "check-build", "weekly")
        for row in job["rows"]:
            i = row["round"] - 1
            row["samples"]["cold"]["wall"] = [2, 1, 9][i]
            row["samples"]["switch"]["wall"] = [5, 8, 1][i]
        comparison = "\n".join(report.comparison_table({"jobs": [job]}))
        self.assertIn("| ripgrep | Check → build | 9.000 s |", comparison)

    def test_reuse_spreads_starting_slots_and_reverses_each_pair(self):
        tools = suite.tools("weekly", "ripgrep", "build-check")
        for count, starts in ((3, [0, 4, 8]), (5, [0, 2, 5, 7, 10])):
            for i, start in enumerate(starts):
                order = run.trial_order(tools, "build-check", i, count)
                self.assertEqual(order[0], tools[start])
                self.assertCountEqual(order, tools)
                self.assertEqual(run.trial_order(tools, "check-build", i, count), order[::-1])
        tools = suite.tools("weekly", "repeat-check", "repeat")
        for i, start in enumerate([0, 1, 3, 4, 6]):
            order = run.trial_order(tools, "repeat", i, 5)
            self.assertEqual(order, tools[start:] + tools[:start])

    def test_reuse_artifacts_require_the_expected_root_product(self):
        tree = Path(self.enterContext(tempfile.TemporaryDirectory()))
        debug = tree / "target/debug"
        debug.mkdir(parents=True)
        (debug / "librg-123.rmeta").touch()
        (tree / "outside.rmeta").touch()
        (debug / "link.rmeta").symlink_to(tree / "outside.rmeta")
        trial = worker.Trial.__new__(worker.Trial)
        trial.target = lambda tree: tree / "target"
        trial.project = suite.PROJECTS["ripgrep"]
        trial.case = "check-build"
        trial.samples = {"cold": {}}
        root = {
            "reason": "compiler-artifact",
            "target": {"name": "rg", "kind": ["bin"]},
            "filenames": ["target/debug/librg-123.rmeta"],
            "profile": {"test": False},
            "executable": None,
            "fresh": False,
        }
        dep = dict(root, target={"name": "lib", "kind": ["lib"]}, fresh=True)
        output = "    Checking rg\n" + json.dumps(dep) + "\n" + json.dumps(root)
        trial.reuse_artifacts(tree, "cold", "check", output)
        self.assertEqual(
            trial.samples["cold"],
            {"artifacts": 2, "fresh_artifacts": 1, "root_fresh": False},
        )
        for invalid in (
            json.dumps(dep),
            json.dumps(dict(root, executable="rg")),
            json.dumps(dict(root, filenames=[])),
            json.dumps(dict(root, filenames=["target/debug/librg-other.rmeta"])),
            json.dumps(dict(root, filenames=["outside.rmeta"])),
            json.dumps(dict(root, filenames=["target/debug/link.rmeta"])),
            json.dumps(dict(root, profile={"test": True})),
            json.dumps(dict(root, fresh=1)),
            output + "\n" + json.dumps(root),
            "{broken",
        ):
            with self.assertRaises(worker.InvalidResult):
                trial.reuse_artifacts(tree, "cold", "check", invalid)
        with self.assertRaises(worker.InvalidResult):
            trial.reuse_artifacts(tree, "cold", "build", output)
        app = debug / "rg"
        actual = json.dumps(dict(root, executable=str(app), fresh=True))
        with self.assertRaises(worker.InvalidResult):
            trial.reuse_artifacts(tree, "cold", "build", actual)
        app.touch()
        other = debug / "other"
        other.touch()
        with self.assertRaises(worker.InvalidResult):
            trial.reuse_artifacts(tree, "cold", "build", json.dumps(dict(root, executable=str(other))))
        self.assertEqual(trial.reuse_artifacts(tree, "cold", "build", actual), app)
        self.assertIs(trial.samples["cold"]["root_fresh"], True)
        with self.assertRaises(worker.InvalidResult):
            trial.reuse_artifacts(tree, "edit_check", "check", json.dumps(dict(root, fresh=True)))

        trial.case = "build-test"
        harness = dict(
            root, profile={"test": True}, manifest_path="Cargo.toml",
            target=dict(root["target"], src_path=trial.project.source),
            executable=str(other), filenames=[str(other)],
        )
        for invalid in (
            dict(harness, profile={"test": False}),
            dict(harness, executable=str(app), filenames=[str(app)]),
            dict(harness, filenames=[str(app)]),
            dict(harness, manifest_path="other/Cargo.toml"),
            dict(harness, target=dict(harness["target"], src_path="other.rs")),
        ):
            with self.assertRaises(worker.InvalidResult):
                trial.reuse_artifacts(tree, "switch", "test", json.dumps(invalid))
        trial.samples["switch"] = {}
        self.assertEqual(trial.reuse_artifacts(tree, "switch", "test", json.dumps(harness)), other)

        program = dict(
            harness, profile={"test": False}, executable=str(app), filenames=[str(app)],
            fresh=True,
        )
        for events in ((program, harness), (harness, program)):
            output = "\n".join(map(json.dumps, events))
            self.assertEqual(trial.reuse_artifacts(tree, "switch", "test", output), other)
            self.assertEqual(
                trial.samples["switch"],
                {"artifacts": 2, "fresh_artifacts": 1, "root_fresh": False, "program_fresh": True},
            )
        for events in (
            (harness, program, program),
            (harness, program, harness),
            (harness, dict(program, profile={"test": 0})),
            (harness, dict(program, manifest_path="other/Cargo.toml")),
            (harness, dict(program, executable=str(other), filenames=[str(other)])),
        ):
            with self.assertRaises(worker.InvalidResult):
                trial.reuse_artifacts(tree, "switch", "test", "\n".join(map(json.dumps, events)))
        trial.samples.update(edit_test={}, edit_build={})
        with self.assertRaisesRegex(worker.InvalidResult, "edited program"):
            trial.reuse_artifacts(tree, "edit_test", "test", output)
        with self.assertRaisesRegex(worker.InvalidResult, "edited binary"):
            trial.reuse_artifacts(tree, "edit_build", "build", json.dumps(program))
        edited = json.dumps(harness) + "\n" + json.dumps(dict(program, fresh=False))
        trial.reuse_artifacts(tree, "edit_test", "test", edited)
        self.assertEqual(trial.reuse_artifacts(tree, "edit_build", "build", json.dumps(program)), app)

    @patch("worker.checked")
    def test_build_test_verifies_the_pinned_test_and_only_one_addition(self, checked):
        trial = worker.Trial.__new__(worker.Trial)
        trial.project, trial.result = suite.PROJECTS["ripgrep"], {}
        listing = trial.project.test_filter + ": test\n"
        passed = "test result: ok. 1 passed; 0 failed; 0 ignored\n"
        edited = listing + "bench_edit: test\n"
        checked.side_effect = [listing, passed, edited, passed, "edit-1\n" + passed]
        trial.verify_harness(".", "harness", "")
        trial.verify_harness(".", "harness", "edit-1")
        self.assertEqual(checked.call_args.args[0], ["harness", "bench_edit", "--exact", "--show-output"])
        for output in (
            [listing],
            [edited, passed, passed],
            [edited, "0 passed"],
            [edited + "unexpected: test\n", passed, "edit-1\n" + passed],
        ):
            checked.side_effect = output
            with self.assertRaises(worker.InvalidResult):
                trial.verify_harness(".", "harness", "edit-1")

    def test_build_test_error_is_confined_to_the_harness(self):
        tree = Path(self.enterContext(tempfile.TemporaryDirectory()))
        trial = worker.Trial.__new__(worker.Trial)
        trial.name, trial.case, trial.tool = "ripgrep", "build-test", "cargo"
        trial.project, trial.cargo = suite.PROJECTS[trial.name], ["cargo"]
        trial.cgroup, trial.result = None, {}
        trial.samples = {"switch": {"program_fresh": True}, "edit_test": {"program_fresh": False}}
        trial.original = b"fn main() {}\n"
        source = tree / trial.project.source
        source.parent.mkdir(parents=True)
        source.write_bytes(trial.original)
        trial.measure = lambda phase, trees, *, capture: capture.append("events")
        trial.disk = lambda phase: None
        trial.reuse_artifacts = lambda *args: tree / "product"
        trial.verify_harness = lambda *args: None
        companions = []
        trial.verify = lambda tree, tag, **kwargs: None if kwargs else companions.append(tag)
        probes = []

        def invoke(command, **kwargs):
            probes.append((command, source.read_text()))
            if len(probes) == 1:
                return SimpleNamespace(returncode=0, stdout="events", stderr="")
            return SimpleNamespace(returncode=101, stdout=json.dumps({
                "reason": "compiler-message",
                "message": {"level": "error", "message": "command-reuse-probe"},
            }))

        with patch("worker.cpu_seconds", return_value=1), patch("worker.subprocess.run", invoke):
            trial.reuse(tree)
        commands = trial.result["commands"]
        text = source.read_text()
        self.assertIn("BENCH_PROBE", text)
        self.assertIn("fn bench_edit()", text)
        self.assertTrue(text.endswith('#[cfg(test)]\ncompile_error!("command-reuse-probe");\n'))
        self.assertEqual(probes, [(commands["edit_build"], text), (commands["edit_test"], text)])
        self.assertTrue(trial.result["checked_cfg_build"] and trial.result["checked_error"])
        self.assertEqual(companions, ["", "edit-1"])

    def test_reuse_accounts_only_for_the_interval_between_commands(self):
        tree = Path(self.enterContext(tempfile.TemporaryDirectory()))
        trial = worker.Trial.__new__(worker.Trial)
        trial.cargo = ["cargo"]
        trial.tool = "cargo"
        trial.cgroup = None
        trial.project = suite.PROJECTS["regex-client"]
        source = tree / trial.project.source
        source.parent.mkdir(parents=True)
        trial.edit = lambda *args: None

        def measure(phase, trees, *, capture):
            clock["wall"] += 100
            clock["cpu"] += 200
            capture.append("events")

        def artifacts(*args):
            clock["wall"] += 3
            return tree / "app"

        def disk(phase):
            clock["cpu"] += 5

        def verify(tree, tag, *, executable):
            self.assertEqual(executable, tree / "app")
            clock["wall"] += 1

        trial.measure = measure
        trial.reuse_artifacts = artifacts
        trial.disk = disk
        trial.verify = verify
        clock = {"wall": 0, "cpu": 0}
        for case, wall in (("build-check", 4), ("check-build", 3)):
            trial.case = case
            trial.result = {}
            with (
                patch.object(worker.time, "perf_counter", lambda: clock["wall"]),
                patch.object(worker, "cpu_seconds", lambda group: clock["cpu"]),
                patch.object(worker.subprocess, "run"),
                patch.object(worker, "saw_error_probe", return_value=True),
            ):
                trial.reuse(tree)
            self.assertEqual(trial.result["between_commands"], {"wall": wall, "cpu": 5})

    def test_reuse_requires_the_expected_error_and_nonzero_exit(self):
        diagnostic = {
            "reason": "compiler-message",
            "message": {"level": "error", "message": "command-reuse-probe"},
        }
        probe = SimpleNamespace(returncode=101, stdout=json.dumps(diagnostic))
        self.assertTrue(worker.saw_error_probe(probe))
        probe.returncode = 0
        self.assertFalse(worker.saw_error_probe(probe))
        probe.returncode = 101
        probe.stdout = "command-reuse-probe"
        self.assertFalse(worker.saw_error_probe(probe))
        diagnostic["message"]["level"] = "warning"
        probe.stdout = json.dumps(diagnostic)
        self.assertFalse(worker.saw_error_probe(probe))

    def test_coverage(self):
        self.assertEqual(suite.CORE, ("cargo", "bare", "local", "local-virtual", "casita", "virtual"))
        self.assertEqual(
            set(suite.tools("weekly", "ripgrep", "worktree")),
            set(suite.TOOLS) - set(suite.REPLAY),
        )
        for tier, jobs, trials in (("quick", 6, 78), ("weekly", 20, 1011)):
            matrix = suite.matrix(tier)
            self.assertEqual(len(matrix), jobs)
            self.assertEqual(
                sum(len(suite.tools(tier, **j)) * suite.rounds(tier, **j) for j in matrix),
                trials,
            )
            self.assertEqual(
                len(matrix), len({(j["project"], j["case"]) for j in matrix})
            )
            for entry in matrix:
                tools = suite.tools(tier, **entry)
                if tier == "quick" and entry["project"] not in FIXTURES:
                    self.assertEqual(tools, ("cargo", "casita", "virtual"))
                else:
                    self.assertEqual(tools[:len(suite.CORE)], suite.CORE)
                job = job_for(**entry, tier=tier)
                report.validate(job, tier, "local", "1")

    def test_fixtures(self):
        for name, generate in FIXTURES.items():
            with self.subTest(name=name), tempfile.TemporaryDirectory() as root:
                generate(Path(root))
                self.assertTrue((Path(root) / suite.PROJECTS[name].source).is_file())

    def test_storage_evidence_is_specific_to_each_arm(self):
        for name, case, tool, change in (
            ("ripgrep", "release", "virtual", {"cold_provider_socket": False}),
            ("ripgrep", "release", "local", {"provider_override": None}),
            ("ripgrep", "release", "local", {"cold_build_cache": False}),
            ("ripgrep", "release", "bare", {"cold_build_cache": True}),
            ("ripgrep", "release", "bare", {"dev_trim_paths": "all"}),
            ("ripgrep", "release", "local-virtual", {"command": ["-Zvirtual-paths"]}),
            ("worktree-stress", "4", "local-virtual", {"adopted_virtual_layout": False}),
            ("regex-client", "check-build", "local", {"storage_writable": True}),
            ("ripgrep", "check", "local", {"compiler_installs": 0}),
            ("ripgrep", "check", "local", {"diagnostic_source": "CARGO_LOG"}),
            ("ripgrep", "release", "local", {"diagnostic_source": "-Zbuild-cache-report"}),
            ("path-generator", "worktree", "bare", {"cold_provider_socket": 0}),
            ("repeat-check", "repeat", "receipt", {"metadata_value": float(LIBRARIES)}),
            ("repeat-check", "repeat", "cargo", {"metadata_value": 0}),
        ):
            with self.subTest(name=name, case=case, tool=tool):
                job = job_for(name, case, "weekly")
                next(r for r in job["rows"] if r["tool"] == tool).update(change)
                with self.assertRaises(ValueError):
                    report.validate(job, "weekly", "local", "1")

    def test_reject_replay_fallback(self):
        for corrupt in (
            lambda r: r["samples"]["noop"]["checks"].pop(),
            lambda r: r["samples"]["noop"].update(receipt_hits=0),
            lambda r: r["command"].remove("--reuse-check"),
            lambda r: r.update(graph="unknown"),
        ):
            job = job_for("repeat-check", "repeat")
            corrupt(next(r for r in job["rows"] if r["tool"] == "receipt"))
            with self.assertRaises(ValueError):
                report.validate(job, "quick", "local", "1")

    def test_failed_peer_kept_without_measurements(self):
        job = job_for(tier="weekly")
        row = next(r for r in job["rows"] if r["tool"] == "forge")
        row["output"] = "wrong"
        run.compare([r for r in job["rows"] if r["round"] == 1][::-1])
        self.assertEqual(row["status"], "invalid")
        self.assertFalse(row["samples"])
        report.validate(job, "weekly", "local", "1")

    def test_probe_errors_count_as_failures_and_keep_output_checks(self):
        rows = [
            {"tool": "cargo", "status": "ok", "output": "same", "preserved_mtime": False},
            {"tool": "casita", "status": "ok", "output": "same", "preserved_mtime": True},
            {"tool": "shared", "status": "invalid", "samples": {}},
        ]
        for status, output in (("error", "wrong"), ("invalid", "same")):
            rows.append({
                "tool": "kache" if status == "error" else "sccache",
                "status": status,
                "output": output,
                "samples": {"cold": {"wall": 1}},
                "preserved_mtime_error": "probe failed",
            })
        mismatch, matching = rows[-2:]
        run.compare(rows)
        self.assertEqual(mismatch["status"], "invalid")
        self.assertEqual(mismatch["reason"], "output differs from Cargo")
        self.assertEqual(mismatch["preserved_mtime_error"], "probe failed")
        self.assertFalse(mismatch["samples"])
        self.assertEqual(matching["samples"], {"cold": {"wall": 1}})
        self.assertEqual(matching["status"], "invalid")
        self.assertEqual(
            report.probe_summary(rows),
            "Preserved-timestamp probe failures total 3 (missed edits 1, errors 2).",
        )

    def test_compare_completed_outputs_after_diagnostic_failures(self):
        baseline = {
            "tool": "cargo",
            "status": "error",
            "output": "same",
            "preserved_mtime_error": "test executable missing",
        }
        failed = {
            "tool": "virtual",
            "status": "invalid",
            "output": "wrong",
            "reason": "no compiler installations",
            "samples": {"cold": {"wall": 1}},
        }
        missing = {"tool": "shared", "status": "ok", "samples": {"cold": {"wall": 1}}}
        early = {"tool": "kache", "status": "error", "reason": "no executable"}
        run.compare([failed, missing, early, baseline])
        for row in (failed, missing):
            self.assertEqual(row["status"], "invalid")
            self.assertEqual(row["reason"], "output differs from Cargo")
            self.assertFalse(row["samples"])
        self.assertEqual(failed["prior_failure"], "no compiler installations")
        self.assertEqual(early["reason"], "no executable")
        self.assertEqual(baseline["status"], "error")

    def test_core_failure_includes_reason(self):
        job = job_for()
        row = next(r for r in job["rows"] if r["tool"] == "virtual")
        row.update(status="invalid", reason="output differs from Cargo")
        with self.assertRaisesRegex(ValueError, "output differs from Cargo.*virtual"):
            report.validate(job, "quick", "local", "1")

    def test_reject_corrupt_or_partial_job(self):
        with self.assertRaisesRegex(ValueError, "unexpected job"):
            report.validate(job_for("ripgrep", "release"), "quick", "local", "1")
        for corrupt in (
            lambda j: j["rows"].pop(),
            lambda j: j["rows"].append(j["rows"][0]),
            lambda j: j["rows"][1].update(output="stale"),
            lambda j: j["rows"][1].update(status="error"),
            lambda j: j["rows"][1].update(diagnostics={}),
            lambda j: j["rows"][1].update(diagnostics={"bypass": 1}),
            lambda j: j["rows"][2].update(status="error"),
            lambda j: j["rows"][2].update(diagnostics={}),
            lambda j: j["rows"][2]["command"].remove("-Zvirtual-paths"),
            lambda j: j["rows"][0]["samples"].pop("first"),
            lambda j: j["rows"][0]["samples"]["cold"].update(wall=float("nan")),
            lambda j: j["rows"][0]["samples"]["cold"].update(cpu=-1),
            lambda j: j.update(sha="wrong"),
        ):
            job = job_for()
            corrupt(job)
            with self.assertRaises(ValueError):
                report.validate(job, "quick", "local", "1")

    def test_checksum_installations_required_only_for_new_runs(self):
        job = job_for("omp-diff", "worktree")
        row = next(r for r in job["rows"] if r["tool"] == "casita")
        for invalid in (0, -1, 2, True, 0.5, "1"):
            row["compiler_installs"] = invalid
            with self.assertRaisesRegex(ValueError, "no cache installations"):
                report.validate(job, "quick", "local", "1")
        del row["compiler_installs"]
        with self.assertRaisesRegex(ValueError, "no cache installations"):
            report.validate(job, "quick", "local", "1")
        row["diagnostics"] = {"bypass": 2}
        with self.assertRaisesRegex(ValueError, "no cache installations"):
            report.validate(job, "quick", "local", "1")
        del row["diagnostic_source"]
        row["preserved_mtime"] = False
        old = {"tier": "quick", "run": "1", "sha": "local", "jobs": [job]}
        current = dict(old, run="2", jobs=[job_for("omp-diff", "worktree")])
        self.assertEqual(report.merge([old], current), [current, old])

    def test_preserved_mtime_requires_all_cache_modes(self):
        for name in ("omp-diff", "ripgrep"):
            job = job_for(name, "worktree", "weekly")
            # A peer can miss this separate probe and still have reportable timings.
            report.validate(job, "weekly", "local", "1")
            for tool in suite.CACHED:
                row = next(row for row in job["rows"] if row["tool"] == tool)
                row["preserved_mtime"] = False
                message = f"preserved-mtime probe failed.*{name} worktree.*{tool}.*round 1"
                with self.assertRaisesRegex(ValueError, message):
                    report.validate(job, "weekly", "local", "1")
                row["preserved_mtime"] = True

    def test_failed_or_missing_baseline_identifies_cargo(self):
        job = job_for("ripgrep", "worktree")
        row = next(r for r in job["rows"] if r["tool"] == "cargo" and r["round"] == 2)
        # Validate the baseline even if a competing tool ran first.
        job["rows"].remove(row)
        job["rows"].append(row)
        message = "ripgrep worktree / cargo / round 2"
        row["status"] = "error"
        with self.assertRaisesRegex(ValueError, message):
            report.validate(job, "quick", "local", "1")
        row["status"] = "ok"
        del row["output"]
        with self.assertRaisesRegex(ValueError, message):
            report.validate(job, "quick", "local", "1")
        job["rows"].remove(row)
        with self.assertRaisesRegex(ValueError, message):
            report.validate(job, "quick", "local", "1")

    def test_missing_evidence_identifies_the_trial(self):
        for name in ("diagnostics", "diagnostic_source", "preserved_mtime", "output", "samples", "command"):
            job = job_for("omp-diff", "worktree")
            row = next(r for r in job["rows"] if r["tool"] == "casita" and r["round"] == 2)
            del row[name]
            with self.assertRaisesRegex(ValueError, "omp-diff worktree / casita / round 2"):
                report.validate(job, "quick", "local", "1")

    def test_validate_single_measurement_job(self):
        job = job_for("ripgrep", "worktree")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "ripgrep-worktree.json"
            args = [sys.executable, report.__file__, "quick", "--validate-job", path]
            env = dict(os.environ, GITHUB_RUN_ID="1", GITHUB_SHA="local")
            path.write_text(json.dumps(job))
            subprocess.run(args, env=env, cwd=directory, check=True)
            self.assertFalse((Path(directory) / "site").exists())

            def rejected(message):
                path.write_text(json.dumps(job))
                result = subprocess.run(
                    args, check=False, env=env, cwd=directory, capture_output=True, text=True
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                self.assertEqual(json.loads(path.read_text()), job)

            row = next(r for r in job["rows"] if r["tool"] == "virtual" and r["round"] == 2)
            row["preserved_mtime"] = False
            rejected("ripgrep worktree / virtual / round 2")
            row["preserved_mtime"] = True
            job["rows"].reverse()
            rejected("wrong trial order")
            job["rows"].reverse()
            del job["environment"]
            rejected("missing environment")

    def test_collection_checks_rotation_and_shared_pins(self):
        first = job_for("ripgrep", "build-check", "weekly")
        for field, change in (
            ("trial order", lambda job: job["rows"].reverse()),
            ("rustc", lambda job: job.update(rustc="stable")),
            ("environment", lambda job: job.update(environment="/nix/store/other-bench")),
            ("version fork", lambda job: job["versions"].update(fork="v2")),
            ("version mitts", lambda job: job["versions"].update(mitts="v2")),
            ("version mitts", lambda job: job["versions"].pop("mitts")),
            ("version cargo", lambda job: job["versions"].pop("cargo")),
            ("lock", lambda job: job.update(lock="other")),
            ("archives", lambda job: job.update(all_target_archives=6)),
        ):
            job = job_for("ripgrep", "check-build", "weekly")
            change(job)
            with self.assertRaisesRegex(ValueError, field):
                report.validate_collection([first, job])

    @patch.dict(os.environ, GITHUB_RUN_ID="1", GITHUB_SHA="local")
    def test_collect_accepts_excluded_peer_but_rejects_mixed_pins(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory()))
        for entry in suite.matrix("weekly"):
            job = job_for(**entry, tier="weekly")
            if entry["case"] == "build-test":
                del job["versions"]["mitts"]
                for row in job["rows"]:
                    if row["tool"] == "mitts":
                        row.update(status="error", samples={}, reason="unavailable")
            name = f'{entry["project"]}-{entry["case"]}.json'
            (path / name).write_text(json.dumps(job))
        report.collect(path, "weekly")
        sample = path / "ripgrep-build-test.json"
        job = json.loads(sample.read_text())
        job["versions"]["fork"] = "v2"
        sample.write_text(json.dumps(job))
        with self.assertRaisesRegex(
            ValueError,
            r"mixed version fork for cargo worktree \('v1'\) and ripgrep build-test \('v2'\)",
        ):
            report.collect(path, "weekly")

    def test_incomplete_matrix(self):
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.dict("os.environ", GITHUB_RUN_ID="1", GITHUB_SHA="local"),
        ):
            path = Path(directory)
            (path / "job.json").write_text(json.dumps(job_for()))
            with self.assertRaisesRegex(ValueError, "matrix incomplete"):
                report.collect(path, "quick")


class ReportTests(unittest.TestCase):
    def test_action_summary_is_paired_and_handles_old_runs(self):
        job = job_for()
        repeat = job_for("repeat-check", "repeat")
        for sample in (job, repeat):
            sample["rows"] = [
                r
                for r in sample["rows"]
                if r["tool"] in ("cargo", "casita", "virtual", "replay", "receipt")
            ]
        for row in repeat["rows"]:
            if row["tool"] == "receipt":
                row["samples"]["noop"].update(cpu=0.25, wall=2)
        item = {"jobs": [job, repeat]}
        table = "\n".join(report.comparison_table(item))
        self.assertIn("Upstream Cargo | Casita · physical | Casita · virtual", table)
        self.assertNotIn("Built-in CAS", table)
        self.assertIn("0.250 s for verified replay (4.00×", table)
        self.assertIn("2.000 s for verified replay (0.50×", table)
        repeat["rows"] = [r for r in repeat["rows"] if r["tool"] != "receipt"]
        self.assertNotIn("verified replay", "\n".join(report.comparison_table(item)))

    def test_action_summary_uses_available_configurations(self):
        job = job_for()
        upstream = [r for r in job["rows"] if r["tool"] == "cargo"]
        core = ("cargo", "bare", "local", "local-virtual", "casita", "virtual")
        job["rows"] = [dict(r, tool=t) for r in upstream for t in core]
        job["rows"][-1]["status"] = "invalid"
        with patch.object(suite, "CORE", core):
            table = "\n".join(report.comparison_table({"jobs": [job]}))
        self.assertIn("pveierland/cargo", table)
        self.assertIn("Upstream Cargo | Default | Built-in CAS · physical", table)
        self.assertIn("Built-in CAS · virtual | Casita · physical", table)
        self.assertNotIn("Casita · virtual", table)

    def test_pairs_before_aggregation(self):
        job = job_for()
        # Round totals are (10, 20, 90) and (10, 40, 30). The median
        # paired ratio is 1, even though the ratio of medians is 2/3.
        times = {"cargo": [(1, 9), (19, 1), (9, 81)], "casita": [(2, 8), (39, 1), (2, 28)]}
        for row in job["rows"]:
            if row["tool"] in times:
                fresh, first = times[row["tool"]][row["round"] - 1]
                row["samples"]["fresh"]["cpu"] = fresh
                row["samples"]["first"]["cpu"] = first
                if row["tool"] == "casita":
                    row["samples"]["fresh"]["wall"] = 3
        job["rows"].append(job["rows"].pop(1))
        item = {"jobs": [job], "tier": "quick", "date": "2026-12-28", "sha": "local"}
        self.assertEqual(
            list(report.overview(item)), [("ripgrep", 20, 30, 1)]
        )
        table = "\n".join(report.comparison_table(item))
        cpu, wall = table.split("#### Wall time")
        self.assertIn("#### CPU time", cpu)
        self.assertIn("30.000 s (1.00×)", cpu)
        self.assertIn("4.000 s (0.50×)", wall)
        svg = ET.fromstring(report.summary_svg(item))
        row = svg.find("{*}g[@transform]")
        self.assertEqual(
            [t.text for t in row.findall(".//{*}text")],
            ["ripgrep", "20.000", "30.000", "1.00×"],
        )

    def test_score_phases(self):
        for case in suite.REUSE:
            self.assertEqual(report.score_phases(case), ("cold", "switch"))
        for case in ("check", "release"):
            self.assertEqual(report.score_phases(case), ("cold",))
        for case in ("worktree", "2", "4", "8"):
            self.assertEqual(report.score_phases(case), ("fresh", "first"))
        self.assertEqual(report.score_phases("repeat"), ("noop",))

    def test_summary_uses_cpu_for_command_pairs(self):
        job = job_for("ripgrep", "build-test", "weekly")
        for row in job["rows"]:
            i = row["round"] - 1
            row["samples"]["cold"]["cpu"] = [2, 1, 9][i]
            row["samples"]["switch"]["cpu"] = [5, 8, 1][i]
        table = "\n".join(report.comparison_table({"jobs": [job]}))
        self.assertIn("| ripgrep | Build → test --no-run | 9.000 s |", table)
        self.assertIn("| ripgrep | Build → test --no-run | 2.000 s |", table)

    def test_readme_uses_a_shared_log_scale_and_the_same_workloads_in_both_tiers(self):
        for tier in ("quick", "weekly"):
            with self.subTest(tier=tier):
                jobs = [job_for(**entry, tier=tier) for entry in suite.matrix(tier)]
                for row in jobs[0]["rows"]:
                    row["samples"]["fresh"]["cpu"] = 7 if row["tool"] == "cargo" else 3
                item = {
                    "jobs": jobs,
                    "tier": tier,
                    "date": "2026-12-28",
                    "sha": "local",
                }
                svg = ET.fromstring(report.summary_svg(item))
                rows = svg.findall("{*}g[@transform]")
                self.assertEqual(
                    [row.findtext("{*}text") for row in rows],
                    ["ripgrep", "omp-diff", "Stress, 4 workers"],
                )
                # Equal spacing between 8, 4 and 2 CPU seconds.
                upstream = [float(row.find("{*}circle").get("cx")) for row in rows]
                fork = [float(row.find("{*}rect").get("x")) + 5 for row in rows]
                self.assertGreater(upstream[0], fork[0])
                self.assertAlmostEqual(upstream[0] - fork[0], fork[0] - upstream[1], places=2)
                self.assertEqual(upstream[1:], fork[1:])
                self.assertFalse(svg.findall(".//{*}path"))
                self.assertFalse(svg.findall(".//{*}line"))
                # Separated points share a baseline. Ties keep both marks visible.
                for i, row in enumerate(rows):
                    circle = float(row.find("{*}circle").get("cy"))
                    square = float(row.find("{*}rect").get("y")) + 5
                    if i == 0:
                        self.assertEqual(circle, square)
                    else:
                        self.assertGreater(abs(circle - square), 10)
                self.assertIn("log scale", "".join(svg.itertext()))
                self.assertIn("CPU ratio", "".join(svg.itertext()))
                self.assertIn("Casita provider", svg.findtext("{*}desc"))
                self.assertNotIn("fonts.googleapis.com", report.summary_svg(item))

    def test_readme_omits_unpaired_or_missing_headlines(self):
        job = job_for()
        job["rows"] = [r for r in job["rows"] if r["tool"] != "casita"]
        item = {"jobs": [job], "tier": "candidate", "date": "2026-12-28", "sha": "local"}
        for jobs in ([job], [], [job_for("ripgrep", "check", "weekly")]):
            svg = ET.fromstring(report.summary_svg(dict(item, jobs=jobs)))
            self.assertIn("No paired headline workloads", svg.findtext("{*}desc"))
            self.assertFalse(svg.findall("{*}circle"))
            self.assertFalse(svg.findall("{*}g[@transform]"))

    def test_reruns_replace_and_tiers_survive_independently(self):
        previous = [{"tier": "quick", "run": str(i), "sha": "local"} for i in range(12)]
        weekly = {"tier": "weekly", "run": "20", "sha": "local"}
        rerun = dict(previous[-1], sha="a" * 40)
        history = report.merge(report.merge(previous, weekly), rerun)
        self.assertEqual(len(history), 11)
        self.assertEqual(history[0], rerun)
        self.assertEqual(history[-1], weekly)

    def test_readme_keeps_the_latest_weekly_after_a_quick_run(self):
        def item(tier, run):
            return {
                "tier": tier, "run": run, "date": "2026-12-29", "sha": "local",
                "jobs": [job_for(tier=tier)],
            }

        latest = item("weekly", "20")
        quick = item("quick", "21")
        archive = report.merge([item("weekly", "9"), latest], quick)
        self.assertIs(report.readme_run(archive), latest)
        self.assertIs(report.readme_run([quick]), quick)
        with tempfile.TemporaryDirectory() as directory:
            site = Path(directory)
            report.render(site, archive)
            self.assertEqual((site / "summary.svg").read_text(), report.summary_svg(latest))
            self.assertEqual(json.loads((site / "history.json").read_text()), archive)

    def test_report_embeds_and_escapes_run_data(self):
        item = {
            "tier": "quick",
            "date": "2026-12-28",
            "sha": "local",
            "run": "0",
            "jobs": [job_for()],
            "note": "</script><script>throw 1</script>",
        }
        with tempfile.TemporaryDirectory() as directory:
            site = Path(directory)
            report.render(site, [item])
            html = (site / "index.html").read_text()
            self.assertNotIn(item["note"], html)
            data = html.split('<script type="application/json" id="data">')[1]
            payload = json.loads(data.split("</script>")[0])
            self.assertEqual(payload, {"history": [item], "tools": suite.TOOLS})
            self.assertIn("fonts.googleapis.com/css2?family=IBM+Plex+Sans", html)
            self.assertNotIn("data:font/", html)
            self.assertNotIn("Design preview", html)
            self.assertIn('name="color-scheme" content="only light"', html)
            self.assertNotIn("prefers-color-scheme: dark", html)
            self.assertEqual(json.loads((site / "history.json").read_text()), [item])
            svg = ET.parse(site / "summary.svg")
            self.assertIn("1.00×", "".join(svg.getroot().itertext()))
