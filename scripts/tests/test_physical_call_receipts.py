import unittest

from scripts.live_eval.physical_call_receipts import measured_physical_calls, physical_dispatch_matches


class PhysicalCallReceipts(unittest.TestCase):
    def test_compaction_and_internal_retry_are_physical_not_main_loop(self):
        stats = {"model_calls": 1, "compaction_events": 3, "budget_accounting_error": 0,
                 "ledger_used": {"model_calls": 4}}
        self.assertEqual(measured_physical_calls(stats), 4)
        self.assertTrue(physical_dispatch_matches(stats, {"admitted_attempts": 30}, {"admitted_attempts": 34}))
        self.assertFalse(physical_dispatch_matches(stats, {"admitted_attempts": 30}, {"admitted_attempts": 31}))
        stats["ledger_used"]["model_calls"] = 5
        self.assertTrue(physical_dispatch_matches(stats, {"admitted_attempts": 30}, {"admitted_attempts": 35}))

    def test_shared_root_uses_exact_prior_counter(self):
        stats = {"budget_accounting_error": 0, "ledger_used": {"model_calls": 10},
                 "prior_ledger_used": {"model_calls": 8}}
        self.assertEqual(measured_physical_calls(stats), 2)

    def test_missing_or_unreconciled_is_never_a_pass(self):
        for stats in ({}, {"budget_accounting_error": 1, "ledger_used": {"model_calls": 4}},
                      {"budget_accounting_error": 0, "ledger_used": {"model_calls": 1},
                       "prior_ledger_used": {"model_calls": 2}}):
            self.assertFalse(physical_dispatch_matches(stats, {"admitted_attempts": 0}, {"admitted_attempts": 1}))


if __name__ == "__main__":
    unittest.main()
