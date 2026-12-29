"""Manual measurements use a closed subset of the weekly plan."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import report
import suite
from test_benchmarks import job_for


class CandidateTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(
            os.environ, BENCH_VARIANTS="", BENCH_WORKLOADS="", GITHUB_SHA="local", GITHUB_RUN_ID="1"
        ))

    def test_defaults_and_full_field(self):
        weekly = suite.matrix("weekly")
        for variants, count in (("", 256), ("all", 502), ("bare", 174)):
            os.environ["BENCH_VARIANTS"] = variants
            self.assertEqual(suite.matrix("candidate"), weekly)
            total = 0
            for job in weekly:
                tools = suite.tools("candidate", **job)
                self.assertEqual(
                    suite.needs_all_targets("candidate", **job),
                    suite.needs_all_targets("weekly", **job),
                )
                self.assertEqual(tools[0], "cargo")
                self.assertTrue(set(tools).isdisjoint(suite.CACHES + suite.COMPILERS))
                self.assertEqual(set(tools) & set(suite.REPLAY),
                                 set(suite.REPLAY) if job["case"] == "repeat" else set())
                rounds = suite.rounds("weekly", **job)
                self.assertEqual(suite.rounds("candidate", **job), rounds)
                total += rounds * len(tools)
            self.assertEqual(total, count)

    def test_exact_plan_is_independent_of_inputs_order(self):
        os.environ.update(
            BENCH_VARIANTS="local-virtual, bare,local",
            BENCH_WORKLOADS="regex-client, ripgrep/build-check, worktree-stress/4",
        )
        selected = [
            ("ripgrep", "build-check"), ("worktree-stress", "4"),
            ("regex-client", "build-check"), ("regex-client", "check-build"),
        ]
        self.assertEqual(
            [(j["project"], j["case"]) for j in suite.matrix("candidate")], selected
        )
        self.assertEqual(suite.candidate_tools(), ("cargo", "bare", "local", "local-virtual"))
        self.assertEqual(len(suite.matrix("weekly")), 20)
        self.assertEqual(len(suite.matrix("quick")), 6)

    def test_reject_bad_selections_before_builds(self):
        for variable, values in (
            ("BENCH_VARIANTS", ("cargo", "mitts", "local,local", "bare,", "all,virtual", "replay")),
            ("BENCH_WORKLOADS", ("ripgrep, ripgrep/check", "cargo/check", "unknown", "repeat-check,")),
        ):
            for value in values:
                with (
                    self.subTest(value=value),
                    patch.dict(os.environ, {variable: value}),
                    self.assertRaises(ValueError),
                ):
                    suite.matrix("candidate")
        os.environ["BENCH_VARIANTS"] = "bare"
        for tier in suite.PUBLISHED:
            result = subprocess.run(
                [sys.executable, suite.__file__, tier], check=False, capture_output=True, text=True
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("only to the candidate", result.stderr)

    def test_selection_and_evidence_cannot_be_changed_by_the_artifact(self):
        os.environ.update(BENCH_VARIANTS="local", BENCH_WORKLOADS="ripgrep/worktree")
        job = job_for("ripgrep", "worktree", "candidate")
        report.validate(job, "candidate", "local", "1")
        report.validate_collection([job])
        other = job_for("ripgrep", "release", "candidate")
        with self.assertRaisesRegex(ValueError, "unexpected job"):
            report.validate(other, "candidate", "local", "1")
        with (
            patch.dict(os.environ, BENCH_VARIANTS="virtual"),
            self.assertRaisesRegex(ValueError, "unexpected trial"),
        ):
            report.validate(job, "candidate", "local", "1")
        job["contract"] = "changed"
        with self.assertRaisesRegex(ValueError, "benchmark contract"):
            report.validate(job, "candidate", "local", "1")

    def test_candidate_history_is_advisory_and_never_published(self):
        os.environ.update(BENCH_VARIANTS="bare", BENCH_WORKLOADS="repeat-check")
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        samples, site = root / "samples", root / "site"
        samples.mkdir()
        job = job_for("repeat-check", "repeat", "candidate")
        (samples / "repeat-check-repeat.json").write_text(json.dumps(job))
        prior = root / "prior.json"
        args = [
            sys.executable, report.__file__, "candidate", "--samples", samples,
            "--site", site, "--history", prior,
        ]
        for data in ("[", "null", '[{"tier": "weekly", "run": "777"}]'):
            prior.write_text(data)
            output = subprocess.check_output(args, text=True)
            self.assertIn("No compatible weekly peer", output)
            self.assertIn((site / "reference.md").read_text().strip(), output)
            current, = json.loads((site / "history.json").read_text())
            self.assertEqual(current["tier"], "candidate")
            self.assertEqual(current["jobs"], [job])
            with self.assertRaisesRegex(ValueError, "bad archive key"):
                report.merge([], current)
        with (
            patch.dict(os.environ, BENCH_WORKLOADS="repeat-check,path-generator"),
            self.assertRaisesRegex(ValueError, "matrix incomplete"),
        ):
            report.collect(samples, "candidate")
