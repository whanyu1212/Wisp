"""Tests for plugin manifest parsing, containment, variable substitution, and inventory."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from wisp.plugins.manifests import (
    inventory_plugin,
    load_marketplace_manifest,
    load_plugin_manifest,
    resolve_contained_path,
    substitute_plugin_variables,
    substitute_plugin_variables_in_value,
    validate_git_ref,
    validate_git_sha,
    validate_git_url,
    validate_plugin_identifier,
    validate_relative_subpath,
)
from wisp.plugins.models import (
    MAX_MANIFEST_BYTES,
    MarketplacePluginEntry,
    PluginSecurityError,
    PluginSourceSpec,
    PluginValidationError,
)


def _write_json(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload), encoding="utf-8")


def test_parse_primary_marketplace_manifest(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".claude-plugin" / "marketplace.json",
        {
            "name": "beautiful-rust",
            "owner": {"name": "Morgan", "email": "morgan@example.com"},
            "metadata": {"pluginRoot": "./plugins", "description": "Rust skills"},
            "plugins": [
                {
                    "name": "rust-core",
                    "source": "./rust-core",
                    "description": "Core Rust guidance",
                    "keywords": ["rust", "cargo"],
                },
                {
                    "name": "remote-gh",
                    "source": {"source": "github", "repo": "acme/remote-gh", "ref": "v1.2.0"},
                },
                {
                    "name": "remote-url",
                    "source": {
                        "source": "url",
                        "url": "https://example.com/plugin.git",
                        "sha": "A" * 40,
                    },
                },
                {
                    "name": "subdir-plugin",
                    "source": {
                        "source": "git-subdir",
                        "repo": "acme/monorepo",
                        "path": "packages/plugin-a",
                        "ref": "main",
                    },
                },
            ],
        },
    )

    manifest = load_marketplace_manifest(tmp_path)

    assert manifest.name == "beautiful-rust"
    assert manifest.owner == "Morgan <morgan@example.com>"
    assert manifest.plugin_root == "plugins"
    assert manifest.manifest_path == ".claude-plugin/marketplace.json"
    assert manifest.diagnostics == ()
    assert [entry.name for entry in manifest.plugins] == [
        "rust-core",
        "remote-gh",
        "remote-url",
        "subdir-plugin",
    ]
    assert manifest.plugins[0].source == PluginSourceSpec(kind="relative", path="plugins/rust-core")
    assert manifest.plugins[1].source == PluginSourceSpec(
        kind="github",
        repo="acme/remote-gh",
        url="https://github.com/acme/remote-gh.git",
        ref="v1.2.0",
    )
    assert manifest.plugins[2].source == PluginSourceSpec(
        kind="git",
        url="https://example.com/plugin.git",
        sha="a" * 40,
    )
    assert manifest.plugins[3].source == PluginSourceSpec(
        kind="git-subdir",
        repo="acme/monorepo",
        url="https://github.com/acme/monorepo.git",
        ref="main",
        subdir="packages/plugin-a",
    )


def test_fallback_agents_marketplace_manifest(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".agents" / "plugins" / "marketplace.json",
        {
            "name": "agents-market",
            "plugins": [{"name": "alpha", "source": "."}],
        },
    )

    manifest = load_marketplace_manifest(tmp_path)

    assert manifest.name == "agents-market"
    assert manifest.manifest_path == ".agents/plugins/marketplace.json"
    assert [diag.code for diag in manifest.diagnostics] == ["fallback-manifest"]
    assert manifest.plugins[0].source == PluginSourceSpec(kind="relative", path=".")


def test_duplicate_plugin_names_rejected(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".claude-plugin" / "marketplace.json",
        {
            "name": "dups",
            "plugins": [
                {"name": "same", "source": "./a"},
                {"name": "same", "source": "./b"},
            ],
        },
    )

    with pytest.raises(PluginValidationError, match="Duplicate plugin name"):
        load_marketplace_manifest(tmp_path)


@pytest.mark.parametrize(
    ("bad_id", "exc_type"),
    [
        ("", PluginValidationError),
        ("a" * 65, PluginValidationError),
        ("../evil", PluginValidationError),
        ("bad..name", PluginValidationError),
        ("bad/name", PluginValidationError),
        ("trailing.", PluginValidationError),
        ("CON", PluginValidationError),
        ("nul.json", PluginValidationError),
    ],
)
def test_invalid_plugin_identifiers_rejected(
    bad_id: str,
    exc_type: type[Exception],
) -> None:
    with pytest.raises(exc_type):
        validate_plugin_identifier(bad_id, kind="plugin")


@pytest.mark.parametrize(
    ("bad_path", "exc_type"),
    [
        ("../outside", PluginSecurityError),
        ("a/../../outside", PluginSecurityError),
        ("/etc/passwd", PluginSecurityError),
        ("C:\\Windows\\System32", PluginSecurityError),
        ("sub\\dir", PluginSecurityError),
        ("bad\x00path", PluginSecurityError),
        ("", PluginValidationError),
    ],
)
def test_traversal_and_escape_paths_rejected(
    bad_path: str,
    exc_type: type[Exception],
) -> None:
    with pytest.raises(exc_type):
        validate_relative_subpath(bad_path, field_name="source")


def test_plugin_root_traversal_blocked_separately(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".claude-plugin" / "marketplace.json",
        {
            "name": "escape-test",
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [{"name": "evil", "source": "../secret"}],
        },
    )

    with pytest.raises(PluginSecurityError, match="path traversal"):
        load_marketplace_manifest(tmp_path)


def test_symlinked_manifest_rejected(tmp_path: Path) -> None:
    outside = tmp_path / "outside.json"
    _write_json(outside, {"name": "evil", "plugins": []})
    market = tmp_path / "market"
    (market / ".claude-plugin").mkdir(parents=True)
    (market / ".claude-plugin" / "marketplace.json").symlink_to(outside)

    with pytest.raises(PluginSecurityError, match="symlink"):
        load_marketplace_manifest(market)


def test_oversized_manifest_rejected(tmp_path: Path) -> None:
    manifest_file = tmp_path / ".claude-plugin" / "marketplace.json"
    manifest_file.parent.mkdir(parents=True)
    manifest_file.write_bytes(b"{" + b" " * (MAX_MANIFEST_BYTES + 10) + b"}")

    with pytest.raises(PluginSecurityError, match="maximum manifest size"):
        load_marketplace_manifest(tmp_path)


def test_resolve_contained_path_rejects_symlink_dir(tmp_path: Path) -> None:
    outside = tmp_path / "outside"
    outside.mkdir()
    root = tmp_path / "root"
    root.mkdir()
    (root / "escape").symlink_to(outside)

    with pytest.raises(PluginSecurityError, match="symlink"):
        resolve_contained_path(root, "escape/file.txt", field_name="source")


def test_variable_substitution_single_pass(tmp_path: Path) -> None:
    plugin_root = Path("/tmp/${CLAUDE_PLUGIN_DATA}/root")
    plugin_data = Path("/tmp/data")
    project_dir = Path("/tmp/proj")

    rendered = substitute_plugin_variables(
        "${CLAUDE_PLUGIN_ROOT}:${CLAUDE_PLUGIN_DATA}:${CLAUDE_PROJECT_DIR}",
        plugin_root=plugin_root,
        plugin_data=plugin_data,
        project_dir=project_dir,
    )
    assert rendered == "/tmp/${CLAUDE_PLUGIN_DATA}/root:/tmp/data:/tmp/proj"

    deferred = substitute_plugin_variables_in_value(
        {"args": ["${CLAUDE_PLUGIN_ROOT}/bin", "${CLAUDE_PROJECT_DIR}"], "port": 8080},
        plugin_root=Path("/cache/p"),
        plugin_data=plugin_data,
        project_dir=None,
    )
    assert deferred == {"args": ["/cache/p/bin", "${CLAUDE_PROJECT_DIR}"], "port": 8080}


def test_strict_true_requires_plugin_manifest(tmp_path: Path) -> None:
    (tmp_path / "skills" / "one").mkdir(parents=True)
    (tmp_path / "skills" / "one" / "SKILL.md").write_text("# skill\n", encoding="utf-8")

    with pytest.raises(PluginValidationError, match="missing required"):
        inventory_plugin(tmp_path)


def test_strict_false_uses_inline_components_without_plugin_json(tmp_path: Path) -> None:
    (tmp_path / "custom-skill").mkdir(parents=True)
    (tmp_path / "custom-skill" / "SKILL.md").write_text("# custom\n", encoding="utf-8")
    (tmp_path / "cmds").mkdir(parents=True)
    (tmp_path / "cmds" / "review.md").write_text("Review $ARGUMENTS\n", encoding="utf-8")

    entry = MarketplacePluginEntry(
        name="inline-plugin",
        source=PluginSourceSpec(kind="relative", path="./inline-plugin"),
        description="Inline",
        strict=False,
        skills=("custom-skill",),
        commands=("cmds",),
        inline_mcp_servers={"inline-srv": {"command": "uvx", "args": ["tool"]}},
    )
    manifest, inventory = inventory_plugin(tmp_path, marketplace_entry=entry)

    assert manifest is None
    assert inventory.skills == ("custom-skill",)
    assert inventory.commands == ("cmds/review.md",)
    assert inventory.mcp_server_names == ("inline-srv",)
    assert inventory.inline_mcp_servers == {"inline-srv": {"command": "uvx", "args": ["tool"]}}
    assert [diag.code for diag in inventory.diagnostics] == ["mcp-confirmation-required"]


def test_inventory_records_supported_and_unsupported_components(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".claude-plugin" / "plugin.json",
        {
            "name": "full-plugin",
            "version": "0.2.0",
            "skills": ["skills", "missing-skill"],
        },
    )
    (tmp_path / "skills" / "alpha").mkdir(parents=True)
    (tmp_path / "skills" / "alpha" / "SKILL.md").write_text("# alpha\n", encoding="utf-8")
    (tmp_path / "commands").mkdir()
    (tmp_path / "commands" / "check.md").write_text("Check\n", encoding="utf-8")
    _write_json(tmp_path / ".mcp.json", {"mcpServers": {"github": {"command": "npx"}}})
    _write_json(tmp_path / "hooks" / "hooks.json", {"PreToolUse": []})
    (tmp_path / "agents").mkdir()
    (tmp_path / "agents" / "reviewer.md").write_text("# reviewer\n", encoding="utf-8")
    _write_json(tmp_path / ".lsp.json", {"rust": {"command": "rust-analyzer"}})

    manifest = load_plugin_manifest(tmp_path)
    assert manifest is not None
    assert manifest.name == "full-plugin"

    _, inventory = inventory_plugin(tmp_path)
    assert inventory.skills == ("skills/alpha",)
    assert inventory.commands == ("commands/check.md",)
    assert inventory.mcp_config_files == (".mcp.json",)
    assert inventory.mcp_server_names == ("github",)
    assert inventory.unsupported_hooks == ("hooks/hooks.json",)
    assert inventory.unsupported_agents == ("agents/reviewer.md",)
    assert inventory.unsupported_lsp == (".lsp.json",)
    assert {diag.code for diag in inventory.diagnostics} == {
        "missing-component-path",
        "mcp-confirmation-required",
        "unsupported-hooks",
        "unsupported-agents",
        "unsupported-lsp",
    }


def test_invalid_mcp_json_emits_diagnostic(tmp_path: Path) -> None:
    _write_json(tmp_path / ".claude-plugin" / "plugin.json", {"name": "bad-mcp"})
    (tmp_path / ".mcp.json").write_text("{not json", encoding="utf-8")

    _, inventory = inventory_plugin(tmp_path)

    assert inventory.mcp_config_files == (".mcp.json",)
    assert inventory.mcp_server_names == ()
    assert [diag.code for diag in inventory.diagnostics] == ["invalid-mcp-config"]


@pytest.mark.parametrize(
    ("bad_url", "exc_type"),
    [
        ("-oProxyCommand=evil", PluginSecurityError),
        ("ext::sh -c id", PluginSecurityError),
        ("http://insecure.example.com/repo.git", PluginValidationError),
        ("file:///tmp/repo.git", PluginValidationError),
        ("https://", PluginValidationError),
        ("ssh://-oProxyCommand=id/repo", PluginValidationError),
        ("git@-o:org/repo.git", PluginValidationError),
    ],
)
def test_unsafe_git_urls_rejected(bad_url: str, exc_type: type[Exception]) -> None:
    with pytest.raises(exc_type):
        validate_git_url(bad_url, allow_local=False)


def test_git_url_redacts_credentials_in_errors() -> None:
    with pytest.raises(PluginValidationError) as exc_info:
        validate_git_url("http://alice:supersecret_token@example.com/repo.git")
    assert "supersecret_token" not in str(exc_info.value)
    assert "<redacted>@" in str(exc_info.value)


def test_git_subdir_accepts_owner_repo_in_url_and_rejects_file_url(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".claude-plugin" / "marketplace.json",
        {
            "name": "subdir-shorthand",
            "plugins": [
                {
                    "name": "skill-pack",
                    "source": {
                        "source": "git-subdir",
                        "url": "anthropics/skills",
                        "path": "plugins/foo",
                    },
                }
            ],
        },
    )
    manifest = load_marketplace_manifest(tmp_path)
    assert manifest.plugins[0].source == PluginSourceSpec(
        kind="git-subdir",
        repo="anthropics/skills",
        url="https://github.com/anthropics/skills.git",
        subdir="plugins/foo",
    )

    _write_json(
        tmp_path / ".claude-plugin" / "marketplace.json",
        {
            "name": "bad-file-url",
            "plugins": [
                {"name": "local-smuggle", "source": {"source": "url", "url": "file:///etc"}}
            ],
        },
    )
    with pytest.raises(PluginValidationError):
        load_marketplace_manifest(tmp_path)


def test_case_insensitive_duplicate_plugin_names_rejected(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".claude-plugin" / "marketplace.json",
        {
            "name": "case-dups",
            "plugins": [
                {"name": "RustCore", "source": "./a"},
                {"name": "rustcore", "source": "./b"},
            ],
        },
    )
    with pytest.raises(PluginValidationError, match="Duplicate plugin name"):
        load_marketplace_manifest(tmp_path)


def test_nested_commands_agents_and_custom_lsp_discovered(tmp_path: Path) -> None:
    _write_json(
        tmp_path / ".claude-plugin" / "plugin.json",
        {
            "name": "nested-components",
            "lspServers": ["./custom.lsp.json"],
        },
    )
    (tmp_path / "commands" / "git").mkdir(parents=True)
    (tmp_path / "commands" / "git" / "commit.md").write_text("Commit\n", encoding="utf-8")
    (tmp_path / "agents" / "team").mkdir(parents=True)
    (tmp_path / "agents" / "team" / "reviewer.md").write_text("Review\n", encoding="utf-8")
    _write_json(tmp_path / ".lsp.json", {"rust": {"command": "rust-analyzer"}})
    _write_json(tmp_path / "custom.lsp.json", {"py": {"command": "pyright"}})

    _, inventory = inventory_plugin(tmp_path)
    assert inventory.commands == ("commands/git/commit.md",)
    assert inventory.unsupported_agents == ("agents/team/reviewer.md",)
    assert inventory.unsupported_lsp == (".lsp.json", "custom.lsp.json")

    (tmp_path / "commands" / "git" / "leak.md").symlink_to(tmp_path / "custom.lsp.json")
    with pytest.raises(PluginSecurityError, match="symlink"):
        inventory_plugin(tmp_path)


@pytest.mark.parametrize(
    ("bad_ref", "exc_type"),
    [
        ("--upload-pack=evil", PluginSecurityError),
        ("main..dev", PluginValidationError),
        ("bad ref", PluginSecurityError),
        ("", PluginValidationError),
    ],
)
def test_invalid_git_refs_rejected(bad_ref: str, exc_type: type[Exception]) -> None:
    with pytest.raises(exc_type):
        validate_git_ref(bad_ref)


def test_invalid_git_sha_rejected() -> None:
    with pytest.raises(PluginValidationError):
        validate_git_sha("abc123")
