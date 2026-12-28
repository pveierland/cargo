"""Small deterministic tests. No compiler, GitHub token or network required."""

import json
import os
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import report
import run
import suite
import worker
from fixtures import FIXTURES


def job_for(project="ripgrep", case="worktree", tier="quick"):
    rows = []
    for i in range(suite.rounds(tier, project, case)):
        for tool in suite.tools(tier, project):
            phases = ["cold"]
            if case != "release":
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
            command = ["cargo"]
            if tool == "virtual" or tool in suite.REPLAY:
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
                    "command": command + suite.PROJECTS[project].command(case),
                    "graph": "graph-id",
                    "export_seconds": 1,
                    "round": i + 1,
                    "tool": tool,
                    "samples": samples,
                    "output": "same",
                    "status": "ok",
                    "preserved_mtime": False,
                    "diagnostics": {"installed": 1},
                }
            )
    return {
        "project": project,
        "case": case,
        "tier": tier,
        "run": "1",
        "sha": "local",
        "rows": rows,
        "revision": suite.PROJECTS[project].revision,
    }


class ServiceTests(unittest.TestCase):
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
    @patch("worker.checked")
    def test_generator_requires_the_expected_path_and_current_schema(self, checked):
        trial = worker.Trial.__new__(worker.Trial)
        trial.name = "path-generator"
        trial.project = suite.PROJECTS[trial.name]
        trial.case = "worktree"
        trial.result = {}
        tree = Path("/work/fresh")
        for trial.tool, path in (("virtual", "/cargo/source"), ("casita", str(tree))):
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
    def test_coverage(self):
        self.assertEqual(len(suite.matrix("quick")), 6)
        self.assertEqual(
            set(suite.tools("weekly", "ripgrep")), set(suite.TOOLS) - set(suite.REPLAY)
        )
        for tier in report.TIERS:
            matrix = suite.matrix(tier)
            self.assertEqual(
                len(matrix), len({(j["project"], j["case"]) for j in matrix})
            )
            for entry in matrix:
                self.assertIn("virtual", suite.tools(tier, entry["project"]))
                job = job_for(**entry, tier=tier)
                report.validate(job, tier, "local", "1")

    def test_fixtures(self):
        for name, generate in FIXTURES.items():
            with self.subTest(name=name), tempfile.TemporaryDirectory() as root:
                generate(Path(root))
                self.assertTrue((Path(root) / suite.PROJECTS[name].source).is_file())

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

    def test_reject_corrupt_or_partial_job(self):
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
        for row in job["rows"]:
            i = row["round"] - 1
            if row["tool"] == "casita":
                row["samples"]["fresh"]["wall"] = [9, 19, 89][i]
            if row["tool"] == "virtual":
                row["samples"]["fresh"]["wall"] = [9, 39, 29][i]
        item = {"jobs": [job, job_for("repeat-check", "repeat")]}
        table = "\n".join(report.comparison_table(item))
        self.assertIn("20.000 s | 30.000 s | 0.10× | 1.00×", table)
        self.assertIn("Verified replay took", table)
        job["rows"] = [r for r in job["rows"] if r["tool"] != "virtual"]
        self.assertEqual(list(report.overview(item)), [("ripgrep", 2, 20, 0.1)])

    def test_pairs_before_aggregation(self):
        job = job_for()
        # Round totals are (10, 20, 90) and (10, 40, 30). The median
        # paired ratio is 1, even though the ratio of medians is 2/3.
        for row, (fresh, first) in zip(
            [r for r in job["rows"] if r["tool"] != "virtual"],
            [(1, 9), (2, 8), (19, 1), (39, 1), (9, 81), (2, 28)],
            strict=True,
        ):
            row["samples"]["fresh"]["wall"] = fresh
            row["samples"]["first"]["wall"] = first
        job["rows"].append(job["rows"].pop(1))
        self.assertEqual(
            list(report.overview({"jobs": [job]})), [("ripgrep", 20, 30, 1)]
        )
        svg = ET.fromstring(
            report.summary_svg(
                {"jobs": [job], "tier": "quick", "date": "2026-12-28", "sha": "local"}
            )
        )
        self.assertIn("1.00×", "".join(svg.itertext()))

    def test_readme_uses_a_shared_time_scale_and_the_same_workloads_in_both_tiers(self):
        for tier in report.TIERS:
            with self.subTest(tier=tier):
                jobs = [job_for(**entry, tier=tier) for entry in suite.matrix(tier)]
                for row in jobs[0]["rows"]:
                    row["samples"]["fresh"]["wall"] = 7 if row["tool"] == "cargo" else 3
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
                bars = [bar for row in rows for bar in row.findall("{*}rect")]
                widths = [float(bar.get("width")) for bar in bars]
                # Median totals are 8 and 4 seconds for ripgrep, 2 elsewhere.
                self.assertGreater(widths[0], 0)
                self.assertEqual(
                    [w / widths[0] for w in widths], [1, 0.5, 0.25, 0.25, 0.25, 0.25]
                )
                self.assertEqual(len({bar.get("x") for bar in bars}), 1)
                self.assertEqual(
                    [bar.get("fill") for bar in bars], ["#8a919c", "#d4500c"] * 3
                )
                self.assertNotIn("fonts.googleapis.com", report.summary_svg(item))

    def test_reruns_replace_and_tiers_survive_independently(self):
        previous = [{"tier": "quick", "run": str(i), "sha": "local"} for i in range(12)]
        weekly = {"tier": "weekly", "run": "20", "sha": "local"}
        rerun = dict(previous[-1], sha="a" * 40)
        history = report.merge(report.merge(previous, weekly), rerun)
        self.assertEqual(len(history), 11)
        self.assertEqual(history[0], rerun)
        self.assertEqual(history[-1], weekly)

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
