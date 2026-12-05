"""Immutable models, bounds, and errors for Wisp's plugin engine."""

from __future__ import annotations

from pathlib import Path
from typing import Any, Literal

from pydantic import BaseModel, ConfigDict, Field
from typing_extensions import TypeAliasType

PLUGINS_DIR_NAME = "plugins"
MARKETPLACES_FILENAME = "marketplaces.json"
INSTALLED_FILENAME = "installed.json"
PROJECT_APPROVALS_FILENAME = "project-approvals.json"
MARKETPLACES_DIR_NAME = "marketplaces"
CACHE_DIR_NAME = "cache"
DATA_DIR_NAME = "data"
STORE_LOCK_FILENAME = ".plugins.lock"

MAX_MANIFEST_BYTES = 512 * 1024
MAX_MARKETPLACE_PLUGINS = 500
MAX_PLUGIN_FILES = 2_000
MAX_PLUGIN_SINGLE_FILE_BYTES = 10 * 1024 * 1024
MAX_PLUGIN_TOTAL_BYTES = 50 * 1024 * 1024
MAX_PLUGIN_DEPTH = 16
DEFAULT_GIT_TIMEOUT_SECONDS = 60.0

PluginDiagnosticSeverity = TypeAliasType(
    "PluginDiagnosticSeverity",
    Literal["info", "warning", "error"],
)
PluginDiagnosticCode = TypeAliasType(
    "PluginDiagnosticCode",
    Literal[
        "unsupported-hooks",
        "unsupported-agents",
        "unsupported-lsp",
        "mcp-confirmation-required",
        "missing-component-path",
        "invalid-mcp-config",
        "fallback-manifest",
        "invalid-project-settings",
    ],
)
PluginScope = TypeAliasType("PluginScope", Literal["user", "project"])
MarketplaceSourceKind = TypeAliasType(
    "MarketplaceSourceKind",
    Literal["github", "git", "local"],
)
PluginSourceKind = TypeAliasType(
    "PluginSourceKind",
    Literal["relative", "github", "git", "git-subdir", "local"],
)


class PluginError(RuntimeError):
    """Base exception for plugin manifest, fetch, storage, and lifecycle errors."""


class PluginValidationError(PluginError):
    """Raised when a marketplace manifest, plugin manifest, or identifier is invalid."""


class PluginSecurityError(PluginError):
    """Raised when a symlink, path escape, hardlink, or size bound is violated."""


class PluginFetchError(PluginError):
    """Raised when fetching or checking out a plugin or marketplace repository fails."""


class PluginStoreError(PluginError):
    """Raised when persisted plugin registry state cannot be read or written safely."""


class PluginNotFoundError(PluginError):
    """Raised when a requested marketplace or plugin does not exist."""


class PluginConfirmationRequiredError(PluginError):
    """Raised when an operation requires explicit user confirmation before continuing."""


class PluginDiagnostic(BaseModel):
    """Structured diagnostic emitted while parsing or inventorying a plugin."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    code: PluginDiagnosticCode
    severity: PluginDiagnosticSeverity
    message: str
    path: str | None = None


class MarketplaceSourceSpec(BaseModel):
    """Normalized source location for a registered plugin marketplace."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    kind: MarketplaceSourceKind
    raw: str
    url: str | None = None
    repo: str | None = None
    local_path: str | None = None
    ref: str | None = None


class PluginSourceSpec(BaseModel):
    """Normalized source specification for one plugin entry."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    kind: PluginSourceKind
    path: str | None = None
    repo: str | None = None
    url: str | None = None
    ref: str | None = None
    sha: str | None = None
    subdir: str | None = None


class PluginComponentInventory(BaseModel):
    """Discovered portable components and unsupported-feature diagnostics for a plugin."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    skills: tuple[str, ...] = ()
    commands: tuple[str, ...] = ()
    mcp_config_files: tuple[str, ...] = ()
    mcp_server_names: tuple[str, ...] = ()
    inline_mcp_servers: dict[str, dict[str, Any]] = Field(default_factory=dict)
    unsupported_hooks: tuple[str, ...] = ()
    unsupported_agents: tuple[str, ...] = ()
    unsupported_lsp: tuple[str, ...] = ()
    diagnostics: tuple[PluginDiagnostic, ...] = ()


