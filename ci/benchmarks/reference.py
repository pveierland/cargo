"""Optional weekly context for manual runs. No historical rows enter live scores."""

import hashlib
import math
import re
from datetime import datetime, timedelta
from pathlib import Path
from statistics import median

import suite

HERE = Path(__file__).resolve().parent


def contract():
    """Fail closed across changes to workload, setup, measurement or validation."""
    files = (
        "build.sh", "check_links.py", "environment.nix", "fixtures.py", "hosted.sh",
        "peers.sh", "prepare.py", "reference.py", "report.py", "run.py", "stress.lock",
        "suite.py", "worker.py", *(f"regex-client/{name}" for name in suite.CLIENT_FILES),
    )
    digest = hashlib.sha256()
    for name in files:
        digest.update(name.encode() + b"\0")
        digest.update(hashlib.sha256((HERE / name).read_bytes()).digest())
    return digest.hexdigest()


def compatible(job, live):
    fields = (
        "project", "case", "repo", "revision", "lock", "contract", "environment",
        "rustc", "cpu", "kernel", "filesystem", "jobs",
    )
    # The fork is the variable under test. Candidate jobs don't download peers.
    return (
        all(job[k] == live[k] and type(job[k]) is type(live[k]) for k in fields)
        and job.get("all_target_archives") == live.get("all_target_archives")
        and all(job["versions"][k] == live["versions"][k] for k in ("cargo", "bwrap", "casita"))
    )


def peer_pins():
    script = (HERE / "peers.sh").read_text()
    return dict(re.findall(r"^release (\S+) \S+ (\S+) ", script, re.MULTILINE))


def peer_medians(job, pins, phases):
    for tool in suite.CACHES + suite.COMPILERS:
        rows = [r for r in job["rows"] if r["tool"] == tool]
        if not rows or any(r["status"] != "ok" for r in rows):
            continue
        if tool != "shared" and job["versions"][tool] != pins.get(tool):
            continue
        samples = [[r["samples"][p] for p in phases] for r in rows]
        if any(
            type(sample[metric]) not in (int, float)
            for row in samples for sample in row for metric in ("cpu", "wall")
        ):
            continue
        cpu, wall = (
            median(sum(s[metric] for s in row) for row in samples)
            for metric in ("cpu", "wall")
        )
        if not math.isfinite(cpu) or not math.isfinite(wall):
            continue
        label = suite.TOOLS[tool]
        if tool in suite.COMPILERS:
            label += " (compiler)"
        misses = sum(row.get("preserved_mtime") is False for row in rows)
        if misses:
            label += f" ({misses}/{len(rows)} mtime misses)"
        yield f"{label} {cpu:.4g} / {wall:.4g}"


def summary(current, history):
    """Show at most one compatible, completed weekly job per live workload."""
    # report imports this module to render the candidate summary.
    import report

    if current["tier"] != "candidate" or not isinstance(history, list):
        return ""
    now = datetime.fromisoformat(current["date"])
    digest = contract()
    live = {
        (j["project"], j["case"]): j for j in current["jobs"] if j.get("contract") == digest
    }
    pins = peer_pins()
    latest = {}
    for item in history:
        try:
            if item["tier"] != "weekly" or not isinstance(item["jobs"], list):
                continue
            date = datetime.fromisoformat(item["date"])
            if not timedelta(0) <= now - date <= timedelta(days=14):
                continue
            run, sha = item["run"], item["sha"]
            if not re.fullmatch("[1-9][0-9]{0,19}", run) or not re.fullmatch("[0-9a-f]{40}", sha):
                continue
        except (KeyError, TypeError, ValueError, OverflowError):
            continue
        for job in item["jobs"]:
            try:
                key = job["project"], job["case"]
                if key not in live or not compatible(job, live[key]):
                    continue
                if key in latest and latest[key][0] >= date:
                    continue
                report.validate(job, "weekly", sha, run)
                report.validate_collection([job])
                # Never fill holes from a different week or display archive-supplied labels.
                peers = ", ".join(peer_medians(job, pins, report.score_phases(job["case"])))
                latest[key] = date, run, sha, peers
            except (AttributeError, KeyError, TypeError, ValueError, OverflowError, IndexError):
                continue
    lines = []
    for name, case in live:
        if (name, case) not in latest:
            continue
        date, run, sha, peers = latest[name, case]
        if peers:
            url = f"https://github.com/pveierland/cargo/actions/runs/{run}"
            lines.append(f"| {name} {case} | [{date.date()} #{run}]({url}) {sha[:8]} | {peers} |")
    if not lines:
        return ""
    return "\n".join([
        "### Historical weekly context",
        "",
        "Separate runs within 14 days on matching CPU models. Unpaired and excluded from rankings.",
        "",
        "| Workload | Weekly run and SHA | Peer medians (CPU s / wall s) |",
        "|---|---|---|",
        *lines,
    ])
