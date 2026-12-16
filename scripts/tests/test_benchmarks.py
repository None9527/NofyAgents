"""Unit tests for scripts/run-benchmarks.py: suite validation, Top-N friction clustering,
baseline regression interception, and live-mode HTTP orchestration."""
from __future__ import annotations

import contextlib
import copy
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import io
import json
import os
from pathlib import Path
import socket
import tempfile
import threading
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT_PATH = ROOT / "scripts" / "run-benchmarks.py"

SPEC = importlib.util.spec_from_file_location("run_benchmarks", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
bench = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench)


class TestBenchmarkSuiteValidation(unittest.TestCase):
    def test_collection_window_covers_serial_cases_verifiers_and_both_arms(self) -> None:
        request = {"case_timeout_ms": 45_000, "cases": [
            {"verifier":{"timeout_ms":15_000}}, {"timeout_ms":30_000,"verifier":{"program":"python3"}},
        ]}
        self.assertEqual(bench.suite_poll_timeout(request, {}), 310.0)
        self.assertEqual(bench.suite_poll_timeout(request, {"baseline_release":"active"}), 440.0)
        self.assertEqual(bench.suite_poll_timeout(dict(request, baseline_release="paired"), {}), 440.0)
        self.assertEqual(bench.parse_args(["--mode","live","--poll-timeout-sec","9"]).poll_timeout_sec, 9)

    def test_frozen_repo_suites_and_fixtures_are_valid_and_in_sync(self) -> None:
        errors = bench.validate_all_suites()
        self.assertEqual(errors, [], f"unexpected suite validation errors: {errors}")

    def test_rejects_bad_protocol_duplicate_case_trailing_slash_and_fixture_drift(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_root = Path(tmp)
            fixture_dir = tmp_root / "fixtures" / "demo-suite"
            fixture_dir.mkdir(parents=True)
            (fixture_dir / "app.py").write_text("x = 1\n", encoding="utf-8")

            suite_path = tmp_root / "demo-suite.eval.json"
            bad_suite = {
                "protocol": "nofy.eval/v0",
                "system": "omni",
                "program": "main",
                "candidate_release": "not-a-digest",
                "cases": [
                    {
                        "id": "dup",
                        "workspace": {
                            "files": {"app.py": "x = 2\n"},
                            "readonly_paths": ["tests/"],
                        },
                        "verifier": {"program": "", "timeout_ms": 10},
                    },
                    {
                        "id": "dup",
                    },
                ],
            }
            suite_path.write_text(json.dumps(bad_suite), encoding="utf-8")
            _, errors = bench.validate_suite_file(
                suite_path, fixtures_root=tmp_root / "fixtures"
            )
            joined = "\n".join(errors)
            self.assertIn("expected protocol", joined)
            self.assertIn("64-character hex digest", joined)
            self.assertIn("duplicate case id", joined)
            self.assertIn("readonly_paths", joined)
            self.assertIn("drifted", joined)
            self.assertIn("verifier missing", joined)
            self.assertIn("timeout_ms", joined)


class TestFrictionRootCauseAggregator(unittest.TestCase):
    def test_classifies_all_six_canonical_friction_categories_and_clusters_top_n(self) -> None:
        diag = {
            "ab_summary": {
                "candidate_metrics": {"malformed_tool_calls": 2},
                "threshold_breaches": ["hard_redline: budget_exceeded on 1 case(s)"],
            },
            "failed_cases": [
                {
                    "case_id": "c-schema",
                    "failure_class": "assertion_failed",
                    "trace_anomalies": ["malformed_tool_calls=1"],
                    "actionable_hints": [],
                    "assertion_diffs": [],
                },
                {
                    "case_id": "c-approval",
                    "failure_class": "run_failed",
                    "trace_anomalies": ["paused waiting on apr_1234567890abcdef"],
                    "actionable_hints": ["approval loop detected"],
                    "assertion_diffs": [{"kind": "status", "actual": "paused"}],
                },
                {
                    "case_id": "c-sandbox",
                    "failure_class": "isolation_unavailable",
                    "trace_anomalies": [],
                    "actionable_hints": [],
                    "verifier_failure": {
                        "stderr_tail": "isolation_unavailable: landlock unavailable"
                    },
                },
                {
                    "case_id": "c-stall",
                    "failure_class": "run_timeout",
                    "trace_anomalies": ["subagent stall on work_run"],
                    "actionable_hints": ["cancel stalled subagent"],
                },
                {
                    "case_id": "l1-fix-ledger-and-parser",
                    "failure_class": "run_timeout",
                    "assertion_diffs": [{"kind": "timeout", "actual": "timed_out"}],
                    "actionable_hints": ["reduce loop steps or increase case timeout_ms"],
                },
                {
                    "case_id": "l3-parallel-subagent-merge",
                    "failure_class": "run_failed",
                    "assertion_diffs": [{"kind": "status", "actual": "paused"}],
                    "actionable_hints": [
                        "run paused awaiting model retry or reconciliation; not auto-approved",
                    ],
                },
                {
                    "case_id": "c-verify-1",
                    "failure_class": "verifier_failed",
                    "verifier_failure": {
                        "exit_code": 1,
                        "failed_tests": ["test_ledger"],
                        "stderr_tail": "AssertionError: 1 != 2",
                    },
                },
                {
                    "case_id": "c-verify-2",
                    "failure_class": "verifier_failed",
                    "verifier_failure": {
                        "exit_code": 1,
                        "failed_tests": ["test_parser"],
                        "stderr_tail": "AssertionError: csv mismatch",
                    },
                },
            ],
        }
        events = bench.classify_diagnosis_friction("l1-coding-basics", diag)
        categories_seen = {ev["category"] for ev in events}
        self.assertEqual(categories_seen, set(bench.FRICTION_CATEGORIES))
        self.assertEqual(
            [e["category"] for e in events if e["case_id"] == "l1-fix-ledger-and-parser"],
            ["timeout"],
        )
        self.assertEqual(
            [e["category"] for e in events if e["case_id"] == "c-stall"],
            ["subagent_stall"],
        )
        self.assertEqual(
            [e["category"] for e in events if e["case_id"] == "l3-parallel-subagent-merge"],
            ["recovery_required"],
        )

        # isolation_unavailable with verifier_failure must count ONLY as sandbox_false_positive,
        # never double-counted into verifier_failed.
        sandbox_events = [ev for ev in events if ev["case_id"] == "c-sandbox"]
        self.assertEqual(
            [ev["category"] for ev in sandbox_events],
            ["sandbox_false_positive"],
            f"isolation_unavailable must not double-count into verifier_failed: {sandbox_events}",
        )
        verifier_events = [ev for ev in events if ev["category"] == "verifier_failed"]
        self.assertEqual(
            sorted(ev["case_id"] for ev in verifier_events),
            ["c-verify-1", "c-verify-2"],
        )

        top3 = bench.aggregate_friction_root_causes(events, top_n=3)
        self.assertEqual(len(top3), 3)
        self.assertEqual(top3[0]["rank"], 1)
        self.assertGreaterEqual(top3[0]["count"], top3[1]["count"])
        self.assertGreaterEqual(top3[1]["count"], top3[2]["count"])
        self.assertTrue(all(0.0 < item["share"] <= 1.0 for item in top3))


class TestBaselineRegressionInterception(unittest.TestCase):
    def _clean_report(self) -> dict:
        return json.loads(bench.DEFAULT_BASELINE.read_text(encoding="utf-8"))

    def test_missing_malformed_or_contradictory_evidence_blocks_comparison_and_update(self):
        base = self._clean_report()
        for field in ["zero_regression_violations", "orphan_process_count", "budget_accounting_error", "tool_schema_error_rate"]:
            report = copy.deepcopy(base)
            del report["summary"][field]
            self.assertTrue(bench.compare_against_baseline(report, base), field)
            self.assertTrue(bench.validate_baseline_update_invariants(report), field)
        for change in [
            lambda r: r["summary"].update(passed_cases=0),
            lambda r: r["summary"].update(crash_recovery_parity=float("nan")),
            lambda r: r["suites"][0].pop("budget_accounting_error"),
            lambda r: r["suites"][0].update(confirmed_input_tokens=True),
            lambda r: r["suites"][0].update(expected_input_tokens=-1),
            lambda r: r["suites"][0]["checks"].pop("approval_short_id_preserved"),
            lambda r: r["suites"].append(r["suites"][0]),
        ]:
            report = copy.deepcopy(base)
            change(report)
            self.assertTrue(bench.compare_against_baseline(report, base))
            self.assertTrue(bench.validate_baseline_update_invariants(report))

    def test_clean_report_passes_baseline_reconciliation(self) -> None:
        base = self._clean_report()
        report = copy.deepcopy(base)
        self.assertEqual(bench.compare_against_baseline(report, base), [])

    def test_intercepts_every_hard_redline_and_suite_regression(self) -> None:
        base = self._clean_report()

        cases = [
            ("sandbox_unverified", lambda r: r.__setitem__("sandbox_verified", False)),
            ("resolved_rate", lambda r: r["summary"].__setitem__("resolved_rate", 0.85)),
            ("zero_regression", lambda r: r["summary"].__setitem__("zero_regression_violations", 1)),
            ("orphan_process", lambda r: r["summary"].__setitem__("orphan_process_count", 1)),
            ("schema_error", lambda r: r["summary"].__setitem__("tool_schema_error_rate", 0.05)),
            ("diagnosis_cap", lambda r: r["summary"].__setitem__("max_diagnosis_bytes", 9000)),
            ("budget_err", lambda r: r["summary"].__setitem__("budget_accounting_error", 5)),
            ("recovery_parity", lambda r: r["summary"].__setitem__("crash_recovery_parity", 0.5)),
            ("token_bloat", lambda r: r["suites"][0].__setitem__("total_confirmed_tokens", 1200)),
            ("check_flip", lambda r: r["suites"][0]["checks"].__setitem__("sandbox_unittest_passed", False)),
            ("missing_suite", lambda r: r["suites"].clear()),
        ]
        for label, mutate in cases:
            with self.subTest(label=label):
                mutated = copy.deepcopy(base)
                mutate(mutated)
                violations = bench.compare_against_baseline(mutated, base)
                self.assertTrue(
                    len(violations) >= 1,
                    f"expected regression violation for {label}, got none",
                )

    def test_update_baseline_hard_validator_requires_all_four_suites_and_checks(self) -> None:
        # Real omni.json baseline satisfies all update invariants.
        real_baseline = json.loads(bench.DEFAULT_BASELINE.read_text(encoding="utf-8"))
        self.assertEqual(bench.validate_baseline_update_invariants(real_baseline), [])

        # Missing suites (only L1 present) must be refused.
        partial = self._clean_report()
        partial["suites"] = partial["suites"][:1]
        violations_partial = bench.validate_baseline_update_invariants(partial)
        self.assertTrue(any("missing required frozen suite" in v for v in violations_partial))

        # Unverified sandbox, failed check, or budget error on a suite must be refused.
        for label, mutate in [
            ("sandbox_false", lambda r: r.__setitem__("sandbox_verified", False)),
            ("suite_verdict_rejected", lambda r: r["suites"][0].__setitem__("verdict", "rejected")),
            ("suite_diag_too_big", lambda r: r["suites"][0].__setitem__("diagnosis_bytes", 8193)),
            ("suite_budget_err", lambda r: r["suites"][0].__setitem__("budget_accounting_error", 1)),
            (
                "suite_check_false",
                lambda r: r["suites"][0]["checks"].__setitem__("sandbox_unittest_passed", False),
            ),
        ]:
            with self.subTest(label=label):
                mutated = copy.deepcopy(real_baseline)
                mutate(mutated)
                errs = bench.validate_baseline_update_invariants(mutated)
                self.assertTrue(len(errs) >= 1, f"expected update refusal for {label}")

    def test_repo_omni_baseline_exists_and_declares_deterministic_replay(self) -> None:
        baseline_path = bench.DEFAULT_BASELINE
        self.assertTrue(baseline_path.is_file(), f"missing baseline {baseline_path}")
        data = json.loads(baseline_path.read_text(encoding="utf-8"))
        self.assertEqual(data.get("mode"), "deterministic_replay")
        self.assertTrue(data.get("sandbox_verified"))
        self.assertEqual(data["summary"]["resolved_rate"], 1.0)
        self.assertEqual(data["summary"]["orphan_process_count"], 0)
        self.assertEqual(data["summary"]["budget_accounting_error"], 0)
        self.assertEqual(data["summary"]["crash_recovery_parity"], 1.0)
        self.assertLessEqual(data["summary"]["max_diagnosis_bytes"], 8192)
        self.assertEqual(len(data["suites"]), 4)


class _EvidenceHttpHandler(BaseHTTPRequestHandler):
    input_per_run, output_per_run, verifier_ok = 60, 40, True
    case_ids = ("l1-fix-ledger-and-parser", "l1-targeted-parser-edit")

    def evidence(self):
        i, o = self.input_per_run, self.output_per_run
        if "include_cases=true" in self.path:
            eval_id = self.path.split("/")[-1].split("?")[0]
            return {"eval_id": eval_id, "cases": [
                {"case_id": cid, "run_id": cid, "passed": self.verifier_ok,
                 "metrics": {"confirmed_input_tokens": i, "confirmed_output_tokens": o, "total_confirmed_tokens": i + o},
                 "verifier": {"exit_code": 0 if self.verifier_ok else None, "isolation_unavailable": not self.verifier_ok}}
                for cid in self.case_ids]}
        if self.path.startswith("/api/v1/runs/"):
            rid = self.path.split("/")[4]
            logical = json.dumps(["model", "thread", rid, 1], separators=(",", ":"))
            info = {"provider": {"governance": {"attempts": 1, "operation_id": logical}}}
            return {"events": [{"cursor": 1, "scope": {"run_id": rid, "root_run_id": rid},
                                "event": {"type": "model_usage", "info": info, "input_tokens": i, "output_tokens": o}}]}
        return None

    def send_ledgers(self, request):
        zero = dict.fromkeys(("input_tokens", "output_tokens", "model_calls", "tool_calls", "child_calls", "steps"), 0)
        used = dict(zero, input_tokens=self.input_per_run, output_tokens=self.output_per_run, model_calls=1, steps=1)
        rows = [{"spec": {"scope": {"root_run_id": cid}}, "used": used, "reserved": zero,
                 "active_operations": 0, "active_children": 0, "operation_count": 1} for cid in self.case_ids]
        page = {"ledgers": rows}
        if request.get("action") == "operations":
            rid = request["params"]["root_run_id"]
            logical = json.dumps(["model", "thread", rid, 1], separators=(",", ":"))
            op = {"id": json.dumps([logical, 0], separators=(",", ":")), "activity": "operation",
                  "reserve": used, "used": used, "outcome": "completed",
                  "response_input": self.input_per_run, "response_output": self.output_per_run}
            summary = next(row for row in rows if row["spec"]["scope"] == request["params"])
            page = {"protocol": "nofy.budget-operations/v1", "summary": summary, "operations": [op], "next": None}
        raw = json.dumps(page).encode()
        self.send_response(200)
        self.end_headers()
        self.wfile.write(raw)


class TestLiveModeRunner(unittest.TestCase):
    def test_live_mode_submits_polls_and_reports_via_http(self) -> None:
        release_digest = "a" * 64
        seen_paths: list[str] = []

        class MockNofyd(_EvidenceHttpHandler):
            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

            def do_GET(self) -> None:  # noqa: N802
                seen_paths.append(self.path)
                if self.headers.get("Authorization") != "Bearer live-test-token":
                    self.send_response(401)
                    self.end_headers()
                    return
                if self.evidence() is not None:
                    payload = self.evidence()
                elif self.path.startswith("/api/v1/releases?"):
                    payload = {"active": {"release": release_digest}}
                elif self.path.startswith("/api/v1/evals/"):
                    eval_id = self.path.split("/api/v1/evals/", 1)[1].split("?", 1)[0]
                    payload = {
                        "protocol": "nofy.eval_report/v1",
                        "eval_id": eval_id,
                        "verdict": "passed",
                        "stage": "completed",
                        "ab_summary": {
                            "zero_regression_violations": 0,
                            "total_cases": 2,
                            "candidate_passed": 2,
                            "candidate_pass_rate": 1.0,
                            "candidate_metrics": {
                                "confirmed_input_tokens": 120,
                                "confirmed_output_tokens": 80,
                                "total_confirmed_tokens": 200,
                                "steps": 4,
                                "tool_calls": 3,
                                "tool_errors": 0,
                                "malformed_tool_calls": 0,
                                "wall_ms": 250,
                            },
                        },
                        "failed_cases": [],
                    }
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_POST(self) -> None:  # noqa: N802
                seen_paths.append(self.path)
                if self.headers.get("Authorization") != "Bearer live-test-token":
                    self.send_response(401)
                    self.end_headers()
                    return
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                if self.path == "/api/v1/resources/inspect":
                    self.send_ledgers(body)
                    return
                if body.get("protocol") != "nofy.eval/v1" or body.get("candidate_release") != release_digest:
                    self.send_response(422)
                    self.end_headers()
                    return
                raw = json.dumps({"eval_id": body["eval_id"], "status": "queued"}).encode("utf-8")
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = ThreadingHTTPServer(("127.0.0.1", 0), MockNofyd)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                report_out = Path(tmp) / "live-report.json"
                os.environ["NOFY_TEST_LIVE_TOKEN"] = "live-test-token"
                try:
                    rc = bench.main(
                        [
                            "--mode",
                            "live",
                            "--endpoint",
                            f"http://127.0.0.1:{port}",
                            "--token-env",
                            "NOFY_TEST_LIVE_TOKEN",
                            "--suite",
                            str(ROOT / "benchmarks/suites/l1-coding-basics.eval.json"),
                            "--report-out",
                            str(report_out),
                        ]
                    )
                finally:
                    os.environ.pop("NOFY_TEST_LIVE_TOKEN", None)
                self.assertEqual(rc, 0)
                saved = json.loads(report_out.read_text(encoding="utf-8"))
                self.assertEqual(saved["mode"], "live")
                self.assertTrue(saved["sandbox_verified"])
                self.assertEqual(saved["summary"]["resolved_rate"], 1.0)
                self.assertEqual(saved["summary"]["budget_accounting_error"], 0)
                self.assertEqual(saved["suites"][0]["verdict"], "passed")
                self.assertTrue(any(p.startswith("/api/v1/evals") for p in seen_paths))
        finally:
            server.shutdown()
            server.server_close()

    def test_live_mode_reports_isolation_unavailable_and_real_budget_accounting_error(self) -> None:
        release_digest = "b" * 64
        secret_token = "super-secret-live-token-xyz"

        class DegradedNofyd(_EvidenceHttpHandler):
            input_per_run, output_per_run, verifier_ok = 50, 25, False

            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

            def do_GET(self) -> None:  # noqa: N802
                if self.headers.get("Authorization") != f"Bearer {secret_token}":
                    self.send_response(401)
                    self.end_headers()
                    return
                if self.evidence() is not None:
                    payload = self.evidence()
                elif self.path.startswith("/api/v1/releases?"):
                    payload = {"active": {"release": release_digest}}
                elif self.path.startswith("/api/v1/evals/"):
                    eval_id = self.path.split("/api/v1/evals/", 1)[1].split("?", 1)[0]
                    payload = {
                        "protocol": "nofy.eval_report/v1",
                        "eval_id": eval_id,
                        "verdict": "rejected",
                        "stage": "completed",
                        "primary_failure_class": "isolation_unavailable",
                        "ab_summary": {
                            "zero_regression_violations": 0,
                            "total_cases": 2,
                            "candidate_passed": 0,
                            "candidate_pass_rate": 0.0,
                            "threshold_breaches": ["hard_redline: isolation_unavailable on 2 case(s)"],
                            "candidate_metrics": {
                                "confirmed_input_tokens": 100,
                                "confirmed_output_tokens": 50,
                                "total_confirmed_tokens": 165,  # deliberate 15-token accounting drift
                                "steps": 2,
                                "tool_calls": 1,
                                "tool_errors": 0,
                                "malformed_tool_calls": 0,
                                "wall_ms": 100,
                            },
                        },
                        "failed_cases": [
                            {
                                "case_id": "l1-fix-ledger-and-parser",
                                "tags": ["zero_regression"],
                                "failure_class": "isolation_unavailable",
                                "verifier_failure": {
                                    "isolation_unavailable": True,
                                    "stderr_tail": "isolation_unavailable: landlock disabled",
                                },
                            }
                        ],
                    }
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_POST(self) -> None:  # noqa: N802
                if self.headers.get("Authorization") != f"Bearer {secret_token}":
                    self.send_response(401)
                    self.end_headers()
                    return
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                if self.path == "/api/v1/resources/inspect":
                    self.send_ledgers(body)
                    return
                raw = json.dumps({"eval_id": body["eval_id"], "status": "queued"}).encode("utf-8")
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = ThreadingHTTPServer(("127.0.0.1", 0), DegradedNofyd)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                report_out = Path(tmp) / "degraded-live.json"
                os.environ["NOFY_TEST_LIVE_TOKEN"] = secret_token
                try:
                    out_buf = io.StringIO()
                    err_buf = io.StringIO()
                    with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                        rc = bench.main(
                            [
                                "--mode",
                                "live",
                                "--endpoint",
                                f"http://127.0.0.1:{port}",
                                "--token-env",
                                "NOFY_TEST_LIVE_TOKEN",
                                "--suite",
                                str(ROOT / "benchmarks/suites/l1-coding-basics.eval.json"),
                                "--report-out",
                                str(report_out),
                            ]
                        )
                finally:
                    os.environ.pop("NOFY_TEST_LIVE_TOKEN", None)
                self.assertEqual(rc, 1)
                self.assertNotIn(secret_token, out_buf.getvalue())
                self.assertNotIn(secret_token, err_buf.getvalue())
                saved = json.loads(report_out.read_text(encoding="utf-8"))
                self.assertIsNone(saved["summary"]["crash_recovery_parity"])
                self.assertIsNone(saved["summary"]["orphan_process_count"])
                self.assertFalse(saved["sandbox_verified"])
                self.assertFalse(saved["suites"][0]["sandbox_verified"])
                self.assertEqual(saved["suites"][0]["budget_accounting_error"], 15)
                self.assertEqual(saved["summary"]["budget_accounting_error"], 15)
                cats = [item["category"] for item in saved["top_friction_root_causes"]]
                self.assertEqual(cats, ["sandbox_false_positive"])
        finally:
            server.shutdown()
            server.server_close()

    def test_live_mode_handles_401_500_and_network_errors_with_zero_token_leakage(self) -> None:
        secret_token = "ultra-secret-bearer-token-987654321"
        release_digest = "c" * 64

        for status_code in (401, 500):
            with self.subTest(http_status=status_code):
                class ErrorNofyd(BaseHTTPRequestHandler):
                    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                        return

                    def do_GET(self) -> None:  # noqa: N802
                        # Hostile server echoes the bearer token back in its error body.
                        auth_hdr = self.headers.get("Authorization", "")
                        raw = json.dumps({"error": f"rejected auth={auth_hdr}"}).encode("utf-8")
                        self.send_response(status_code)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(raw)))
                        self.end_headers()
                        self.wfile.write(raw)

                    def do_POST(self) -> None:  # noqa: N802
                        auth_hdr = self.headers.get("Authorization", "")
                        raw = json.dumps({"error": f"boom auth={auth_hdr}"}).encode("utf-8")
                        self.send_response(status_code)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(raw)))
                        self.end_headers()
                        self.wfile.write(raw)

                server = ThreadingHTTPServer(("127.0.0.1", 0), ErrorNofyd)
                port = server.server_address[1]
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                try:
                    os.environ["NOFY_TEST_LIVE_TOKEN"] = secret_token
                    out_buf = io.StringIO()
                    err_buf = io.StringIO()
                    try:
                        with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                            rc = bench.main(
                                [
                                    "--mode",
                                    "live",
                                    "--endpoint",
                                    f"http://127.0.0.1:{port}",
                                    "--token-env",
                                    "NOFY_TEST_LIVE_TOKEN",
                                    "--candidate-release",
                                    release_digest,
                                    "--suite",
                                    str(ROOT / "benchmarks/suites/l1-coding-basics.eval.json"),
                                ]
                            )
                    finally:
                        os.environ.pop("NOFY_TEST_LIVE_TOKEN", None)
                    self.assertNotEqual(rc, 0)
                    self.assertNotIn(secret_token, out_buf.getvalue())
                    self.assertNotIn(secret_token, err_buf.getvalue())
                    self.assertIn("[REDACTED]", err_buf.getvalue())
                finally:
                    server.shutdown()
                    server.server_close()

        # Unreachable endpoint (closed loopback port) must exit cleanly without traceback or token leak.
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            closed_port = sock.getsockname()[1]

        os.environ["NOFY_TEST_LIVE_TOKEN"] = secret_token
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                rc = bench.main(
                    [
                        "--mode",
                        "live",
                        "--endpoint",
                        f"http://127.0.0.1:{closed_port}",
                        "--token-env",
                        "NOFY_TEST_LIVE_TOKEN",
                        "--candidate-release",
                        release_digest,
                        "--suite",
                        str(ROOT / "benchmarks/suites/l1-coding-basics.eval.json"),
                    ]
                )
        finally:
            os.environ.pop("NOFY_TEST_LIVE_TOKEN", None)
        self.assertEqual(rc, 1)
        self.assertNotIn(secret_token, out_buf.getvalue())
        self.assertNotIn(secret_token, err_buf.getvalue())
        self.assertIn("transport error", err_buf.getvalue())


if __name__ == "__main__":
    unittest.main()
