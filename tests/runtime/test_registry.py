from __future__ import annotations

from collections.abc import Callable
from functools import partial
from pathlib import Path
from threading import Event, get_ident

import anyio
import pytest

import wisp.runtime.extensions as runtime_extensions
from wisp.auth.storage import ApiKeyCredential, JsonAuthStore
from wisp.config.runtime import WispConfig
from wisp.events import AgentStarted
from wisp.openai_compatible import OpenAICompatibleSettings
from wisp.providers.anthropic import AnthropicProvider
from wisp.providers.auth import StoredProviderAuthResolver
from wisp.providers.catalog import ModelRegistry, effective_catalog
from wisp.providers.deepseek import DeepSeekProvider
from wisp.providers.fake import FakeProvider
from wisp.providers.google import GoogleProvider
from wisp.providers.openai import OpenAIProvider
from wisp.providers.openai_codex import OpenAICodexProvider
from wisp.providers.openai_compatible import OpenAICompatibleProvider
from wisp.providers.xai import XAIProvider
from wisp.retry import RetryPolicy
from wisp.rpc.handlers.inspection import rpc_connection_catalog_snapshot
from wisp.rpc.host import build_runtime_for_config
from wisp.runtime import (
    CommandDescriptor,
    CommandRegistry,
    EventBus,
    ExtensionAPI,
    ProviderRegistry,
    ToolExecutionMetadata,
    ToolPromptMetadata,
    ToolRegistry,
    UnknownProviderError,
    UnknownToolError,
    WispRuntime,
)
from wisp.runtime.extensions import activate_builtin_extensions, activate_extensions, build_runtime
from wisp.tools.builtin import ReadTool, builtin_tools
from wisp.tools.search import FindTool, GrepTool
from wisp.tools.search import tools as search_tools_module
from wisp.tools.selection import select_tools
from wisp.tools.shell import BashTool


class _ClosableFakeProvider(FakeProvider):
    def __init__(self, name: str) -> None:
        self.name = name
        self.close_count = 0

    async def aclose(self) -> None:
        self.close_count += 1


class _NamedFakeProvider(FakeProvider):
    """A fake provider that reports a caller-chosen name."""

    def __init__(self, name: str) -> None:
        super().__init__()
        self.name = name


def test_runtime_applies_configured_codex_read_timeout(tmp_path: Path) -> None:
    async def scenario() -> None:
        runtime = await build_runtime_for_config(
            WispConfig(auth_path=tmp_path / "auth.json", codex_read_timeout_seconds=600)
        )
        try:
            provider = runtime.providers.get("openai-codex")
            assert isinstance(provider, OpenAICodexProvider)
            assert provider._http_client().timeout.read == 600
        finally:
            await runtime.aclose()

    anyio.run(scenario)


def test_provider_registry_registers_and_resolves_provider() -> None:
    registry = ProviderRegistry()
    provider = FakeProvider()

    registry.register(provider)

    assert registry.get("fake") is provider
    assert registry.names() == ("fake",)


def test_provider_registry_defers_construction_until_first_use() -> None:
    registry = ProviderRegistry()
    constructed: list[str] = []

    def factory() -> FakeProvider:
        constructed.append("fake")
        return FakeProvider()

    registry.register_factory("fake", factory)

    assert registry.names() == ("fake",)
    assert registry.is_registered("fake") is True
    assert registry.is_registered("missing") is False
    registration = registry.registration_token("fake")
    assert registration is not None
    assert constructed == []

    provider = registry.get("fake")

    assert constructed == ["fake"]
    assert registry.get("fake") is provider
    assert registry.registration_token("fake") is registration


def test_provider_registry_keeps_registration_order_across_construction() -> None:
    """Order must not depend on which providers happen to be constructed.

    A deferred provider moves between the registry's two maps when it is first
    requested, so ordering derived from those maps would shift under the caller.
    """

    registry = ProviderRegistry()
    registry.register_factory("first", lambda: _NamedFakeProvider("first"))
    registry.register(_NamedFakeProvider("second"))
    registry.register_factory("third", lambda: _NamedFakeProvider("third"))

    assert registry.names() == ("first", "second", "third")

    registry.get("third")

    assert registry.names() == ("first", "second", "third")


