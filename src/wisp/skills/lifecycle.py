"""Async catalog loading at trusted application boundaries."""

from __future__ import annotations

from functools import partial
from pathlib import Path

import anyio

from wisp.skills.discovery import discover_skills
from wisp.skills.models import SkillCatalog
from wisp.skills.package import bundled_skills_root


async def discover_skill_catalog(
    *,
    project_root: Path | None,
    trusted: bool,
    protected_paths: tuple[str, ...],
    home_dir: Path | None = None,
    plugins_root: Path | None = None,
) -> SkillCatalog:
    """Discover user, enabled plugin, and trust-eligible project skills off the event loop."""

    resolved_home = home_dir if home_dir is not None else Path.home()
    return await anyio.to_thread.run_sync(
        partial(
            discover_skills,
            home_dir=resolved_home,
            project_root=project_root if trusted else None,
            protected_paths=protected_paths,
            package_root=bundled_skills_root(),
            plugins_root=plugins_root,
        ),
        abandon_on_cancel=True,
    )


__all__ = ["discover_skill_catalog"]
