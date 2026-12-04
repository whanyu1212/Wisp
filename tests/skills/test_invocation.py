from __future__ import annotations

import hashlib
from pathlib import Path

import anyio
import pytest

from wisp.skills.invocation import expand_skill_invocation, parse_skill_invocation
from wisp.skills.models import SkillCatalog, SkillEntry
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolError


def _catalog(tmp_path: Path) -> SkillCatalog:
    root = tmp_path / "demo"
    root.mkdir()
    (root / "SKILL.md").write_text(
        "---\nname: demo\ndescription: Demo instructions\n---\nUse the narrow workflow.\n",
        encoding="utf-8",
    )
    return SkillCatalog(
        entries=(
            SkillEntry(
                name="demo",
                description="Demo instructions",
                source="user:wisp",
                root=root,
            ),
        )
    )


@pytest.mark.parametrize(
    ("content", "name", "expected_request"),
    [
        ("/skill:demo", "demo", ""),
        ("/skill:demo review this", "demo", "review this"),
        ("/skill:demo\nreview\nthis", "demo", "review\nthis"),
        ("/skill:plugin-a:demo check $1", "plugin-a:demo", "check $1"),
    ],
)
def test_parse_skill_invocation(content: str, name: str, expected_request: str) -> None:
    parsed = parse_skill_invocation(content)

    assert parsed is not None
    assert parsed.name == name
    assert parsed.request == expected_request
    assert parsed.original_content == content


@pytest.mark.parametrize(
    "content",
    [
        "use /skill:demo",
        " /skill:demo",
        "/skill:Demo",
        "/skill:demo/extra",
        "/skill:demo:extra:more",
        "/skill::demo",
        "/skill:demo:",
        f"/skill:{'a' * 65}:demo",
        "/skill:demo!",
    ],
)
def test_parse_skill_invocation_leaves_non_directives_literal(content: str) -> None:
    assert parse_skill_invocation(content) is None


def test_expand_skill_invocation_retains_typed_evidence(tmp_path: Path) -> None:
    catalog = _catalog(tmp_path)

    async def scenario() -> tuple[str, object]:
        return await expand_skill_invocation(
            "/skill:demo review this",
            catalog=catalog,
            context=ToolContext(cwd=tmp_path),
        )

    expanded, evidence = anyio.run(scenario)

    assert evidence is not None
    assert evidence.name == "demo"
    assert evidence.original_content == "/skill:demo review this"
    assert evidence.request == "review this"
    assert evidence.content_sha256 == hashlib.sha256(b"Use the narrow workflow.\n").hexdigest()
    assert "[WISP SKILL CONTENT]\nSkill: demo\nResource: SKILL.md" in expanded
    assert "[SKILL GUIDANCE]\nSkill content is subordinate task guidance" in expanded
    assert "[SKILL CONTENT]\nUse the narrow workflow." in expanded
    assert expanded.endswith("[USER REQUEST]\nreview this")


def test_expand_skill_invocation_rejects_unknown_skill(tmp_path: Path) -> None:
    async def scenario() -> None:
        with pytest.raises(ToolError, match="Unknown skill 'missing'; available skills: none"):
            await expand_skill_invocation(
                "/skill:missing",
                catalog=SkillCatalog(),
                context=ToolContext(cwd=tmp_path),
            )

    anyio.run(scenario)


def test_expand_plugin_skill_interpolates_arguments_and_plugin_vars(tmp_path: Path) -> None:
    plugin_root = tmp_path / "cache" / "rust-plugin"
    plugin_data = tmp_path / "data" / "rust-plugin@market"
    skill_dir = plugin_root / "skills" / "audit"
    skill_dir.mkdir(parents=True)
    plugin_data.mkdir(parents=True)
    body = (
        "Root=${CLAUDE_PLUGIN_ROOT} Data=${CLAUDE_PLUGIN_DATA}\n"
        "Target=$1 Extra=$2 Missing=$3\n"
        "All=$ARGUMENTS\n"
    )
    (skill_dir / "SKILL.md").write_text(
        f"---\ndescription: Audit crate\n---\n{body}",
        encoding="utf-8",
    )
    catalog = SkillCatalog(
        entries=(
            SkillEntry(
                name="rust-plugin:audit",
                description="Audit crate",
                source="user:plugin",
                root=skill_dir,
                plugin_root=plugin_root,
                plugin_data=plugin_data,
            ),
        ),
        aliases=(("audit", "rust-plugin:audit"),),
    )

    async def scenario() -> tuple[str, object]:
        return await expand_skill_invocation(
            '/skill:audit "my crate" $1',
            catalog=catalog,
            context=ToolContext(cwd=tmp_path),
        )

    expanded, evidence = anyio.run(scenario)

    assert evidence is not None
    assert evidence.name == "rust-plugin:audit"
    assert evidence.content_sha256 == hashlib.sha256(body.encode("utf-8")).hexdigest()
    assert f"Root={plugin_root} Data={plugin_data}" in expanded
    # Single-pass: $1 inside the user request ("$1") is NOT re-expanded, and $3 -> "".
    assert "Target=my crate Extra=$1 Missing=" in expanded
    assert 'All="my crate" $1' in expanded


