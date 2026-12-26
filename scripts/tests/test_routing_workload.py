import unittest
import json
from live_eval import routing_workload as w

class RoutingWorkloadTest(unittest.TestCase):
    def test_matrix_is_disjoint_and_broader(self):
        from collections import Counter
        rows=list(w.corpus())
        self.assertEqual(len(rows),84)
        self.assertEqual(len({r["id"] for r in rows}),84)
        self.assertEqual(Counter(r["split"] for r in rows),{"practice":18,"guard":18,"fresh":48})
        self.assertEqual(sum(r["route"]=="bypass" for r in rows),12)
        for r in rows:
            c=w.eval_case(r)
            self.assertEqual(c["assertions"]["json_pointer_equals"][""],r["expected"])
            self.assertNotIn('"expected":',c["input"])
        self.assertEqual(json.dumps(rows,sort_keys=True),json.dumps(list(w.corpus()),sort_keys=True))
    def test_ci_never_treats_canceled_or_foreign_as_pass(self):
        raw={"revision":"r","known_at":4,"required":["win","mac","linux"],"attempts":[
            {"name":"win","revision":"r","finished_at":1,"attempt":1,"status":"passed","tests":2},
            {"name":"win","revision":"r","finished_at":3,"attempt":2,"status":"canceled","tests":2},
            {"name":"mac","revision":"r","finished_at":3,"attempt":1,"status":"passed","tests":0},
            {"name":"linux","revision":"other","finished_at":1,"attempt":1,"status":"passed","tests":3},
            {"name":"linux","revision":"r","finished_at":5,"attempt":1,"status":"passed","tests":3}]}
        self.assertEqual(w.oracle("test-evidence",raw),{"jobs":[{"name":"win","status":"inconclusive","attempt":2},{"name":"mac","status":"inconclusive","attempt":1},{"name":"linux","status":"missing","attempt":None}],"release_ready":False})
    def test_source_agreement_depends_on_independent_latest_observations(self):
        raw={"keys":["a","b"],"cutoff":4,"records":[
            {"key":"a","source":"x","published_at":1,"seq":1,"status":"published","value":1},
            {"key":"a","source":"x","published_at":2,"seq":2,"status":"published","value":1},
            {"key":"a","source":"y","published_at":5,"seq":1,"status":"published","value":1},
            {"key":"b","source":"x","published_at":2,"seq":1,"status":"published","value":1},
            {"key":"b","source":"y","published_at":3,"seq":1,"status":"published","value":2},
            {"key":"b","source":"y","published_at":4,"seq":1,"status":"draft","value":1}]}
        self.assertEqual(w.oracle("source-reconciliation",raw),{"facts":[{"key":"a","status":"insufficient","value":None,"source_count":1},{"key":"b","status":"conflicting","value":None,"source_count":2}]})
if __name__=="__main__":unittest.main()
