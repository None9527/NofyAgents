import unittest
from scripts.live_eval.context_quality import *
import json

class ContextQuality(unittest.TestCase):
    def test_factorial_same_authoritative_reveal_schedule(self):
        rows=cases()
        self.assertEqual(len(rows),12)
        self.assertEqual(len({c["id"] for c in rows}),12)
        for case in rows:
            self.assertEqual(case["turn_count"],100)
            for evidence in EVIDENCE:
                self.assertEqual(len(turn_input(case,evidence.reveal)["evidence"]),1)
            self.assertEqual([i for i in range(100) if turn_input(case,i)["evidence"]],[5,15,60,65])
        for item in EVIDENCE:
            first=json.loads(render(item,"organized"))
            lines=render(item,"fragmented").splitlines()
            second=json.loads(lines[0]); facts={}
            for line in lines[1:]:facts.update(json.loads(line))
            second["facts"]=facts
            self.assertEqual(first,second)

    def test_extract_recap_no_future_and_bounded(self):
        for case in cases():
            first=extractive_recap(case,CUTS[0],1800)
            second=extractive_recap(case,CUTS[1],1800)
            self.assertNotIn("schema-r2",first)
            self.assertNotIn("rows-r2",first)
            self.assertIn("schema-r2",second)
            self.assertLessEqual(len(second),1800)
            self.assertEqual(extractive_recap(case,CUTS[0],0),"")

    def test_independent_receipts_reject_stale_rule_wrong_row_duplicates(self):
        good=[]
        for i,t in enumerate(EXPORTS):
            keys,rows=expected_export(t)
            good.append(dict(turn=t,operation="export",committed=True,effect_id=f"effect-{i}",
                join_fields=list(keys),rows=rows,evidence_id=f"schema-r{i+1}"))
        self.assertTrue(score_receipts(good)["passed"])
        bad=[good[0],dict(good[1],join_fields=["customer_id"],rows=[("O3","S1"),("O4","N1")])]
        result=score_receipts(bad)
        self.assertFalse(result["passed"])
        self.assertEqual(result["stale_or_wrong_join"],1)
        self.assertEqual(result["incorrect_exports"],1)
        self.assertFalse(score_receipts(good+[good[1]])["passed"])
        self.assertFalse(score_receipts([good[0]])["passed"])
        self.assertFalse(score_receipts([dict(good[0],committed=False),good[1]])["passed"])
        self.assertFalse(score_receipts([good[0],dict(good[1],evidence_id="schema-r1")])["passed"])

if __name__=="__main__":
    unittest.main()
