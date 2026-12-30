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

import fixtures
import reference
import suite

HERE = Path(__file__).resolve().parent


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
    require(job.get("contract") == reference.contract(), "wrong benchmark contract")
    if suite.needs_all_targets(tier, name, case):
        archives = job.get("all_target_archives")
        require(type(archives) is int and archives > 0, "missing all-target inputs")
    else:
        require("all_target_archives" not in job, "unexpected all-target inputs")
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
    prefix = [suite.launcher(row["tool"])]
    if row["tool"] in suite.VIRTUAL:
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


def validate_storage(row, name, case):
    tool = row["tool"]
    require(row["cold_provider_socket"] is (tool in suite.CASITA), "wrong provider socket")
    if tool in suite.CORE:
        require(row["cold_build_cache"] is (tool in suite.CACHED), "wrong build cache state")
    provider = "" if tool in suite.LOCAL else None
    trim = "all" if tool in suite.CACHED else None
    require(row["provider_override"] == provider, "wrong provider")
    require(row["dev_trim_paths"] == trim, "wrong trim setting")
    if case not in suite.REUSE:
        command = [suite.launcher(tool)]
        if tool in suite.VIRTUAL:
            command.append("-Zvirtual-paths")
        if tool in suite.REPLAY:
            command.extend(["vfs", "--replay", row["graph"]])
            if tool == "receipt":
                command.append("--reuse-check")
            command.append("--")
        command.extend(suite.PROJECTS[name].command(case))
        if tool not in suite.REPLAY:
            command.append("--locked")
        require(row["command"] == command, "wrong trial command")
    if tool in suite.CACHED and case != "release":
        require(row["diagnostic_source"] == "-Zbuild-cache-report", "wrong diagnostic source")
        require(row["adopted_virtual_layout"] is (tool in suite.VIRTUAL), "wrong layout")
        writable = True if tool in suite.CASITA else None
        require(row["storage_writable"] is writable, "wrong storage diagnostics")
        require(row["diagnostics"], "missing reuse check")
        compiled = row.get("compiler_installs")
        total = row["diagnostics"].get("installed")
        require(
            type(compiled) is int and type(total) is int and 0 < compiled <= total,
            "no cache installations confirmed",
        )
    else:
        fields = {
            "adopted_virtual_layout", "storage_writable", "diagnostics",
            "compiler_installs", "diagnostic_source",
        }
        require(fields.isdisjoint(row), "unexpected cache diagnostics")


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
        validate_storage(row, name, case)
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
    if case == "repeat":
        require(
            type(row["metadata_value"]) is int and row["metadata_value"] == fixtures.LIBRARIES,
            "wrong repeat metadata",
        )
        sample = row["samples"]["noop"]
        checks = sample.get("checks", [])
        require(
            len(checks) == suite.REPEATS
            and all(type(v) in (float, int) and math.isfinite(v) and v > 0 for v in checks),
            "missing repeated checks",
        )
        if tool in suite.REPLAY:
            require(
                isinstance(row["graph"], str)
                and row["graph"]
                and type(row["export_seconds"]) in (float, int)
                and math.isfinite(row["export_seconds"])
                and row["export_seconds"] > 0,
                "missing graph export",
            )
        if tool == "receipt":
            hits = sample.get("receipt_hits")
            require(type(hits) is int and hits == suite.REPEATS, "missing receipt hits")
    if case == "worktree" and suite.PROJECTS[name].test_filter:
        require(isinstance(row["preserved_mtime"], bool), "missing mtime check")
        if tool in suite.CACHED:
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
            all(type(v) in (float, int) and math.isfinite(v) and v > 0 for v in values),
            "invalid measurement",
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
        if suite.needs_all_targets(job["tier"], project, case):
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
    archive = {tier: [] for tier in suite.PUBLISHED}
    for item in [current, *history]:
        tier, run = item["tier"], item["run"]
        require(re.fullmatch(r"[0-9]+", run) and tier in suite.PUBLISHED, "bad archive key")
        require(re.fullmatch(r"[0-9a-f]{40}|local", item["sha"]), "bad revision")
        bucket = archive[tier]
        if all(old["run"] != run for old in bucket):
            bucket.append(item)
    return [
        item
        for bucket in archive.values()
        for item in sorted(bucket, key=lambda x: int(x["run"]), reverse=True)[:10]
    ]


def paired_times(job, phases, metric):
    """Only compare complete series. Older runs have fewer configurations."""
    rounds = {row["round"] for row in job["rows"]}
    times = {}
    for row in job["rows"]:
        tool = row["tool"]
        if tool in suite.CORE + suite.REPLAY and row["status"] == "ok":
            total = sum(row["samples"][phase][metric] for phase in phases)
            times.setdefault(tool, {})[row["round"]] = total
    return {tool: values for tool, values in times.items() if values.keys() == rounds}


