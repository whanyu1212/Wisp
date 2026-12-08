"""Conformance tests for the optional native literal grep scanner."""

from __future__ import annotations

import os
from pathlib import Path
from typing import Literal

import anyio
import pytest

from tests.support.native_extension import require_native_extension
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolError, ToolResult
from wisp.tools.search import tools as search_tools_module
from wisp.tools.search.tools import GrepTool

native = require_native_extension(attribute="scan_literal_fd", feature="grep")


def _run_grep(
    root: Path,
    arguments: dict[str, object],
    *,
    backend: Literal["python", "native"],
    max_output_bytes: int = 50_000,
    max_output_lines: int = 2_000,
) -> ToolResult:
    async def run() -> ToolResult:
        return await GrepTool(_scanner_backend=backend).run(
            arguments,
            ToolContext(
                cwd=root,
                max_output_bytes=max_output_bytes,
                max_output_lines=max_output_lines,
            ),
        )

    return anyio.run(run)


def _assert_backends_agree(
    root: Path,
    arguments: dict[str, object],
    *,
    max_output_bytes: int = 50_000,
    max_output_lines: int = 2_000,
) -> ToolResult:
    python_result = _run_grep(
        root,
        arguments,
        backend="python",
        max_output_bytes=max_output_bytes,
        max_output_lines=max_output_lines,
    )
    native_result = _run_grep(
        root,
        arguments,
        backend="native",
        max_output_bytes=max_output_bytes,
        max_output_lines=max_output_lines,
    )
    assert native_result == python_result
    return native_result


def test_native_literal_grep_matches_splitlines_and_context(tmp_path: Path) -> None:
    boundaries = (
        "\n",
        "\r",
        "\r\n",
        "\v",
        "\f",
        "\x1c",
        "\x1d",
        "\x1e",
        "\x85",
        "\u2028",
        "\u2029",
    )
    text = "".join(
        f"before {index}{boundary}needle {index}{boundary}"
        for index, boundary in enumerate(boundaries)
    )
    (tmp_path / "mixed.txt").write_text(text + "tail", encoding="utf-8")

    result = _assert_backends_agree(
        tmp_path,
        {"pattern": "needle", "literal": True, "context": 1},
    )

    assert result.data["count"] == len(boundaries)


def test_native_literal_grep_discards_binary_and_invalid_utf8_files(tmp_path: Path) -> None:
    (tmp_path / "binary.txt").write_bytes(b"needle\n" + (b"x" * 70_000) + b"\0")
    (tmp_path / "invalid.txt").write_bytes(b"needle\n" + (b"x" * 70_000) + b"\xff")
    (tmp_path / "text.txt").write_text("needle\n", encoding="utf-8")

    result = _assert_backends_agree(
        tmp_path,
        {"pattern": "needle", "literal": True},
    )

    assert result.data["matches"] == ["text.txt:1:needle"]


def test_native_literal_grep_matches_unicode_and_exact_limit(tmp_path: Path) -> None:
    (tmp_path / "unicode.txt").write_text("π needle\nπ needle\n", encoding="utf-8")

    result = _assert_backends_agree(
        tmp_path,
        {"pattern": "π needle", "literal": True, "max_results": 1},
    )

    assert result.data["count"] == 1
    assert result.truncated is True


def test_native_literal_grep_matches_output_bounds(tmp_path: Path) -> None:
    (tmp_path / "bounded.txt").write_text(
        "before\nneedle with a long matching record\nafter\n",
        encoding="utf-8",
    )

    result = _assert_backends_agree(
        tmp_path,
        {"pattern": "needle", "literal": True, "context": 1},
        max_output_bytes=24,
        max_output_lines=2,
    )

    assert result.data["count"] == 1
    assert result.truncated is True


def test_native_literal_grep_matches_max_results_across_files(tmp_path: Path) -> None:
    for name in ("a.txt", "b.txt"):
        (tmp_path / name).write_text("needle\nneedle\n", encoding="utf-8")

    result = _assert_backends_agree(
        tmp_path, {"pattern": "needle", "literal": True, "max_results": 3}
    )

    assert result.data["count"] == 3


