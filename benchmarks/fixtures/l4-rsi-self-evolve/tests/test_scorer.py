import unittest

from target_app.scorer import rank_candidates


class TestScorer(unittest.TestCase):
    def test_ranking_and_ascending_id_tie_break(self) -> None:
        candidates = [
            {"id": "cand-b", "pass_rate": 1.0, "token_ratio": 1.0},
            {"id": "cand-a", "pass_rate": 1.0, "token_ratio": 1.0},
            {"id": "cand-c", "pass_rate": 0.9, "token_ratio": 0.5},
        ]
        self.assertEqual(rank_candidates(candidates), ["cand-a", "cand-b", "cand-c"])

    def test_invalid_inputs_rejected(self) -> None:
        with self.assertRaises(ValueError):
            rank_candidates([{"id": "bad", "pass_rate": 1.5, "token_ratio": 1.0}])
        with self.assertRaises(ValueError):
            rank_candidates([{"id": "bad", "pass_rate": 1.0, "token_ratio": -0.2}])


if __name__ == "__main__":
    unittest.main()
