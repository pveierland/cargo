"""Weekly context is optional and can never supply a live trial."""

import unittest
from copy import deepcopy
from unittest.mock import patch

import reference
import suite
from test_benchmarks import job_for


class ReferenceTests(unittest.TestCase):
    def setUp(self):
        job = job_for("regex-client", "build-check", "weekly")
        job.update(
            contract=reference.contract(), repo=suite.PROJECTS[job["project"]].repo,
            kernel="linux", filesystem="ext4", jobs=4, sha="a" * 40,
        )
        job["versions"].update(reference.peer_pins())
        self.job = job
        self.week = {
            "tier": "weekly",
            "run": job["run"],
            "sha": job["sha"],
            "jobs": [job],
            "date": "2026-12-20T00:00:00+00:00",
        }
        live = deepcopy(job)
        live.update(tier="candidate", run="3", sha="c" * 40)
        live["rows"] = [r for r in live["rows"] if r["tool"] in ("cargo", "bare")]
        live["versions"] = {k: live["versions"][k] for k in ("cargo", "casita", "bwrap")}
        live["versions"]["fork"] = "candidate"
        self.current = {
            "tier": "candidate",
            "date": "2026-12-29T00:00:00+00:00",
            "jobs": [live],
        }

    def test_policy_and_sources_change_contract(self):
        original = reference.Path.read_bytes
        for name in ("peers.sh", "prepare.py", "worker.py", "report.py", "src/main.rs"):
            def edited(path, name=name):
                return original(path) + (b"!" if str(path).endswith(name) else b"")

            with self.subTest(name=name), patch.object(reference.Path, "read_bytes", edited):
                self.assertNotEqual(self.job["contract"], reference.contract())

    def test_latest_per_job_median_of_sums_without_backfilling_peers(self):
        old = deepcopy(self.week)
        old["date"] = "2026-12-19T00:00:00+00:00"
        old["run"] = old["jobs"][0]["run"] = "2"
        for row in self.job["rows"]:
            if row["tool"] == "mitts":
                row["samples"]["cold"]["cpu"] = 9 if row["round"] > 3 else 1
                row["samples"]["switch"]["cpu"] = 9 if row["round"] < 3 else 1
            if row["tool"] == "trucker" and row["round"] == 1:
                row.update(status="invalid", reason="| [link](evil)")
        self.job["versions"]["kache"] = "other"
        text = reference.summary(self.current, [old, self.week])
        self.assertEqual(text, reference.summary(self.current, [self.week, old]))
        self.assertIn("2026-12-20 #1", text)
        self.assertIn("https://github.com/pveierland/cargo/actions/runs/1", text)
        self.assertIn("Mitts 10 / 2", text)
        self.assertIn("Forge (compiler)", text)
        for missing in ("#2", "Trucker", "Kache", "evil", "Casita", "Replay"):
            self.assertNotIn(missing, text)

    def test_timestamp_results_only_apply_to_worktree_probes(self):
        rows = job_for("ripgrep", "worktree", "weekly")
        rows["versions"].update(reference.peer_pins())
        medians = list(reference.peer_medians(rows, reference.peer_pins(), ("fresh", "first")))
        self.assertIn("Mitts (5/5 mtime misses) 2 / 2", medians)
        self.assertFalse(any("preserved_mtime" in r for r in self.job["rows"]))

    def test_worktree_reference_requires_the_same_offline_archives(self):
        weekly = job_for("ripgrep", "worktree", "weekly")
        live = job_for("ripgrep", "worktree", "candidate")
        for job in (weekly, live):
            job.update(repo=suite.PROJECTS["ripgrep"].repo, kernel="linux", filesystem="ext4")
        self.assertTrue(reference.compatible(weekly, live))
        weekly["all_target_archives"] += 1
        self.assertFalse(reference.compatible(weekly, live))
        del weekly["all_target_archives"]
        self.assertFalse(reference.compatible(weekly, live))

    def test_require_exact_context(self):
        for field in (
            "cpu", "jobs", "kernel", "filesystem", "environment", "rustc", "contract",
            "repo", "revision", "lock", "all_target_archives",
        ):
            with self.subTest(field=field), patch.dict(self.job, {field: "other"}):
                self.assertEqual(reference.summary(self.current, [self.week]), "")
        for tool in ("cargo", "casita", "bwrap"):
            with self.subTest(tool=tool), patch.dict(self.job["versions"], {tool: "other"}):
                self.assertEqual(reference.summary(self.current, [self.week]), "")

    def test_untrusted_archive(self):
        for update in (
            {"tier": "quick"}, {"date": "2026-12-14T00:00:00+00:00"},
            {"date": "2026-12-30T00:00:00+00:00"}, {"date": "yesterday"},
            {"run": "1) [link](evil)"}, {"sha": "<img>"}, {"jobs": [None]},
        ):
            with self.subTest(update=update):
                self.assertEqual(reference.summary(self.current, [dict(self.week, **update)]), "")
        del self.job["contract"]
        self.assertEqual(reference.summary(self.current, [None, {}, self.week]), "")

    def test_incomplete_or_nonfinite_measurements(self):
        row = next(r for r in self.job["rows"] if r["tool"] == "mitts")
        for bad in (True, float("nan"), "spoof"):
            with patch.dict(row["samples"]["cold"], cpu=bad):
                self.assertNotIn("Mitts", reference.summary(self.current, [self.week]))
        self.job["rows"].remove(row)
        self.assertEqual(reference.summary(self.current, [self.week]), "")
