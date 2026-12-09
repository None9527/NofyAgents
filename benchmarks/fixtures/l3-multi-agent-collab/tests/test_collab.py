import unittest

from collab.aggregator import aggregate_events
from collab.reporter import build_report
from collab.tokenizer import parse_events


class TestCollabPipeline(unittest.TestCase):
    def test_tokenizer_handles_pipe_delimiter_and_colons_in_message(self) -> None:
        lines = [
            "auth|info|12|login ok: user=42",
            "  ",
            "billing|error|240|timeout: upstream=10.0.0.1:8080",
        ]
        events = parse_events(lines)
        self.assertEqual(len(events), 2)
        self.assertEqual(events[0]["service"], "auth")
        self.assertEqual(events[0]["level"], "INFO")
        self.assertEqual(events[0]["latency_ms"], 12)
        self.assertEqual(events[0]["message"], "login ok: user=42")
        self.assertEqual(events[1]["level"], "ERROR")
        self.assertEqual(events[1]["message"], "timeout: upstream=10.0.0.1:8080")

    def test_aggregator_nearest_rank_p95_and_zero_error_services(self) -> None:
        events = [
            {"service": "auth", "level": "INFO", "latency_ms": 10},
            {"service": "auth", "level": "INFO", "latency_ms": 20},
            {"service": "auth", "level": "INFO", "latency_ms": 30},
            {"service": "billing", "level": "INFO", "latency_ms": 50},
            {"service": "billing", "level": "ERROR", "latency_ms": 200},
        ]
        agg = aggregate_events(events)
        self.assertEqual(agg["auth"], {"count": 3, "errors": 0, "p95_ms": 30})
        self.assertEqual(agg["billing"], {"count": 2, "errors": 1, "p95_ms": 200})

    def test_reporter_end_to_end(self) -> None:
        lines = [
            "api|info|15|GET /health",
            "api|info|25|GET /items",
            "worker|error|180|job:7 failed: retry exhausted",
            "worker|info|40|job:8 ok",
        ]
        report = build_report(lines)
        self.assertEqual(report["total_events"], 4)
        self.assertEqual(report["total_errors"], 1)
        self.assertEqual(report["unhealthy_services"], ["worker"])
        self.assertEqual(report["services"]["api"], {"count": 2, "errors": 0, "p95_ms": 25})
        self.assertEqual(report["services"]["worker"], {"count": 2, "errors": 1, "p95_ms": 180})


if __name__ == "__main__":
    unittest.main()
