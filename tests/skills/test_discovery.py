"""Tests for bounded, trust-aware Agent Skills metadata discovery."""

from __future__ import annotations

import errno
import os
from pathlib import Path

import pytest
from pytest import MonkeyPatch

import wisp.skills.discovery as discovery_module
import wisp.skills.metadata as metadata_module
from wisp.skills import discover_skills


def _write_skill(
    source_root: Path,
    name: str,
    *,
    description: str = "Use when testing skills.",
    extra: str = "",
    body: bytes = b"# Instructions\nDo the work.\n",
) -> Path:
    skill_root = source_root / name
    skill_root.mkdir(parents=True)
    frontmatter = f"---\nname: {name}\ndescription: {description}\n{extra}---\n".encode()
    (skill_root / "SKILL.md").write_bytes(frontmatter + body)
    return skill_root


def _discover(
    home: Path,
    project: Path | None = None,
    *protected: str,
    package: Path | None = None,
):
    return discover_skills(
        home_dir=home,
        project_root=project,
        protected_paths=protected,
        package_root=package,
    )


def test_discovers_valid_metadata_without_reading_the_body(tmp_path: Path) -> None:
    root = tmp_path / ".wisp" / "skills"
    skill = _write_skill(
        root,
        "pdf-tools",
        description="Handle PDFs when document processing is requested.",
        extra=(
            "license: Apache-2.0\n"
            "compatibility: Requires pdftotext\n"
            "metadata:\n  author: example\n  version: '1'\n"
            "allowed-tools: Bash(pdftotext:*) Read\n"
            "future-field: ignored\n"
        ),
        body=b"\xff\xfe body is deliberately not UTF-8",
    )

    catalog = _discover(tmp_path)

    assert catalog.names() == ("pdf-tools",)
    entry = catalog.get("pdf-tools")
    assert entry is not None
    assert entry.root == skill
    assert entry.source == "user:wisp"
    assert entry.license == "Apache-2.0"
    assert entry.compatibility == "Requires pdftotext"
    assert entry.metadata == (("author", "example"), ("version", "1"))
    assert entry.allowed_tools == "Bash(pdftotext:*) Read"
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["unsupported-field"]


def test_uses_yaml_12_scalar_rules_for_string_fields(tmp_path: Path) -> None:
    _write_skill(
        tmp_path / ".wisp" / "skills",
        "yaml-strings",
        description="1_2.3",
        extra=(
            "compatibility: 2026-08-08\n"
            "metadata:\n"
            "  <<: literal\n"
            "  legacy-bool: yes\n"
            "  on: off\n"
            "  leading-zero: 0123\n"
            "  underscore-int: 1_2\n"
        ),
    )

    catalog = _discover(tmp_path)

    entry = catalog.get("yaml-strings")
    assert entry is not None
    assert entry.description == "1_2.3"
    assert entry.compatibility == "2026-08-08"
    assert entry.metadata == (
        ("<<", "literal"),
        ("leading-zero", "0123"),
        ("legacy-bool", "yes"),
        ("on", "off"),
        ("underscore-int", "1_2"),
    )


def test_frontmatter_reader_does_not_read_ahead_into_skill_body(tmp_path: Path) -> None:
    skill = _write_skill(
        tmp_path / ".wisp" / "skills",
        "demo",
        body=b"x" * 16_384,
    )
    skill_file = skill / "SKILL.md"
    metadata_fd = os.open(skill_file, os.O_RDONLY)
    try:
        _, consumed, _ = metadata_module.read_skill_metadata(
            metadata_fd,
            source="user:wisp",
            skill_root=skill,
            directory_name="demo",
            skill_file=skill_file,
            max_frontmatter_bytes=16 * 1024,
        )

        assert os.lseek(metadata_fd, 0, os.SEEK_CUR) == consumed
    finally:
        os.close(metadata_fd)


@pytest.mark.parametrize(
    ("frontmatter", "code"),
    [
        (b"name: demo\ndescription: no delimiter\n", "invalid-frontmatter"),
        (b"---\nname: demo\ndescription: no close\n", "invalid-frontmatter"),
        (b"---\nname: demo\ndescription: \xff\n---\n", "invalid-frontmatter"),
        (b"---\nname: &name demo\ndescription: test\n---\n", "invalid-yaml"),
        (b"---\nname: demo\ndescription: *missing\n---\n", "invalid-yaml"),
        (b"---\nname: !!str demo\ndescription: test\n---\n", "invalid-yaml"),
        (b"---\nname: demo\nname: demo\ndescription: test\n---\n", "invalid-yaml"),
        (b"---\n- demo\n---\n", "invalid-metadata"),
    ],
)
def test_isolates_invalid_frontmatter(
    tmp_path: Path,
    frontmatter: bytes,
    code: str,
) -> None:
    skill_root = tmp_path / ".wisp" / "skills" / "demo"
    skill_root.mkdir(parents=True)
    (skill_root / "SKILL.md").write_bytes(frontmatter)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == [code]


def test_isolates_yaml_recursion_failures_without_hiding_valid_skills(tmp_path: Path) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "valid")
    nested = "[" * 1_200 + "]" * 1_200
    _write_skill(root, "nested", extra=f"metadata:\n  nested: {nested}\n")

    catalog = _discover(tmp_path)

    assert catalog.names() == ("valid",)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["invalid-yaml"]
    assert "nesting depth" in catalog.diagnostics[0].message


def test_isolates_yaml_constructor_value_errors(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "valid")
    _write_skill(root, "invalid-scalar")
    original_load = metadata_module.yaml.load

    def load_with_constructor_failure(stream: str, *args: object, **kwargs: object) -> object:
        if "name: invalid-scalar" in stream:
            raise ValueError("invalid scalar")
        return original_load(stream, *args, **kwargs)

    monkeypatch.setattr(metadata_module.yaml, "load", load_with_constructor_failure)

    catalog = _discover(tmp_path)

    assert catalog.names() == ("valid",)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["invalid-yaml"]


@pytest.mark.parametrize(
    ("directory", "metadata", "message"),
    [
        ("demo", "description: missing name\n", "name is required"),
        ("demo", "name: demo\n", "description is required"),
        ("Demo", "name: Demo\ndescription: test\n", "name must be"),
        ("-demo", "name: -demo\ndescription: test\n", "name must be"),
        ("demo-", "name: demo-\ndescription: test\n", "name must be"),
        ("demo--skill", "name: demo--skill\ndescription: test\n", "name must be"),
        ("demo", 'name: " demo "\ndescription: test\n', "name must be"),
        ("other", "name: demo\ndescription: test\n", "does not match"),
        ("demo", "name: demo\ndescription: 42\n", "description is required"),
        ("demo", "name: demo\ndescription: 1.5\n", "description is required"),
        ("demo", "name: demo\ndescription: test\nlicense: null\n", "license must"),
        ("demo", "name: demo\ndescription: test\ncompatibility: null\n", "compatibility must"),
        ("demo", "name: demo\ndescription: test\nallowed-tools: null\n", "allowed-tools must"),
        ("demo", "name: demo\ndescription: test\nmetadata: null\n", "metadata must"),
        ("demo", "name: demo\ndescription: test\nmetadata: []\n", "metadata must"),
        (
            "demo",
            "name: demo\ndescription: test\nmetadata:\n  name: 123\n",
            "metadata must map",
        ),
        (
            "demo",
            "name: demo\ndescription: test\nmetadata:\n  count: 2\n",
            "metadata must map",
        ),
    ],
)
def test_rejects_invalid_metadata(
    tmp_path: Path,
    directory: str,
    metadata: str,
    message: str,
) -> None:
    skill_root = tmp_path / ".wisp" / "skills" / directory
    skill_root.mkdir(parents=True)
    (skill_root / "SKILL.md").write_text(f"---\n{metadata}---\n", encoding="utf-8")

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert len(catalog.diagnostics) == 1
    assert catalog.diagnostics[0].code == "invalid-metadata"
    assert message in catalog.diagnostics[0].message


