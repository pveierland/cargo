"""Check native links and binary receipts in isolated homes with pinned Nix tools."""

import argparse
import subprocess
import tempfile
from pathlib import Path

import run

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tools", type=Path, required=True)
    parser.add_argument("--system", action="store_true")
    args = parser.parse_args()
    args.tools = args.tools.resolve()
    args.jobs = 2
    for test in (
        "test-observed-links.sh",
        "test-link-admission.sh",
        "test-binary-receipt.sh",
    ):
        with tempfile.TemporaryDirectory() as root:
            command = run.service_command(
                args,
                Path(root),
                run.HERE.parents[1] / "nix",
                "bash",
                f"/input/{test}",
                "/tools/fork/cargo",
            )
            subprocess.run(command, check=True)
