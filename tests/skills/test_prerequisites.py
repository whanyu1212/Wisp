"""Prerequisite inspection must not run commands, load bodies or change skill access."""

from __future__ import annotations

import json
import os
import shutil
from pathlib import Path

import pytest

from tests.support.cli import CliRunner
from wisp.cli import app
from wisp.skills import SkillEntry, discover_skills
from wisp.skills.models import SkillPrerequisites
from wisp.skills.prerequisites import check_prerequisites


def _skill(root: Path, name: str, commands: str) -> Path:
    path = root / "skills" / name / "SKILL.md"
    path.parent.mkdir(parents=True)
    path.write_text(
        f"---\nname: {name}\ndescription: Sample skill\nmetadata:\n"
        f'  wisp-requires-bins: "{commands}"\n'
        "allowed-tools: Bash(optional:*) Bash(npx playwright:*) Read\n---\n"
        "Never inspect this body during discovery.\n",
        encoding="utf-8",
    )
    return path


def test_shared_skill_inspection_is_advisory_and_never_executes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = Path.home()
    path = _skill(home / ".agents", "check", "helper helper missing")
    original = path.read_bytes()
    launcher = tmp_path / "helper"
    marker = tmp_path / "executed"
    launcher.write_text(f'#!/bin/sh\n: > "{marker}"\n', encoding="utf-8")
    launcher.chmod(0o755)
    monkeypatch.setenv("PATH", str(tmp_path))
    catalog = discover_skills(home_dir=home, project_root=None, protected_paths=())
    assert not catalog.diagnostics
    check = catalog.get("check")
    assert check and check.prerequisites == SkillPrerequisites(
        found=("helper",), missing=("missing",), hints_missing=("optional",)
    )
    env = {"HOME": str(home), "WISP_TRUST": "0", "WISP_PROVIDER": "fake", "WISP_MODEL": ""}
    result = CliRunner().invoke(app, ["skills"], env=env)
    assert result.exit_code == 0, result.output
    assert "On PATH: helper" in result.output
    assert "Missing from PATH: missing" in result.output
    assert "Command hints not on PATH: optional" in result.output
    assert "Never inspect" not in result.output
    rpc = CliRunner().invoke(
        app,
        ["--mode", "rpc", "--session-dir", str(tmp_path / "sessions")],
        input='{"id":"skills-1","type":"get_skills"}\n',
        env=env,
    )
    assert rpc.exit_code == 0, rpc.output
    records = map(json.loads, rpc.stdout.splitlines())
    report = next(record for record in records if record["type"] == "rpc.skills")
    wire = next(item for item in report["catalog"]["entries"] if item["name"] == "check")
    assert wire["prerequisites"] == check.prerequisites.model_dump(mode="json")
    assert str(launcher) not in rpc.stdout and "Never inspect" not in rpc.stdout
    assert path.read_bytes() == original
    assert not marker.exists()


@pytest.mark.parametrize(
    "declaration",
    ["../x", "/bin/ls", "ok $(id)", "--help", "a;b", "a b c d e f g h i", "x" * 65, ""],
)
def test_invalid_declarations_are_inert(
    declaration: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    def forbidden(*args: object, **kwargs: object) -> None:
        pytest.fail("invalid name reached PATH lookup")

    monkeypatch.setattr(shutil, "which", forbidden)
    entry = SkillEntry(
        name="demo",
        description="example",
        root=tmp_path,
        source="user:wisp",
        metadata=(("wisp-requires-bins", declaration),),
    )
    assert check_prerequisites((entry,))[0].prerequisites == SkillPrerequisites(invalid=True)


def test_only_winners_are_checked_and_cache_is_per_discovery(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _skill(tmp_path / ".agents", "check", "shadowed")
    _skill(tmp_path / ".wisp", "check", "helper")
    _skill(tmp_path / ".wisp", "also", "helper")
    calls: list[str] = []

    def lookup(name: str, *, path: str) -> None:
        assert path == str(tmp_path)
        calls.append(name)

    monkeypatch.setenv("PATH", os.pathsep.join([".", str(tmp_path), "relative"]))
    monkeypatch.setattr(shutil, "which", lookup)
    for _ in range(2):
        discover_skills(home_dir=tmp_path, project_root=None, protected_paths=())
    assert calls == ["helper", "optional"] * 2
