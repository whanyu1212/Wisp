"""Unit and adversarial tests for ``JsonlSessionStore.delete``."""

from __future__ import annotations

import os
import shutil
from pathlib import Path

import anyio
import pytest

from wisp.messages import Message
from wisp.sessions.errors import AmbiguousSessionError, SessionError, SessionNotFoundError
from wisp.sessions.jsonl import JsonlSessionStore

_PNG = (Path(__file__).parents[1] / "fixtures" / "images" / "pixel.png").read_bytes()


def test_delete_removes_file_and_scratch_preserves_images(tmp_path: Path) -> None:
    store = JsonlSessionStore(tmp_path / "sessions")
    kept = store.create()
    removed = store.create()

    async def populate() -> tuple[Path, Path]:
        image = await removed.store_image(_PNG)
        await removed.append_message(Message(role="user", content="remove me", images=(image,)))
        await kept.append_message(Message(role="user", content="keep me", images=(image,)))
        scratch_dir = await removed.ensure_scratch_directory()
        (scratch_dir / "note.txt").write_text("temporary artifact", encoding="utf-8")
        return store.root / "images" / image.sha256, scratch_dir

    image_file, scratch_dir = anyio.run(populate)
    assert removed.path.is_file()
    assert scratch_dir.is_dir()
    assert image_file.is_file()

    result = store.delete(
        removed.session_id,
        active_session_id=kept.session_id,
        active_session_path=kept.path,
    )

    assert result.session_id == removed.session_id
    assert result.path == removed.path.resolve(strict=False)
    assert result.scratch_removed is True
    assert not removed.path.exists()
    assert not scratch_dir.exists()
    assert image_file.is_file()
    assert kept.path.is_file()


def test_delete_rejects_missing_and_ambiguous_ids(tmp_path: Path) -> None:
    store = JsonlSessionStore(tmp_path / "sessions")
    first = store.create()
    anyio.run(first.append_message, Message(role="user", content="first"))

    with pytest.raises(SessionNotFoundError, match="Session not found"):
        store.delete("missing-session-id")

    duplicate_path = store.root / "20261201-000000-duplicate.jsonl"
    shutil.copy2(first.path, duplicate_path)

    with pytest.raises(AmbiguousSessionError, match="more than one file"):
        store.delete(first.session_id)

    assert first.path.is_file()
    assert duplicate_path.is_file()


def test_delete_refuses_active_session_by_id_or_path(tmp_path: Path) -> None:
    store = JsonlSessionStore(tmp_path / "sessions")
    active = store.create()
    anyio.run(active.append_message, Message(role="user", content="active"))

    with pytest.raises(SessionError, match="active session"):
        store.delete(active.session_id, active_session_id=active.session_id)
    with pytest.raises(SessionError, match="active session"):
        store.delete(active.session_id, active_session_path=active.path)

    assert active.path.is_file()


@pytest.mark.parametrize(
    "invalid_id",
    [
        "",
        "../escape",
        "/tmp/evil.jsonl",
        "nested/session",
        r"nested\session",
        "..",
        ".",
        "session.jsonl",
        "bad\x00id",
        "a" * 129,
    ],
    ids=[
        "empty",
        "dotdot-prefix",
        "absolute",
        "slash",
        "backslash",
        "dotdot",
        "dot",
        "extension",
        "nul",
        "too-long",
    ],
)
def test_delete_rejects_invalid_and_escaped_ids(tmp_path: Path, invalid_id: str) -> None:
    store = JsonlSessionStore(tmp_path / "sessions")
    saved = store.create()
    anyio.run(saved.append_message, Message(role="user", content="safe"))

    with pytest.raises(ValueError, match="Invalid session ID"):
        store.delete(invalid_id)

    assert saved.path.is_file()


def test_delete_does_not_match_session_id_prefix(tmp_path: Path) -> None:
    store = JsonlSessionStore(tmp_path / "sessions")
    saved = store.create()
    anyio.run(saved.append_message, Message(role="user", content="exact id only"))

    with pytest.raises(SessionNotFoundError, match="Session not found"):
        store.delete(saved.session_id[:8])

    assert saved.path.is_file()


def test_delete_refuses_symlinked_session_and_scratch(tmp_path: Path) -> None:
    if not hasattr(os, "symlink"):
        pytest.skip("symlinks are not supported")

    store = JsonlSessionStore(tmp_path / "sessions")
    store.root.mkdir(parents=True)
    external = tmp_path / "external.jsonl"
    external_dir = tmp_path / "external-scratch"
    external_dir.mkdir()
    secret = external_dir / "keep.txt"
    secret.write_text("do not delete", encoding="utf-8")

    donor = store.create()
    anyio.run(donor.append_message, Message(role="user", content="external target"))
    shutil.move(donor.path, external)
    (store.root / "linked.jsonl").symlink_to(external)

    with pytest.raises(SessionNotFoundError, match="Session not found"):
        store.delete(donor.session_id)
    assert external.is_file()

    (store.root / "linked.jsonl").unlink()
    real_session = store.create()
    anyio.run(real_session.append_message, Message(role="user", content="real"))

    scratch_root = store.root / "scratch"
    scratch_root.symlink_to(external_dir, target_is_directory=True)
    with pytest.raises(SessionError, match="not a directory"):
        store.delete(real_session.session_id)
    assert real_session.path.is_file()
    assert secret.is_file()

    scratch_root.unlink()
    scratch_root.mkdir()
    (scratch_root / real_session.session_id).symlink_to(external_dir, target_is_directory=True)
    with pytest.raises(SessionError, match="not a directory"):
        store.delete(real_session.session_id)
    assert real_session.path.is_file()
    assert secret.is_file()


def test_delete_refuses_hardlinked_session_file(tmp_path: Path) -> None:
    if not hasattr(os, "link"):
        pytest.skip("hard links are not supported")

    store = JsonlSessionStore(tmp_path / "sessions")
    saved = store.create()
    anyio.run(saved.append_message, Message(role="user", content="hardlinked"))
    hardlink = tmp_path / "hardlink.jsonl"
    os.link(saved.path, hardlink)

    with pytest.raises(SessionNotFoundError, match="Session not found"):
        store.delete(saved.session_id)
    assert saved.path.is_file()
    assert hardlink.is_file()


def test_delete_refuses_unwritable_lock_sidecar(tmp_path: Path) -> None:
    if os.name != "posix" or (hasattr(os, "geteuid") and os.geteuid() == 0):
        pytest.skip("requires non-root POSIX permissions")

    store = JsonlSessionStore(tmp_path / "sessions")
    saved = store.create()
    anyio.run(saved.append_message, Message(role="user", content="locked"))
    lock_file = saved.path.with_suffix(".jsonl.lock")
    assert lock_file.is_file()
    lock_file.chmod(0o400)
    try:
        with pytest.raises(SessionError, match="Could not delete session file"):
            store.delete(saved.session_id)
        assert saved.path.is_file()
    finally:
        lock_file.chmod(0o600)
