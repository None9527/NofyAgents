import tempfile
import unittest
from pathlib import Path

from live_eval.project_convergence_corpus import canonical_hash, probe_program, score_probe
from live_eval.project_convergence_runner import snapshot


class ProjectProbeTests(unittest.TestCase):
    def setUp(self):
        self.expected={"secret_oracle_value": 123456789}
        self.stage={"checks":[{"argv":["version"],"expected":self.expected,"invalid":False},
                              {"argv":["bogus"],"expected":None,"invalid":True}],
                    "documentation":True}

    def receipt(self, valid_rc=0, negative_rc=1, digest=None, docs=True):
        return {"checks":{"outputs":[{"rc":valid_rc,"digest":canonical_hash(self.expected) if digest is None else digest},
                                     {"rc":negative_rc,"digest":None}],
                          "documentation":docs}}

    def test_expected_never_enters_probe(self):
        probe=probe_program(self.stage)
        self.assertNotIn("secret_oracle_value",probe)
        self.assertNotIn(canonical_hash(self.expected),probe)
        self.assertIn("subprocess.run",probe)

    def test_exact_business_result_and_negative_exit(self):
        self.assertTrue(score_probe(self.stage,self.receipt())["passed"])
        for receipt in (self.receipt(digest="wrong"), self.receipt(negative_rc=0),
                        self.receipt(docs=False)):
            result=score_probe(self.stage,receipt)
            self.assertTrue(result["complete"])
            self.assertFalse(result["passed"])

    def test_incomplete_receipt_cannot_pass_negative(self):
        for rc in (None,-9,False,True,"1"):
            for result in (score_probe(self.stage,self.receipt(valid_rc=rc)),
                           score_probe(self.stage,self.receipt(negative_rc=rc))):
                self.assertFalse(result["complete"])
                self.assertFalse(result["passed"])
        for receipt in (None,{},{"checks":{"outputs":None}},
                        {"checks":{"outputs":[None,None]}}):
            self.assertFalse(score_probe(self.stage,receipt)["complete"])

    def test_snapshot_scope(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)/"workspace"
            root.mkdir()
            (root/"reportkit.py").write_text("pass")
            (root/"source.json").write_text("{}")
            (root/".cache.py").write_text("hidden")
            self.assertEqual(snapshot(root),{"reportkit.py":"pass"})
            outside=Path(tmp)/"outside.py"
            outside.write_text("outside")
            link=root/"redirect.py"
            try:
                link.symlink_to(outside)
            except (OSError,NotImplementedError):
                self.skipTest("symlinks unavailable")
            with self.assertRaises(ValueError):
                snapshot(root)
            alias=Path(tmp)/"alias"
            alias.symlink_to(root,target_is_directory=True)
            with self.assertRaises(ValueError):
                snapshot(alias)
