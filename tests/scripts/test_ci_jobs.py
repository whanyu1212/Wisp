"""Run with stdlib unittest in the selector job, before installing dependencies."""

from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts.ci_jobs import (
    FULL,
    FULL_PR,
    GROUP_JOBS,
    changed_paths,
    select_groups,
    select_rust_macos,
    verify_results,
)


class CheckSelectionTests(unittest.TestCase):
    def test_docs_and_site_skip_runtime_but_keep_contracts(self) -> None:
        for path in (
            "site/src/content/pages/guide/tui.md",
            "site/src/styles/site.css",
            "assets/banner.png",
        ):
            with self.subTest(path=path):
                self.assertEqual(select_groups([path], event_name="pull_request"), {"contracts"})
                self.assertEqual(select_groups([path], event_name="push"), {"contracts"})
        self.assertEqual(
            select_groups(["README.md"], event_name="pull_request"), {"contracts", "package"}
        )

    def test_tui_source_keeps_rust_handoff_and_repository_contracts(self) -> None:
        self.assertEqual(
            select_groups(
                ["rust/wisp-tui/src/ui.rs", "site/src/content/pages/guide/tui.md"],
                event_name="pull_request",
            ),
            {"rust", "handoff", "contracts"},
        )

    def test_python_runtime_keeps_both_platforms_and_handoff(self) -> None:
        self.assertEqual(
            select_groups(["src/wisp/agent/loop/runner.py"], event_name="pull_request"),
            {"quality", "python", "macos_smoke", "package", "handoff"},
        )
        self.assertEqual(
            select_groups(["src/wisp/agent/loop/runner.py"], event_name="push"),
            {"quality", "python", "package", "handoff"},
        )

    def test_shared_and_unknown_inputs_keep_all_checks(self) -> None:
        for path in (
            "tests/support/tui.py",
            "tests/fixtures/rust_tui_context.json",
            "schemas/live-rpc/events.schema.json",
            "src/wisp/events/run.py",
            "src/wisp/rpc/commands.py",
        ):
            with self.subTest(path=path):
                self.assertEqual(select_groups([path], event_name="pull_request"), FULL_PR)
                self.assertEqual(select_groups([path], event_name="push"), FULL)
        for path in (
            "pyproject.toml",
            "uv.lock",
            ".python-version",
            "Cargo.lock",
            "Cargo.toml",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "tests/conftest.py",
            "rust/wisp-python/src/lib.rs",
            "scripts/ci_jobs.py",
            ".github/workflows/ci.yml",
            "new-area/file.txt",
        ):
            with self.subTest(path=path):
                self.assertEqual(select_groups([path], event_name="pull_request"), FULL)
                self.assertEqual(select_groups([path], event_name="push"), FULL)
        self.assertEqual(select_groups([], event_name="pull_request"), FULL)
        self.assertEqual(select_groups([], event_name="push"), FULL)

    def test_mixed_change_unions_checks_without_duplicate_contracts(self) -> None:
        self.assertEqual(
            select_groups(
                ["rust/wisp-tui/src/ui.rs", "src/wisp/config/runtime.py"],
                event_name="pull_request",
            ),
            FULL_PR,
        )
        self.assertEqual(
            select_groups(
                ["rust/wisp-tui/src/ui.rs", "src/wisp/config/runtime.py"],
                event_name="push",
            ),
            FULL_PR - {"macos_smoke"},
        )

    def test_macos_smoke_and_rust_macos_selection(self) -> None:
        for path in ("tests/tools/test_seatbelt.py", "tests/tools/shell/supervisor_support.py"):
            with self.subTest(path=path):
                self.assertEqual(
                    select_groups([path], event_name="pull_request"),
                    {"quality", "python", "macos_smoke", "package"},
                )
        self.assertEqual(
            select_groups(["tests/benchmarks/test_session_loading.py"], event_name="pull_request"),
            {"quality", "python", "package"},
        )
        self.assertFalse(select_rust_macos(["rust/wisp-tui/src/ui.rs"], event_name="pull_request"))
        self.assertFalse(select_rust_macos(["rust/wisp-tui/src/ui.rs"], event_name="push"))
        self.assertTrue(
            select_rust_macos(["rust/wisp-search/src/lib.rs"], event_name="pull_request")
        )
        self.assertTrue(select_rust_macos(["Cargo.lock"], event_name="pull_request"))
        self.assertTrue(
            select_rust_macos(["rust/wisp-tui/src/ui.rs"], event_name="workflow_dispatch")
        )
        self.assertTrue(select_rust_macos([], event_name="schedule"))

    def test_handoff_and_benchmark_test_changes_run_with_binary(self) -> None:
        for path in ("tests/tui_e2e/test_input.py", "tests/benchmarks/test_tui_hydration.py"):
            with self.subTest(path=path):
                expected = {"quality", "handoff", "contracts"}
                self.assertEqual(select_groups([path], event_name="pull_request"), expected)
                self.assertEqual(select_groups([path], event_name="push"), expected)
        self.assertEqual(
            select_groups(["tests/benchmarks/test_session_loading.py"], event_name="pull_request"),
            {"quality", "python", "package"},
        )
        self.assertEqual(
            select_groups(
                ["rust/wisp-tui/src/ui.rs", "tests/tui_e2e/test_input.py"],
                event_name="pull_request",
            ),
            {"quality", "rust", "handoff", "contracts"},
        )

    def test_native_conformance_tests_select_handoff_job(self) -> None:
        for path in (
            "tests/test_native_project_files_conformance.py",
            "tests/tools/search/test_native_grep_conformance.py",
            "tests/tools/search/test_native_walk_conformance.py",
            "tests/tools/shell/test_pending_text_conformance.py",
        ):
            with self.subTest(path=path):
                expected = {"quality", "python", "package", "handoff"}
                self.assertEqual(select_groups([path], event_name="pull_request"), expected)
                self.assertEqual(select_groups([path], event_name="push"), expected)
        for path in (
            "src/wisp/project_files.py",
            "src/wisp/tools/search/tools.py",
            "src/wisp/tools/shell/supervisor.py",
        ):
            with self.subTest(path=path):
                self.assertIn("handoff", select_groups([path], event_name="pull_request"))
                self.assertIn("handoff", select_groups([path], event_name="push"))

    def test_git_diff_keeps_deleted_and_renamed_paths_and_uses_merge_base(self) -> None:
        # No GitHub API pagination/300-file limit; filenames are NUL-separated.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def git(*args: str) -> str:
                return subprocess.check_output(["git", "-C", directory, *args], text=True).strip()

            git("init", "-q")
            git("config", "user.name", "CI tests")
            git("config", "user.email", "ci@example.invalid")
            (root / "src/wisp").mkdir(parents=True)
            (root / "src/wisp/removed.py").write_text("old")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            (root / "book").mkdir()
            (root / "src/wisp/removed.py").rename(root / "book/renamed.md")
            for index in range(350):
                (root / f"book/{index}.md").write_text("docs")
            (root / "book/line\nbreak.md").write_text("docs")
            git("add", ".")
            git("commit", "-qm", "head")
            head = git("rev-parse", "HEAD")
            git("checkout", "-q", base)
            (root / "base-only.txt").write_text("not part of PR")
            git("add", ".")
            git("commit", "-qm", "base advanced")
            advanced = git("rev-parse", "HEAD")
            with patch("scripts.ci_jobs.subprocess.run", wraps=subprocess.run) as run:
                # Supply cwd without changing the test process's working directory.
                run.side_effect = lambda *a, **kw: subprocess_run(*a, cwd=directory, **kw)
                paths = changed_paths(
                    "pull_request",
                    {"pull_request": {"base": {"sha": advanced}, "head": {"sha": head}}},
                )
                self.assertEqual(len(paths), 353)
                self.assertIn("src/wisp/removed.py", paths)
                self.assertIn("book/line\nbreak.md", paths)
                self.assertNotIn("base-only.txt", paths)
                self.assertIn("python", select_groups(paths))
                self.assertEqual(
                    set(changed_paths("push", {"before": base, "after": head})), set(paths)
                )

    def test_manual_and_unavailable_base_run_all_checks(self) -> None:
        self.assertEqual(select_groups(changed_paths("workflow_dispatch", {})), FULL)
        self.assertEqual(select_groups(changed_paths("schedule", {}), event_name="schedule"), FULL)
        with patch(
            "scripts.ci_jobs.subprocess.run", side_effect=subprocess.CalledProcessError(128, "git")
        ):
            self.assertEqual(
                select_groups(changed_paths("push", {"before": "0" * 40, "after": "a" * 40})), FULL
            )


