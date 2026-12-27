"""Exercise the docked approval panel through a real terminal and a scripted RPC peer."""

from __future__ import annotations

import os
import pty
import sys
import termios
from pathlib import Path

import pytest

from tests.tui_e2e.support import (
    CONTEXT_STATS_BACKEND,
    complete_logged_commands,
    context_stats_ready,
    frame_cursor,
    run_settled,
    screen_shows,
)
from tests.tui_e2e.test_readiness import _rust_binary, _TuiProcess
from wisp import __version__

_BACKEND = (
    CONTEXT_STATS_BACKEND
    + """
import json
import sys
from pathlib import Path

from wisp.events import (
    RpcConnectionCatalogReported, RpcConnectionCatalogSnapshot, RpcMessagesReported,
    RpcModelCatalogReported, RpcModelCatalogSnapshot, RpcModelSelectionSnapshot,
    ToolApprovalRequested, ToolApprovalResolved, ToolCallRequested, ToolResultReady,
)


def emit(event):
    print(event.model_dump_json(), flush=True)


def finish(command):
    emit(RpcCommandFinished(command_id=command["id"], command_type=command["type"], ok=True))


request = json.loads(sys.stdin.readline())
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": request["frontend_version"],
    "capabilities": [],
    "limits": {"max_client_frame_bytes": 67108864, "max_server_frame_bytes": 67108864},
}), flush=True)

turn = 0
for line in sys.stdin:
    command = json.loads(line)
    kind = command["type"]
    if kind == "get_session_stats":
        report_stats(command, session_id="approval-test")
        continue
    if kind == "get_skills":
        report_skills(command)
        continue
    if kind == "get_connection_catalog":
        emit(RpcConnectionCatalogReported(
            command_id=command["id"], catalog=RpcConnectionCatalogSnapshot(),
        ))
    elif kind == "get_model_catalog":
        emit(RpcModelCatalogReported(
            command_id=command["id"],
            catalog=RpcModelCatalogSnapshot(selection=RpcModelSelectionSnapshot(provider="fake")),
        ))
    elif kind == "get_messages":
        emit(RpcMessagesReported(
            command_id=command["id"], session_id="approval-test",
            session_path=Path.cwd() / "approval-test.jsonl",
        ))
    elif kind == "prompt":
        prompt = command
        turn += 1
        call_id = f"check-{turn}"
        call = dict(call_id=call_id, name="bash", arguments={
            "command": "cargo test --lib", "cwd": "rust/wisp-tui",
        })
        emit(ToolCallRequested(**call))
        prefix = "cargo test" if sys.argv[2] == "prefix" else None
        emit(ToolApprovalRequested(
            **call, safety="command", command_prefix=prefix, outside_sandbox=True,
            prompt_reason="Auto commands: Seatbelt containment unavailable.",
        ))
        continue
    elif kind == "approval":
        with open(sys.argv[1], "a", encoding="utf-8") as log:
            log.write(line)
        approved = command["approved"]
        emit(ToolApprovalResolved(call_id=call_id, name="bash", approved=approved))
        emit(ToolResultReady(
            call_id=call_id, name="bash", is_error=not approved,
            output="hello" if approved else "Approval denied",
            failure_code=None if approved else "approval_denied",
        ))
        finish(command)
        finish(prompt)
        continue
    finish(command)
    if kind == "shutdown":
        break
"""
)


def _launch(tmp_path: Path, log: Path, *, prefix: bool = False) -> _TuiProcess:
    binary = _rust_binary()
    backend = tmp_path / "approval_backend.py"
    backend.write_text(_BACKEND, encoding="utf-8")
    child, fd = pty.fork()
    if child == 0:
        os.chdir(tmp_path)
        environment = {**os.environ, "HOME": str(tmp_path), "USERPROFILE": str(tmp_path)}
        environment.pop("WISP_RUST_TUI_BINDINGS_JSON", None)
        os.execve(
            str(binary),
            [
                str(binary),
                "--expected-backend-version",
                __version__,
                "--",
                sys.executable,
                str(backend),
                str(log),
                "prefix" if prefix else "plain",
            ],
            environment,
        )
    tui = _TuiProcess(child, fd, termios.tcgetattr(fd))
    tui.resize(width=100)
    return tui


