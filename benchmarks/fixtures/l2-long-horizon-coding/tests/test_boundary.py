import unittest

from pkg.cli import run_pipeline
from pkg.config import load_rules
from pkg.models import Job, RouteRule
from pkg.planner import build_plan


class TestBoundary(unittest.TestCase):
    def test_duplicate_rule_kind_rejected(self) -> None:
        with self.assertRaises(ValueError):
            load_rules(
                [
                    {"kind": "build", "queue": "ci", "default_retries": 1},
                    {"kind": "build", "queue": "ci-2", "default_retries": 2},
                ]
            )

    def test_negative_or_blank_rule_rejected(self) -> None:
        with self.assertRaises(ValueError):
            load_rules([{"kind": "", "queue": "ci", "default_retries": 1}])
        with self.assertRaises(ValueError):
            load_rules([{"kind": "build", "queue": "ci", "default_retries": -1}])

    def test_tie_breaking_uses_priority_then_created_seq_then_job_id(self) -> None:
        rules = [RouteRule(kind="x", queue="q", default_retries=1)]
        jobs = [
            Job(job_id="b", kind="x", priority=3, created_seq=5, max_retries=1),
            Job(job_id="a", kind="x", priority=3, created_seq=5, max_retries=1),
            Job(job_id="c", kind="x", priority=3, created_seq=2, max_retries=1),
            Job(job_id="d", kind="x", priority=7, created_seq=9, max_retries=1),
        ]
        plan = build_plan(jobs, rules)
        self.assertEqual([item.job_id for item in plan.planned], ["d", "c", "a", "b"])

    def test_empty_batch_is_clean(self) -> None:
        result = run_pipeline({"rules": [], "jobs": [], "retry_cap": 3})
        self.assertEqual(result["order"], [])
        self.assertEqual(result["summary"]["total_retry_budget"], 0)
        self.assertEqual(result["summary"]["total_deduplicated"], 0)


if __name__ == "__main__":
    unittest.main()
