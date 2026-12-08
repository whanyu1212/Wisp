"""Conformance tests for the optional native project-files directory walk."""

from __future__ import annotations

import os
import random
import subprocess
import sys
from dataclasses import replace
from pathlib import Path
from threading import Event

import pytest

from tests.support.native_extension import require_native_extension
from tests.support.paths import REPO_ROOT
from wisp import project_files
from wisp.project_files import (
    FileIndexConfig,
    ProjectScanCancelled,
    ProjectScanTimedOut,
    ProjectSnapshot,
    collect_project_snapshot,
)
from wisp.tools.context import ToolContext

if os.name == "nt":
    pytest.skip("the native project walk is POSIX only", allow_module_level=True)

require_native_extension(attribute="NativeProjectWalk", feature="the project walk")

_NAMES = (
    "a.py",
    "b.txt",
    "c",
    ".hidden",
    ".gitignore",
    ".env",
    "secret.key",
    ".git",
    "Build",
    "node_modules",
    "di\ufb06",
    "资料",
    "x y",
    "bad\nname",
    "back\\slash",
    "bidi\u202ename",
)


def _config(root: Path, **overrides: object) -> FileIndexConfig:
    base = FileIndexConfig(root=root, context=ToolContext(cwd=root))
    return replace(base, **overrides)  # type: ignore[arg-type]


def _assert_backends_agree(config: FileIndexConfig) -> ProjectSnapshot:
    expected = collect_project_snapshot(config, _backend="python")
    actual = collect_project_snapshot(config, _backend="native")
    assert actual == expected
    return actual


def _build_tree(directory: Path, generator: random.Random, depth: int) -> None:
    for _ in range(generator.randint(0, 6)):
        name = generator.choice(_NAMES)
        path = directory / name
        if path.exists() or path.is_symlink():
            continue
        roll = generator.random()
        if roll < 0.35 and depth < 3:
            try:
                path.mkdir()
            except OSError:
                continue
            _build_tree(path, generator, depth + 1)
        elif roll < 0.45:
            try:
                path.symlink_to(generator.choice(("a.py", "missing", "..")))
            except OSError:
                continue
        else:
            try:
                path.write_text("", encoding="utf-8")
            except OSError:
                continue


@pytest.mark.parametrize("seed", range(30))
def test_random_project_trees_match(tmp_path: Path, seed: int) -> None:
    generator = random.Random(seed)
    root = tmp_path / "project"
    root.mkdir()
    _build_tree(root, generator, 0)

    protected = ("secret.key", "private") if generator.random() < 0.5 else ("*.key", ".env")
    context = ToolContext(cwd=root, protected_paths=protected)
    for max_entries, max_depth, max_examined in (
        (10_000, 12, 50_000),
        (5, 2, 50_000),
        (10_000, 1, 10),
    ):
        _assert_backends_agree(
            FileIndexConfig(
                root=root,
                context=context,
                max_entries=max_entries,
                max_depth=max_depth,
                max_examined_entries=max_examined,
            )
        )


@pytest.mark.parametrize("max_entries", [0, 1, 2, 3])
def test_exact_entry_limit_boundaries_match(tmp_path: Path, max_entries: int) -> None:
    for name in ("a.txt", "b.txt"):
        (tmp_path / name).touch()
    _assert_backends_agree(_config(tmp_path, max_entries=max_entries))

    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "nested.txt").touch()
    _assert_backends_agree(_config(tmp_path, max_entries=max_entries))


@pytest.mark.parametrize("max_examined", [0, 1, 4, 5, 6])
def test_exact_examination_budget_boundaries_match(tmp_path: Path, max_examined: int) -> None:
    for index in range(5):
        (tmp_path / f"file_{index}.txt").touch()
    _assert_backends_agree(_config(tmp_path, max_examined_entries=max_examined))


def test_protected_directory_and_unicode_ignored_dir_match(tmp_path: Path) -> None:
    (tmp_path / "private" / "deep").mkdir(parents=True)
    (tmp_path / "private" / "deep" / "secret.txt").touch()
    (tmp_path / "di\ufb06").mkdir()
    (tmp_path / "di\ufb06" / "artifact.txt").touch()
    (tmp_path / "visible.py").touch()

    context = ToolContext(cwd=tmp_path, protected_paths=("private",))
    snapshot = _assert_backends_agree(FileIndexConfig(root=tmp_path, context=context))

    assert [entry.display_path for entry in snapshot.entries] == ["visible.py"]


