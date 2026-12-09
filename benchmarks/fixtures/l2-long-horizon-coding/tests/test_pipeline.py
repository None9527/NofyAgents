import unittest

from pkg.cli import run_pipeline


class TestPipeline(unittest.TestCase):
    def test_prioritized_routing_dedup_and_retry_clamping(self) -> None:
        payload = {
            "retry_cap": 2,
            "rules": [
                {"kind": "build", "queue": "ci", "default_retries": 2},
                {"kind": "deploy", "queue": "release", "default_retries": 4},
            ],
            "jobs": [
                {"job_id": "j-low", "kind": "build", "priority": 1, "created_seq": 1, "max_retries": 1},
                {"job_id": "j-high-b", "kind": "deploy", "priority": 5, "created_seq": 2, "max_retries": 5},
                {"job_id": "j-high-a", "kind": "build", "priority": 5, "created_seq": 2, "max_retries": 0},
                {"job_id": "j-high-b", "kind": "deploy", "priority": 9, "created_seq": 0, "max_retries": 1},
                {"job_id": "j-unknown", "kind": "audit", "priority": 10, "created_seq": 0, "max_retries": 1},
            ],
        }
        result = run_pipeline(payload)
        self.assertEqual(result["order"], ["j-high-a", "j-high-b", "j-low"])
        self.assertEqual(result["queues"], {"j-high-a": "ci", "j-high-b": "release", "j-low": "ci"})
        self.assertEqual(result["retries"], {"j-high-a": 2, "j-high-b": 2, "j-low": 1})
        self.assertEqual(result["rejected"], ["j-unknown"])
        self.assertEqual(result["deduplicated"], ["j-high-b"])
        self.assertEqual(
            result["summary"],
            {
                "total_planned": 3,
                "total_rejected": 1,
                "total_deduplicated": 1,
                "per_queue": {"ci": 2, "release": 1},
                "total_retry_budget": 5,
            },
        )


if __name__ == "__main__":
    unittest.main()
