"""Tests for the model catalog: parsing, validation, and the user overlay."""

from __future__ import annotations

from pathlib import Path

import pytest
from pydantic import ValidationError
from pytest import CaptureFixture

from wisp.providers.anthropic import DEFAULT_ANTHROPIC_MODEL
from wisp.providers.catalog import (
    CatalogError,
    ModelCatalog,
    ModelCatalogProviderEntry,
    ModelRegistry,
    builtin_catalog,
    effective_catalog,
    user_catalog_path,
)
from wisp.providers.deepseek import DEFAULT_DEEPSEEK_MODEL
from wisp.providers.google import DEFAULT_GOOGLE_MODEL
from wisp.providers.openai import DEFAULT_OPENAI_MODEL
from wisp.providers.openai_codex import DEFAULT_OPENAI_CODEX_MODEL
from wisp.providers.xai import DEFAULT_XAI_MODEL

_MINIMAL_TOML = """
schema_version = 2

[[providers]]
name = "acme"
display_name = "Acme"
default_model = "acme-1"
docs_url = "https://example.com/docs"
models = ["acme-1", "acme-2"]

[providers.context_windows]
acme-1 = 8000
acme-2 = 16000
"""


def _write_overlay(home: Path, text: str) -> Path:
    path = user_catalog_path(home_dir=home)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return path


def test_minimal_catalog_parses() -> None:
    catalog = ModelCatalog.model_validate(
        {
            "schema_version": 2,
            "providers": [
                {
                    "name": "acme",
                    "display_name": "Acme",
                    "default_model": "acme-1",
                    "docs_url": "https://example.com/docs",
                    "models": ["acme-1"],
                }
            ],
        }
    )

    assert catalog.providers[0].name == "acme"
    assert catalog.providers[0].context_windows == {}
    assert catalog.providers[0].auto_compact_token_limits == {}
    assert catalog.providers[0].model_aliases == {}
    assert catalog.providers[0].model_lifecycle == {}
    assert catalog.providers[0].effort_levels == {}


def test_unknown_top_level_key_is_rejected() -> None:
    with pytest.raises(ValidationError):
        ModelCatalog.model_validate(
            {
                "schema_version": 2,
                "providers": [],
                "future_field": "nope",
            }
        )


_ACME_ENTRY = {
    "name": "acme",
    "display_name": "Acme",
    "default_model": "acme-1",
    "docs_url": "https://example.com/docs",
    "models": ["acme-1"],
}


@pytest.mark.parametrize(
    ("overrides", "message"),
    [
        pytest.param({"base_url": "https://example.com"}, None, id="unknown-key"),
        pytest.param({"title_model": "outside"}, "title_model", id="title-outside-provider"),
        pytest.param(
            {"default_model": "acme-missing"},
            "is not present in models",
            id="default-not-in-models",
        ),
        pytest.param(
            {"context_windows": {"acme-2": 1000}}, "unknown model", id="window-unknown-model"
        ),
        pytest.param(
            {"context_windows": {"acme-1": 0}}, "must be positive", id="window-not-positive"
        ),
        pytest.param(
            {"model_aliases": {"acme-latest": "acme-missing"}},
            "model_aliases.*unknown model",
            id="alias-unknown-target",
        ),
        pytest.param(
            {"model_aliases": {"acme-1": "acme-1"}},
            "duplicates a canonical model",
            id="alias-duplicates-model",
        ),
        pytest.param(
            {"model_lifecycle": {"acme-2": "stable"}},
            "model_lifecycle references unknown model",
            id="lifecycle-unknown-model",
        ),
        pytest.param(
            {"effort_levels": {"acme-2": ["low", "high"]}},
            "unknown model",
            id="effort-unknown-model",
        ),
        pytest.param({"effort_levels": {"acme-1": []}}, "must not be empty", id="effort-empty"),
        pytest.param(
            {"effort_levels": {"acme-1": ["low", "low"]}},
            "duplicate entries",
            id="effort-duplicate",
        ),
        pytest.param(
            {"effort_levels": {"acme-1": ["low"]}, "default_effort": {"acme-1": "high"}},
            "not one of the model's effort_levels",
            id="default-effort-unlisted",
        ),
        pytest.param(
            {"default_effort": {"acme-1": "low"}},
            "not one of the model's effort_levels",
            id="default-effort-without-levels",
        ),
        pytest.param({"models": []}, "at least one model", id="no-models"),
    ],
)
def test_rejects_invalid_provider_entries(
    overrides: dict[str, object], message: str | None
) -> None:
    with pytest.raises(ValidationError, match=message):
        ModelCatalogProviderEntry.model_validate({**_ACME_ENTRY, **overrides})


