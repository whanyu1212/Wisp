"""Helpers for tests that compare Python fallbacks against ``wisp._native``."""

from __future__ import annotations

import importlib
import os
from types import ModuleType
from typing import NoReturn

import pytest

REQUIRE_NATIVE_EXTENSION_ENV = "REQUIRE_NATIVE_EXTENSION"
LOCAL_BUILD_COMMAND = "uv run python scripts/build_native_extension.py"
_TRUTHY_ENV_VALUES = frozenset({"1", "true", "yes"})


def native_extension_required() -> bool:
    """Return whether missing ``wisp._native`` support must fail instead of skipping."""

    raw = os.environ.get(REQUIRE_NATIVE_EXTENSION_ENV, "")
    return raw.strip().lower() in _TRUTHY_ENV_VALUES


def missing_native_extension_message() -> str:
    """Return a one-line hint explaining how to build ``wisp._native`` locally."""

    return f"wisp._native is not built; run `{LOCAL_BUILD_COMMAND}` to build it locally"


def skip_or_fail_native_extension(reason: str) -> NoReturn:
    """Fail when ``REQUIRE_NATIVE_EXTENSION`` is enabled, otherwise skip at module level."""

    if native_extension_required():
        pytest.fail(reason, pytrace=False)
    pytest.skip(reason, allow_module_level=True)


def require_native_extension(*, attribute: str, feature: str) -> ModuleType:
    """Import ``wisp._native`` and check a required export, skipping or failing if absent.

    Args:
        attribute (str): Symbol expected on ``wisp._native``.
        feature (str): Human-readable feature name for skip/failure messages.

    Returns:
        ModuleType: The imported ``wisp._native`` extension module.

    Raises:
        ModuleNotFoundError: Re-raised when importing ``wisp._native`` fails due to a
            different missing module rather than ``wisp._native`` itself.
    """

    try:
        native: ModuleType | None = importlib.import_module("wisp._native")
    except ModuleNotFoundError as exc:
        if exc.name != "wisp._native":
            raise
        native = None
    if native is None:
        skip_or_fail_native_extension(missing_native_extension_message())
    if not hasattr(native, attribute):
        skip_or_fail_native_extension(
            f"installed wisp._native does not include {feature} ({attribute}); "
            f"rebuild with `{LOCAL_BUILD_COMMAND}`"
        )
    return native
