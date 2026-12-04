"""Tests for the user-facing Agent Skills catalog command."""

from __future__ import annotations

from pathlib import Path

import pytest
from pytest import MonkeyPatch
from typer.testing import CliRunner

from wisp.cli import app
from wisp.cli import skills as skills_module


def _write_skill(root: Path, name: str, description: str) -> None:
    skill = root / name
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text(
        f"---\nname: {name}\ndescription: {description}\n---\n# Instructions\n",
        encoding="utf-8",
    )


def _env(home: Path, *, trusted: str | None = None) -> dict[str, str]:
    env = {
        "HOME": str(home),
        "WISP_TRUST_FILE": str(home / "trust.json"),
    }
    if trusted is not None:
        env["WISP_TRUST"] = trusted
    return env


def test_skills_lists_user_catalog_in_name_order(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    _write_skill(home / ".wisp" / "skills", "zebra", "Zebra tasks.")
    _write_skill(home / ".agents" / "skills", "alpha", "Alpha\n  tasks.")
    monkeypatch.setattr(skills_module, "_home_dir", lambda: home)

    result = CliRunner().invoke(app, ["skills"], env=_env(home, trusted="0"))

    assert result.exit_code == 0, result.output
    assert result.stdout.startswith(
        "Skills (3):\nalpha [user:agents]\n  Alpha tasks.\nwisp-development [package:wisp]\n"
    )
    assert "zebra [user:wisp]\n  Zebra tasks.\n" in result.stdout
    assert "Project skills skipped" in result.stdout


def test_skills_includes_project_catalog_only_when_trusted(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    project.mkdir()
    (project / "pyproject.toml").write_text("[project]\nname='demo'\n", encoding="utf-8")
    _write_skill(project / ".wisp" / "skills", "project-skill", "Project tasks.")
    monkeypatch.chdir(project)
    runner = CliRunner()

    untrusted = runner.invoke(app, ["skills"], env=_env(home, trusted="0"))
    trusted = runner.invoke(app, ["skills"], env=_env(home, trusted="1"))

    assert untrusted.exit_code == 0, untrusted.output
    assert "project-skill" not in untrusted.stdout
    assert "Project skills skipped" in untrusted.stdout
    assert trusted.exit_code == 0, trusted.output
    assert "project-skill [project:wisp]" in trusted.stdout
    assert "Project skills skipped" not in trusted.stdout


def test_skills_resolves_explicit_subdirectory_to_project_root(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    subdirectory = project / "packages" / "app"
    subdirectory.mkdir(parents=True)
    (project / "pyproject.toml").write_text("[project]\nname='demo'\n", encoding="utf-8")
    _write_skill(project / ".agents" / "skills", "project-skill", "Project tasks.")

    result = CliRunner().invoke(
        app,
        ["skills", str(subdirectory)],
        env=_env(home, trusted="1"),
    )

    assert result.exit_code == 0, result.output
    assert "project-skill [project:agents]" in result.stdout


@pytest.mark.parametrize("failure", ["symlink-loop", "unknown-user-expansion"])
def test_skills_isolates_unresolvable_project(
    failure: str,
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    _write_skill(home / ".wisp" / "skills", "user-skill", "User tasks.")
    monkeypatch.setattr(skills_module, "_home_dir", lambda: home)
    if failure == "symlink-loop":
        loop = tmp_path / "project-loop"
        loop.symlink_to(loop, target_is_directory=True)
        project = str(loop)
    else:
        project = "~wisp-user-that-does-not-exist/repo"

    result = CliRunner().invoke(
        app,
        ["skills", project],
        env=_env(home, trusted="1"),
    )

    assert result.exit_code == 0, result.output
    assert "user-skill [user:wisp]" in result.stdout
    assert result.stdout.count("root-unreadable [project:") == 2
    assert "Project skills skipped" in result.stdout
    assert "could not be resolved" in result.stdout


def test_skills_reports_diagnostics_without_hiding_valid_entries(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    root = home / ".wisp" / "skills"
    _write_skill(root, "valid", "Valid tasks.")
    invalid = root / "invalid"
    invalid.mkdir(parents=True)
    (invalid / "SKILL.md").write_text("not frontmatter", encoding="utf-8")
    monkeypatch.setattr(skills_module, "_home_dir", lambda: home)

    result = CliRunner().invoke(app, ["skills"], env=_env(home, trusted="0"))

    assert result.exit_code == 0, result.output
    assert "valid [user:wisp]" in result.stdout
    assert "Diagnostics:" in result.stdout
    assert "invalid-frontmatter [user:wisp]" in result.stdout


def test_skills_lists_package_catalog_when_no_filesystem_skills_exist(tmp_path: Path) -> None:
    home = tmp_path / "home"

    result = CliRunner().invoke(app, ["skills"], env=_env(home, trusted="1"))

    assert result.exit_code == 0, result.output
    assert result.stdout.startswith("Skills (1):\nwisp-development [package:wisp]\n")


def test_skills_strips_terminal_control_characters(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    skill = home / ".wisp" / "skills" / "safe"
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text(
        '---\nname: safe\ndescription: "safe\\x1b[31m text"\n---\n',
        encoding="utf-8",
    )
    monkeypatch.setattr(skills_module, "_home_dir", lambda: home)

    result = CliRunner().invoke(app, ["skills"], env=_env(home, trusted="0"))

    assert result.exit_code == 0, result.output
    assert "\x1b" not in result.stdout
    assert "safe [31m text" in result.stdout


def test_skills_preserves_plugin_aliases_and_commands_when_project_cannot_be_resolved(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    import json

    home = tmp_path / "home"
    plugins_dir = home.resolve() / ".wisp" / "plugins"
    cache_path = plugins_dir / "cache" / "market" / "pack" / ("a" * 40)
    skill_dir = cache_path / "skills" / "audit"
    skill_dir.mkdir(parents=True)
    (skill_dir / "SKILL.md").write_text("---\ndescription: Audit crate.\n---\n", encoding="utf-8")
    (cache_path / "commands").mkdir(parents=True)
    (cache_path / "commands" / "review.md").write_text(
        "---\ndescription: Review crate.\nargument-hint: <target>\n---\nBody\n",
        encoding="utf-8",
    )
    (plugins_dir / "installed.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "plugins": {
                    "pack@market": {
                        "plugin_id": "pack@market",
                        "name": "pack",
                        "marketplace": "market",
                        "enabled": True,
                        "source": {"kind": "relative", "path": "./pack"},
                        "commit_sha": "a" * 40,
                        "cache_path": str(cache_path),
                        "data_path": str(plugins_dir / "data" / "pack@market"),
                        "inventory": {
                            "skills": ["skills/audit"],
                            "commands": ["commands/review.md"],
                        },
                        "installed_at": "2026-12-04T00:00:00+00:00",
                        "updated_at": "2026-12-04T00:00:00+00:00",
                    }
                },
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(skills_module, "_home_dir", lambda: home)

    result = CliRunner().invoke(
        app,
        ["skills", "~wisp-user-that-does-not-exist/repo"],
        env=_env(home, trusted="1"),
    )

    assert result.exit_code == 0, result.output
    assert "pack:audit [user:plugin] (alias: audit)" in result.stdout
    assert "Plugin commands (1):" in result.stdout
    assert "/pack:review <target> [user:plugin]" in result.stdout
    assert "Review crate." in result.stdout
    assert "could not be resolved" in result.stdout
