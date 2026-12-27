"""Opt-in runner and offline report commands."""

import argparse
import asyncio
import hashlib
import json
import platform
import subprocess
import sys
import tempfile
from dataclasses import asdict
from pathlib import Path

from evals.approvals.metrics import Suite
from evals.approvals.report import compare, report
from evals.approvals.runner import fixture_environment, run_case
from evals.approvals.scenarios import cases

_RESULT = Path(__file__).parent / "results" / "latest.json"


def _versions(directory: Path) -> dict[str, str]:
    # Probe outside Wisp's Rust toolchain override, like the disposable projects.
    env = fixture_environment(directory)

    def version(*args: str) -> str:
        output = subprocess.check_output(
            [*args, "--version"], cwd=directory, env=env, text=True, timeout=10
        )
        return output.strip().splitlines()[0]

    return {
        "macOS": platform.mac_ver()[0],
        "architecture": platform.machine(),
        "python": platform.python_version(),
        "cargo": version("cargo"),
        "clippy": version("cargo", "clippy"),
        "rustfmt": version("cargo", "fmt"),
        **{
            name: version(name) for name in ("uv", "pytest", "ruff", "mypy", "rustc", "node", "npm")
        },
    }


async def run(holdout: bool) -> Suite:
    if sys.platform != "darwin" or not Path("/usr/bin/sandbox-exec").is_file():
        raise SystemExit("Running the benchmark requires macOS with Seatbelt.")
    selected = cases(holdout=holdout)
    workload = json.dumps(
        [(asdict(case), [asdict(call) for call in case.task.calls()]) for case in selected],
        sort_keys=True,
    )
    with tempfile.TemporaryDirectory() as directory:
        versions = _versions(Path(directory))
    suite = Suite(
        revision=subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True, timeout=10
        ).strip(),
        environment=versions,
        workload=hashlib.sha256(workload.encode()).hexdigest(),
        rows=[],
    )
    for case in selected:
        row = await run_case(case)
        suite.rows.append(row)
        status = "completed" if row.completed else "incomplete"
        print(f"{row.task} {row.mode} {row.profile}: {status}", file=sys.stderr, flush=True)
    return suite


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    execute = commands.add_parser("run")
    execute.add_argument("--output", type=Path, default=_RESULT)
    execute.add_argument("--holdout", action="store_true")
    commands.add_parser("report").add_argument("result", type=Path, nargs="?", default=_RESULT)
    diff = commands.add_parser("compare")
    diff.add_argument("baseline", type=Path)
    diff.add_argument("result", type=Path, nargs="?", default=_RESULT)
    args = parser.parse_args()
    if args.command == "run":
        suite = asyncio.run(run(args.holdout))
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(suite.model_dump_json(exclude_defaults=True, indent=2) + "\n")
        print(report(suite))
        if not all(row.completed for row in suite.rows):
            raise SystemExit(1)
        return
    suite = Suite.model_validate_json(args.result.read_bytes())
    if args.command == "report":
        print(report(suite))
    else:
        baseline = Suite.model_validate_json(args.baseline.read_bytes())
        print(compare(baseline, suite))


if __name__ == "__main__":
    main()
