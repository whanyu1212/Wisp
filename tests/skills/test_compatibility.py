"""Compatibility guidance stays local to Wisp and subordinate to the selected skill."""

from __future__ import annotations

import hashlib
from pathlib import Path

import anyio
import pytest

from wisp.skills import SkillTool, discover_skills, expand_skill_invocation, load_skill_resource
from wisp.skills.prompt import build_skill_index
from wisp.tools.context import ToolContext


def _install(home: Path, extra: str = "", *, source: str = ".agents") -> Path:
    root = home / source / "skills/demo"
    root.mkdir(parents=True)
    (root / "SKILL.md").write_text(
        f"---\nname: demo\ndescription: Demo\n{extra}---\nUpstream.\n", encoding="utf-8"
    )
    return root


def _overlay(home: Path) -> Path:
    path = home / ".wisp/skill-overrides/demo.md"
    path.parent.mkdir(parents=True, exist_ok=True)
    return path


@pytest.mark.parametrize("source", [".agents", ".wisp"])
def test_overlay_is_lazy_literal_and_shared_by_both_invocation_paths(
    tmp_path: Path, source: str
) -> None:
    root = _install(tmp_path, source=source)
    original = (root / "SKILL.md").read_bytes()
    catalog = discover_skills(home_dir=tmp_path, project_root=None, protected_paths=())
    context = ToolContext(cwd=tmp_path)
    path = _overlay(tmp_path)
    path.write_text("User notes $ARGUMENTS ${CLAUDE_PLUGIN_ROOT}.", encoding="utf-8")
    (root / "notes.txt").write_text("Reference", encoding="utf-8")
    tool = SkillTool(catalog)
    assert "User notes" not in build_skill_index(catalog)
    assert tool.safety == "read"

    async def scenario() -> None:
        result = await tool.run({"name": "demo", "resource": "SKILL.md"}, context)
        expanded, evidence = await expand_skill_invocation(
            "/skill:demo question", catalog=catalog, context=context
        )
        assert result.text in expanded and evidence is not None
        assert expanded.endswith("[USER REQUEST]\nquestion")
        assert (
            expanded.index("[SKILL GUIDANCE]")
            < expanded.index("Upstream.")
            < expanded.index("User notes")
        )
        assert "User notes $ARGUMENTS ${CLAUDE_PLUGIN_ROOT}." in result.text
        assert str(tmp_path) not in expanded
        content = result.text.split("[SKILL CONTENT]\n", 1)[1]
        assert evidence.content_sha256 == hashlib.sha256(content.encode()).hexdigest()
        assert not evidence.instructions_truncated
        resource = await tool.run({"name": "demo", "resource": "notes.txt"}, context)
        assert resource.text.endswith("[SKILL CONTENT]\nReference")
        path.write_text("Updated guidance.", encoding="utf-8")
        updated, changed = await expand_skill_invocation(
            "/skill:demo", catalog=catalog, context=context
        )
        assert "Updated guidance." in updated and "User notes" not in updated
        assert changed and evidence.content_sha256 != changed.content_sha256
        assert "Updated guidance." not in expanded

    anyio.run(scenario)
    assert (root / "SKILL.md").read_bytes() == original


@pytest.mark.parametrize(
    "case",
    ["file-link", "parent-link", "hardlink", "protected", "utf8", "bytes", "lines", "directory"],
)
def test_unusable_overlay_never_breaks_or_leaks_into_the_base_skill(
    tmp_path: Path, case: str
) -> None:
    _install(tmp_path)
    path = _overlay(tmp_path)
    other = tmp_path / "elsewhere"
    other.write_text("Private", encoding="utf-8")
    protected: tuple[str, ...] = ()
    if case == "file-link":
        path.symlink_to(other)
    elif case == "parent-link":
        path.parent.rmdir()
        path.parent.symlink_to(tmp_path, target_is_directory=True)
        path.write_text("Private", encoding="utf-8")
    elif case == "hardlink":
        path.hardlink_to(other)
    elif case == "directory":
        path.mkdir()
    elif case == "protected":
        path.write_text("Private", encoding="utf-8")
        protected = (".wisp/skill-overrides/**",)
    else:
        path.write_bytes({"utf8": b"Private\xff", "bytes": b"x" * 4097, "lines": b"x\n" * 81}[case])
    entry = discover_skills(home_dir=tmp_path, project_root=None, protected_paths=protected).get(
        "demo"
    )
    assert entry
    result = load_skill_resource(
        entry, None, context=ToolContext(cwd=tmp_path, protected_paths=protected)
    )
    assert result.text == "Upstream.\n"


