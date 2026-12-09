import unittest

from app.policy_ranker import rank_releases


class TestPolicyRanker(unittest.TestCase):
    def test_composite_score_and_ascending_id_tie_break(self) -> None:
        candidates = [
            # score = 95 - 15*1.0 - 10*1.0 = 70.0
            {"release_id": "rel-b", "pass_rate": 0.95, "latency_ratio": 1.0, "token_ratio": 1.0},
            # score = 95 - 15*1.0 - 10*1.0 = 70.0 (tie -> rel-a before rel-b)
            {"release_id": "rel-a", "pass_rate": 0.95, "latency_ratio": 1.0, "token_ratio": 1.0},
            # score = 100 - 15*1.0 - 10*0.5 = 80.0 (highest)
            {"release_id": "rel-fast", "pass_rate": 1.0, "latency_ratio": 1.0, "token_ratio": 0.5},
            # score = 100 - 15*1.0 - 10*2.5 = 60.0 (penalized by high token_ratio)
            {"release_id": "rel-bloated", "pass_rate": 1.0, "latency_ratio": 1.0, "token_ratio": 2.5},
        ]
        self.assertEqual(
            rank_releases(candidates),
            ["rel-fast", "rel-a", "rel-b", "rel-bloated"],
        )

    def test_invalid_bounds_rejected(self) -> None:
        with self.assertRaises(ValueError):
            rank_releases([{"release_id": "", "pass_rate": 0.9, "latency_ratio": 1.0, "token_ratio": 1.0}])
        with self.assertRaises(ValueError):
            rank_releases([{"release_id": "r1", "pass_rate": 1.2, "latency_ratio": 1.0, "token_ratio": 1.0}])
        with self.assertRaises(ValueError):
            rank_releases([{"release_id": "r2", "pass_rate": -0.1, "latency_ratio": 1.0, "token_ratio": 1.0}])
        with self.assertRaises(ValueError):
            rank_releases([{"release_id": "r3", "pass_rate": 0.8, "latency_ratio": -0.5, "token_ratio": 1.0}])
        with self.assertRaises(ValueError):
            rank_releases([{"release_id": "r4", "pass_rate": 0.8, "latency_ratio": 1.0, "token_ratio": -0.2}])


if __name__ == "__main__":
    unittest.main()
