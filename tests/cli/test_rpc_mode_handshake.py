# ruff: noqa: F403,F405

from __future__ import annotations

import re
from typing import Any

import pytest
from anyio.abc import Process

from tests.support.cli import *
from tests.support.rpc import guard_rpc_command_serialization
from wisp import __version__
from wisp.auth.storage import AuthStorageError
from wisp.rpc.protocol import (
    CAPABILITY_CLIENT_OPENS_URLS,
    CAPABILITY_TUI_SETTINGS,
    RpcHandshakeRequest,
)
from wisp.trust.records import record_trust

_BaseCliRunner = RawCliRunner


def _base_jsonl_records(output: str) -> list[dict[str, object]]:
    return [json.loads(line) for line in output.splitlines()]


_RPC_TEST_HANDSHAKE = (
    RpcHandshakeRequest(
        frontend_name="wisp-python-tests",
        frontend_version=__version__,
        supported_capabilities=(),
        required_capabilities=(),
    ).model_dump_json()
    + "\n"
)


def test_rpc_mode_requires_handshake_before_ordinary_commands(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    async def fail_build_runtime(_config: object, *, connect_mcp: bool) -> object:
        raise AssertionError("runtime must not start before negotiation")

    monkeypatch.setattr(cli_rpc_module, "build_session_runtime", fail_build_runtime)
    result = _BaseCliRunner().invoke(
        app,
        ["--mode", "rpc", "--session-dir", str(tmp_path)],
        input='{"id":"shutdown-1","type":"shutdown"}\n',
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )

    assert result.exit_code == 0, result.output
    records = _base_jsonl_records(result.stdout)
    assert [record["type"] for record in records] == ["rpc.handshake.rejected"]
    assert records[0]["code"] == "invalid_handshake"


def test_rpc_mode_selected_from_environment_skips_plaintext_help(tmp_path: Path) -> None:
    result = _BaseCliRunner().invoke(
        app,
        [],
        input=_RPC_TEST_HANDSHAKE + '{"id":"bye","type":"shutdown"}\n',
        env={
            "WISP_MODE": "rpc",
            "WISP_PROVIDER": "fake",
            "WISP_MODEL": "",
            "WISP_SESSION_DIR": str(tmp_path),
        },
    )

    assert result.exit_code == 0, result.output
    assert result.stderr == ""
    records = _base_jsonl_records(result.stdout)
    assert [record["type"] for record in records] == [
        "rpc.handshake.accepted",
        "rpc.workspace",
        "rpc.command.started",
        "rpc.command.finished",
    ]
    assert records[-1]["command_id"] == "bye"
    assert records[-1]["ok"] is True


@pytest.mark.process
def test_rpc_mode_exits_cleanly_on_shutdown_while_stdin_stays_open(tmp_path: Path) -> None:
    """A live frontend keeps stdin open after shutdown; the stdin reader must not abort exit."""

    async def scenario() -> tuple[int | None, str]:
        process = await anyio.open_process(
            [
                sys.executable,
                "-m",
                "wisp",
                "--mode",
                "rpc",
                "--session-dir",
                str(tmp_path),
            ],
            env={**os.environ, "WISP_PROVIDER": "fake", "WISP_MODEL": ""},
        )
        assert process.stdin is not None
        assert process.stdout is not None
        try:
            await process.stdin.send(
                (_RPC_TEST_HANDSHAKE + '{"id":"shutdown-1","type":"shutdown"}\n').encode()
            )
            with anyio.fail_after(10):
                while True:
                    try:
                        await process.stdout.receive()
                    except anyio.EndOfStream:
                        break
                await process.wait()
            return process.returncode, await _read_stderr(process)
        finally:
            await process.stdin.aclose()

    returncode, stderr = anyio.run(scenario)
    assert returncode == 0, stderr
    assert "Fatal Python error" not in stderr


async def _read_stderr(process: Process) -> str:
    assert process.stderr is not None
    stderr = bytearray()
    with anyio.fail_after(5):
        while True:
            try:
                stderr.extend(await process.stderr.receive())
            except anyio.EndOfStream:
                return stderr.decode(errors="replace")


@pytest.mark.process
def test_rpc_mode_writes_utf8_frames_with_non_utf8_stdio_encoding(tmp_path: Path) -> None:
    async def scenario() -> bytes:
        process = await anyio.open_process(
            [
                sys.executable,
                "-m",
                "wisp",
                "--mode",
                "rpc",
                "--session-dir",
                str(tmp_path),
            ],
            env={
                **os.environ,
                "PYTHONIOENCODING": "utf-16",
                "WISP_PROVIDER": "fake",
                "WISP_MODEL": "",
            },
        )
        assert process.stdin is not None
        assert process.stdout is not None
        # One write delivers the handshake and the first command together, so the
        # command must survive being prefetched by the handshake reader.
        await process.stdin.send(
            (_RPC_TEST_HANDSHAKE + '{"id":"shutdown-1","type":"shutdown"}\n').encode()
        )
        await process.stdin.aclose()
        output = bytearray()
        with anyio.fail_after(10):
            while True:
                try:
                    output.extend(await process.stdout.receive())
                except anyio.EndOfStream:
                    break
            await process.wait()
        assert process.returncode == 0, await _read_stderr(process)
        return bytes(output)

    output = anyio.run(scenario)
    records = _base_jsonl_records(output.decode("utf-8"))
    assert [record["type"] for record in records] == [
        "rpc.handshake.accepted",
        "rpc.workspace",
        "rpc.command.started",
        "rpc.command.finished",
    ]


def test_rpc_mode_rejects_cli_prompt(tmp_path: Path) -> None:
    runner = CliRunner()

    result = runner.invoke(
        app,
        ["-p", "hello", "--mode", "rpc", "--session-dir", str(tmp_path)],
        input="",
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )

    assert result.exit_code == 1, result.output
    assert result.stderr == ""
    records = _base_jsonl_records(result.stdout)
    assert [record["type"] for record in records] == ["rpc.handshake.accepted", "error"]
    assert records[1]["message"] == (
        "--prompt is not used with --mode rpc; send prompt commands on stdin"
    )


@pytest.mark.parametrize(
    ("arguments", "environment", "message"),
    [
        (
            ["--resume", "missing", "--continue"],
            {"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
            "use either --resume or --continue, not both",
        ),
        (
            [],
            {"WISP_PROVIDER": "fake", "WISP_AUTO_COMPACTION": "sometimes"},
            "WISP_AUTO_COMPACTION must be one of",
        ),
    ],
)
def test_rpc_mode_negotiates_before_startup_errors(
    tmp_path: Path,
    arguments: list[str],
    environment: dict[str, str],
    message: str,
) -> None:
    result = CliRunner().invoke(
        app,
        ["--mode", "rpc", *arguments, "--session-dir", str(tmp_path)],
        input="",
        env=environment,
    )

    assert result.exit_code == 1, result.output
    assert result.stderr == ""
    records = _base_jsonl_records(result.stdout)
    assert [record["type"] for record in records] == ["rpc.handshake.accepted", "error"]
    assert message in records[1]["message"]


def test_rpc_mode_bounds_post_handshake_startup_errors(tmp_path: Path) -> None:
    provider = "x" * 5_000
    result = CliRunner().invoke(
        app,
        ["--mode", "rpc", "--provider", provider, "--session-dir", str(tmp_path)],
        input="",
        env={"WISP_MODEL": ""},
    )

    assert result.exit_code == 1, result.output
    assert result.stderr == ""
    records = _base_jsonl_records(result.stdout)
    assert [record["type"] for record in records] == ["rpc.handshake.accepted", "error"]
    message = records[1]["message"]
    assert isinstance(message, str)
    assert len(message) == cli_rpc_module._MAX_RPC_STARTUP_ERROR_CHARS
    assert message.startswith("Unknown provider: ")
    assert message.endswith("...")


def test_rpc_mode_shutdown_emits_lifecycle_and_exits(tmp_path: Path) -> None:
    runner = CliRunner()

    result = runner.invoke(
        app,
        ["--mode", "rpc", "--session-dir", str(tmp_path)],
        input='{"id":"bye","type":"shutdown"}\n',
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )

    assert result.exit_code == 0, result.output
    assert result.stderr == ""
    records = _jsonl_records(result.stdout)
    assert [record["type"] for record in records] == [
        "rpc.command.started",
        "rpc.command.finished",
    ]
    assert records[0]["command_id"] == "bye"
    assert records[0]["command_type"] == "shutdown"
    assert records[1]["command_id"] == "bye"
    assert records[1]["command_type"] == "shutdown"
    assert records[1]["ok"] is True


@pytest.fixture(autouse=True)
def _guard_typed_command_execution(monkeypatch: MonkeyPatch) -> None:
    guard_rpc_command_serialization(monkeypatch)


def test_rpc_rejects_invalid_auto_command_read_dir(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    project = tmp_path / "project"
    project.mkdir()
    monkeypatch.chdir(project)
    result = _BaseCliRunner().invoke(
        app,
        [
            "--mode",
            "rpc",
            "--session-dir",
            str(tmp_path / "sessions"),
            "--auto-command-read-dir",
            str(tmp_path / "missing"),
        ],
        input=_RPC_TEST_HANDSHAKE,
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": "", "WISP_TRUST": "1"},
    )

    assert result.exit_code == 1, result.output
    records = _base_jsonl_records(result.stdout)
    assert [record["type"] for record in records] == ["rpc.handshake.accepted", "error"]
    assert "missing" in str(records[-1]["message"])


@pytest.mark.parametrize("flag", ["--cwd", "--project-dir"])
def test_rpc_mode_cwd_selects_workspace_and_respects_trust_without_session(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
    flag: str,
) -> None:
    parent_dir = tmp_path / "parent"
    parent_dir.mkdir()
    workspace = tmp_path / "repo" / "nested"
    repo_root = workspace.parent
    workspace.mkdir(parents=True)
    (repo_root / "AGENTS.md").write_text("# repo\n", encoding="utf-8")
    (repo_root / ".wisp").mkdir()
    (repo_root / ".wisp" / "settings.json").write_text(
        json.dumps({"model": "workspace-trusted-model"}),
        encoding="utf-8",
    )
    sessions = tmp_path / "sessions"
    trust_file = tmp_path / "trust.json"
    monkeypatch.chdir(parent_dir)

    stdin_payload = (
        _RPC_TEST_HANDSHAKE
        + '{"id":"state-1","type":"get_state"}\n{"id":"bye","type":"shutdown"}\n'
    )
    env = {
        "WISP_PROVIDER": "fake",
        "WISP_MODEL": "",
        "WISP_TRUST_FILE": str(trust_file),
    }

    untrusted_result = _BaseCliRunner().invoke(
        app,
        ["--mode", "rpc", flag, str(workspace), "--session-dir", str(sessions)],
        input=stdin_payload,
        env=env,
    )
    assert untrusted_result.exit_code == 0, untrusted_result.output
    assert untrusted_result.stderr == ""
    assert Path.cwd() == parent_dir.resolve()
    untrusted_records = _base_jsonl_records(untrusted_result.stdout)
    workspace_event = next(r for r in untrusted_records if r["type"] == "rpc.workspace")
    state_event = next(r for r in untrusted_records if r["type"] == "rpc.state")
    assert workspace_event["cwd"] == str(workspace.resolve())
    assert state_event["state"]["session_id"] is None
    assert state_event["state"]["model"] != "workspace-trusted-model"

    record_trust(repo_root, True, trust_path=trust_file)
    trusted_result = _BaseCliRunner().invoke(
        app,
        ["--mode", "rpc", flag, str(workspace), "--session-dir", str(sessions)],
        input=stdin_payload,
        env=env,
    )
    assert trusted_result.exit_code == 0, trusted_result.output
    trusted_records = _base_jsonl_records(trusted_result.stdout)
    trusted_state = next(r for r in trusted_records if r["type"] == "rpc.state")
    assert trusted_state["state"]["model"] == "workspace-trusted-model"


@pytest.mark.process
def test_rpc_mode_direct_process_cwd_flag(tmp_path: Path) -> None:
    parent_dir = tmp_path / "parent"
    parent_dir.mkdir()
    workspace = tmp_path / "target-workspace"
    workspace.mkdir()
    sessions = tmp_path / "sessions"

    async def scenario() -> tuple[int | None, str, str]:
        process = await anyio.open_process(
            [
                sys.executable,
                "-m",
                "wisp",
                "--mode",
                "rpc",
                "--cwd",
                str(workspace),
                "--session-dir",
                str(sessions),
            ],
            cwd=parent_dir,
            env={**os.environ, "WISP_PROVIDER": "fake", "WISP_MODEL": ""},
        )
        assert process.stdin is not None
        assert process.stdout is not None
        try:
            await process.stdin.send(
                (_RPC_TEST_HANDSHAKE + '{"id":"bye","type":"shutdown"}\n').encode()
            )
            await process.stdin.aclose()
            output = bytearray()
            with anyio.fail_after(10):
                while True:
                    try:
                        output.extend(await process.stdout.receive())
                    except anyio.EndOfStream:
                        break
                await process.wait()
            return process.returncode, output.decode("utf-8"), await _read_stderr(process)
        finally:
            await process.stdin.aclose()

    returncode, stdout, stderr = anyio.run(scenario)
    assert returncode == 0, stderr
    assert stderr == ""
    records = _base_jsonl_records(stdout)
    workspace_event = next(r for r in records if r["type"] == "rpc.workspace")
    assert workspace_event["cwd"] == str(workspace.resolve())


def test_rpc_mode_reports_cwd_and_session_startup_errors_as_events(tmp_path: Path) -> None:
    not_a_dir = tmp_path / "plain.txt"
    not_a_dir.write_text("hi", encoding="utf-8")
    sessions = tmp_path / "sessions"
    sessions.mkdir()

    cases: list[tuple[list[str], str]] = [
        (["--cwd", str(tmp_path / "no-such-dir")], "does not exist or is unreadable"),
        (["--cwd", str(not_a_dir)], "not a directory"),
        (["--resume", "missing-id"], "missing-id"),
        (["--continue"], "No sessions found"),
    ]
    for extra_args, expected_substring in cases:
        result = _BaseCliRunner().invoke(
            app,
            ["--mode", "rpc", "--session-dir", str(sessions), *extra_args],
            input=_RPC_TEST_HANDSHAKE,
            env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
        )
        assert result.exit_code == 1, result.output
        assert result.stderr == ""
        records = _base_jsonl_records(result.stdout)
        assert [r["type"] for r in records] == ["rpc.handshake.accepted", "error"]
        assert expected_substring in str(records[1]["message"])


@pytest.mark.parametrize(
    ("exc_factory", "expected_message"),
    [
        (lambda: ValueError("invalid startup option"), "invalid startup option"),
        (
            lambda: AuthStorageError("Invalid auth file JSON"),
            "Invalid auth file JSON",
        ),
    ],
)
def test_rpc_mode_reports_runtime_value_and_auth_startup_errors_as_events(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
    exc_factory: object,
    expected_message: str,
) -> None:
    async def fail_build_runtime(_config: object, *, connect_mcp: bool) -> object:
        del connect_mcp
        assert callable(exc_factory)
        raise exc_factory()

    monkeypatch.setattr(cli_rpc_module, "build_session_runtime", fail_build_runtime)
    result = _BaseCliRunner().invoke(
        app,
        ["--mode", "rpc", "--session-dir", str(tmp_path)],
        input=_RPC_TEST_HANDSHAKE,
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )
    assert result.exit_code == 1, result.output
    assert result.stderr == ""
    records = _base_jsonl_records(result.stdout)
    assert [r["type"] for r in records] == ["rpc.handshake.accepted", "error"]
    assert expected_message in str(records[1]["message"])


@pytest.mark.parametrize(
    ("args", "expected_fragment"),
    [
        (["-p", "hello", "--cwd", "."], "--cwd applies only to --mode rpc"),
        (["--mode", "tui", "--cwd", "."], "--cwd applies only to --mode rpc"),
        (["--cwd", ".", "trust", "show"], "pass this option with --mode rpc"),
    ],
)
def test_cwd_flag_rejected_outside_rpc_mode(args: list[str], expected_fragment: str) -> None:
    result = _BaseCliRunner().invoke(
        app,
        args,
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )
    assert result.exit_code != 0
    plain_output = re.sub(r"\x1b\[[0-9;]*m", "", result.output)
    assert expected_fragment in plain_output


def test_rpc_mode_negotiates_supported_and_rejects_unknown_required_capabilities(
    tmp_path: Path,
) -> None:
    supported_handshake = (
        RpcHandshakeRequest(
            frontend_name="wisp-desktop",
            frontend_version=__version__,
            supported_capabilities=(
                CAPABILITY_TUI_SETTINGS,
                CAPABILITY_CLIENT_OPENS_URLS,
                "future.optional",
            ),
            required_capabilities=(CAPABILITY_CLIENT_OPENS_URLS,),
        ).model_dump_json()
        + "\n"
    )
    accepted_result = _BaseCliRunner().invoke(
        app,
        ["--mode", "rpc", "--session-dir", str(tmp_path)],
        input=supported_handshake + '{"id":"bye","type":"shutdown"}\n',
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )
    assert accepted_result.exit_code == 0, accepted_result.output
    accepted_records = _base_jsonl_records(accepted_result.stdout)
    assert accepted_records[0]["type"] == "rpc.handshake.accepted"
    assert accepted_records[0]["capabilities"] == [
        CAPABILITY_CLIENT_OPENS_URLS,
        CAPABILITY_TUI_SETTINGS,
    ]

    unsupported_required = (
        RpcHandshakeRequest(
            frontend_name="wisp-desktop",
            frontend_version=__version__,
            supported_capabilities=("future.required",),
            required_capabilities=("future.required",),
        ).model_dump_json()
        + "\n"
    )
    rejected_result = _BaseCliRunner().invoke(
        app,
        ["--mode", "rpc", "--session-dir", str(tmp_path)],
        input=unsupported_required,
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )
    assert rejected_result.exit_code == 0, rejected_result.output
    rejected_records = _base_jsonl_records(rejected_result.stdout)
    assert [r["type"] for r in rejected_records] == ["rpc.handshake.rejected"]
    assert rejected_records[0]["code"] == "unsupported_capability"


@pytest.mark.parametrize(
    ("supported_capabilities", "expects_tui_keybindings"),
    [
        ((), False),
        ((CAPABILITY_TUI_SETTINGS,), True),
    ],
)
def test_rpc_mode_propagates_tui_settings_capability_to_reload(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
    supported_capabilities: tuple[str, ...],
    expects_tui_keybindings: bool,
) -> None:
    user_settings = Path.home() / ".wisp/settings.json"
    user_settings.parent.mkdir(parents=True, exist_ok=True)
    user_settings.write_text(json.dumps({"provider": "fake"}), encoding="utf-8")

    original_create = rpc_host_module.RpcHost.create

    async def create_then_add_keybindings(*args: Any, **kwargs: Any) -> rpc_host_module.RpcHost:
        host = await original_create(*args, **kwargs)
        user_settings.write_text(
            json.dumps({"provider": "fake", "tui_keybindings": {"submit": ["Ctrl+Enter"]}}),
            encoding="utf-8",
        )
        return host

    monkeypatch.setattr(
        rpc_host_module.RpcHost,
        "create",
        staticmethod(create_then_add_keybindings),
    )

    handshake = (
        RpcHandshakeRequest(
            frontend_name="wisp-python-tests",
            frontend_version=__version__,
            supported_capabilities=supported_capabilities,
            required_capabilities=(),
        ).model_dump_json()
        + "\n"
    )
    result = _BaseCliRunner().invoke(
        app,
        ["--mode", "rpc", "--session-dir", str(tmp_path)],
        input=handshake + '{"id":"reload-1","type":"reload"}\n{"id":"bye","type":"shutdown"}\n',
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""},
    )

    assert result.exit_code == 0, result.output
    records = _base_jsonl_records(result.stdout)
    reloaded = next(record for record in records if record["type"] == "rpc.settings.reloaded")
    restart_required = reloaded["restart_required"]
    assert isinstance(restart_required, list)
    assert ("tui_keybindings" in restart_required) is expects_tui_keybindings
