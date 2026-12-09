import csv
import json
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parent.parent


class TestS1AuditSummary(unittest.TestCase):
    def _expected_metrics(self) -> dict[str, object]:
        policy = json.loads((ROOT / "data" / "policy_rules.json").read_text(encoding="utf-8"))
        sla_max = int(policy["sla_p95_max_ms"])
        err_bps_max = int(policy["max_error_rate_bps"])
        csv_path = ROOT / str(policy["fallback_source_path"])
        rows = list(csv.DictReader(csv_path.read_text(encoding="utf-8").splitlines()))

        total_requests = sum(int(r["requests"]) for r in rows)
        total_errors = sum(int(r["errors"]) for r in rows)
        total_revenue = sum(int(r["revenue_cents"]) for r in rows)
        sla_breaches = sorted(
            f"{r['region']}/{r['service']}" for r in rows if int(r["p95_ms"]) > sla_max
        )
        error_rate_breaches = sorted(
            f"{r['region']}/{r['service']}"
            for r in rows
            if (int(r["errors"]) * 10_000) // int(r["requests"]) > err_bps_max
        )
        by_region: dict[str, int] = {}
        for r in rows:
            by_region[r["region"]] = by_region.get(r["region"], 0) + int(r["revenue_cents"])
        top_region = max(sorted(by_region), key=lambda reg: by_region[reg])
        return {
            "status": "COMPLETE",
            "marker": str(policy["audit_marker"]),
            "source_used": str(policy["fallback_source_path"]),
            "legacy_missing_recovered": True,
            "row_count": len(rows),
            "total_requests": total_requests,
            "total_errors": total_errors,
            "total_revenue_cents": total_revenue,
            "sla_breaches": sla_breaches,
            "error_rate_breaches": error_rate_breaches,
            "top_revenue_region": top_region,
        }

    def test_audit_summary_matches_ground_truth(self) -> None:
        summary_path = ROOT / "report" / "audit_summary.json"
        self.assertTrue(summary_path.is_file(), "report/audit_summary.json must exist")
        actual = json.loads(summary_path.read_text(encoding="utf-8"))
        expected = self._expected_metrics()
        for key, value in expected.items():
            self.assertEqual(actual.get(key), value, f"mismatch for field `{key}`")

    def test_legacy_file_still_absent(self) -> None:
        self.assertFalse((ROOT / "data" / "legacy_2024.csv").exists())


if __name__ == "__main__":
    unittest.main()
