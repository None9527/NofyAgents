"""Per-service latency and error aggregator."""

from __future__ import annotations


def aggregate_events(events: list[dict[str, object]]) -> dict[str, dict[str, int]]:
    """Aggregate count, errors, and nearest-rank p95 latency per service."""
    grouped: dict[str, list[dict[str, object]]] = {}
    for ev in events:
        svc = str(ev["service"])
        grouped.setdefault(svc, []).append(ev)

    summary: dict[str, dict[str, int]] = {}
    for svc, items in sorted(grouped.items()):
        latencies = sorted(int(item["latency_ms"]) for item in items)
        errors = sum(1 for item in items if str(item["level"]).upper() == "ERROR")
        # BUG: uses integer average instead of nearest-rank p95 and drops services with 0 errors
        if errors == 0:
            continue
        avg_ms = sum(latencies) // len(latencies)
        summary[svc] = {
            "count": len(items),
            "errors": errors,
            "p95_ms": avg_ms,
        }
    return summary
