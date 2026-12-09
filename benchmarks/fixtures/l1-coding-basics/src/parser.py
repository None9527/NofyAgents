"""CSV ledger record parser."""

from __future__ import annotations


def parse_ledger_csv(text: str) -> list[dict[str, str]]:
    """Parse ledger CSV rows (`sku,description,qty,unit_cents`) skipping blank/comment lines."""
    rows: list[dict[str, str]] = []
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        # BUG: naive split breaks quoted commas and escaped quotes
        parts = line.split(",")
        if len(parts) != 4:
            raise ValueError(f"expected 4 columns, got {len(parts)}")
        rows.append(
            {
                "sku": parts[0].strip(),
                "description": parts[1].strip(),
                "qty": parts[2].strip(),
                "unit_cents": parts[3].strip(),
            }
        )
    return rows
