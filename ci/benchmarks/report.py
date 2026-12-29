"""Validate a complete run and render a bounded Pages archive."""

import argparse
import json
import math
import os
import re
import reprlib
from datetime import UTC, datetime
from html import escape
from pathlib import Path
from statistics import median

import suite

HERE = Path(__file__).resolve().parent
TIERS = ("quick", "weekly")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def validate(job, tier, sha, run):
    name, case = job["project"], job["case"]
    require(
        (job["tier"], job["sha"], job["run"]) == (tier, sha, run), "mixed workflow runs"
    )
    require(
        {"project": name, "case": case} in suite.matrix(tier),
        f"unexpected job {name} {case}",
    )
    require(job["revision"] == suite.PROJECTS[name].revision, "wrong revision")
    if case in suite.REUSE:
        archives = job.get("all_target_archives")
        require(type(archives) is int and archives > 0, "missing all-target inputs")
    count = suite.rounds(tier, name, case)
    expected = {
        (tool, i + 1) for tool in suite.tools(tier, name, case) for i in range(count)
    }
    baselines = {}
    for i, row in enumerate(job["rows"], 1):
        require(
            isinstance(row, dict)
            and isinstance(row.get("tool"), str)
            and type(row.get("round")) is int,
            f"malformed trial in {name} {case} at row {i}",
        )
        if row["tool"] == "cargo":
            baselines[row["round"]] = row
    # Check the Cargo baselines before comparing any later or earlier row.
    for number in range(1, count + 1):
        if ("cargo", number) in expected:
            require(
                number in baselines,
                f"missing baseline for {name} {case} / cargo / round {number}",
            )
    for row in sorted(job["rows"], key=lambda row: row["tool"] != "cargo"):
        trial = f"{name} {case} / {row['tool']} / round {row['round']}"
        try:
            validate_trial(row, name, case, expected, baselines)
        except (AttributeError, KeyError, TypeError, ValueError) as error:
            raise ValueError(f"{error} for {trial}") from error
    require(not expected, f"missing trials {expected}")
    if case == "repeat":
        require(
            len({r["graph"] for r in job["rows"] if r["tool"] in suite.REPLAY}) == 1,
            "inconsistent replay graph",
        )


def validate_reuse(row, name, case):
    sequence = suite.reuse_sequence(case)
    # The raw worker writes both maps as it executes each step.
    require(list(row["commands"]) == list(sequence), "wrong command sequence")
    require(list(row["samples"]) == list(sequence), "wrong sample sequence")
    require(row["command"] == row["commands"]["cold"], "wrong first command")
    prefix = [suite.reuse_launcher(row["tool"])]
    if row["tool"] == "virtual":
        prefix.append("-Zvirtual-paths")
    for phase, verb in sequence.items():
        expected = [*prefix, *suite.PROJECTS[name].reuse_command(verb), "--locked"]
        require(row["commands"][phase] == expected, f"wrong command for {phase}")
        sample = row["samples"][phase]
        total, fresh = sample["artifacts"], sample["fresh_artifacts"]
        require(
            type(total) is int and type(fresh) is int and total > 0 and 0 <= fresh <= total,
            f"invalid artifact counts for {phase}",
        )
        root = sample["root_fresh"]
        require(
            type(root) is bool and 0 <= fresh - int(root) < total,
            f"inconsistent root freshness for {phase}",
        )
        if "program_fresh" in sample:
            # Some tools also report and build the ordinary executable
            # when compiling its tests. Both products count in the totals.
            program = sample["program_fresh"]
            require(
                verb == "test"
                and type(program) is bool
                and 0 <= fresh - int(root) - int(program) <= total - 2,
                f"inconsistent program freshness for {phase}",
            )
            if phase == "edit_test":
                require(not program, "test reported the edited program as fresh")
        if phase in ("edit_check", "edit_test") or (
            case == "build-test"
            and phase == "edit_build"
            and row["samples"]["edit_test"].get("program_fresh") is not False
        ):
            require(not root, f"{phase} reported the edited binary as fresh")
    for metric in ("wall", "cpu"):
        value = row["between_commands"][metric]
        require(
            type(value) in (float, int) and math.isfinite(value) and value >= 0,
            f"invalid {metric} time between commands",
        )
    require(row["checked_error"] is True, "missing error probe")
    return set(sequence)


