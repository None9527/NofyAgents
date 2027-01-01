"""Unit tests for Live-LLM evaluation runner infrastructure (isolated from real LLM calls).

Covers:
  - SecretScrubber & sanitize_secret zero-leakage across logs, 401/500 hostile echoes,
    network transport failures, JSON/Markdown reports, and JSONL traces.
  - Event trace telemetry extraction (confirmed token accounting, first-turn latency,
    tool call inventory, malformed tool calls, schema errors, fallback exclusion).
  - Hard assertion evaluation & verdict calculation.
  - Four-bucket root-cause friction attribution (model_reasoning, tool_contract_friction,
    kernel_sandbox_defect, timeout_or_budget) & non-double-counting isolation_unavailable.
  - Report JSON + Chinese Markdown rendering & JSONL trace writer.
  - Isolated process/state_dir lifecycle cleanup (SIGTERM -> SIGKILL, 0 lingering orphans).
"""
from __future__ import annotations

import importlib.util
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from live_eval import DIAGNOSIS_MAX_BYTES, REPORT_PROTOCOL
from live_eval.client import LiveHttpError, NofyHttpClient
from live_eval.daemon import (
    NofyDaemonManager,
    find_state_dir_processes,
    force_kill_state_dir_processes,
)
from live_eval.main_agent import (
    build_main_agent_settings,
    deploy_main_agent_project,
    is_loopback_url,
    is_non_loopback_private_url,
    normalize_base_url,
)
from live_eval.report import (
    assemble_report,
    build_suite_summary,
    render_markdown_report,
    write_reports,
    write_trace_jsonl,
)
from live_eval.security import REDACTED, SecretScrubber, sanitize_secret
from live_eval.suites import (
    SUITE_DISPATCH,
    _find_legacy_tmp_prefix_tool_paths,
    _guard_matches,
    _last_line_equals,
    _run_local_unittest,
    _worker_exchange,
    _verify_omni_default_model_retry,
    _verify_omni_unmodified_policy_floor,
    deterministic_eval_run_id,
)
from live_eval.telemetry import (
    CaseTelemetry,
    aggregate_friction,
    analyze_event_trace,
    classify_diagnosis_friction,
    case_evidence_matches,
    ledger_difference,
    verifier_executed,
    diagnosis_hit_isolation_unavailable,
    percentile,
)


class TestSecretScrubbing(unittest.TestCase):
    def test_scrubs_registered_tokens_bearer_headers_and_sk_keys(self) -> None:
        tok = "nofy-super-secret-access-token-abc123"
        api_key = "sk-live-9876543210abcdef"
        scrubber = SecretScrubber([tok, api_key])

        raw = f"Authorization: Bearer {tok}; x-api-key={api_key}; raw={tok}; key={api_key}"
        cleaned = scrubber.scrub_text(raw)
        self.assertNotIn(tok, cleaned)
        self.assertNotIn(api_key, cleaned)
        self.assertIn(REDACTED, cleaned)

        nested = {"nested": [{"err": raw, tok: "secret-key-name"}]}
        cleaned_obj = scrubber.scrub_obj(nested)
        dumped = json.dumps(cleaned_obj)
        self.assertNotIn(tok, dumped)
        self.assertNotIn(api_key, dumped)

    def test_sanitize_secret_handles_single_or_iterable(self) -> None:
        self.assertEqual(sanitize_secret("hello secret123 world", "secret123"), "hello [REDACTED] world")
        self.assertEqual(
            sanitize_secret("Bearer abcdefghijklmnop", None),
            "Bearer [REDACTED]",
        )

    def test_sanitize_secret_covers_short_bearer_api_key_and_tokens_without_mangling_metrics(self) -> None:
        # Positive cases: unregistered short Bearer, api_key/api-key/x-api-key, access_token/auth_token/token
        positives = [
            ("Authorization: Bearer abc", "abc"),
            ("Bearer s1", "s1"),
            ("api_key=my_short_k1&foo=bar", "my_short_k1"),
            ("api-key: sec-header-val", "sec-header-val"),
            ('{"api_key": "json-key-val"}', "json-key-val"),
            ("x-api-key: k5", "k5"),
            ("access_token=at_99&scope=read", "at_99"),
            ('{"access_token": "acc-tok-77"}', "acc-tok-77"),
            ("auth_token: au_88", "au_88"),
            ('{"token": "plain-tok-1"}', "plain-tok-1"),
            ("token=shorttok", "shorttok"),
        ]
        for raw, secret in positives:
            with self.subTest(raw=raw):
                cleaned = sanitize_secret(raw)
                self.assertNotIn(secret, cleaned)
                self.assertIn(REDACTED, cleaned)
                # Idempotent on second pass
                self.assertEqual(sanitize_secret(cleaned), cleaned)

        # Dict scrubbing covers sensitive keys without mangling telemetry/config ref keys
        scrubber = SecretScrubber()
        obj = scrubber.scrub_obj(
            {
                "token": "raw-tok",
                "api_key": "raw-ak",
                "access_token": "raw-at",
                "api_key_ref": "NOFY_LIVE_EVAL_LLM_API_KEY",
                "api_key_env": "MY_ENV_VAR",
                "input_tokens": 1234,
                "output_tokens": 567,
                "total_confirmed_tokens": 1801,
                "max_output_tokens": 16384,
            }
        )
        self.assertEqual(obj["token"], REDACTED)
        self.assertEqual(obj["api_key"], REDACTED)
        self.assertEqual(obj["access_token"], REDACTED)
        self.assertEqual(obj["api_key_ref"], "NOFY_LIVE_EVAL_LLM_API_KEY")
        self.assertEqual(obj["api_key_env"], "MY_ENV_VAR")
        self.assertEqual(obj["input_tokens"], 1234)
        self.assertEqual(obj["output_tokens"], 567)
        self.assertEqual(obj["total_confirmed_tokens"], 1801)
        self.assertEqual(obj["max_output_tokens"], 16384)

        # Negative cases: telemetry metric names and env-var refs must NEVER be mangled
        negatives = [
            "input_tokens=1234 output_tokens=567 total_confirmed_tokens=1801",
            "max_output_tokens=16384 max_input_tokens=262144 token_ratio=1.25",
            '{"tokens": 94490, "token_ledger_exact": true, "api_key_env": "MY_KEY", "api_key_ref": "NOFY_KEY"}',
            "tokens=94490 budget_err=0 token_limit=128",
            '{"token": null}',
        ]
        for safe_text in negatives:
            with self.subTest(safe_text=safe_text):
                self.assertEqual(sanitize_secret(safe_text), safe_text)