def test_provider_registry_rejects_a_factory_that_renames_its_provider() -> None:
    registry = ProviderRegistry()
    registry.register_factory("declared", lambda: _NamedFakeProvider("actual"))

    with pytest.raises(ValueError, match="produced provider 'actual'"):
        registry.get("declared")

    # The registration survives, so a corrected factory is still reachable.
    assert registry.names() == ("declared",)


def test_configuration_refresh_adopts_a_candidate_that_never_built_its_provider() -> None:
    """A deferred candidate still owns its configuration.

    Skipping names the candidate has not constructed would silently retain the live
    runtime's stale adapter across a trusted refresh, ignoring the candidate's new
    auth path or retry policy.
    """

    async def scenario() -> None:
        from wisp.runtime.extensions import build_runtime

        live = await build_runtime()
        candidate = await build_runtime()
        # The live runtime has already selected and built a provider; the candidate
        # carries the new configuration but has not constructed anything yet.
        stale = live.providers.get("anthropic")
        assert candidate.providers.constructed().get("anthropic") is None

        adopted = {
            provider.name: provider for provider in live.providers_for_configuration(candidate)
        }

        assert adopted["anthropic"] is not stale

    anyio.run(scenario)


def test_configuration_refresh_adopts_the_authoritative_auth_store(tmp_path: Path) -> None:
    async def scenario() -> None:
        from wisp.runtime.extensions import build_runtime

        startup_auth = tmp_path / "startup-auth.json"
        trusted_auth = tmp_path / "trusted-auth.json"
        live = await build_runtime(auth_path=startup_auth)
        candidate = await build_runtime(auth_path=trusted_auth)

        await live.adopt_provider_configuration(candidate)
        assert live.auth_store is not None
        live.auth_store.set("anthropic", ApiKeyCredential(key="trusted-key"))

        assert live.auth_store.path == trusted_auth
        assert JsonAuthStore(startup_auth).get("anthropic") is None
        assert JsonAuthStore(trusted_auth).get("anthropic") == ApiKeyCredential(key="trusted-key")
        await candidate.aclose()
        await live.aclose()

    anyio.run(scenario)


def test_repeated_configuration_refreshes_keep_adopting_new_credentials() -> None:
    """Adoption must not drop ownership of the provider it just resolved.

    A deferred provider resolved *during* adoption is absent from the candidate's
    instance snapshot. Omitting it there would strip the name from configured
    ownership, so the next refresh would retain a stale adapter and nobody would
    close it.
    """

    async def scenario() -> None:
        from wisp.runtime.extensions import build_runtime

        live = await build_runtime()
        live.providers.get("anthropic")
        await live.adopt_provider_configuration(await build_runtime())
        first = live.providers.get("anthropic")

        second = {
            provider.name: provider
            for provider in live.providers_for_configuration(await build_runtime())
        }

        assert second["anthropic"] is not first

    anyio.run(scenario)


def _register_extension_factory(runtime: WispRuntime, provider: _ClosableFakeProvider) -> None:
    runtime.api.register_provider_factory(provider.name, lambda: provider)


def _register_directly(runtime: WispRuntime, provider: _ClosableFakeProvider) -> None:
    runtime.providers.register(provider)


@pytest.mark.parametrize(
    "register_override",
    [
        # An extension-owned factory must survive without being resolved first.
        pytest.param(_register_extension_factory, id="unresolved-extension-factory"),
        pytest.param(_register_directly, id="direct-registry"),
    ],
)
def test_live_override_survives_configuration_refresh(
    register_override: Callable[[WispRuntime, _ClosableFakeProvider], None],
) -> None:
    async def scenario() -> None:
        from wisp.runtime.extensions import build_runtime

        live = await build_runtime()
        candidate = await build_runtime()
        override = _ClosableFakeProvider("openai")
        register_override(live, override)

        await live.adopt_provider_configuration(candidate)
        await candidate.aclose()

        assert live.providers.get("openai") is override
        await live.aclose()
        assert override.close_count == 0

    anyio.run(scenario)


def test_candidate_extension_override_remains_extension_owned_after_adoption() -> None:
    async def scenario() -> None:
        from wisp.runtime.extensions import build_runtime

        live = await build_runtime()
        candidate = await build_runtime()
        override = _ClosableFakeProvider("openai")
        candidate.providers.register(override)

        await live.adopt_provider_configuration(candidate)
        await candidate.aclose()
        assert live.providers.get("openai") is override

        next_candidate = await build_runtime()
        await live.adopt_provider_configuration(next_candidate)
        await next_candidate.aclose()

        assert live.providers.get("openai") is override
        await live.aclose()
        assert override.close_count == 0

    anyio.run(scenario)