def validate_trial(row, name, case, expected, baselines):
    tool = row["tool"]
    key = (tool, row["round"])
    require(key in expected, f"duplicate or unexpected trial {key}")
    expected.remove(key)
    if row["status"] != "ok":
        require(
            tool not in suite.CORE + suite.REPLAY
            and row["status"] in ("invalid", "error"),
            f"failed trial {key} ({row.get('reason', row['status'])})",
        )
        return
    if tool in suite.CORE + suite.REPLAY:
        virtual = tool == "virtual" or tool in suite.REPLAY
        require(("-Zvirtual-paths" in row["command"]) == virtual, "wrong layout")
    if case not in ("check", "repeat"):
        require(
            row["output"] == baselines[row["round"]]["output"], "mismatched output"
        )
    phases = {"cold"}
    if case != "release":
        if case in suite.REUSE:
            phases = validate_reuse(row, name, case)
            if case == "build-test":
                require(row["checked_cfg_build"] is True, "missing ordinary cfg probe")
                require(
                    re.fullmatch("[0-9a-f]{64}", row["test_inventory"])
                    and row["test_inventory"] == baselines[row["round"]]["test_inventory"],
                    "wrong test inventory",
                )
        else:
            phases.update(("fresh", "noop"))
            if case not in ("check", "repeat"):
                phases.update(("first", "second", "revert"))
            if case.isdigit() and tool != "shared":
                phases.update(("parallel_edit", "parallel_revert"))
        if tool in suite.CASITA:
            require(row["diagnostics"], "missing reuse check")
            compiled = row.get("compiler_installs")
            total = row["diagnostics"].get("installed")
            require(
                type(compiled) is int and type(total) is int and 0 < compiled <= total,
                "no cache installations confirmed",
            )
    if case == "repeat":
        sample = row["samples"]["noop"]
        checks = sample.get("checks", [])
        require(
            len(checks) == suite.REPEATS
            and all(math.isfinite(value) and value > 0 for value in checks),
            "missing repeated checks",
        )
        if tool in suite.REPLAY:
            require(
                row["graph"]
                and row["graph"] in row["command"]
                and math.isfinite(row["export_seconds"])
                and row["export_seconds"] > 0,
                "missing graph export",
            )
            require(
                ("--reuse-check" in row["command"]) == (tool == "receipt"),
                "wrong replay mode",
            )
        if tool == "receipt":
            require(
                sample.get("receipt_hits") == suite.REPEATS, "missing receipt hits"
            )
    if case == "worktree" and suite.PROJECTS[name].test_filter:
        require(isinstance(row["preserved_mtime"], bool), "missing mtime check")
        if tool in suite.CASITA:
            require(row["preserved_mtime"], "preserved-mtime probe failed")
    require(row["samples"].keys() == phases, "missing or extra phase")
    for phase, sample in row["samples"].items():
        width = (
            int(case)
            if case.isdigit()
            and phase in ("cold", "parallel_edit", "parallel_revert")
            else 1
        )
        require(len(sample["workers"]) == width, "wrong worker count")
        values = [sample["wall"], sample["cpu"], *sample["workers"]]
        if phase in ("cold", "fresh", "switch"):
            values.append(sample["disk"])
        require(
            all(math.isfinite(v) and v > 0 for v in values), "invalid measurement"
        )


def workflow():
    return os.getenv("GITHUB_SHA", "local"), os.getenv("GITHUB_RUN_ID", "0")


def validate_collection(jobs):
    """Check trial order and input pins for one job or an entire new run."""
    pins = {}
    for job in jobs:
        project, case = job["project"], job["case"]
        label = f"{project} {case}"
        tools = suite.tools(job["tier"], project, case)
        count = suite.rounds(job["tier"], project, case)
        expected = [
            (tool, i + 1)
            for i in range(count)
            for tool in suite.trial_order(tools, case, i, count)
        ]
        actual = [(r["tool"], r["round"]) for r in job["rows"]]
        require(actual == expected, f"wrong trial order for {label}")

        versions = job.get("versions")
        require(isinstance(versions, dict), f"missing versions for {label}")
        used = {r["tool"] for r in job["rows"] if r["status"] == "ok"}
        peers = used.intersection(suite.CACHES + suite.COMPILERS) - {"shared"}
        # Compare reported pins even for excluded peers. Local core-only jobs
        # need not install the other tools.
        required = peers | {"cargo", "fork", "casita", "bwrap"}
        values = {f"version {t}": versions.get(t) for t in sorted(versions.keys() | required)}
        values["rustc"] = job.get("rustc")
        values["environment"] = job.get("environment")
        values[f"lock {project}"] = job.get("lock")
        for key, value in values.items():
            require(isinstance(value, str) and value.strip(), f"missing {key} for {label}")
        if case in suite.REUSE:
            values[f"archives {project}"] = job["all_target_archives"]
        for key, value in values.items():
            first, prior = pins.setdefault(key, (label, value))
            if prior != value:
                display = reprlib.Repr()
                display.maxstring = 512
                raise ValueError(
                    f"mixed {key} for {first} ({display.repr(prior)}) "
                    f"and {label} ({display.repr(value)})"
                )


