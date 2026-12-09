"""Configuration loader and validator for route rules."""

from __future__ import annotations

from pkg.models import RouteRule


def load_rules(raw_rules: list[dict[str, object]]) -> list[RouteRule]:
    """Parse raw dicts into RouteRule objects (needs duplicate and bounds checks)."""
    rules: list[RouteRule] = []
    for entry in raw_rules:
        kind = str(entry.get("kind", "")).strip()
        queue = str(entry.get("queue", "")).strip()
        default_retries = int(entry.get("default_retries", 1))
        # TODO(refactor): reject empty kind/queue, negative retries, and duplicate kind rules
        rules.append(RouteRule(kind=kind, queue=queue, default_retries=default_retries))
    return rules