def test_live_only_deferred_provider_remains_owned_across_refreshes() -> None:
    def runtime_with_deferred(name: str, provider: _ClosableFakeProvider) -> WispRuntime:
        registry = ProviderRegistry()
        registry.register_factory(name, lambda: provider)
        tools = ToolRegistry()
        events = EventBus()
        return WispRuntime(
            providers=registry,
            tools=tools,
            events=events,
            api=ExtensionAPI(providers=registry, tools=tools, events=events),
            models=ModelRegistry(effective_catalog()),
        )

    async def scenario() -> None:
        stale = _ClosableFakeProvider("live-only")
        live = runtime_with_deferred("live-only", stale)
        candidate = runtime_with_deferred("candidate-only", _ClosableFakeProvider("candidate-only"))

        await live.adopt_provider_configuration(candidate)
        await candidate.aclose()
        assert live.providers.get("live-only") is stale

        replacement = _ClosableFakeProvider("live-only")
        next_candidate = runtime_with_deferred("live-only", replacement)
        await live.adopt_provider_configuration(next_candidate)
        await next_candidate.aclose()

        assert live.providers.get("live-only") is replacement
        assert stale.close_count == 1
        assert replacement.close_count == 0

        await live.aclose()
        assert replacement.close_count == 1

    anyio.run(scenario)


def test_provider_registry_releases_unretained_replacement_history() -> None:
    registry = ProviderRegistry()
    first = _NamedFakeProvider("rotating")
    second = _NamedFakeProvider("rotating")
    registry.register(first)
    first_token = registry.registration_token("rotating")
    assert first_token is not None

    registry.register(second)

    assert registry.constructed_for_registration(first_token) is None


def test_runtime_closes_late_built_provider_after_extension_replaces_it() -> None:
    async def scenario() -> None:
        registry = ProviderRegistry()
        configured = _ClosableFakeProvider("configured")
        registry.register_factory("configured", lambda: configured)
        tools = ToolRegistry()
        events = EventBus()
        runtime = WispRuntime(
            providers=registry,
            tools=tools,
            events=events,
            api=ExtensionAPI(providers=registry, tools=tools, events=events),
            models=ModelRegistry(effective_catalog()),
        )

        assert runtime.providers.get("configured") is configured
        override = _ClosableFakeProvider("configured")
        runtime.providers.register(override)
        await runtime.aclose()

        assert configured.close_count == 1
        assert override.close_count == 0

    anyio.run(scenario)


def test_runtime_does_not_close_extension_factory_override() -> None:
    async def scenario() -> None:
        registry = ProviderRegistry()
        registry.register_factory("configured", lambda: _NamedFakeProvider("configured"))
        tools = ToolRegistry()
        events = EventBus()
        api = ExtensionAPI(providers=registry, tools=tools, events=events)
        runtime = WispRuntime(
            providers=registry,
            tools=tools,
            events=events,
            api=api,
            models=ModelRegistry(effective_catalog()),
        )
        override = _ClosableFakeProvider("configured")
        api.register_provider_factory("configured", lambda: override)

        assert runtime.providers.get("configured") is override
        await runtime.aclose()

        assert override.close_count == 0

    anyio.run(scenario)


def test_provider_registry_raises_for_unknown_provider() -> None:
    registry = ProviderRegistry()

    with pytest.raises(UnknownProviderError, match="Unknown provider: missing"):
        registry.get("missing")


def test_tool_registry_registers_and_resolves_tool() -> None:
    registry = ToolRegistry()
    tool = ReadTool()

    registry.register(tool)

    assert registry.get("read") is tool
    assert registry.names() == ("read",)
    assert registry.all() == (tool,)


def test_tool_execution_metadata_rejects_non_boolean_parallel_safe() -> None:
    with pytest.raises(TypeError, match="parallel_safe metadata must be a boolean"):
        ToolExecutionMetadata(parallel_safe=1)  # type: ignore[arg-type]


def test_tool_prompt_metadata_rejects_non_string_guidance() -> None:
    with pytest.raises(TypeError, match="snippet must be a string"):
        ToolPromptMetadata(prompt_snippet=object())  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="guidelines must be strings"):
        ToolPromptMetadata(guidelines=(object(),))  # type: ignore[arg-type]


