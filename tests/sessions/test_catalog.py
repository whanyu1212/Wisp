"""Bounded session discovery and stable cursor contracts."""

import os
from collections.abc import Callable
from pathlib import Path

import anyio
import pytest

from wisp.messages import Message
from wisp.rpc.commands import GetSessionsCommand
from wisp.rpc.framing import RpcFrameError, encode_rpc_frame
from wisp.rpc.session.read import _session_catalog_report
from wisp.sessions.catalog import read_catalog_page
from wisp.sessions.errors import SessionError
from wisp.sessions.file_io import open_session_snapshot
from wisp.sessions.jsonl import JsonlSession, JsonlSessionStore, SessionSummary
from wisp.sessions.summaries import read_session_summary_metadata


def seed(root: Path, count: int) -> tuple[JsonlSessionStore, list[JsonlSession]]:
    store = JsonlSessionStore(root)
    sessions = [store.create() for _ in range(count)]

    async def write() -> None:
        for index, session in enumerate(sessions):
            await session.append_message(Message(role="user", content="not searchable"))
            if index % 2:
                await session.set_name("Straße duplicate")
            os.utime(session.path, ns=(1_800_000_000_000_000_000 + index,) * 2)

    anyio.run(write)
    return store, sessions


def test_catalog_walks_more_than_200_sessions_in_both_directions(tmp_path: Path) -> None:
    store, sessions = seed(tmp_path, 207)
    page = store.catalog_page(limit=50)
    ids = [item.session_id for item in page.sessions]
    assert page.previous_cursor is None
    first = page
    second = store.catalog_page(limit=50, cursor=page.next_cursor)
    assert store.catalog_page(limit=50, cursor=second.previous_cursor) == first
    while page.next_cursor:
        page = store.catalog_page(limit=50, cursor=page.next_cursor)
        ids.extend(item.session_id for item in page.sessions)
    assert ids == [session.session_id for session in reversed(sessions)]
    assert store.catalog_page(limit=0).sessions == ()


def test_search_literal_unicode_names_ids_and_renames(tmp_path: Path) -> None:
    store, sessions = seed(tmp_path, 5)
    page = store.catalog_page(query=" STRASSE ", limit=1)
    assert page.query == "strasse"
    assert page.sessions[0].session_id == sessions[3].session_id
    assert (
        store.catalog_page(query="strasse", cursor=page.next_cursor).sessions[0].session_id
        == sessions[1].session_id
    )
    assert store.catalog_page(query=sessions[0].session_id.upper()).sessions[0].name is None
    assert store.catalog_page(query="not searchable").sessions == ()
    assert store.catalog_page(query=".*").sessions == ()
    anyio.run(sessions[3].set_name, "renamed")
    os.utime(sessions[3].path, ns=(1_800_000_000_000_000_003,) * 2)
    next_page = store.catalog_page(query="strasse", cursor=page.next_cursor)
    assert [item.session_id for item in next_page.sessions] == [sessions[1].session_id]
    assert len(store.catalog_page(query="strasse").sessions) == 1


def test_readonly_catalog_preserves_files(tmp_path: Path) -> None:
    store, sessions = seed(tmp_path, 4)
    expected = {session.path: session.path.read_bytes() + b'{"unfinished":' for session in sessions}
    expected[tmp_path / "uncommitted.jsonl"] = b'{"partial first entry":'
    for path, data in expected.items():
        path.write_bytes(data)
        path.with_suffix(".jsonl.lock").unlink(missing_ok=True)
    before = set(tmp_path.iterdir())

    first = store.catalog_page(query="strasse", limit=1, read_only=True)
    second = store.catalog_page(query="strasse", cursor=first.next_cursor, read_only=True)
    assert first.next_cursor is not None
    assert second.previous_cursor is not None
    assert {first.sessions[0].session_id, second.sessions[0].session_id} == {
        sessions[1].session_id,
        sessions[3].session_id,
    }
    assert all(page.sessions[0].name == "Straße duplicate" for page in (first, second))
    assert len(store.catalog_page(read_only=True).sessions) == 4
    assert set(tmp_path.iterdir()) == before
    assert {path: path.read_bytes() for path in expected} == expected


