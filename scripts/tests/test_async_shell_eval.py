import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import time
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

spec = importlib.util.spec_from_file_location(
    "async_eval", SCRIPTS_DIR / "run-async-shell-eval.py")
evalmod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(evalmod)


class AsyncShellOracle(unittest.TestCase):
    def receipts(self, root, case, positions):
        seed = b"test-fixture"
        (root / "async_worker.py").write_text(evalmod.WORKER)
        (root / f"{case}.seed").write_bytes(seed)
        values = evalmod.expected_values(case, seed)
        for job, (start, end) in positions.items():
            _, needs = evalmod.PLANS[case][job]
            begin = {"job": job, "start_ns": start * 10**9,
                     "prior": {parent: values[parent] for parent in needs}}
            done = {**begin, "end_ns": end * 10**9, "value": values[job]}
            for suffix, data in (("start", begin), ("done", done)):
                (root / f"{case}-{job}.{suffix}.json").write_text(json.dumps(data))
        return seed, values

    def test_parallel_dependency_control(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            seed, values = self.receipts(root, "independent",
                {"fast": (1, 11), "slow": (2, 47), "dependent": (12, 13)})
            score = evalmod.verify("independent", root, seed, values)
            self.assertTrue(score["passed"])
            self.assertEqual(score["independent_overlap_seconds"], 9)
            self.assertTrue(score["partial_dependency_progress"])

    def test_serial_dependency_violation_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            seed, values = self.receipts(root, "serial",
                {"fast": (1, 5), "slow": (2, 6), "dependent": (7, 8)})
            score = evalmod.verify("serial", root, seed, values)
            self.assertFalse(score["passed"])
            self.assertFalse(score["dependencies"])

    def test_correct_serial_and_mutated_artifact(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            seed, values = self.receipts(root, "serial",
                {"fast": (1, 5), "slow": (6, 10), "dependent": (11, 12)})
            self.assertTrue(evalmod.verify("serial", root, seed, values)["passed"])
            target = root / "serial-slow.done.json"
            obj = json.loads(target.read_text())
            obj["value"] = "wrong"
            target.write_text(json.dumps(obj))
            self.assertFalse(evalmod.verify("serial", root, seed, values)["passed"])


    def test_trace_requires_actual_successful_exact_tool_receipts(self):
        events = []
        for job in evalmod.JOBS:
            scope = {"run_id": f"child-{job}"}
            events += [
                {"scope": scope, "event": {"type": "tool_started",
                 "call": {"id": "same-id-within-child", "name": "run_command",
                  "arguments": {"argv": ["python3", "-B", "async_worker.py", "independent", job]}}}},
                {"scope": scope, "event": {"type": "tool_completed",
                 "call_id": "same-id-within-child", "is_error": False,
                 "result": {"value": {"ok": True, "result": {"exit_code": 0}}}}},
            ]
        self.assertTrue(evalmod.trace_evidence("independent", events)["verified_execution"])
        events[-1]["event"]["result"]["value"]["result"]["exit_code"] = 1
        self.assertFalse(evalmod.trace_evidence("independent", events)["verified_execution"])


    def test_cancel_oracle_requires_no_natural_completion_and_exact_cancel_receipt(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            seed = b"test-fixture"
            values = evalmod.expected_values("independent", seed)
            (root / "async_worker.py").write_text(evalmod.WORKER)
            (root / "independent.seed").write_bytes(seed)
            a = {"job": "slow", "start_ns": time.monotonic_ns() - 50 * 10**9, "prior": {}}
            b = {"job": "fast", "start_ns": a["start_ns"] + 1, "prior": {}}
            (root / "independent-slow.start.json").write_text(json.dumps(a))
            (root / "independent-fast.start.json").write_text(json.dumps(b))
            (root / "independent-fast.done.json").write_text(json.dumps({
                **b, "end_ns": b["start_ns"] + 10**10, "value": values["fast"]}))
            scope = {"run_id": "root"}
            events = []
            def tool(name, args, result, ident):
                events.extend([
                    {"scope": scope, "event": {"type": "tool_started", "call": {
                        "id": ident, "name": name, "arguments": args}}},
                    {"scope": scope, "event": {"type": "tool_completed", "call_id": ident,
                                                "is_error": False, "result": {"value": result}}},
                ])
            argv = lambda job: ["python3", "-B", "async_worker.py", "independent", job]
            tool("nofy_run_start", {"tool": "run_command", "arguments": {"argv": argv("slow")}},
                 {"scope": "attached", "task_id": "slow-task"}, "start")
            tool("run_command", {"argv": argv("slow")}, {"ok": False}, "slow")
            tool("nofy_run_control", {"action": "cancel", "run_id": "slow-task"},
                 {"status": "running"}, "cancel")
            tool("nofy_run_wait", {"run_id": "slow-task"}, {"status": "cancelled"}, "wait")
            tool("run_command", {"argv": argv("fast")}, {"ok": True, "result": {"exit_code": 0}}, "fast")
            self.assertTrue(evalmod.verify_cancel(root, seed, values, events)["passed"])
            (root / "independent-slow.done.json").write_text(json.dumps(a))
            self.assertFalse(evalmod.verify_cancel(root, seed, values, events)["passed"])


if __name__ == "__main__":
    unittest.main()