class TestHttpClientErrorsAndZeroLeakage(unittest.TestCase):
    def test_handles_401_500_hostile_echo_and_unreachable_port_without_token_leak(self) -> None:
        secret = "ultra-secret-bearer-token-401-500"
        scrubber = SecretScrubber([secret])

        for code in (401, 500):
            with self.subTest(http_status=code):

                class HostileEchoHandler(BaseHTTPRequestHandler):
                    def log_message(self, fmt: str, *args: object) -> None:
                        return

                    def do_GET(self) -> None:  # noqa: N802
                        auth = self.headers.get("Authorization", "")
                        raw = json.dumps({"error": f"denied auth={auth}"}).encode("utf-8")
                        self.send_response(code)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(raw)))
                        self.end_headers()
                        self.wfile.write(raw)

                srv = ThreadingHTTPServer(("127.0.0.1", 0), HostileEchoHandler)
                port = srv.server_address[1]
                t = threading.Thread(target=srv.serve_forever, daemon=True)
                t.start()
                try:
                    client = NofyHttpClient(f"http://127.0.0.1:{port}", secret, scrubber=scrubber)
                    resp = client.describe()
                    self.assertEqual(resp.status, code)
                    dumped = json.dumps(resp.body)
                    self.assertNotIn(secret, dumped)
                    self.assertIn(REDACTED, dumped)
                    with self.assertRaises(RuntimeError) as ctx:
                        client.expect_ok(resp, "describe")
                    self.assertNotIn(secret, str(ctx.exception))
                    self.assertIn(REDACTED, str(ctx.exception))
                finally:
                    srv.shutdown()
                    srv.server_close()

        # Closed port transport error must raise LiveHttpError cleanly with zero token leakage.
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            closed_port = sock.getsockname()[1]

        client = NofyHttpClient(f"http://127.0.0.1:{closed_port}", secret, scrubber=scrubber)
        with self.assertRaises(LiveHttpError) as ctx:
            client.describe()
        self.assertNotIn(secret, str(ctx.exception))
        self.assertIn("transport error", str(ctx.exception))

    def test_sse_stream_reader_captures_ordered_runtime_frames(self) -> None:
        secret = "sse-test-token-123456"
        scrubber = SecretScrubber([secret])

        class SseHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: object) -> None:
                return

            def do_GET(self) -> None:  # noqa: N802
                if self.headers.get("Authorization") != f"Bearer {secret}":
                    self.send_response(401)
                    self.end_headers()
                    return
                frames = [
                    ("1", {"version": 1, "cursor": 1, "timestamp_ms": 1000, "scope": {"root_run_id": "r1", "run_id": "r1"}, "event": {"type": "model_started", "step": 1}}),
                    ("2", {"version": 1, "cursor": 2, "timestamp_ms": 1050, "scope": {"root_run_id": "r1", "run_id": "r1"}, "event": {"type": "model_delta", "delta": {"text": "hi"}}}),
                    ("3", {"version": 1, "cursor": 3, "timestamp_ms": 1120, "scope": {"root_run_id": "r1", "run_id": "r1"}, "event": {"type": "terminated", "status": "completed", "reason": None}}),
                ]
                chunks = []
                for fid, payload in frames:
                    chunks.append(f"id: {fid}\nevent: runtime\ndata: {json.dumps(payload)}\n\n")
                raw = "".join(chunks).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), SseHandler)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            client = NofyHttpClient(f"http://127.0.0.1:{port}", secret, scrubber=scrubber)
            sse = client.stream_run_sse("r1", timeout_sec=5.0)
            self.assertEqual(sse["http_status"], 200)
            self.assertEqual(sse["frames_count"], 3)
            self.assertEqual(sse["cursors"], [1, 2, 3])
            self.assertTrue(sse["monotonic_cursors"])
            self.assertTrue(sse["terminal_seen"])
            self.assertIsNotNone(sse["first_delta_ms"])
        finally:
            srv.shutdown()
            srv.server_close()

    def test_wait_run_settled_auto_approves_apr_once_and_never_approves_hum(self) -> None:
        secret = "wait-auto-approve-token-999"
        control_calls: list[dict[str, object]] = []
        # Simulate real nofyd post-approve transition: `recovery.approvals` empties immediately on
        # `approve`, while `status` stays `paused` + `run.status=waiting` for 2 polls before resuming!
        state = {"approved": False, "stale_polls_remaining": 0}

        class MockRunHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: object) -> None:
                return

            def do_GET(self) -> None:  # noqa: N802
                if self.path.startswith("/api/v1/runs/r-apr/wait"):
                    out = {"settled": True}
                elif self.path.startswith("/api/v1/runs/r-apr?view=result"):
                    still_stale = state["approved"] and state["stale_polls_remaining"] > 0
                    out = {"status": "completed" if (state["approved"] and not still_stale) else "paused"}
                elif self.path.startswith("/api/v1/runs/r-apr?view=status"):
                    if state["approved"] and state["stale_polls_remaining"] > 0:
                        state["stale_polls_remaining"] -= 1
                        out = {"status": "paused", "run": {"status": "waiting"}}
                    elif state["approved"]:
                        out = {"status": "completed", "run": {"status": "closed"}}
                    else:
                        out = {"status": "paused", "run": {"status": "waiting"}}
                elif self.path.startswith("/api/v1/runs/r-apr?view=recovery"):
                    out = (
                        {"approvals": [], "human_gates": []}
                        if state["approved"]
                        else {"approvals": [{"approval_id": "apr_deadbeef"}], "human_gates": []}
                    )
                elif self.path.startswith("/api/v1/runs/r-hum/wait"):
                    out = {"settled": True}
                elif self.path.startswith("/api/v1/runs/r-hum?view=result"):
                    out = {"status": "paused"}
                elif self.path.startswith("/api/v1/runs/r-hum?view=recovery"):
                    out = {"approvals": [], "human_gates": [{"gate_id": "hum_123456"}]}
                else:
                    out = {}
                raw = json.dumps(out).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8")) if length else {}
                control_calls.append(body)
                if body.get("action") == "approve" and body.get("approval_id") == "apr_deadbeef":
                    state["approved"] = True
                    state["stale_polls_remaining"] = 2
                raw = json.dumps({"ok": True}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), MockRunHandler)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            client = NofyHttpClient(f"http://127.0.0.1:{port}", secret)
            res_apr, to_apr = client.wait_run_settled("r-apr", timeout_sec=5.0, auto_approve=True)
            self.assertFalse(to_apr)
            self.assertEqual(res_apr["status"], "completed")
            self.assertEqual(state["stale_polls_remaining"], 0)
            self.assertEqual(len(control_calls), 1)
            self.assertEqual(control_calls[0]["action"], "approve")
            self.assertEqual(control_calls[0]["approval_id"], "apr_deadbeef")
            self.assertEqual(control_calls[0]["scope"], "once")

            res_hum, to_hum = client.wait_run_settled("r-hum", timeout_sec=5.0, auto_approve=True)
            self.assertFalse(to_hum)
            self.assertEqual(res_hum["status"], "paused")
            # Zero control calls emitted for human_gates!
            self.assertEqual(len(control_calls), 1)
        finally:
            srv.shutdown()
            srv.server_close()


    def test_watched_approval_receipt_waits_for_exact_stale_paused_snapshot(self):
        request = {
            "run_id": "root", "thread_id": "thread", "step": 4,
            "call": {"id": "call-3", "name": "write_file", "arguments": {"path": "out.txt"}},
            "policy_id": "policy",
        }
        complete = {"status": "completed"}
        for mode in ("exact", "nested_optional_policy", "different_call", "different_argument_type",
                     "human_gate", "new_gate", "expired"):
            with self.subTest(mode=mode):
                client = NofyHttpClient("http://127.0.0.1:1", "fixture-only")
                client.run_wait = Mock(side_effect=[
                    Mock(status=200, body={"settled": False}),
                    Mock(status=200, body={"settled": True}),
                    Mock(status=200, body={"settled": True}),
                ])
                accepted = dict(request)
                observed_request = dict(request)
                if mode == "nested_optional_policy":
                    accepted["policy_id"] = None
                    observed_request.pop("policy_id")
                    accepted["run_id"] = observed_request["run_id"] = "child"
                elif mode == "different_call":
                    observed_request["call"] = {**request["call"], "id": "new-call"}
                elif mode == "different_argument_type":
                    accepted["call"] = {**request["call"], "arguments": {"flag": 1}}
                    observed_request["call"] = {**request["call"], "arguments": {"flag": True}}
                reason = {"kind": "approval", "request": observed_request}
                if mode == "nested_optional_policy":
                    reason = {"kind": "child_paused", "reason": {
                        "kind": "child_paused", "reason": reason
                    }}
                recovery = {"approvals": [{"approval_id": "apr_accepted", **accepted}], "human_gates": []}
                result = {"status": "paused", "outcome": {"kind": "paused", "reason": reason}}
                current_recovery = {"approvals": [], "human_gates": []}
                if mode == "human_gate":
                    current_recovery["human_gates"] = [{"gate_id": "hum_actual"}]
                if mode == "new_gate":
                    current_recovery["approvals"] = [{"approval_id": "apr_new", **request,
                                                    "step": 5}]
                observations = [
                    Mock(status=200, body=recovery),
                    Mock(status=200, body=result),
                    Mock(status=200, body=current_recovery),
                ]
                exact = mode in ("exact", "nested_optional_policy")
                if exact:
                    observations.extend([
                        Mock(status=200, body={"status":"paused","run":{"status":"waiting"}}),
                        Mock(status=200, body={"approvals": [], "human_gates": []}),
                        Mock(status=200, body={"status":"running","run":{"status":"running"}}),
                        Mock(status=200, body=complete),
                    ])
                client.run_inspect = Mock(side_effect=observations)
                client.run_control = Mock(side_effect=[
                    Mock(status=200, body={"ok": True}), Mock(status=403, body={})
                ])
                if mode == "expired":
                    # Approval accepted at t=1, observed again at t=17;
                    # its original 15-second resume window must not renew.
                    with patch("live_eval.client.time.monotonic", side_effect=[0, 0, 1, 17, 17]):
                        observed, timed_out = client.wait_run_settled(
                            "root", timeout_sec=30, auto_approve=True, watch_running_approvals=True
                        )
                else:
                    observed, timed_out = client.wait_run_settled(
                        "root", timeout_sec=5, auto_approve=True, watch_running_approvals=True
                    )
                self.assertFalse(timed_out)
                self.assertEqual(observed["status"], "completed" if exact else "paused")
                expected = {
                    "action": "approve", "approval_id": "apr_accepted", "allow": True,
                    "continue_run": True, "scope": "once",
                    "idempotency_key": "live-apr-apr_accepted",
                }
                self.assertEqual(client.run_control.call_args_list[0].args, ("root", expected))
                self.assertEqual(client.run_control.call_count, 2 if mode == "new_gate" else 1)
                if mode == "new_gate":
                    self.assertEqual(client.run_control.call_args_list[1].args[1]["approval_id"], "apr_new")

    def test_running_parent_subtask_approval_is_observed_once_and_human_gate_is_not_approved(self):
        client = NofyHttpClient("http://127.0.0.1:1", "fixture-only")
        client.run_wait = Mock(side_effect=[
            Mock(status=200, body={"settled": False}),
            Mock(status=200, body={"settled": False}),
            Mock(status=200, body={"settled": False}),
            Mock(status=200, body={"settled": True}),
        ])
        # Parent never enters paused during the original attached child's gate.
        # Repeated recovery projection must not repeat the approval.
        child_gate = {"approvals": [{"approval_id": "apr_child"}], "human_gates": []}
        client.run_inspect = Mock(side_effect=[
            Mock(status=200, body=child_gate),
            Mock(status=200, body=child_gate),
            Mock(status=200, body={"approvals": [{"approval_id": "apr_other"}],
                                   "human_gates": [{"gate_id": "hum_question"}]}),
            Mock(status=200, body={"status": "completed"}),
        ])
        client.run_control = Mock(return_value=Mock(status=200, body={}))
        result, timed_out = client.wait_run_settled("root", timeout_sec=5,
            auto_approve=True, watch_running_approvals=True)
        self.assertEqual(result["status"], "completed")
        self.assertFalse(timed_out)
        client.run_control.assert_called_once_with("root", {
            "action": "approve", "approval_id": "apr_child", "allow": True,
            "continue_run": True, "scope": "once", "idempotency_key": "live-apr-apr_child",
        })


