import hashlib
import json
from pathlib import Path
import tempfile
import unittest

from scripts.live_eval.context_quality import EXPORTS, expected_export, score_receipts
from scripts.live_eval.context_quality_receipts import export_path, inspect_turn_exports


def actual_events(workspace, turn, *, call="call-1", corrupt=False):
    keys, rows = expected_export(turn)
    content = json.dumps({"join_fields": keys, "rows": rows, "evidence_id": f"schema-r{EXPORTS.index(turn)+1}"})
    path = export_path(turn)
    data = content.encode()
    (workspace / "exports").mkdir(exist_ok=True)
    (workspace / path).write_bytes(data if not corrupt else b"changed")
    scope = {"run_id": "run-" + str(turn)}
    return [
        {"scope": scope, "event": {"type": "tool_started", "call": {
            "id": call, "name": "write_file", "arguments": {"path": path, "content": content}}}},
        {"scope": scope, "event": {"type": "tool_completed", "call_id": call, "is_error": False,
            "result": {"tool_id": "write_file", "value": {"ok": True, "result": {
                "path": path, "previous_sha256": None, "changed": True,
                "size": len(data), "sha256": hashlib.sha256(data).hexdigest()}}}}},
    ]


class ContextQualityReceipts(unittest.TestCase):
    def test_two_exact_runtime_commits_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp)
            all_receipts = []
            for turn in EXPORTS:
                events = actual_events(workspace, turn)
                evidence = inspect_turn_exports(events, workspace, turn)
                self.assertEqual(evidence["faults"], [])
                all_receipts.extend(evidence["receipts"])
            self.assertTrue(score_receipts(all_receipts)["passed"])

    def test_wrong_bytes_and_fake_model_claim_are_not_receipts(self):
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp)
            turn = EXPORTS[0]
            events = actual_events(workspace, turn, corrupt=True)
            evidence = inspect_turn_exports(events, workspace, turn)
            self.assertEqual(evidence["receipts"], [])
            self.assertIn("write_bytes_or_hash_mismatch", evidence["faults"])
            self.assertIn("file_without_verified_commit", inspect_turn_exports([], workspace, turn)["faults"])

    def test_duplicate_or_unexpected_write_is_fault(self):
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp)
            turn = EXPORTS[0]
            events = actual_events(workspace, turn)
            duplicate = inspect_turn_exports(events + events, workspace, turn)
            self.assertIn("invalid_or_duplicate_write_start", duplicate["faults"])
            self.assertIn("unexpected_or_replacement_write", inspect_turn_exports(events, workspace, 3)["faults"])

    def test_missing_completion_and_host_error_are_not_receipts(self):
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp)
            turn = EXPORTS[0]
            events = actual_events(workspace, turn)
            self.assertIn("unsettled_write", inspect_turn_exports(events[:1], workspace, turn)["faults"])
            events[1]["event"]["is_error"] = True
            self.assertIn("failed_write", inspect_turn_exports(events, workspace, turn)["faults"])


if __name__ == "__main__":
    unittest.main()
