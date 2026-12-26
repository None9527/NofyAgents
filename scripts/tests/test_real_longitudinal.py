"""Offline tests of C5 independent scoring and physical-friction evidence."""
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path
from live_eval.real_longitudinal_ops import expectations, parse, compact
from live_eval.real_longitudinal_runner import tool_friction, verifier_args, remaining_case_plan, visible_workspace_contract, definitive_scoring_decision
class RealLongitudinalTests(unittest.TestCase):
    def test_mixed_and_missing_after_are_not_conflated(self):
        before={"tests":[{"test":"mixed","status":"FAILED"},{"test":"mixed","status":"ok"},
            {"test":"ignored","status":"FAILED"},{"test":"missing","status":"FAILED"},
            {"test":"existing","status":"FAILED"}],
            "linked_diagnostics":[{"test":"mixed","message":"invalid history segment: malformed checkpoint envelope"},
                {"test":"existing","message":"child recovery checkpoint identity changed"}]}
        after={"tests":[{"test":"mixed","status":"ok"},{"test":"ignored","status":"ignored"},
            {"test":"existing","status":"FAILED"},{"test":"new_regression","status":"FAILED"}]}
        result=expectations(before,after)
        self.assertEqual(result["confirmed_recovered"],["mixed"])
        self.assertEqual(result["mixed_before"],["mixed"])
        self.assertEqual(result["no_conclusive_after"],["ignored","missing"])
        self.assertEqual(result["still_failed"],["existing"])
        self.assertEqual(result["new_failures_after"],["new_regression"])
        self.assertEqual(result["unattributed_before_failures"],["ignored","missing"])

    def test_log_projection_is_allowlisted_with_source_provenance(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d)/"log"
            p.write_text("secret=synthetic-not-for-model\n2026-01-01Z test test_one ... FAILED\n"
                "thread 'test_one' (12) panicked at private/path\n"
                "error: invalid history segment: malformed checkpoint envelope\n"
                "other unknown command secret\nchild recovery checkpoint identity changed\n")
            r=parse(p,100,"commit")
            csv,meta=compact(r)
            self.assertIn("test_one,FAILED",csv)
            self.assertNotIn("secret",csv+meta)
            self.assertNotIn("private/path",csv+meta)
            self.assertEqual(r["linked_diagnostics"][0]["test"],"test_one")
            self.assertEqual(r["unlinked_diagnostics"][0]["error_line"],6)
            self.assertEqual(len(r["source_sha256"]),64)

    def test_repeated_unavailable_executable_even_when_args_change(self):
        events=[]
        for i,argv in enumerate((["python","one.py"],["python","two.py"],["python3","two.py"],["python","two.py"])):
            call_id=str(i)
            events.append({"scope":{"run_id":"r"},"event":{"type":"tool_started","call":{"id":call_id,"name":"run_command","arguments":{"argv":argv}}}})
            value={"ok": i==2}
            if not value["ok"]:
                value["error"]={"code":"spawn_failed","message":"No such file or directory (errno 2)"}
            events.append({"scope":{"run_id":"r"},"event":{"type":"tool_completed","call_id":call_id,"result":{"value":value}}})
        got=tool_friction(events)
        self.assertEqual(got["repeat_failed_exact_arguments"],1)
        self.assertEqual(got["unavailable_executable_errors"],3)
        self.assertEqual(got["repeated_unavailable_executable"],2)

    def test_continuation_excludes_admitted_pairs_and_enforces_original_ceiling(self):
        tasks = {cid: {"task": {"id": cid}} for cid in ("a", "b", "c", "d", "e", "f")}
        order = [("aflow-shared-contract", "a", "learn"), ("aflow-shared-contract", "b", "holdout"),
                 ("aflow-shared-contract", "c", "holdout"), ("model-protocol", "d", "learn"),
                 ("model-protocol", "e", "holdout"), ("model-protocol", "f", "holdout")]
        with tempfile.TemporaryDirectory() as tmp:
            prior=Path(tmp)/"prior"; campaign=prior/"c5-real-longitudinal"; authority=prior/"authority"
            campaign.mkdir(parents=True);authority.mkdir()
            (campaign/"manifest.json").write_text(json.dumps({"protocol":"nofy.c5.real-longitudinal/v1",
                "model":"m","arms":["cold","experience"],"tasks":tasks}))
            (campaign/"summary.json").write_text(json.dumps({"continuity_rows":[],
                "gateway":{"states":{"unknown":1,"completed":2},"admitted_attempts":3,"request_limit":10}}))
            (campaign/"cold-a.intent.json").write_text("{}")
            (campaign/"cold-b.intent.json").write_text("{}")
            dbpath=authority/"dispatch.sqlite3"
            with sqlite3.connect(dbpath) as db:
                db.execute("CREATE TABLE attempt (id INTEGER PRIMARY KEY, status TEXT, request_digest TEXT)")
                db.executemany("INSERT INTO attempt(status,request_digest) VALUES(?,?)",
                               [("unknown","old"),("completed","one"),("completed","two")])
            prior_bytes=dbpath.read_bytes()
            selected,remaining,proof=remaining_case_plan(tasks,order,"m",7,[prior])
            self.assertEqual(set(selected),{"d","e","f"})
            self.assertEqual(remaining,order[3:])
            self.assertEqual(proof["excluded_admitted_pairs"],["a","b"])
            self.assertEqual(proof["prior_authorities"][0]["unknown_request_digests"],["old"])
            self.assertEqual(proof["prior_attempts"],3)
            self.assertEqual(prior_bytes,dbpath.read_bytes())
            with self.assertRaisesRegex(RuntimeError,"ceiling"):
                remaining_case_plan(tasks,order,"m",8,[prior])
            with self.assertRaisesRegex(ValueError,"duplicate"):
                remaining_case_plan(tasks,order,"m",4,[prior,prior])
            with self.assertRaisesRegex(RuntimeError,"incompatible"):
                remaining_case_plan(tasks,order,"other",7,[prior])
            with self.assertRaisesRegex(RuntimeError,"source/task changed"):
                remaining_case_plan(tasks|{"a":{"task":{"id":"replaced"}}},order,"m",7,[prior])

    def test_visible_readonly_scope_and_definite_rejection(self):
        task={"input":"Implement feature","workspace":{"readonly_paths":["README.md","tests"]},
            "verifier":{"program":"python3","args":["SECRET_ORACLE"]}}
        projected=visible_workspace_contract(task)
        self.assertEqual(task["input"],"Implement feature")
        self.assertIn("README.md",projected["input"])
        self.assertIn("tests",projected["input"])
        self.assertNotIn("SECRET_ORACLE",projected["input"])
        receipt={"passed":False,"failure_class":"verifier_tamper_rejected","verifier":{
           "passed":False,"exit_code":None,"signal":None,"isolation_unavailable":False,"tampered_paths":["README.md"]}}
        self.assertTrue(definitive_scoring_decision(receipt,task))
        self.assertFalse(definitive_scoring_decision(receipt|{"passed":True},task))
        self.assertFalse(definitive_scoring_decision(receipt|{"failure_class":"timeout"},task))
        self.assertFalse(definitive_scoring_decision(receipt|{"verifier":receipt["verifier"]|{"tampered_paths":["other"]}},task))
        self.assertFalse(definitive_scoring_decision(receipt|{"verifier":receipt["verifier"]|{"isolation_unavailable":True}},task))

    def test_native_verifier_split_preserves_exact_source(self):
        code="# " + "研究"*4000 + "\nprint('VERIFIED')"
        args=verifier_args(code)
        self.assertEqual("".join(args[4:]),code)
        self.assertTrue(all(len(a.encode())<=4096 for a in args))
        self.assertLessEqual(len(args),128)