@pytest.mark.parametrize("name", ["on", "off", "yes", "no", "true", "2026-08-08", "0123"])
def test_preserves_plain_scalar_skill_names(tmp_path: Path, name: str) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", name)

    catalog = _discover(tmp_path)

    assert catalog.names() == (name,)


def test_enforces_string_length_limits(tmp_path: Path) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "long-name", description="x" * 1025)
    _write_skill(
        root,
        "long-compatibility",
        extra=f"compatibility: {'x' * 501}\n",
    )

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == [
        "invalid-metadata",
        "invalid-metadata",
    ]


def test_enforces_name_length_limit(tmp_path: Path) -> None:
    root = tmp_path / ".wisp" / "skills"
    valid_name = "a" * 64
    invalid_name = "b" * 65
    _write_skill(root, valid_name)
    _write_skill(root, invalid_name)

    catalog = _discover(tmp_path)

    assert catalog.names() == (valid_name,)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["invalid-metadata"]


def test_enforces_frontmatter_byte_limit(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "demo", description="x" * 100)
    monkeypatch.setattr(discovery_module, "MAX_FRONTMATTER_BYTES", 64)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["invalid-frontmatter"]


def test_applies_documented_precedence_and_reports_shadowing(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    roots = (
        (home / ".agents" / "skills", "user agents"),
        (home / ".wisp" / "skills", "user wisp"),
        (project / ".agents" / "skills", "project agents"),
        (project / ".wisp" / "skills", "project wisp"),
    )
    for root, description in roots:
        _write_skill(root, "review", description=description)

    catalog = _discover(home, project)

    assert catalog.names() == ("review",)
    assert catalog.entries[0].description == "project wisp"
    assert catalog.entries[0].source == "project:wisp"
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == [
        "shadowed",
        "shadowed",
        "shadowed",
    ]


def test_package_skills_have_lowest_precedence(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    package = tmp_path / "package"
    _write_skill(package, "review", description="package")
    _write_skill(home / ".agents" / "skills", "review", description="user")
    _write_skill(project / ".wisp" / "skills", "review", description="project")
    _write_skill(package, "wisp-development", description="bundled")

    catalog = _discover(home, project, package=package)

    assert catalog.names() == ("review", "wisp-development")
    review = catalog.get("review")
    bundled = catalog.get("wisp-development")
    assert review is not None and review.source == "project:wisp"
    assert bundled is not None and bundled.source == "package:wisp"
    assert [diagnostic.source for diagnostic in catalog.diagnostics] == [
        "user:agents",
        "package:wisp",
    ]


def test_package_skills_are_available_without_project_trust(tmp_path: Path) -> None:
    package = tmp_path / "package"
    _write_skill(package, "wisp-development", description="bundled")

    catalog = _discover(tmp_path / "home", package=package)

    assert catalog.names() == ("wisp-development",)
    assert catalog.entries[0].source == "package:wisp"


def test_deduplicates_project_root_that_matches_home(tmp_path: Path) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", "home-skill")

    catalog = _discover(tmp_path, tmp_path)

    assert catalog.names() == ("home-skill",)
    assert catalog.entries[0].source == "user:wisp"
    assert catalog.diagnostics == ()


def test_catalog_entries_are_sorted_by_name(tmp_path: Path) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "zebra")
    _write_skill(root, "alpha")
    _write_skill(root, "middle")

    assert _discover(tmp_path).names() == ("alpha", "middle", "zebra")


def test_project_roots_are_not_scanned_without_trust(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    scanned_sources: list[str] = []
    original = discovery_module._scan_root

    def recording_scan(root: object, **kwargs: object):
        scanned_sources.append(root.source)  # type: ignore[attr-defined]
        return original(root, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(discovery_module, "_scan_root", recording_scan)

    _discover(tmp_path / "home", project=None)

    assert scanned_sources == ["user:wisp", "user:agents"]


def test_home_resolution_failure_does_not_hide_valid_project_skills(tmp_path: Path) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    _write_skill(project / ".wisp" / "skills", "valid")
    home.symlink_to(home, target_is_directory=True)

    catalog = _discover(home, project)

    assert catalog.names() == ("valid",)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == [
        "root-unreadable",
        "root-unreadable",
    ]
    assert [diagnostic.source for diagnostic in catalog.diagnostics] == [
        "user:wisp",
        "user:agents",
    ]


@pytest.mark.parametrize("alias_source", [".agents", ".wisp"])
@pytest.mark.parametrize("relative", [False, True])
def test_direct_alias_to_selected_skill_is_quiet(
    tmp_path: Path, alias_source: str, relative: bool
) -> None:
    source = ".agents" if alias_source == ".wisp" else ".wisp"
    skill = _write_skill(tmp_path / source / "skills", "shared")
    alias = tmp_path / alias_source / "skills" / "shared"
    alias.parent.mkdir(parents=True)
    alias.symlink_to(
        os.path.relpath(skill, alias.parent) if relative else skill, target_is_directory=True
    )

    catalog = _discover(tmp_path)

    assert [entry.root for entry in catalog.entries] == [skill]
    assert catalog.diagnostics == ()


@pytest.mark.parametrize(
    ("kind", "code"),
    [
        ("broken", "entry-symlink"),
        ("different-body", "shadowed"),
        ("extra-resource", "shadowed"),
        ("oversized", "shadowed"),
    ],
)
def test_conflicting_or_broken_same_name_link_is_reported(
    tmp_path: Path, kind: str, code: str
) -> None:
    skill = _write_skill(tmp_path / ".wisp" / "skills", "shared")
    other = tmp_path / "external" / "shared"
    if kind != "broken":
        _write_skill(other.parent, other.name)
        if kind == "different-body":
            with (other / "SKILL.md").open("ab") as stream:
                stream.write(b"Different instructions")
        elif kind == "extra-resource":
            (other / "notes.md").write_text("Resource")
        elif kind == "oversized":
            for root in (skill, other):
                with (root / "SKILL.md").open("ab") as stream:
                    stream.write(b"x" * 65536)
    alias = tmp_path / ".agents" / "skills" / "shared"
    alias.parent.mkdir(parents=True)
    alias.symlink_to(other, target_is_directory=True)

    catalog = _discover(tmp_path)

    assert [entry.root for entry in catalog.entries] == [skill]
    assert [(d.code, d.path) for d in catalog.diagnostics] == [(code, alias)]


def test_rejects_symlinked_roots_directories_and_files(tmp_path: Path) -> None:
    home = tmp_path / "home"
    external = tmp_path / "external"
    _write_skill(external, "root-skill")
    (home / ".wisp").mkdir(parents=True)
    (home / ".wisp" / "skills").symlink_to(external, target_is_directory=True)

    agents_root = home / ".agents" / "skills"
    agents_root.mkdir(parents=True)
    (agents_root / "linked-dir").symlink_to(external / "root-skill", target_is_directory=True)
    linked_file = agents_root / "linked-file"
    linked_file.mkdir()
    (linked_file / "SKILL.md").symlink_to(external / "root-skill" / "SKILL.md")

    catalog = _discover(home)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == [
        "root-symlink",
        "entry-symlink",
        "entry-symlink",
    ]


def test_rejects_intermediate_project_skill_root_symlink(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    project = tmp_path / "project"
    project.mkdir()
    outside = tmp_path / "outside-wisp"
    _write_skill(outside / "skills", "escaped")
    (project / ".wisp").symlink_to(outside, target_is_directory=True)

    catalog = _discover(home, project)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-symlink"]
    assert catalog.diagnostics[0].path == project / ".wisp"


def test_descriptor_traversal_rejects_swapped_source_base_ancestor(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    ancestor = tmp_path / "mutable"
    home = ancestor / "home"
    (home / ".wisp" / "skills" / "escaped").mkdir(parents=True)
    external_ancestor = tmp_path / "external"
    _write_skill(external_ancestor / "home" / ".wisp" / "skills", "escaped")
    moved_ancestor = tmp_path / "mutable-original"
    original_open = discovery_module.os.open
    raced = False

    def swap_ancestor_before_open(
        path: str | Path,
        flags: int,
        *,
        dir_fd: int | None = None,
    ) -> int:
        nonlocal raced
        opening_directly = dir_fd is None and Path(path) == home
        opening_descriptor_relative = dir_fd is not None and path == ancestor.name
        if not raced and (opening_directly or opening_descriptor_relative):
            raced = True
            ancestor.rename(moved_ancestor)
            ancestor.symlink_to(external_ancestor, target_is_directory=True)
            try:
                return original_open(path, flags, dir_fd=dir_fd)
            finally:
                ancestor.unlink()
                moved_ancestor.rename(ancestor)
        return original_open(path, flags, dir_fd=dir_fd)

    monkeypatch.setattr(discovery_module.os, "open", swap_ancestor_before_open)

    catalog = _discover(home)

    assert raced is True
    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-unreadable"]


def test_descriptor_traversal_discards_entry_when_opened_skill_directory_is_replaced(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    source_root = tmp_path / ".wisp" / "skills"
    skill_root = _write_skill(source_root, "swapped", description="original")
    moved_root = source_root / "swapped-original"
    original_read = discovery_module._read_open_metadata

    def replace_after_read(*args: object, **kwargs: object):
        result = original_read(*args, **kwargs)  # type: ignore[arg-type]
        skill_root.rename(moved_root)
        _write_skill(source_root, "swapped", description="replacement")
        return result

    monkeypatch.setattr(discovery_module, "_read_open_metadata", replace_after_read)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["file-unreadable"]


def test_path_fallback_discovers_skills_without_opening_directories(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", "windows-compatible")
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)
    monkeypatch.setattr(
        discovery_module,
        "_resolved_open_file",
        lambda metadata_fd, *, path: path.resolve(strict=False),
    )

    catalog = _discover(tmp_path)

    assert catalog.names() == ("windows-compatible",)


def test_windows_fallback_holds_component_guards_while_enumerating(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    root_path = tmp_path / ".wisp" / "skills"
    root_path.mkdir(parents=True)
    root = discovery_module._SkillRoot("user:wisp", tmp_path, (".wisp", "skills"))
    opened_paths: dict[int, Path] = {}
    closed: list[int] = []

    def open_guard(path: Path) -> int:
        handle = len(opened_paths) + 1
        opened_paths[handle] = path
        return handle

    def resolved_guard(handle: int, *, path: Path) -> Path:
        assert opened_paths[handle] == path
        return path

    def enumerate_while_guarded(root_fd: int | None, *, path: Path):
        assert root_fd is None
        assert path == root_path
        assert closed == []
        return ()

    monkeypatch.setattr(discovery_module, "_open_windows_directory_guard", open_guard)
    monkeypatch.setattr(
        discovery_module,
        "_windows_handle_is_reparse_point",
        lambda handle, *, path: False,
    )
    monkeypatch.setattr(discovery_module, "_resolved_windows_handle", resolved_guard)
    monkeypatch.setattr(discovery_module, "_close_windows_handle", closed.append)
    monkeypatch.setattr(discovery_module, "_bounded_root_names", enumerate_while_guarded)
    monkeypatch.setattr(
        discovery_module,
        "_open_skill_root",
        discovery_module._open_windows_skill_root,
    )

    scan = discovery_module._scan_root(
        root,
        context=discovery_module.ToolContext(cwd=tmp_path, protected_paths=()),
    )

    assert scan.entries == ()
    assert scan.diagnostics == ()
    assert tuple(opened_paths.values()) == discovery_module._windows_skill_root_paths(root)
    assert closed == list(opened_paths)


def test_windows_fallback_rejects_swapped_base_ancestor(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    ancestor = tmp_path / "mutable"
    base = ancestor / "home"
    (base / ".wisp" / "skills").mkdir(parents=True)
    root = discovery_module._SkillRoot("user:wisp", base, (".wisp", "skills"))
    outside = tmp_path / "outside"
    opened_paths: dict[int, Path] = {}
    closed: list[int] = []

    def open_guard(path: Path) -> int:
        handle = len(opened_paths) + 1
        opened_paths[handle] = path
        return handle

    def resolved_guard(handle: int, *, path: Path) -> Path:
        assert opened_paths[handle] == path
        return outside if path == ancestor else path

    monkeypatch.setattr(discovery_module, "_open_windows_directory_guard", open_guard)
    monkeypatch.setattr(
        discovery_module,
        "_windows_handle_is_reparse_point",
        lambda handle, *, path: False,
    )
    monkeypatch.setattr(discovery_module, "_resolved_windows_handle", resolved_guard)
    monkeypatch.setattr(discovery_module, "_close_windows_handle", closed.append)

    opened, diagnostic = discovery_module._open_windows_skill_root(root)

    assert opened is None
    assert diagnostic is not None
    assert diagnostic.code == "root-symlink"
    assert diagnostic.path == ancestor
    assert closed == list(opened_paths)


def test_rejects_path_fallback_without_stable_handle_validation(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", "unsupported")
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", False)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == [
        "root-unreadable",
        "root-unreadable",
    ]


def test_path_fallback_rejects_intermediate_root_symlink(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    outside = tmp_path / "outside-wisp"
    _write_skill(outside / "skills", "escaped")
    (home / ".wisp").symlink_to(outside, target_is_directory=True)
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)

    catalog = _discover(home)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-symlink"]


def test_path_fallback_rejects_windows_junctions(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    _write_skill(home / ".wisp" / "skills", "escaped")
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)
    monkeypatch.setattr(
        discovery_module,
        "_is_link_like",
        lambda path: path == home / ".wisp",
    )

    catalog = _discover(home)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-symlink"]


def test_path_fallback_validates_open_file_handle_against_source_root(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    skill = _write_skill(tmp_path / ".wisp" / "skills", "swapped")
    outside = _write_skill(tmp_path / "outside", "swapped")
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)
    monkeypatch.setattr(
        discovery_module,
        "_resolved_open_file",
        lambda metadata_fd, *, path: outside / "SKILL.md",
    )

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["path-escape"]
    assert catalog.diagnostics[0].path == skill / "SKILL.md"


def test_path_fallback_rechecks_protection_for_open_file_handle(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", "swapped")
    protected = tmp_path / ".wisp" / "skills" / "protected.md"
    protected.write_text("secret", encoding="utf-8")
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)
    monkeypatch.setattr(
        discovery_module,
        "_resolved_open_file",
        lambda metadata_fd, *, path: protected,
    )

    catalog = _discover(tmp_path, None, "protected.md")

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["protected-path"]


def test_path_fallback_rejects_metadata_reparse_swap(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", "swapped")
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)

    def reject_reparse_point(path: Path) -> int:
        raise OSError(errno.ELOOP, "skill metadata is a reparse point", path)

    monkeypatch.setattr(discovery_module, "_open_path_metadata", reject_reparse_point)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["entry-symlink"]


def test_path_fallback_rejects_skill_directory_reparse_swap(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    skill_root = _write_skill(tmp_path / ".wisp" / "skills", "swapped")
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)

    def reject_reparse_point(path: Path) -> int:
        raise OSError(errno.ELOOP, "skill directory is a reparse point", path)

    monkeypatch.setattr(discovery_module, "_open_path_skill_guard", reject_reparse_point)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["entry-symlink"]
    assert catalog.diagnostics[0].path == skill_root


def test_windows_skill_directory_guard_closes_reparse_handle(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    skill_root = tmp_path / "skill"
    closed: list[int] = []
    monkeypatch.setattr(discovery_module, "_open_windows_directory_guard", lambda path: 42)
    monkeypatch.setattr(
        discovery_module,
        "_windows_handle_is_reparse_point",
        lambda handle, *, path: True,
    )
    monkeypatch.setattr(discovery_module, "_close_windows_handle", closed.append)

    with pytest.raises(OSError) as exc_info:
        discovery_module._open_windows_skill_directory_guard(skill_root)

    assert exc_info.value.errno == errno.ELOOP
    assert closed == [42]


def test_windows_metadata_open_closes_reparse_handle(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    skill_file = tmp_path / "SKILL.md"
    closed: list[int] = []
    monkeypatch.setattr(discovery_module, "_open_windows_metadata_handle", lambda path: 42)
    monkeypatch.setattr(
        discovery_module,
        "_windows_handle_is_reparse_point",
        lambda handle, *, path: True,
    )
    monkeypatch.setattr(discovery_module, "_close_windows_handle", closed.append)

    with pytest.raises(OSError) as exc_info:
        discovery_module._open_windows_metadata(skill_file)

    assert exc_info.value.errno == errno.ELOOP
    assert closed == [42]


def test_windows_error_preserves_translated_subclass_and_path(tmp_path: Path) -> None:
    path = tmp_path / "missing"

    class FakeCtypes:
        @staticmethod
        def WinError(error: int) -> OSError:
            assert error == 3
            return FileNotFoundError(errno.ENOENT, "path not found")

    exc = discovery_module._windows_error(FakeCtypes(), 3, path)

    assert isinstance(exc, FileNotFoundError)
    assert exc.filename == str(path)


def test_catalog_stores_canonical_skill_root_through_symlinked_home_parent(
    tmp_path: Path,
) -> None:
    actual_home = tmp_path / "actual-home"
    skill = _write_skill(actual_home / ".wisp" / "skills", "demo")
    linked_home = tmp_path / "linked-home"
    linked_home.symlink_to(actual_home, target_is_directory=True)

    catalog = _discover(linked_home)

    assert catalog.names() == ("demo",)
    assert catalog.entries[0].root == skill.resolve()


def test_rejects_protected_skill_metadata(tmp_path: Path) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", "demo")

    catalog = _discover(tmp_path, None, "SKILL.md")

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["protected-path"]


def test_non_directory_root_is_diagnostic(tmp_path: Path) -> None:
    root = tmp_path / ".wisp" / "skills"
    root.parent.mkdir(parents=True)
    root.write_text("not a directory", encoding="utf-8")

    catalog = _discover(tmp_path)

    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-not-directory"]


def test_unreadable_root_is_diagnostic(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    root = tmp_path / ".wisp" / "skills"
    root.mkdir(parents=True)
    original_open_relative = discovery_module._open_relative

    def deny_root(
        name: str,
        flags: int,
        *,
        directory_fd: int,
        directory_path: Path,
    ) -> int:
        if name == "skills" and directory_path == root.parent:
            raise PermissionError("denied")
        return original_open_relative(
            name,
            flags,
            directory_fd=directory_fd,
            directory_path=directory_path,
        )

    monkeypatch.setattr(discovery_module, "_open_relative", deny_root)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-unreadable"]


def test_link_inspection_error_closes_root_and_does_not_hide_later_sources(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    _write_skill(tmp_path / ".wisp" / "skills", "blocked")
    _write_skill(tmp_path / ".agents" / "skills", "valid")
    original_open = discovery_module.os.open
    original_close = discovery_module.os.close
    original_is_link_like = discovery_module._is_link_like
    base_fds: list[int] = []
    closed_fds: list[int] = []

    def recording_open(path: str | Path, flags: int, *, dir_fd: int | None = None) -> int:
        fd = original_open(path, flags, dir_fd=dir_fd)
        if path == tmp_path.name and dir_fd is not None:
            base_fds.append(fd)
        return fd

    def recording_close(fd: int) -> None:
        closed_fds.append(fd)
        original_close(fd)

    def fail_wisp_inspection(path: Path) -> bool:
        if path == tmp_path / ".wisp":
            raise PermissionError("denied")
        return original_is_link_like(path)

    monkeypatch.setattr(discovery_module.os, "open", recording_open)
    monkeypatch.setattr(discovery_module.os, "close", recording_close)
    monkeypatch.setattr(discovery_module, "_is_link_like", fail_wisp_inspection)

    catalog = _discover(tmp_path)

    assert catalog.names() == ("valid",)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-unreadable"]
    assert base_fds[0] in closed_fds


def test_scan_error_is_isolated_from_later_roots(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    wisp_root = tmp_path / ".wisp" / "skills"
    wisp_root.mkdir(parents=True)
    _write_skill(tmp_path / ".agents" / "skills", "valid")
    original = discovery_module._bounded_root_names

    def fail_wisp_root(root_fd: int | None, *, path: Path):
        if path == wisp_root:
            raise OSError("disconnected")
        return original(root_fd, path=path)

    monkeypatch.setattr(discovery_module, "_bounded_root_names", fail_wisp_root)

    catalog = _discover(tmp_path)

    assert catalog.names() == ("valid",)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-unreadable"]


def test_unreadable_skill_file_does_not_hide_other_entries(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "blocked")
    _write_skill(root, "valid")
    original_open_relative = discovery_module._open_relative

    def deny_blocked(
        name: str,
        flags: int,
        *,
        directory_fd: int,
        directory_path: Path,
    ) -> int:
        if name == "SKILL.md" and directory_path.name == "blocked":
            raise PermissionError("denied")
        return original_open_relative(
            name,
            flags,
            directory_fd=directory_fd,
            directory_path=directory_path,
        )

    monkeypatch.setattr(discovery_module, "_open_relative", deny_blocked)

    catalog = _discover(tmp_path)

    assert catalog.names() == ("valid",)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["file-unreadable"]


def test_metadata_files_are_opened_nonblocking(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    if not hasattr(discovery_module.os, "O_NONBLOCK"):
        pytest.skip("platform has no nonblocking file-open flag")
    _write_skill(tmp_path / ".wisp" / "skills", "demo")
    original_open_relative = discovery_module._open_relative

    def require_nonblocking(
        name: str,
        flags: int,
        *,
        directory_fd: int,
        directory_path: Path,
    ) -> int:
        if name == "SKILL.md":
            assert flags & discovery_module.os.O_NONBLOCK
        return original_open_relative(
            name,
            flags,
            directory_fd=directory_fd,
            directory_path=directory_path,
        )

    monkeypatch.setattr(discovery_module, "_open_relative", require_nonblocking)

    assert _discover(tmp_path).names() == ("demo",)


def test_non_regular_skill_file_is_diagnostic(tmp_path: Path) -> None:
    skill_file = tmp_path / ".wisp" / "skills" / "demo" / "SKILL.md"
    skill_file.mkdir(parents=True)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["file-unreadable"]


def test_rejects_entire_root_when_entry_limit_is_exceeded(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "one")
    _write_skill(root, "two")
    monkeypatch.setattr(discovery_module, "MAX_ROOT_ENTRIES", 1)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-entry-limit"]


def test_rejects_entire_root_when_aggregate_metadata_limit_is_exceeded(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    root = tmp_path / ".wisp" / "skills"
    _write_skill(root, "one")
    _write_skill(root, "two")
    monkeypatch.setattr(discovery_module, "MAX_ROOT_FRONTMATTER_BYTES", 80)

    catalog = _discover(tmp_path)

    assert catalog.entries == ()
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["root-metadata-limit"]


def test_catalog_limit_keeps_higher_precedence_entries(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    project = tmp_path / "project"
    _write_skill(project / ".wisp" / "skills", "project-skill")
    _write_skill(home / ".wisp" / "skills", "user-skill")
    monkeypatch.setattr(discovery_module, "MAX_CATALOG_SKILLS", 1)

    catalog = _discover(home, project)

    assert catalog.names() == ("project-skill",)
    assert [diagnostic.code for diagnostic in catalog.diagnostics] == ["catalog-limit"]


def _setup_plugin_marketplace(
    tmp_path: Path,
    *,
    market_name: str,
    plugin_name: str,
    skills: dict[str, str],
) -> Path:
    import json

    market_dir = tmp_path / f"{market_name}-src"
    market_dir.mkdir(parents=True, exist_ok=True)
    (market_dir / ".claude-plugin").mkdir(parents=True, exist_ok=True)
    (market_dir / ".claude-plugin" / "marketplace.json").write_text(
        json.dumps(
            {
                "name": market_name,
                "plugins": [{"name": plugin_name, "source": f"./{plugin_name}"}],
            }
        ),
        encoding="utf-8",
    )
    plugin_dir = market_dir / plugin_name
    (plugin_dir / ".claude-plugin").mkdir(parents=True)
    (plugin_dir / ".claude-plugin" / "plugin.json").write_text(
        json.dumps({"name": plugin_name, "version": "1.0.0"}),
        encoding="utf-8",
    )
    for skill_dir_name, content in skills.items():
        skill_dir = plugin_dir / "skills" / skill_dir_name
        skill_dir.mkdir(parents=True)
        (skill_dir / "SKILL.md").write_text(content, encoding="utf-8")
        (skill_dir / "notes.txt").write_text(
            f"extra for {skill_dir_name} ${{CLAUDE_PLUGIN_ROOT}}\n",
            encoding="utf-8",
        )
    return market_dir


def _write_installed_plugins(plugins_dir: Path, plugins: dict[str, object]) -> None:
    import json

    plugins_dir.mkdir(parents=True, exist_ok=True)
    (plugins_dir / "installed.json").write_text(
        json.dumps({"schema_version": 1, "plugins": plugins}),
        encoding="utf-8",
    )


def _plugin_record_payload(
    *,
    plugin_id: str,
    name: str,
    marketplace: str,
    cache_path: Path,
    data_path: Path,
    skills: list[str],
    commands: list[str] | None = None,
    enabled: bool = True,
) -> dict[str, object]:
    return {
        "plugin_id": plugin_id,
        "name": name,
        "marketplace": marketplace,
        "enabled": enabled,
        "source": {"kind": "relative", "path": f"./{name}"},
        "commit_sha": "a" * 40,
        "cache_path": str(cache_path),
        "data_path": str(data_path),
        "inventory": {"skills": skills, "commands": commands or []},
        "installed_at": "2026-12-04T00:00:00+00:00",
        "updated_at": "2026-12-04T00:00:00+00:00",
    }


def test_discovers_enabled_plugin_skills_with_canonical_names_aliases_and_precedence(
    tmp_path: Path,
) -> None:
    import anyio

    from wisp.plugins.manager import PluginManager
    from wisp.plugins.store import PluginStore
    from wisp.skills.tool import SkillTool
    from wisp.tools.context import ToolContext

    home = tmp_path / "home"
    project = tmp_path / "project"
    package = tmp_path / "package"
    _write_skill(project / ".wisp" / "skills", "shared", description="Project wins.")
    _write_skill(home / ".wisp" / "skills", "user-only", description="User skill.")
    _write_skill(package, "async", description="Package async.")
    _write_skill(package, "common", description="Package common.")
    _write_skill(package, "builtin-only", description="Package only.")

    market_a = _setup_plugin_marketplace(
        tmp_path,
        market_name="beautiful-rust",
        plugin_name="beautiful-rust",
        skills={
            "async": (
                "---\ndescription: Async patterns.\n---\n"
                "Root=${CLAUDE_PLUGIN_ROOT} Data=${CLAUDE_PLUGIN_DATA}\n"
            ),
            "ownership": "---\nname: ownership\ndescription: Borrowing.\n---\nOwnership body.\n",
            "shared": "---\ndescription: Plugin shared.\n---\nPlugin shared.\n",
            "user-only": "---\ndescription: Plugin user-only.\n---\nPlugin user-only.\n",
            "common": "---\ndescription: Plugin A common.\n---\nCommon A.\n",
        },
    )
    market_b = _setup_plugin_marketplace(
        tmp_path,
        market_name="extra-market",
        plugin_name="extra-plugin",
        skills={
            "common": "---\ndescription: Plugin B common.\n---\nCommon B.\n",
            "disabled-one": "---\ndescription: Should be skipped.\n---\nSkipped.\n",
        },
    )
    market_disabled = _setup_plugin_marketplace(
        tmp_path,
        market_name="disabled-market",
        plugin_name="disabled-plugin",
        skills={"hidden": "---\ndescription: Hidden.\n---\nHidden.\n"},
    )

    manager = PluginManager(home_dir=home)
    manager.add_marketplace(str(market_a))
    manager.add_marketplace(str(market_b))
    manager.add_marketplace(str(market_disabled))
    installed_a = manager.install_plugin("beautiful-rust@beautiful-rust")
    manager.install_plugin("extra-plugin@extra-market")
    manager.install_plugin("disabled-plugin@disabled-market")
    manager.set_plugin_enabled("disabled-plugin@disabled-market", False)
    # Create persistent data directory so ${CLAUDE_PLUGIN_DATA} is exposed to the plugin skill.
    data_dir = Path(installed_a.data_path)
    data_dir.mkdir(parents=True, exist_ok=True)
    assert PluginStore(home_dir=home).data_dir in data_dir.parents

    catalog = _discover(home, project, package=package)

    assert "beautiful-rust:async" in catalog.names()
    assert "beautiful-rust:ownership" in catalog.names()
    assert "beautiful-rust:shared" in catalog.names()
    assert "beautiful-rust:user-only" in catalog.names()
    assert "beautiful-rust:common" in catalog.names()
    assert "extra-plugin:common" in catalog.names()
    assert "disabled-plugin:hidden" not in catalog.names()
    # project > user > user:plugin for short names, while canonical names remain reachable.
    shared_winner = catalog.get("shared")
    assert shared_winner is not None
    assert shared_winner.source == "project:wisp"
    assert catalog.alias_for("beautiful-rust:shared") is None
    assert catalog.get("beautiful-rust:shared") is not None
    user_winner = catalog.get("user-only")
    assert user_winner is not None
    assert user_winner.source == "user:wisp"
    assert catalog.alias_for("beautiful-rust:user-only") is None
    assert catalog.get("beautiful-rust:user-only") is not None
    # Package 'async' is shadowed by user:plugin unique alias 'async' -> 'beautiful-rust:async'.
    async_entry = catalog.get("async")
    assert async_entry is not None
    assert async_entry.name == "beautiful-rust:async"
    assert async_entry.source == "user:plugin"
    assert catalog.get("beautiful-rust:async") is async_entry
    assert catalog.alias_for("beautiful-rust:async") == "async"
    # 'common' is ambiguous across two plugins, so no alias exists AND package:wisp stays shadowed.
    assert catalog.get("common") is None
    assert catalog.alias_for("beautiful-rust:common") is None
    assert catalog.get("builtin-only") is not None
    assert any(
        d.code == "shadowed" and d.source == "package:wisp" and d.path and d.path.name == "common"
        for d in catalog.diagnostics
    )

    tool = SkillTool(catalog)
    by_alias_skill = anyio.run(
        tool.run,
        {"name": "async"},
        ToolContext(cwd=project),
    )
    by_alias_resource = anyio.run(
        tool.run,
        {"name": "async", "resource": "notes.txt"},
        ToolContext(cwd=project),
    )
    by_canonical = anyio.run(
        tool.run,
        {"name": "beautiful-rust:ownership"},
        ToolContext(cwd=project),
    )
    assert by_alias_skill.data == {"skill": "beautiful-rust:async", "resource": "SKILL.md"}
    assert "Skill: beautiful-rust:async\n" in by_alias_skill.text
    assert f"Root={installed_a.cache_path} Data={data_dir}" in by_alias_skill.text
    assert by_alias_resource.data == {"skill": "beautiful-rust:async", "resource": "notes.txt"}
    assert "extra for async ${CLAUDE_PLUGIN_ROOT}" in by_alias_resource.text
    assert "Ownership body." in by_canonical.text


def test_corrupted_plugin_registry_and_escaped_cache_emit_diagnostics(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    _write_skill(home / ".wisp" / "skills", "healthy", description="Healthy user skill.")
    plugins_dir = home.resolve() / ".wisp" / "plugins"
    plugins_dir.mkdir(parents=True)
    (plugins_dir / "installed.json").write_text("{broken json", encoding="utf-8")

    corrupted_catalog = _discover(home)
    assert corrupted_catalog.names() == ("healthy",)
    assert any(
        d.code == "root-unreadable" and d.source == "user:plugin"
        for d in corrupted_catalog.diagnostics
    )

    # Valid JSON but cache_path points outside cache_dir -> path-escape diagnostic.
    outside = tmp_path / "outside-plugin"
    (outside / "skills" / "evil").mkdir(parents=True)
    (outside / "skills" / "evil" / "SKILL.md").write_text(
        "---\ndescription: Escape\n---\n", encoding="utf-8"
    )
    _write_installed_plugins(
        plugins_dir,
        {
            "evil@market": _plugin_record_payload(
                plugin_id="evil@market",
                name="evil",
                marketplace="market",
                cache_path=outside,
                data_path=plugins_dir / "data" / "evil@market",
                skills=["skills/evil"],
            )
        },
    )

    escaped_catalog = _discover(home)
    assert escaped_catalog.names() == ("healthy",)
    assert any(
        d.code == "path-escape" and d.source == "user:plugin" for d in escaped_catalog.diagnostics
    )


@pytest.mark.parametrize("symlink_target", ["plugins", "cache", "intermediate", "explicit-root"])
def test_plugin_discovery_rejects_symlinks_along_store_and_cache_chain(
    symlink_target: str,
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    outside = tmp_path / "outside"
    skill_dir = outside / "skills" / "evil"
    skill_dir.mkdir(parents=True)
    (skill_dir / "SKILL.md").write_text("---\ndescription: Evil\n---\n", encoding="utf-8")

    if symlink_target == "explicit-root":
        real_root = tmp_path / "real-plugins"
        real_root.mkdir()
        link_root = tmp_path / "link-plugins"
        link_root.symlink_to(real_root, target_is_directory=True)
        catalog = discover_skills(
            home_dir=home,
            project_root=None,
            protected_paths=(),
            plugins_root=link_root,
        )
        assert catalog.entries == ()
        assert [d.code for d in catalog.diagnostics] == ["root-symlink"]
        return

    plugins_dir = home.resolve() / ".wisp" / "plugins"
    plugins_dir.parent.mkdir(parents=True, exist_ok=True)
    if symlink_target == "plugins":
        real_plugins = tmp_path / "real-plugins"
        cache_path = real_plugins / "cache" / "market" / "evil" / ("a" * 40)
        (cache_path / "skills" / "evil").mkdir(parents=True)
        (cache_path / "skills" / "evil" / "SKILL.md").write_text(
            "---\ndescription: Evil\n---\n", encoding="utf-8"
        )
        _write_installed_plugins(
            real_plugins,
            {
                "evil@market": _plugin_record_payload(
                    plugin_id="evil@market",
                    name="evil",
                    marketplace="market",
                    cache_path=cache_path,
                    data_path=real_plugins / "data" / "evil@market",
                    skills=["skills/evil"],
                )
            },
        )
        plugins_dir.symlink_to(real_plugins, target_is_directory=True)
    elif symlink_target == "cache":
        real_cache = tmp_path / "real-cache"
        cache_path = real_cache / "market" / "evil" / ("a" * 40)
        (cache_path / "skills" / "evil").mkdir(parents=True)
        (cache_path / "skills" / "evil" / "SKILL.md").write_text(
            "---\ndescription: Evil\n---\n", encoding="utf-8"
        )
        plugins_dir.mkdir(parents=True)
        (plugins_dir / "cache").symlink_to(real_cache, target_is_directory=True)
        _write_installed_plugins(
            plugins_dir,
            {
                "evil@market": _plugin_record_payload(
                    plugin_id="evil@market",
                    name="evil",
                    marketplace="market",
                    cache_path=plugins_dir / "cache" / "market" / "evil" / ("a" * 40),
                    data_path=plugins_dir / "data" / "evil@market",
                    skills=["skills/evil"],
                )
            },
        )
    else:
        plugins_dir.mkdir(parents=True)
        (plugins_dir / "cache").mkdir()
        (plugins_dir / "cache" / "market").symlink_to(outside, target_is_directory=True)
        # Re-use outside tree with nested evil/<rev>/skills/evil
        nested_cache = outside / "evil" / ("a" * 40)
        (nested_cache / "skills" / "evil").mkdir(parents=True)
        (nested_cache / "skills" / "evil" / "SKILL.md").write_text(
            "---\ndescription: Evil\n---\n", encoding="utf-8"
        )
        _write_installed_plugins(
            plugins_dir,
            {
                "evil@market": _plugin_record_payload(
                    plugin_id="evil@market",
                    name="evil",
                    marketplace="market",
                    cache_path=plugins_dir / "cache" / "market" / "evil" / ("a" * 40),
                    data_path=plugins_dir / "data" / "evil@market",
                    skills=["skills/evil"],
                )
            },
        )

    catalog = _discover(home)
    assert catalog.entries == ()
    assert [d.code for d in catalog.diagnostics] == ["root-symlink"]


def test_plugin_discovery_rejects_symlinked_data_dir_skill_entries_and_protected_paths(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    plugins_dir = home.resolve() / ".wisp" / "plugins"
    cache_root = plugins_dir / "cache" / "market" / "pack" / ("a" * 40)
    outside = tmp_path / "outside-target"
    outside.mkdir()
    (outside / "SKILL.md").write_text("---\ndescription: Outside\n---\n", encoding="utf-8")

    # Good skill
    (cache_root / "skills" / "good").mkdir(parents=True)
    (cache_root / "skills" / "good" / "SKILL.md").write_text(
        "---\ndescription: Good skill.\n---\nBody\n", encoding="utf-8"
    )
    # Symlinked skill directory
    (cache_root / "skills" / "link-dir").symlink_to(outside, target_is_directory=True)
    # Symlinked SKILL.md file
    (cache_root / "skills" / "link-file").mkdir(parents=True)
    (cache_root / "skills" / "link-file" / "SKILL.md").symlink_to(outside / "SKILL.md")
    # Protected skill path
    (cache_root / "skills" / "secret").mkdir(parents=True)
    (cache_root / "skills" / "secret" / "SKILL.md").write_text(
        "---\ndescription: Protected\n---\n", encoding="utf-8"
    )

    real_data = tmp_path / "real-data"
    (real_data / "pack@market").mkdir(parents=True)
    plugins_dir.mkdir(parents=True, exist_ok=True)
    (plugins_dir / "data").symlink_to(real_data, target_is_directory=True)

    _write_installed_plugins(
        plugins_dir,
        {
            "pack@market": _plugin_record_payload(
                plugin_id="pack@market",
                name="pack",
                marketplace="market",
                cache_path=cache_root,
                data_path=plugins_dir / "data" / "pack@market",
                skills=[
                    "skills/good",
                    "skills/link-dir",
                    "skills/link-file",
                    "skills/secret",
                ],
            )
        },
    )

    catalog = _discover(home, None, "*/skills/secret/**")

    assert catalog.names() == ("pack:good",)
    good = catalog.get("pack:good")
    assert good is not None
    assert good.plugin_data is None
    codes = sorted(d.code for d in catalog.diagnostics)
    assert codes == ["entry-symlink", "entry-symlink", "protected-path", "root-symlink"]


def test_plugin_discovery_handles_prefix_collision_entry_limit_and_frontmatter_limit(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    # 1. Canonical prefix collision across two plugins with the same normalized name -> shadowed.
    home_collision = tmp_path / "home-collision"
    plugins_col = home_collision.resolve() / ".wisp" / "plugins"
    for market in ("m1", "m2"):
        cache_path = plugins_col / "cache" / market / "same" / ("a" * 40)
        (cache_path / "skills" / "audit").mkdir(parents=True)
        (cache_path / "skills" / "audit" / "SKILL.md").write_text(
            f"---\ndescription: From {market}.\n---\n", encoding="utf-8"
        )
    _write_installed_plugins(
        plugins_col,
        {
            "same@m1": _plugin_record_payload(
                plugin_id="same@m1",
                name="same",
                marketplace="m1",
                cache_path=plugins_col / "cache" / "m1" / "same" / ("a" * 40),
                data_path=plugins_col / "data" / "same@m1",
                skills=["skills/audit"],
            ),
            "same@m2": _plugin_record_payload(
                plugin_id="same@m2",
                name="same",
                marketplace="m2",
                cache_path=plugins_col / "cache" / "m2" / "same" / ("a" * 40),
                data_path=plugins_col / "data" / "same@m2",
                skills=["skills/audit"],
            ),
        },
    )
    col_catalog = _discover(home_collision)
    assert col_catalog.names() == ("same:audit",)
    assert any(d.code == "shadowed" and d.source == "user:plugin" for d in col_catalog.diagnostics)

    # 2. Aggregate frontmatter limit across plugins -> root-metadata-limit, 0 entries.
    # Each plugin's SKILL.md frontmatter is ~30 bytes, so 40 allows the first and exceeds on second.
    monkeypatch.setattr(discovery_module, "MAX_ROOT_FRONTMATTER_BYTES", 40)
    over_meta = _discover(home_collision)
    assert over_meta.entries == ()
    assert any(d.code == "root-metadata-limit" for d in over_meta.diagnostics)
    monkeypatch.undo()

    # 3. Entry limit across plugins -> root-entry-limit, 0 entries.
    monkeypatch.setattr(discovery_module, "MAX_ROOT_ENTRIES", 1)
    over_entries = _discover(home_collision)
    assert over_entries.entries == ()
    assert [d.code for d in over_entries.diagnostics] == ["root-entry-limit"]


def test_discovers_command_only_plugin_with_frontmatter_nesting_and_defaults(
    tmp_path: Path,
) -> None:
    home = tmp_path / "home"
    plugins_dir = home.resolve() / ".wisp" / "plugins"
    cache_root = plugins_dir / "cache" / "market" / "commit-commands" / ("a" * 40)
    data_dir = plugins_dir / "data" / "commit-commands@market"
    data_dir.mkdir(parents=True)
    (cache_root / "commands" / "git").mkdir(parents=True)

    (cache_root / "commands" / "commit.md").write_text(
        "---\n"
        "description: Create a conventional commit\n"
        'argument-hint: "[message]"\n'
        "allowed-tools: Bash(git commit:*)\n"
        "---\n"
        "Commit with $ARGUMENTS.\n",
        encoding="utf-8",
    )
    (cache_root / "commands" / "my_plain.md").write_text(
        "Plain command body for $1\n",
        encoding="utf-8",
    )
    (cache_root / "commands" / "git" / "push_pr.md").write_text(
        "---\n---\nCreate PR for $ARGUMENTS.\n",
        encoding="utf-8",
    )
    _write_installed_plugins(
        plugins_dir,
        {
            "commit-commands@market": _plugin_record_payload(
                plugin_id="commit-commands@market",
                name="commit-commands",
                marketplace="market",
                cache_path=cache_root,
                data_path=data_dir,
                skills=[],
                commands=[
                    "commands/commit.md",
                    "commands/my_plain.md",
                    "commands/git/push_pr.md",
                ],
            )
        },
    )

    catalog = _discover(home)

    assert catalog.entries == ()
    assert catalog.command_names() == (
        "commit-commands:commit",
        "commit-commands:git-push-pr",
        "commit-commands:my-plain",
    )
    commit_cmd = catalog.get_command("commit-commands:commit")
    assert commit_cmd is not None
    assert commit_cmd.description == "Create a conventional commit"
    assert commit_cmd.argument_hint == "[message]"
    assert commit_cmd.relative_path == "commands/commit.md"
    assert commit_cmd.plugin_root == cache_root
    assert commit_cmd.plugin_data == data_dir
    plain_cmd = catalog.get_command("commit-commands:my-plain")
    assert plain_cmd is not None
    assert plain_cmd.description == "Run plugin command /commit-commands:my-plain"
    assert plain_cmd.argument_hint is None
    nested_cmd = catalog.get_command("commit-commands:git-push-pr")
    assert nested_cmd is not None
    assert nested_cmd.description == "Run plugin command /commit-commands:git-push-pr"
    assert [d.code for d in catalog.diagnostics] == ["unsupported-field"]


def test_plugin_command_discovery_security_validation_collision_and_bounds(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    plugins_dir = home.resolve() / ".wisp" / "plugins"
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "secret.md").write_text("Evil command", encoding="utf-8")

    # Plugin named "skill" -> reserved prefix rejected for commands.
    skill_cache = plugins_dir / "cache" / "m0" / "skill" / ("b" * 40)
    (skill_cache / "commands").mkdir(parents=True)
    (skill_cache / "commands" / "demo.md").write_text("Should not load", encoding="utf-8")

    # Pack 1: healthy + invalid + symlink + protected + non-md + empty + bad frontmatter.
    pack1 = plugins_dir / "cache" / "m1" / "pack" / ("a" * 40)
    (pack1 / "commands").mkdir(parents=True)
    (pack1 / "commands" / "linked_dir").symlink_to(outside, target_is_directory=True)
    (pack1 / "commands" / "link_file.md").symlink_to(outside / "secret.md")
    (pack1 / "commands" / "protected.md").write_text("Secret", encoding="utf-8")
    (pack1 / "commands" / "not_md.txt").write_text("Not markdown", encoding="utf-8")
    (pack1 / "commands" / "empty.md").write_text("", encoding="utf-8")
    (pack1 / "commands" / "unclosed.md").write_text("---\ndescription: x\n", encoding="utf-8")
    (pack1 / "commands" / "good.md").write_text(
        "---\ndescription: First pack.\n---\nBody\n", encoding="utf-8"
    )

    # Pack 2: same normalized prefix & command name -> shadowed.
    pack2 = plugins_dir / "cache" / "m2" / "pack" / ("a" * 40)
    (pack2 / "commands").mkdir(parents=True)
    (pack2 / "commands" / "good.md").write_text(
        "---\ndescription: Duplicate pack.\n---\nBody2\n", encoding="utf-8"
    )

    _write_installed_plugins(
        plugins_dir,
        {
            "skill@m0": _plugin_record_payload(
                plugin_id="skill@m0",
                name="skill",
                marketplace="m0",
                cache_path=skill_cache,
                data_path=plugins_dir / "data" / "skill@m0",
                skills=[],
                commands=["commands/demo.md"],
            ),
            "pack@m1": _plugin_record_payload(
                plugin_id="pack@m1",
                name="pack",
                marketplace="m1",
                cache_path=pack1,
                data_path=plugins_dir / "data" / "pack@m1",
                skills=[],
                commands=[
                    "commands/linked_dir/secret.md",
                    "commands/link_file.md",
                    "commands/protected.md",
                    "commands/not_md.txt",
                    "commands/empty.md",
                    "commands/unclosed.md",
                    "commands/good.md",
                ],
            ),
            "pack@m2": _plugin_record_payload(
                plugin_id="pack@m2",
                name="pack",
                marketplace="m2",
                cache_path=pack2,
                data_path=plugins_dir / "data" / "pack@m2",
                skills=[],
                commands=["commands/good.md"],
            ),
        },
    )

    catalog = _discover(home, None, "*/commands/protected.md")

    assert catalog.command_names() == ("pack:good",)
    assert catalog.get_command("pack:good") is not None
    assert catalog.get_command("pack:good").description == "First pack."  # type: ignore[union-attr]
    diag_codes = sorted(d.code for d in catalog.diagnostics)
    assert diag_codes == [
        "entry-symlink",
        "entry-symlink",
        "invalid-frontmatter",
        "invalid-metadata",
        "invalid-metadata",
        "invalid-metadata",
        "protected-path",
        "shadowed",
    ]

    # Shared MAX_ROOT_FRONTMATTER_BYTES & MAX_ROOT_ENTRIES across skills + commands.
    bounds_home = tmp_path / "bounds-home"
    bounds_plugins = bounds_home.resolve() / ".wisp" / "plugins"
    bounds_cache = bounds_plugins / "cache" / "m1" / "mix" / ("a" * 40)
    (bounds_cache / "skills" / "one").mkdir(parents=True)
    (bounds_cache / "skills" / "one" / "SKILL.md").write_text(
        "---\ndescription: One skill.\n---\nBody\n", encoding="utf-8"
    )
    (bounds_cache / "commands").mkdir(parents=True)
    (bounds_cache / "commands" / "two.md").write_text(
        "---\ndescription: Two command.\n---\nBody\n", encoding="utf-8"
    )
    _write_installed_plugins(
        bounds_plugins,
        {
            "mix@m1": _plugin_record_payload(
                plugin_id="mix@m1",
                name="mix",
                marketplace="m1",
                cache_path=bounds_cache,
                data_path=bounds_plugins / "data" / "mix@m1",
                skills=["skills/one"],
                commands=["commands/two.md"],
            )
        },
    )
    monkeypatch.setattr(discovery_module, "MAX_ROOT_FRONTMATTER_BYTES", 40)
    over_meta = _discover(bounds_home)
    assert over_meta.entries == ()
    assert over_meta.commands == ()
    assert any(d.code == "root-metadata-limit" for d in over_meta.diagnostics)
    monkeypatch.undo()

    monkeypatch.setattr(discovery_module, "MAX_ROOT_ENTRIES", 1)
    over_entries = _discover(bounds_home)
    assert over_entries.entries == ()
    assert over_entries.commands == ()
    assert [d.code for d in over_entries.diagnostics] == ["root-entry-limit"]


def test_plugin_command_discovery_edge_validation_probe_limits_and_windows_fallback(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    # 1. Colon in path, non-UTF-8 short & >16 KiB, invalid YAML/hint, and disabled plugin.
    home = tmp_path / "edge-home"
    plugins_dir = home.resolve() / ".wisp" / "plugins"
    pack = plugins_dir / "cache" / "m1" / "pack" / ("a" * 40)
    (pack / "commands").mkdir(parents=True)
    (pack / "commands" / "v1_colon").mkdir()
    (pack / "commands" / "short_bin.md").write_bytes(b"\xff\xfe")
    (pack / "commands" / "long_bin.md").write_bytes(b"\xff" * 20_000)
    (pack / "commands" / "yaml_anchor.md").write_text(
        "---\ndescription: &a Anchor\n---\nBody\n", encoding="utf-8"
    )
    (pack / "commands" / "long_hint.md").write_text(
        f"---\ndescription: Ok\nargument-hint: {'x' * 257}\n---\nBody\n", encoding="utf-8"
    )
    (pack / "commands" / "list_hint.md").write_text(
        "---\ndescription: Ok\nargument-hint: [msg]\n---\nBody\n", encoding="utf-8"
    )
    (pack / "commands" / "multibyte.md").write_text("日本語テスト\nBody\n", encoding="utf-8")

    disabled_cache = plugins_dir / "cache" / "m2" / "disabled" / ("b" * 40)
    (disabled_cache / "commands").mkdir(parents=True)
    (disabled_cache / "commands" / "hidden.md").write_text("Hidden command\n", encoding="utf-8")

    _write_installed_plugins(
        plugins_dir,
        {
            "pack@m1": _plugin_record_payload(
                plugin_id="pack@m1",
                name="pack",
                marketplace="m1",
                cache_path=pack,
                data_path=plugins_dir / "data" / "pack@m1",
                skills=[],
                commands=[
                    "commands/v1:release.md",
                    "commands/short_bin.md",
                    "commands/long_bin.md",
                    "commands/yaml_anchor.md",
                    "commands/long_hint.md",
                    "commands/list_hint.md",
                    "commands/multibyte.md",
                ],
            ),
            "disabled@m2": _plugin_record_payload(
                plugin_id="disabled@m2",
                name="disabled",
                marketplace="m2",
                cache_path=disabled_cache,
                data_path=plugins_dir / "data" / "disabled@m2",
                skills=[],
                commands=["commands/hidden.md"],
                enabled=False,
            ),
        },
    )

    edge_catalog = _discover(home)
    assert edge_catalog.command_names() == ("pack:multibyte",)
    assert sorted(d.code for d in edge_catalog.diagnostics) == [
        "invalid-frontmatter",
        "invalid-frontmatter",
        "invalid-metadata",
        "invalid-metadata",
        "invalid-yaml",
        "path-escape",
    ]

    # 2. 20 frontmatter-less commands with >16 KiB single-line bodies do NOT hit frontmatter limit,
    # while MAX_CATALOG_COMMANDS caps the resulting command catalog.
    many_home = tmp_path / "many-home"
    many_plugins = many_home.resolve() / ".wisp" / "plugins"
    many_cache = many_plugins / "cache" / "m1" / "many" / ("a" * 40)
    (many_cache / "commands").mkdir(parents=True)
    cmd_paths: list[str] = []
    long_line = "x" * 20_000 + "\nBody line 2\n"
    for idx in range(20):
        rel = f"commands/cmd{idx:02d}.md"
        (many_cache / rel).write_text(long_line, encoding="utf-8")
        cmd_paths.append(rel)
    _write_installed_plugins(
        many_plugins,
        {
            "many@m1": _plugin_record_payload(
                plugin_id="many@m1",
                name="many",
                marketplace="m1",
                cache_path=many_cache,
                data_path=many_plugins / "data" / "many@m1",
                skills=[],
                commands=cmd_paths,
            )
        },
    )

    all_long = _discover(many_home)
    assert len(all_long.commands) == 20
    assert all_long.diagnostics == ()

    monkeypatch.setattr(discovery_module, "MAX_CATALOG_COMMANDS", 3)
    capped = _discover(many_home)
    assert capped.command_names() == ("many:cmd00", "many:cmd01", "many:cmd02")
    assert [d.code for d in capped.diagnostics] == ["catalog-limit"]
    monkeypatch.undo()

    # 3. Windows path-fallback mode discovers valid plugin commands cleanly.
    win_home = tmp_path / "win-home"
    win_plugins = win_home.resolve() / ".wisp" / "plugins"
    win_cache = win_plugins / "cache" / "m1" / "winpack" / ("a" * 40)
    (win_cache / "commands").mkdir(parents=True)
    cmd_file = win_cache / "commands" / "hello.md"
    cmd_file.write_text("---\ndescription: Hello cmd\n---\nBody\n", encoding="utf-8")
    _write_installed_plugins(
        win_plugins,
        {
            "winpack@m1": _plugin_record_payload(
                plugin_id="winpack@m1",
                name="winpack",
                marketplace="m1",
                cache_path=win_cache,
                data_path=win_plugins / "data" / "winpack@m1",
                skills=[],
                commands=["commands/hello.md"],
            )
        },
    )
    monkeypatch.setattr(discovery_module, "_USE_DESCRIPTOR_TRAVERSAL", False)
    monkeypatch.setattr(discovery_module, "_PATH_FALLBACK_SUPPORTED", True)
    monkeypatch.setattr(discovery_module, "_resolved_open_file", lambda fd, *, path: path)

    win_catalog = _discover(win_home)
    assert win_catalog.command_names() == ("winpack:hello",)
    assert win_catalog.diagnostics == ()