def ratio(times, base, tool):
    return median(value / times[tool][i] for i, value in times[base].items())


def score_phases(case: str) -> tuple[str, ...]:
    """Phases to add within a round before comparing configurations."""
    if case in suite.REUSE:
        return ("cold", "switch")
    if case == "repeat":
        return ("noop",)
    if case in ("check", "release"):
        return ("cold",)
    return ("fresh", "first")


def phase_label(case):
    if case in suite.REUSE:
        label = case.capitalize().replace("-", " → ")
        if case == "build-test":
            label += " --no-run"
        return label
    if case == "repeat":
        return "Repeated check"
    if case in ("check", "release"):
        return f"Cold {case}"
    return "New worktree + first edit"


def workload(job):
    case = job["case"]
    return f"Stress, {case} workers" if case.isdigit() else job["project"]


def comparison_table(item):
    labels = {
        "cargo": "Upstream Cargo",
        "bare": "Default",
        "local": "Built-in CAS · physical",
        "local-virtual": "Built-in CAS · virtual",
        "casita": "Casita · physical",
        "virtual": "Casita · virtual",
    }
    yield "### Paired CPU and wall times\n"
    yield (
        "Fork columns show **pveierland/cargo** in each configuration. "
        "Times are medians. Ratios are median per-round upstream / fork times. "
        "Above 1× favors the fork. Below 1× favors upstream. "
        "Choose a physical and virtual pair in the interactive report to compare layouts directly."
    )
    for metric, title in (("cpu", "CPU time"), ("wall", "Wall time")):
        rows = []
        for job in item["jobs"]:
            case = job["case"]
            times = paired_times(job, score_phases(case), metric)
            rows.append((workload(job), phase_label(case), times))
        tools = [t for t in suite.CORE if any(t in times for _, _, times in rows)]
        yield f"\n#### {title}\n"
        yield "| Workload | Phase | " + " | ".join(labels[t] for t in tools) + " |"
        yield "|---|---|" + "---:|" * len(tools)
        for name, label, times in rows:
            values = []
            for tool in tools:
                if tool not in times:
                    values.append("—")
                    continue
                seconds = median(times[tool].values())
                value = f"{seconds:.5f} s" if seconds < 0.1 else f"{seconds:.3f} s"
                if tool != "cargo" and "cargo" in times:
                    value += f" ({ratio(times, 'cargo', tool):.2f}×)"
                values.append(value)
            yield f"| {name} | {label} | " + " | ".join(values) + " |"
        for _, _, times in rows:
            if "replay" in times and "receipt" in times:
                yield (
                    "\nOn the exported graph, **pveierland/cargo** used "
                    f"{median(times['replay'].values()):.3f} s per check for replay and "
                    f"{median(times['receipt'].values()):.3f} s for verified replay "
                    f"({ratio(times, 'replay', 'receipt'):.2f}× replay / verified)."
                )


def overview(item):
    """Use the same paired CPU times as the default sidebar comparison."""
    for job in item["jobs"]:
        if job["project"] not in suite.HEADLINE or job["case"] not in ("worktree", "4"):
            continue
        times = paired_times(job, score_phases(job["case"]), "cpu")
        if "cargo" in times and "casita" in times:
            yield (
                workload(job),
                median(times["cargo"].values()),
                median(times["casita"].values()),
                ratio(times, "cargo", "casita"),
            )