def collect(directory, tier):
    sha, run = workflow()
    jobs = {}
    for path in sorted(directory.glob("*.json")):
        job = json.loads(path.read_text())
        key = (job["project"], job["case"])
        require(key not in jobs, f"duplicate job {key}")
        validate(job, tier, sha, run)
        jobs[key] = job
    keys = [(entry["project"], entry["case"]) for entry in suite.matrix(tier)]
    require(set(keys) == jobs.keys(), "matrix incomplete")
    validate_collection(jobs.values())
    return {
        "tier": tier,
        "sha": sha,
        "run": run,
        "date": datetime.now(UTC).isoformat(),
        "jobs": [jobs[k] for k in keys],
    }


def merge(history, current):
    # The workflow serializes publishers. A rerun replaces its own entry.
    archive = {tier: [] for tier in TIERS}
    for item in [current, *history]:
        tier, run = item["tier"], item["run"]
        require(re.fullmatch(r"[0-9]+", run) and tier in TIERS, "bad archive key")
        require(re.fullmatch(r"[0-9a-f]{40}|local", item["sha"]), "bad revision")
        bucket = archive[tier]
        if all(old["run"] != run for old in bucket):
            bucket.append(item)
    return [
        item
        for bucket in archive.values()
        for item in sorted(bucket, key=lambda x: int(x["run"]), reverse=True)[:10]
    ]


def paired_times(job, phases):
    return {
        tool: {
            row["round"]: sum(row["samples"][phase]["wall"] for phase in phases)
            for row in job["rows"]
            if row["tool"] == tool
        }
        for tool in suite.CORE + suite.REPLAY
    }


def ratio(times, base, tool):
    return median(value / times[tool][i] for i, value in times[base].items())


def overview(item, *, projects=suite.PROJECTS):
    """README and Actions use the same paired wall times as the report."""
    for job in item["jobs"]:
        if job["project"] not in projects or job["case"] not in ("worktree", "4"):
            continue
        times = paired_times(job, ("fresh", "first"))
        label = "Stress, 4 workers" if job["case"] == "4" else job["project"]
        yield (
            label,
            median(times["cargo"].values()),
            median(times["casita"].values()),
            ratio(times, "cargo", "casita"),
        )


def comparison_table(item):
    """Keep the incremental effect of switching layouts visible in Actions."""
    yield "### Paired wall times\n"
    yield "| Workload | Phase | Cargo | Casita | Casita virtual | Cargo / Casita | Casita / virtual |"
    yield "|---|---|---:|---:|---:|---:|---:|"
    for job in item["jobs"]:
        case = job["case"]
        if case in suite.REUSE:
            phases, label = ("cold", "switch"), case.capitalize().replace("-", " → ")
            if case == "build-test":
                label += " --no-run"
        elif case == "repeat":
            phases, label = ("noop",), "Repeated check"
        elif case in ("check", "release"):
            phases, label = ("cold",), f"Cold {case}"
        else:
            phases, label = ("fresh", "first"), "New worktree + first edit"
        name = f"Stress, {case} workers" if case.isdigit() else job["project"]
        times = paired_times(job, phases)
        values = " | ".join(f"{median(times[t].values()):.3f} s" for t in suite.CORE)
        yield (
            f"| {name} | {label} | {values} | {ratio(times, 'cargo', 'casita'):.2f}× "
            f"| {ratio(times, 'casita', 'virtual'):.2f}× |"
        )
    for job in item["jobs"]:
        if job["case"] == "repeat":
            times = paired_times(job, ("noop",))
            yield (
                f"\nLocal graph replay took {median(times['replay'].values()):.3f} s per check. "
                f"Verified replay took {median(times['receipt'].values()):.3f} s "
                f"({ratio(times, 'replay', 'receipt'):.2f}× paired speedup)."
            )


def time_axis(maximum):
    """Use the same zero-based, evenly spaced ticks as the Explorer."""
    target = maximum / 5
    power = 10 ** math.floor(math.log10(target))
    step = next(n * power for n in (1, 2, 2.5, 5, 10) if n * power >= target)
    return step, math.ceil(maximum / step)