def test_ties_are_deterministic_and_deletion_continues_pagination(tmp_path: Path) -> None:
    store, sessions = seed(tmp_path, 4)
    for session in sessions:
        os.utime(session.path, ns=(1_800_000_000_000_000_000,) * 2)
    page = store.catalog_page(limit=2)
    assert [item.path.name for item in page.sessions] == sorted(
        (session.path.name for session in sessions), reverse=True
    )[:2]
    deleted = sorted((session.path for session in sessions), key=lambda p: p.name)[0]
    deleted.unlink()
    rest = store.catalog_page(limit=2, cursor=page.next_cursor)
    expected_tail = sorted(
        (session.path.name for session in sessions if session.path != deleted), reverse=True
    )[2:]
    assert [item.path.name for item in rest.sessions] == expected_tail


@pytest.mark.parametrize("cursor", ["bad", "W10=", "x" * 4097])
def test_invalid_cursors(tmp_path: Path, cursor: str) -> None:
    with pytest.raises(SessionError, match="Invalid"):
        JsonlSessionStore(tmp_path).catalog_page(cursor=cursor)


def test_query_binding_bounds_and_corrupt_metadata(tmp_path: Path) -> None:
    store, _ = seed(tmp_path, 3)
    cursor = store.catalog_page(limit=1).next_cursor
    with pytest.raises(SessionError, match="Invalid"):
        store.catalog_page(query="different", cursor=cursor)
    with pytest.raises(ValueError):
        store.catalog_page(query="界" * 342)
    with pytest.raises(ValueError):
        GetSessionsCommand(query="界" * 342)
    (tmp_path / "broken.jsonl").write_text("not json\n")
    with pytest.raises(SessionError):
        store.catalog_page()


