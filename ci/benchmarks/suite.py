"""Pinned inputs and the matrix shared by the driver, worker and report."""

import hashlib
import os
from dataclasses import dataclass
from pathlib import Path

import fixtures

REGEX_CLIENT = Path(__file__).with_name("regex-client")
CLIENT_FILES = ("Cargo.toml", "Cargo.lock", "src/main.rs")
# Generated workspace including stress.lock, independent of commit time.
STRESS_TREE = "00d2087eb88bd0a429024b7c3c5bedd204a506c2"
CHECK_PAIRS = ("build-check", "check-build")
REUSE = (*CHECK_PAIRS, "build-test")


def client_revision(root):
    return hashlib.sha256(
        b"\0".join((root / path).read_bytes() for path in CLIENT_FILES)
    ).hexdigest()


def reuse_sequence(case):
    """Switch commands, revisit unchanged source, then exercise one edit."""
    if case == "build-test":
        return {
            "cold": "build",
            "switch": "test",
            "build_again": "build",
            "edit_test": "test",
            "edit_build": "build",
            "repeat_build": "build",
        }
    first, second = case.split("-")
    return {
        "cold": first,
        "switch": second,
        "check_again": "check",
        "edit_check": "check",
        "edit_build": "build",
        "repeat_build": "build",
    }


@dataclass(frozen=True)
class Project:
    repo: str
    revision: str
    binary: str
    source: str
    test_filter: str = ""
    worktree_harness: str = ""

    def command(self, case):
        if case in REUSE:
            return self.reuse_command(reuse_sequence(case)["cold"])
        if case == "repeat":
            return ["check", "--quiet", "--lib", "-p", self.binary]
        if case == "check":
            return ["check", "--workspace", "--all-targets"]
        if case == "release":
            return ["build", "--release", "--bin", self.binary]
        if self.test_filter:
            target = (
                ["-p", "omp-diff", "--lib"]
                if self.binary == "omp_diff"
                else ["--bin", "rg"]
            )
            return ["test", "--no-run", *target]
        if self.binary == "wt-app":
            return ["build", "--workspace"]
        return ["build", "--bin", self.binary]

    def reuse_command(self, verb):
        command = ["test", "--no-run"] if verb == "test" else [verb]
        return [*command, "--bin", self.binary, "--message-format=json"]


PROJECTS = {
    "ripgrep": Project(
        "BurntSushi/ripgrep",
        "669cb4c755db20b26c3af3d923c042ae224c7496",
        "rg",
        "crates/core/main.rs",
        "flags::config::tests::basic",
        worktree_harness="ripgrep-rg_bin_test",
    ),
    "omp-diff": Project(
        "can1357/oh-my-pi",
        "854bb63152b44c9b84b29624fcbbd90de7446596",
        "omp_diff",
        "crates/diff/src/lib.rs",
        "myers_diff_coalesces_interleaved_insertions_and_deletions_across_diagonals",
        worktree_harness="omp-diff-omp_diff_unit_test",
    ),
    "worktree-stress": Project(
        "0xtlt/forge",
        "408956e10c7b52de88b873b952448246f7a2daa5",
        "wt-app",
        "crates/wt-engine/src/lib.rs",
    ),
    "just": Project(
        "casey/just", "2638e9c0941edb1f409da7426fa7842887656973", "just", "src/main.rs"
    ),
    "helix": Project(
        "helix-editor/helix",
        "a05c151bb6e8e9c65ec390b0ae2afe7a5efd619b",
        "hx",
        "helix-term/src/main.rs",
    ),
    "cargo": Project(
        "rust-lang/cargo",
        "547f5f31a464845475af9b51faf3260e3c292762",
        "cargo",
        "src/bin/cargo/main.rs",
    ),
    "rust-analyzer": Project(
        "rust-lang/rust-analyzer",
        "e5e7830640558e323e89c831488a3172b58dc66d",
        "rust-analyzer",
        "crates/rust-analyzer/src/bin/main.rs",
    ),
    "path-generator": Project(
        "pveierland/cargo", fixtures.REVISION, "generator", "schema"
    ),
    "repeat-check": Project(
        "pveierland/cargo",
        fixtures.REVISION,
        f"check{fixtures.LIBRARIES - 1}",
        f"lib{fixtures.LIBRARIES - 1}/src/lib.rs",
    ),
    "regex-client": Project(
        "pveierland/cargo",
        client_revision(REGEX_CLIENT),
        "regex-client",
        "src/main.rs",
    ),
}