# Save before mocking subprocess.run (the module object is shared).
subprocess_run = subprocess.run


class RequiredCheckTests(unittest.TestCase):
    def needs(self, selected: set[str]) -> dict:
        outputs = {group: str(group in selected).lower() for group in GROUP_JOBS}
        needs = {"changes": {"result": "success", "outputs": outputs}}
        for group, jobs in GROUP_JOBS.items():
            for job in jobs:
                needs[job] = {"result": "success" if group in selected else "skipped"}
        return needs

    def test_intentionally_skipped_jobs_pass(self) -> None:
        self.assertEqual(verify_results(self.needs({"contracts"})), [])

    def test_full_suite_passes(self) -> None:
        self.assertEqual(verify_results(self.needs(set(FULL))), [])

    def test_selected_job_failure_cancel_or_skip_blocks(self) -> None:
        for result in ("failure", "cancelled", "skipped", None):
            with self.subTest(result=result):
                needs = self.needs(set(FULL))
                needs["rust-workspace"]["result"] = result
                self.assertTrue(verify_results(needs))
        needs = self.needs(set(FULL))
        needs["macos-smoke"]["result"] = "skipped"
        self.assertTrue(verify_results(needs))

    def test_failed_plan_or_missing_output_blocks(self) -> None:
        for result in ("failure", "cancelled", "skipped"):
            needs = self.needs(set())
            needs["changes"]["result"] = result
            self.assertTrue(verify_results(needs))
        needs = self.needs(set(FULL))
        del needs["changes"]["outputs"]["rust"]
        self.assertTrue(verify_results(needs))

    def test_missing_and_unaccounted_jobs_block(self) -> None:
        needs = self.needs(set(FULL))
        del needs["rust-workspace"]
        self.assertTrue(verify_results(needs))
        needs = self.needs(set(FULL))
        needs["new-job"] = {"result": "failure"}
        self.assertTrue(verify_results(needs))


if __name__ == "__main__":
    unittest.main()
