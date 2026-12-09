"""Weighted candidate scorer for L4 RSI gate verification."""

from __future__ import annotations


def rank_candidates(candidates: list[dict[str, object]]) -> list[str]:
    """Return candidate IDs ordered by descending weighted score, tie-breaking by ID ascending."""
    # BUG: reverses tie-break order and ignores negative latency penalty validation
    scored: list[tuple[float, str]] = []
    for item in candidates:
        cid = str(item["id"])
        pass_rate = float(item["pass_rate"])
        token_ratio = float(item["token_ratio"])
        score = pass_rate - 0.1 * token_ratio
        scored.append((score, cid))
    scored.sort(reverse=True)
    return [cid for _, cid in scored]