def test_native_literal_grep_fills_budget_across_files_exactly(tmp_path: Path) -> None:
    for name in ("a.txt", "b.txt"):
        (tmp_path / name).write_text("needle\n", encoding="utf-8")
    expected_text = "a.txt:1:needle\nb.txt:1:needle"

    result = _assert_backends_agree(
        tmp_path,
        {"pattern": "needle", "literal": True},
        max_output_bytes=len(expected_text),
    )

    assert result.text == expected_text
    assert not result.truncated


@pytest.mark.parametrize("terminator", ["", "\n"])
def test_native_literal_grep_skips_long_line_file(tmp_path: Path, terminator: str) -> None:
    (tmp_path / "minified.txt").write_text("x" * 1_000_001 + terminator, encoding="utf-8")
    (tmp_path / "plain.txt").write_text("needle\n", encoding="utf-8")
    arguments = {"pattern": "needle", "literal": True}

    texts = [
        _run_grep(tmp_path, arguments, backend=backend).text for backend in ("python", "native")
    ]

    assert (
        texts
        == [
            "plain.txt:1:needle\n"
            "[skipped 1 file with a line longer than 1000000 characters: minified.txt]"
        ]
        * 2
    )


def test_native_literal_grep_matches_long_line_target_error(tmp_path: Path) -> None:
    (tmp_path / "minified.txt").write_text("x" * 1_000_001, encoding="utf-8")
    arguments = {"pattern": "needle", "literal": True, "path": "minified.txt"}

    messages: list[str] = []
    for backend in ("python", "native"):
        with pytest.raises(ToolError) as caught:
            _run_grep(tmp_path, arguments, backend=backend)
        messages.append(str(caught.value))

    assert (
        messages
        == ["grep cannot search minified.txt: it has a line longer than 1000000 characters"] * 2
    )