PUBLISHED = ("quick", "weekly")
TIERS = (*PUBLISHED, "candidate")
HEADLINE = ("ripgrep", "omp-diff", "worktree-stress")
QUICK = (*HEADLINE, *fixtures.FIXTURES)
LARGE = ("cargo", "rust-analyzer", "helix")
CASITA = ("casita", "virtual")
LOCAL = ("local", "local-virtual")
CACHED = LOCAL + CASITA
CORE = ("cargo", "bare", *CACHED)
REPLAY = ("replay", "receipt")
VIRTUAL = ("local-virtual", "virtual", *REPLAY)
REPEATS = 5
CACHES = ("shared", "sccache", "kache", "trucker", "mbx", "mitts")
COMPILERS = ("forge", "whizzler")
TOOLS = {
    "cargo": "Upstream Cargo",
    "bare": "pveierland/cargo",
    "local": "pveierland/cargo · Built-in CAS",
    "local-virtual": "pveierland/cargo · Built-in CAS · virtual",
    "casita": "pveierland/cargo · Casita",
    "virtual": "pveierland/cargo · Casita · virtual",
    "replay": "pveierland/cargo · Graph replay · virtual",
    "receipt": "pveierland/cargo · Verified check replay · virtual",
    "shared": "Upstream Cargo · shared target directory",
    "sccache": "sccache",
    "kache": "Kache",
    "trucker": "Trucker",
    "mbx": "Mr Boxington",
    "mitts": "Mitts",
    "forge": "Forge",
    "whizzler": "Whizzler",
}


def cases(tier, project):
    """Independent sequences. Scale on the bounded fixture, not on eight copies of Cargo."""
    weekly = tier in ("weekly", "candidate")
    if project == "regex-client":
        return list(CHECK_PAIRS) if weekly else []
    if project == "repeat-check":
        return ["repeat"]
    if project == "worktree-stress":
        return ["2", "4", "8"] if weekly else ["2", "4"]
    result = ["worktree"]
    if weekly and project in ("ripgrep", "just", "helix"):
        result.append("release")
    if weekly and project == "ripgrep":
        result.append("check")
        result.extend(REUSE)
    return result


def selection(name, default):
    raw = os.getenv(name, "").strip()
    if not raw:
        return default
    items = tuple(v.strip() for v in raw.split(","))
    if "" in items or len(items) != len(set(items)):
        raise ValueError(f"{name} requires unique nonempty entries")
    return items


def candidate_tools():
    """Select only fork configurations. Always measure a live upstream control."""
    selected = selection("BENCH_VARIANTS", CASITA)
    if selected == ("all",):
        return CORE
    if set(selected) - set(CORE[1:]):
        raise ValueError(f"unknown BENCH_VARIANTS, choose all or {', '.join(CORE[1:])}")
    return ("cargo", *(tool for tool in CORE[1:] if tool in selected))


def tools(tier, project, case):
    if tier == "candidate":
        return candidate_tools() + (REPLAY if case == "repeat" else ())
    if project == "repeat-check":
        return CORE + REPLAY
    if tier == "quick" and project not in fixtures.FIXTURES:
        return ("cargo", *CASITA)
    if project in ("cargo", "rust-analyzer", "path-generator"):
        return CORE
    if case in REUSE:
        # A single target is already shared by the two upstream commands.
        return CORE + tuple(t for t in CACHES if t != "shared") + COMPILERS
    return CORE + CACHES + COMPILERS


def needs_all_targets(tier, project, case):
    # Mitts can resolve other platforms even for a Linux build. Candidates
    # must use their weekly job's inputs regardless of the selected variants.
    plan = "weekly" if tier == "candidate" else tier
    return "mitts" in tools(plan, project, case)


def rounds(tier, project, case):
    if case in REUSE and project == "ripgrep":
        return 3
    return 3 if tier == "quick" or project in LARGE or case == "release" else 5


def trial_order(selected, case, i, count):
    # Spread starting positions across the field, including the eight
    # repeat controls. Keep reciprocal commands in opposite positions.
    slots = min(count, len(selected))
    shift = (i % slots) * len(selected) // slots
    order = selected[shift:] + selected[:shift]
    return order[::-1] if case == "check-build" else order


def launcher(tool):
    if tool in CACHED:
        return "/tools/cargo-casita"
    if tool == "bare" or tool in REPLAY:
        return "/tools/fork/cargo"
    if tool in COMPILERS:
        return f"/work/home/{tool}/bin/{tool}"
    if tool in ("mbx", "mitts"):
        return f"/tools/{tool}/{tool}"
    return "/tools/upstream/cargo"


def matrix(tier):
    if tier not in TIERS:
        raise ValueError("unknown benchmark tier")
    jobs = [
        {"project": name, "case": case}
        for name in (QUICK if tier == "quick" else PROJECTS)
        for case in cases(tier, name)
    ]
    if tier != "candidate":
        return jobs
    candidate_tools()  # Validate dispatch inputs before starting any builds.
    selected = selection("BENCH_WORKLOADS", ("all",))
    if selected == ("all",):
        return jobs
    # Expand whole projects or individual project/case pairs in weekly order.
    result = []
    matched = set()
    for job in jobs:
        project = job["project"]
        match = {project, f"{project}/{job['case']}"} & set(selected)
        if len(match) > 1:
            raise ValueError(f"overlapping BENCH_WORKLOADS for {project}")
        if match:
            result.append(job)
            matched.update(match)
    if unknown := set(selected) - matched:
        raise ValueError(f"unknown BENCH_WORKLOADS {sorted(unknown)}")
    return result


if __name__ == "__main__":
    import json
    import sys

    tier = sys.argv[1]
    if tier != "candidate" and (os.getenv("BENCH_VARIANTS") or os.getenv("BENCH_WORKLOADS")):
        sys.exit("Workload and variant filters apply only to the candidate tier")
    try:
        print(json.dumps({"include": matrix(tier)}))
    except ValueError as error:
        sys.exit(str(error))
