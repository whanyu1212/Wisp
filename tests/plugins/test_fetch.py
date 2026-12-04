"""Tests for safe git fetching and symlink-free bounded tree materialization."""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

import pytest

from wisp.plugins.fetch import (
    fetch_git_repo,
    materialize_directory,
    parse_marketplace_source,
)
from wisp.plugins.models import (
    MarketplaceSourceSpec,
    PluginFetchError,
    PluginSecurityError,
    PluginValidationError,
)


def _git(cwd: Path, *args: str) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Wisp Test",
        "GIT_AUTHOR_EMAIL": "wisp@example.com",
        "GIT_COMMITTER_NAME": "Wisp Test",
        "GIT_COMMITTER_EMAIL": "wisp@example.com",
    }
    proc = subprocess.run(
        ("git", *args),
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _create_bare_repo(tmp_path: Path, name: str = "origin.git") -> tuple[Path, Path]:
    bare = tmp_path / name
    bare.mkdir()
    _git(bare, "init", "--bare", "--initial-branch=main")
    work = tmp_path / f"{name}-work"
    _git(tmp_path, "clone", str(bare), str(work))
    _git(work, "checkout", "-b", "main")
    return bare, work


def test_parse_marketplace_source_variants(tmp_path: Path) -> None:
    gh = parse_marketplace_source("morganlinton/BeautifulRust", ref="v1.0")
    assert gh == MarketplaceSourceSpec(
        kind="github",
        raw="morganlinton/BeautifulRust",
        repo="morganlinton/BeautifulRust",
        url="https://github.com/morganlinton/BeautifulRust.git",
        ref="v1.0",
    )

    ssh = parse_marketplace_source("git@github.com:org/plugins.git")
    assert ssh.kind == "git"
    assert ssh.url == "git@github.com:org/plugins.git"

    local_dir = tmp_path / "local-market"
    local_dir.mkdir()
    local = parse_marketplace_source(str(local_dir))
    assert local.kind == "local"
    assert local.local_path == str(local_dir.resolve())

    file_uri = parse_marketplace_source(local_dir.as_uri())
    assert file_uri.kind == "local"
    assert file_uri.local_path == str(local_dir.resolve())


@pytest.mark.parametrize(
    ("raw", "exc_type"),
    [
        ("", PluginValidationError),
        ("--upload-pack=id", PluginSecurityError),
        ("ext::sh -c id", PluginSecurityError),
        ("http://example.com/market.git", PluginValidationError),
    ],
)
def test_parse_marketplace_source_rejects_unsafe(raw: str, exc_type: type[Exception]) -> None:
    with pytest.raises(exc_type):
        parse_marketplace_source(raw)


def test_fetch_bare_repo_ref_and_sha_pinning(tmp_path: Path) -> None:
    bare, work = _create_bare_repo(tmp_path)
    (work / "README.md").write_text("v1\n", encoding="utf-8")
    _git(work, "add", "README.md")
    _git(work, "commit", "-m", "v1")
    sha_v1 = _git(work, "rev-parse", "HEAD")
    _git(work, "push", "origin", "main")
    _git(work, "tag", "v1.0.0")
    _git(work, "push", "origin", "v1.0.0")

    _git(work, "checkout", "-b", "feature")
    (work / "README.md").write_text("v2-feature\n", encoding="utf-8")
    _git(work, "add", "README.md")
    _git(work, "commit", "-m", "v2")
    sha_v2 = _git(work, "rev-parse", "HEAD")
    _git(work, "push", "origin", "feature")

    with fetch_git_repo(bare.as_uri(), ref="v1.0.0", allow_local=True) as (repo_dir, sha):
        assert sha == sha_v1
        assert (repo_dir / "README.md").read_text(encoding="utf-8") == "v1\n"

    with fetch_git_repo(bare.as_uri(), ref="feature", sha=sha_v2, allow_local=True) as (
        repo_dir,
        sha,
    ):
        assert sha == sha_v2
        assert (repo_dir / "README.md").read_text(encoding="utf-8") == "v2-feature\n"

    # Pinned earlier commit should also succeed even when not branch tip.
    with fetch_git_repo(bare.as_uri(), sha=sha_v1, allow_local=True) as (repo_dir, sha):
        assert sha == sha_v1
        assert (repo_dir / "README.md").read_text(encoding="utf-8") == "v1\n"


def test_fetch_git_subdir(tmp_path: Path) -> None:
    bare, work = _create_bare_repo(tmp_path)
    subdir = work / "packages" / "rust-plugin"
    subdir.mkdir(parents=True)
    (subdir / "marker.txt").write_text("ok\n", encoding="utf-8")
    _git(work, "add", ".")
    _git(work, "commit", "-m", "add subdir")
    _git(work, "push", "origin", "main")

    with fetch_git_repo(bare.as_uri(), subdir="packages/rust-plugin", allow_local=True) as (
        target_dir,
        _,
    ):
        assert (target_dir / "marker.txt").read_text(encoding="utf-8") == "ok\n"


def test_fetch_rejects_git_symlink_entry(tmp_path: Path) -> None:
    bare, work = _create_bare_repo(tmp_path)
    (work / "escape").symlink_to("/etc/passwd")
    _git(work, "add", "escape")
    _git(work, "commit", "-m", "commit symlink")
    _git(work, "push", "origin", "main")

    with pytest.raises(PluginSecurityError, match="symlink entry"):
        with fetch_git_repo(bare.as_uri(), allow_local=True):
            pass


def test_fetch_timeout_raises_fetch_error(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def _timeout(*args: object, **kwargs: object) -> object:
        raise subprocess.TimeoutExpired(cmd=["git"], timeout=0.01)

    monkeypatch.setattr(subprocess, "run", _timeout)

    with pytest.raises(PluginFetchError, match="timed out"):
        with fetch_git_repo("https://example.com/repo.git", timeout=0.01):
            pass


def test_materialize_rejects_local_symlink_and_bounds(tmp_path: Path) -> None:
    src = tmp_path / "src"
    src.mkdir()
    (src / "ok.txt").write_text("hello", encoding="utf-8")
    (src / "link.txt").symlink_to(tmp_path / "outside.txt")

    with pytest.raises(PluginSecurityError, match="symlinks"):
        materialize_directory(src, tmp_path / "dest-sym")

    (src / "link.txt").unlink()
    (src / "second.txt").write_text("world", encoding="utf-8")
    with pytest.raises(PluginSecurityError, match="file count"):
        materialize_directory(src, tmp_path / "dest-count", max_files=1)

    with pytest.raises(PluginSecurityError, match="single-file"):
        materialize_directory(src, tmp_path / "dest-file-size", max_file_bytes=3)

    with pytest.raises(PluginSecurityError, match="total size"):
        materialize_directory(src, tmp_path / "dest-total-size", max_total_bytes=8)

    deep = src / "a" / "b" / "c"
    deep.mkdir(parents=True)
    (deep / "leaf.txt").write_text("x", encoding="utf-8")
    with pytest.raises(PluginSecurityError, match="depth"):
        materialize_directory(src, tmp_path / "dest-depth", max_depth=2)


def test_materialize_skips_git_dir_and_is_idempotent(tmp_path: Path) -> None:
    src = tmp_path / "src"
    (src / ".git").mkdir(parents=True)
    (src / ".git" / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
    (src / "SKILL.md").write_text("# skill\n", encoding="utf-8")

    dest = tmp_path / "cache" / "rev1"
    count, total, digest1 = materialize_directory(src, dest)
    assert count == 1
    assert total == len(b"# skill\n")
    assert not (dest / ".git").exists()
    assert (dest / "SKILL.md").read_text(encoding="utf-8") == "# skill\n"

    # Re-materializing into the existing immutable rev directory stays safe.
    count2, total2, digest2 = materialize_directory(src, dest)
    assert (count2, total2, digest2) == (count, total, digest1)


def test_parse_marketplace_source_rejects_symlinks_and_encoded_nul(tmp_path: Path) -> None:
    real_dir = tmp_path / "real-market"
    real_dir.mkdir()
    link_dir = tmp_path / "link-market"
    link_dir.symlink_to(real_dir)

    with pytest.raises(PluginSecurityError, match="symlink"):
        parse_marketplace_source(str(link_dir))

    with pytest.raises(PluginSecurityError, match="symlink"):
        parse_marketplace_source(link_dir.as_uri())

    with pytest.raises(PluginSecurityError, match="control characters"):
        parse_marketplace_source("file:///tmp/%00evil")


def test_fetch_rejects_submodule_and_sha_mismatch_and_redacts_stderr(tmp_path: Path) -> None:
    sub_bare, sub_work = _create_bare_repo(tmp_path, "sub.git")
    (sub_work / "lib.txt").write_text("sub\n", encoding="utf-8")
    _git(sub_work, "add", "lib.txt")
    _git(sub_work, "commit", "-m", "sub")
    _git(sub_work, "push", "origin", "main")

    bare, work = _create_bare_repo(tmp_path, "parent.git")
    _git(work, "-c", "protocol.file.allow=always", "submodule", "add", str(sub_bare), "vendor")
    _git(work, "commit", "-m", "add submodule")
    head_sha = _git(work, "rev-parse", "HEAD")
    _git(work, "push", "origin", "main")

    with pytest.raises(PluginSecurityError, match="submodule"):
        with fetch_git_repo(bare.as_uri(), allow_local=True):
            pass

    wrong_sha = ("0" if head_sha[0] != "0" else "1") + head_sha[1:]
    with pytest.raises(PluginFetchError):
        with fetch_git_repo(bare.as_uri(), sha=wrong_sha, allow_local=True):
            pass

    with pytest.raises(PluginFetchError) as exc_info:
        with fetch_git_repo("https://alice:top_secret@127.0.0.1:1/missing.git", timeout=2.0):
            pass
    assert "top_secret" not in str(exc_info.value)


def test_fetch_timeout_with_sha_does_not_retry_clone(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls = 0

    def _run_with_timeout(*args: object, **kwargs: object) -> subprocess.CompletedProcess[bytes]:
        nonlocal calls
        calls += 1
        if calls <= 2:
            return subprocess.CompletedProcess(args=["git"], returncode=0, stdout=b"", stderr=b"")
        raise subprocess.TimeoutExpired(cmd=["git"], timeout=0.05)

    monkeypatch.setattr(subprocess, "run", _run_with_timeout)

    with pytest.raises(PluginFetchError, match="timed out"):
        with fetch_git_repo("https://example.com/repo.git", sha="a" * 40, timeout=1.0):
            pass
    assert calls == 3


def test_fetch_subdir_uses_literal_pathspec(tmp_path: Path) -> None:
    bare, work = _create_bare_repo(tmp_path, "glob.git")
    for folder in ("p*", "p-extra"):
        (work / folder).mkdir()
        (work / folder / "file.txt").write_text(folder, encoding="utf-8")
    _git(work, "add", ".")
    _git(work, "commit", "-m", "glob names")
    _git(work, "push", "origin", "main")

    with fetch_git_repo(bare.as_uri(), subdir="p*", allow_local=True) as (target, _):
        assert (target / "file.txt").read_text(encoding="utf-8") == "p*"
        assert not (target.parent / "p-extra" / "file.txt").exists()


def test_tree_digest_prevents_boundary_collision(tmp_path: Path) -> None:
    dir_a = tmp_path / "tree-a"
    dir_b = tmp_path / "tree-b"
    dir_a.mkdir()
    dir_b.mkdir()
    (dir_a / "a").write_bytes(b"x\x00b\x00y")
    (dir_b / "a").write_bytes(b"x")
    (dir_b / "b").write_bytes(b"y")

    _, _, digest_a = materialize_directory(dir_a, tmp_path / "out-a")
    _, _, digest_b = materialize_directory(dir_b, tmp_path / "out-b")
    assert digest_a != digest_b


def test_parse_marketplace_source_uses_base_dir_for_relative_paths(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    proc_dir = tmp_path / "proc"
    base_dir = tmp_path / "session"
    (proc_dir / "rel-market").mkdir(parents=True)
    (proc_dir / "org" / "repo").mkdir(parents=True)
    (base_dir / "rel-market").mkdir(parents=True)
    (base_dir / "bare-market").mkdir(parents=True)
    monkeypatch.chdir(proc_dir)

    spec_rel = parse_marketplace_source("./rel-market", base_dir=base_dir)
    assert spec_rel.kind == "local"
    assert spec_rel.local_path == str((base_dir / "rel-market").resolve())

    spec_dot = parse_marketplace_source(".", base_dir=base_dir)
    assert spec_dot.kind == "local"
    assert spec_dot.local_path == str(base_dir.resolve())

    spec_bare = parse_marketplace_source("bare-market", base_dir=base_dir)
    assert spec_bare.kind == "local"
    assert spec_bare.local_path == str((base_dir / "bare-market").resolve())

    # Keep owner/repo shorthand as GitHub when absent from base_dir even if in proc cwd.
    spec_gh = parse_marketplace_source("org/repo", base_dir=base_dir)
    assert spec_gh.kind == "github"
    assert spec_gh.repo == "org/repo"

    symlink_market = base_dir / "link-market"
    symlink_market.symlink_to(base_dir / "rel-market")
    with pytest.raises(PluginSecurityError, match="symlink"):
        parse_marketplace_source("./link-market", base_dir=base_dir)
