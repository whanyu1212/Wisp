"""Read-only checks for the winning entries in a trusted skill catalog."""

from __future__ import annotations

import os
import re
import shutil
from collections.abc import Iterable
from dataclasses import replace

from wisp.skills.models import SkillEntry, SkillPrerequisites

# No paths, options, shell syntax, or version probes. In particular, allowed-tools
# describes permissions in some clients; it is not a list of requirements.
_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.+-]{0,63}")
_BASH_HINT = re.compile(r"Bash\(([A-Za-z0-9][A-Za-z0-9_.+-]{0,63}):\*\)")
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
        for token in (entry.allowed_tools or "").split()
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