@pytest.mark.parametrize(
    ("context_windows", "limits", "message"),
    [
        ({"acme-1": 1000}, {"acme-2": 800}, "unknown model"),
        ({}, {"acme-1": 800}, "requires a context window"),
        ({"acme-1": 1000}, {"acme-1": 1001}, "must not exceed context window"),
        ({"acme-1": 1000}, {"acme-1": 0}, "must be positive"),
    ],
)
def test_auto_compact_token_limit_is_validated(
    context_windows: dict[str, int],
    limits: dict[str, int],
    message: str,
) -> None:
    with pytest.raises(ValidationError, match=message):
        ModelCatalogProviderEntry.model_validate(
            {
                "name": "acme",
                "display_name": "Acme",
                "default_model": "acme-1",
                "docs_url": "https://example.com/docs",
                "models": ["acme-1"],
                "context_windows": context_windows,
                "auto_compact_token_limits": limits,
            }
        )


def test_duplicate_provider_names_are_rejected() -> None:
    entry = {
        "name": "acme",
        "display_name": "Acme",
        "default_model": "acme-1",
        "docs_url": "https://example.com/docs",
        "models": ["acme-1"],
    }
    with pytest.raises(ValidationError, match="duplicate provider names"):
        ModelCatalog.model_validate({"schema_version": 2, "providers": [entry, entry]})


def test_duplicate_model_ids_across_providers_are_allowed() -> None:
    # Real-world case: openai and openai-codex both accept the same model
    # names against the same underlying backend, reached via different auth.
    # The catalog does not reject this -- ModelRegistry.resolve() handles the
    # resulting ambiguity instead (see test_model_registry.py).
    catalog = ModelCatalog.model_validate(
        {
            "schema_version": 2,
            "providers": [
                {
                    "name": "acme",
                    "display_name": "Acme",
                    "default_model": "shared-1",
                    "docs_url": "https://example.com/docs",
                    "models": ["shared-1"],
                },
                {
                    "name": "acme-alt",
                    "display_name": "Acme Alt",
                    "default_model": "shared-1",
                    "docs_url": "https://example.com/docs",
                    "models": ["shared-1"],
                },
            ],
        }
    )

    assert len(catalog.providers) == 2


def test_effective_catalog_is_builtin_only_when_no_overlay(tmp_path: Path) -> None:
    catalog = effective_catalog(home_dir=tmp_path)

    assert catalog == builtin_catalog()


def test_custom_provider_catalog_exposes_models_and_effort_metadata(tmp_path: Path) -> None:
    _write_overlay(
        tmp_path,
        """
schema_version = 2

[[providers]]
name = "openrouter"
display_name = "OpenRouter"
default_model = "vendor/reasoning-model"
docs_url = "https://openrouter.ai/docs"
models = ["vendor/reasoning-model"]

[providers.effort_levels]
"vendor/reasoning-model" = ["low", "high"]
""",
    )

    registry = ModelRegistry(effective_catalog(home_dir=tmp_path))

    assert registry.list_models(provider="openrouter") == (
        ("openrouter", "vendor/reasoning-model"),
    )
    assert registry.supports_effort("openrouter", "vendor/reasoning-model", "high") is True
    assert registry.supports_effort("openrouter", "vendor/reasoning-model", "medium") is False


