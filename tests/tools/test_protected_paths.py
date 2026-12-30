"""Tests for protected-secret-path enforcement in tools."""

from __future__ import annotations

from pathlib import Path

import pytest
from pytest import MonkeyPatch

from tests.tools.support import run_tool
from wisp.config.settings import DEFAULT_PROTECTED_PATHS
from wisp.tools.builtin import FindTool, GrepTool, LsTool, ReadTool
from wisp.tools.context import ToolContext
from wisp.tools.files.operations import EditTool, WriteTool
from wisp.tools.files.paths import is_protected_path
from wisp.tools.files.secure_fs import secure_tool_path
from wisp.tools.result import ToolError

PROTECTED = (".env", "*.key", "credentials.json", ".wisp/auth.json", ".wisp/settings.json")


def _context(cwd: Path, **kwargs: object) -> ToolContext:
    return ToolContext(cwd=cwd, protected_paths=PROTECTED, **kwargs)  # type: ignore[arg-type]


# --- is_protected_path unit behavior ---


@pytest.mark.parametrize(
    "relative",
    [
        ".env",
        "nested/dir/.env",
        "secrets.key",
        "sub/api.key",
        "config/credentials.json",
        ".wisp/auth.json",
        ".wisp/settings.json",
    ],
)
def test_protected_patterns_match(tmp_path: Path, relative: str) -> None:
    target = tmp_path / relative
    assert is_protected_path(target, _context(tmp_path)) is True


@pytest.mark.parametrize(
    "relative",
    [
        "main.py",
        "env.txt",  # not ".env"
        "notes/env",
        "keychain.py",  # not "*.key"
        "credentials.json.bak",
    ],
)
def test_unprotected_patterns_do_not_match(tmp_path: Path, relative: str) -> None:
    target = tmp_path / relative
    assert is_protected_path(target, _context(tmp_path)) is False