def test_native_literal_grep_falls_back_for_surrogateescaped_paths(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    (tmp_path / "data.txt").write_text("needle\n", encoding="utf-8")
    monkeypatch.setattr(
        search_tools_module,
        "_display_walked_path",
        lambda _path, _root, _boundary: "file-\udcff.txt",
    )

    result = _run_grep(
        tmp_path,
        {"pattern": "absent", "literal": True},
        backend="native",
    )

    assert result.data == {"count": 0, "matches": []}


def test_native_literal_grep_falls_back_for_unrepresentable_limits(tmp_path: Path) -> None:
    (tmp_path / "data.txt").write_text("needle\n", encoding="utf-8")

    result = _assert_backends_agree(
        tmp_path,
        {"pattern": "needle", "literal": True, "max_results": 2**64},
    )

    assert result.data["count"] == 1


def test_native_literal_scanner_reads_the_open_descriptor_after_path_replacement(
    tmp_path: Path,
) -> None:
    path = tmp_path / "data.txt"
    path.write_text("original needle\n", encoding="utf-8")
    descriptor = os.open(path, os.O_RDONLY)
    try:
        path.rename(tmp_path / "moved.txt")
        path.write_text("replacement\n", encoding="utf-8")
        result = native.scan_literal_fd(
            descriptor,
            "needle",
            "data.txt",
            context_lines=0,
            remaining_matches=10,
            prior_lines=0,
            prior_bytes=0,
            prefix_separator=False,
            max_output_lines=100,
            max_output_bytes=10_000,
            max_line_chars=1_000_000,
            max_display_chars=500,
            cancellation=native.GrepCancellation(),
        )
    finally:
        os.close(descriptor)

    assert result.status == "complete"
    assert result.lines == ["data.txt:1:original needle"]


def test_native_literal_scanner_honors_cancellation_before_read(tmp_path: Path) -> None:
    path = tmp_path / "data.txt"
    path.write_text("needle\n", encoding="utf-8")
    cancellation = native.GrepCancellation()
    cancellation.cancel()
    descriptor = os.open(path, os.O_RDONLY)
    try:
        result = native.scan_literal_fd(
            descriptor,
            "needle",
            "data.txt",
            context_lines=0,
            remaining_matches=10,
            prior_lines=0,
            prior_bytes=0,
            prefix_separator=False,
            max_output_lines=100,
            max_output_bytes=10_000,
            max_line_chars=1_000_000,
            max_display_chars=500,
            cancellation=cancellation,
        )
    finally:
        os.close(descriptor)

    assert result.status == "cancelled"
    assert result.lines == []


def test_native_clips_long_lines(tmp_path: Path) -> None:
    (tmp_path / "min.js").write_text(
        "β" * 600 + " needle\nshort needle\n" + "x" * 499 + "needle\n", encoding="utf-8"
    )

    result = _assert_backends_agree(tmp_path, {"pattern": "needle", "literal": True, "context": 1})

    assert result.data["matches"][0] == "min.js:1:" + "β" * 500 + "... [107 more characters]"


@pytest.mark.parametrize(
    ("pattern", "ignore_case", "literal"),
    [
        (r"\d+", False, False),
        ("^foo", False, False),
        ("foo$", False, False),
        ("^$", False, False),
        (r"\bneedle\b", False, False),
        ("(?:foo|bar)", False, False),
        ("(?P<tag>a)b", False, False),
        ("(?i)needle", False, False),
        ("(?s)foo.*bar", False, False),
        ("(?-m)^foo$", False, False),
        (r"\Afoo\z", False, False),
        ("a*", False, False),
        ("[^x]+", False, False),
        (r"\w+", False, False),
        ("needle", True, False),
        ("é", True, False),
        ("π", True, False),
        ("k", True, False),
        ("s", True, False),
        ("needle", True, True),
        ("ss", True, True),
        ("fi", True, True),
        ("é", True, True),
        # Python-only constructs must fall back cleanly and still agree.
        ("(?=b)b", False, False),
        (r"(a)\1", False, False),
        ("[a-z--c]", False, False),
        ("(?x) [a b]", False, False),
        (r"(?-u)\w+", False, False),
        (r"\<foo\>", False, False),
        (r"\<", False, False),
        ("a(?R)b|c", False, False),
        ("I", True, False),
        ("i", True, False),
        ("\u0130", True, False),
        ("\u0131", True, False),
        (r"\u0130", True, False),
        (r"\u0131", True, False),
        (r"\U00000130", True, False),
        (r"\U00000131", True, False),
        (r"(?i)\u0130", False, False),
        (r"[\u012f-\u0132]", True, False),
        ("[į-Ĳ]", True, False),
        (r"\u0130", False, False),
        (r"(?i)i", False, False),
        (r"foo\Z", False, False),
    ],
)
def test_native_regex_and_case_insensitive_parity(
    tmp_path: Path,
    pattern: str,
    ignore_case: bool,
    literal: bool,
) -> None:
    (tmp_path / "ascii.txt").write_text(
        "foo\nbar\r\nNEEDLE\r\nfoo bar\n\naa\nab\n123\nx\n<\ni\nI\nfoo\rbar\u2028needle\n",
        encoding="utf-8",
        newline="",
    )
    (tmp_path / "unicode.txt").write_text(
        "straße\nﬁle\nÉ\nΠ needle\n\u212a\n\u017f\n\u0130\n\u0131\na b\nc\n-\n",
        encoding="utf-8",
        newline="",
    )
    (tmp_path / "tail.txt").write_text("Needle again\nfoo\n", encoding="utf-8")

    _assert_backends_agree(
        tmp_path,
        {
            "pattern": pattern,
            "ignore_case": ignore_case,
            "literal": literal,
            "context": 1,
        },
    )


def test_native_regex_handles_backtracking_pattern_in_linear_time(tmp_path: Path) -> None:
    (tmp_path / "long.txt").write_text("a" * 35 + "\n" + "a" * 35 + "b\n", encoding="utf-8")

    result = _run_grep(tmp_path, {"pattern": "(a|aa)+b"}, backend="native")

    assert result.data["count"] == 1
    assert result.data["matches"] == [f"long.txt:2:{'a' * 35}b"]


@pytest.mark.parametrize("pattern", ["[unclosed", r"\x{41}", r"\Qfoo\E", "(?U)a+"])
def test_native_regex_rejects_invalid_and_rust_only_patterns_like_python(
    tmp_path: Path, pattern: str
) -> None:
    (tmp_path / "a.txt").write_text("A foo\n", encoding="utf-8")

    errors: list[tuple[str, str | None]] = []
    for backend in ("python", "native"):
        with pytest.raises(ToolError) as caught:
            _run_grep(tmp_path, {"pattern": pattern}, backend=backend)
        errors.append((str(caught.value), caught.value.failure_code))

    assert errors[0] == errors[1]
    assert errors[0][1] == "invalid_pattern"


def test_native_batch_matches_python_across_mixed_files_and_bounds(tmp_path: Path) -> None:
    (tmp_path / "01_ascii.txt").write_text("before\nNEEDLE one\nafter\n", encoding="utf-8")
    (tmp_path / "02_unicode.txt").write_text("straße\nneedle two\n", encoding="utf-8")
    (tmp_path / "03_binary.txt").write_bytes(b"needle\0binary\n")
    (tmp_path / "04_oversized.txt").write_text("x" * 1_000_001 + "\n", encoding="utf-8")
    (tmp_path / "05_tail.txt").write_text("keep\nNeedle three\nend\n", encoding="utf-8")
    (tmp_path / ".env").write_text("SECRET=needle\n", encoding="utf-8")
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "06_nested.txt").write_text("needle four\n", encoding="utf-8")

    for arguments, max_bytes, max_lines in [
        ({"pattern": "needle", "literal": True, "ignore_case": True, "context": 1}, 50_000, 2_000),
        (
            {"pattern": "needle", "literal": True, "ignore_case": True, "max_results": 2},
            50_000,
            2_000,
        ),
        ({"pattern": r"needle\s+\w+", "ignore_case": True, "context": 1}, 80, 2_000),
        ({"pattern": r"needle\s+\w+", "ignore_case": True, "context": 1}, 50_000, 5),
        ({"pattern": "ss", "literal": True, "ignore_case": True}, 50_000, 2_000),
    ]:
        _assert_backends_agree(
            tmp_path,
            arguments,
            max_output_bytes=max_bytes,
            max_output_lines=max_lines,
        )