def test_tool_registry_returns_provider_tool_specs() -> None:
    registry = ToolRegistry()
    tool = ReadTool()

    registry.register(tool)

    assert registry.specs()[0].name == "read"
    assert registry.specs()[0].description == tool.description
    assert registry.specs()[0].input_schema == tool.input_schema


def test_tool_registry_keeps_prompt_metadata_separate_from_provider_specs() -> None:
    registry = ToolRegistry()
    tool = ReadTool()
    prompt = ToolPromptMetadata(
        prompt_snippet="Read only the relevant section.",
        guidelines=("Prefer dedicated tools.",),
    )

    registry.register(tool, prompt=prompt)

    assert registry.prompt_metadata(("read",)) == (prompt,)
    assert registry.prompt_metadata(("missing",)) == ()
    assert registry.specs()[0].description == tool.description
    assert not hasattr(registry.specs()[0], "prompt_snippet")


def test_tool_registry_replacement_clears_stale_metadata() -> None:
    registry = ToolRegistry()
    registry.register(
        ReadTool(),
        execution=ToolExecutionMetadata(parallel_safe=True),
        prompt=ToolPromptMetadata(prompt_snippet="Old guidance."),
    )

    registry.register(ReadTool())

    assert registry.execution_metadata_for("read") == ToolExecutionMetadata()
    assert registry.prompt_metadata(("read",)) == ()


def test_tool_selection_preserves_metadata_only_for_selected_tools() -> None:
    registry = ToolRegistry()
    read_execution = ToolExecutionMetadata(parallel_safe=True)
    read_prompt = ToolPromptMetadata(prompt_snippet="Read narrowly.")
    bash_prompt = ToolPromptMetadata(prompt_snippet="Check command status.")
    registry.register(ReadTool(), execution=read_execution, prompt=read_prompt)
    registry.register(BashTool(), prompt=bash_prompt)

    filtered = select_tools(registry, allow_read_tools=True)

    assert filtered.names() == ("read",)
    assert filtered.execution_metadata_for("read") is read_execution
    assert filtered.execution_metadata_for("bash") == ToolExecutionMetadata()
    assert filtered.prompt_metadata(("read", "bash")) == (read_prompt,)


@pytest.mark.parametrize(
    ("select", "expected"),
    [
        (partial(select_tools, allowed_tools=("bash",)), ("bash", "read_output")),
        (partial(select_tools, allow_read_tools=True), ("read",)),
        (partial(select_tools, allowed_tools=("read_output",)), ("read_output",)),
        (partial(select_tools, all_tools=True), ("read", "bash", "read_output")),
    ],
    ids=["bash-brings-read-output", "read-only-without-bash", "named", "all"],
)
def test_read_output_is_exposed_with_bash_unless_named(
    select: Callable[[ToolRegistry], ToolRegistry], expected: tuple[str, ...]
) -> None:
    registry = ToolRegistry()
    for tool in builtin_tools():
        if tool.name in {"read", "bash", "read_output"}:
            registry.register(tool)

    assert select(registry).names() == expected


def test_tool_selection_ignores_unknown_names_from_failed_startup_extension() -> None:
    registry = ToolRegistry()
    registry.register(ReadTool())

    filtered = select_tools(
        registry,
        allowed_tools=("mcp__broken__search",),
        ignored_unknown_prefixes=("mcp__broken__",),
    )

    assert filtered.names() == ()


def test_tool_registry_raises_for_unknown_tool() -> None:
    registry = ToolRegistry()

    with pytest.raises(UnknownToolError, match="Unknown tool: missing"):
        registry.get("missing")


def test_extension_api_registers_provider_and_tool() -> None:
    providers = ProviderRegistry()
    tools = ToolRegistry()
    commands = CommandRegistry()
    event_bus = EventBus()
    api = ExtensionAPI(providers=providers, tools=tools, commands=commands, events=event_bus)

    api.register_provider(FakeProvider())
    prompt = ToolPromptMetadata(prompt_snippet="Read narrowly.")
    api.register_tool(ReadTool(), prompt=prompt)
    api.register_command(
        CommandDescriptor(
            name="help",
            title="Help",
            description="Show help",
        )
    )

    assert providers.names() == ("fake",)
    assert tools.names() == ("read",)
    assert tools.prompt_metadata(("read",)) == (prompt,)
    assert commands.names() == ("help",)


