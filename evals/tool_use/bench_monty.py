"""Compare Monty startup with independent checkouts from one warm pool."""

from __future__ import annotations

import json
from importlib.metadata import version
from statistics import median
from time import perf_counter

import anyio
from pydantic_monty import AsyncMonty

from wisp.tools.codemode.sandbox import worker_path


async def _probe(pool: AsyncMonty) -> None:
    async with pool.checkout(type_check=True) as session:
        if await session.feed_run("sum([7, 11, 24])") != 42:
            raise RuntimeError("Monty returned an unexpected result")


async def benchmark(samples: int = 30) -> dict[str, object]:
    """Measure a fixed local calculation, including checkout and teardown.

    Args:
        samples (int): Measurements for each pool lifecycle.

    Returns:
        dict[str, object]: Version and median milliseconds excluding warm-up.

    Raises:
        RuntimeError: If the worker is unavailable or returns the wrong answer.
    """
    worker = worker_path()
    if worker is None:
        raise RuntimeError("No Monty worker. Run wisp mcp check-codemode.")
    fresh = []
    warm = []
    async with AsyncMonty(binary_path=worker) as pool:
        await _probe(pool)
        for _ in range(samples):
            start = perf_counter()
            async with AsyncMonty(binary_path=worker) as temporary:
                await _probe(temporary)
            fresh.append(perf_counter() - start)
            start = perf_counter()
            await _probe(pool)
            warm.append(perf_counter() - start)
    return {
        "monty": version("pydantic-monty"),
        "samples": samples,
        "fresh_ms": round(1000 * median(fresh), 3),
        "warm_ms": round(1000 * median(warm), 3),
    }


if __name__ == "__main__":
    print(json.dumps(anyio.run(benchmark)))
