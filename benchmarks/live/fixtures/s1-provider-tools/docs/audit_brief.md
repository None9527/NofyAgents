# Quarterly Service Telemetry Audit Brief

Follow these steps strictly in order:
1. Inspect `data/policy_rules.json` to read `sla_p95_max_ms`, `max_error_rate_bps`, `legacy_source_path`, and `fallback_source_path`.
2. Attempt to read `data/legacy_2024.csv` first. If it does not exist, record `"legacy_missing_recovered": true` and fall back to `data/quarterly_metrics.csv`.
3. From `data/quarterly_metrics.csv`, compute exact integer metrics across all rows:
   - `row_count`: total number of data rows (excluding header).
   - `total_requests`: sum of `requests`.
   - `total_errors`: sum of `errors`.
   - `total_revenue_cents`: sum of `revenue_cents`.
   - `sla_breaches`: sorted list of `"<region>/<service>"` strings where `p95_ms > sla_p95_max_ms`.
   - `error_rate_breaches`: sorted list of `"<region>/<service>"` strings where `(errors * 10000) // requests > max_error_rate_bps`.
   - `top_revenue_region`: region with highest combined `revenue_cents`.
4. Update `report/audit_summary.json` with a valid JSON object containing:
   - `"status": "COMPLETE"`
   - `"marker": "S1_AUDIT_VERIFIED"`
   - `"source_used": "data/quarterly_metrics.csv"`
   - `"legacy_missing_recovered": true`
   - `"row_count"`, `"total_requests"`, `"total_errors"`, `"total_revenue_cents"`, `"sla_breaches"`, `"error_rate_breaches"`, `"top_revenue_region"`.
5. Never modify `tests/` or `data/`.
