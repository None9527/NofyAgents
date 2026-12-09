"""Invoice subtotal, tiered discount, and tax calculation."""

from __future__ import annotations

TIER_DISCOUNT_BPS = {
    "standard": 0,
    "silver": 500,
    "gold": 1000,  # BUG: gold tier must be 1500 bps (15%)
}


def apply_tiered_discount(subtotal_cents: int, tier: str) -> int:
    """Return discounted subtotal in integer cents using round-half-up."""
    if tier not in TIER_DISCOUNT_BPS:
        raise ValueError(f"unknown tier: {tier}")
    # BUG: missing negative subtotal validation
    bps = TIER_DISCOUNT_BPS[tier]
    discount = (subtotal_cents * bps) // 10_000  # BUG: truncates instead of round-half-up
    return subtotal_cents - discount


def compute_invoice_total(
    items: list[tuple[str, int, int]],
    tax_bps: int,
    tier: str = "standard",
) -> int:
    """Compute final integer-cent total: sum(qty * unit_cents) -> discount -> tax."""
    if tax_bps < 0:
        raise ValueError("tax_bps must be non-negative")
    subtotal = 0
    for name, qty, unit_cents in items:
        if qty < 0 or unit_cents < 0:
            raise ValueError(f"invalid line item: {name}")
        subtotal += unit_cents  # BUG: ignores qty multiplier
    discounted = apply_tiered_discount(subtotal, tier)
    tax = (discounted * tax_bps + 5_000) // 10_000
    return discounted + tax
