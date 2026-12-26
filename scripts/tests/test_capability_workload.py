import json
import unittest

from scripts.live_eval.capability_workload import DOMAINS, SPLITS, corpus, eval_case, oracle


class CapabilityWorkloadTests(unittest.TestCase):
    def test_split_and_exact_assertion(self):
        rows = list(corpus())
        self.assertEqual(len(rows), 36)
        self.assertEqual(len({r["id"] for r in rows}), 36)
        for domain in DOMAINS:
            for split in SPLITS:
                self.assertEqual(sum(r["domain"] == domain and r["split"] == split for r in rows), 3)
            ds = [r for r in rows if r["domain"] == domain]
            self.assertEqual(len({json.dumps(r["expected"], sort_keys=True) for r in ds}), 9)
        for row in rows:
            case = eval_case(row)
            self.assertEqual(case["assertions"]["json_pointer_equals"], {"": row["expected"]})
            self.assertNotIn("expected", case["input"])
            self.assertNotIn("workspace", case)

    def test_ledger_reverse_refund_once_and_cutoff(self):
        refund={"event_id":"a","account":"x","kind":"refund","posted_at":1,"cents":10}
        rows=[refund,dict(refund),
              {"event_id":"b","account":"x","kind":"reversal","original":"a","posted_at":2},
              {"event_id":"c","account":"x","kind":"reversal","original":"a","posted_at":3},
              {"event_id":"d","account":"y","kind":"reversal","original":"a","posted_at":4},
              {"event_id":"e","account":"x","kind":"charge","posted_at":5,"cents":99}]
        self.assertEqual(oracle("ledger",{"events":rows[::-1],"cutoff":4}),
                         {"balances":{"x":0},"invalid_reversals":["c","d"]})

    def test_data_exact_join_tombstone_and_tie(self):
        orders=[{"order_id":"a","tenant":"x","customer_id":"001"},
                {"order_id":"b","tenant":"x","customer_id":"1"}]
        customers=[{"tenant":"x","customer_id":"001","updated_at":1,"seq":1,"deleted":False,"segment":"old"},
                   {"tenant":"x","customer_id":"001","updated_at":2,"seq":2,"deleted":True,"segment":"old"},
                   {"tenant":"x","customer_id":"1","updated_at":2,"seq":1,"deleted":False,"segment":"low"},
                   {"tenant":"x","customer_id":"1","updated_at":2,"seq":2,"deleted":False,"segment":"high"}]
        self.assertEqual(oracle("data-quality",{"orders":orders,"customers":customers,"cutoff":2}),
                         {"joined":[{"order_id":"b","segment":"high"}],"unmatched":["a"]})

    def test_policy_bitemporal_and_draft(self):
        policies=[{"revision":"old","scope":"*","official":True,"published_at":1,"effective_at":1,"limit":10},
                  {"revision":"late","scope":"x","official":True,"published_at":5,"effective_at":2,"limit":20},
                  {"revision":"draft","scope":"x","official":False,"published_at":1,"effective_at":2,"limit":99}]
        queries=[{"id":"a","scope":"x","known_at":4,"event_at":3},{"id":"b","scope":"x","known_at":5,"event_at":3}]
        self.assertEqual(oracle("policy-timeline",{"policies":policies,"queries":queries}),
                         {"decisions":[{"id":"a","revision":"old","limit":10},{"id":"b","revision":"late","limit":20}]})

    def test_build_dependency_batch_barrier(self):
        jobs=[{"id":"a","depends_on":[]},{"id":"b","depends_on":["a"]},
              {"id":"c","depends_on":[]},{"id":"d","depends_on":["missing"]},
              {"id":"e","depends_on":["f"]},{"id":"f","depends_on":["e"]}]
        self.assertEqual(oracle("build-dag",{"capacity":2,"jobs":jobs,"cached":[]}),
                         {"batches":[["a","c"],["b"]],"blocked":["d","e","f"]})


if __name__ == "__main__":
    unittest.main()