def _wait_for(tui: _TuiProcess, text: str) -> None:
    tui.wait_until(
        lambda output: screen_shows(output, text),
        failure=f"approval panel did not show {text!r}",
    )


_DOWN = b"\x1b[B"


@pytest.mark.process
@pytest.mark.parametrize(
    ("steps", "answer_key", "approved", "scope", "reason"),
    [
        pytest.param(
            (
                (b"f", "Reason for the agent:"),
                (b"Run focused tests first.", "Run focused tests first."),
            ),
            b"\r",
            False,
            None,
            "User denied this call: Run focused tests first.",
            id="deny-with-feedback",
        ),
        pytest.param(
            ((b"f", "Reason for the agent:"), (b"\x1b", "2  Deny")),
            b"\x1b",
            False,
            None,
            "Denied from TUI: cancelled",
            id="cancel-feedback-then-deny",
        ),
        pytest.param(
            (
                (b"i", "Shell command"),
                (b"1yp\r", "Read only"),
                (b"\x1b", "Always allow `cargo test` (saved)"),
            ),
            b"p",
            True,
            "command_prefix_project",
            None,
            id="inspect-before-saving",
        ),
        pytest.param(
            ((_DOWN, "› 1  Allow once"), (_DOWN, "› 2  Deny")),
            b"\r",
            False,
            None,
            "Denied from TUI",
            id="arrows-then-enter",
        ),
        pytest.param(
            ((_DOWN, "› 1  Allow once"), (_DOWN, "› 2  Always allow `cargo test` (saved)")),
            b"\r",
            True,
            "command_prefix_project",
            None,
            id="arrows-save-prefix",
        ),
        pytest.param((), b"2", False, None, "Denied from TUI", id="digit-denies"),
        pytest.param((), b"y", True, None, None, id="allow-once"),
        pytest.param(
            ((b"\r", "Choose with ↑↓, then press Enter."), (_DOWN, "› 1  Allow once")),
            b"n",
            False,
            None,
            "Denied from TUI",
            id="bare-enter-keeps-decision-pending",
        ),
    ],
)
def test_approval_keys(
    tmp_path: Path,
    steps: tuple[tuple[bytes, str], ...],
    answer_key: bytes,
    approved: bool,
    scope: str | None,
    reason: str | None,
) -> None:
    log = tmp_path / "approvals.jsonl"
    prefix = scope == "command_prefix_project"
    tui = _launch(tmp_path, log, prefix=prefix)
    try:
        tui.wait_until(
            lambda output: context_stats_ready(output) and frame_cursor(output) is not None,
            failure="composer was not ready for input",
        )
        tui.send(b"check\r")
        _wait_for(tui, "3  Deny" if prefix else "2  Deny")
        assert screen_shows(tui.output, "Outside sandbox")
        assert screen_shows(tui.output, "cwd: rust/wisp-tui")
        assert screen_shows(tui.output, "Auto commands: Seatbelt containment unavailable.")
        if prefix:
            assert screen_shows(tui.output, "outside the sandbox even in Ask")
        assert not screen_shows(tui.output, "YOLO")
        assert not screen_shows(tui.output, "Allow bash for this session")
        # Enter can only confirm a selection already painted on screen. A bare
        # Enter must leave the same request open for a later deliberate choice.
        for key, expected in steps:
            tui.send(key)
            _wait_for(tui, expected)
        assert not complete_logged_commands(log)
        tui.send(answer_key)
        tui.wait_until(run_settled, failure="approval did not return to idle")
        tui.quit()
    finally:
        tui.close()

    # Check the entire log after shutdown so a second answer cannot slip past.
    (answer,) = complete_logged_commands(log)
    assert answer["call_id"] == "check-1"
    assert answer["approved"] is approved
    assert answer.get("scope") == scope
    assert answer.get("reason") == reason
