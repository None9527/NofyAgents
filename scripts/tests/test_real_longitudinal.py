"""Offline tests of C5 independent scoring and physical-friction evidence."""
import json
import tempfile
import unittest
from pathlib import Path
from live_eval.real_longitudinal_ops import expectations, parse, compact
from live_eval.real_longitudinal_runner import tool_friction, verifier_args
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

    def test_native_verifier_split_preserves_exact_source(self):
        code="# " + "研究"*4000 + "\nprint('VERIFIED')"
        args=verifier_args(code)
        self.assertEqual("".join(args[4:]),code)
        self.assertTrue(all(len(a.encode())<=4096 for a in args))
        self.assertLessEqual(len(args),128)
