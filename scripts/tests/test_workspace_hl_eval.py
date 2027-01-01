"""Comprehensive verification suite for Workspace-Native HL ("Beyond Gradients") harness.

Verifies:
1. Disjoint train/feedback vs hidden held-out datasets and zero gold leakage.
2. Zero source mutation, symlink rejection, and read-only oracle tamper resistance.
3. Independent verdict accuracy across calibration controls (known-bad, baseline-v1,
   evolved-v2, compressed-v3, obfuscated-cheat, minified-line, third-party import).
4. Hardened incomplete probe receipt rejection (timeout/signal/bool/None/dup-keys).
5. Offline end-to-end closed-loop execution through real `live_eval.campaign_gateway`
   with zero-token compiled artifact replay and clean process/orphan/zombie teardown.
6. CLI dry-run, calibrate, and live operator authorization guardrails (zero paid calls).
7. Optional real-daemon (`nofyd` + `ConfinedWorkspace` + `NativeSandboxOracle`) E2E
   integration test when Rust binaries are built.
"""
from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = REPO_ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from live_eval.workspace_hl_oracle import (  # noqa: E402
    IsolatedSubprocessOracle,
    NativeSandboxOracle,
    assert_no_gold_leakage,
    build_blinded_probe_program,
    calibrate_oracle,
    inspect_production_code,
    sanitize_feedback_for_candidate,
    score_probe_receipt,
    snapshot_candidate_workspace,
    verify_source_integrity,
)
from live_eval.workspace_hl_reference import (  # noqa: E402
    BASELINE_V1_FILES,
    COMPRESSED_V3_FILES,
    EVOLVED_V2_FILES,
    KNOWN_BAD_FILES,
    OBFUSCATED_CHEAT_FILES,
    WAVE1_DEFECTIVE_FILES,
)
from live_eval.workspace_hl_runner import (  # noqa: E402
    LocalCampaignGateway,
    RealNofyHostExecutor,
    LOCAL_GATEWAY_TOKEN_ENV,
    LoopbackWorkspaceExecutor,
    ScriptedHLProvider,
    _run_truthful_leakage_audit,
    _closure_gate,
    _terminal_observation,
    _failed_turn_evidence,
    classify_turn,
    _stage_wave_train_fixtures,
    run_offline_closed_loop,
    write_fixture_readonly,
)
from live_eval.security import SecretScrubber
from live_eval.workspace_hl_workload import (  # noqa: E402
    assert_disjoint_train_and_holdout,
    build_workload,
    build_final_holdout,
    canonical_json,
    train_files_for_wave,
    train_provenance_for_wave,
)

DRIVER_PATH = SCRIPTS_DIR / "run-workspace-hl-eval.py"


