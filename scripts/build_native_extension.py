"""Build and install Wisp's optional ``wisp._native`` extension into ``src/wisp``."""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parent.parent
_PACKAGE_DIR = _REPO_ROOT / "src" / "wisp"
_CLEAN_PATTERNS = ("_native*.so", "_native*.pyd")


def artifact_names(platform: str) -> tuple[str, str]:
    """Return ``(cargo_library_name, python_extension_name)`` for ``platform``.

    Args:
        platform (str): Platform identifier such as ``sys.platform``.

    Returns:
        tuple[str, str]: Built cdylib filename in Cargo's output directory and
        the importable extension filename under ``src/wisp``.
    """

    if platform == "darwin":
        return ("lib_native.dylib", "_native.abi3.so")
    if platform == "win32":
        return ("_native.dll", "_native.pyd")
    return ("lib_native.so", "_native.abi3.so")


def resolve_target_dir(repo_root: Path, env: dict[str, str] | None = None) -> Path:
    """Resolve Cargo's target directory, honoring ``CARGO_TARGET_DIR``."""

    environment = os.environ if env is None else env
    raw = environment.get("CARGO_TARGET_DIR")
    if not raw:
        return repo_root / "target"
    candidate = Path(raw)
    return candidate if candidate.is_absolute() else repo_root / candidate


def build_command(*, release: bool = False, locked: bool = False) -> list[str]:
    """Build the Cargo command for the ``wisp-python`` extension crate."""

    command = ["cargo", "build", "-p", "wisp-python"]
    if release:
        command.append("--release")
    if locked:
        command.append("--locked")
    return command


def build_env(platform: str, base_env: dict[str, str] | None = None) -> dict[str, str]:
    """Return the Cargo subprocess environment.

    On POSIX platforms, ``wisp-python`` builds against ``abi3-py311`` without
    linking ``libpython``. Setting ``PYO3_NO_PYTHON=1`` skips interpreter
    discovery and prevents ``PATH`` changes from invalidating ``pyo3`` caches.
    """

    env = dict(os.environ if base_env is None else base_env)
    if platform != "win32":
        env.setdefault("PYO3_NO_PYTHON", "1")
    return env


def install_artifact(source: Path, destination: Path) -> None:
    """Atomically copy a built extension into ``destination``."""

    if not source.is_file():
        raise FileNotFoundError(f"wisp-python build did not produce {source}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        dir=destination.parent,
        prefix=".wisp-native-",
        suffix=".tmp",
    )
    tmp_path = Path(tmp_name)
    try:
        os.close(fd)
        shutil.copy2(source, tmp_path)
        os.replace(tmp_path, destination)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def clean_installed_extensions(
    package_dir: Path = _PACKAGE_DIR,
    *,
    exclude: Path | None = None,
) -> list[Path]:
    """Remove locally built ``wisp._native`` extension files from ``package_dir``."""

    excluded = None if exclude is None else exclude.resolve()
    removed: list[Path] = []
    for pattern in _CLEAN_PATTERNS:
        for path in sorted(package_dir.glob(pattern)):
            if excluded is not None and path.resolve() == excluded:
                continue
            if path.is_file() or path.is_symlink():
                path.unlink()
                removed.append(path)
    return removed


def build_and_install(
    *,
    repo_root: Path = _REPO_ROOT,
    release: bool = False,
    locked: bool = False,
    platform: str = sys.platform,
) -> Path:
    """Build ``wisp-python`` with Cargo and install ``wisp._native`` into ``src/wisp``.

    Args:
        repo_root (Path): Repository root containing ``Cargo.toml`` and ``src/wisp``.
        release (bool): Build with Cargo's release profile.
        locked (bool): Pass ``--locked`` to Cargo.
        platform (str): Target platform name (defaults to ``sys.platform``).

    Returns:
        Path: Installed extension path under ``src/wisp``.
    """

    env = build_env(platform)
    subprocess.run(
        build_command(release=release, locked=locked),
        cwd=repo_root,
        env=env,
        check=True,
    )
    cargo_name, python_name = artifact_names(platform)
    profile = "release" if release else "debug"
    source = resolve_target_dir(repo_root, env) / profile / cargo_name
    destination = repo_root / "src" / "wisp" / python_name
    install_artifact(source, destination)
    clean_installed_extensions(destination.parent, exclude=destination)
    return destination


def _parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Build the wisp-python PyO3 crate and install wisp._native into src/wisp."
    )
    parser.add_argument(
        "--release",
        action="store_true",
        help="Build the release profile instead of debug.",
    )
    parser.add_argument(
        "--locked",
        action="store_true",
        help="Require Cargo.lock to remain up to date.",
    )
    parser.add_argument(
        "--clean",
        action="store_true",
        help="Remove locally built wisp._native binaries from src/wisp and exit.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    """CLI entry point for building or cleaning ``wisp._native``."""

    args = _parse_args(argv)
    if args.clean:
        removed = clean_installed_extensions(_PACKAGE_DIR)
        if not removed:
            print("No local wisp._native binaries found in src/wisp.")
            return 0
        for path in removed:
            print(f"Removed {path.relative_to(_REPO_ROOT)}")
        return 0

    destination = build_and_install(release=args.release, locked=args.locked)
    print(f"Installed wisp._native at {destination.relative_to(_REPO_ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