def test_unfiltered_page_only_parses_returned_summaries(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store, _ = seed(tmp_path, 20)
    read = store._summary_for_path
    seen: list[Path] = []

    def summary(
        path: Path, *, check_cancelled: Callable[[], None] | None = None, read_only: bool = False
    ) -> SessionSummary:
        seen.append(path)
        return read(path, check_cancelled=check_cancelled, read_only=read_only)

    monkeypatch.setattr(store, "_summary_for_path", summary)
    assert len(store.catalog_page(limit=3).sessions) == 3
    assert len(seen) == 3


def test_concurrent_append_and_vanished_file_during_scan_do_not_abort_pagination(
    tmp_path: Path,
) -> None:
    store, sessions = seed(tmp_path, 4)
    mutated = False

    def summary(path: Path) -> SessionSummary:
        nonlocal mutated
        result = store._summary_for_path(path, read_only=True)
        if not mutated and path == sessions[-1].path:
            mutated = True
            anyio.run(sessions[0].append_message, Message(role="user", content="active turn"))
            sessions[1].path.unlink()
        return result

    page = read_catalog_page(
        files=lambda: store._read_only_session_files(lambda: None),
        summary=summary,
        limit=2,
        query="",
        cursor=None,
        check_cancelled=lambda: None,
    )
    assert [item.session_id for item in page.sessions] == [
        sessions[3].session_id,
        sessions[2].session_id,
    ]
    assert page.next_cursor is not None
    rest = store.catalog_page(limit=2, cursor=page.next_cursor, read_only=True)
    assert [item.session_id for item in rest.sessions] == [sessions[0].session_id]


@pytest.mark.parametrize("read_only", [False, True])
def test_concurrent_turn_append_between_pages_preserves_pagination(
    tmp_path: Path, read_only: bool
) -> None:
    store, sessions = seed(tmp_path, 4)
    before_sidecars = set(tmp_path.iterdir())
    first = store.catalog_page(limit=2, read_only=read_only)
    assert [item.session_id for item in first.sessions] == [
        sessions[3].session_id,
        sessions[2].session_id,
    ]

    anyio.run(sessions[3].append_message, Message(role="user", content="turn in another tab"))
    os.utime(sessions[3].path, ns=(1_900_000_000_000_000_000,) * 2)

    second = store.catalog_page(limit=2, cursor=first.next_cursor, read_only=read_only)
    assert [item.session_id for item in second.sessions] == [
        sessions[1].session_id,
        sessions[0].session_id,
    ]
    if read_only:
        assert {path for path in tmp_path.iterdir() if path.name.endswith(".lock")} == {
            path for path in before_sidecars if path.name.endswith(".lock")
        }


def test_open_session_snapshot_allows_append_when_opted_in_and_rejects_truncation(
    tmp_path: Path,
) -> None:
    store, sessions = seed(tmp_path, 1)
    path = sessions[0].path
    initial_bytes = path.read_bytes()

    with open_session_snapshot(path, allow_append=True) as (_, lines):
        read_lines = list(lines)
        assert len(read_lines) == 1
        with path.open("ab") as stream:
            stream.write(b'{"partial_or_appended": true}\n')

    with pytest.raises(SessionError, match="changed while it was being read"):
        with open_session_snapshot(path, allow_append=True) as (_, lines):
            next(lines)
            with path.open("wb") as stream:
                stream.write(initial_bytes[:10])

    path.write_bytes(initial_bytes)
    with pytest.raises(SessionError, match="changed while it was being read"):
        with open_session_snapshot(path) as (_, lines):
            next(lines)
            with path.open("ab") as stream:
                stream.write(b'{"strict": true}\n')


def test_summary_scan_checks_cancellation_between_lines(tmp_path: Path) -> None:
    store, sessions = seed(tmp_path, 1)

    async def append() -> None:
        for _ in range(30):
            await sessions[0].append_message(Message(role="user", content="line"))

    anyio.run(append)
    calls = 0

    def cancel() -> None:
        nonlocal calls
        calls += 1
        if calls == 10:
            raise RuntimeError("cancelled")

    with pytest.raises(RuntimeError, match="cancelled"):
        read_session_summary_metadata(sessions[0].path, check_cancelled=cancel)
    assert store.catalog_page().sessions[0].entry_count == 31


def test_scan_cancellation(tmp_path: Path) -> None:
    store, _ = seed(tmp_path, 2)
    calls = 0

    def cancel() -> None:
        nonlocal calls
        calls += 1
        if calls == 4:
            raise RuntimeError("cancelled")

    with pytest.raises(RuntimeError, match="cancelled"):
        store.catalog_page(check_cancelled=cancel)


def test_frame_reduction_preserves_continuation(tmp_path: Path) -> None:
    store, sessions = seed(tmp_path, 12)
    full = _session_catalog_report(
        store,
        limit=12,
        query="",
        cursor=None,
        command_id="catalog",
        selected_session=None,
        selected_session_name=None,
    )
    budget = len(encode_rpc_frame(full, max_frame_bytes=1_000_000)) // 2
    first = _session_catalog_report(
        store,
        limit=12,
        query="",
        cursor=None,
        command_id="catalog",
        selected_session=None,
        selected_session_name=None,
        max_frame_bytes=budget,
    )
    assert 0 < len(first.sessions) < 12
    rest = store.catalog_page(cursor=first.next_cursor)
    assert [s.session_id for s in (*first.sessions, *rest.sessions)] == [
        s.session_id for s in reversed(sessions)
    ]
    with pytest.raises(RpcFrameError):
        _session_catalog_report(
            store,
            limit=1,
            query="",
            cursor=None,
            command_id="catalog",
            selected_session=None,
            selected_session_name=None,
            max_frame_bytes=10,
        )
