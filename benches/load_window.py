#!/usr/bin/env python3
"""Shared load-window classification for `compare.py` and `serve_bench.py`.

Single source of truth so the two benchmark drivers cannot drift. Labels are
noise bookkeeping only (`idle window` / `high-load reference` / `unknown`), never
regression/improvement claims.

Idle threshold: `load1 <= max(0.3, cpu_count * 0.05)` (much stricter than the old
`0.25 * cpu_count`, under which load1=1.0 on a 4-CPU host counted as "idle").
Classification inspects load1 across the whole measurement window — not just
`load_avg_start` — including `load_avg_end` and every per-runtime
`load_avg_before`/`load_avg_after` sample, so an external load spike mid-run
cannot be labelled `idle window`.

Standard library only.
"""

from __future__ import annotations

from typing import Any

IDLE_MIN_LOAD1 = 0.3
IDLE_PER_CPU_RATIO = 0.05

_WINDOW_LOAD_KEYS = (
    "load_avg_start",
    "load_avg_end",
    "load_avg_before",
    "load_avg_after",
)


def idle_threshold(cpu_count: int | None) -> float:
    if not cpu_count or cpu_count <= 0:
        return IDLE_MIN_LOAD1
    return max(IDLE_MIN_LOAD1, cpu_count * IDLE_PER_CPU_RATIO)


def classify_window(
    load: list[float],
    cpu_count: int | None,
    *extra_loads: list[float],
) -> str:
    """Classify from one or more load-avg triples (only load1, `load[0]`, is used)."""
    if not cpu_count or cpu_count <= 0:
        return "unknown"
    load1_values: list[float] = []
    for sample in (load, *extra_loads):
        if sample:
            load1_values.append(float(sample[0]))
    if not load1_values:
        return "unknown"
    return (
        "high-load reference"
        if max(load1_values) > idle_threshold(cpu_count)
        else "idle window"
    )


def _collect_window_loads(node: Any, out: list[list[float]]) -> None:
    if isinstance(node, dict):
        for key, value in node.items():
            if key in _WINDOW_LOAD_KEYS and isinstance(value, list):
                out.append(value)
            else:
                _collect_window_loads(value, out)
    elif isinstance(node, list):
        for item in node:
            _collect_window_loads(item, out)


def classify_result_window(result: dict[str, Any], cpu_count: int | None) -> str:
    """Classify a benchmark result dict using start/end and all per-point samples."""
    samples: list[list[float]] = []
    _collect_window_loads(result, samples)
    if not samples:
        return "unknown"
    return classify_window(samples[0], cpu_count, *samples[1:])