class MarketplacePluginEntry(BaseModel):
    """One plugin entry declared inside a marketplace manifest."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    name: str
    source: PluginSourceSpec
    description: str = ""
    version: str | None = None
    author: str | None = None
    homepage: str | None = None
    repository: str | None = None
    license: str | None = None
    keywords: tuple[str, ...] = ()
    category: str | None = None
    strict: bool = True
    skills: tuple[str, ...] = ()
    commands: tuple[str, ...] = ()
    agents: tuple[str, ...] = ()
    hooks_paths: tuple[str, ...] = ()
    has_inline_hooks: bool = False
    mcp_servers_files: tuple[str, ...] = ()
    inline_mcp_servers: dict[str, dict[str, Any]] = Field(default_factory=dict)
    lsp_servers_files: tuple[str, ...] = ()
    has_inline_lsp_servers: bool = False


class MarketplaceManifest(BaseModel):
    """Validated marketplace catalog parsed from a marketplace JSON manifest."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    name: str
    description: str = ""
    owner: str | None = None
    version: str | None = None
    plugin_root: str | None = None
    manifest_path: str
    plugins: tuple[MarketplacePluginEntry, ...] = ()
    diagnostics: tuple[PluginDiagnostic, ...] = ()


class PluginManifest(BaseModel):
    """Validated manifest parsed from ``.claude-plugin/plugin.json``."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    name: str
    version: str | None = None
    description: str = ""
    author: str | None = None
    homepage: str | None = None
    repository: str | None = None
    license: str | None = None
    keywords: tuple[str, ...] = ()
    skills: tuple[str, ...] = ()
    commands: tuple[str, ...] = ()
    agents: tuple[str, ...] = ()
    hooks_paths: tuple[str, ...] = ()
    has_inline_hooks: bool = False
    mcp_servers_files: tuple[str, ...] = ()
    inline_mcp_servers: dict[str, dict[str, Any]] = Field(default_factory=dict)
    lsp_servers_files: tuple[str, ...] = ()
    has_inline_lsp_servers: bool = False


class MarketplaceRecord(BaseModel):
    """Persisted registry record for one added marketplace."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    name: str
    source: MarketplaceSourceSpec
    commit_sha: str | None = None
    materialized_path: str
    manifest_path: str
    added_at: str
    updated_at: str


class MarketplacesRegistry(BaseModel):
    """Root JSON structure persisted to ``~/.wisp/plugins/marketplaces.json``."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    schema_version: Literal[1] = 1
    marketplaces: dict[str, MarketplaceRecord] = Field(default_factory=dict)


class PluginMcpHeaderFrom(BaseModel):
    """One HTTP header constructed from a host environment variable at connect time."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    header: str
    variable: str
    scheme: str | None = None


class PluginMcpLaunchFingerprint(BaseModel):
    """Sanitized launch settings a user confirms before a plugin MCP server starts."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    command: str | None = None
    args: tuple[str, ...] = ()
    url: str | None = None
    env_names: tuple[str, ...] = ()
    env_from: tuple[str, ...] = ()
    header_names: tuple[str, ...] = ()
    headers_from: tuple[PluginMcpHeaderFrom, ...] = ()


class PluginMcpServerApproval(BaseModel):
    """Persisted user confirmation record for one plugin-bundled MCP server."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    launch: PluginMcpLaunchFingerprint
    config_sha256: str
    approved_at: str


class InstalledPluginRecord(BaseModel):
    """Persisted registry record for one installed plugin."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    plugin_id: str
    name: str
    marketplace: str
    version: str | None = None
    description: str = ""
    enabled: bool = True
    source: PluginSourceSpec
    marketplace_entry: MarketplacePluginEntry | None = None
    commit_sha: str
    cache_path: str
    data_path: str
    inventory: PluginComponentInventory
    approved_mcp_servers: dict[str, PluginMcpServerApproval] = Field(default_factory=dict)
    installed_at: str
    updated_at: str


class InstalledPluginsRegistry(BaseModel):
    """Root JSON structure persisted to ``~/.wisp/plugins/installed.json``."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    schema_version: Literal[1] = 1
    plugins: dict[str, InstalledPluginRecord] = Field(default_factory=dict)