def test_overlay_never_displaces_the_upstream_body_or_exposes_partial_guidance(
    tmp_path: Path,
) -> None:
    _install(tmp_path)
    _overlay(tmp_path).write_text("Sensitive " * 36, encoding="utf-8")
    catalog = discover_skills(home_dir=tmp_path, project_root=None, protected_paths=())
    result = anyio.run(
        SkillTool(catalog).run, {"name": "demo"}, ToolContext(cwd=tmp_path, max_output_bytes=400)
    )
    assert result.text.endswith("Upstream.\n") and result.truncated
    assert "Sensitive" not in result.text


def test_project_shadow_cannot_select_a_personal_overlay(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    _install(home)
    _install(project)
    _overlay(home).write_text("Personal", encoding="utf-8")
    _overlay(project).write_text("Unrelated", encoding="utf-8")
    entry = discover_skills(home_dir=home, project_root=project, protected_paths=()).get("demo")
    assert entry and entry.source == "project:agents"
    assert load_skill_resource(entry, None, context=ToolContext(cwd=project)).text == "Upstream.\n"


def test_missing_commands_and_npx_hints_use_only_trusted_local_candidates(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    root = tmp_path / "project"
    cwd = root / "site"
    marker = root / "ran"
    _install(
        home,
        'allowed-tools: [Read, "Bash(example-cli:*)", "Bash(npx example:*)"]\n'
        "metadata:\n  wisp-requires-bins: helper\n",
    )
    monkeypatch.setenv("PATH", str(tmp_path))
    helper = root / ".venv/bin/helper"
    script = cwd / "node_modules/example/run"
    for executable in (helper, script):
        executable.parent.mkdir(parents=True)
        executable.write_text(f'#!/bin/sh\n: > "{marker}"\n', encoding="utf-8")
        executable.chmod(0o755)
    link = cwd / "node_modules/.bin/example"
    link.parent.mkdir()
    link.symlink_to("../example/run")
    outside = tmp_path / "outside"
    outside.write_text("outside", encoding="utf-8")
    outside.chmod(0o755)
    (link.parent / "example-cli").symlink_to(outside)
    catalog = discover_skills(home_dir=home, project_root=None, protected_paths=())
    entry = catalog.get("demo")
    assert entry and not catalog.diagnostics
    assert entry.allowed_tools == "Read Bash(example-cli:*) Bash(npx example:*)"
    assert "node_modules" not in build_skill_index(catalog)

    def load(context: ToolContext) -> str:
        return anyio.run(SkillTool(catalog).run, {"name": "demo"}, context).text

    untrusted = load(ToolContext(cwd=cwd))
    assert "Required but not on PATH at discovery: helper" in untrusted
    assert "Optional command hints not on PATH at discovery: example-cli" in untrusted
    assert "Local candidates" not in untrusted
    trusted = load(ToolContext(cwd=cwd, workspace_root=root))
    assert "node_modules/.bin/example (current directory)" in trusted
    assert ".venv/bin/helper (workspace root)" in trusted
    assert "node_modules/.bin/example-cli" not in trusted
    assert str(tmp_path) not in trusted and not marker.exists()
    protected = load(
        ToolContext(
            cwd=cwd, workspace_root=root, protected_paths=("node_modules/example/**", "helper")
        )
    )
    assert "Local candidates" not in protected


@pytest.mark.parametrize("invalid", ["[Read, 42]", "[Read, '']", "[{bash: '*'}]"])
def test_invalid_allowed_tools_lists_stay_isolated(tmp_path: Path, invalid: str) -> None:
    _install(tmp_path, f"allowed-tools: {invalid}\n")
    catalog = discover_skills(home_dir=tmp_path, project_root=None, protected_paths=())
    assert not catalog.entries and catalog.diagnostics[0].code == "invalid-metadata"