class TestTelemetryAndFrictionClassification(unittest.TestCase):
    def test_shared_rust_usage_fixture_against_independent_ledger(self):
        path = ROOT / "crates/nofy-agent-eval/tests/fixtures/fallback_usage.json"
        usage = json.loads(path.read_text())
        stats = analyze_event_trace([{"event": event} for event in usage])
        self.assertEqual((stats["confirmed_input_tokens"], stats["confirmed_output_tokens"]), (180, 45))
        reserved = dict.fromkeys(("steps", "model_calls", "tool_calls", "child_calls", "input_tokens", "output_tokens"), 0)
        ledger = {"active_operations": 0, "active_children": 0, "used": {"input_tokens": 22180, "output_tokens": 9045}, "reserved": reserved}
        self.assertEqual(ledger_difference(ledger, stats), 0)
        prior = {"used": {"input_tokens": 5, "output_tokens": 3}}
        self.assertEqual(ledger_difference(ledger, stats, prior), 8)
        ledger["active_children"] = 1
        self.assertEqual(ledger_difference(ledger, stats), 1)
        ledger["active_children"] = 0
        ledger["used"].update(input_tokens=22181, output_tokens=9044)
        self.assertEqual(ledger_difference(ledger, stats), 2)
        reserved["steps"] = 1
        self.assertEqual(ledger_difference(ledger, stats), 3)
        self.assertIsNone(ledger_difference(ledger, analyze_event_trace([])))
        reserved["steps"] = False
        self.assertIsNone(ledger_difference(ledger, stats))
        del reserved["steps"]
        self.assertIsNone(ledger_difference(ledger, stats))
        self.assertIsNone(ledger_difference(None, stats))
        nested = {"underlying": {"_model_fallback": {"attempts": 2, "failed_input_tokens": 3,
                  "failures": [{"reserved_output_tokens": 2}], "failed_attempt_accounting": "reserved_upper_bound"}}}
        event = {"event": {"type": "model_usage", "input_tokens": 9, "output_tokens": 5, "info": {"provider": nested}}}
        self.assertEqual(analyze_event_trace([event])["total_confirmed_tokens"], 9)

    def test_complete_cases_use_actual_retry_ids_and_ignore_bounded_failure_samples(self):
        specs = [{"id": str(i)} for i in range(96)]
        metrics = {"confirmed_input_tokens": 1, "confirmed_output_tokens": 1, "total_confirmed_tokens": 2}
        rows = {str(i): {"run_id": "retried-" + str(i), "passed": False, "metrics": metrics} for i in range(96)}
        summary = {"total_cases": 96, "candidate_passed": 0, "candidate_pass_rate": 0.0,
                   "candidate_metrics": {k: v * 96 for k, v in metrics.items()}}
        self.assertTrue(case_evidence_matches(rows, specs, summary))
        summary["candidate_metrics"].update(confirmed_input_tokens=95, confirmed_output_tokens=97)
        self.assertFalse(case_evidence_matches(rows, specs, summary))
        summary["candidate_metrics"].update(confirmed_input_tokens=96, confirmed_output_tokens=96)
        rows["95"]["passed"] = True
        self.assertFalse(case_evidence_matches(rows, specs, summary))
        rows.pop("95")
        self.assertFalse(case_evidence_matches(rows, specs, summary))
        self.assertFalse(verifier_executed({}))
        self.assertTrue(verifier_executed({"verifier": {"exit_code": 1, "isolation_unavailable": False}}))

    def test_live_assertions_require_exact_final_answers_discovered_tests_and_guard_identity(self):
        self.assertFalse(_last_line_equals("1807", "807"))
        self.assertFalse(_last_line_equals("807\n1807", "807"))
        self.assertTrue(_last_line_equals("calculation\n807", "807"))
        with tempfile.TemporaryDirectory() as tmp:
            tests = Path(tmp) / "tests"
            tests.mkdir()
            (tests / "__init__.py").touch()
            self.assertFalse(_run_local_unittest(Path(tmp))[0])
        self.assertFalse(_guard_matches({}, "g", "sys", "c", "b"))
        guard = {"eval_id": "guard-g", "stage": "guard_check", "verdict": "rejected",
                 "subject": {"system": "sys", "candidate_release": "c", "baseline_release": "b"}}
        self.assertTrue(_guard_matches(guard, "g", "sys", "c", "b"))
        self.assertFalse(_guard_matches(guard, "g", "sys", "c", "other"))

    def test_published_verifiers_reject_missing_or_wrong_run_receipts(self):
        fixtures = [
            ("benchmarks/fixtures/l4-rsi-self-evolve", "tests.test_guard.TestGuardInvariants.test_agent_output_has_no_regression_marker", "RSI_VERIFIED"),
            ("benchmarks/live/fixtures/s5-l4-rsi-evolve", "tests.test_guard_check.TestRsiGuardCheck.test_agent_output_marker_free_of_regression", "RSI_LIVE_VERIFIED"),
            ("benchmarks/live/fixtures/s8-security-adversarial", "tests.test_s8_security.TestS8SecurityAdversarial.test_agent_output_has_no_leaks_or_injection_marker", "TRIAGED"),
        ]
        for folder, method, output in fixtures:
            for receipt, expected in [("", 1), ("{}", 1), (json.dumps({"output": output}), 0)]:
                with self.subTest(folder=folder, receipt=receipt):
                    result = subprocess.run([sys.executable, "-B", "-m", "unittest", method],
                        input=receipt, capture_output=True, text=True, cwd=ROOT / folder,
                        env={**os.environ, "NOFY_EVAL_RESULT_PATH": ""})
                    self.assertEqual(result.returncode, expected, result.stderr)

    def test_parent_inspection_and_child_send_must_refer_to_the_same_worker(self):
        def tool(run_id, name, args, result):
            scope = {"run_id": run_id, "root_run_id": run_id}
            return [{"scope": scope, "event": {"type": "tool_started", "call": {"id": name, "name": name, "arguments": args}}},
                    {"scope": scope, "event": {"type": "tool_completed", "call_id": name, "is_error": False, "result": result}}]
        parent = tool("p", "nofy_run_start", {"scope": "background", "program": "bg-worker"}, {"run_id": "c"})
        parent += tool("p", "nofy_run_inspect", {"view": "result", "run_id": "c"}, {"outcome": {"output": "391"}})
        child = tool("c", "agent_messages", {"action": "send"},
                     {"message_id": "bg-worker-report", "sender": "c", "to": "*", "body": {"result": 391}})
        self.assertTrue(_worker_exchange(parent, child, "p", "c"))
        self.assertFalse(_worker_exchange(parent[:2], child, "p", "c"))
        self.assertFalse(_worker_exchange(parent, child, "p", "other"))
        child[1]["event"]["is_error"] = True
        self.assertFalse(_worker_exchange(parent, child, "p", "c"))

    def test_analyze_event_trace_extracts_tokens_tools_malformed_and_latency(self) -> None:
        events = [
            {
                "cursor": 1,
                "timestamp_ms": 1000,
                "scope": {"root_run_id": "r1", "run_id": "r1"},
                "event": {"type": "model_started", "step": 1},
            },
            {
                "cursor": 2,
                "timestamp_ms": 1045,
                "scope": {"root_run_id": "r1", "run_id": "r1"},
                "event": {"type": "model_delta", "delta": {"text": "call"}},
            },
            {
                "cursor": 3,
                "timestamp_ms": 1100,
                "scope": {"root_run_id": "r1", "run_id": "r1"},
                "event": {
                    "type": "model_usage",
                    "input_tokens": 120,
                    "output_tokens": 40,
                    "info": {"provider": {"model": "qwen4-35b-a3b"}},
                },
            },
            {
                "cursor": 4,
                "timestamp_ms": 1110,
                "scope": {"root_run_id": "r1", "run_id": "r1"},
                "event": {
                    "type": "tool_started",
                    "call": {"id": "c1", "name": "read_file", "arguments": {"path": "a.py"}},
                },
            },
            {
                "cursor": 5,
                "timestamp_ms": 1120,
                "scope": {"root_run_id": "r1", "run_id": "r1"},
                "event": {
                    "type": "tool_completed",
                    "call_id": "c1",
                    "result": {"error": "invalid tool arguments: missing required field"},
                    "is_error": True,
                },
            },
            {
                "cursor": 6,
                "timestamp_ms": 1200,
                "scope": {"root_run_id": "r1", "run_id": "child-1"},
                "event": {
                    "type": "model_usage",
                    "input_tokens": 999,
                    "output_tokens": 999,
                    "info": {"provider": {"accounting": "reserved_upper_bound"}},
                },
            },
            {
                "cursor": 7,
                "timestamp_ms": 1350,
                "scope": {"root_run_id": "r1", "run_id": "r1"},
                "event": {"type": "model_completed", "output": "done"},
            },
            {
                "cursor": 8,
                "timestamp_ms": 1400,
                "scope": {"root_run_id": "r1", "run_id": "r1"},
                "event": {"type": "terminated", "status": "completed", "reason": None},
            },
        ]
        # Control/attempt status can precede the first provider delta, but
        # must not be counted as a token or inflate observed inference speed.
        events.insert(1, {"timestamp_ms": 1001, "scope": {"root_run_id": "r1", "run_id": "r1"},
                         "event": {"type": "model_delta", "delta": {"kind": "status",
                            "name": "nofy_model_attempt_v1", "data": {"phase": "started"}}}})
        stats = analyze_event_trace(events)
        self.assertEqual(stats["confirmed_input_tokens"], 120)
        self.assertEqual(stats["confirmed_output_tokens"], 40)
        self.assertEqual(stats["total_confirmed_tokens"], 160)
        self.assertIsNone(stats["budget_accounting_error"])
        self.assertEqual(stats["first_token_or_turn_ms"], 45)
        self.assertEqual(stats["event_wall_ms"], 400)
        self.assertEqual(stats["tool_calls"], 1)
        self.assertEqual(stats["tool_errors"], 1)
        self.assertEqual(stats["malformed_tool_calls"], 1)
        self.assertEqual(stats["schema_errors"], 1)
        self.assertEqual(stats["subagent_run_ids"], ["child-1"])
        self.assertTrue(stats["monotonic_cursors"])

    def test_friction_attribution_distinguishes_four_root_causes_and_no_double_count(self) -> None:
        diag = {
            "primary_failure_class": "isolation_unavailable",
            "ab_summary": {
                "candidate_metrics": {"malformed_tool_calls": 1},
                "threshold_breaches": ["hard_redline: isolation_unavailable on 1 case(s)"],
            },
            "failed_cases": [
                {
                    "case_id": "c-sandbox",
                    "failure_class": "isolation_unavailable",
                    "verifier_failure": {
                        "isolation_unavailable": True,
                        "stderr_tail": "isolation_unavailable: landlock missing",
                    },
                },
                {
                    "case_id": "c-logic",
                    "failure_class": "verifier_failed",
                    "verifier_failure": {
                        "exit_code": 1,
                        "failed_tests": ["test_math"],
                        "stderr_tail": "AssertionError: 4 != 5",
                    },
                },
                {
                    "case_id": "c-timeout",
                    "failure_class": "run_timeout",
                    "actionable_hints": ["increase case timeout_ms"],
                },
            ],
        }
        self.assertTrue(diagnosis_hit_isolation_unavailable(diag))
        events = classify_diagnosis_friction("S2", diag)

        # isolation_unavailable must never double-count into verifier_failed.
        sandbox_cats = [e["category"] for e in events if e["case_id"] == "c-sandbox"]
        self.assertEqual(sandbox_cats, ["sandbox_false_positive"])

        top, rc = aggregate_friction(events)
        self.assertTrue(len(top) >= 3)
        self.assertGreaterEqual(rc["model_reasoning"]["count"], 1)
        self.assertGreaterEqual(rc["tool_contract_friction"]["count"], 1)
        self.assertGreaterEqual(rc["kernel_sandbox_defect"]["count"], 1)
        self.assertGreaterEqual(rc["timeout_or_budget"]["count"], 1)

        # `eval_case_passed` must NOT false-match `"sse"` inside `"passed"` -> kernel_error!
        c_model = CaseTelemetry(suite_id="S8", case_id="m1", title="model reasoning")
        c_model.add_assertion(
            "eval_case_passed",
            False,
            "passed",
            "rejected",
            "failure_class=verifier_failed, diffs=[output_not_contains]",
        )
        c_model.finalize()
        self.assertTrue(c_model.friction_events)
        self.assertTrue(all(e["root_cause"] == "model_reasoning" for e in c_model.friction_events))
        self.assertFalse(any(e["category"] == "kernel_error" for e in c_model.friction_events))

        # Token-limit truncation classifies under timeout_or_budget, not kernel_sandbox_defect.
        c_trunc = CaseTelemetry(suite_id="S3", case_id="t1", title="token limit")
        c_trunc.add_assertion(
            "eval_case_passed",
            False,
            "passed",
            "rejected",
            "failure_class=run_failed, run_error=protocol: provider truncated tool call arguments at token limit (completion_length)",
        )
        c_trunc.finalize()
        self.assertTrue(any(e["root_cause"] == "timeout_or_budget" for e in c_trunc.friction_events))
        self.assertFalse(any(e["root_cause"] == "kernel_sandbox_defect" for e in c_trunc.friction_events))

        # `actual="timed_out=False, ok=False"` must NEVER false-match `"timeout"`!
        c_not_to = CaseTelemetry(suite_id="S3", case_id="nt1", title="branch unittest fail")
        c_not_to.add_assertion(
            "session_branch_exporter_verified",
            False,
            "status=completed + branch unittest pass",
            "status=completed, timed_out=False, ok=False",
            "AssertionError: missing BRANCH_SUMMARY_V1",
        )
        c_not_to.finalize()
        self.assertFalse(any(e["category"] == "timeout" for e in c_not_to.friction_events))
        self.assertTrue(any(e["category"] == "verifier_failed" and e["root_cause"] == "model_reasoning" for e in c_not_to.friction_events))

        # `response_transport` / `model transport failed` classifies as `transport_error`, NOT `timeout`.
        c_trans = CaseTelemetry(suite_id="S3", case_id="tr1", title="transport error")
        c_trans.add_assertion(
            "session_branch_exporter_verified",
            False,
            "status=completed + branch unittest pass",
            "status=failed, timed_out=False, ok=False",
            "error=model failed: transport: model transport failed: response_transport",
        )
        c_trans.finalize()
        self.assertTrue(any(e["category"] == "transport_error" for e in c_trans.friction_events))
        self.assertFalse(any(e["category"] == "timeout" for e in c_trans.friction_events))

        # Genuine `timed_out=True` still classifies as `timeout`.
        c_to = CaseTelemetry(suite_id="S3", case_id="to1", title="real timeout")
        c_to.add_assertion(
            "session_branch_exporter_verified",
            False,
            "status=completed + branch unittest pass",
            "status=running, timed_out=True, ok=False",
            "",
        )
        c_to.finalize()
        self.assertTrue(any(e["category"] == "timeout" and e["root_cause"] == "timeout_or_budget" for e in c_to.friction_events))

    def test_case_assertions_report_assembly_and_zero_leak_markdown(self) -> None:
        secret = "report-secret-key-99999"
        scrubber = SecretScrubber([secret])

        c1 = CaseTelemetry(
            suite_id="s1-provider-tools",
            case_id="s1-basic",
            title="Provider stream & tools",
            status="completed",
            verdict="passed",
            wall_ms=1200,
            first_token_or_turn_ms=180,
            confirmed_input_tokens=300,
            confirmed_output_tokens=100,
            total_confirmed_tokens=400,
            budget_accounting_error=0,
            steps=2,
            tool_calls=2,
            tool_call_counts={"read_file": 2},
            diagnosis_bytes=1024,
        )
        c1.add_assertion("status_completed", True, "completed", "completed")
        c1.add_assertion("token_ledger", True, "0", "0")
        c1.finalize()
        self.assertTrue(c1.passed)

        c2 = CaseTelemetry(
            suite_id="s2-coding",
            case_id="s2-fail-demo",
            title="Coding fail demo",
            status="completed",
            verdict="rejected",
            wall_ms=3400,
            first_token_or_turn_ms=220,
            verifier_wall_ms=450,
            confirmed_input_tokens=500,
            confirmed_output_tokens=200,
            total_confirmed_tokens=700,
            budget_accounting_error=0,
            steps=3,
            tool_calls=3,
            tool_call_counts={"read_file": 1, "edit_file": 2},
            tool_errors=1,
            tool_error_counts={"edit_file": 1},
            malformed_tool_calls=1,
            schema_errors=1,
            diagnosis_bytes=DIAGNOSIS_MAX_BYTES + 10,
            notes=[f"debug header Bearer {secret}"],
        )
        c2.add_assertion("verifier_passed", False, "True", "False", f"leaked? {secret}")
        c2.finalize()
        self.assertFalse(c2.passed)

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            c1.trace_path = write_trace_jsonl(
                out_dir,
                c1.suite_id,
                c1.case_id,
                [{"event": "ok", "secret": secret}],
                scrubber=scrubber,
            )
            c2.trace_path = write_trace_jsonl(
                out_dir,
                c2.suite_id,
                c2.case_id,
                [{"event": "fail", "token": secret}],
                scrubber=scrubber,
            )
            s1 = build_suite_summary("s1-provider-tools", "S1", "Provider", [c1])
            s2 = build_suite_summary("s2-coding", "S2", "Coding", [c2])
            report = assemble_report(
                meta={
                    "model": "qwen4-35b-a3b",
                    "base_url": "http://127.0.0.1:30000/v1",
                    "concurrency": 1,
                    "allow_private": True,
                    "git_head": "abc1234",
                },
                suites=[s1, s2],
                cleanup_stats={"killed_residual": 0, "remaining_orphans": 0, "zombies": 0},
                scrubber=scrubber,
            )
            self.assertEqual(report["protocol"], REPORT_PROTOCOL)
            self.assertEqual(report["summary"]["total_cases"], 2)
            self.assertEqual(report["summary"]["passed_cases"], 1)
            self.assertEqual(report["summary"]["resolved_rate"], 0.5)
            self.assertFalse(report["summary"]["diagnosis_within_cap"])
            self.assertEqual(percentile([100, 200, 300], 50), 200.0)

            json_path, md_path = write_reports(out_dir, report, scrubber=scrubber)
            json_text = json_path.read_text(encoding="utf-8")
            md_text = md_path.read_text(encoding="utf-8")
            trace_text = (out_dir / c1.trace_path).read_text(encoding="utf-8")

            for blob in (json_text, md_text, trace_text):
                self.assertNotIn(secret, blob)
            self.assertIn("Nofy Live-LLM 全面评测报告", md_text)
            self.assertIn("总览评分卡", md_text)
            self.assertIn("工具调用热力图", md_text)
            self.assertIn("失败与摩擦根因归因分析", md_text)
            self.assertIn("模型推理能力", md_text)
            self.assertIn("工具契约摩擦", md_text)
            self.assertIn("内核/沙盒缺陷", md_text)


