import importlib.util
from pathlib import Path
import unittest

ROOT=Path(__file__).resolve().parents[1]
import sys
sys.path.insert(0,str(ROOT))
spec=importlib.util.spec_from_file_location("b53_real_switch",ROOT/"run-b53-real-switch.py")
mod=importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

class RecallOracle(unittest.TestCase):
    def test_history_citation_is_not_stale_current_amount(self):
        self.assertTrue(mod.latest_amount_is_current("**Latest amount:** 1090.50\nFirst source revision 1 amount was 379.25.","1090.50"))
        self.assertTrue(mod.latest_amount_is_current('{"latest_amount":"1090.50","historical_amount":"379.25"}',"1090.50"))
    def test_conflict_or_missing_current_label_rejected(self):
        self.assertFalse(mod.latest_amount_is_current("Latest amount: 379.25. Historical 1090.50.","1090.50"))
        self.assertFalse(mod.latest_amount_is_current("Latest amount: 1090.50; Current amount: 379.25","1090.50"))
        self.assertFalse(mod.latest_amount_is_current("The evidence says 1090.50.","1090.50"))

    def test_null_physical_receipt_view_is_not_a_fake_attempt(self):
        ledger={"operations":{
            "call1":{"reserve":{"model_calls":1},"physical_receipts":[{"request":{"id":"a"}}]},
            "pending":{"reserve":{"model_calls":1},"physical_receipts":None,"dispatched":False,"outcome":None},
            "tool":{"reserve":{"model_calls":0},"physical_receipts":None}
        }}
        receipts,without=mod.flatten_physical_receipts(ledger)
        self.assertEqual(len(receipts),1)
        self.assertEqual([x["operation_id"] for x in without],["pending"])
        self.assertFalse(without[0]["dispatched"])
        with self.assertRaises(ValueError):
            mod.flatten_physical_receipts({"operations":{"x":{"reserve":{"model_calls":1},"physical_receipts":{}}}})