def test_builtin_catalog_is_a_complete_checked_in_agent_model_matrix() -> None:
    # This deliberate exact-set assertion makes vendor catalog drift visible in
    # review without making CI depend on credentials or a live vendor endpoint.
    catalog = builtin_catalog()
    providers = {provider.name: provider for provider in catalog.providers}

    assert {name: entry.models for name, entry in providers.items()} == {
        "openai": (
            "gpt-6.3-astra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6-astra",
            "gpt-6.1-sol",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-5.5",
            "gpt-5.5-pro",
            "gpt-5.4",
            "gpt-5.4-mini",
        ),
        "openai-codex": (
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6-astra",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
        ),
        "anthropic": (
            "claude-fable-5-1",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-opus-5",
            "claude-fable-5",
            "claude-sonnet-5",
            "claude-opus-4-8",
            "claude-haiku-4-5",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
        ),
        "deepseek": (
            "deepseek-v4-pro",
            "deepseek-flash",
        ),
        "google": (
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-4-argon",
            "gemini-3.8-flash",
            "gemini-3.6-flash",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
            "gemini-3.1-pro-preview",
            "gemini-3-flash-preview",
        ),
        "xai": (
            "grok-4.7",
            "grok-4.6",
            "grok-4.5",
            "grok-4.3",
            "grok-4.20-0309-reasoning",
            "grok-4.20-0309-non-reasoning",
            "grok-4.20-multi-agent-0309",
            "grok-build-0.1",
        ),
        "fake": ("fake",),
    }
    for entry in providers.values():
        assert set(entry.context_windows) == set(entry.models)
        assert set(entry.model_lifecycle) == set(entry.models)
    assert providers["openai"].model_aliases == {"gpt-5.6": "gpt-5.6-sol"}
    assert providers["openai-codex"].model_aliases == {"gpt-5.6": "gpt-5.6-sol"}
    assert providers["google"].default_model == "gemini-3.6-flash"
    assert providers["google"].model_aliases == {
        "gemini-flash-latest": "gemini-3.8-flash",
        "gemini-3.7-flash": "gemini-3.8-flash",
        "gemini-3.5-flash": "gemini-3.6-flash",
    }
    assert providers["deepseek"].model_aliases == {
        "deepseek-v4-flash": "deepseek-flash",
        "deepseek-v4-flash-vision-exp": "deepseek-flash",
    }
    assert providers["openai"].context_windows["gpt-6.1-sol"] == 1_050_000
    assert providers["openai"].auto_compact_token_limits == {
        "gpt-6.3-astra": 922_000,
        "gpt-6.2-astra": 922_000,
        "gpt-6.2-sol": 922_000,
    }
    assert providers["openai-codex"].context_windows == {
        "gpt-6.3-astra": 272_000,
        "gpt-6.2-sol": 500_000,
        "gpt-6.2-astra": 272_000,
        "gpt-6.1-sol": 500_000,
        "gpt-6-astra": 272_000,
        "gpt-6-sol": 272_000,
        "gpt-6-luna": 272_000,
        "gpt-5.6-sol": 272_000,
        "gpt-5.6-terra": 272_000,
        "gpt-5.6-luna": 272_000,
    }
    assert providers["openai-codex"].auto_compact_token_limits == {
        "gpt-6.3-astra": 244_800,
        "gpt-6.2-sol": 450_000,
        "gpt-6.2-astra": 244_800,
        "gpt-6.1-sol": 475_000,
        "gpt-6-astra": 258_400,
        "gpt-6-sol": 258_400,
        "gpt-6-luna": 258_400,
        "gpt-5.6-sol": 258_400,
        "gpt-5.6-terra": 258_400,
        "gpt-5.6-luna": 258_400,
    }


@pytest.mark.parametrize(
    ("model", "codex_window", "compact_limit", "effective_reserve", "api_limit", "api_reserve"),
    [
        ("gpt-6.3-astra", 272_000, 244_800, 27_200, 922_000, 128_000),
        ("gpt-6.2-sol", 500_000, 450_000, 50_000, 922_000, 128_000),
        ("gpt-6.2-astra", 272_000, 244_800, 27_200, 922_000, 128_000),
        ("gpt-6.1-sol", 500_000, 475_000, 25_000, None, 16_384),
        ("gpt-6-astra", 272_000, 258_400, 16_384, None, 16_384),
        ("gpt-6-luna", 272_000, 258_400, 16_384, None, 16_384),
    ],
)
def test_builtin_openai_surfaces_keep_distinct_context_and_compaction_policy(
    model: str,
    codex_window: int,
    compact_limit: int,
    effective_reserve: int,
    api_limit: int | None,
    api_reserve: int,
) -> None:
    registry = ModelRegistry(builtin_catalog())

    assert registry.context_window("openai", model) == 1_050_000
    assert registry.context_window("openai-codex", model) == codex_window
    assert registry.context_window("openai-codex", "gpt-5.6") == 272_000
    assert registry.auto_compact_token_limit("openai", model) == api_limit
    assert registry.auto_compact_token_limit("openai-codex", model) == compact_limit
    assert registry.auto_compact_token_limit("openai-codex", "gpt-5.6") == 258_400
    assert (
        registry.effective_context_reserve_tokens(
            "openai-codex",
            model,
            reserve_tokens=16_384,
        )
        == effective_reserve
    )
    assert registry.effective_context_reserve_tokens(
        "openai-codex",
        model,
        reserve_tokens=32_000,
    ) == max(32_000, codex_window - compact_limit)
    assert (
        registry.effective_context_reserve_tokens(
            "openai-codex",
            model,
            reserve_tokens=64_000,
        )
        == 64_000
    )
    assert (
        registry.effective_context_reserve_tokens(
            "openai",
            model,
            reserve_tokens=16_384,
        )
        == api_reserve
    )
    assert (
        registry.effective_context_reserve_tokens("openai", model, reserve_tokens=256_000)
        == 256_000
    )