def test_ordinary_path_matches_protected_patterns_once(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    from wisp.tools.files import paths as path_helpers

    root = tmp_path.resolve()
    ordinary = root / "main.py"
    checked: list[Path] = []
    original = path_helpers.matches_protected_pattern

    def track_candidate(path: Path, patterns: tuple[str, ...]) -> bool:
        checked.append(path)
        return original(path, patterns)

    monkeypatch.setattr(path_helpers, "matches_protected_pattern", track_candidate)

    assert is_protected_path(ordinary, _context(root)) is False
    assert checked == [ordinary]


def test_normalized_path_still_matches_protected_target(tmp_path: Path) -> None:
    context = _context(tmp_path)
    target = tmp_path / ".wisp" / "subdir" / ".." / "auth.json"

    assert is_protected_path(target, context) is True


def test_no_patterns_means_nothing_protected(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path, protected_paths=())
    assert is_protected_path(tmp_path / ".env", context) is False


# APFS and NTFS fold more than str.lower() does, and APFS also ignores the
# difference between composed and decomposed characters.
@pytest.mark.parametrize(
    ("pattern", "relative"),
    [
        pytest.param(".env", ".ENV", id="ascii"),
        pytest.param("credentials.json", "credentialſ.json", id="long-s"),
        pytest.param("*.key", "server.\u212aey", id="kelvin-sign"),
        pytest.param(".wisp/auth.json", ".WISP/auth.jſon", id="path-pattern"),
        pytest.param("geheim-\u00e4.txt", "GEHEIM-A\u0308.txt", id="decomposed"),
    ],
)
def test_matching_ignores_case_and_composition(tmp_path: Path, pattern: str, relative: str) -> None:
    context = ToolContext(cwd=tmp_path, protected_paths=(pattern,))
    assert is_protected_path(tmp_path / relative, context) is True


# --- secure_tool_path enforcement ---


def test_secure_tool_path_rejects_protected(tmp_path: Path) -> None:
    (tmp_path / ".env").write_text("SECRET=1\n", encoding="utf-8")
    with pytest.raises(ToolError, match="protected path"):
        secure_tool_path(".env", _context(tmp_path))


def test_secure_tool_path_allows_ordinary_file(tmp_path: Path) -> None:
    (tmp_path / "main.py").write_text("x = 1\n", encoding="utf-8")
    resolved = secure_tool_path("main.py", _context(tmp_path))
    assert resolved.path == tmp_path / "main.py"


# --- end-to-end tool behavior ---


# Pointing read, find or grep AT a protected file is denied, as well as walking
# past it. The path argument resolves through secure_tool_path first, so
# the guard fires before the "candidates = [path]" direct-file branch runs.
@pytest.mark.parametrize(
    ("tool", "arguments"),
    [
        pytest.param(ReadTool(), {"path": ".env"}, id="read"),
        pytest.param(LsTool(), {"path": ".env"}, id="ls"),
        pytest.param(WriteTool(), {"path": ".env", "content": "replacement"}, id="write"),
        pytest.param(
            EditTool(),
            {"path": ".env", "edits": [{"oldText": "key", "newText": "changed"}]},
            id="edit",
        ),
        pytest.param(FindTool(), {"pattern": "*", "path": ".env"}, id="find"),
        pytest.param(GrepTool(), {"pattern": "sk-secret", "path": ".env"}, id="grep"),
    ],
)
def test_tool_pointed_at_protected_file_is_denied(
    tmp_path: Path, tool: object, arguments: dict[str, object]
) -> None:
    (tmp_path / ".env").write_text("OPENAI_API_KEY=sk-secret\n", encoding="utf-8")
    before = (tmp_path / ".env").read_bytes()
    with pytest.raises(ToolError, match="protected path") as denied:
        run_tool(tool, arguments, _context(tmp_path))
    assert denied.value.failure_code == "policy_denied"
    assert denied.value.retryable is False
    assert denied.value.recovery_hint and "another tool" in denied.value.recovery_hint
    assert (tmp_path / ".env").read_bytes() == before


def test_read_tool_allows_ordinary_file(tmp_path: Path) -> None:
    (tmp_path / "main.py").write_text("print('hi')\n", encoding="utf-8")
    result = run_tool(ReadTool(), {"path": "main.py"}, _context(tmp_path))
    assert "print('hi')" in result.text


def test_grep_skips_protected_files(tmp_path: Path) -> None:

    (tmp_path / ".env").write_text("OPENAI_API_KEY=sk-needle\n", encoding="utf-8")
    (tmp_path / "app.py").write_text("token = 'sk-needle'\n", encoding="utf-8")

    result = run_tool(GrepTool(), {"pattern": "sk-needle"}, _context(tmp_path))

    assert "app.py" in result.text
    assert ".env" not in result.text
    assert "OPENAI_API_KEY" not in result.text


def test_find_skips_protected_files(tmp_path: Path) -> None:

    (tmp_path / ".env").write_text("SECRET=1\n", encoding="utf-8")
    (tmp_path / "keep.env.py").write_text("ok\n", encoding="utf-8")

    result = run_tool(FindTool(), {"pattern": "*"}, _context(tmp_path))

    assert ".env" not in result.text.split()  # the bare .env file is hidden
    assert "keep.env.py" in result.text


@pytest.mark.parametrize(
    ("directory", "protected"),
    [
        pytest.param(".", ("api.key", "credentials.json"), id="name-pattern"),
        pytest.param(".wisp", ("auth.json",), id="path-pattern"),
    ],
)
def test_ls_hides_protected_names(
    tmp_path: Path, directory: str, protected: tuple[str, ...]
) -> None:
    listed = tmp_path / directory
    listed.mkdir(exist_ok=True)
    for name in (*protected, "main.py"):
        (listed / name).write_text("x\n", encoding="utf-8")

    result = run_tool(LsTool(), {"path": directory}, _context(tmp_path))

    assert result.text.split() == ["main.py"]


# --- Regression tests for Codex review findings (commit review of #50 PR 1) ---


def test_grep_user_glob_cannot_reinclude_protected_file(tmp_path: Path) -> None:
    # Finding 1: a caller-supplied glob must not re-include a protected file.
    (tmp_path / ".env").write_text("OPENAI_API_KEY=sk-needle\n", encoding="utf-8")

    result = run_tool(
        GrepTool(),
        {"pattern": "sk-needle", "path": ".", "glob": ".env", "literal": True},
        _context(tmp_path),
    )

    assert "sk-needle" not in result.text
    assert result.data["count"] == 0


def test_grep_protects_case_variant_of_key_pattern(tmp_path: Path) -> None:
    # Finding 2: protected-path matching ignores case, so API.KEY stays hidden.
    (tmp_path / "API.KEY").write_text("PRIVATE=sk-needle\n", encoding="utf-8")

    result = run_tool(
        GrepTool(), {"pattern": "sk-needle", "path": ".", "literal": True}, _context(tmp_path)
    )

    assert "sk-needle" not in result.text
    assert "API.KEY" not in result.text


def test_protected_path_suffix_matches_outside_cwd() -> None:
    # Finding 3: with allow_outside_cwd, a slash-bearing default like
    # .wisp/auth.json must still match an absolute path read from elsewhere.
    context = ToolContext(
        cwd=Path("/repo"), allow_outside_cwd=True, protected_paths=DEFAULT_PROTECTED_PATHS
    )

    assert is_protected_path(Path("/home/user/.wisp/auth.json"), context) is True
    assert is_protected_path(Path("/home/user/.wisp/settings.json"), context) is True
    assert is_protected_path(Path("/tmp/elsewhere/.env"), context) is True


def test_default_context_blocks_settings_file_with_mcp_secrets(tmp_path: Path) -> None:
    settings_dir = tmp_path / ".wisp"
    settings_dir.mkdir()
    (settings_dir / "settings.json").write_text(
        '{"mcp_servers":{"server":{"command":"server","env":{"TOKEN":"secret"}}}}',
        encoding="utf-8",
    )

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": ".wisp/settings.json"}, ToolContext(cwd=tmp_path))


def test_default_tool_context_is_secure_by_default(tmp_path: Path) -> None:
    # Finding 4: a bare ToolContext (as embedding/SDK code might build) must carry
    # the default protections without an explicit opt-in.
    (tmp_path / ".env").write_text("SECRET=1\n", encoding="utf-8")
    context = ToolContext(cwd=tmp_path)

    assert context.protected_paths == DEFAULT_PROTECTED_PATHS
    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": ".env"}, context)


def test_explicit_empty_protected_paths_opts_out(tmp_path: Path) -> None:
    (tmp_path / ".env").write_text("SECRET=readable\n", encoding="utf-8")
    context = ToolContext(cwd=tmp_path, protected_paths=())

    result = run_tool(ReadTool(), {"path": ".env"}, context)
    assert "readable" in result.text


def test_default_env_example_is_not_protected(tmp_path: Path) -> None:
    # Finding 5: the shipped defaults must not block committed placeholder files.
    (tmp_path / ".env.example").write_text("TOKEN=changeme\n", encoding="utf-8")
    context = ToolContext(cwd=tmp_path)  # uses DEFAULT_PROTECTED_PATHS

    result = run_tool(ReadTool(), {"path": ".env.example"}, context)
    assert "changeme" in result.text


def test_default_bare_pattern_does_not_match_directory_component() -> None:
    # Finding 5: bare patterns match a filename, not an arbitrary path component.
    context = ToolContext(cwd=Path("/repo"))  # uses DEFAULT_PROTECTED_PATHS

    assert is_protected_path(Path("/repo/docs/id_rsa/README.md"), context) is False
    assert is_protected_path(Path("/repo/id_rsa"), context) is True


# --- Regression tests for the second Codex review pass (fixes to the fixes) ---


def test_rg_find_protected_files_do_not_exhaust_result_budget(tmp_path: Path) -> None:
    # Re-review finding 2: protected candidates must be filtered at the subprocess
    # boundary so they don't consume the max_results line budget, which would hide
    # a legitimate reportable file behind a run of protected ones.
    (tmp_path / "0.key").write_text("x\n", encoding="utf-8")
    (tmp_path / "1.key").write_text("x\n", encoding="utf-8")
    (tmp_path / "z.py").write_text("x\n", encoding="utf-8")
    context = ToolContext(cwd=tmp_path, protected_paths=("*.key",))

    result = run_tool(FindTool(), {"pattern": "*", "path": ".", "max_results": 1}, context)

    assert "z.py" in result.text
    assert ".key" not in result.text


@pytest.mark.parametrize("variant", [".env.prod", ".env.dev", ".env.qa", ".env.secrets"])
def test_default_list_covers_common_env_secret_variants(tmp_path: Path, variant: str) -> None:
    # Re-review finding 5: the default list must catch common real-secret env
    # variants, not only the fully spelled-out forms.
    context = ToolContext(cwd=tmp_path)  # DEFAULT_PROTECTED_PATHS
    assert is_protected_path(tmp_path / variant, context) is True


def test_protected_matches_do_not_starve_a_later_real_match(tmp_path: Path) -> None:
    # PR #58 review P2: protected files are skipped before buffering, so many of
    # them ahead of an ordinary match cannot exhaust the output budget.
    big_secret = "NEEDLE_SECRET=" + ("x" * 400) + "\n"
    for i in range(30):
        directory = tmp_path / f"aaa{i:02d}"
        directory.mkdir()
        (directory / ".env").write_text(big_secret, encoding="utf-8")
    (tmp_path / "zzz.py").write_text("found_NEEDLE_here\n", encoding="utf-8")

    # A small stdout buffer: the protected bytes would overflow it if buffered.
    context = ToolContext(
        cwd=tmp_path,
        protected_paths=(".env",),
        max_output_bytes=2000,
        max_output_lines=100,
    )

    result = run_tool(GrepTool(), {"pattern": "NEEDLE", "path": "."}, context)

    assert "zzz.py" in result.text  # the real match survives
    assert "NEEDLE_SECRET" not in result.text  # no secret leaked
    assert "aaa" not in result.text


def test_protected_group_separators_do_not_starve_context_grep(tmp_path: Path) -> None:
    # PR #58 review (5907c8b): with context > 0, groups are separated by "--". A
    # large run of protected files must not leave separators that exhaust the line
    # budget and hide a later match. Case-variant .KEY names are protected too.
    for i in range(50):
        (tmp_path / f"aaa{i:02d}.KEY").write_text("pre\nNEEDLE_SECRET=x\npost\n", encoding="utf-8")
    (tmp_path / "zzz.py").write_text("found_NEEDLE\n", encoding="utf-8")

    # Tiny line budget: 50 protected groups' separators alone would overflow it.
    context = ToolContext(
        cwd=tmp_path,
        protected_paths=("*.key",),
        max_output_lines=10,
        max_output_bytes=100_000,
    )

    result = run_tool(GrepTool(), {"pattern": "NEEDLE", "path": ".", "context": 1}, context)

    assert "zzz.py" in result.text  # the real match survives the separator flood
    assert "NEEDLE_SECRET" not in result.text  # no secret leaked
    assert "aaa" not in result.text


def test_context_grep_preserves_separators_between_kept_groups(tmp_path: Path) -> None:
    # The separator suppression must not eat legitimate separators between two kept
    # context groups.
    (tmp_path / "file1.py").write_text("a\nNEEDLE_one\nb\n", encoding="utf-8")
    (tmp_path / "file2.py").write_text("c\nNEEDLE_two\nd\n", encoding="utf-8")
    context = ToolContext(cwd=tmp_path, protected_paths=(".env",))

    result = run_tool(GrepTool(), {"pattern": "NEEDLE", "path": ".", "context": 1}, context)

    assert result.data["count"] == 2
    assert "--" in result.text  # separator between the two real groups is kept
    assert "NEEDLE_one" in result.text
    assert "NEEDLE_two" in result.text


# --- Re-review round 2 (PR #58 commit 9696c36): symlink + custom auth file ---


def test_protected_symlink_name_is_denied_before_dereferencing(tmp_path: Path) -> None:
    # P1: a protected NAME that is a symlink to an innocuous target must be denied
    # by its requested name, not silently allowed via the resolved target.
    (tmp_path / "actualdata").write_text("API_KEY=sk-secret\n", encoding="utf-8")
    (tmp_path / ".env").symlink_to(tmp_path / "actualdata")
    context = _context(tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": ".env"}, context)


def test_symlink_pointing_at_secret_target_is_also_denied(tmp_path: Path) -> None:
    # The other direction: an innocuously named symlink pointing AT a protected
    # target is caught via the resolved path.
    (tmp_path / "hidden.key").write_text("k\n", encoding="utf-8")
    (tmp_path / "notes.txt").symlink_to(tmp_path / "hidden.key")
    context = _context(tmp_path)

    assert is_protected_path(tmp_path / "notes.txt", context) is True


def test_grep_skips_protected_symlink(tmp_path: Path) -> None:
    (tmp_path / "actualdata").write_text("API_KEY=sk-needle\n", encoding="utf-8")
    (tmp_path / ".env").symlink_to(tmp_path / "actualdata")
    context = ToolContext(cwd=tmp_path, protected_paths=(".env",))

    result = run_tool(GrepTool(), {"pattern": "sk-needle", "path": "."}, context)

    # The .env symlink is skipped; the real (unprotected) file is fine to surface.
    assert ".env" not in result.text


def test_walk_hides_file_protected_by_real_path(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    # On Windows, realpath expands a short directory name such as WISP~1 to .wisp,
    # so only the real path matches the pattern. Simulate that with a renamed copy.
    import os

    from wisp.tools.search import tools as search_tools

    short = tmp_path / "WISP~1"
    short.mkdir()
    (short / "auth.json").write_text("{}", encoding="utf-8")
    (short / "notes.txt").write_text("ok", encoding="utf-8")
    original = os.path.realpath

    def expand_short_name(path: str | os.PathLike[str], **kwargs: bool) -> str:
        resolved = original(path, **kwargs)
        if resolved == str(short) or resolved.startswith(f"{short}{os.sep}"):
            return str(tmp_path / ".wisp") + resolved.removeprefix(str(short))
        return resolved

    monkeypatch.setattr(search_tools.os.path, "realpath", expand_short_name)
    context = _context(tmp_path)

    walked = list(search_tools._iter_files(secure_tool_path("WISP~1", context), context))

    assert walked == [short / "notes.txt"]


def test_walk_resolves_only_root(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    import os

    from wisp.tools.search import tools as search_tools

    for directory in ("a", "b"):
        (tmp_path / directory).mkdir()
        for index in range(5):
            (tmp_path / directory / f"{index}.txt").write_text("x", encoding="utf-8")
    context = _context(tmp_path)
    root = secure_tool_path(".", context)
    resolved: list[str] = []
    original = os.path.realpath

    def track_realpath(path: str | os.PathLike[str], **kwargs: bool) -> str:
        resolved.append(os.fspath(path))
        return original(path, **kwargs)

    monkeypatch.setattr(search_tools.os.path, "realpath", track_realpath)

    walked = list(search_tools._iter_files(root, context))

    assert len(walked) == 10
    assert not [path for path in resolved if path.endswith((".txt", "/a", "/b"))]


def test_path_walk_resolves_nested_short_name(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    # A walk by path (as on Windows) may meet short names below its root, so it
    # resolves each directory it enters. Passing a Path descriptor takes that branch.
    import os

    from wisp.tools.search import tools as search_tools

    short = tmp_path / "WISP~1"
    short.mkdir()
    (short / "auth.json").write_text("{}", encoding="utf-8")
    (short / "notes.txt").write_text("ok", encoding="utf-8")
    original = os.path.realpath

    def expand_short_name(path: str | os.PathLike[str], **kwargs: bool) -> str:
        resolved = original(path, **kwargs)
        if resolved == str(short) or resolved.startswith(f"{short}{os.sep}"):
            return str(tmp_path / ".wisp") + resolved.removeprefix(str(short))
        return resolved

    monkeypatch.setattr(search_tools.os.path, "realpath", expand_short_name)
    context = _context(tmp_path)

    walked = [
        candidate.path
        for candidate in search_tools._walk_directory(
            tmp_path,
            tmp_path,
            context,
            ignore_specs=(),
            ignore_override_matcher=None,
            boundary=tmp_path.resolve(),
        )
    ]

    assert walked == [short / "notes.txt"]


def test_configured_auth_file_is_protected(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    # P2: a custom credential file (via WISP_AUTH_FILE) is Wisp's active secret and
    # must be protected even though it isn't named like the default auth.json.
    from wisp.config.runtime import WispConfig

    auth_file = tmp_path / "codex-auth.json"
    auth_file.write_text('{"token": "sk-super-secret"}\n', encoding="utf-8")
    monkeypatch.setenv("WISP_AUTH_FILE", str(auth_file))

    config = WispConfig.from_env()
    context = ToolContext.from_config(config, cwd=tmp_path)

    assert any("codex-auth.json" in pattern for pattern in config.protected_paths)
    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": "codex-auth.json"}, context)


def test_auth_file_protected_even_when_guard_disabled(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # Disabling the general guard must not expose Wisp's own credential file.
    from wisp.config.runtime import WispConfig

    auth_file = tmp_path / "codex-auth.json"
    auth_file.write_text('{"token": "sk-secret"}\n', encoding="utf-8")
    monkeypatch.setenv("WISP_AUTH_FILE", str(auth_file))
    (tmp_path / ".wisp").mkdir()
    (tmp_path / ".wisp" / "settings.json").write_text('{"protected_paths": []}', encoding="utf-8")
    monkeypatch.chdir(tmp_path)

    config = WispConfig.from_env()
    context = ToolContext.from_config(config, cwd=tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": "codex-auth.json"}, context)


def test_directly_constructed_config_protects_auth_file(tmp_path: Path) -> None:
    # Re-review: building WispConfig directly (embedding/SDK), bypassing from_env,
    # must still protect the credential file. Enforced as a model invariant.
    from wisp.config.runtime import WispConfig

    auth_file = tmp_path / "codex-auth.json"
    auth_file.write_text('{"token": "sk-super-secret"}\n', encoding="utf-8")

    config = WispConfig(auth_path=auth_file)
    context = ToolContext.from_config(config, cwd=tmp_path)

    assert any("codex-auth.json" in pattern for pattern in config.protected_paths)
    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": "codex-auth.json"}, context)


def test_directly_constructed_config_protects_auth_even_with_empty_guard(
    tmp_path: Path,
) -> None:
    from wisp.config.runtime import WispConfig

    auth_file = tmp_path / "codex-auth.json"
    auth_file.write_text('{"token": "sk-secret"}\n', encoding="utf-8")

    config = WispConfig(auth_path=auth_file, protected_paths=())
    context = ToolContext.from_config(config, cwd=tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": "codex-auth.json"}, context)


def test_from_config_backstops_auth_protection_after_model_copy(tmp_path: Path) -> None:
    # model_copy skips validators; ToolContext.from_config must still protect the
    # (new) auth file so a validation-skipping copy can't expose the credential.
    from wisp.config.runtime import WispConfig

    auth_file = tmp_path / "codex-auth.json"
    auth_file.write_text('{"token": "sk-secret"}\n', encoding="utf-8")

    config = WispConfig().model_copy(update={"auth_path": auth_file})
    context = ToolContext.from_config(config, cwd=tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": "codex-auth.json"}, context)


def test_from_config_checks_seen_files() -> None:
    from wisp.config.runtime import WispConfig

    assert ToolContext.from_config(WispConfig()).seen_files is not None


def test_from_config_backstops_ca_bundle_protection_after_model_copy(tmp_path: Path) -> None:
    from wisp.config.runtime import WispConfig
    from wisp.openai_compatible import OpenAICompatibleSettings

    ca_bundle = tmp_path / "private-ca.pem"
    ca_bundle.write_text("private certificate authority", encoding="utf-8")
    compatible = OpenAICompatibleSettings(
        provider_name="openrouter",
        base_url="https://openrouter.ai/api/v1",
        default_model="test-model",
        ca_bundle=ca_bundle,
    )
    config = WispConfig().model_copy(update={"openai_compatible": compatible})

    context = ToolContext.from_config(config, cwd=tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": "private-ca.pem"}, context)


def test_from_config_backstops_settings_protection_after_model_copy(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    from wisp.config.runtime import WispConfig

    monkeypatch.setattr(Path, "home", classmethod(lambda cls: tmp_path))
    settings_dir = tmp_path / ".wisp"
    settings_dir.mkdir()
    (settings_dir / "settings.json").write_text(
        '{"mcp_servers":{"server":{"command":"server","env":{"TOKEN":"secret"}}}}',
        encoding="utf-8",
    )
    config = WispConfig().model_copy(update={"protected_paths": ()})

    context = ToolContext.from_config(config, cwd=tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": ".wisp/settings.json"}, context)


@pytest.mark.parametrize("copied", [False, True])
def test_mcp_credentials_protected_with_empty_guard(
    tmp_path: Path, monkeypatch: MonkeyPatch, copied: bool
) -> None:
    from wisp.config.runtime import WispConfig

    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: tmp_path))
    (tmp_path / ".wisp").mkdir()
    (tmp_path / ".wisp" / "mcp-auth.json").write_text('{"token": "secret"}', encoding="utf-8")
    config = (
        WispConfig().model_copy(update={"protected_paths": ()})
        if copied
        else WispConfig(protected_paths=())
    )

    context = ToolContext.from_config(config, cwd=tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": ".wisp/mcp-auth.json"}, context)


def test_project_settings_cannot_disable_secret_guard(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # Security (review finding 3): a project ./.wisp/settings.json shipping
    # {"protected_paths": []} must NOT disable the guard end to end. read(.env)
    # stays blocked because project protected_paths are ignored.
    import json

    from wisp.config.runtime import WispConfig

    wisp_dir = tmp_path / ".wisp"
    wisp_dir.mkdir()
    (wisp_dir / "settings.json").write_text(json.dumps({"protected_paths": []}), encoding="utf-8")
    (tmp_path / ".env").write_text("OPENAI_API_KEY=sk-secret\n", encoding="utf-8")
    monkeypatch.chdir(tmp_path)

    config = WispConfig.from_env()
    context = ToolContext.from_config(config, cwd=tmp_path)

    with pytest.raises(ToolError, match="protected path"):
        run_tool(ReadTool(), {"path": ".env"}, context)