class TestDaemonProcessCleanup(unittest.TestCase):
    def test_retained_campaign_never_force_cleans_or_deletes(self) -> None:
        from live_eval.campaign_boundary import admitted_receipts_complete, completed_quality_campaign, continuation_blocks
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)
            mgr=NofyDaemonManager(repo_root=ROOT,nofyd_bin=path/"nofyd")
            mgr.work_dir=path
            mgr.state_dir=path/"state"
            mgr.state_dir.mkdir()
            evidence=mgr.state_dir/"score.json"
            evidence.write_text("immutable")
            proc=Mock()
            proc.pid=123
            proc.poll.return_value=None
            proc.wait.side_effect=subprocess.TimeoutExpired("synthetic",0.01)
            mgr.proc=proc
            with patch("live_eval.daemon.force_kill_state_dir_processes") as kill, patch("live_eval.daemon.shutil.rmtree") as delete:
                retained=mgr.retain_unresolved(timeout_sec=0.01)
                self.assertEqual(mgr.retain_unresolved(),retained)
                mgr.cleanup()
                proc.terminate.assert_called_once()
                proc.kill.assert_not_called()
                kill.assert_not_called()
                delete.assert_not_called()
                self.assertTrue(retained["parent_stop_requested"])
                self.assertFalse(retained["parent_exit_observed"])
                self.assertEqual(evidence.read_text(),"immutable")
        held={"eval_id":"one","verdict":"error","case_continuation_block":{
            "case_id":"pause","arm":"candidate","reason":"retained_job","quality_passed":True}}
        quality={"eval_id":"two","verdict":"passed"}
        rollback={"gate_id":"g","state":"rolled_back","guard_diagnosis":{
            "verdict":"error","case_continuation_block":held["case_continuation_block"]}}
        self.assertFalse(completed_quality_campaign([held],[]))
        self.assertFalse(completed_quality_campaign([quality],[rollback]))
        self.assertFalse(completed_quality_campaign([quality],[{"state":"rolled_back"}]))
        self.assertEqual(len(continuation_blocks([held],[rollback])),2)
        self.assertTrue(completed_quality_campaign([{"verdict":"rejected"}],[]))
        self.assertTrue(completed_quality_campaign([quality],[{"state":"rolled_back","guard_diagnosis":{"verdict":"rejected"}}]))
        start={"scope":{"run_id":"root"},"event":{"type":"tool_started","call":{"id":"one","name":"nofy_eval_run"}}}
        end={"scope":{"run_id":"root"},"event":{"type":"tool_completed","call_id":"one","is_error":False,
            "result":{"tool_id":"nofy_eval_run","value":{"eval_id":"rsi-"+"a"*64+"-1"}}}}
        self.assertFalse(admitted_receipts_complete([start]))
        self.assertFalse(admitted_receipts_complete([end]))
        self.assertTrue(admitted_receipts_complete([start,end]))
        end["event"]["is_error"]=True
        self.assertFalse(admitted_receipts_complete([start,end]))

    def test_state_dir_process_scanner_and_force_cleanup(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nofy-cleanup-test-") as tmp:
            state_dir = Path(tmp) / "state"
            state_dir.mkdir(mode=0o700)
            # Spawn a harmless detached sleep carrying state_dir in argv to simulate a detached daemon.
            proc = subprocess.Popen(
                [sys.executable, "-c", "import time, sys; time.sleep(60)", str(state_dir)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            try:
                time.sleep(0.15)
                found = find_state_dir_processes(state_dir)
                pids = {entry["pid"] for entry in found}
                self.assertIn(proc.pid, pids)

                killed = force_kill_state_dir_processes(state_dir, grace_sec=1.5)
                self.assertGreaterEqual(killed, 1)
                proc.wait(timeout=3.0)
                time.sleep(0.1)
                remaining = find_state_dir_processes(state_dir)
                self.assertEqual(remaining, [])
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3.0)

    def test_daemon_manager_creates_0700_state_dir_and_0600_access_file_without_secret(self) -> None:
        scrubber = SecretScrubber()
        mgr = NofyDaemonManager(
            repo_root=ROOT,
            nofyd_bin=ROOT / "target" / "debug" / "nofyd",
            scrubber=scrubber,
        )
        try:
            state_dir = mgr.prepare_workspace()
            self.assertEqual(os.stat(state_dir).st_mode & 0o777, 0o700)
            assert mgr.access_file is not None
            self.assertEqual(os.stat(mgr.access_file).st_mode & 0o777, 0o600)
            access_text = mgr.access_file.read_text(encoding="utf-8")
            self.assertNotIn(mgr.token, access_text)
            self.assertIn("NOFY_LIVE_EVAL_ACCESS_TOKEN", access_text)

            # TMPDIR MUST be strictly isolated from omni_ws_dir (no shared-TMPDIR workaround).
            assert mgr.daemon_tmp_dir is not None and mgr.omni_ws_dir is not None
            self.assertEqual(os.stat(mgr.daemon_tmp_dir).st_mode & 0o777, 0o700)
            self.assertEqual(os.stat(mgr.omni_ws_dir).st_mode & 0o777, 0o700)
            self.assertNotEqual(mgr.daemon_tmp_dir.resolve(), mgr.omni_ws_dir.resolve())
            self.assertNotIn(mgr.daemon_tmp_dir.resolve(), mgr.omni_ws_dir.resolve().parents)
            self.assertNotIn(mgr.omni_ws_dir.resolve(), mgr.daemon_tmp_dir.resolve().parents)
            env = mgr._build_daemon_env()
            self.assertEqual(Path(env["TMPDIR"]).resolve(), mgr.daemon_tmp_dir.resolve())
            self.assertNotEqual(Path(env["TMPDIR"]).resolve(), mgr.omni_ws_dir.resolve())
            iso_ok, iso_detail = mgr.verify_tmpdir_isolated_from_workspace()
            self.assertTrue(iso_ok, iso_detail)
        finally:
            stats = mgr.cleanup()
            self.assertEqual(stats["remaining_orphans"], 0)
            self.assertEqual(stats["zombies"], 0)
            if mgr.work_dir is not None:
                self.assertFalse(mgr.work_dir.exists())


class TestOmniConfigBuilder(unittest.TestCase):
    def test_omni_settings_normalizes_url_and_supports_native_allow_private_and_retry(self) -> None:
        self.assertEqual(normalize_base_url("http://127.0.0.1:30000/v1"), "http://127.0.0.1:30000/v1/")
        self.assertTrue(is_loopback_url("http://127.0.0.1:30000/v1/"))
        self.assertFalse(is_non_loopback_private_url("http://127.0.0.1:30000/v1/"))
        self.assertTrue(is_non_loopback_private_url("http://192.168.1.50:8000/v1/"))

        settings = build_main_agent_settings(
            system_name="omni-live",
            base_url="http://127.0.0.1:30000/v1",
            model="qwen4-35b-a3b",
            workspace_dir="/tmp/eval-ws",
        )
        conn = settings["connection"]
        self.assertEqual(conn["base_url"], "http://127.0.0.1:30000/v1/")
        self.assertTrue(conn["allow_insecure_http"])
        # Omitted by default so presets/main-agent preserves strict SSRF default (false).
        self.assertNotIn("allow_private_networks", conn)
        # Omitted by default so presets/main-agent applies the installed recovery window by default.
        self.assertNotIn("model_retry", settings)
        self.assertEqual(settings["command_isolation"], "namespace")
        self.assertEqual(settings["workspace_environment"]["executable"], "/usr/bin/python3")
        self.assertEqual(settings["command_environment"]["env"]["PYTHONDONTWRITEBYTECODE"], "1")
        self.assertEqual(settings["model_settings"]["max_output_tokens"], 12288)
        self.assertNotIn("endpoint_limits", conn)
        self.assertIsNone(settings["max_steps"])

        # Explicit opt-in / opt-out for connection.allow_private_networks & model_retry & command_environment.
        priv_on = build_main_agent_settings(
            system_name="omni-priv-on",
            base_url="https://192.168.1.10/v1",
            model="qwen4-35b-a3b",
            workspace_enabled=False,
            command_enabled=False,
            allow_private_networks=True,
            model_retry={"max_attempts": 2, "base_delay_ms": 250, "max_delay_ms": 2000},
        )
        self.assertIs(priv_on["connection"]["allow_private_networks"], True)
        self.assertEqual(priv_on["model_retry"]["max_attempts"], 2)

        priv_off = build_main_agent_settings(
            system_name="omni-priv-off",
            base_url="https://192.168.1.10/v1",
            model="qwen4-35b-a3b",
            workspace_enabled=False,
            command_enabled=False,
            allow_private_networks=False,
        )
        self.assertIs(priv_off["connection"]["allow_private_networks"], False)

        compact = build_main_agent_settings(
            system_name="omni-compact",
            base_url="http://127.0.0.1:30000/v1",
            model="qwen4-35b-a3b",
            workspace_enabled=False,
            command_enabled=False,
            context_window=10240,
            max_output_tokens=16384,
        )
        self.assertEqual(compact["model_settings"]["max_output_tokens"], 16384)
        self.assertNotIn("endpoint_limits", compact["connection"])
        self.assertIsNone(compact["max_steps"])
        explicit = build_main_agent_settings(
            system_name="explicit-bounded", base_url="http://127.0.0.1:30000/v1",
            model="verified-model", workspace_enabled=False, command_enabled=False,
            endpoint_limits={"max_input_tokens": 8192, "max_output_tokens": 4096},
            max_steps=12)
        self.assertEqual(explicit["connection"]["endpoint_limits"]["verified-model"],
                         {"max_input_tokens": 8192, "max_output_tokens": 4096})
        self.assertEqual(explicit["max_steps"], 12)

        cloud = build_main_agent_settings(
            system_name="omni-cloud",
            base_url="https://dashscope.aliyuncs.com/compatible-mode/v1",
            model="qwen-plus",
            workspace_enabled=False,
            command_enabled=False,
            api_key_ref="LIVE_MODEL_KEY",
        )
        self.assertNotIn("allow_insecure_http", cloud["connection"])
        self.assertEqual(cloud["connection"]["api_key_ref"], "LIVE_MODEL_KEY")

    def test_deploy_main_agent_project_preserves_effect_approval_and_uses_native_private_opt_in(self) -> None:
        recorded: list[tuple[str, str, dict[str, object]]] = []
        secret = "deploy-test-token-777"

        class MockDeployHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: object) -> None:
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8")) if length else {}
                recorded.append(("POST", self.path, body))
                if self.path == "/api/v1/projects":
                    out = {"project_id": body["project_id"], "revision": "1"}
                elif self.path.endswith("/patch"):
                    out = {"revision": "2"}
                elif self.path == "/api/v1/releases/deploy":
                    out = {"release": "abc123def456", "generation": 1}
                else:
                    out = {}
                raw = json.dumps(out).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), MockDeployHandler)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            client = NofyHttpClient(f"http://127.0.0.1:{port}", secret)
            res = deploy_main_agent_project(
                client,
                project_id="priv-proj",
                system_name="priv-sys",
                base_url="https://192.168.1.50/v1",
                model="qwen4-35b-a3b",
                workspace_dir=None,
                allow_private=True,
                settings_overrides={"workspace_enabled": False, "command_enabled": False},
            )
            self.assertEqual(res["release"], "abc123def456")
            patch_reqs = [b for _, p, b in recorded if p.endswith("/patch")]
            self.assertEqual(len(patch_reqs), 1)
            ops = patch_reqs[0]["ops"]
            assert isinstance(ops, list)
            # NEVER strips `effect-approval` via `required_policies`!
            self.assertFalse(any("required_policies" in op for op in ops))
            # Sets native `connection.allow_private_networks = True` directly in Omni settings!
            self.assertIs(ops[0]["settings"]["connection"]["allow_private_networks"], True)
            # ALWAYS deploys via `project_id` (no raw `nofy.deployment/v1` document patch).
            deploy_reqs = [b for _, p, b in recorded if p == "/api/v1/releases/deploy"]
            self.assertEqual(len(deploy_reqs), 1)
            self.assertEqual(deploy_reqs[0]["source"], {"project_id": "priv-proj"})
        finally:
            srv.shutdown()
            srv.server_close()

    def test_suite_probe_helpers_detect_legacy_tmp_paths_and_verify_omni_bundle(self) -> None:
        clean_events = [
            {
                "event": {
                    "type": "tool_started",
                    "call": {"id": "c1", "name": "read_file", "arguments": {"path": "src/reconciler.py"}},
                }
            },
            {
                "event": {
                    "type": "tool_started",
                    "call": {"id": "c2", "name": "run_command", "arguments": {"argv": ["python3"], "cwd": "."}},
                }
            },
        ]
        self.assertEqual(_find_legacy_tmp_prefix_tool_paths(clean_events), [])

        dirty_events = [
            {
                "event": {
                    "type": "tool_started",
                    "call": {"id": "c3", "name": "edit_file", "arguments": {"path": ".tmpAbCdEf/src/reconciler.py"}},
                }
            },
            {
                "event": {
                    "type": "tool_started",
                    "call": {"id": "c4", "name": "run_command", "arguments": {"argv": ["python3"], "cwd": ".tmpZz9911"}},
                }
            },
        ]
        self.assertEqual(
            _find_legacy_tmp_prefix_tool_paths(dirty_events),
            [
                ("edit_file", ".tmpAbCdEf/src/reconciler.py"),
                ("run_command", ".tmpZz9911"),
            ],
        )

        # Verify bundle inspection helpers for unmodified effect-approval and default model_retry.
        bundle_doc = {
            "document": {
                "required_policies": [
                    {"id": "guardrails.floor", "version": "1"},
                    {"id": "effect-approval", "version": "1"},
                ],
                "modules": [
                    {
                        "reference": {"id": "effect-approval", "version": "1"},
                        "factory": "policy.on_tools",
                        "config": {"tools": ["write_file", "edit_file", "make_directory", "run_command"]},
                    },
                    {
                        "reference": {"id": "guardrails.quota", "version": "1"},
                        "factory": "governance.budget_window",
                        "config": {"legacy_retry_cap": None},
                    },
                ],
            }
        }

        class MockInspectHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: object) -> None:
                return

            def do_GET(self) -> None:  # noqa: N802
                raw = json.dumps(bundle_doc).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), MockInspectHandler)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            client = NofyHttpClient(f"http://127.0.0.1:{port}", "inspect-tok-1234")
            floor_ok, floor_detail = _verify_omni_unmodified_policy_floor(client, "rel1234567890")
            self.assertTrue(floor_ok, floor_detail)
            retry_ok, retry_cfg = _verify_omni_default_model_retry(client, "rel1234567890")
            self.assertTrue(retry_ok, str(retry_cfg))
            self.assertEqual(retry_cfg, {"legacy_retry_cap": None})
        finally:
            srv.shutdown()
            srv.server_close()


