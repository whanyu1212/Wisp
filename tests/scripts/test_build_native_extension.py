"""Unit tests for the local native extension build script and test helper."""

from __future__ import annotations

import subprocess
import tomllib
from pathlib import Path
from types import SimpleNamespace

import pytest
from _pytest.outcomes import Failed, Skipped

from scripts import build_native_extension as builder
from tests.support import native_extension as native_helper
from tests.support.paths import REPO_ROOT


@pytest.mark.parametrize(
    ("platform", "expected"),
    [
        ("darwin", ("lib_native.dylib", "_native.abi3.so")),
        ("linux", ("lib_native.so", "_native.abi3.so")),
        ("win32", ("_native.dll", "_native.pyd")),
    ],
)
def test_artifact_names_match_platform(platform: str, expected: tuple[str, str]) -> None:
    assert builder.artifact_names(platform) == expected


def test_resolve_target_dir_honors_cargo_target_dir(tmp_path: Path) -> None:
    assert builder.resolve_target_dir(tmp_path, {}) == tmp_path / "target"
    assert (
        builder.resolve_target_dir(tmp_path, {"CARGO_TARGET_DIR": "custom-target"})
        == tmp_path / "custom-target"
    )
    absolute = tmp_path / "abs-target"
    assert builder.resolve_target_dir(tmp_path, {"CARGO_TARGET_DIR": str(absolute)}) == absolute


def test_build_command_flags() -> None:
    assert builder.build_command() == ["cargo", "build", "-p", "wisp-python"]
    assert builder.build_command(release=True, locked=True) == [
        "cargo",
        "build",
        "-p",
        "wisp-python",
        "--release",
        "--locked",
    ]


def test_build_env_sets_pyo3_no_python_on_posix_only() -> None:
    assert builder.build_env("linux", {})["PYO3_NO_PYTHON"] == "1"
    assert builder.build_env("darwin", {})["PYO3_NO_PYTHON"] == "1"
    assert builder.build_env("linux", {"PYO3_NO_PYTHON": "0"})["PYO3_NO_PYTHON"] == "0"
    assert "PYO3_NO_PYTHON" not in builder.build_env("win32", {})


def test_install_artifact_replaces_existing_file(tmp_path: Path) -> None:
    source = tmp_path / "lib_native.so"
    source.write_bytes(b"new-binary")
    destination = tmp_path / "src" / "wisp" / "_native.abi3.so"
    destination.parent.mkdir(parents=True)
    destination.write_bytes(b"old-binary")

    builder.install_artifact(source, destination)

    assert destination.read_bytes() == b"new-binary"
    assert list(destination.parent.glob(".wisp-native-*.tmp")) == []


def test_install_artifact_rejects_missing_source(tmp_path: Path) -> None:
    with pytest.raises(FileNotFoundError, match="wisp-python build did not produce"):
        builder.install_artifact(tmp_path / "missing.so", tmp_path / "_native.abi3.so")


def test_clean_removes_only_native_extension_binaries(tmp_path: Path) -> None:
    so_file = tmp_path / "_native.abi3.so"
    pyd_file = tmp_path / "_native.pyd"
    keep_file = tmp_path / "__init__.py"
    for path in (so_file, pyd_file, keep_file):
        path.write_bytes(b"x")

    removed = builder.clean_installed_extensions(tmp_path)

    assert set(removed) == {so_file, pyd_file}
    assert not so_file.exists()
    assert not pyd_file.exists()
    assert keep_file.exists()


def test_build_and_install_runs_cargo_and_copies_output(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    recorded: dict[str, object] = {}

    def fake_run(
        command: list[str],
        *,
        cwd: Path,
        env: dict[str, str],
        check: bool,
    ) -> subprocess.CompletedProcess[bytes]:
        recorded["command"] = command
        recorded["cwd"] = cwd
        recorded["env"] = env
        recorded["check"] = check
        built = cwd / "target" / "release" / "lib_native.dylib"
        built.parent.mkdir(parents=True, exist_ok=True)
        built.write_bytes(b"mach-o")
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    monkeypatch.setattr(builder.subprocess, "run", fake_run)
    stale_shadow = tmp_path / "src" / "wisp" / "_native.cpython-312-darwin.so"
    stale_shadow.parent.mkdir(parents=True, exist_ok=True)
    stale_shadow.write_bytes(b"stale")

    installed = builder.build_and_install(
        repo_root=tmp_path,
        release=True,
        locked=True,
        platform="darwin",
    )

    assert installed == tmp_path / "src" / "wisp" / "_native.abi3.so"
    assert installed.read_bytes() == b"mach-o"
    assert not stale_shadow.exists()
    assert recorded["command"] == [
        "cargo",
        "build",
        "-p",
        "wisp-python",
        "--release",
        "--locked",
    ]
    assert recorded["cwd"] == tmp_path
    assert recorded["check"] is True


def test_require_native_extension_skips_with_hint_by_default(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def missing(_name: str) -> object:
        raise ModuleNotFoundError("No module named 'wisp._native'", name="wisp._native")

    monkeypatch.delenv(native_helper.REQUIRE_NATIVE_EXTENSION_ENV, raising=False)
    monkeypatch.setattr(native_helper.importlib, "import_module", missing)

    with pytest.raises(Skipped, match="scripts/build_native_extension.py"):
        native_helper.require_native_extension(attribute="scan_literal_fd", feature="grep")


def test_require_native_extension_fails_when_required(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def missing(_name: str) -> object:
        raise ModuleNotFoundError("No module named 'wisp._native'", name="wisp._native")

    monkeypatch.setenv(native_helper.REQUIRE_NATIVE_EXTENSION_ENV, "1")
    monkeypatch.setattr(native_helper.importlib, "import_module", missing)

    with pytest.raises(Failed, match="scripts/build_native_extension.py"):
        native_helper.require_native_extension(attribute="scan_literal_fd", feature="grep")


def test_require_native_extension_checks_missing_attribute(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(native_helper.importlib, "import_module", lambda _name: SimpleNamespace())

    monkeypatch.delenv(native_helper.REQUIRE_NATIVE_EXTENSION_ENV, raising=False)
    with pytest.raises(Skipped, match="scan_literal_fd"):
        native_helper.require_native_extension(attribute="scan_literal_fd", feature="grep")

    monkeypatch.setenv(native_helper.REQUIRE_NATIVE_EXTENSION_ENV, "1")
    with pytest.raises(Failed, match="scan_literal_fd"):
        native_helper.require_native_extension(attribute="scan_literal_fd", feature="grep")


def test_require_native_extension_reraises_unrelated_import_error(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def broken(_name: str) -> object:
        raise ModuleNotFoundError("No module named 'other'", name="other")

    monkeypatch.delenv(native_helper.REQUIRE_NATIVE_EXTENSION_ENV, raising=False)
    monkeypatch.setattr(native_helper.importlib, "import_module", broken)

    with pytest.raises(ModuleNotFoundError, match="other"):
        native_helper.require_native_extension(attribute="scan_literal_fd", feature="grep")


def test_local_native_binaries_are_excluded_from_git_and_pure_builds() -> None:
    expected = {"/src/wisp/_native*.so", "/src/wisp/_native*.pyd"}
    gitignore_lines = {
        line.strip() for line in (REPO_ROOT / ".gitignore").read_text(encoding="utf-8").splitlines()
    }
    assert expected <= gitignore_lines

    pyproject = tomllib.loads((REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8"))
    source_exclude = set(pyproject["tool"]["uv"]["build-backend"]["source-exclude"])
    assert expected <= source_exclude
