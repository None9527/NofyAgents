"""Coordinator report assembler combining tokenizer and aggregator."""

from __future__ import annotations

from collab.aggregator import aggregate_events
from collab.tokenizer import parse_events


def build_report(lines: list[str]) -> dict[str, object]:
    """Build canonical report across parsed events and per-service aggregates."""
    events = parse_events(lines)
    services = aggregate_events(events)
    # BUG: omits total_events, total_errors, and unhealthy_services list
    return {
        "services": services,
    }
