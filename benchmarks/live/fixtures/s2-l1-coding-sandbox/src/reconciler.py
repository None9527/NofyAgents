"""Multi-currency integer-cent settlement reconciler."""

from __future__ import annotations

FX_TO_USD_BPS = {
    "USD": 10_000,
    "EUR": 10_850,
    "GBP": 12_650,
    "JPY": 67,
}


def convert_to_usd_cents(amount_cents: int, currency: str) -> int:
    """Convert non-negative integer cents to USD cents using round-half-up."""
    code = currency.strip().upper()
    if code not in FX_TO_USD_BPS:
        raise ValueError(f"unsupported currency: {currency}")
    if amount_cents < 0:
        raise ValueError("amount_cents must be non-negative")
    rate_bps = FX_TO_USD_BPS[code]
    # BUG: truncates instead of round-half-up ((amount_cents * rate_bps + 5_000) // 10_000)
    return (amount_cents * rate_bps) // 10_000


def reconcile_settlement(
    records: list[dict[str, object]],
    expected_usd_cents: int,
) -> dict[str, object]:
    """Sum settled transactions in USD cents with idempotent tx_id dedup and discrepancy check.

    Rules:
    - Only records with status == 'settled' (case-insensitive) contribute to settled totals.
    - Duplicate tx_id with identical (currency, amount_cents, status) is ignored and counted in `duplicates_ignored`.
    - Duplicate tx_id with conflicting fields must raise ValueError.
    - `discrepancy_usd_cents = actual_usd_cents - expected_usd_cents`.
    - `balanced` is True iff `discrepancy_usd_cents == 0`.
    """
    if expected_usd_cents < 0:
        raise ValueError("expected_usd_cents must be non-negative")
    actual_usd = 0
    settled_count = 0
    duplicates_ignored = 0
    # BUG: fails to track seen tx_ids for idempotent deduplication / conflict detection
    for rec in records:
        tx_id = str(rec.get("tx_id", "")).strip()
        if not tx_id:
            raise ValueError("tx_id must be non-empty")
        currency = str(rec.get("currency", "")).strip().upper()
        amount_cents = int(rec["amount_cents"])
        status = str(rec.get("status", "")).strip().lower()
        if status == "settled":
            actual_usd += convert_to_usd_cents(amount_cents, currency)
            settled_count += 1
    # BUG: reversed sign (expected - actual instead of actual - expected)
    discrepancy = expected_usd_cents - actual_usd
    return {
        "settled_count": settled_count,
        "duplicates_ignored": duplicates_ignored,
        "actual_usd_cents": actual_usd,
        "expected_usd_cents": expected_usd_cents,
        "discrepancy_usd_cents": discrepancy,
        "balanced": discrepancy == 0,
    }
