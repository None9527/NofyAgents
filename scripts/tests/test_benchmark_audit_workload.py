import unittest
from scripts.live_eval.benchmark_audit_workload import corpus, eval_case

class BenchmarkAuditTests(unittest.TestCase):
    def test_sealed_splits_and_sources(self):
        cases=list(corpus())
        self.assertEqual(len(cases),7)
        self.assertEqual({c["split"] for c in cases},{"train","guard","fresh"})
        signatures=set()
        for c in cases:
            for r in c["expected"]["rows"]:
                self.assertIn(r["source"],c["evidence"])
                sig=tuple(r[k] for k in ("source","engine","gpus","layout","resolution","mode","power_w","scope","metric","value"))
                self.assertNotIn(sig,signatures)
                signatures.add(sig)
            submitted=eval_case(c)
            self.assertNotIn("workspace",submitted)
            self.assertEqual(submitted["assertions"]["json_pointer_equals"][""],c["expected"])
            self.assertNotIn("delta_pct",c["evidence"])
    def test_known_numbers_and_abstention(self):
        cases={r["id"]:r for r in corpus()}
        for cid in ("benchmark-guard-mode","benchmark-fresh-layout"):
            rows=cases[cid]["expected"]["rows"]
            got=cases[cid]["expected"]["comparisons"][0]
            self.assertEqual(got["delta_pct"],round(100*(rows[1]["value"]-rows[0]["value"])/rows[0]["value"],2))
        self.assertEqual(cases["benchmark-train-vae"]["expected"]["rows"][0]["value"],56.9)
        self.assertEqual(cases["benchmark-fresh-layout"]["expected"]["rows"][1]["value"],422.8)
        self.assertEqual(cases["benchmark-guard-power"]["expected"]["comparisons"][0]["reason"],"power")
        self.assertEqual(cases["benchmark-guard-buffered"]["expected"]["comparisons"][0]["reason"],"scope")
        self.assertEqual(cases["benchmark-fresh-rollout"]["expected"]["comparisons"][0]["reason"],"unknown")
if __name__=="__main__":
    unittest.main()