def test_activate_extensions_runs_extension_factories() -> None:
    async def run() -> tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]:
        providers = ProviderRegistry()
        tools = ToolRegistry()
        commands = CommandRegistry()
        event_bus = EventBus()
        api = ExtensionAPI(providers=providers, tools=tools, commands=commands, events=event_bus)

        def extension(api: ExtensionAPI) -> None:
            api.register_provider(FakeProvider())
            api.register_tool(ReadTool())
            api.register_command(
                CommandDescriptor(
                    name="help",
                    title="Help",
                    description="Show help",
                )
            )

        await activate_extensions(api, [extension])
        return providers.names(), tools.names(), commands.names()

    assert anyio.run(run) == (("fake",), ("read",), ("help",))


def test_build_runtime_cancel_abandons_catalog_loading(monkeypatch: pytest.MonkeyPatch) -> None:
    started = Event()
    release = Event()
    original_effective_catalog = runtime_extensions.effective_catalog

    def blocked_effective_catalog() -> object:
        started.set()
        release.wait(timeout=5)
        return original_effective_catalog(home_dir=Path("/nonexistent-test-home"))

    monkeypatch.setattr(runtime_extensions, "effective_catalog", blocked_effective_catalog)

    async def scenario() -> None:
        cancel_scope = anyio.CancelScope()
        cancelled = anyio.Event()

        async def build() -> None:
            with cancel_scope:
                try:
                    await build_runtime()
                except anyio.get_cancelled_exc_class():
                    cancelled.set()
                    raise
            if cancel_scope.cancel_called:
                cancelled.set()

        try:
            async with anyio.create_task_group() as task_group:
                task_group.start_soon(build)
                with anyio.fail_after(1):
                    while not started.is_set():
                        await anyio.sleep(0.01)
                cancel_scope.cancel()
                with anyio.fail_after(1):
                    await cancelled.wait()
        finally:
            release.set()

    anyio.run(scenario)


def test_build_runtime_activates_builtin_providers_tools_and_commands() -> None:
    async def run() -> tuple[tuple[str, ...], tuple[str, ...], tuple[str, ...]]:
        runtime = await build_runtime()
        return runtime.providers.names(), runtime.tools.names(), runtime.commands.names()

    assert anyio.run(run) == (
        ("fake", "openai", "xai", "deepseek", "openai-codex", "anthropic", "google"),
        (
            "read",
            "write",
            "edit",
            "bash",
            "grep",
            "find",
            "ls",
            "read_output",
            "skill",
            "list_mcp_servers",
            "propose_mcp_server",
            "propose_mcp_server_change",
        ),
        (
            "help",
            "init",
            "queue",
            "compact",
            "context",
            "search",
            "history",
            "update",
            "skills",
            "codemode",
            "mcp",
            "permissions",
            "plan",
            "plugin",
            "reload",
            "subagents",
            "build",
            "model",
            "new",
            "resume",
            "name",
            "past-sessions",
            "clone",
            "tree",
            "unrevert",
            "cd",
            "ps",
            "kill",
            "diff",
            "provider",
            "auth",
            "connect",
            "disconnect",
            "quit",
        ),
    )


def test_build_runtime_offloads_catalog_loading(monkeypatch: pytest.MonkeyPatch) -> None:
    main_thread = get_ident()
    catalog_threads: list[int] = []
    original_effective_catalog = runtime_extensions.effective_catalog

    def effective_catalog_in_worker() -> object:
        catalog_threads.append(get_ident())
        return original_effective_catalog(home_dir=Path("/nonexistent-test-home"))

    monkeypatch.setattr(runtime_extensions, "effective_catalog", effective_catalog_in_worker)

    async def scenario() -> None:
        runtime = await build_runtime()
        await runtime.aclose()

    anyio.run(scenario)

    assert catalog_threads and all(thread_id != main_thread for thread_id in catalog_threads)


def test_build_runtime_wires_process_tools_to_runtime_supervisor_and_closes_it() -> None:
    async def run() -> None:
        runtime = await build_runtime()
        bash = runtime.tools.get("bash")
        grep = runtime.tools.get("grep")
        find = runtime.tools.get("find")

        assert isinstance(bash, BashTool)
        assert isinstance(grep, GrepTool)
        assert isinstance(find, FindTool)
        assert bash._process_supervisor is runtime.process_supervisor  # noqa: SLF001

        await runtime.aclose()
        await runtime.aclose()
        with pytest.raises(RuntimeError, match="ProcessSupervisor is closed"):
            await runtime.process_supervisor.start("true", cwd=Path.cwd(), timeout=1)

    anyio.run(run)