def test_native_walk_handles_cancel_timeout_and_progress(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "a").mkdir()
    (tmp_path / "a" / "1.py").touch()
    (tmp_path / "b").mkdir()
    (tmp_path / "b" / "2.py").touch()

    cancelled = Event()
    cancelled.set()
    with pytest.raises(ProjectScanCancelled):
        collect_project_snapshot(_config(tmp_path), cancelled=cancelled, _backend="native")

    ticks = iter((0.0, 0.0, 0.0, 10.0))
    monkeypatch.setattr(project_files, "monotonic", lambda: next(ticks))
    with pytest.raises(ProjectScanTimedOut):
        collect_project_snapshot(_config(tmp_path), _backend="native")


def test_native_walk_skips_mid_walk_directory_swap(tmp_path: Path) -> None:
    root = tmp_path / "project"
    (root / "a").mkdir(parents=True)
    (root / "a" / "first.py").touch()
    (root / "b").mkdir()
    (root / "b" / "inside.py").touch()
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "secret.py").touch()

    swapped = False

    def swap_on_progress(_snapshot: ProjectSnapshot) -> None:
        nonlocal swapped
        if not swapped:
            (root / "b").rename(tmp_path / "moved")
            (root / "b").symlink_to(outside, target_is_directory=True)
            swapped = True

    snapshot = collect_project_snapshot(
        _config(root),
        on_progress=swap_on_progress,
        _backend="native",
    )

    assert swapped
    paths = [entry.display_path for entry in snapshot.entries]
    assert "a/first.py" in paths
    assert not any("secret" in path for path in paths)
    assert "b/inside.py" not in paths


def test_native_walk_blocks_open_ancestor_moved_to_protected_path(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = tmp_path / "project"
    (root / "parent" / "a").mkdir(parents=True)
    (root / "parent" / "a" / "first.py").touch()
    (root / "parent" / "child").mkdir(parents=True)
    (root / "parent" / "child" / "secret.py").touch()
    (root / "private").mkdir()

    # Drive monotonic() forward enough that progress fires after each directory step.
    tick = 0.0

    def advancing_clock() -> float:
        nonlocal tick
        tick += 0.01
        return tick

    monkeypatch.setattr(project_files, "monotonic", advancing_clock)
    monkeypatch.setattr(project_files, "_FIRST_PROGRESS_INTERVAL_SECONDS", 0.0)

    swapped = False

    def move_open_ancestor(snapshot: ProjectSnapshot) -> None:
        nonlocal swapped
        paths = {entry.display_path for entry in snapshot.entries}
        if not swapped and "parent/a/first.py" in paths:
            moved = root / "private" / "parent"
            (root / "parent").rename(moved)
            (root / "parent").symlink_to(moved, target_is_directory=True)
            swapped = True

    context = ToolContext(cwd=root, protected_paths=("private",))
    snapshot = collect_project_snapshot(
        FileIndexConfig(root=root, context=context, timeout_seconds=10.0),
        on_progress=move_open_ancestor,
        _backend="native",
    )

    assert swapped
    paths = [entry.display_path for entry in snapshot.entries]
    assert "parent/a/first.py" in paths
    assert "parent/child/secret.py" not in paths


def test_native_walk_blocks_root_swap_mid_walk(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = tmp_path / "project"
    (root / "a").mkdir(parents=True)
    (root / "a" / "first.py").touch()
    (root / "b").mkdir()
    (root / "b" / "second.py").touch()

    tick = 0.0

    def advancing_clock() -> float:
        nonlocal tick
        tick += 0.01
        return tick

    monkeypatch.setattr(project_files, "monotonic", advancing_clock)
    monkeypatch.setattr(project_files, "_FIRST_PROGRESS_INTERVAL_SECONDS", 0.0)

    swapped = False

    def swap_root(snapshot: ProjectSnapshot) -> None:
        nonlocal swapped
        paths = {entry.display_path for entry in snapshot.entries}
        if not swapped and "a/first.py" in paths:
            moved = tmp_path / "moved_root"
            root.rename(moved)
            root.symlink_to(moved, target_is_directory=True)
            swapped = True

    snapshot = collect_project_snapshot(
        _config(root, timeout_seconds=10.0),
        on_progress=swap_root,
        _backend="native",
    )

    assert swapped
    paths = [entry.display_path for entry in snapshot.entries]
    assert "a/first.py" in paths
    assert "b/second.py" not in paths


def test_importing_project_files_keeps_native_extension_lazy() -> None:
    env = {**os.environ, "PYTHONPATH": str(REPO_ROOT / "src")}
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys, wisp.project_files; "
            "assert 'wisp._native' not in sys.modules; "
            "assert 'wisp.tools.search.tools' not in sys.modules",
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr
