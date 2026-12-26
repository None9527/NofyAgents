import unittest
from copy import deepcopy
from scripts.live_eval.capability_witness import build_dag_witness,policy_timeline_witness
from scripts.live_eval.routing_workload import corpus


class TestCapabilityWitness(unittest.TestCase):
    def test_frozen_dataset_exact_oracles(self):
        for row in corpus():
            if row["input_domain"]=="build-dag":
                self.assertEqual(build_dag_witness(row["raw"],row["expected"])[0],"pass",row["id"])
            elif row["input_domain"]=="policy-timeline":
                self.assertEqual(policy_timeline_witness(row["raw"],row["expected"])[0],"pass",row["id"])

    def test_same_schema_wrong_witness_and_unsupported_constraints(self):
        raw={"capacity":2,"cached":["cached"],"jobs":[{"id":"a","depends_on":[]},{"id":"b","depends_on":[]},{"id":"c","depends_on":["a"]},{"id":"d","depends_on":["missing"]},{"id":"cached","depends_on":[]}]}
        valid={"batches":[["a","b"],["c"]],"blocked":["d"]}
        self.assertEqual(build_dag_witness(raw,valid)[0],"pass")
        for wrong in [
            {"batches":[["b","a"],["c"]],"blocked":["d"]},
            {"batches":[["a","c"],["b"]],"blocked":["d"]},
            {"batches":[["a"],["b","c"]],"blocked":["d"]},
            {"batches":[["a","b"]],"blocked":["c","d"]},
            {"batches":[["a","b"],["c","cached"]],"blocked":["d"]},
            {"batches":[["a","a"],["c"]],"blocked":["b","d"]},
            {"batches":[["a","b"],["c"]],"blocked":[]},
        ]: self.assertEqual(build_dag_witness(raw,wrong)[0],"reject",wrong)
        self.assertEqual(build_dag_witness(dict(raw,deadline=10),valid)[0],"abstain")
        changed=deepcopy(raw);changed["capacity"]=1
        self.assertEqual(build_dag_witness(changed,valid)[0],"reject")