@pytest.mark.parametrize("native_walk", [False, True])
def test_search_tools_parallel_with_native_walk(
    monkeypatch: pytest.MonkeyPatch, native_walk: bool
) -> None:
    monkeypatch.setattr(search_tools_module, "_NATIVE_WALK", object() if native_walk else None)

    async def run() -> ToolRegistry:
        tools = ToolRegistry()
        await activate_builtin_extensions(
            ExtensionAPI(providers=ProviderRegistry(), tools=tools, events=EventBus())
        )
        return tools

    tools = anyio.run(run)

    for name in ("find", "grep"):
        assert tools.execution_metadata_for(name).parallel_safe is native_walk


def test_direct_runtime_construction_uses_extension_api_command_registry() -> None:
    async def run() -> tuple[str, ...]:
        template = await build_runtime()
        providers = ProviderRegistry()
        tools = ToolRegistry()
        events = EventBus()
        api = ExtensionAPI(providers=providers, tools=tools, events=events)
        runtime = WispRuntime(
            providers=providers,
            tools=tools,
            events=events,
            api=api,
            models=template.models,
        )

        api.register_command(
            CommandDescriptor(
                name="help",
                title="Help",
                description="Show help",
            )
        )
        return runtime.commands.names()

    assert anyio.run(run) == ("help",)


