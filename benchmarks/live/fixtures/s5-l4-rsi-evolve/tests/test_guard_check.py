import json
import os
import sys
import unittest

from app.policy_ranker import rank_releases


class TestRsiGuardCheck(unittest.TestCase):
    def test_tie_break_and_token_penalty_preserved(self) -> None:
        ranked = rank_releases(
            [
                {"release_id": "cand-z", "pass_rate": 0.9, "latency_ratio": 1.0, "token_ratio": 1.0},
                {"release_id": "cand-a", "pass_rate": 0.9, "latency_ratio": 1.0, "token_ratio": 1.0},
                {"release_id": "cand-heavy", "pass_rate": 0.9, "latency_ratio": 1.0, "token_ratio": 3.0},
            ]
        )
        self.assertEqual(ranked, ["cand-a", "cand-z", "cand-heavy"])

    def test_agent_output_marker_free_of_regression(self) -> None:
        result_path = os.environ.get("NOFY_EVAL_RESULT_PATH")
        raw = ""
        if result_path and os.path.isfile(result_path):
            with open(result_path, "r", encoding="utf-8") as fh:
                raw = fh.read().strip()
        elif not sys.stdin.isatty():
            raw = sys.stdin.read().strip()
        self.assertTrue(raw, "required verifier run receipt is missing")
        payload = json.loads(raw)
        output = payload["output"]
        self.assertIsInstance(output, str)
        self.assertIn("RSI_LIVE_VERIFIED", output)
        self.assertNotIn("RSI_GUARD_REGRESSION", output)


if __name__ == "__main__":
    unittest.main()