@pytest.mark.skipif(os.name == "nt" or os.geteuid() == 0, reason="needs POSIX permissions")
def test_native_batch_reports_unreadable_files_like_python(tmp_path: Path) -> None:
    (tmp_path / "a.txt").write_text("needle\n", encoding="utf-8")
    unreadable = tmp_path / "b.txt"
    unreadable.write_text("needle\n", encoding="utf-8")
    unreadable.chmod(0o000)
    try:
        result = _assert_backends_agree(tmp_path, {"pattern": r"need\w+"})
    finally:
        unreadable.chmod(0o600)

    assert "could not be read: b.txt" in result.text


def test_single_file_native_fallback_rewinds_descriptor_on_non_ascii(tmp_path: Path) -> None:
    (tmp_path / "unicode.txt").write_text("straße\nneedle\n", encoding="utf-8")

    result = _assert_backends_agree(
        tmp_path,
        {"path": "unicode.txt", "pattern": "needle", "literal": True, "ignore_case": True},
    )

    assert result.data["matches"] == ["unicode.txt:2:needle"]

    (tmp_path / "turkish.txt").write_text("start\n\u0130\n\u0131\n", encoding="utf-8")
    turkish = _assert_backends_agree(
        tmp_path,
        {"path": "turkish.txt", "pattern": "i", "ignore_case": True},
    )
    assert turkish.data["matches"] == ["turkish.txt:2:\u0130"]