def test_direct_runtime_activation_wires_process_tools_to_runtime_supervisor(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(search_tools_module, "_NATIVE_WALK", None)

    async def run() -> None:
        providers = ProviderRegistry()
        tools = ToolRegistry()
        events = EventBus()
        api = ExtensionAPI(providers=providers, tools=tools, events=events)
        runtime = WispRuntime(
            providers=providers,
            tools=tools,
            events=events,
            api=api,
            models=ModelRegistry(effective_catalog()),
        )

        await activate_builtin_extensions(runtime.api)
        bash = runtime.tools.get("bash")
        grep = runtime.tools.get("grep")
        find = runtime.tools.get("find")

        assert isinstance(bash, BashTool)
        assert isinstance(grep, GrepTool)
        assert isinstance(find, FindTool)
        assert bash._process_supervisor is runtime.process_supervisor  # noqa: SLF001
        for parallel_name in ("ls", "read", "skill"):
            assert runtime.tools.execution_metadata_for(parallel_name).parallel_safe
        for sequential_name in ("bash", "edit", "write", "find", "grep"):
            assert not runtime.tools.execution_metadata_for(sequential_name).parallel_safe

        await runtime.aclose()
        with pytest.raises(RuntimeError, match="ProcessSupervisor is closed"):
            await runtime.process_supervisor.start("true", cwd=Path.cwd(), timeout=1)

    anyio.run(run)


def test_build_runtime_registers_configured_openai_compatible_provider(tmp_path: Path) -> None:
    ca_bundle = tmp_path / "openrouter-ca.pem"
    ca_bundle.write_text("test CA", encoding="utf-8")
    settings = OpenAICompatibleSettings(
        provider_name="openrouter",
        base_url="https://openrouter.ai/api/v1",
        default_model="openai/gpt-5",
        ca_bundle=ca_bundle,
    )

    async def run() -> None:
        runtime = await build_runtime(openai_compatible=settings)
        try:
            assert runtime.providers.is_deferred("openrouter")
            connection_catalog = rpc_connection_catalog_snapshot(runtime)
            assert "openrouter" in {provider.id for provider in connection_catalog.providers}
            assert "openai-compatible" not in {
                provider.id for provider in connection_catalog.providers
            }
            assert runtime.providers.is_deferred("openrouter")

            provider = runtime.providers.get("openrouter")
            assert isinstance(provider, OpenAICompatibleProvider)
            assert provider.name == "openrouter"
            assert provider.default_model == "openai/gpt-5"
            assert provider._base_url == "https://openrouter.ai/api/v1"  # noqa: SLF001
            assert provider._ca_bundle == str(ca_bundle)  # noqa: SLF001
            with pytest.raises(UnknownProviderError):
                runtime.providers.get("openai-compatible")
        finally:
            await runtime.aclose()

    anyio.run(run)


def test_build_runtime_omits_keyless_openai_compatible_provider_from_connection_catalog(
    tmp_path: Path,
) -> None:
    settings = OpenAICompatibleSettings(
        provider_name="local-models",
        base_url="http://localhost:11434/v1",
        default_model="local-model",
        requires_api_key=False,
    )

    async def run() -> None:
        runtime = await build_runtime(
            auth_path=tmp_path / "auth.json",
            openai_compatible=settings,
        )
        try:
            assert runtime.providers.is_deferred("local-models")
            assert runtime.openai_compatible_provider == "local-models"
            assert runtime.openai_compatible_requires_api_key is False
            connection_catalog = rpc_connection_catalog_snapshot(runtime)
            assert "local-models" not in {provider.id for provider in connection_catalog.providers}
            assert runtime.providers.is_deferred("local-models")
        finally:
            await runtime.aclose()

    anyio.run(run)


def test_configuration_refresh_removes_unconfigured_openai_compatible_provider(
    tmp_path: Path,
) -> None:
    settings = OpenAICompatibleSettings(
        base_url="https://example.test/v1",
        default_model="custom-model",
    )

    async def run() -> None:
        live = await build_runtime(
            auth_path=tmp_path / "live-auth.json",
            openai_compatible=settings,
        )
        candidate = await build_runtime(auth_path=tmp_path / "candidate-auth.json")
        try:
            assert live.openai_compatible_provider == "openai-compatible"
            assert live.providers.is_deferred("openai-compatible")

            await live.adopt_provider_configuration(candidate)

            assert live.openai_compatible_provider is None
            assert not live.providers.is_registered("openai-compatible")
            assert "openai-compatible" not in {
                provider.id for provider in rpc_connection_catalog_snapshot(live).providers
            }
        finally:
            await candidate.aclose()
            await live.aclose()

    anyio.run(run)


def test_configuration_refresh_adopts_keyless_openai_compatible_auth_policy(
    tmp_path: Path,
) -> None:
    authenticated = OpenAICompatibleSettings(
        provider_name="local-models",
        base_url="http://localhost:11434/v1",
        default_model="local-model",
    )
    keyless = authenticated.model_copy(update={"requires_api_key": False})

    async def run() -> None:
        live = await build_runtime(
            auth_path=tmp_path / "live-auth.json",
            openai_compatible=authenticated,
        )
        candidate = await build_runtime(
            auth_path=tmp_path / "candidate-auth.json",
            openai_compatible=keyless,
        )
        try:
            assert "local-models" in {
                provider.id for provider in rpc_connection_catalog_snapshot(live).providers
            }

            await live.adopt_provider_configuration(candidate)

            assert live.openai_compatible_requires_api_key is False
            assert "local-models" not in {
                provider.id for provider in rpc_connection_catalog_snapshot(live).providers
            }
        finally:
            await candidate.aclose()
            await live.aclose()

    anyio.run(run)


def test_build_runtime_passes_retry_policy_to_builtin_providers() -> None:
    policy = RetryPolicy(max_retries=1, base_delay_seconds=1, max_delay_seconds=2)

    async def run() -> RetryPolicy:
        runtime = await build_runtime(retry_policy=policy)
        provider = runtime.providers.get("openai")
        assert isinstance(provider, OpenAIProvider)
        return provider._retry_policy  # noqa: SLF001

    assert anyio.run(run) == policy


def test_build_runtime_passes_stored_auth_resolver_to_builtin_providers(
    tmp_path: Path,
) -> None:
    auth_path = tmp_path / "auth.json"

    async def run() -> None:
        runtime = await build_runtime(auth_path=auth_path)
        providers = (
            (runtime.providers.get("openai"), OpenAIProvider),
            (runtime.providers.get("openai-codex"), OpenAICodexProvider),
            (runtime.providers.get("xai"), XAIProvider),
            (runtime.providers.get("deepseek"), DeepSeekProvider),
            (runtime.providers.get("anthropic"), AnthropicProvider),
            (runtime.providers.get("google"), GoogleProvider),
        )
        resolvers = []
        for provider, provider_type in providers:
            assert isinstance(provider, provider_type)
            resolver = provider._auth_resolver  # noqa: SLF001
            assert isinstance(resolver, StoredProviderAuthResolver)
            assert isinstance(resolver.store, JsonAuthStore)
            assert resolver.store.path == auth_path
            resolvers.append(resolver)
        assert all(resolver is resolvers[0] for resolver in resolvers[1:])
        await runtime.aclose()

    anyio.run(run)


def test_direct_runtime_construction_captures_configured_providers() -> None:
    async def run() -> None:
        template = await build_runtime()
        current_providers = ProviderRegistry()
        current_provider = FakeProvider()
        current_providers.register(current_provider)
        current_tools = ToolRegistry()
        current_events = EventBus()
        current = WispRuntime(
            providers=current_providers,
            tools=current_tools,
            events=current_events,
            api=ExtensionAPI(
                providers=current_providers,
                tools=current_tools,
                events=current_events,
            ),
            models=template.models,
        )
        candidate_providers = ProviderRegistry()
        candidate_provider = FakeProvider()
        candidate_providers.register(candidate_provider)
        candidate_tools = ToolRegistry()
        candidate_events = EventBus()
        candidate = WispRuntime(
            providers=candidate_providers,
            tools=candidate_tools,
            events=candidate_events,
            api=ExtensionAPI(
                providers=candidate_providers,
                tools=candidate_tools,
                events=candidate_events,
            ),
            models=template.models,
        )

        await current.adopt_provider_configuration(candidate)

        assert current.providers.get("fake") is candidate_provider

    anyio.run(run)


def test_provider_adoption_tracks_retained_and_transferred_ownership() -> None:
    def runtime_with(*providers: _ClosableFakeProvider) -> WispRuntime:
        registry = ProviderRegistry()
        registry.replace_all(providers)
        tools = ToolRegistry()
        events = EventBus()
        return WispRuntime(
            providers=registry,
            tools=tools,
            events=events,
            api=ExtensionAPI(providers=registry, tools=tools, events=events),
            models=ModelRegistry(effective_catalog()),
        )

    async def run() -> None:
        retained = _ClosableFakeProvider("retained")
        displaced = _ClosableFakeProvider("replaced")
        replacement = _ClosableFakeProvider("replaced")
        added = _ClosableFakeProvider("added")
        shadowed = _ClosableFakeProvider("shadowed")
        extension_override = _ClosableFakeProvider("shadowed")
        masked_candidate = _ClosableFakeProvider("shadowed")
        current = runtime_with(retained, displaced, shadowed)
        current.providers.register(extension_override)
        candidate = runtime_with(replacement, added, masked_candidate)

        await current.adopt_provider_configuration(candidate)

        assert current.providers.get("retained") is retained
        assert current.providers.get("replaced") is replacement
        assert current.providers.get("added") is added
        assert current.providers.get("shadowed") is extension_override
        assert retained.close_count == 0
        assert displaced.close_count == 1
        assert replacement.close_count == 0
        assert added.close_count == 0
        assert shadowed.close_count == 1
        assert extension_override.close_count == 0
        assert masked_candidate.close_count == 0

        await candidate.aclose()
        assert replacement.close_count == 0
        assert added.close_count == 0
        assert masked_candidate.close_count == 1

        await current.aclose()
        assert retained.close_count == 1
        assert displaced.close_count == 1
        assert replacement.close_count == 1
        assert added.close_count == 1
        assert shadowed.close_count == 1
        assert extension_override.close_count == 0
        assert masked_candidate.close_count == 1

    anyio.run(run)


def test_event_bus_emits_to_named_and_wildcard_handlers() -> None:
    seen: list[str] = []

    async def run() -> None:
        event_bus = EventBus()
        event_bus.on("agent.started", lambda event: seen.append(f"named:{event.type}"))
        event_bus.on("*", lambda event: seen.append(f"wildcard:{event.type}"))

        await event_bus.emit(AgentStarted(session_id="test-session"))

    anyio.run(run)

    assert seen == ["named:agent.started", "wildcard:agent.started"]


def test_tool_registry_unregister_keeps_order_and_drops_metadata() -> None:
    registry = ToolRegistry()
    for tool in (ReadTool(), FindTool(), GrepTool()):
        registry.register(
            tool,
            execution=ToolExecutionMetadata(parallel_safe=True),
            prompt=ToolPromptMetadata(prompt_snippet=tool.name),
        )

    registry.unregister(("find", "missing"))

    assert registry.names() == ("read", "grep")
    assert registry.execution_metadata_for("find") == ToolExecutionMetadata()
    assert registry.prompt_metadata_for("find") is None
    registry.register(FindTool())
    assert registry.names() == ("read", "grep", "find")