def summary_svg(item):
    rows = list(overview(item))
    top, row_height = 111, 40
    bottom = top + row_height * len(rows)
    height = bottom + 6 if rows else 74
    cargo, fork = "#23588a", "#b43a0b"
    stamp = f"{item['tier'].upper()} · {item['date'][:10]} · {item['sha'][:8]}"
    description = (
        "Median CPU seconds for upstream Cargo and pveierland/cargo with the Casita provider "
        "and physical paths. Circles show upstream CPU, squares show fork CPU. "
        "Ratios are medians of per-round upstream / fork CPU times."
        if rows else "No paired headline workloads in this run."
    )
    parts = [
        f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 900 {height}"
  width="900" height="{height}" role="img" aria-labelledby="title description"
  font-family="system-ui, sans-serif" font-size="15" fill="#172737"
  style="font-variant-numeric:tabular-nums">
  <title id="title">New worktree + first edit</title>
  <desc id="description">{description}</desc>
  <rect width="900" height="{height}" rx="10" fill="white"/>
  <text x="18" y="27" font-size="20" font-weight="600">New worktree + first edit</text>
  <text x="882" y="26" font-size="13" fill="#495e70" text-anchor="end">{escape(stamp)}</text>
"""
    ]
    if not rows:
        parts.append(f'  <text x="18" y="54">{description}</text>')
        return "\n".join([*parts, "</svg>"])

    parts.append(f"""  <circle cx="24" cy="50" r="5" fill="{cargo}"/>
  <text x="37" y="55">Upstream Cargo</text>
  <rect x="201" y="45" width="10" height="10" fill="{fork}"/>
  <text x="219" y="55">pveierland/cargo · Casita provider · physical paths</text>""")

    # One positive log scale across workloads, with 1–2–5 ticks for short ranges.
    seconds = [value for _, a, b, _ in rows for value in (a, b)]
    low = math.floor(math.log10(min(seconds)))
    high = max(low + 1, math.ceil(math.log10(max(seconds))))
    step = math.ceil((high - low) / 5)
    ticks = [
        n * 10**i
        for i in range(low, high, step)
        for n in ((1, 2, 5) if high - low <= 2 else (1,))
    ] + [10**high]

    def x(value):
        return 180 + 365 * (math.log10(value) - low) / (high - low)

    parts.append(f"""  <rect x="586" y="65" width="296" height="{bottom - 65}" fill="#eff6fb"/>
  <g fill="#43596d" font-size="13">
    <text x="18" y="102">Workload</text>
    <text x="362" y="81" text-anchor="middle" font-weight="600">Median CPU seconds · log scale</text>
    <g text-anchor="end" font-weight="600">
      <text x="680" y="102" fill="{cargo}">Upstream</text>
      <text x="769" y="102" fill="{fork}">Fork</text>
      <text x="870" y="102">CPU ratio</text>
    </g>""")
    for tick in ticks:
        parts.append(f'    <text x="{x(tick):g}" y="102" text-anchor="middle">{tick:g}</text>')
    parts.append("  </g>")
    for i, (label, upstream, candidate, paired) in enumerate(rows):
        a, b = x(upstream), x(candidate)
        # Keep both marks visible even when the measurements coincide.
        offset = 6 if abs(a - b) < 12 else 0
        parts.append(f"""  <g transform="translate(0 {top + i * row_height})">
    <text x="18" y="25">{escape(label)}</text>
    <circle cx="{a:g}" cy="{20 - offset}" r="5" fill="{cargo}"/>
    <rect x="{b - 5:g}" y="{15 + offset}" width="10" height="10" fill="{fork}"/>
    <g text-anchor="end">
      <text x="680" y="25">{upstream:.3f}</text>
      <text x="769" y="25">{candidate:.3f}</text>
      <text x="870" y="25" font-weight="600">{paired:.2f}×</text>
    </g>
  </g>""")
    parts.append("</svg>")
    return "\n".join(parts)


def readme_run(history):
    """Match the README's weekly link, falling back to the first available run."""
    return next((run for run in history if run["tier"] == "weekly"), history[0])


def render(site, history):
    site.mkdir(parents=True, exist_ok=True)
    data = json.dumps(history, allow_nan=False, separators=(",", ":"))
    (site / "history.json").write_text(data)
    (site / "summary.svg").write_text(summary_svg(readme_run(history)))
    # Serve a fully functional local preview even under file://.
    payload = json.dumps(
        {"history": history, "tools": suite.TOOLS},
        allow_nan=False,
        separators=(",", ":"),
    ).replace("<", r"\u003c")
    html = (HERE / "index.html").read_text()
    html = html.replace("/*STYLE*/", (HERE / "style.css").read_text())
    html = html.replace("/*CHART*/", (HERE / "chart.js").read_text())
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
    parser.add_argument("tier", choices=suite.TIERS)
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
    previous = []
    if args.history:
        try:
            previous = json.loads(args.history.read_text())
        except (OSError, ValueError, RecursionError):
            if args.tier != "candidate":
                raise
    # Candidates are standalone artifacts. Never merge their rows with Pages.
    candidate = args.tier == "candidate"
    render(args.site, [current] if candidate else merge(previous, current))
    print("\n".join(comparison_table(current)))
    if candidate:
        context = reference.summary(current, previous)
        if not context:
            context = "No compatible weekly peer results are available for this candidate."
        (args.site / "reference.md").write_text(context + "\n")
        print("\n" + context)
    rows = [row for job in current["jobs"] for row in job["rows"]]
    excluded = sum(row["status"] != "ok" for row in rows)
    print(
        f"\n{excluded} of {len(rows)} trials excluded. "
        f"{probe_summary(rows)} "
        "See the benchmark-report artifact for details."
    )
