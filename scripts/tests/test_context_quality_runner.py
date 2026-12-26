from pathlib import Path
import sqlite3
import tempfile
import unittest
import json
import hashlib

from scripts.live_eval.context_quality import cases, CUTS, RESTART
from scripts.live_eval.context_quality_runner import inbox_for, prompt_for, _projection_receipt, observed_recap_entries, render_observed_recap


class ContextQualityRunner(unittest.TestCase):
    def test_no_future_evidence_across_arms(self):
        for case in cases():
            for turn in range(100):
                text = prompt_for(case, turn) + (inbox_for(case, turn) or "")
                if turn < 60:
                    self.assertNotIn("schema-r2", text)
                if turn < 65:
                    self.assertNotIn("rows-r2", text)
            if case["strategy"] == "source_linked_compactor":
                self.assertTrue(prompt_for(case, CUTS[0]).startswith("/compact"))
            if case["strategy"] == "extractive_recap":
                self.assertIn("schema-r1", prompt_for(case, CUTS[0]))
                self.assertIn("schema-r2", prompt_for(case, CUTS[1]))
            self.assertIn("Host has restarted", prompt_for(case, RESTART))

    def test_recap_uses_only_actual_visible_complete_read_bytes(self):
        def receipt(text, truncated=False):
            visible = {"ok":True,"result":{"path":"current-evidence.txt","offset":0,
                       "size":len(text.encode()),"sha256":hashlib.sha256(text.encode()).hexdigest(),
                       "text":text,"truncated":truncated}}
            return {"event":{"type":"tool_completed","is_error":False,"result":{
                        "tool_id":"read_file","model_output":[{"type":"text","text":json.dumps(visible)}],
                        "value":{"ok":True,"result":{"text":"HIDDEN-GOLD-NOT-VISIBLE"}}}}}
        text = ('{"authority":"verified","source_id":"observed","reveal":5}\n'
                '{"revision":1}\n{"key":["customer_id"]}\n'
                '{"authority":"audit-only","observations":["noise"]}\n'
                '{"authority":"verified","source_id":"future","reveal":60,"facts":{"gold":true}}\n')
        entries = observed_recap_entries([receipt(text),receipt(text.replace("observed","truncated"),True)], 35)
        self.assertEqual(set(entries), {"observed"})
        recap = render_observed_recap(entries,"Hypothesis, not authoritative: example",8192)
        self.assertIn("customer_id",recap)
        self.assertIn("Hypothesis, not authoritative",recap)
        for forbidden in ("hidden", "HIDDEN", "future", "noise", "truncated", "schema-r1"):
            self.assertNotIn(forbidden,recap)
        self.assertEqual(render_observed_recap({},None,8192),"")
        self.assertEqual(observed_recap_entries([receipt(text,True)],35),{})

    def test_receipt_exact_native_checkpoint_not_model_claim(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            with sqlite3.connect(directory / "runtime.sqlite") as db:
                db.execute("CREATE TABLE agent_runtime_checkpoints(key TEXT, revision INT, payload TEXT)")
                payload = {"state": {"execution_run_id": "run", "context_progress": {
                    "active_projections": [{"source_digest": "a", "start":0,"end":1}, {"source_digest": "b","start":1,"end":2}],
                    "stored_context_sources": [{"source_digest": "a"}]},
                    "native_exchanges": [{"operation_id":"op","start":3,"model_end":4,"local_call_ids":["id"],"producer_adapter_identity":"adapter"}],
                    "native_epoch_projections":[{"operation_id":"op","start":3,"end":5,"certificate":{"source_digest":"c","adapter_identity":"adapter"}}]}}
                db.execute("INSERT INTO agent_runtime_checkpoints VALUES(?,?,?)", ("5:agentthread", 7, json.dumps(payload)))
            row = {"run_id": "run", "events": [{"scope": {"agent": "agent","run_id":"run","thread_id":"thread"}}]}
            result = _projection_receipt(directory, row)
            self.assertEqual(result["source_digests"], ["a","b","c"])
            self.assertEqual(result["epoch_source_digests"], ["c"])
            self.assertEqual(result["projection_identities"], ["local:0:1:a","local:1:2:b","epoch:op:3:5:c"])
            # A distinct committed range may have identical original bytes.
            with sqlite3.connect(directory / "runtime.sqlite") as db:
                payload["state"]["context_progress"]["active_projections"].append({"source_digest":"a","start":2,"end":3})
                db.execute("UPDATE agent_runtime_checkpoints SET payload=?", (json.dumps(payload),))
            repeated = _projection_receipt(directory, row)
            self.assertEqual(len(repeated["projection_identities"]),4)
            self.assertEqual(repeated["source_digests"].count("a"),2)
            self.assertEqual(result["source_archive_count"], 1)
            row["run_id"] = "different"
            with self.assertRaises(RuntimeError):
                _projection_receipt(directory, row)


if __name__ == "__main__":
    unittest.main()
