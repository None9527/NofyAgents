import json
import tempfile
import unittest
from pathlib import Path

from live_eval.real_corpus import audit_truth, continuity_cases, operator_inventory, read_operational_profile, DATASETS


class RealCorpusFixtureTests(unittest.TestCase):
    def row(self, i, *, new):
        return {
            "turn":i,"stress":i in (0,25),"status":"completed","timeout":False,
            "wall_s":1+(i%2 if new else 0), "physical":1,"usage":[[2,3]],
            "events":{"model_delta":1},"ledger_used":{"input_tokens":2,"output_tokens":3,"model_calls":1},
            "provider":[{"bytes":10+i,"sensitive":"not-exposed"}],"private":"not-exposed",
            "checkpoint_io":{"segmented_root":{"bytes":1493},"segment":{"rows":9,"bytes":779082}} if new else None,
        }

    def test_measurement_allowlist_and_revised_followup(self):
        with tempfile.TemporaryDirectory() as directory:
            a,b=Path(directory)/"old.log",Path(directory)/"new.log"
            for path,new in ((a,False),(b,True)):
                path.write_text("\n".join(json.dumps(self.row(i,new=new)) for i in range(26)))
            old,new=read_operational_profile(a),read_operational_profile(b)
            self.assertNotIn("not-exposed",json.dumps(new))
            expected=audit_truth(old,new)
            self.assertEqual(expected["completed"],26)
            self.assertEqual(expected["mismatched_turns"],[])
            self.assertEqual(expected["totals"],{"input_tokens":52,"output_tokens":78,"model_calls":26})
            self.assertEqual(expected["final_root_bytes"],1493)
            new[5]["wire_bytes"]+=1
            self.assertEqual(audit_truth(old,new)["mismatched_turns"],[5])
            _,cases=continuity_cases(a,b)
            self.assertEqual(cases[1]["expected"]["ordinary_count"],24)
            self.assertEqual(cases[1]["expected"]["slower_turns"],list(range(1,25,2)))

    def test_refuses_incomplete_recording(self):
        with tempfile.TemporaryDirectory() as directory:
            path=Path(directory)/"short.log"
            path.write_text(json.dumps(self.row(0,new=True)))
            with self.assertRaises(ValueError):read_operational_profile(path)

    def test_inventory_counts_actual_ast_not_strings(self):
        source="""# class Fake(Operator):
class Real:
    def example(self): return use(mode='code_fill', function_name='f')
text = 'mode=code_fill'"""
        files={f"workspace/{n}/workflows/template/operator.py":source for n in DATASETS}
        expected=operator_inventory(files)
        self.assertEqual(expected["total_classes"],6)
        self.assertTrue(all(v=={"classes":["Real"],"count":1,"code_fill_sites":1,"function_name_sites":1}
                            for v in expected["datasets"].values()))



    def test_artifact_replay_requires_exact_receipts(self):
        from live_eval.real_corpus import digest
        from live_eval.real_corpus_replay import reconstruct
        original={"code.py":"def f(): return 1\n"}
        expected="def f(): return 2\n"
        call={"id":"c1","name":"edit_file","arguments":{"path":"code.py",
            "expected_sha256":digest(original["code.py"]),
            "edits":[{"old_text":"return 1","new_text":"return 2","expected_count":1}]}}
        result={"tool_id":"edit_file","value":{"ok":True,"result":{
            "path":"code.py","previous_sha256":digest(original["code.py"]),"sha256":digest(expected)}}}
        trace={"run_trace":[{"event":{"type":"tool_started","call":call}},
            {"event":{"type":"tool_completed","call_id":"c1","is_error":False,"result":result}}]}
        replay,applied=reconstruct(original,trace)
        self.assertEqual(replay,{"code.py":expected})
        self.assertEqual(applied[0]["sha256"],digest(expected))
        result["value"]["result"]["sha256"]="0"*64
        with self.assertRaisesRegex(ValueError,"candidate artifact digest mismatch"):
            reconstruct(original,trace)
