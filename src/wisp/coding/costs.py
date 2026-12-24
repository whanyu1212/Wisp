"""Exact list-price accounting for provider usage snapshots."""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from decimal import Decimal

from wisp.events import (
    BillableTokenUsage,
    SessionCostSummary,
    TokenUsage,
    UsageCost,
    UsageCostRates,
)
from wisp.providers.catalog import ModelPricing, ModelRegistry

_MILLION = Decimal(1_000_000)


class CostEstimator:
    """Resolve current catalog rates and snapshot a cost for one completed request."""

    def __init__(self, models: ModelRegistry | None) -> None:
        self._models = models

    def __call__(
        self,
        provider: str,
        requested_model: str | None,
        response_model: str | None,
        usage: TokenUsage,
    ) -> UsageCost:
        selected_model = response_model or requested_model
        billable = billable_usage(provider, usage)
        canonical = (
            self._models.canonical_model(provider, selected_model)
            if self._models is not None and selected_model is not None
            else None
        )
        if billable is None:
            return UsageCost(
                provider=provider,
                requested_model=requested_model,
                model=canonical or selected_model,
                unavailable_reason="usage_incomplete",
            )
        if self._models is None or selected_model is None:
            return UsageCost(
                provider=provider,
                requested_model=requested_model,
                model=canonical or selected_model,
                billable=billable,
                unavailable_reason="pricing_unavailable",
            )
        priced = self._models.pricing(
            provider,
            selected_model,
            input_tokens=usage.input_tokens,
        )
        if priced is None:
            return UsageCost(
                provider=provider,
                requested_model=requested_model,
                model=canonical or selected_model,
                billable=billable,
                unavailable_reason="pricing_unavailable",
            )
        canonical_model, pricing = priced
        rates = _rates_from_pricing(pricing)
        estimated = _calculate_cost(billable, rates)
        if estimated is None:
            return UsageCost(
                provider=provider,
                requested_model=requested_model,
                model=canonical_model,
                billable=billable,
                rates=rates,
                unavailable_reason="pricing_unavailable",
            )
        return UsageCost(
            provider=provider,
            requested_model=requested_model,
            model=canonical_model,
            billable=billable,
            rates=rates,
            estimated_usd=estimated,
        )


@dataclass(slots=True)
class SessionCostTotals:
    """Running list-price totals in persisted request order."""

    known_usd: Decimal = Decimal()
    priced: int = 0
    unpriced: int = 0
    searched: bool = False

    def add(self, cost: UsageCost | None) -> None:
        if cost is None or cost.estimated_usd is None:
            self.unpriced += 1
            return
        self.known_usd += cost.estimated_usd
        self.priced += 1
        if cost.web_searches:
            self.searched = True

    def summary(self) -> SessionCostSummary:
        # Search fees are not priced, so a total with searches is a lower bound.
        return SessionCostSummary(
            known_usd=self.known_usd,
            complete=self.unpriced == 0 and not self.searched,
            priced_record_count=self.priced,
            unpriced_record_count=self.unpriced,
        )


def aggregate_session_cost(costs: Sequence[UsageCost | None]) -> SessionCostSummary:
    """Aggregate persisted request snapshots without repricing historical entries."""

    totals = SessionCostTotals()
    for cost in costs:
        totals.add(cost)
    return totals.summary()


def format_cost_summary(cost: SessionCostSummary | None) -> str:
    """Format a compact human-readable cumulative estimate."""

    if cost is None or (cost.priced_record_count == 0 and cost.unpriced_record_count == 0):
        return ""
    if cost.priced_record_count == 0:
        return "cost unknown"
    amount = format_usd(cost.known_usd)
    return f"cost {amount}" if cost.complete else f"cost ≥{amount}"


def format_usage_cost(cost: UsageCost | None) -> str:
    """Format one request's estimated list price for human-facing renderers."""

    if cost is None or cost.estimated_usd is None:
        return "cost unknown"
    if cost.web_searches:
        return f"cost ≥{format_usd(cost.estimated_usd)}"
    return f"cost {format_usd(cost.estimated_usd)}"


def format_usd(amount: Decimal) -> str:
    """Round only for presentation while preserving meaningful small estimates."""

    if amount == 0:
        return "$0.00"
    if amount < Decimal("0.0001"):
        return "<$0.0001"
    if amount < Decimal("0.01"):
        return f"${amount:.4f}"
    if amount < Decimal("1"):
        return f"${amount:.3f}"
    return f"${amount:.2f}"


def billable_input_tokens(provider: str, usage: TokenUsage) -> int | None:
    """Exclude input tokens reported in separate billable cache buckets.

    Args:
        provider (str): Provider whose reporting convention applies.
        usage (TokenUsage): Raw usage for one request.

    Returns:
        int | None: Ordinary input tokens, or None for unknown or inconsistent usage.
    """
    cache_read = usage.cache_read_input_tokens or 0
    cache_write = usage.cache_write_input_tokens or 0
    if provider in {"deepseek", "openai", "openai-codex", "xai"}:
        if cache_read + cache_write > usage.input_tokens:
            return None
        return usage.input_tokens - cache_read - cache_write
    if provider == "google":
        if cache_read > usage.input_tokens:
            return None
        return usage.input_tokens - cache_read
    if provider == "anthropic":
        return usage.input_tokens
    return None


def billable_usage(provider: str, usage: TokenUsage) -> BillableTokenUsage | None:
    """Normalize provider-specific token counters into disjoint billable buckets."""
    input_tokens = billable_input_tokens(provider, usage)
    if input_tokens is None:
        return None
    output_tokens = usage.output_tokens
    if provider == "google":
        output_tokens += usage.reasoning_output_tokens or 0
    return BillableTokenUsage(
        input_tokens=input_tokens,
        cache_read_input_tokens=usage.cache_read_input_tokens or 0,
        cache_write_input_tokens=usage.cache_write_input_tokens or 0,
        output_tokens=output_tokens,
    )


def _rates_from_pricing(pricing: ModelPricing) -> UsageCostRates:
    return UsageCostRates(
        input_usd_per_million=pricing.input_usd_per_million,
        output_usd_per_million=pricing.output_usd_per_million,
        cache_read_usd_per_million=pricing.cache_read_usd_per_million,
        cache_write_usd_per_million=pricing.cache_write_usd_per_million,
    )


def _calculate_cost(billable: BillableTokenUsage, rates: UsageCostRates) -> Decimal | None:
    components = (
        (billable.input_tokens, rates.input_usd_per_million),
        (billable.cache_read_input_tokens, rates.cache_read_usd_per_million),
        (billable.cache_write_input_tokens, rates.cache_write_usd_per_million),
        (billable.output_tokens, rates.output_usd_per_million),
    )
    if any(tokens > 0 and rate is None for tokens, rate in components):
        return None
    return sum(
        (Decimal(tokens) * rate / _MILLION for tokens, rate in components if rate is not None),
        Decimal(),
    )


__all__ = ["CostEstimator", "aggregate_session_cost", "format_cost_summary", "format_usage_cost"]
