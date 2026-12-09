"""CSV transaction batch loader."""

from __future__ import annotations


def load_transactions_csv(text: str) -> list[dict[str, object]]:
    """Parse `tx_id,currency,amount_cents,status,memo` rows skipping blanks and `#` comments."""
    rows: list[dict[str, object]] = []
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        # BUG: naive split breaks quoted commas and escaped double quotes
        parts = line.split(",")
        if len(parts) != 5:
            raise ValueError(f"expected 5 columns, got {len(parts)}")
        tx_id = parts[0].strip()
        currency = parts[1].strip().upper()
        amount_cents = int(parts[2].strip())
        status = parts[3].strip().lower()
        memo = parts[4].strip()
        if not tx_id:
            raise ValueError("tx_id must be non-empty")
        rows.append(
            {
                "tx_id": tx_id,
                "currency": currency,
                "amount_cents": amount_cents,
                "status": status,
                "memo": memo,
            }
        )
    return rows
