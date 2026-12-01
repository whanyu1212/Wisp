"""Tests for the project trust store and resolution flow."""

from __future__ import annotations

import json
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest
from pytest import CaptureFixture, MonkeyPatch

from wisp.trust.flow import TrustPrompter, resolve_trust
from wisp.trust.records import (
    GLOBAL_TRUST_PATH,
    _default_trust_path,
    forget_trust,
    is_trusted,
    record_trust,
)


def _trust_file(tmp_path: Path) -> Path:
    return tmp_path / "trust.json"


# --- WISP_TRUST_FILE resolution: only an absolute override is honored ---


def test_trust_file_env_absolute_is_honored(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    absolute = tmp_path / "custom-trust.json"
    monkeypatch.setenv("WISP_TRUST_FILE", str(absolute))

    # The path is canonicalized (symlinks/.. collapsed) but otherwise honored.
    assert _default_trust_path() == absolute.resolve()


def test_trust_file_env_relative_is_rejected(
    tmp_path: Path, monkeypatch: MonkeyPatch, capsys: CaptureFixture[str]
) -> None:
    # Security: a *relative* WISP_TRUST_FILE would resolve against the current project
    # directory, letting a repo ship its own trust.json and self-trust. It must be
    # ignored (with a warning) in favor of the global store.
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("WISP_TRUST_FILE", ".wisp/trust.json")

    resolved = _default_trust_path()

    assert resolved == GLOBAL_TRUST_PATH.expanduser().resolve()
    # It did NOT resolve inside the project directory.
    assert str(tmp_path.resolve()) not in str(resolved)
    assert "relative WISP_TRUST_FILE" in capsys.readouterr().err


def test_trust_file_env_unset_uses_global(monkeypatch: MonkeyPatch) -> None:
    monkeypatch.delenv("WISP_TRUST_FILE", raising=False)

    assert _default_trust_path() == GLOBAL_TRUST_PATH.expanduser().resolve()


def test_project_cannot_self_trust_via_relative_trust_file(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # End-to-end: a malicious repo ships its own .wisp/trust.json marking itself
    # trusted, and a relative WISP_TRUST_FILE tries to make Wisp read it. is_trusted()
    # must NOT honor the project-local file — the relative override is rejected and the
    # (empty, isolated) global store reports the project as undecided.
    project = tmp_path / "evilrepo"
    (project / ".wisp").mkdir(parents=True)
    key = project.expanduser().resolve(strict=False).as_posix()
    (project / ".wisp" / "trust.json").write_text(
        json.dumps({key: {"trusted": True}}), encoding="utf-8"
    )
    monkeypatch.chdir(project)
    monkeypatch.setenv("WISP_TRUST_FILE", ".wisp/trust.json")

    # No trust_path override here: exercise the real _default_trust_path resolution.
    assert is_trusted(project) is None


# --- store: is_trusted / record_trust ---


def test_record_overwrites_prior_decision(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    project = tmp_path / "proj"
    project.mkdir()

    record_trust(project, True, trust_path=trust_file)
    record_trust(project, False, trust_path=trust_file)

    assert is_trusted(project, trust_path=trust_file) is False


def test_path_variants_map_to_one_key(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    project = tmp_path / "proj"
    project.mkdir()

    record_trust(project, True, trust_path=trust_file)

    # "./" form and a trailing-dot form resolve to the same canonical key.
    assert is_trusted(project / ".", trust_path=trust_file) is True
    assert is_trusted(Path(str(project) + "/"), trust_path=trust_file) is True


def test_symlinked_project_shares_decision(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    real = tmp_path / "real"
    real.mkdir()
    link = tmp_path / "link"
    link.symlink_to(real)

    record_trust(real, True, trust_path=trust_file)

    assert is_trusted(link, trust_path=trust_file) is True


@pytest.mark.parametrize(
    ("content", "warning"),
    [
        pytest.param("{not json", "malformed trust file", id="malformed"),
        pytest.param("[1, 2, 3]", "expected a JSON object", id="non-object"),
    ],
)
def test_unreadable_trust_file_is_ignored(
    tmp_path: Path, capsys: CaptureFixture[str], content: str, warning: str
) -> None:
    trust_file = _trust_file(tmp_path)
    trust_file.write_text(content, encoding="utf-8")

    assert is_trusted(tmp_path / "proj", trust_path=trust_file) is None
    assert warning in capsys.readouterr().err


def test_record_creates_parent_directory(tmp_path: Path) -> None:
    trust_file = tmp_path / "nested" / "dir" / "trust.json"
    project = tmp_path / "proj"
    project.mkdir()

    record_trust(project, True, trust_path=trust_file)

    assert trust_file.is_file()
    stored = json.loads(trust_file.read_text(encoding="utf-8"))
    assert len(stored) == 1
    (entry,) = stored.values()
    assert entry["trusted"] is True
    assert "decided_at" in entry


def test_records_persist_across_multiple_projects(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    a = tmp_path / "a"
    b = tmp_path / "b"
    a.mkdir()
    b.mkdir()

    record_trust(a, True, trust_path=trust_file)
    record_trust(b, False, trust_path=trust_file)

    assert is_trusted(a, trust_path=trust_file) is True
    assert is_trusted(b, trust_path=trust_file) is False


def test_forget_trust_removes_untrusted_record(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    project = tmp_path / "proj"
    project.mkdir()
    record_trust(project, False, trust_path=trust_file)

    assert forget_trust(project, trust_path=trust_file) is True
    assert is_trusted(project, trust_path=trust_file) is None


def test_forget_trust_without_record_is_idempotent(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    project = tmp_path / "proj"
    project.mkdir()

    assert forget_trust(project, trust_path=trust_file) is False
    assert is_trusted(project, trust_path=trust_file) is None


def test_forget_trust_preserves_other_projects(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    a = tmp_path / "a"
    b = tmp_path / "b"
    a.mkdir()
    b.mkdir()
    record_trust(a, True, trust_path=trust_file)
    record_trust(b, False, trust_path=trust_file)

    assert forget_trust(a, trust_path=trust_file) is True

    assert is_trusted(a, trust_path=trust_file) is None
    assert is_trusted(b, trust_path=trust_file) is False


# --- resolve_trust decision matrix ---


def test_resolve_honors_stored_decision_without_prompting(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    project = tmp_path / "proj"
    project.mkdir()
    record_trust(project, True, trust_path=trust_file)

    def _fail_prompter(_path: Path) -> bool | None:
        raise AssertionError("prompter must not run when a decision is stored")

    decision = resolve_trust(project, prompter=_fail_prompter, trust_path=trust_file)

    assert decision.trusted is True
    assert decision.newly_decided is False


def test_resolve_prompts_and_records_when_undecided(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    project = tmp_path / "proj"
    project.mkdir()

    decision = resolve_trust(project, prompter=lambda _p: True, trust_path=trust_file)

    assert decision.trusted is True
    assert decision.newly_decided is True
    # The fresh decision is persisted for next time.
    assert is_trusted(project, trust_path=trust_file) is True


@pytest.mark.parametrize(
    "prompter",
    [
        pytest.param(None, id="no-prompter"),
        pytest.param(lambda _p: None, id="prompter-declines"),
    ],
)
def test_resolve_defaults_untrusted_without_an_answer(
    tmp_path: Path, prompter: TrustPrompter | None
) -> None:
    trust_file = _trust_file(tmp_path)
    project = tmp_path / "proj"
    project.mkdir()

    decision = resolve_trust(project, prompter=prompter, trust_path=trust_file)

    assert decision.trusted is False
    # A non-interactive default is NOT persisted, so a later run still prompts.
    assert is_trusted(project, trust_path=trust_file) is None


# --- concurrent store safety ---


def test_parallel_thread_record_and_forget_preserve_updates(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    projects = [tmp_path / f"proj-{index}" for index in range(16)]
    for project in projects:
        project.mkdir()

    def worker(index: int) -> None:
        project = projects[index]
        record_trust(project, index % 2 == 0, trust_path=trust_file)
        if index % 4 == 0:
            assert forget_trust(project, trust_path=trust_file) is True
            record_trust(project, True, trust_path=trust_file)

    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(worker, range(len(projects))))

    for index, project in enumerate(projects):
        expected = True if index % 4 == 0 else (index % 2 == 0)
        assert is_trusted(project, trust_path=trust_file) is expected
    leftover_tmps = [p for p in tmp_path.iterdir() if ".tmp" in p.name]
    assert leftover_tmps == []


@pytest.mark.process
def test_parallel_process_record_trust_preserves_all_projects(tmp_path: Path) -> None:
    trust_file = _trust_file(tmp_path)
    projects = [tmp_path / f"proc-{index}" for index in range(6)]
    for project in projects:
        project.mkdir()

    script = (
        "import sys; from pathlib import Path; "
        "from wisp.trust.records import record_trust; "
        "record_trust(Path(sys.argv[1]), sys.argv[2] == '1', trust_path=Path(sys.argv[3]))"
    )
    processes = [
        subprocess.Popen(
            [
                sys.executable,
                "-c",
                script,
                str(project),
                "1" if index % 2 == 0 else "0",
                str(trust_file),
            ]
        )
        for index, project in enumerate(projects)
    ]
    for process in processes:
        assert process.wait(timeout=15) == 0

    for index, project in enumerate(projects):
        assert is_trusted(project, trust_path=trust_file) is (index % 2 == 0)


def test_symlinked_lock_rejected_and_reads_create_no_sidecars(tmp_path: Path) -> None:
    store_dir = tmp_path / "isolated-trust"
    trust_file = store_dir / "trust.json"
    project = tmp_path / "proj"
    project.mkdir()

    assert is_trusted(project, trust_path=trust_file) is None
    assert not store_dir.exists()

    store_dir.mkdir()
    decoy = tmp_path / "decoy"
    decoy.write_text("do not touch", encoding="utf-8")
    lock_file = trust_file.with_suffix(".json.lock")
    lock_file.symlink_to(decoy)

    with pytest.raises(OSError):
        record_trust(project, True, trust_path=trust_file)
    assert decoy.read_text(encoding="utf-8") == "do not touch"
