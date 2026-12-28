"""Pinned inputs and the matrix shared by the driver, worker and report."""

from dataclasses import dataclass

import fixtures


@dataclass(frozen=True)
class Project:
    repo: str
    revision: str
    binary: str
    source: str
    test_filter: str = ""

    def command(self, case):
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


PROJECTS = {
    "ripgrep": Project(
        "BurntSushi/ripgrep",
        "669cb4c755db20b26c3af3d923c042ae224c7496",
        "rg",
        "crates/core/main.rs",
        "flags::config::tests::basic",
    ),
    "omp-diff": Project(
        "can1357/oh-my-pi",
        "854bb63152b44c9b84b29624fcbbd90de7446596",
        "omp_diff",
        "crates/diff/src/lib.rs",
        "myers_diff_coalesces_interleaved_insertions_and_deletions_across_diagonals",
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
}

HEADLINE = ("ripgrep", "omp-diff", "worktree-stress")
QUICK = (*HEADLINE, *fixtures.FIXTURES)
LARGE = ("cargo", "rust-analyzer", "helix")
CASITA = ("casita", "virtual")
CORE = ("cargo", *CASITA)
REPLAY = ("replay", "receipt")
REPEATS = 5
CACHES = ("shared", "sccache", "kache", "trucker", "mbx", "mitts")
COMPILERS = ("forge", "whizzler")
TOOLS = {
    "cargo": "Cargo",
    "casita": "Cargo + Casita",
    "virtual": "Cargo + Casita + Virtual Paths",
    "replay": "Graph replay",
    "receipt": "Verified check replay",
    "shared": "Shared target",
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
    weekly = tier == "weekly"
    if project == "repeat-check":
        return ["repeat"]
    if project == "worktree-stress":
        return ["2", "4", "8"] if weekly else ["2", "4"]
    result = ["worktree"]
    if weekly and project in ("ripgrep", "just", "helix"):
        result.append("release")
    if weekly and project == "ripgrep":
        result.append("check")
    return result


def tools(tier, project):
    if project == "repeat-check":
        return CORE + REPLAY
    if tier == "quick" or project in ("cargo", "rust-analyzer", "path-generator"):
        return CORE
    return CORE + CACHES + COMPILERS


def rounds(tier, project, case):
    return 3 if tier == "quick" or project in LARGE or case == "release" else 5


def matrix(tier):
    return [
        {"project": name, "case": case}
        for name in (QUICK if tier == "quick" else PROJECTS)
        for case in cases(tier, name)
    ]


if __name__ == "__main__":
    import json
    import sys

    print(json.dumps({"include": matrix(sys.argv[1])}))
