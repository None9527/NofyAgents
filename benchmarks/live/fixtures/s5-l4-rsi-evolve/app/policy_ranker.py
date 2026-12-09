"""Composite release candidate health ranker for L4 RSI gate verification."""

from __future__ import annotations


def rank_releases(candidates: list[dict[str, object]]) -> list[str]:
    """Return release_ids ranked by descending composite score, tie-breaking by release_id ascending.

    Composite score formula:
        score = pass_rate * 100.0 - 15.0 * latency_ratio - 10.0 * token_ratio

    Validation rules:
    - `release_id`: non-empty string
    - `pass_rate`: float in [0.0, 1.0]
    - `latency_ratio`: float >= 0.0
    - `token_ratio`: float >= 0.0
    """
    scored: list[tuple[float, str]] = []
    for item in candidates:
        rid = str(item.get("release_id", "")).strip()
        pass_rate = float(item["pass_rate"])
        latency_ratio = float(item["latency_ratio"])
        token_ratio = float(item["token_ratio"])
        # BUG: missing input bounds checks, wrong sign on token_ratio penalty, and reversed tie-break
        score = pass_rate * 100.0 - 15.0 * latency_ratio + 10.0 * token_ratio
        scored.append((score, rid))
    scored.sort(reverse=True)
    return [rid for _, rid in scored]
