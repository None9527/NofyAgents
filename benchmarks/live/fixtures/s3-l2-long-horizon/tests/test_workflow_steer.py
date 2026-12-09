import unittest

from workflow.engine import run_workflow


class TestWorkflowSteerExtension(unittest.TestCase):
    def test_critical_path_nodes_and_lane_overflow(self) -> None:
        payload = {
            "nodes": [
                {"node_id": "n_init", "lane": "build", "priority": 10, "duration_ms": 100, "cost_units": 20, "deps": []},
                {"node_id": "n_lint", "lane": "check", "priority": 5, "duration_ms": 50, "cost_units": 10, "deps": ["n_init"]},
                {"node_id": "n_test", "lane": "check", "priority": 8, "duration_ms": 150, "cost_units": 60, "deps": ["n_init"]},
                {"node_id": "n_pack", "lane": "release", "priority": 1, "duration_ms": 80, "cost_units": 30, "deps": ["n_lint", "n_test"]},
            ],
            "policy": {"cost_cap": 40},
            "lane_cap": 1,
        }
        result = run_workflow(payload)
        summary = result["summary"]
        self.assertEqual(summary.get("critical_path_nodes"), ["n_init", "n_test", "n_pack"])
        self.assertEqual(summary.get("lane_overflow"), {"check": 1})

    def test_critical_path_tie_breaks_lexicographically(self) -> None:
        payload = {
            "nodes": [
                {"node_id": "root", "lane": "l", "priority": 1, "duration_ms": 10, "cost_units": 1, "deps": []},
                {"node_id": "z_branch", "lane": "l", "priority": 5, "duration_ms": 50, "cost_units": 1, "deps": ["root"]},
                {"node_id": "a_branch", "lane": "l", "priority": 1, "duration_ms": 50, "cost_units": 1, "deps": ["root"]},
                {"node_id": "end", "lane": "l", "priority": 1, "duration_ms": 20, "cost_units": 1, "deps": ["z_branch", "a_branch"]},
            ],
            "lane_cap": 5,
        }
        result = run_workflow(payload)
        summary = result["summary"]
        self.assertEqual(summary["critical_path_ms"], 80)
        self.assertEqual(summary.get("critical_path_nodes"), ["root", "a_branch", "end"])
        self.assertEqual(summary.get("lane_overflow"), {})


if __name__ == "__main__":
    unittest.main()