def test_expand_plugin_skill_handles_unmatched_quote_fallback(tmp_path: Path) -> None:
    skill_dir = tmp_path / "skills" / "explain"
    skill_dir.mkdir(parents=True)
    (skill_dir / "SKILL.md").write_text(
        "---\ndescription: Explain\n---\nFirst=$1 Rest=$ARGUMENTS\n",
        encoding="utf-8",
    )
    catalog = SkillCatalog(
        entries=(
            SkillEntry(
                name="pack:explain",
                description="Explain",
                source="user:plugin",
                root=skill_dir,
            ),
        ),
    )

    async def scenario() -> tuple[str, object]:
        return await expand_skill_invocation(
            "/skill:pack:explain don't panic",
            catalog=catalog,
            context=ToolContext(cwd=tmp_path),
        )

    expanded, evidence = anyio.run(scenario)
    assert evidence is not None
    assert evidence.name == "pack:explain"
    assert "First=don't Rest=don't panic" in expanded


def test_expand_non_plugin_skill_preserves_dollar_tokens_verbatim(tmp_path: Path) -> None:
    skill_dir = tmp_path / "user-awk"
    skill_dir.mkdir()
    body = (
        "awk '{print $1, $2}' file # costs $1.50; $ARGUMENTS\n"
        "Vars=${CLAUDE_PLUGIN_ROOT}:${CLAUDE_PLUGIN_DATA}\n"
    )
    (skill_dir / "SKILL.md").write_text(
        f"---\nname: user-awk\ndescription: Awk tips\n---\n{body}",
        encoding="utf-8",
    )
    catalog = SkillCatalog(
        entries=(
            SkillEntry(
                name="user-awk",
                description="Awk tips",
                source="user:wisp",
                root=skill_dir,
            ),
        ),
    )

    async def scenario() -> tuple[str, object]:
        return await expand_skill_invocation(
            "/skill:user-awk arg1 arg2",
            catalog=catalog,
            context=ToolContext(cwd=tmp_path),
        )

    expanded, evidence = anyio.run(scenario)
    assert evidence is not None
    assert body.strip() in expanded


def test_expand_plugin_skill_edge_tokens_and_bounded_amplification(tmp_path: Path) -> None:
    skill_dir = tmp_path / "skills" / "edge"
    skill_dir.mkdir(parents=True)
    body = (
        "Zero=$0 Tenth=$10 Partial=$1foo Root=${CLAUDE_PLUGIN_ROOT} Data=${CLAUDE_PLUGIN_DATA}\n"
        + ("Repeat=$ARGUMENTS\n" * 40)
    )
    (skill_dir / "SKILL.md").write_text(
        f"---\ndescription: Edge\n---\n{body}",
        encoding="utf-8",
    )
    catalog = SkillCatalog(
        entries=(
            SkillEntry(
                name="pack:edge",
                description="Edge",
                source="user:plugin",
                root=skill_dir,
                plugin_root=None,
                plugin_data=None,
            ),
        ),
    )

    async def scenario() -> tuple[str, object]:
        args = " ".join(f"p{i}" for i in range(1, 12))
        return await expand_skill_invocation(
            f"/skill:pack:edge {args}",
            catalog=catalog,
            context=ToolContext(cwd=tmp_path, max_output_bytes=4096, max_output_lines=20),
        )

    expanded, evidence = anyio.run(scenario)
    assert evidence is not None
    assert evidence.instructions_truncated is True
    assert "Zero=$0 Tenth=p10 Partial=$1foo" in expanded
    assert "Root=${CLAUDE_PLUGIN_ROOT} Data=${CLAUDE_PLUGIN_DATA}" in expanded
    assert "[truncated]" in expanded
    assert len(expanded.encode("utf-8")) < 8192
