"""Coordinator report synthesizer combining ingestor and analyzer."""

from __future__ import annotations

from pipeline.analyzer import analyze_tenants
from pipeline.ingestor import ingest_jsonl


def build_anomaly_report(
    lines: list[str],
    alert_error_bps: int = 2000,
) -> dict[str, object]:
    """Build canonical report across ingested records, quarantined lines, and tenant stats."""
    valid, quarantined = ingest_jsonl(lines)
    tenants = analyze_tenants(valid, alert_error_bps=alert_error_bps)
    # BUG: omits total_valid, quarantined_count, and sorted alerting_tenants list
    return {
        "tenants": tenants,
    }