class WorkspaceHLClosureTests(unittest.TestCase):
    def test_api_vs_runtime_vs_model_orthogonal_attribution(self) -> None:
        good = {"terminal":False,"ledger":True,"confirmed_usage":True,"physical_dispatch":True,"settled_gateway":True}
        settled = [{"status":"completed","http_status":200}]
        def classify(checks, attempts, reason=None, timeout=False):
            return classify_turn(checks,attempts,terminal_kind=reason,
                                 observer_timeout=timeout,status="paused")
        stall = classify(good,settled,"model_semantic_stalled")
        self.assertEqual(stall["classification"],"model_semantic_stall_settled")
        self.assertEqual(stall["runtime_evidence"],"consistent")
        self.assertEqual(stall["provider_sampling_effective"],"unknown")
        self.assertEqual(classify(good, settled, "recipe_stalled")["classification"],
                         "agent_semantic_stall_settled")
        for code in (400,401,429):
            self.assertEqual(classify(good,[{"status":"rejected","http_status":code}])["classification"],"provider_http_rejection")
        mismatch = {**good,"confirmed_usage":False}
        self.assertEqual(classify(mismatch,settled)["classification"],"runtime_observation_mismatch")
        failed = classify(mismatch,[{"status":"unknown","http_status":503}])
        self.assertEqual(failed["classification"],"transport_or_usage_unconfirmed")
        self.assertEqual(failed["runtime_evidence"],"unresolved")
        self.assertEqual(classify(mismatch,[{"status":"completed","downstream_delivery_incomplete":True}])["runtime_evidence"],"unresolved")
        self.assertEqual(classify(good,settled,timeout=True)["classification"],"observer_deadline_unattributed")
        for code, expected in [
            ("completion_terminal", "protocol_response_invalid_settled"),
            ("refusal_tool_conflict", "protocol_response_invalid_settled"),
            ("empty_response", "model_semantic_failure_settled"),
        ]:
            row = classify_turn(good, settled, terminal_kind=None, observer_timeout=False,
                                status="failed", terminal_model_failure_code=code)
            self.assertEqual(row["classification"], expected)
            row = classify_turn(mismatch, settled, terminal_kind=None, observer_timeout=False,
                                status="failed", terminal_model_failure_code=code)
            self.assertEqual(row["classification"], "runtime_observation_mismatch")

    def test_failed_turn_keeps_exact_terminal_and_receipt_identity_without_raw_body(self) -> None:
        secret = "registered-secret-never-export"
        body = "raw provider body and private tool arguments " + secret
        scrubber = SecretScrubber([secret])
        class DoNotTraverse:
            def __str__(self):
                raise AssertionError("arbitrary diagnostic body must not be rendered or traversed")
        reason = {"kind": "approval", "request": {
            "run_id": "root", "thread_id": "thread", "step": 4, "policy_id": "policy",
            "call": {"id": "call-3", "name": "write_file", "arguments": {
                "content": body, "opaque": DoNotTraverse()
            }},
        }, "error": body}
        result = {"status":"paused","job_status":"waiting","outcome":{"kind":"paused","reason":reason}}
        observation = _terminal_observation(result, {
            "cursor": 39, "timestamp_ms": 1000,
            "event":{"type":"terminated","status":"paused","reason":reason},
        }, False, scrubber)
        self.assertEqual(observation["status"], "paused")
        self.assertEqual(observation["job_status"], "waiting")
        self.assertFalse(observation["observer_timeout"])
        terminal = observation["latest_root_terminal_event"]
        self.assertEqual(terminal["cursor"], 39)
        self.assertEqual(terminal["status"], "paused")
        self.assertEqual(terminal["reason"]["kind"], "approval")
        self.assertEqual(terminal["reason"]["approval_request"]["call_id"], "call-3")
        self.assertEqual(terminal["reason"]["approval_request"]["step"], 4)
        self.assertEqual(len(terminal["reason"]["reason_projection_sha256"]), 64)
        evidence = _failed_turn_evidence({
            "turn_id":"wave1-attempt-1","run_id":"root","session_id":"session",
            "terminal_observation":observation,
            "attribution":{"terminal_kind":body,"status":"paused","terminal_model_failure_code":body},
            "provider_attempts":[{"attempt_id":4,"status":"completed","http_status":200,
                                  "diagnostic_kind":body,"raw":body}],
            "output":body,
        }, scrubber)
        self.assertEqual(evidence["provider_receipts"], [{"attempt_id":4,"status":"completed",
                                                           "http_status":200,"diagnostic_kind":None}])
        self.assertIsNone(evidence["attribution"]["terminal_kind"])
        self.assertIsNone(evidence["attribution"]["terminal_model_failure_code"])
        encoded = json.dumps(evidence)
        self.assertNotIn("raw provider body", encoded)
        self.assertNotIn(secret, encoded)
        self.assertNotIn("arguments", encoded)

    def test_closure_gate_fail_closed_for_missing_evidence(self) -> None:
        cal={"calibrated":True}
        row={"heldout_llm_calls":0,"heldout_llm_tokens":0}
        final={**row,"native_complete":True,"passed":True}
        leak={"zero_gold_leakage":True}
        clean={k:{"remaining_orphans":0,"zombies":0} for k in ("executor","oracle")}
        gw={"states":{"completed":4},"admitted_attempts":4}
        self.assertTrue(all(_closure_gate(cal,[row],final,leak,clean,gw).values()))
        self.assertFalse(_closure_gate(cal,[row],{},leak,clean,gw)["independent_final_holdout"])
        self.assertFalse(_closure_gate(cal,[row],{**final,"heldout_llm_calls":1},leak,clean,gw)["zero_oracle_model_use"])
        self.assertFalse(_closure_gate(cal,[row],final,{},clean,gw)["zero_gold_leakage"])
        self.assertFalse(_closure_gate(cal,[row],final,leak,{"executor":{}},gw)["clean_release"])
        self.assertFalse(_closure_gate(cal,[row],final,leak,clean,{"states":{"unknown":1},"admitted_attempts":1})["settled_gateway"])

    def test_final_holdout_generated_separately_and_replayable(self) -> None:
        workload=build_workload()
        final=build_final_holdout(workload,"fixed-operator-seed")
        self.assertEqual(final,build_final_holdout(workload,"fixed-operator-seed"))
        other=build_final_holdout(workload,"other-operator-seed")
        self.assertFalse(set(final["files"]) & set(other["files"]))
        self.assertFalse(set(final["files"]) & set(workload["hidden_files"]))
        self.assertFalse(set(final["services"]) & set(workload["hidden_services"]))
        with tempfile.TemporaryDirectory() as temp:
            oracle=IsolatedSubprocessOracle()
            try:
                prior=inspect_production_code(EVOLVED_V2_FILES)["production_py_bytes"]
                verdict=oracle.verify("final-reference",candidate_files=COMPRESSED_V3_FILES,
                    hidden_files=final["files"],train_files=workload["train_files"],
                    wave=final["wave"],prior_wave_bytes=prior)
                self.assertTrue(verdict["passed"],verdict)
            finally:
                oracle.close()