class ProjectMarketplaceDeclaration(BaseModel):
    """One marketplace entry declared in project settings (``.wisp`` / ``.claude``)."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    name: str
    source: MarketplaceSourceSpec
    source_file: str


class ProjectPluginDeclaration(BaseModel):
    """One plugin activation or suppression entry declared in project settings."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    plugin_id: str
    name: str
    marketplace: str
    enabled: bool
    source_file: str


class ProjectPluginDeclarations(BaseModel):
    """Validated project-scoped marketplace and plugin declarations for a project root."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    project_root: Path | None = None
    trusted: bool = False
    marketplaces: tuple[ProjectMarketplaceDeclaration, ...] = ()
    plugins: tuple[ProjectPluginDeclaration, ...] = ()
    diagnostics: tuple[PluginDiagnostic, ...] = ()

    def marketplace_map(self) -> dict[str, ProjectMarketplaceDeclaration]:
        """Return project-declared marketplaces keyed by lowercase marketplace name."""

        return {entry.name.lower(): entry for entry in self.marketplaces}

    def enabled_overrides(self) -> dict[str, bool]:
        """Return per-plugin ``enabledPlugins`` overrides keyed by lowercase ``plugin_id``."""

        return {entry.plugin_id.lower(): entry.enabled for entry in self.plugins}


class ProjectLocalPlugin(BaseModel):
    """In-repo local plugin activated directly for a trusted project without user cache writes."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    plugin_id: str
    name: str
    marketplace: str
    version: str | None = None
    description: str = ""
    plugin_dir: str
    data_dir: str
    inventory: PluginComponentInventory
    source_file: str


class ProjectPluginApprovalsRegistry(BaseModel):
    """User-owned MCP approvals for project-scoped and project-enabled plugins."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    schema_version: Literal[1] = 1
    projects: dict[str, dict[str, dict[str, PluginMcpServerApproval]]] = Field(default_factory=dict)


class PendingProjectMarketplace(BaseModel):
    """Project-declared marketplace not yet registered in the user's plugin store."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    name: str
    source_kind: MarketplaceSourceKind
    source: str
    ref: str | None = None
    source_file: str
    requires_confirmation: bool = True


class PendingProjectPlugin(BaseModel):
    """Project-enabled plugin requiring confirmation or installation before activation."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    plugin_id: str
    name: str
    marketplace: str
    marketplace_registered: bool
    marketplace_source_kind: MarketplaceSourceKind | None = None
    marketplace_source: str | None = None
    marketplace_ref: str | None = None
    requires_confirmation: bool = True
    source_file: str


class ProjectLocalMarketplace(BaseModel):
    """Validated in-repo marketplace manifest loaded directly for a trusted project."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    name: str
    source: MarketplaceSourceSpec
    manifest: MarketplaceManifest
    source_file: str


class ProjectPluginStatus(BaseModel):
    """Resolved project-scoped marketplaces, local plugins, pending installs, and overrides."""

    model_config = ConfigDict(frozen=True, extra="forbid")

    project_root: Path | None = None
    trusted: bool = False
    declarations: ProjectPluginDeclarations = Field(default_factory=ProjectPluginDeclarations)
    local_marketplaces: tuple[ProjectLocalMarketplace, ...] = ()
    local_plugins: tuple[ProjectLocalPlugin, ...] = ()
    pending_marketplaces: tuple[PendingProjectMarketplace, ...] = ()
    pending_plugins: tuple[PendingProjectPlugin, ...] = ()
    disabled_plugin_ids: tuple[str, ...] = ()
    enabled_user_plugin_ids: tuple[str, ...] = ()
    diagnostics: tuple[PluginDiagnostic, ...] = ()
