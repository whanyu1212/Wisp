from __future__ import annotations

import tomllib

from packaging.version import Version

from tests.support.paths import REPO_ROOT
from wisp import __version__


def _expected_cargo_version() -> str:
    version = Version(__version__)
    expected = version.base_version
    if version.pre is not None:
        label, number = version.pre
        cargo_label = {"a": "alpha", "b": "beta", "rc": "rc"}[label]
        expected += f"-{cargo_label}.{number}"

    # Only spelling differs; epochs, post/dev releases, and local labels are
    # not silently dropped from the exact-lockstep contract.
    assert Version(expected) == version
    return expected


def test_rust_tui_package_version_matches_python_distribution() -> None:
    root = REPO_ROOT
    expected = _expected_cargo_version()
    cargo_manifest = tomllib.loads((root / "rust/wisp-tui/Cargo.toml").read_text(encoding="utf-8"))

    assert cargo_manifest["package"]["version"] == expected
    cargo_lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
    locked = next(package for package in cargo_lock["package"] if package["name"] == "wisp-tui")
    assert locked["version"] == expected


def test_desktop_package_version_matches_python_distribution() -> None:
    root = REPO_ROOT
    expected = _expected_cargo_version()
    cargo_manifest = tomllib.loads((root / "desktop/Cargo.toml").read_text(encoding="utf-8"))

    assert cargo_manifest["package"]["version"] == expected
    cargo_lock = tomllib.loads((root / "desktop/Cargo.lock").read_text(encoding="utf-8"))
    locked = next(package for package in cargo_lock["package"] if package["name"] == "wisp-desktop")
    assert locked["version"] == expected
