import unittest

from src.reconciler import convert_to_usd_cents, reconcile_settlement


class TestReconciler(unittest.TestCase):
    def test_round_half_up_fx_conversion(self) -> None:
        # 500 EUR cents * 10850 / 10000 = 542.5 -> 543
        self.assertEqual(convert_to_usd_cents(500, "EUR"), 543)
        # 75 JPY * 67 / 10000 = 0.5025 -> 1
        self.assertEqual(convert_to_usd_cents(75, "JPY"), 1)
        self.assertEqual(convert_to_usd_cents(200, "GBP"), 253)
        self.assertEqual(convert_to_usd_cents(1000, "usd"), 1000)

    def test_idempotent_dedup_and_signed_discrepancy(self) -> None:
        records = [
            {"tx_id": "TX-1", "currency": "EUR", "amount_cents": 500, "status": "settled"},
            {"tx_id": "TX-1", "currency": "EUR", "amount_cents": 500, "status": "settled"},
            {"tx_id": "TX-2", "currency": "USD", "amount_cents": 1000, "status": "settled"},
            {"tx_id": "TX-3", "currency": "GBP", "amount_cents": 200, "status": "settled"},
            {"tx_id": "TX-4", "currency": "USD", "amount_cents": 999, "status": "pending"},
        ]
        result = reconcile_settlement(records, expected_usd_cents=1700)
        self.assertEqual(result["settled_count"], 3)
        self.assertEqual(result["duplicates_ignored"], 1)
        self.assertEqual(result["actual_usd_cents"], 1796)
        self.assertEqual(result["discrepancy_usd_cents"], 96)
        self.assertFalse(result["balanced"])

        balanced = reconcile_settlement(records, expected_usd_cents=1796)
        self.assertTrue(balanced["balanced"])
        self.assertEqual(balanced["discrepancy_usd_cents"], 0)

    def test_conflicting_duplicate_tx_rejected(self) -> None:
        records = [
            {"tx_id": "TX-DUP", "currency": "USD", "amount_cents": 100, "status": "settled"},
            {"tx_id": "TX-DUP", "currency": "USD", "amount_cents": 200, "status": "settled"},
        ]
        with self.assertRaises(ValueError):
            reconcile_settlement(records, expected_usd_cents=100)


if __name__ == "__main__":
    unittest.main()