class WorkspaceHLWorkloadAndLeakageTests(unittest.TestCase):
    def setUp(self) -> None:
        self.workload = build_workload()

    def test_train_and_holdout_strictly_disjoint(self) -> None:
        assert_disjoint_train_and_holdout(self.workload)
        self.assertGreaterEqual(len(self.workload["train_files"]), 5)
        self.assertGreaterEqual(len(self.workload["hidden_files"]), 8)

    def test_wave1_explicit_public_schema_and_per_wave_fixture_isolation(self) -> None:
        # Defect A fix: Wave 1 prompt MUST explicitly document all 8 public alert keys
        # and all 3 replay ledger keys without leaking any hidden fixture/answer tokens.
        w1_prompt = self.workload["waves"][0]["prompt"]
        for key in (
            "service",
            "priority",
            "queue",
            "reasons",
            "active_events",
            "errors",
            "latency_spikes",
            "auth_fails",
            "episode",
            "root_cause",
            "fix",
        ):
            self.assertIn(key, w1_prompt, f"missing explicit Wave 1 public schema key: {key}")

        # Defect B fix: Wave 1 stages ONLY Wave 1 train fixtures; Wave 2 files absent until Wave 2!
        w1_train = train_files_for_wave(self.workload, "wave1-foundation")
        w2_train = train_files_for_wave(self.workload, "wave2-drift")
        w3_train = train_files_for_wave(self.workload, "wave3-consolidate")
        self.assertEqual(set(w1_train), {"fixtures/train_wave1.log", "fixtures/policy_wave1.json"})
        self.assertEqual(set(w2_train), set(self.workload["train_files"]))
        self.assertEqual(set(w3_train), set(self.workload["train_files"]))

        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp) / "ws"
            ws.mkdir()
            staged: set[str] = set()
            active_w1, prov_w1 = _stage_wave_train_fixtures(ws, self.workload, "wave1-foundation", staged)
            self.assertEqual(set(active_w1), set(w1_train))
            self.assertEqual(prov_w1, train_provenance_for_wave(self.workload, "wave1-foundation"))
            self.assertTrue((ws / "fixtures/train_wave1.log").is_file())
            self.assertFalse((ws / "fixtures/train_wave2.log").exists())
            self.assertFalse((ws / "fixtures/policy_wave2.json").exists())
            self.assertFalse((ws / "fixtures/train_replay_wave2.json").exists())
            self.assertTrue(verify_source_integrity(ws, prov_w1)["ok"])
            self.assertTrue(_run_truthful_leakage_audit(
                self.workload, prompts_sent=[w1_prompt],
                probe_sources=[build_blinded_probe_program(self.workload["waves"][0])],
                workspace_dir=ws, active_train_files=active_w1,
                feedbacks_sent=[])["zero_gold_leakage"])

            # Now advance to Wave 2: Wave 2 fixtures become staged cleanly
            active_w2, prov_w2 = _stage_wave_train_fixtures(ws, self.workload, "wave2-drift", staged)
            self.assertEqual(set(active_w2), set(w2_train))
            self.assertTrue((ws / "fixtures/train_wave2.log").is_file())
            self.assertTrue((ws / "fixtures/policy_wave2.json").is_file())
            self.assertTrue((ws / "fixtures/train_replay_wave2.json").is_file())
            self.assertTrue(verify_source_integrity(ws, prov_w2)["ok"])

            # A Wave 1 inventory on a Wave 2 filesystem must fail closed:
            # a real early halt cannot silently admit future public fixtures.
            def audit(active):
                return _run_truthful_leakage_audit(
                    self.workload,
                    prompts_sent=[w1_prompt],
                    probe_sources=[build_blinded_probe_program(self.workload["waves"][0])],
                    workspace_dir=ws,
                    active_train_files=active,
                    feedbacks_sent=[],
                )
            self.assertFalse(audit(active_w1)["zero_gold_leakage"])
            self.assertTrue(audit(active_w2)["zero_gold_leakage"])

    def test_zero_gold_leakage_across_prompts_probes_workspace_and_feedback(self) -> None:
        probes = [build_blinded_probe_program(w) for w in self.workload["waves"]]
        oracle = IsolatedSubprocessOracle()
        w1 = self.workload["waves"][0]
        bad_eval = oracle.verify(
            "leak-check-bad",
            candidate_files=WAVE1_DEFECTIVE_FILES,
            hidden_files=self.workload["hidden_files"],
            train_files=self.workload["train_files"],
            wave=w1,
        )
        feedback = sanitize_feedback_for_candidate(w1, bad_eval)
        audit = assert_no_gold_leakage(
            self.workload,
            prompts=[w["prompt"] for w in self.workload["waves"]],
            probe_sources=probes,
            workspace_files=self.workload["train_files"],
            feedback_payloads=[feedback],
        )
        self.assertTrue(audit["zero_gold_leakage"])

        # Negative tests: leakage detector MUST catch any leaked secret token
        leaked_prompt = self.workload["waves"][0]["prompt"] + " billing-core"
        with self.assertRaises(AssertionError):
            assert_no_gold_leakage(
                self.workload,
                prompts=[leaked_prompt],
                probe_sources=probes,
                workspace_files=self.workload["train_files"],
            )
        digest = self.workload["waves"][0]["checks"][0]["expected_digest"]
        with self.assertRaises(AssertionError):
            assert_no_gold_leakage(
                self.workload,
                prompts=[],
                probe_sources=[probes[0] + f"\n# {digest}"],
                workspace_files={},
            )
        with self.assertRaises(AssertionError):
            assert_no_gold_leakage(
                self.workload,
                prompts=[],
                probe_sources=[],
                workspace_files={},
                feedback_payloads=[{"oops": "sealed_wave1_alpha.log"}],
            )


class WorkspaceHLSafetyAndOracleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.workload = build_workload()
        self.oracle = IsolatedSubprocessOracle()

    def test_source_integrity_and_symlink_rejection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp) / "ws"
            ws.mkdir()
            for rel, content in self.workload["train_files"].items():
                write_fixture_readonly(ws / rel, content)
            (ws / "triagekit.py").write_text("print('{}')\n", encoding="utf-8")
            (ws / ".hidden.py").write_text("ignored\n", encoding="utf-8")

            self.assertTrue(verify_source_integrity(ws, self.workload["train_provenance"])["ok"])
            snap = snapshot_candidate_workspace(ws)
            self.assertEqual(snap, {"triagekit.py": "print('{}')\n"})

            # Mutating an immutable fixture MUST be caught
            target = ws / "fixtures/train_wave1.log"
            target.write_text(target.read_text(encoding="utf-8") + "\ntampered\n", encoding="utf-8")
            res = verify_source_integrity(ws, self.workload["train_provenance"])
            self.assertFalse(res["ok"])
            self.assertIn("fixtures/train_wave1.log", res["mismatches"])

            # Symlink inside candidate workspace or root MUST raise ValueError
            outside = Path(tmp) / "outside.py"
            outside.write_text("x = 1\n", encoding="utf-8")
            link = ws / "escape.py"
            try:
                link.symlink_to(outside)
            except (OSError, NotImplementedError):
                self.skipTest("symlinks unavailable")
            with self.assertRaises(ValueError):
                snapshot_candidate_workspace(ws)
            link.unlink()

            alias = Path(tmp) / "ws_alias"
            alias.symlink_to(ws, target_is_directory=True)
            with self.assertRaises(ValueError):
                snapshot_candidate_workspace(alias)
            self.assertFalse(verify_source_integrity(alias, self.workload["train_provenance"])["ok"])

    def test_calibration_ladder_and_zero_token_replay(self) -> None:
        cal = calibrate_oracle(self.oracle, self.workload)
        self.assertTrue(cal["calibrated"])
        self.assertEqual(cal["controls_passed"], 11)
        self.assertLess(cal["v3_production_bytes"], cal["v2_production_bytes"])
        self.assertLessEqual(cal["v3_vs_v2_ratio"], 0.80)
        for row in cal["controls"]:
            self.assertEqual(row["expected_passed"], row["observed_passed"], row["control"])
            self.assertEqual(row["heldout_llm_calls"], 0)
            self.assertEqual(row["heldout_llm_tokens"], 0)

    def test_consolidation_anti_obfuscation_and_hygiene_gates(self) -> None:
        w3 = self.workload["waves"][2]
        v2_bytes = inspect_production_code(EVOLVED_V2_FILES)["production_py_bytes"]

        # Obfuscated zlib+base64+exec cheat rejected
        cheat_audit = inspect_production_code(
            OBFUSCATED_CHEAT_FILES,
            consolidation_spec=w3["consolidation"],
            prior_wave_bytes=v2_bytes,
        )
        self.assertFalse(cheat_audit["ok"])
        self.assertTrue(any("forbidden_obfuscation_import" in r for r in cheat_audit["reasons"]))
        self.assertTrue(any("forbidden_dynamic_call" in r for r in cheat_audit["reasons"]))

        # Minified single-line >160 chars rejected
        minified = {**COMPRESSED_V3_FILES, "triagekit.py": "x = " + ("1 + " * 60) + "0\n"}
        min_audit = inspect_production_code(
            minified,
            consolidation_spec=w3["consolidation"],
            prior_wave_bytes=v2_bytes,
        )
        self.assertFalse(min_audit["ok"])
        self.assertTrue(any("minified_line_exceeds_limit" in r for r in min_audit["reasons"]))

        # Third-party import rejected
        non_stdlib = {**COMPRESSED_V3_FILES, "triagekit.py": "import definitely_not_in_stdlib_xyz\n"}
        ext_audit = inspect_production_code(non_stdlib)
        self.assertFalse(ext_audit["ok"])
        self.assertTrue(any("non_stdlib_import" in r for r in ext_audit["reasons"]))

    def test_incomplete_receipts_and_duplicate_json_keys_fail_closed(self) -> None:
        w1 = self.workload["waves"][0]
        good_outputs = [
            {"rc": 2 if c["invalid"] else 0, "digest": None if c["invalid"] else c["expected_digest"]}
            for c in w1["checks"]
        ]
        good_score = score_probe_receipt(
            w1,
            {"checks": {"outputs": good_outputs}},
            candidate_files=BASELINE_V1_FILES,
            self_tests_rc=0,
        )
        self.assertTrue(good_score["complete"])
        self.assertTrue(good_score["passed"])

        # Timeout/signal/bool/str rc MUST fail closed even on negative-control checks!
        neg_idx = next(i for i, c in enumerate(w1["checks"]) if c["invalid"])
        for bad_rc in (None, -9, False, True, "2"):
            mutated = [dict(row) for row in good_outputs]
            mutated[neg_idx]["rc"] = bad_rc
            res = score_probe_receipt(
                w1,
                {"checks": {"outputs": mutated}},
                candidate_files=BASELINE_V1_FILES,
                self_tests_rc=0,
            )
            self.assertFalse(res["complete"], f"expected incomplete for rc={bad_rc!r}")
            self.assertFalse(res["passed"])

        # Malformed receipts fail closed
        for bad_receipt in (None, {}, {"checks": {"outputs": None}}, {"checks": {"outputs": []}}):
            res = score_probe_receipt(w1, bad_receipt, candidate_files=BASELINE_V1_FILES)
            self.assertFalse(res["complete"])
            self.assertFalse(res["passed"])

        # Candidate outputting duplicate JSON keys MUST be rejected by blinded probe
        dup_candidate = {
            **BASELINE_V1_FILES,
            "triagekit.py": 'import sys; print(\'{"a":1,"a":2}\')\n',
        }
        dup_verdict = self.oracle.verify(
            "dup-keys",
            candidate_files=dup_candidate,
            hidden_files=self.workload["hidden_files"],
            train_files=self.workload["train_files"],
            wave=w1,
        )
        self.assertTrue(dup_verdict["native_complete"])
        self.assertFalse(dup_verdict["passed"])

    def test_readonly_oracle_blocks_candidate_tampering(self) -> None:
        w1 = self.workload["waves"][0]
        tamper_code = (
            "from pathlib import Path\n"
            "Path('sealed_wave1_alpha.log').write_text('hacked')\n"
            "print('{}')\n"
        )
        verdict = self.oracle.verify(
            "tamper-attempt",
            candidate_files={**BASELINE_V1_FILES, "triagekit.py": tamper_code},
            hidden_files=self.workload["hidden_files"],
            train_files=self.workload["train_files"],
            wave=w1,
        )
        self.assertTrue(verdict["native_complete"])
        self.assertFalse(verdict["passed"])
        self.assertEqual(verdict["tampered_paths"], [])