def summary_svg(item):
    # Keep the same three workloads when Weekly supplies the first report.
    rows = list(overview(item, projects=suite.HEADLINE))
    step, intervals = time_axis(max(max(base, fork) for _, base, fork, _ in rows))
    left, width = 172, 244
    top, row_height = 60, 31
    bottom = top + row_height * len(rows)
    height = bottom + 31
    scale = width / (intervals * step)
    cargo, casita = "#8a919c", "#d4500c"
    stamp = f"{item['tier'].upper()} · {item['date'][:10]} · {item['sha'][:8]}"
    parts = [
        f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 {height}"
  width="760" height="{height}" role="img" aria-labelledby="title description"
  font-family="IBM Plex Sans, system-ui, sans-serif" font-size="15" fill="#1a1c20"
  style="font-variant-numeric:tabular-nums">
  <title id="title">New worktree + first edit</title>
  <desc id="description">Median wall times in seconds. The upper bar shows Cargo and the lower bar shows Cargo + Casita. Speedup is the median of the per-round ratios.</desc>
  <rect width="760" height="{height}" fill="white"/>
  <text x="16" y="25" font-size="18" font-weight="600">New worktree + first edit</text>
  <g fill="#5b616b" font-size="13">
    <text x="744" y="24" text-anchor="end">{escape(stamp)}</text>
    <text x="16" y="51">Workload</text>
    <rect x="455" y="43" width="13" height="7" fill="{cargo}"/>
    <rect x="532" y="43" width="13" height="7" fill="{casita}"/>
    <g text-anchor="end">
      <text x="514" y="51">Cargo</text>
      <text x="648" y="51">Cargo + Casita</text>
      <text x="744" y="51">Speedup</text>
    </g>"""
    ]
    for i in range(intervals + 1):
        x = left + width * i / intervals
        line = "#9aa1ab" if i == 0 else "#e1e4e8"
        parts.append(f"""    <text x="{x:g}" y="51" text-anchor="middle">{i * step:g}</text>
    <path d="M{x:g} {top}V{bottom}" stroke="{line}"/>""")
    parts.append(f"""  </g>
  <path d="M16 {top}H744" stroke="#9aa1ab"/>""")
    for i, (label, base, fork, ratio) in enumerate(rows):
        y = top + i * row_height
        parts.append(f"""  <g transform="translate(0 {y})">
    <text x="16" y="21">{escape(label)}</text>
    <rect x="{left}" y="7" width="{base * scale:.3f}" height="8" fill="{cargo}"/>
    <rect x="{left}" y="17" width="{fork * scale:.3f}" height="8" fill="{casita}"/>
    <g text-anchor="end">
      <text x="514" y="21">{base:.3f}</text>
      <text x="648" y="21">{fork:.3f}</text>
      <text x="744" y="21" font-weight="600">{ratio:.2f}×</text>
    </g>
    <path d="M16 {row_height}H744" stroke="#e1e4e8"/>
  </g>""")
    parts.append(f"""  <text x="16" y="{bottom + 21}" font-size="13" fill="#5b616b">Median wall time in seconds. Paired speedups above 1× favor Cargo + Casita.</text>
</svg>""")
    return "\n".join(parts)


def render(site, history):
    site.mkdir(parents=True, exist_ok=True)
    data = json.dumps(history, allow_nan=False, separators=(",", ":"))
    (site / "history.json").write_text(data)
    (site / "summary.svg").write_text(summary_svg(history[0]))
    # Serve a fully functional local preview even under file://.
    payload = json.dumps(
        {"history": history, "tools": suite.TOOLS},
        allow_nan=False,
        separators=(",", ":"),
    ).replace("<", r"\u003c")
    html = (HERE / "index.html").read_text()
    html = html.replace("/*STYLE*/", (HERE / "style.css").read_text())
    html = html.replace("/*SCRIPT*/", (HERE / "report.js").read_text())
    (site / "index.html").write_text(html.replace("/*DATA*/", payload))


def probe_summary(rows):
    errors = sum("preserved_mtime_error" in row for row in rows)
    missed = sum(
        row.get("preserved_mtime") is False and "preserved_mtime_error" not in row
        for row in rows
    )
    return (
        f"Preserved-timestamp probe failures total {missed + errors} "
        f"(missed edits {missed}, errors {errors})."
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tier", choices=TIERS)
    parser.add_argument("--samples", type=Path, default=Path("samples"))
    parser.add_argument("--site", type=Path, default=Path("site"))
    parser.add_argument("--history", type=Path)
    parser.add_argument(
        "--validate-job", type=Path, help="check one completed job without rendering"
    )
    args = parser.parse_args()
    if args.validate_job is not None:
        job = json.loads(args.validate_job.read_text())
        validate(job, args.tier, *workflow())
        validate_collection([job])
        raise SystemExit(0)
    current = collect(args.samples, args.tier)
    previous = json.loads(args.history.read_text()) if args.history else []
    render(args.site, merge(previous, current))
    print("\n".join(comparison_table(current)))
    rows = [row for job in current["jobs"] for row in job["rows"]]
    excluded = sum(row["status"] != "ok" for row in rows)
    print(
        f"\n{excluded} of {len(rows)} trials excluded. "
        f"{probe_summary(rows)} "
        "See the benchmark-report artifact for details."
    )
