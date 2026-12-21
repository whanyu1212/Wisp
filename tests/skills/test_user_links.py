"""User-installed directory links stay separate from project and resource links."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

import wisp.skills.discovery as discovery
from wisp.skills import discover_skills
from wisp.skills.loading import load_skill_resource
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolError


def _install(parent: Path, body: str = "Instructions", extra: str = "") -> Path:
    root = parent / "demo"
    root.mkdir(parents=True)
    (root / "SKILL.md").write_text(
        f"---\nname: demo\ndescription: Demo\n{extra}---\n{body}", encoding="utf-8"
    )
    return root


def _link(home: Path, target: Path, source: str = ".agents", *, relative: bool = False) -> Path:
    link = home / source / "skills" / "demo"
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(
        os.path.relpath(target, link.parent) if relative else target, target_is_directory=True
    )
    return link


def _discover(home: Path, *protected: str):
    return discover_skills(home_dir=home, project_root=None, protected_paths=protected)


@pytest.mark.parametrize("source", [".wisp", ".agents"])
@pytest.mark.parametrize("relative", [False, True])
def test_user_link_loads_instructions_and_resources(
    tmp_path: Path, source: str, relative: bool
) -> None:
    home = tmp_path / "home"
    target = _install(tmp_path / "installer")
    (target / "notes.md").write_text("Notes")
    _link(home, target, source, relative=relative)

    catalog = _discover(home)
    assert catalog.diagnostics == ()
    (entry,) = catalog.entries
    assert entry.root == target
    assert entry.source == f"user:{source[1:]}"
    context = ToolContext(cwd=tmp_path)
    assert load_skill_resource(entry, None, context=context).text == "Instructions"
    assert load_skill_resource(entry, "notes.md", context=context).text == "Notes"


def test_nested_metadata_is_inert_and_preserves_strings(tmp_path: Path) -> None:
    _install(
        tmp_path / ".agents/skills",
        extra=(
            "metadata:\n  version: 0.73.7\n  openclaw:\n    requires:\n      bins: [driver]\n"
            "    envVars:\n      - name: HOST\n        required: false\n"
            "  other: [one, two]\n  author: Acme\n"
        ),
    )
    catalog = _discover(tmp_path)
    assert catalog.diagnostics == ()
    (entry,) = catalog.entries
    assert entry.metadata == (("author", "Acme"), ("version", "0.73.7"))
    assert entry.allowed_tools is None


def test_equivalent_single_file_install_is_quiet(tmp_path: Path) -> None:
    winner = _install(tmp_path / ".wisp/skills")
    _link(tmp_path, _install(tmp_path / "manager"))
    catalog = _discover(tmp_path)
    assert catalog.diagnostics == ()
    assert [entry.root for entry in catalog.entries] == [winner]


def test_active_catalog_ignores_link_retarget_until_refresh(tmp_path: Path) -> None:
    first = _install(tmp_path / "one")
    second = _install(tmp_path / "two", "Updated")
    link = _link(tmp_path, first)
    (entry,) = _discover(tmp_path).entries
    link.unlink()
    link.symlink_to(second, target_is_directory=True)
    context = ToolContext(cwd=tmp_path)
    assert load_skill_resource(entry, None, context=context).text == "Instructions"
    (updated,) = _discover(tmp_path).entries
    assert load_skill_resource(updated, None, context=context).text == "Updated"


def test_replacing_link_target_directory_requires_refresh(tmp_path: Path) -> None:
    target = _install(tmp_path / "manager")
    _link(tmp_path, target)
    (entry,) = _discover(tmp_path).entries
    target.rename(tmp_path / "old")
    _install(tmp_path / "manager", "Replacement")
    with pytest.raises(ToolError, match="changed"):
        load_skill_resource(entry, None, context=ToolContext(cwd=tmp_path))


@pytest.mark.parametrize("protected", [".agents/skills/demo", "manager/demo"])
def test_protection_applies_to_both_names(tmp_path: Path, protected: str) -> None:
    target = _install(tmp_path / "manager")
    _link(tmp_path, target)
    catalog = _discover(tmp_path, f"{protected}/SKILL.md")
    assert catalog.entries == ()
    assert [d.code for d in catalog.diagnostics] == ["protected-path"]
    (entry,) = _discover(tmp_path).entries
    (target / "private.md").write_text("private")
    context = ToolContext(cwd=tmp_path, protected_paths=(f"{protected}/private.md",))
    with pytest.raises(ToolError, match="protected"):
        load_skill_resource(entry, "private.md", context=context)


@pytest.mark.parametrize("kind", ["loop", "chain", "ancestor", "metadata", "project", "package"])
def test_only_a_direct_user_directory_link_is_allowed(tmp_path: Path, kind: str) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    package = tmp_path / "package"
    target = _install(tmp_path / "manager")
    if kind == "project":
        _link(project, target)
    elif kind == "package":
        package.mkdir()
        (package / "demo").symlink_to(target, target_is_directory=True)
    else:
        link = _link(home, target)
        if kind == "loop":
            link.unlink()
            link.symlink_to(link)
        elif kind == "chain":
            target.rename(tmp_path / "other")
            target.symlink_to(tmp_path / "other", target_is_directory=True)
        elif kind == "ancestor":
            target.parent.rename(tmp_path / "other")
            target.parent.symlink_to(tmp_path / "other", target_is_directory=True)
        else:
            metadata = target / "SKILL.md"
            metadata.rename(tmp_path / "original")
            metadata.symlink_to(tmp_path / "original")
    catalog = discover_skills(
        home_dir=home, project_root=project, package_root=package, protected_paths=()
    )
    assert catalog.entries == ()
    assert [d.code for d in catalog.diagnostics] == ["entry-symlink"]


def test_link_changed_while_reading_metadata_is_rejected(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    link = _link(tmp_path, _install(tmp_path / "manager"))
    other = _install(tmp_path / "other")
    read = discovery._read_open_metadata

    def swap(*args: object, **kwargs: object):
        result = read(*args, **kwargs)  # type: ignore[arg-type]
        link.unlink()
        link.symlink_to(other, target_is_directory=True)
        return result

    monkeypatch.setattr(discovery, "_read_open_metadata", swap)
    catalog = _discover(tmp_path)
    assert catalog.entries == ()
    assert "changed" in catalog.diagnostics[0].message


def test_links_share_the_source_metadata_budget(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _link(tmp_path, _install(tmp_path / "manager"))
    monkeypatch.setattr(discovery, "MAX_ROOT_FRONTMATTER_BYTES", 10)
    catalog = _discover(tmp_path)
    assert catalog.entries == ()
    assert [d.code for d in catalog.diagnostics] == ["root-metadata-limit"]


def test_no_directory_links_without_secure_traversal(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _link(tmp_path, _install(tmp_path / "manager"))
    monkeypatch.setattr(discovery, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery, "_PATH_FALLBACK_SUPPORTED", True)
    catalog = _discover(tmp_path)
    assert catalog.entries == ()
    assert [d.code for d in catalog.diagnostics] == ["entry-symlink"]


def test_linked_skill_does_not_allow_linked_resources(tmp_path: Path) -> None:
    target = _install(tmp_path / "manager")
    _link(tmp_path, target)
    (entry,) = _discover(tmp_path).entries
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "secret").write_text("not a skill resource")
    (target / "docs").symlink_to(outside, target_is_directory=True)
    (target / "secret").symlink_to(outside / "secret")
    for resource in ("docs/secret", "secret", "../outside/secret"):
        with pytest.raises(ToolError):
            load_skill_resource(entry, resource, context=ToolContext(cwd=tmp_path))


def test_link_does_not_change_project_precedence(tmp_path: Path) -> None:
    _link(tmp_path, _install(tmp_path / "manager"))
    project = tmp_path / "project"
    winner = _install(project / ".agents/skills")
    catalog = discover_skills(home_dir=tmp_path, project_root=project, protected_paths=())
    assert [e.root for e in catalog.entries] == [winner]
    assert [d.code for d in catalog.diagnostics] == ["shadowed"]


@pytest.mark.parametrize("source", ["project:agents", "package:wisp"])
def test_direct_alias_keeps_the_real_catalog_source(tmp_path: Path, source: str) -> None:
    project = tmp_path / "project"
    package = tmp_path / "package"
    target = _install(project / ".agents/skills" if source == "project:agents" else package)
    _link(tmp_path, target)

    catalog = discover_skills(
        home_dir=tmp_path, project_root=project, package_root=package, protected_paths=()
    )
    (entry,) = catalog.entries
    assert entry.root == target
    assert entry.source == source
    assert entry.directory_link is None
    assert catalog.diagnostics == ()


def test_duplicate_link_removal_during_discovery_still_reports_error(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    target = _install(tmp_path / "installer")
    _link(tmp_path, target, ".wisp")
    duplicate = _link(tmp_path, target)
    read = discovery._read_open_metadata

    def remove_duplicate(*args: object, **kwargs: object):
        result = read(*args, **kwargs)  # type: ignore[arg-type]
        if kwargs["source"] == "user:agents":
            duplicate.unlink()
        return result

    monkeypatch.setattr(discovery, "_read_open_metadata", remove_duplicate)
    catalog = _discover(tmp_path)
    assert [entry.source for entry in catalog.entries] == ["user:wisp"]
    assert [(d.code, d.path) for d in catalog.diagnostics] == [("entry-symlink", duplicate)]


@pytest.mark.parametrize("over_limit", [False, True])
def test_alternate_spelling_cannot_promote_a_bundled_skill(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, over_limit: bool
) -> None:
    package = tmp_path / "package"
    target = _install(package)
    # Both spellings open the same directory on macOS and Linux, but Path
    # preserves two leading slashes and compares them as different anchors.
    alternate = Path("/" + str(target))
    assert alternate != target and alternate.samefile(target)
    _link(tmp_path, alternate)
    if over_limit:
        (package / "extra").mkdir()
        monkeypatch.setattr(discovery, "MAX_ROOT_ENTRIES", 1)
    catalog = discover_skills(
        home_dir=tmp_path, project_root=None, package_root=package, protected_paths=()
    )
    if over_limit:
        assert catalog.entries == ()
        assert "root-entry-limit" in {d.code for d in catalog.diagnostics}
    else:
        assert [entry.source for entry in catalog.entries] == ["package:wisp"]
        assert catalog.diagnostics == ()
