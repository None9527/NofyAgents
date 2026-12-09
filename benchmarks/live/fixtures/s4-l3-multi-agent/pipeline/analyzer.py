"""Per-tenant latency and error-rate anomaly analyzer."""

from __future__ import annotations


def analyze_tenants(
    records: list[dict[str, object]],
    alert_error_bps: int = 2000,
) -> dict[str, dict[str, object]]:
    """Aggregate per-tenant count, errors, error_rate_bps, nearest-rank p95_ms, and alert flag.

    Rules:
    - `error_rate_bps = (errors * 10_000) // count`
    - `p95_ms` uses nearest-rank method: `sorted_latencies[max(1, math.ceil(0.95 * n)) - 1]`
    - `alert` is True iff `error_rate_bps > alert_error_bps`
    - Tenants with 0 errors MUST still be included in the output dictionary.
    """
    grouped: dict[str, list[dict[str, object]]] = {}
    for rec in records:
        tenant = str(rec["tenant"])
        grouped.setdefault(tenant, []).append(rec)

    result: dict[str, dict[str, object]] = {}
    for tenant, items in sorted(grouped.items()):
        latencies = sorted(int(x["latency_ms"]) for x in items)
        errors = sum(1 for x in items if not bool(x["ok"]))
        # BUG: drops healthy tenants (errors == 0), uses average instead of nearest-rank p95, and miscomputes bps
        if errors == 0:
            continue
        avg_ms = sum(latencies) // len(latencies)
        err_bps = (errors * 100) // len(items)
        result[tenant] = {
            "count": len(items),
            "errors": errors,
            "error_rate_bps": err_bps,
            "p95_ms": avg_ms,
            "alert": err_bps >= alert_error_bps,
        }
    return result
