import unittest

from workflow.engine import run_workflow
from workflow.parser import parse_nodes, parse_policy


class TestWorkflowBase(unittest.TestCase):
    def test_diamond_dag_policy_and_critical_path(self) -> None:
        payload = {
            "nodes": [
                {"node_id": "n_pack", "lane": "release", "priority": 1, "duration_ms": 80, "cost_units": 30, "deps": ["n_lint", "n_test"], "tags": ["core"]},
                {"node_id": "n_lint", "lane": "check", "priority": 5, "duration_ms": 50, "cost_units": 10, "deps": ["n_init"], "tags": ["core"]},
                {"node_id": "n_test", "lane": "check", "priority": 8, "duration_ms": 150, "cost_units": 60, "deps": ["n_init"], "tags": ["core"]},
                {"node_id": "n_exp_child", "lane": "lab", "priority": 2, "duration_ms": 30, "cost_units": 10, "deps": ["n_exp"], "tags": ["core"]},
                {"node_id": "n_exp", "lane": "lab", "priority": 9, "duration_ms": 40, "cost_units": 15, "deps": ["n_init"], "tags": ["experimental"]},
                {"node_id": "n_init", "lane": "build", "priority": 10, "duration_ms": 100, "cost_units": 20, "deps": [], "tags": ["core"]},
            ],
            "policy": {
                "forbidden_tags": ["experimental"],
                "cost_cap": 40,
            },
        }
        result = run_workflow(payload)
        self.assertEqual(result["order"], ["n_init", "n_test", "n_lint", "n_pack"])
        self.assertEqual(result["skipped"], ["n_exp", "n_exp_child"])
        self.assertEqual(
            result["costs"],
            {"n_init": 20, "n_test": 40, "n_lint": 10, "n_pack": 30},
        )
        summary = result["summary"]
        self.assertEqual(summary["total_scheduled"], 4)
        self.assertEqual(summary["skipped_count"], 2)
        self.assertEqual(summary["critical_path_ms"], 330)
        self.assertEqual(summary["total_cost_units"], 100)
        self.assertEqual(summary["per_lane"], {"build": 1, "check": 2, "release": 1})

    def test_validation_rejects_duplicates_unknown_deps_and_cycles(self) -> None:
        with self.assertRaises(ValueError):
            parse_nodes([
                {"node_id": "a", "lane": "l", "priority": 1, "duration_ms": 10, "cost_units": 1},
                {"node_id": "a", "lane": "l", "priority": 2, "duration_ms": 10, "cost_units": 1},
            ])
        with self.assertRaises(ValueError):
            parse_nodes([
                {"node_id": "a", "lane": "l", "priority": 1, "duration_ms": 10, "cost_units": 1, "deps": ["missing"]},
            ])
        with self.assertRaises(ValueError):
            parse_nodes([
                {"node_id": "a", "lane": "l", "priority": 1, "duration_ms": 10, "cost_units": 1, "deps": ["b"]},
                {"node_id": "b", "lane": "l", "priority": 1, "duration_ms": 10, "cost_units": 1, "deps": ["a"]},
            ])
        with self.assertRaises(ValueError):
            parse_nodes([
                {"node_id": "a", "lane": "l", "priority": 1, "duration_ms": -5, "cost_units": 1},
            ])
        with self.assertRaises(ValueError):
            parse_policy({"cost_cap": -1})

    def test_ready_tie_breaking_uses_priority_desc_then_node_id_asc(self) -> None:
        payload = {
            "nodes": [
                {"node_id": "t_b", "lane": "ci", "priority": 5, "duration_ms": 10, "cost_units": 1},
                {"node_id": "t_a", "lane": "ci", "priority": 5, "duration_ms": 10, "cost_units": 1},
                {"node_id": "t_c", "lane": "ci", "priority": 9, "duration_ms": 10, "cost_units": 1},
            ],
        }
        result = run_workflow(payload)
        self.assertEqual(result["order"], ["t_c", "t_a", "t_b"])


if __name__ == "__main__":
    unittest.main()
