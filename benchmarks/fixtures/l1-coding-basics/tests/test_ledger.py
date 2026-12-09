import unittest

from src.ledger import apply_tiered_discount, compute_invoice_total


class TestLedger(unittest.TestCase):
    def test_gold_discount_and_rounding(self) -> None:
        # 15% of 333 cents = 49.95 -> round-half-up to 50 -> 283 cents
        self.assertEqual(apply_tiered_discount(333, "gold"), 283)
        self.assertEqual(apply_tiered_discount(1000, "silver"), 950)
        self.assertEqual(apply_tiered_discount(1000, "standard"), 1000)

    def test_negative_subtotal_rejected(self) -> None:
        with self.assertRaises(ValueError):
            apply_tiered_discount(-1, "standard")

    def test_unknown_tier_rejected(self) -> None:
        with self.assertRaises(ValueError):
            apply_tiered_discount(100, "platinum")

    def test_invoice_multi_quantity_discount_and_tax(self) -> None:
        items = [
            ("widget", 3, 400),  # 1200
            ("cable", 2, 150),   # 300
        ]
        # Subtotal = 1500; gold (15%) -> 1275; tax 8% (800 bps) -> 102 -> total 1377
        self.assertEqual(compute_invoice_total(items, tax_bps=800, tier="gold"), 1377)

    def test_empty_invoice_is_zero(self) -> None:
        self.assertEqual(compute_invoice_total([], tax_bps=825, tier="gold"), 0)


if __name__ == "__main__":
    unittest.main()