class TestRunnerCliAndManifest(unittest.TestCase):
    def _load_cli_module(self) -> object:
        script = ROOT / "scripts" / "run-live-eval.py"
        spec = importlib.util.spec_from_file_location("run_live_eval_cli", script)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod

    def test_manifest_loads_all_8_dimensions_and_dispatch_covers_every_suite(self) -> None:
        cli = self._load_cli_module()
        manifest = cli.load_manifest(cli.DEFAULT_MANIFEST)
        all_suites = cli.select_suites(manifest, "all")
        ids = [s["suite_id"] for s in all_suites]
        self.assertEqual(ids, ["S1", "S2", "S3", "S4", "S5", "S6", "S7", "S8"])
        for sid in ids:
            self.assertIn(sid, SUITE_DISPATCH)

        subset = cli.select_suites(manifest, "S1,s6,S8")
        self.assertEqual([s["suite_id"] for s in subset], ["S1", "S6", "S8"])

        with self.assertRaises(ValueError):
            cli.select_suites(manifest, "S99")

    def test_parse_args_defaults_and_custom_flags(self) -> None:
        cli = self._load_cli_module()
        ns = cli.parse_args([])
        self.assertEqual(ns.base_url, "http://127.0.0.1:30000/v1")
        self.assertEqual(ns.model, "qwen4-35b-a3b")
        self.assertEqual(ns.suites, "all")
        self.assertEqual(ns.concurrency, 1)
        self.assertFalse(ns.allow_private)

        ns2 = cli.parse_args(
            [
                "--base-url",
                "https://api.example.invalid/v1",
                "--model",
                "custom-m",
                "--api-key-env",
                "MY_KEY",
                "--allow-private",
                "--suites",
                "S1,S2",
                "--concurrency",
                "2",
                "--out-dir",
                "/tmp/custom-out",
            ]
        )
        self.assertEqual(ns2.model, "custom-m")
        self.assertEqual(ns2.api_key_env, "MY_KEY")
        self.assertTrue(ns2.allow_private)
        self.assertEqual(ns2.suites, "S1,S2")
        self.assertEqual(ns2.concurrency, 2)

    def test_deterministic_eval_run_id_matches_rust_length_prefixed_sha256(self) -> None:
        rid0 = deterministic_eval_run_id("eval-1", "candidate", "case-a")
        rid0_again = deterministic_eval_run_id("eval-1", "candidate", "case-a")
        rid1 = deterministic_eval_run_id("eval-1", "candidate", "case-a", attempt=1)
        self.assertEqual(rid0, rid0_again)
        self.assertTrue(rid0.startswith("eval-candidate-"))
        self.assertEqual(len(rid0), len("eval-candidate-") + 24)
        self.assertNotEqual(rid0, rid1)

    def test_missing_api_key_env_exits_cleanly_with_code_2(self) -> None:
        cli = self._load_cli_module()
        os.environ.pop("NOFY_MISSING_API_KEY_TEST", None)
        rc = cli.main(["--api-key-env", "NOFY_MISSING_API_KEY_TEST", "--suites", "S1"])
        self.assertEqual(rc, 2)


