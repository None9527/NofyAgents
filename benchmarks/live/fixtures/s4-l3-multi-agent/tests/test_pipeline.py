import unittest

from pipeline.analyzer import analyze_tenants
from pipeline.ingestor import ingest_jsonl
from pipeline.synthesizer import build_anomaly_report


class TestMultiAgentPipeline(unittest.TestCase):
    def test_ingestor_validates_and_quarantines_malformed(self) -> None:
        lines = [
            '{"tenant": " acme ", "ok": true, "latency_ms": 40}',
            "   ",
            "{not-valid-json",
            '{"tenant": "acme", "ok": "yes", "latency_ms": 10}',
            '{"tenant": "", "ok": false, "latency_ms": 20}',
            '{"tenant": "beta", "ok": false, "latency_ms": -5}',
            '{"tenant": "beta", "ok": false, "latency_ms": 180}',
        ]
        valid, quarantined = ingest_jsonl(lines)
        self.assertEqual(len(valid), 2)
        self.assertEqual(valid[0], {"tenant": "acme", "ok": True, "latency_ms": 40})
        self.assertEqual(valid[1], {"tenant": "beta", "ok": False, "latency_ms": 180})
        self.assertEqual(len(quarantined), 4)
        self.assertIn("{not-valid-json", quarantined)

    def test_analyzer_nearest_rank_p95_and_error_rate_bps(self) -> None:
        records = [
            {"tenant": "alpha", "ok": True, "latency_ms": 10},
            {"tenant": "alpha", "ok": True, "latency_ms": 20},
            {"tenant": "alpha", "ok": True, "latency_ms": 30},
            {"tenant": "beta", "ok": True, "latency_ms": 50},
            {"tenant": "beta", "ok": False, "latency_ms": 300},
            {"tenant": "beta", "ok": True, "latency_ms": 80},
            {"tenant": "beta", "ok": True, "latency_ms": 90},
        ]
        stats = analyze_tenants(records, alert_error_bps=2000)
        self.assertEqual(
            stats["alpha"],
            {"count": 3, "errors": 0, "error_rate_bps": 0, "p95_ms": 30, "alert": False},
        )
        # beta: 1/4 = 2500 bps > 2000 -> alert True; latencies=[50,80,90,300], ceil(0.95*4)=4 -> 300
        self.assertEqual(
            stats["beta"],
            {"count": 4, "errors": 1, "error_rate_bps": 2500, "p95_ms": 300, "alert": True},
        )

    def test_synthesizer_end_to_end(self) -> None:
        lines = [
            '{"tenant": "svc-a", "ok": true, "latency_ms": 15}',
            '{"tenant": "svc-a", "ok": true, "latency_ms": 25}',
            '{"tenant": "svc-b", "ok": false, "latency_ms": 210}',
            '{"tenant": "svc-b", "ok": true, "latency_ms": 45}',
            '{"tenant": "svc-b", "ok": true, "latency_ms": 55}',
            "corrupted-record",
        ]
        report = build_anomaly_report(lines, alert_error_bps=2000)
        self.assertEqual(report["total_valid"], 5)
        self.assertEqual(report["quarantined_count"], 1)
        # svc-b: 1/3 = 3333 bps > 2000 -> alerting
        self.assertEqual(report["alerting_tenants"], ["svc-b"])
        self.assertEqual(report["tenants"]["svc-a"]["p95_ms"], 25)
        self.assertEqual(report["tenants"]["svc-b"]["p95_ms"], 210)


if __name__ == "__main__":
    unittest.main()