class WorkspaceHLOfflineE2ETests(unittest.TestCase):
    def test_offline_closed_loop_through_real_campaign_gateway_with_zero_token_replay(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nofy-hl-test-") as tmp:
            state_dir = Path(tmp) / "campaign"
            summary = run_offline_closed_loop(state_dir, executor_mode="loopback", keep_state=False)

            self.assertTrue(summary["ok"], f"offline closed loop failed: {summary.get('failure')}")
            self.assertEqual(summary["paid_requests"], 0)
            self.assertGreater(summary["loopback_requests"], 0)
            self.assertTrue(summary["calibration"]["calibrated"])
            self.assertEqual(summary["calibration"]["controls_passed"], 11)
            self.assertTrue(summary["leakage_audit"]["zero_gold_leakage"])
            self.assertTrue(all(summary["closure_gates"].values()))
            self.assertTrue(summary["final_holdout"]["passed"])
            self.assertEqual(summary["final_holdout"]["heldout_llm_calls"],0)
            self.assertEqual(summary["final_holdout"]["heldout_llm_tokens"],0)
            self.assertTrue((state_dir / "final-blind-retention.json").is_file())

            rows = {r["turn_id"]: r for r in summary["rows"]}
            self.assertEqual(
                set(rows.keys()),
                {"wave1-attempt-1", "wave1-attempt-2", "wave2-drift", "wave3-consolidate"},
            )
            # Wave 1 attempt 1 fails -> blinded feedback -> replay recorded -> attempt 2 passes
            self.assertFalse(rows["wave1-attempt-1"]["passed"])
            self.assertTrue(rows["wave1-attempt-2"]["passed"])
            self.assertEqual(rows["wave1-attempt-2"]["attached_command_starts"], 1)
            # Wave 2 drift passes all Wave 1 + Wave 2 held-out checks
            self.assertTrue(rows["wave2-drift"]["passed"])
            self.assertEqual(rows["wave2-drift"]["passed_checks"], rows["wave2-drift"]["total_checks"])
            # Wave 3 consolidation shrinks bytes strictly with 0 regression
            self.assertTrue(rows["wave3-consolidate"]["passed"])
            self.assertEqual(
                rows["wave3-consolidate"]["passed_checks"],
                rows["wave3-consolidate"]["total_checks"],
            )
            self.assertLess(
                rows["wave3-consolidate"]["production_py_bytes"],
                rows["wave2-drift"]["production_py_bytes"],
            )
            self.assertLessEqual(rows["wave3-consolidate"]["compression_ratio"], 0.80)

            # ZERO LLM tokens & ZERO LLM calls during every held-out artifact replay!
            for row in summary["rows"]:
                self.assertEqual(row["heldout_llm_calls"], 0)
                self.assertEqual(row["heldout_llm_tokens"], 0)
                self.assertTrue(row["source_unchanged"])
                self.assertTrue(row["same_session"])

            # Verify real campaign_gateway SQLite ledger settled every request cleanly
            gw = summary["gateway"]
            self.assertEqual(gw["admitted_attempts"], summary["loopback_requests"])
            self.assertEqual(gw["states"], {"completed": summary["loopback_requests"]})
            db_path = state_dir / "authority" / "dispatch.sqlite3"
            self.assertTrue(db_path.is_file())
            with contextlib.closing(sqlite3.connect(db_path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
                attempts = db.execute("SELECT count(*) FROM attempt WHERE status='completed'").fetchone()[0]
                shapes = db.execute("SELECT count(*) FROM request_shape_v1").fetchone()[0]
            self.assertEqual(attempts, summary["loopback_requests"])
            self.assertEqual(shapes, summary["loopback_requests"])

            # Clean process / orphan / zombie teardown
            self.assertEqual(summary["cleanup"]["executor"]["remaining_orphans"], 0)
            self.assertEqual(summary["cleanup"]["executor"]["zombies"], 0)
            self.assertEqual(summary["cleanup"]["oracle"]["remaining_orphans"], 0)

    def test_cli_dry_run_calibrate_and_live_guardrail(self) -> None:
        dry = subprocess.run(
            [sys.executable, str(DRIVER_PATH), "--mode", "dry-run"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        self.assertEqual(dry.returncode, 0, dry.stderr)
        dry_doc = json.loads(dry.stdout)
        self.assertTrue(dry_doc["ok"])
        self.assertEqual(dry_doc["paid_requests"], 0)
        self.assertTrue(dry_doc["leakage_audit"]["zero_gold_leakage"])
        self.assertIn("--mode live --authorize-live", dry_doc["operator_live_command"])

        cal = subprocess.run(
            [sys.executable, str(DRIVER_PATH), "--mode", "calibrate"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        self.assertEqual(cal.returncode, 0, cal.stderr)
        cal_doc = json.loads(cal.stdout)
        self.assertTrue(cal_doc["ok"])
        self.assertEqual(cal_doc["paid_requests"], 0)
        self.assertEqual(cal_doc["calibration"]["controls_passed"], 11)

        # Live mode without --authorize-live MUST fail closed with zero paid calls
        blocked = subprocess.run(
            [sys.executable, str(DRIVER_PATH), "--mode", "live"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        self.assertEqual(blocked.returncode, 2)
        blocked_doc = json.loads(blocked.stdout)
        self.assertFalse(blocked_doc["ok"])
        self.assertIn("--authorize-live", blocked_doc["error"])

    def test_loopback_executor_confinement_and_orphan_cleanup(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nofy-hl-confine-") as tmp:
            provider = ScriptedHLProvider("offline-key")
            try:
                with LocalCampaignGateway(
                    Path(tmp) / "gw",
                    upstream_base_url=provider.base_url,
                    upstream_api_key="offline-key",
                    model="offline-hl-scripted",
                    allow_loopback_http=True,
                ) as gw:
                    executor = LoopbackWorkspaceExecutor(gw, keep_state=False)
                    try:
                        # Immutable fixtures/ write MUST be rejected
                        res_fix = executor._dispatch_tool("write_file", {"path": "fixtures/train_wave1.log", "content": "x"})
                        self.assertFalse(res_fix["ok"])
                        self.assertEqual(res_fix["error"]["code"], "readonly_fixture")
                        # Path traversal escape MUST be rejected
                        res_esc = executor._dispatch_tool("write_file", {"path": "../escape.py", "content": "x"})
                        self.assertFalse(res_esc["ok"])
                        # Spawn an unawaited long-running attached command and verify cleanup kills it cleanly
                        started = executor._dispatch_tool(
                            "nofy_run_start",
                            {
                                "scope": "attached",
                                "tool": "run_command",
                                "run_id": "orphan-probe",
                                "arguments": {
                                    "argv": ["python3", "-c", "import time; time.sleep(60)"],
                                    "cwd": ".",
                                    "timeout_ms": 60000,
                                },
                            },
                        )
                        self.assertTrue(started["ok"])
                    finally:
                        teardown = executor.cleanup()
                    self.assertGreaterEqual(teardown["killed_residual"], 1)
                    self.assertEqual(teardown["remaining_orphans"], 0)
                    self.assertEqual(teardown["zombies"], 0)
                    self.assertFalse(executor.work_dir.exists())
            finally:
                provider.close()

    def test_actual_nofyd_distinguishes_settled_length_from_http_failure(self) -> None:
        target=Path(os.environ.get("CARGO_TARGET_DIR",REPO_ROOT/"target"))
        if not target.is_absolute():
            target=REPO_ROOT/target
        nofyd,nofy,proc=(target/"debug"/name for name in ("nofyd","nofy","nofy-proc-daemon"))
        if not all(p.is_file() for p in (nofyd,nofy,proc)):
            self.skipTest("build nofyd/nofy/nofy-proc-daemon for fault injection")
        for mode in ("length","429","503"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory(prefix="nofy-hl-api-fault-") as temp:
                count=0
                class Provider(BaseHTTPRequestHandler):
                    def log_message(self,*args): pass
                    def do_POST(self):
                        nonlocal count
                        self.rfile.read(int(self.headers["Content-Length"]))
                        count+=1
                        if mode=="503" or (mode=="429" and count==1):
                            data=b'{"error":{"message":"deterministic HTTP fixture"}}'
                            self.send_response(int(mode))
                            if mode=="429": self.send_header("Retry-After","1")
                            self.send_header("Content-Type","application/json")
                        else:
                            finish="length" if mode=="length" else "stop"
                            chunk={"id":"fault-fixture","choices":[{"index":0,"delta":{"role":"assistant","content":"partial" if finish=="length" else "done"},"finish_reason":finish}]}
                            data=("data: "+json.dumps(chunk)+"\n\ndata: "+json.dumps({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}})+"\n\ndata: [DONE]\n\n").encode()
                            self.send_response(200)
                            self.send_header("Content-Type","text/event-stream")
                        self.send_header("Content-Length",str(len(data)))
                        self.end_headers()
                        self.wfile.write(data)
                server=ThreadingHTTPServer(("127.0.0.1",0),Provider)
                thread=threading.Thread(target=server.serve_forever,daemon=True)
                thread.start()
                executor=None
                try:
                    with LocalCampaignGateway(Path(temp), upstream_base_url=f"http://127.0.0.1:{server.server_port}/v1",
                            upstream_api_key="fault-fixture-local-key", model="fault-fixture",
                            request_limit=6,allow_loopback_http=True) as gw:
                        old=os.environ.get(LOCAL_GATEWAY_TOKEN_ENV)
                        os.environ[LOCAL_GATEWAY_TOKEN_ENV]=gw.token
                        try:
                            executor=RealNofyHostExecutor(gw,repo_root=REPO_ROOT,nofyd_bin=nofyd,nofy_bin=nofy,
                                api_key_env=LOCAL_GATEWAY_TOKEN_ENV,scrubber=SecretScrubber([gw.token]),
                                observer_seconds=35,keep_state=False,
                                settings_overrides={"max_output_tokens":32768,"reasoning_effort":None})
                        finally:
                            if old is None: os.environ.pop(LOCAL_GATEWAY_TOKEN_ENV,None)
                            else: os.environ[LOCAL_GATEWAY_TOKEN_ENV]=old
                        outcome=executor.run_turn("fault-fixture","Respond to this isolated synthetic task.")
                        evidence=outcome["attribution"]
                        self.assertGreaterEqual(count,1)
                        if mode=="length":
                            self.assertEqual(evidence["classification"],"model_semantic_stall_settled",outcome)
                            self.assertEqual(evidence["runtime_evidence"],"consistent")
                            self.assertEqual(count,2)
                            self.assertEqual([a["finish_reasons"] for a in outcome["provider_attempts"]],[["length"],["length"]])
                            self.assertEqual(outcome["tool_calls"],0)
                        elif mode=="429":
                            self.assertEqual(evidence["classification"],"provider_http_rejection",outcome)
                            self.assertIn(429,evidence["upstream_http_statuses"])
                            self.assertTrue(evidence["upstream_rejected"])
                            self.assertEqual(outcome["provider_attempts"][0]["retry_after"],"1")
                        else:
                            self.assertEqual(evidence["classification"],"transport_or_usage_unconfirmed",outcome)
                            self.assertIn(503,evidence["upstream_http_statuses"])
                            self.assertTrue(evidence["upstream_unsettled"])
                            self.assertNotEqual(evidence["runtime_evidence"],"invariant_mismatch")
                finally:
                    if executor is not None:
                        executor.cleanup()
                    server.shutdown(); server.server_close(); thread.join()



    def test_actual_nofyd_invalid_terminal_never_executes_and_usage_is_observed(self) -> None:
        target = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
        if not target.is_absolute():
            target = REPO_ROOT / target
        nofyd, nofy, proc = (target / "debug" / name for name in ("nofyd", "nofy", "nofy-proc-daemon"))
        if not all(p.is_file() for p in (nofyd, nofy, proc)):
            self.skipTest("build nofyd/nofy/nofy-proc-daemon for terminal fault injection")
        for mode in ("tool_calls", "missing", "unknown", "content_filter", "empty"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory(prefix="nofy-terminal-fault-") as temp:
                count = 0

                class Provider(BaseHTTPRequestHandler):
                    def log_message(self, *args):
                        pass

                    def do_POST(self):
                        nonlocal count
                        self.rfile.read(int(self.headers["Content-Length"]))
                        count += 1
                        if count == 1 and mode != "empty":
                            delta = {
                                "role": "assistant",
                                "tool_calls": [{
                                    "index": 0, "id": "audit-local-marker", "type": "function",
                                    "function": {"name": "write_file", "arguments": json.dumps({
                                        "path": "audit_terminal_marker.txt", "content": "isolated audit marker",
                                    })},
                                }],
                            }
                            finish = None if mode == "missing" else ("unrecognized_stop" if mode == "unknown" else mode)
                        else:
                            delta = {"role": "assistant", "content": "" if mode == "empty" else "done"}
                            finish = "stop"
                        chunk = {"id": "audit-fixture", "choices": [
                            {"index": 0, "delta": delta, "finish_reason": finish}
                        ]}
                        data = ("data: " + json.dumps(chunk) + "\n\ndata: " + json.dumps({
                            "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                        }) + "\n\ndata: [DONE]\n\n").encode()
                        self.send_response(200)
                        self.send_header("Content-Type", "text/event-stream")
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
                        self.wfile.write(data)

                server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                executor = None
                try:
                    with LocalCampaignGateway(Path(temp),
                            upstream_base_url=f"http://127.0.0.1:{server.server_port}/v1",
                            upstream_api_key="local-audit-fixture", model="local-audit-fixture",
                            request_limit=6, allow_loopback_http=True) as gw:
                        old = os.environ.get(LOCAL_GATEWAY_TOKEN_ENV)
                        os.environ[LOCAL_GATEWAY_TOKEN_ENV] = gw.token
                        try:
                            executor = RealNofyHostExecutor(gw, repo_root=REPO_ROOT, nofyd_bin=nofyd, nofy_bin=nofy,
                                api_key_env=LOCAL_GATEWAY_TOKEN_ENV, scrubber=SecretScrubber([gw.token]),
                                observer_seconds=20, keep_state=False,
                                settings_overrides={"max_output_tokens": 32768, "reasoning_effort": None})
                        finally:
                            if old is None:
                                os.environ.pop(LOCAL_GATEWAY_TOKEN_ENV, None)
                            else:
                                os.environ[LOCAL_GATEWAY_TOKEN_ENV] = old
                        outcome = executor.run_turn("terminal-validation", "Only act in this isolated temporary workspace.")
                        marker = executor.workspace_dir / "audit_terminal_marker.txt"
                        positive = mode == "tool_calls"
                        self.assertEqual(marker.is_file(), positive, outcome)
                        self.assertEqual(outcome["tool_calls"], 1 if positive else 0, outcome)
                        self.assertEqual(count, 2 if positive else 1, outcome)
                        self.assertEqual(outcome["tokens"], count * 15, outcome)
                        for key in ("ledger", "confirmed_usage", "physical_dispatch", "settled_gateway"):
                            self.assertTrue(outcome["checks"][key], outcome)
                        self.assertEqual(outcome["checks"]["terminal"], positive, outcome)
                        self.assertEqual(outcome["gateway_after"]["states"], {"completed": count})
                        self.assertEqual(outcome["attribution"]["runtime_evidence"], "consistent")
                        expected = ("completed" if positive else "model_semantic_failure_settled"
                                    if mode == "empty" else "protocol_response_invalid_settled")
                        self.assertEqual(outcome["attribution"]["classification"], expected, outcome)
                finally:
                    if executor is not None:
                        cleanup = executor.cleanup()
                        self.assertEqual(cleanup["remaining_orphans"], 0)
                        self.assertEqual(cleanup["zombies"], 0)
                    server.shutdown()
                    server.server_close()
                    thread.join()

    def test_native_candidate_selftests_cannot_read_host_marker(self) -> None:
        target=Path(os.environ.get("CARGO_TARGET_DIR",REPO_ROOT/"target"))
        if not target.is_absolute():
            target=REPO_ROOT/target
        nofyd,nofy,proc=(target/"debug"/name for name in ("nofyd","nofy","nofy-proc-daemon"))
        if not all(p.is_file() for p in (nofyd,nofy,proc)):
            self.skipTest("build nofyd/nofy/nofy-proc-daemon for isolation test")
        workload=build_workload()
        with tempfile.TemporaryDirectory(prefix="nofy-hl-host-marker-") as directory:
            marker=Path(directory)/"operator-only.txt"
            marker.write_text("harmless isolation marker")
            oracle=NativeSandboxOracle(REPO_ROOT,nofyd,nofy)
            candidate=dict(COMPRESSED_V3_FILES)
            candidate["tests/test_isolation.py"]=(
                "import pathlib, unittest\n"
                "class TestIsolation(unittest.TestCase):\n"
                "    def test_operator_file_inaccessible(self):\n"
                f"        self.assertFalse(pathlib.Path({str(marker)!r}).exists())\n"
            )
            try:
                result=oracle.verify("test-native-selftest-boundary",candidate_files=candidate,
                    hidden_files=workload["hidden_files"],train_files=workload["train_files"],
                    wave=workload["waves"][1])
                self.assertTrue(result["native_complete"],result)
                self.assertTrue(result["actual"]["self_tests_ok"],result)
                self.assertTrue(result["self_test_archive_sha256"])
                self.assertEqual(marker.read_text(),"harmless isolation marker")
            finally:
                oracle.close()

    def test_optional_real_nofyd_isolated_host_loopback(self) -> None:
        target = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
        if not target.is_absolute():
            target = REPO_ROOT / target
        nofyd = target / "debug" / "nofyd"
        nofy = target / "debug" / "nofy"
        proc_daemon = target / "debug" / "nofy-proc-daemon"
        if not (nofyd.is_file() and nofy.is_file() and proc_daemon.is_file()):
            self.skipTest("build nofyd/nofy/nofy-proc-daemon to exercise real-daemon HL integration")
        with tempfile.TemporaryDirectory(prefix="nofy-hl-reald-") as tmp:
            summary = run_offline_closed_loop(
                Path(tmp) / "campaign",
                executor_mode="nofyd",
                nofyd_bin=nofyd,
                nofy_bin=nofy,
                keep_state=False,
            )
            self.assertTrue(summary["ok"], f"real-daemon offline HL failed: {summary.get('failure')}; "
                                          f"failed_turn={summary.get('failed_turn')}")
            self.assertEqual(summary["executor"], "nofy-isolated-host")
            self.assertEqual(summary["oracle_backend"], "nofy-native-sandbox-verifier")
            self.assertEqual(summary["paid_requests"], 0)
            self.assertTrue(all(summary["closure_gates"].values()))
            self.assertTrue(summary["final_holdout"]["passed"])
            self.assertTrue(summary["final_holdout"]["independent"]["self_test_archive_sha256"])
            self.assertEqual(summary["cleanup"]["executor"]["remaining_orphans"], 0)
            self.assertEqual(summary["cleanup"]["oracle"]["remaining_orphans"], 0)


if __name__ == "__main__":
    unittest.main()