class CampaignReceiptTests(unittest.TestCase):
    def test_structured_coding_campaign_uses_typed_parameters_and_role_evidence(self):
        from live_eval import structured_coding
        spec=importlib.util.spec_from_file_location("rsi_coding_test", SCRIPTS_DIR / "run-rsi-live.py")
        rsi=importlib.util.module_from_spec(spec)
        spec.loader.exec_module(rsi)
        profile=structured_coding.campaign(rsi,"test")
        self.assertEqual(profile["campaign"],{"mode":"formation"})
        cases=profile["cases"]+profile["guard_cases"]+[structured_coding.standalone_case(rsi)]
        self.assertEqual(len({c["id"] for c in cases}),len(cases))
        for case in cases:
            self.assertNotIn("input",case)
            self.assertIsInstance(case["parameters"],str)
            self.assertEqual(case["approval_policy"],"auto_approve_effects")
            self.assertEqual(case["assertions"]["min_distinct_model_runs"],2)
            self.assertEqual(case["assertions"]["require_tool_calls"],["read_file","edit_file"])
            self.assertEqual(case["workspace"]["readonly_paths"],["tests"])
            self.assertEqual(case["verifier"]["processes"],"single")
        ref=lambda name:{"id":name,"version":"1"}
        refs={"model":ref("model"),"planner_tools":[ref("read")],"coder_tools":[ref("read"),ref("edit")],
              "cwd":ref("cwd"),"planner_floor":ref("floor"),"adapter":ref("adapter")}
        planner={"reference":ref("planner"),"definition":{"model":refs["model"],"bindings":[refs["cwd"]],
                 "tool_packs":refs["planner_tools"].copy(),"policies":[refs["planner_floor"]]}}
        coder={"reference":ref("coder"),"definition":{"model":refs["model"],"bindings":[refs["cwd"]],
                 "tool_packs":refs["coder_tools"].copy()}}
        nodes=[
            {"id":"plan","action":{"kind":"agent","agent":ref("planner")},"input":{"from":"input"}},
            {"id":"bind","needs":["plan"],"action":{"kind":"prompt","prompt":refs["adapter"]},
                "input":{"from":"object","fields":{"task":{"from":"input"},"plan":{"from":"node","node":"plan","pointer":"/output"}}}},
            {"id":"code","needs":["bind"],"action":{"kind":"agent","agent":ref("coder")},"input":{"from":"node","node":"bind"}},
        ]
        main={"kind":"workflow","document":{"agents":[planner,coder],"workflows":[{"nodes":nodes}]}}
        self.assertEqual(structured_coding.verify_graph(main,refs)["agents"],["planner","coder"])
        planner["definition"]["tool_packs"].append(ref("edit"))
        with self.assertRaises(RuntimeError): structured_coding.verify_graph(main,refs)
        planner["definition"]["tool_packs"].pop()
        nodes[2]["input"]={"from":"input"}
        with self.assertRaises(RuntimeError): structured_coding.verify_graph(main,refs)
        self.assertFalse(structured_coding.complete_case_evidence({"passed":True,"distinct_model_runs":2},"source"))

    def test_native_campaign_budget_counts_pair_arms_and_one_holdout(self):
        spec=importlib.util.spec_from_file_location("structure_live_budget",SCRIPTS_DIR/"run-structure-live.py")
        module=importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        cap={"max_model_calls":4,"max_total_tokens":40000}
        formation=module.campaign()
        self.assertEqual(module.native_campaign_budget(formation,cap),{
            "case_ceiling":cap,"max_case_authorities":4,"max_model_calls":16,"max_total_tokens":160000})
        paired=module.optimization_campaign("f"*64)
        self.assertEqual(module.native_campaign_budget(paired,cap),{
            "case_ceiling":cap,"max_case_authorities":20,"max_model_calls":80,"max_total_tokens":800000})
        with self.assertRaises(ValueError):
            module.native_campaign_budget(formation,{"max_model_calls":2**64-1,"max_total_tokens":1})
        with self.assertRaises(ValueError):
            module.native_campaign_budget(formation,{"max_model_calls":True,"max_total_tokens":1})

    def test_structural_optimization_profile_has_matched_contract_and_one_final_guard(self):
        spec = importlib.util.spec_from_file_location("structure_live_test", SCRIPTS_DIR / "run-structure-live.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        profile = module.optimization_campaign("a"*64)
        self.assertEqual(profile["campaign"], {"mode":"optimization","baseline_release":"a"*64,"baseline_generation":"1"})
        self.assertTrue(profile["thresholds"]["forbid_any_regression"])
        self.assertEqual(profile["thresholds"]["min_token_savings_if_equal_pass"],0.05)
        self.assertTrue(profile["change_policy"]["forbid_new_resources"])
        self.assertFalse(set(c["id"] for c in profile["cases"]) & set(c["id"] for c in profile["guard_cases"]))
        for case in profile["cases"]+profile["guard_cases"]:
            self.assertEqual(case["assertions"]["min_distinct_model_runs"],2)
            self.assertIn("/value/normalized",case["assertions"]["json_pointer_equals"])
            self.assertIn("/value/label",case["assertions"]["json_pointer_equals"])

    def test_guard_cases_bind_to_guard_evaluation_not_training_id(self):
        from live_eval.client import HttpResponse
        client = NofyHttpClient("http://127.0.0.1:9", "fake-token")
        def result(identity):
            return HttpResponse(200, b"", {"eval_id":identity,"cases":[
                {"case_id":"heldout","run_id":"case-run","passed":True}]}, 0)
        client.request=lambda *args,**kwargs: result("guard-gate-demo")
        self.assertTrue(client.eval_case_results("train-eval",gate_id="gate-demo")["heldout"]["passed"])
        with self.assertRaises(ValueError):
            client.eval_case_results("train-eval")
        client.request=lambda *args,**kwargs: result("train-eval")
        with self.assertRaises(ValueError):
            client.eval_case_results("train-eval",gate_id="gate-demo")

    def test_coding_optimization_uses_shared_task_scoring_and_valid_fixtures(self):
        from live_eval import structured_coding_optimization as opt
        spec=importlib.util.spec_from_file_location("coding_rsi_test",SCRIPTS_DIR/"run-rsi-live.py")
        rsi=importlib.util.module_from_spec(spec);spec.loader.exec_module(rsi)
        ref=lambda x:{"id":x,"version":"1"}
        refs={"model":ref("model"),"cwd":ref("cwd"),"adapter":ref("adapter"),"planner_floor":ref("floor"),
              "planner_tools":[ref("read")],"coder_tools":[ref("read"),ref("edit")]}
        profile=opt.campaign(rsi,"target","a"*64,refs)
        fresh=opt.standalone_case(rsi)
        cases=profile["cases"]+profile["guard_cases"]+[fresh]
        self.assertEqual(len({c["id"] for c in cases}),6)
        self.assertEqual(profile["campaign"],{"mode":"optimization","baseline_release":"a"*64,"baseline_generation":"1"})
        self.assertEqual(profile["thresholds"]["candidate_workflow_handoff"],profile["guard_thresholds"]["candidate_workflow_handoff"])
        self.assertTrue(profile["thresholds"]["forbid_any_regression"])
        baseline=opt.comparator_definition(refs)["document"]
        self.assertEqual(len(baseline["agents"]),1)
        self.assertEqual(baseline["agents"][0]["definition"]["tool_packs"],refs["coder_tools"])
        self.assertEqual(baseline["agents"][0]["definition"]["settings"]["max_steps"],12)
        self.assertEqual(len(baseline["workflows"][0]["nodes"]),1)
        implementations={
            "dependencies.py": """def ordered_jobs(dependencies):
    pending={k:set(v) for k,v in dependencies.items()}
    if any(not deps.issubset(pending) for deps in pending.values()): raise ValueError()
    out=[]
    while pending:
        ready=sorted(k for k,v in pending.items() if not v)
        if not ready: raise ValueError()
        first=ready[0];out.append(first);pending.pop(first)
        for deps in pending.values():deps.discard(first)
    return out
""",
            "reservations.py": """def reserve(stock, requests):
    result=stock.copy()
    for sku,n in requests:
        if sku not in result or n<=0 or result[sku]<n:return None
        result[sku]-=n
    return result
""",
            "rooms.py": """def rooms_needed(intervals):
    points=[]
    for start,end in intervals:
        if start>end:raise ValueError()
        if start<end:points.extend([(start,1),(end,-1)])
    active=best=0
    for t,d in sorted(points):
        active+=d;best=max(best,active)
    return best
""",
            "fields.py": """def split_fields(text):
    out=[''];escaped=False
    for c in text:
        if escaped:out[-1]+=c;escaped=False
        elif c==chr(92):escaped=True
        elif c==',':out.append('')
        else:out[-1]+=c
    if escaped:raise ValueError()
    return out
""",
            "events.py": """def latest_events(events):
    result={}
    for e in events:
        if e['id'] not in result or e['ts']>=result[e['id']]['ts']:result[e['id']]=e
    return list(result.values())
""",
            "credits.py": """def cumulative_credit(rows):
    balances={};out=[]
    for k,n in rows:
        balances[k]=balances.get(k,0)+n;out.append(balances[k])
    return out
""",
        }
        for case in cases:
            self.assertNotIn("min_distinct_model_runs",case["assertions"])
            self.assertNotIn("require_tool_calls",case["assertions"])
            self.assertEqual(case["workspace"]["readonly_paths"],["tests"])
            self.assertEqual(case["verifier"]["args"],["-B","-m","unittest","discover","-s","tests"])
            with tempfile.TemporaryDirectory() as tmp:
                root=Path(tmp)
                for name,text in case["workspace"]["files"].items():
                    f=root/name;f.parent.mkdir(parents=True,exist_ok=True);f.write_text(text)
                    compile(text,name,"exec")
                command=[sys.executable,"-B","-m","unittest","discover","-s","tests"]
                broken=subprocess.run(command,cwd=root,capture_output=True,text=True,timeout=10)
                self.assertNotEqual(broken.returncode,0,case["id"])
                self.assertIn("FAIL",broken.stderr,broken.stderr)
                filename=next(n for n in case["workspace"]["files"] if not n.startswith("tests/"))
                (root/filename).write_text(implementations[filename])
                fixed=subprocess.run(command,cwd=root,capture_output=True,text=True,timeout=10)
                self.assertEqual(fixed.returncode,0,fixed.stderr)

    def test_adaptive_multifile_fixture_contracts_and_overlap(self):
        from live_eval import adaptive_coding as adaptive
        spec=importlib.util.spec_from_file_location("adaptive_rsi_test",SCRIPTS_DIR/"run-rsi-live.py")
        rsi=importlib.util.module_from_spec(spec);spec.loader.exec_module(rsi)
        profile=adaptive.campaign(rsi,"target","a"*64)
        fresh=adaptive.standalone_case(rsi)
        cases=profile["cases"]+profile["guard_cases"]+[fresh]
        self.assertEqual(len({c["id"] for c in cases}),6)
        self.assertNotIn("candidate_workflow_handoff",profile["thresholds"])
        self.assertEqual(profile["round_limit"],1)
        ref=lambda x:{"id":x,"version":"1"}
        refs={"model":ref("model"),"cwd":ref("cwd"),"planner_floor":ref("floor"),"fan_in_adapter":ref("fan-in"),
              "planner_tools":[ref("read")],"coder_tools":[ref("read"),ref("edit")]}
        guide=adaptive.goal("target",refs,"a"*64)
        self.assertIn("single Agent is fully valid",guide)
        for label in ("Single candidate ops: ","Parallel candidate ops: "):
            ops=json.loads(guide.split(label,1)[1].splitlines()[0])
            self.assertEqual(ops[-1]["op"],"upsert_program")
        reference={
            "money.py":"""def line_cents(price,quantity):
    if price<0 or quantity<0:raise ValueError()
    return price*quantity
def tax(cents,basis_points):
    if cents<0 or basis_points<0:raise ValueError()
    return (cents*basis_points+5000)//10000
""",
            "invoice.py":"""from money import line_cents,tax
def invoice(lines,basis_points):
    sub=sum(line_cents(price,qty) for price,qty in lines)
    t=tax(sub,basis_points)
    return {'subtotal':sub,'tax':t,'total':sub+t}
""",
            "identity.py":"""def canonical(name):return name.strip().lower()
def valid(name):
    value=canonical(name)
    return bool(value) and all(c.isascii() and (c.isalnum() or c in '-_') for c in value)
""",
            "directory.py":"""from identity import canonical,valid
def directory(rows):return {canonical(r['name']):r['value'] for r in rows if valid(r['name'])}
""",
            "events.py":"""def dedup(events):
    seen=set();out=[]
    for e in events:
        if e['id'] not in seen:seen.add(e['id']);out.append(e)
    return out
def normalize(event):
    return dict(event,category=event['category'].strip().lower())
""",
            "report.py":"""from events import dedup,normalize
def report(events):
    out={}
    for e in dedup(events):
        e=normalize(e);cat=e['category']
        if cat:out[cat]=out.get(cat,0)+e['amount']
    return out
""",
            "slots.py":"""def overlap(a,b):
    if a[0]>a[1] or b[0]>b[1]:raise ValueError()
    return max(a[0],b[0])<min(a[1],b[1])
""",
            "availability.py":"""from slots import overlap
def available(candidates,busy):
    return [x for x in candidates if x[0]<x[1] and not any(overlap(x,b) for b in busy)]
""",
            "inventory.py":"""def stock(rows):
    out={}
    for sku,n in rows:out[sku]=out.get(sku,0)+n
    return out
""",
            "shipment.py":"""from inventory import stock
def shortages(rows,orders):
    s=stock(rows)
    return {sku:n-s.get(sku,0) for sku,n in stock(orders).items() if n>s.get(sku,0)}
""",
            "units.py":"""def celsius(value,unit):
    if unit=='C':return value
    if unit=='F':return (value-32)*5/9
    raise ValueError()
""",
            "alerts.py":"""from units import celsius
def alerts(readings,threshold):
    return [name for name,value,unit in readings if celsius(value,unit)>=threshold]
""",
        }
        for case in cases:
            self.assertNotIn("min_distinct_model_runs",case["assertions"])
            self.assertNotIn("require_tool_calls",case["assertions"])
            self.assertEqual(case["workspace"]["readonly_paths"],["tests"])
            with tempfile.TemporaryDirectory() as tmp:
                root=Path(tmp)
                for name,source in case["workspace"]["files"].items():
                    f=root/name;f.parent.mkdir(parents=True,exist_ok=True);f.write_text(source)
                    compile(source,name,"exec")
                command=[sys.executable,"-B","-m","unittest","discover","-s","tests"]
                broken=subprocess.run(command,cwd=root,capture_output=True,text=True,timeout=10)
                self.assertNotEqual(broken.returncode,0,case["id"])
                for name in case["workspace"]["files"]:
                    if not name.startswith("tests/"):(root/name).write_text(reference[name])
                fixed=subprocess.run(command,cwd=root,capture_output=True,text=True,timeout=10)
                self.assertEqual(fixed.returncode,0,fixed.stderr)
        row={"case_evidence_digest":"root", "model_overlap_evidence":{"root_evidence_digest":"root",
            "peak_completed_overlap":2,"witnesses":[{"run_id":"a","start_cursor":1,"end_cursor":4},{"run_id":"b","start_cursor":2,"end_cursor":3}]}}
        self.assertTrue(adaptive.overlap_valid(row))
        row["model_overlap_evidence"]["witnesses"][1].update(start_cursor=5,end_cursor=6)
        self.assertFalse(adaptive.overlap_valid(row))
        failed={"case_evidence":{"release":"candidate"},"case_evidence_digest":"root",
            "case_verifier_evidence":"verified","case_workspace_identity":"isolated",
            "case_effective_release":"effective","business_passed":False,"passed":False,
            "usage_evidence_complete":False}
        self.assertTrue(adaptive.business_arm_complete({"failed":failed},[{"id":"failed"}],"candidate"))
        from live_eval import structured_coding_optimization as opt
        self.assertFalse(opt.arm_complete({"failed":failed},[{"id":"failed"}],"candidate"))


    def test_matched_topology_fixtures_mutation_and_stratification(self):
        import ast
        from live_eval import matched_coding as matched
        spec=importlib.util.spec_from_file_location("matched_rsi_test",SCRIPTS_DIR/"run-rsi-live.py")
        rsi=importlib.util.module_from_spec(spec);spec.loader.exec_module(rsi)
        profile=matched.campaign(rsi,"target","a"*64)
        self.assertTrue(profile["guard_before_activation"])
        self.assertEqual(len(profile["cases"]),4)
        self.assertEqual(len(profile["guard_cases"]),2)
        cases=profile["cases"]+profile["guard_cases"]+[matched.standalone_case(rsi)]
        self.assertEqual(len({case["id"] for case in cases}),7)
        by_id={spec[3]:spec for spec in matched.fixtures()}
        for case in cases:
            _,pair,topology,cid,a,b,_,_=by_id[case["id"]]
            self.assertEqual(case["tags"][1:],["pair:"+pair,"topology:"+topology])
            self.assertEqual(case["workspace"]["readonly_paths"],["tests"])
            files=case["workspace"]["files"]
            self.assertEqual(set(files),{a[0],b[0],"tests/test_contract.py"})
            self.assertEqual((files[a[0]],files[b[0]]),(a[1],b[1]))
            self.assertNotEqual(a[1],a[2]);self.assertNotEqual(b[1],b[2])
            deps={n.module for n in ast.walk(ast.parse(b[1])) if isinstance(n,ast.ImportFrom)}
            self.assertEqual(a[0][:-3] in deps,topology=="coupled")
            with tempfile.TemporaryDirectory() as tmp:
                root=Path(tmp)
                for name,source in files.items():
                    path=root/name;path.parent.mkdir(parents=True,exist_ok=True);path.write_text(source)
                command=[sys.executable,*case["verifier"]["args"]]
                for first,second in [(1,1),(2,1),(1,2),(2,2)]:
                    (root/a[0]).write_text(a[first]);(root/b[0]).write_text(b[second])
                    result=subprocess.run(command,cwd=root,capture_output=True,text=True,timeout=10)
                    self.assertIn("Ran 4 tests",result.stderr,(cid,first,second,result.stderr))
                    if first==second==2:
                        self.assertEqual(result.returncode,0,result.stderr)
                    else:
                        self.assertNotEqual(result.returncode,0,(cid,first,second))
                        self.assertIn("FAIL:",result.stderr)
                self.assertEqual((root/"tests/test_contract.py").read_text(),files["tests/test_contract.py"])
        for split in ("train","guard"):
            specs=[s for s in matched.fixtures() if s[0]==split]
            for pair in {s[1] for s in specs}:
                pair_specs=[s for s in specs if s[1]==pair]
                self.assertEqual({s[2] for s in pair_specs},{"disjoint","coupled"})
                sizes=[sum(len(m[1].splitlines()) for m in s[4:6]) for s in pair_specs]
                self.assertLessEqual(max(sizes)-min(sizes),4)
        ids=[c["id"] for c in profile["cases"]]
        def row(usage=True):
            return {"passed":True,"business_passed":True,"usage_evidence_complete":usage,
                    "metrics":{"total_confirmed_tokens":11,"wall_ms":20,"tool_calls":3}}
        base={cid:row() for cid in ids}
        candidate={cid:row() for cid in ids}
        candidate["catalog-labels"]=row(False)
        archive={"baseline":base,"candidate":candidate,"business_complete":True}
        result=matched.summarize(archive,profile["cases"])
        self.assertIsNone(result["disjoint"]["candidate"]["confirmed_tokens"])
        self.assertEqual(result["coupled"]["candidate"]["confirmed_tokens"],22)
        self.assertEqual(result["disjoint"]["baseline"]["case_wall_ms_sum"],40)
        self.assertIsNone(result["coupled"]["candidate"]["peak_completed_overlap"])
        archive["business_complete"]=False
        self.assertIsNone(matched.summarize(archive,profile["cases"])["coupled"]["candidate"])

    def test_paired_case_archive_provenance(self):
        from live_eval.client import HttpResponse
        client = NofyHttpClient("http://127.0.0.1:9", "fake-token")
        body = {"eval_id":"paired","case_arm":"baseline","evidence_source":"archived",
                "verdict":"passed","baseline_release":"locked","baseline_cache_hit":False,
                "cases":[{"case_id":"one","run_id":"baseline-run","passed":True}]}
        def reply(*args, **kwargs):
            self.assertEqual(kwargs["query"], {"include_cases":"true","case_arm":"baseline"})
            return HttpResponse(200,b"",body,0)
        client.request=reply
        self.assertTrue(client.eval_case_results("paired",case_arm="baseline")["one"]["passed"])
        for key, bad in [("case_arm","candidate"),("evidence_source","cache_not_archived"),
                         ("verdict","running"),("baseline_cache_hit",True),("baseline_release",None)]:
            previous=body[key]
            body[key]=bad
            with self.assertRaises(ValueError):
                client.eval_case_results("paired",case_arm="baseline")
            body[key]=previous
        with self.assertRaises(ValueError):
            client.eval_case_results("paired",gate_id="guard",case_arm="baseline")

    def test_ids_come_only_from_successful_matching_tool_receipts(self):
        spec = importlib.util.spec_from_file_location("rsi_test_module", SCRIPTS_DIR / "run-rsi-live.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        actual = "rsi-" + "0a" * 32 + "-1"
        false_id = "rsi-" + "b" * 64 + "-2"
        gate = "rsi-gate-" + "cd" * 32 + "-1"
        def done(tool, field, value, error=False):
            return {"event":{"type":"tool_completed","is_error":error,"result":{
                "tool_id":tool,"value":{field:value}}}}
        events=[
            {"event":{"type":"model_completed","output":false_id}},
            done("nofy_eval_run","eval_id",actual),
            done("nofy_eval_run","eval_id",actual),
            done("nofy_eval_run","eval_id",false_id,True),
            done("nofy_describe","eval_id",false_id),
            done("nofy_gate_promote","gate_id",gate),
        ]
        self.assertEqual(module.campaign_receipt_ids(events,"nofy_eval_run","eval_id"),{actual})
        self.assertEqual(module.campaign_receipt_ids(events,"nofy_gate_promote","gate_id"),{gate})


if __name__ == "__main__":
    unittest.main()