@pytest.mark.parametrize("provider", ["openai", "openai-codex"])
@pytest.mark.parametrize("model", ["gpt-6.3-astra", "gpt-6.2-astra", "gpt-6.2-sol"])
def test_builtin_openai_models_expose_verified_capabilities(provider: str, model: str) -> None:
    registry = ModelRegistry(builtin_catalog())
    entry = next(entry for entry in registry.providers() if entry.name == provider)

    assert registry.knows_model(provider, model)
    assert registry.canonical_model(provider, model) == model
    assert registry.model_lifecycle(provider, model) == "stable"
    assert registry.supports_image_input(provider, model)
    assert entry.effort_levels[model] == ("low", "medium", "high", "xhigh", "max")
    for effort in ("none", "minimal", "ultra", "persistent"):
        assert not registry.supports_effort(provider, model, effort)
    # The upstream Codex client's selected default is not a backend omission default.
    assert model not in entry.default_effort
    assert entry.default_model == "gpt-5.6-sol"


def test_builtin_gemini_4_neon_capabilities() -> None:
    registry = ModelRegistry(builtin_catalog())
    entry = next(entry for entry in registry.providers() if entry.name == "google")
    model = "gemini-4-neon"

    assert registry.canonical_model("google", model) == model
    assert registry.model_lifecycle("google", model) == "stable"
    assert registry.supports_image_input("google", model)
    assert registry.context_window("google", model) == 1_048_576
    assert entry.default_effort[model] == "HIGH"
    # Gemini 4 models take no MINIMAL thinking level.
    assert not registry.supports_effort("google", model, "MINIMAL")
    # Adding a model does not move the provider's default.
    assert entry.default_model == "gemini-3.6-flash"


def test_builtin_catalog_defaults_match_provider_implementations() -> None:
    defaults = {
        "openai": DEFAULT_OPENAI_MODEL,
        "openai-codex": DEFAULT_OPENAI_CODEX_MODEL,
        "anthropic": DEFAULT_ANTHROPIC_MODEL,
        "google": DEFAULT_GOOGLE_MODEL,
        "xai": DEFAULT_XAI_MODEL,
        "deepseek": DEFAULT_DEEPSEEK_MODEL,
    }

    for entry in builtin_catalog().providers:
        if entry.name in defaults:
            assert entry.default_model == defaults[entry.name]


def test_builtin_codex_models_expose_documented_reasoning_effort_levels() -> None:
    catalog = builtin_catalog()
    registry = ModelRegistry(catalog)
    codex = next(entry for entry in catalog.providers if entry.name == "openai-codex")

    all_efforts = ("low", "medium", "high", "xhigh", "max")
    assert codex.effort_levels == {model: all_efforts for model in codex.models}
    assert registry.supports_effort("openai-codex", "gpt-6.1-sol", "max") is True
    assert registry.supports_effort("openai-codex", "gpt-5.6-terra", "max") is True
    assert registry.supports_effort("openai-codex", "gpt-6.1-sol", "ultra") is False


def test_builtin_anthropic_and_google_defaults_expose_documented_effort_levels() -> None:
    registry = ModelRegistry(builtin_catalog())

    assert registry.supports_effort("anthropic", "claude-opus-5-5", "xhigh") is True
    assert registry.supports_effort("anthropic", "claude-haiku-5-5", "max") is True
    assert registry.supports_effort("google", "gemini-4-argon", "LOW") is True
    assert registry.supports_effort("google", "gemini-4-argon", "MINIMAL") is False
    assert registry.supports_effort("google", "gemini-3.6-flash", "MINIMAL") is True
    assert registry.supports_effort("google", "gemini-3.5-flash-lite", "HIGH") is True
    assert registry.supports_effort("google", "gemini-3.1-pro-preview", "MINIMAL") is False
    assert registry.supports_effort("google", "gemini-3.1-pro-preview", "HIGH") is True


