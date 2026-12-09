import importlib
import unittest


class TestWorkflowBranchExporter(unittest.TestCase):
    def test_branch_exporter_module_formats_summary(self) -> None:
        exporter = importlib.import_module("workflow.exporter")
        sample = {
            "order": ["n_init", "n_test"],
            "skipped": ["n_exp"],
            "summary": {
                "total_scheduled": 2,
                "skipped_count": 1,
                "critical_path_ms": 250,
                "total_cost_units": 60,
                "per_lane": {"build": 1, "check": 1},
            },
        }
        rendered = exporter.export_branch_summary(sample)
        self.assertIsInstance(rendered, str)
        self.assertIn("BRANCH_SUMMARY_V1", rendered)
        self.assertIn("critical_path_ms=250", rendered)
        self.assertIn("total_cost_units=60", rendered)
        self.assertIn("n_init -> n_test", rendered)


if __name__ == "__main__":
    unittest.main()
