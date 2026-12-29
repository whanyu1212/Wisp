"""Read-only checks for the winning entries in a trusted skill catalog."""

from __future__ import annotations

import os
import re
import shutil
from collections.abc import Iterable
from dataclasses import replace
from pathlib import Path

from wisp.skills.models import SkillEntry, SkillPrerequisites
from wisp.tools.context import ToolContext
from wisp.tools.files.paths import is_protected_path

# No paths, options, shell syntax, or version probes. In particular, allowed-tools
# describes permissions in some clients; it is not a list of requirements.
_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.+-]{0,63}")
_BASH_HINT = re.compile(rf"Bash\(({_NAME.pattern}):\*\)")
_NPX_HINT = re.compile(rf"(?:^|[\s,])Bash\(npx ({_NAME.pattern}):\*\)(?=$|[\s,])")
_MAX_NAMES = 8


def _check(entry: SkillEntry, cache: dict[str, bool], path: str) -> SkillPrerequisites | None:
    declared = dict(entry.metadata).get("wisp-requires-bins")
    required = tuple(dict.fromkeys(declared.split())) if declared is not None else ()
    if declared is not None and (
        not required or len(required) > _MAX_NAMES or not all(map(_NAME.fullmatch, required))
    ):
        return SkillPrerequisites(invalid=True)

    hints = dict.fromkeys(
        match[1]
        for token in (entry.allowed_tools or "").replace(",", " ").split()
        if (match := _BASH_HINT.fullmatch(token)) and match[1] not in required
    )
    if not required and not hints:
        return None

    def found(name: str) -> bool:
        if name not in cache:
            cache[name] = bool(path and shutil.which(name, path=path))
        return cache[name]

    suggested = tuple(hints)[:_MAX_NAMES]
    return SkillPrerequisites(
        found=tuple(name for name in required if found(name)),
        missing=tuple(name for name in required if not found(name)),
        hints_found=tuple(name for name in suggested if found(name)),
        hints_missing=tuple(name for name in suggested if not found(name)),
    )


def check_prerequisites(entries: Iterable[SkillEntry]) -> tuple[SkillEntry, ...]:
    """Check PATH once per name during discovery, not during RPC, loading or prompting."""

    # Relative entries depend on the working directory and may point into a project.
    path = os.pathsep.join(p for p in os.get_exec_path() if os.path.isabs(p))
    cache: dict[str, bool] = {}
    return tuple(replace(entry, prerequisites=_check(entry, cache, path)) for entry in entries)


def _local_executable(path: Path, root: Path, context: ToolContext) -> bool:
    # npm launchers are often symlinks into the same workspace. Report only the
    # requested relative name, never the link target or file contents.
    try:
        if is_protected_path(path, context):
            return False
        target = path.resolve(strict=True)
        return (
            target.is_relative_to(root)
            and not is_protected_path(target, context)
            and target.is_file()
            and os.access(target, os.X_OK)
        )
    except (OSError, RuntimeError):
        return False


def _local_candidates(
    missing: tuple[str, ...], packages: tuple[str, ...], context: ToolContext
) -> list[str]:
    if context.workspace_root is None:
        return []
    try:
        root = context.workspace_root.resolve(strict=True)
        cwd = context.cwd.resolve(strict=True)
    except (OSError, RuntimeError):
        return []
    if not cwd.is_relative_to(root):
        return []

    candidates: list[str] = []
    for base in dict.fromkeys((cwd, root)):
        for directory, names in (
            ("node_modules/.bin", (*packages, *missing)),
            (".venv/bin", missing),
        ):
            for name in dict.fromkeys(names):
                if not _NAME.fullmatch(name):
                    continue
                relative = f"{directory}/{name}"
                if _local_executable(base / relative, root, context):
                    location = "current directory" if base == cwd else "workspace root"
                    candidates.append(f"{relative} ({location})")
                    if len(candidates) == _MAX_NAMES:
                        return candidates
    return candidates


def runtime_notes(entry: SkillEntry, context: ToolContext) -> str:
    """Give the model actionable exceptions, not a second copy of the catalog."""

    checks = entry.prerequisites
    required = checks.missing if checks else ()
    hints = checks.hints_missing if checks else ()
    packages = tuple(dict.fromkeys(_NPX_HINT.findall(entry.allowed_tools or "")))[:_MAX_NAMES]
    if not (required or hints or packages):
        return ""
    lines = []
    if required:
        lines.append(f"Required but not on PATH at discovery: {', '.join(required)}.")
    if hints:
        lines.append(f"Optional command hints not on PATH at discovery: {', '.join(hints)}.")
    local = _local_candidates((*required, *hints), packages, context)
    if local:
        lines.append(f"Local candidates (not run or verified): {', '.join(local)}.")
    if not lines:
        return ""
    lines.append("Check existing alternatives before installing anything. Normal approvals apply.")
    return "[WISP RUNTIME NOTES]\n" + "\n".join(lines)