@pytest.mark.parametrize(
    ("provider", "model", "levels"),
    [
        ("openai", "gpt-6.1-sol", ("low", "medium", "high", "xhigh", "max")),
        ("openai", "gpt-6-luna", ("none", "low", "medium", "high", "xhigh", "max")),
        ("anthropic", "claude-opus-5-5", ("low", "medium", "high", "xhigh", "max")),
        ("anthropic", "claude-sonnet-5-5", ("low", "medium", "high", "xhigh", "max")),
        ("anthropic", "claude-haiku-5-5", ("low", "medium", "high", "xhigh", "max")),
        # Deliberately provider-specific vocabulary: Google's uppercase tiers and
        # Anthropic's lowercase ones are unrelated strings, not mapped onto a
        # shared tier scheme.
        pytest.param(
            "google", "gemini-4-argon", ("LOW", "MEDIUM", "HIGH"), id="google-uppercase-tiers"
        ),
        ("google", "gemini-4-carbon", ("LOW", "MEDIUM", "HIGH")),
        ("google", "gemini-4-hydrogen", ("LOW", "MEDIUM", "HIGH", "XHIGH")),
        ("google", "gemini-4-neon", ("LOW", "MEDIUM", "HIGH", "XHIGH")),
        ("xai", "grok-4.7", ("low", "medium", "high", "xhigh")),
    ],
)
def test_new_models_expose_only_supported_effort_levels(
    provider: str, model: str, levels: tuple[str, ...]
) -> None:
    entry = next(entry for entry in builtin_catalog().providers if entry.name == provider)

    assert entry.effort_levels[model] == levels


def test_overlay_adds_a_new_provider(tmp_path: Path) -> None:
    _write_overlay(tmp_path, _MINIMAL_TOML)

    catalog = effective_catalog(home_dir=tmp_path)

    names = {provider.name for provider in catalog.providers}
    assert "acme" in names
    assert {"openai", "openai-codex", "fake"} <= names


def test_overlay_replaces_a_matching_provider_wholesale(tmp_path: Path) -> None:
    _write_overlay(
        tmp_path,
        """
        schema_version = 2

        [[providers]]
        name = "fake"
        display_name = "Replaced Fake"
        default_model = "only-model"
        docs_url = "https://example.com"
        models = ["only-model"]
        """,
    )

    catalog = effective_catalog(home_dir=tmp_path)

    fake_entries = [p for p in catalog.providers if p.name == "fake"]
    assert len(fake_entries) == 1
    assert fake_entries[0].display_name == "Replaced Fake"
    assert fake_entries[0].models == ("only-model",)


def test_malformed_overlay_falls_back_to_builtin(
    tmp_path: Path, capsys: CaptureFixture[str]
) -> None:
    _write_overlay(tmp_path, "not valid [[[ toml")

    catalog = effective_catalog(home_dir=tmp_path)

    assert catalog == builtin_catalog()
    assert "invalid catalog file" in capsys.readouterr().err


def test_invalid_overlay_schema_falls_back_to_builtin(
    tmp_path: Path, capsys: CaptureFixture[str]
) -> None:
    _write_overlay(
        tmp_path,
        """
        schema_version = 2

        [[providers]]
        name = "acme"
        display_name = "Acme"
        default_model = "missing"
        docs_url = "https://example.com"
        models = ["acme-1"]
        """,
    )

    catalog = effective_catalog(home_dir=tmp_path)

    assert catalog == builtin_catalog()
    assert "invalid catalog file" in capsys.readouterr().err


def test_user_catalog_path_is_under_wisp_home_dir(tmp_path: Path) -> None:
    path = user_catalog_path(home_dir=tmp_path)

    assert path == tmp_path / ".wisp" / "catalog.toml"


def test_catalog_error_raised_for_malformed_builtin_style_toml() -> None:
    from wisp.providers.catalog import _catalog_from_toml

    with pytest.raises(CatalogError, match="could not parse"):
        _catalog_from_toml("not valid [[[ toml", source="test source")


def test_catalog_rejects_schema_v1() -> None:
    with pytest.raises(ValidationError):
        ModelCatalog.model_validate({"schema_version": 1, "providers": []})
