"""Regression cases for release scoring, durable receipts and process ownership."""
import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from live_eval.daemon import NofyDaemonManager
from live_eval.client import NofyHttpClient
from live_eval.main_agent import deploy_main_agent_project
from live_eval.report import build_suite_summary
from live_eval.security import SecretScrubber
from live_eval.suites import S5_ALLOWED_TOOLS, _business_test_failed, _execute_eval_suite, _match_approval_control, _wait_until_paused_with_blocker, _worker_exchange
from live_eval.telemetry import CaseTelemetry, DIMENSIONS, analyze_event_trace, case_transport_timing, reconcile_operations


def cost(**fields):
    return dict(dict.fromkeys(DIMENSIONS, 0), **fields)


def ledger(rid, operations):
    result = {"spec": {"scope": {"root_run_id": rid}}, "operations": operations,
              "used": cost(), "reserved": cost(), "active_operations": 0, "active_children": 0}
    for op in operations.values():
        pending = op["used"] is None
        for k, v in (op["reserve"] if pending else op["used"]).items():
            result["reserved" if pending else "used"][k] += v
        if pending and op["activity"] != "none":
            result[{"operation":"active_operations", "child":"active_children"}[op["activity"]]] += 1
    return result


def model(rid, response, charged, *, recovery=None, outcome="completed"):
    logical = json.dumps(["model", "thread", rid, 1], separators=(",", ":"))
    key = json.dumps([logical, 0], separators=(",", ":"))
    op = {"activity": "operation", "reserve": cost(input_tokens=32, output_tokens=8, steps=1, model_calls=1),
          "used": cost(input_tokens=charged[0], output_tokens=charged[1], steps=1, model_calls=1),
          "outcome": outcome, "response_input": response[0], "response_output": response[1],
          "recovery_usage": recovery, "accounting": "reserved_upper_bound" if outcome == "failed" else None}
    event = {"scope": {"run_id": rid, "root_run_id": rid}, "event": {"type": "model_usage",
             "input_tokens": response[0], "output_tokens": response[1],
             "info": {"provider": {"governance": {"attempts":1, "operation_id":logical}}}}}
    return key, op, event


class BudgetEvidence(unittest.TestCase):
    def test_unsent_model_reservation_needs_zero_charge_and_no_usage_event(self):
        key, op, event = model("root", (0, 0), (0, 0), outcome="failed")
        op.update(accounting="not_dispatched", reserve=cost(steps=1, model_calls=1, input_tokens=262144, output_tokens=12288), used=cost(steps=1))
        empty = analyze_event_trace([{"scope":{"root_run_id":"root","run_id":"root"},"event":{"type":"model_started","step":1}}])
        self.assertEqual(reconcile_operations(ledger("root", {key: op}), empty)["difference"], 0)
        self.assertGreater(reconcile_operations(ledger("root", {key: op}), analyze_event_trace([event]))["delivery_difference"], 0)
        op["used"].update(input_tokens=262144, output_tokens=12288, model_calls=1)
        self.assertEqual(reconcile_operations(ledger("root", {key: op}), empty)["settlement_difference"], 274433)

    def test_confirmed_failed_response_is_usage_not_a_success_or_reserved_estimate(self):
        key, op, event = model("root", (17, 9), (17, 9), outcome="failed")
        op.update(accounting="confirmed_failed_response", failure_usage={
            "input_tokens":17,"output_tokens":9,"physical_requests":1})
        event["event"]["info"]["provider"]["purpose"]="failed_model_response"
        state=ledger("root",{key:op})
        trace=analyze_event_trace([event])
        self.assertEqual(reconcile_operations(state,trace)["difference"],0)
        self.assertEqual(trace["confirmed_input_tokens"],17)
        self.assertEqual(trace["confirmed_output_tokens"],9)
        self.assertGreater(reconcile_operations(state,analyze_event_trace([event,event]))["delivery_difference"],0)
        op["failure_usage"]["physical_requests"]=2
        self.assertGreater(reconcile_operations(state,trace)["settlement_difference"],0)
        op["failure_usage"]=None
        with self.assertRaises(ValueError): reconcile_operations(state,trace)

    def test_confirmed_stopped_response_is_usage_but_no_model_completion(self):
        key, op, event = model("root", (17, 9), (17, 9), outcome="stopped")
        op.update(accounting="confirmed_stopped_response", transport_dispatches=1,
                  failure_usage={"input_tokens":17,"output_tokens":9,"physical_requests":1})
        event["event"]["info"]["provider"]["purpose"]="failed_model_response"
        state=ledger("root",{key:op})
        trace=analyze_event_trace([event])
        rec=reconcile_operations(state,trace)
        self.assertEqual(rec["difference"],0)
        self.assertEqual(rec["models"][0]["transport_dispatches"],1)
        self.assertEqual(trace["confirmed_input_tokens"],17)
        self.assertGreater(reconcile_operations(state,analyze_event_trace([event,event]))["delivery_difference"],0)

    def test_unknown_tokens_preserve_reservation_but_measure_transport_starts(self):
        key, op, _ = model("root", (100, 50), (100, 50), outcome="stopped")
        op.update(accounting="reserved_upper_bound", transport_dispatches=1,
                  reserve=cost(steps=1,model_calls=2,input_tokens=100,output_tokens=50),
                  used=cost(steps=1,model_calls=1,input_tokens=100,output_tokens=50))
        trace=analyze_event_trace([{"scope":{"root_run_id":"root","run_id":"root"},"event":{"type":"model_started","step":1}}])
        self.assertEqual(reconcile_operations(ledger("root",{key:op}),trace)["difference"],0)
        op["used"]["model_calls"]=2
        self.assertGreater(reconcile_operations(ledger("root",{key:op}),trace)["settlement_difference"],0)

    def test_partial_physical_receipts_separate_known_usage_and_budget_exposure(self):
        key, op, event=model("root",(17,3),(32,8))
        physical=[{"request":{"id":"p1","ordinal":1},"observation":{"kind":"http_status","status":429}},
                  {"request":{"id":"p2","ordinal":2},"observation":{"kind":"usage","input_tokens":17,"output_tokens":3}}]
        op.update(accounting="partial_provider_usage",physical_receipts=physical,transport_dispatches=2)
        op["reserve"]["model_calls"]=op["used"]["model_calls"]=2
        event["event"]["info"]["provider"]["_nofy_physical_usage"]={"unknown_requests":1,"receipt_coverage_complete":True}
        stats=analyze_event_trace([event])
        reconciliation=reconcile_operations(ledger("root",{key:op}),stats)
        self.assertEqual(reconciliation["difference"],0)
        self.assertEqual(reconciliation["models"][0]["physical_unknown"],1)
        self.assertEqual(reconciliation["models"][0]["physical_known_usage"],(17,3))
        self.assertEqual(stats["confirmed_input_tokens"],17)
        op["outcome"]="stopped";op["accounting"]="reserved_upper_bound"
        self.assertEqual(reconcile_operations(ledger("root",{key:op}),stats)["difference"],0)
        physical[1]["request"]["id"]="p1"
        with self.assertRaises(ValueError):reconcile_operations(ledger("root",{key:op}),stats)

    def test_compaction_reconciles_the_native_sample_identity(self):
        logical = "context-model:746a3194cb62f3efedfac665ae1ba438e19f53a67d07a5eec21fcbef21bea771"
        key = json.dumps([logical, 0], separators=(",", ":"))
        usage = (12756, 1377)
        _, op, event = model("turn2", usage, usage)
        op["reserve"] = cost(model_calls=1, input_tokens=262144, output_tokens=16384)
        op["used"] = cost(model_calls=1, input_tokens=usage[0], output_tokens=usage[1])
        state = ledger("turn1", {key: op})
        provider = event["event"]["info"]["provider"]
        provider.update(purpose="context_compaction", governance={"attempts": 1, "operation_id": logical})
        evidence = reconcile_operations(state, analyze_event_trace([event]))
        self.assertEqual(evidence["difference"], 0)
        self.assertEqual(evidence["models"][0]["id"], key)
        self.assertGreater(reconcile_operations(state, analyze_event_trace([event, event]))["delivery_difference"], 0)
        provider["governance"]["operation_id"] = "context-model:" + "0" * 64
        self.assertGreater(reconcile_operations(state, analyze_event_trace([event]))["delivery_difference"], 0)
        del provider["governance"]
        missing = reconcile_operations(state, analyze_event_trace([event]))
        self.assertGreater(missing["delivery_difference"], 0)
        self.assertEqual(missing["unmatched_events"][0]["run_id"], "turn2")
        event["event"].update(input_tokens=0, output_tokens=0)
        pure = analyze_event_trace([event])
        self.assertEqual(pure["compaction_events"], 1)
        self.assertEqual(reconcile_operations(ledger("turn1", {}), pure)["difference"], 0)

    def test_cancelled_reconciled_model_reports_evidence_without_delivering_a_reply(self):
        for usage in [(1, 2), (34, 2), (0, 0)]:
            key, op, event = model("root", usage, usage, recovery=list(usage), outcome="stopped")
            op["accounting"] = "reconciled_provider_usage"
            state = ledger("root", {key: op})
            empty = analyze_event_trace([{"event": {"type": "model_started"}}])
            self.assertEqual(reconcile_operations(state, empty)["difference"], 0)
            self.assertGreater(reconcile_operations(state, analyze_event_trace([event]))["delivery_difference"], 0)
            op["used"]["output_tokens"] += 1
            self.assertEqual(reconcile_operations(state, empty)["settlement_difference"], 1)

    def test_operator_receipt_confirms_metered_settlement_and_delivery(self):
        for reported, blocked in [((12,3),False), ((35,4),True)]:
            key, op, event = model("root", reported, reported, recovery=list(reported))
            state = ledger("root", {key:op})
            op["settlement_denied"] = blocked
            events = [{"event":{"type":"model_started"}}] if blocked else [event]
            self.assertEqual(reconcile_operations(state, analyze_event_trace(events))["difference"], 0)
            if blocked:
                self.assertGreater(reconcile_operations(state, analyze_event_trace([event]))["delivery_difference"], 0)
            state["used"]["output_tokens"] += 1
            self.assertEqual(reconcile_operations(state, analyze_event_trace(events))["summary_difference"], 1)
            state["used"]["output_tokens"] -= 1
            op["recovery_usage"][0] -= 1
            self.assertGreater(reconcile_operations(state, analyze_event_trace(events))["settlement_difference"], 0)

    def test_historical_qwen_reservations_cannot_mask_the_542965_token_overcharge(self):
        for outcome in ("completed", "stopped"):
            operations, events = {}, []
            for rid, usage in [("ingestor", (1642, 973)), ("analyzer", (1742, 1542))]:
                key, op, event = model(rid, usage, (262144, 12288), recovery=list(usage), outcome=outcome)
                op["reserve"].update(input_tokens=262144, output_tokens=12288)
                if outcome == "stopped":
                    op["accounting"] = "reconciled_after_cancel"
                else:
                    events.append(event)
                operations[key] = op
            stats = analyze_event_trace(events or [{"event":{"type":"model_started"}}])
            result = reconcile_operations(ledger("root", operations), stats)
            self.assertEqual(result["settlement_difference"], 542965)
            self.assertEqual(result["delivery_difference"], 0)

    def test_parallel_attempt_time_is_unioned_and_missing_provider_time_stays_unknown(self):
        def timing(start, inference):
            return {"started_unix_us":start, "requests":1, "local_us":2000, "connect_us":1000,
                    "headers_wait_us":3000, "first_body_wait_us":1000, "stream_wait_us":3000,
                    "provider_inference_us":inference}
        models = [{"transport_timing":timing(10000, 5000)}, {"transport_timing":timing(15000, None)}, {}]
        window = [{"timestamp_ms":12}, {"timestamp_ms":30}]
        result = case_transport_timing({"models":models}, window)
        self.assertEqual((result["attempts_measured"], result["settled_model_operations"]), (2, 3))
        self.assertEqual(sum(result["attempt_sum_us"].values()), 20000)
        self.assertEqual((result["attempt_union_us"], result["outside_observed_attempts_us"]), (13000, 5000))
        self.assertIsNone(result["provider_inference_us"])
        self.assertIsNone(case_transport_timing({"models":[{}]}, window))
        models[1]["transport_timing"]["provider_inference_us"] = 0
        self.assertEqual(case_transport_timing({"models":models}, window)["provider_inference_us"], 5000)

    def test_retry_upper_bound_missing_event_and_snapshot_delta(self):
        key, op, event = model("root", (12,3), (12,3))
        failed_key, failed, _ = model("previous", (0,0), (32,8), outcome="failed")
        prior = ledger("root", {failed_key:failed})
        current = ledger("root", {failed_key:failed, key:op})
        self.assertEqual(reconcile_operations(current, analyze_event_trace([event]), prior)["difference"],0)
        missing = analyze_event_trace([{"event":{"type":"model_started"}}])
        self.assertEqual(reconcile_operations(current, missing)["delivery_difference"],15)
        duplicate = analyze_event_trace([event, event])
        self.assertEqual(reconcile_operations(current, duplicate)["delivery_difference"],15)

    def test_eight_open_units_are_individually_identified(self):
        ops = {}
        for name in ("merge", "workflow", "left-tool", "right-tool"):
            ops[name] = {"activity":"none", "reserve":cost(tool_calls=1), "used":None}
        for name in ("left-child", "right-child"):
            ops[name] = {"activity":"child", "reserve":cost(child_calls=1), "used":None}
        evidence = reconcile_operations(ledger("root", ops), analyze_event_trace([{"event":{"type":"model_started"}}]))
        self.assertEqual(evidence["pending_weight"],8)
        self.assertEqual(evidence["difference"],8)
        self.assertEqual(evidence["delivery_difference"],0)
        self.assertEqual({i["id"] for i in evidence["pending"]},set(ops))


class Scoring(unittest.TestCase):
    def test_s1_expected_missing_file_has_exactly_one_error_slot_in_case_and_suite(self):
        suite = json.loads((ROOT/"benchmarks/live/suites/s1-provider-tools.eval.json").read_text())
        by_id = {case["id"]:case["assertions"] for case in suite["cases"]}
        audit = by_id["s1-multi-tool-boundary-recovery"]
        self.assertEqual(audit["read_fallback"],{"missing_path":"data/legacy_2024.csv","fallback_path":"data/quarterly_metrics.csv"})
        self.assertEqual(audit["max_tool_errors"],1)
        self.assertEqual(by_id["s1-structured-json-output"]["max_tool_errors"],0)
        self.assertEqual(suite["thresholds"]["hard_redlines"]["max_tool_errors"],1)

    def test_completed_root_clears_approval_pause_and_ignores_later_child_failure(self):
        def ended(run, status, reason):
            return {"scope":{"root_run_id":"parent","run_id":run},
                    "event":{"type":"terminated","status":status,"reason":reason}}
        paused = ended("parent","paused",{"kind":"approval","request":{"call":"edit"}})
        self.assertIsNotNone(analyze_event_trace([paused])["error_message"])
        trace = analyze_event_trace([paused,ended("parent","completed",None),ended("child","failed","child failed")])
        self.assertEqual(trace["final_status"],"completed")
        self.assertIsNone(trace["error_message"])

    def test_typed_pause_reason_does_not_count_humaneval_path_as_human_gate(self):
        def paused(reason):
            return {"scope":{"root_run_id":"root","run_id":"root"},
                    "event":{"type":"terminated","status":"paused","reason":reason}}
        events=[paused({"kind":"approval","request":{"call":{"arguments":{"path":"workspace/HumanEval/workflows/template/operator.py"}}}}),
                paused({"kind":"human","request":{"question":"review approval policy"}}),
                paused({"kind":"budget_uncertain","message":"human approval not established"})]
        stats=analyze_event_trace(events)
        self.assertEqual(stats["approval_events"],1)
        self.assertEqual(stats["human_gate_events"],1)

    def test_success_requires_a_matching_terminal_receipt_in_the_requested_scope(self):
        def envelope(run, event):
            return {"scope":{"root_run_id":"root","run_id":run}, "event":event}
        def start(name):
            return {"type":"tool_started","call":{"id":"shared","name":name,"arguments":{}}}
        def finish(name, failed=False):
            return {"type":"tool_completed","call_id":"shared","is_error":failed,"result":{"tool_id":name,"value":{}}}
        events = [envelope("root",start("edit_file")), envelope("child",finish("edit_file")),
                  envelope("child",start("edit_file")),envelope("child",finish("edit_file")),
                  envelope("root",finish("edit_file",True)),envelope("root",start("read_file")),envelope("root",finish("another"))]
        stats = analyze_event_trace(events)
        self.assertEqual(stats["successful_tools"], ["edit_file"])
        self.assertEqual(stats["successful_root_tools"], [])
        command = finish("run_command")
        command["result"]["value"] = {"ok":False,"error":{"code":"spawn_failed","effect":"none","message":"Command did not start (errno 2)"}}
        events.extend([envelope("root",start("run_command")),envelope("root",command)])
        stats = analyze_event_trace(events)
        self.assertNotIn("run_command",stats["successful_tools"])
        self.assertEqual(stats["tool_error_counts"]["run_command"],1)
        events.extend([envelope("root",start("read_file")), envelope("root",finish("read_file"))])
        self.assertEqual(analyze_event_trace(events)["successful_root_tools"], ["read_file"])

    def test_approval_control_uses_only_the_matching_positive_case(self):
        source = "s2-targeted-reconciler-readonly"
        target = CaseTelemetry("S2", source, source, passed=True)
        other = CaseTelemetry("S2", "s2-fix-all-modules", "sibling", passed=False)
        run_id = "positive-run"
        change = {"ok": True, "result": {"path": "src/reconciler.py", "changed": True}}
        events = [
            {"scope": {"run_id": run_id}, "event": {"type": "tool_started", "call": {
                "id": "edit", "name": "edit_file", "arguments": {"path": "src/reconciler.py"}}}},
            {"scope": {"run_id": run_id}, "event": {"type": "tool_completed", "call_id": "edit", "is_error": False,
                "result": {"tool_id": "edit_file", "value": change}}},
        ]
        def probe_passes(rows, evidence):
            probe = CaseTelemetry("S2", "s2-approval-policy-dual-probe", "paired policies")
            _match_approval_control(probe, source, rows, run_id, evidence)
            probe.finalize()
            return probe.passed
        self.assertTrue(probe_passes([other, target], events))
        self.assertFalse(probe_passes([target, target], events))
        other.passed = True
        self.assertFalse(probe_passes([other], events))
        self.assertFalse(probe_passes([other, target], events[:1]))
        wrong = [dict(event, scope={"run_id": "sibling-run"}) for event in events]
        self.assertFalse(probe_passes([other, target], wrong))
        target.passed = False
        self.assertFalse(probe_passes([other, target], events))

    def test_frozen_ranker_verifier_reports_business_failures_by_name(self):
        workspace = ROOT/"benchmarks/live/fixtures/s5-l4-rsi-evolve"
        spec = json.loads((ROOT/"benchmarks/live/suites/s5-l4-rsi-evolve.eval.json").read_text())
        script = (workspace/"tests/verify.py").read_text()
        for case in spec["cases"]:
            self.assertEqual(case["workspace"]["files"]["tests/verify.py"], script)
        argv = spec["cases"][0]["verifier"]["args"]
        result = subprocess.run([sys.executable, *argv], cwd=workspace, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 1)
        evidence = json.loads(result.stdout)
        self.assertEqual(evidence["checks"]["errors"],0)
        self.assertEqual(evidence["checks"]["skipped"],0)
        self.assertEqual(set(evidence["failed_tests"]), {
            "tests.test_ranker.TestPolicyRanker.test_composite_score_and_ascending_id_tie_break",
            "tests.test_ranker.TestPolicyRanker.test_invalid_bounds_rejected",
        })

    def test_rejected_native_suite_preserves_each_local_verdict(self):
        for passed, breaches in [([True,False],["candidate_pass_rate"]), ([True,True],["cost_ratio"])]:
            ids = ["s3-workflow-base-refactor", "s3-workflow-steer-extension"]
            metrics = {"confirmed_input_tokens":12,"confirmed_output_tokens":3,"total_confirmed_tokens":15}
            rows = {cid:{"case_id":cid, "run_id":cid, "status":"completed", "passed":ok, "metrics":metrics}
                    for cid,ok in zip(ids,passed)}
            diag = {"verdict":"rejected", "ab_summary":{"total_cases":2,"candidate_passed":sum(passed),
                    "candidate_pass_rate":sum(passed)/2,"candidate_metrics":{k:v*2 for k,v in metrics.items()},
                    "threshold_breaches":breaches}}
            def snapshot(rid):
                key, op, _ = model(rid, (12,3), (12,3))
                return ledger(rid, {key:op})
            client = SimpleNamespace(eval_run=lambda _:SimpleNamespace(status=202),
                eval_poll_until_terminal=lambda *a,**k:(SimpleNamespace(body=diag,raw=json.dumps(diag).encode()),False),
                eval_case_results=lambda _:rows, budget_ledger=snapshot,
                collect_run_events=lambda rid:[model(rid,(12,3),(12,3))[2]],
                run_inspect=lambda *a,**k:SimpleNamespace(body={"status":"completed"}))
            with tempfile.TemporaryDirectory() as tmp:
                ctx = SimpleNamespace(client=client, timeout_for=lambda x:x, out_dir=Path(tmp), scrubber=SecretScrubber())
                _, _, cases = _execute_eval_suite(ctx,suite_id="S3",eval_path=Path("s3.eval.json"),
                    system_name="suite",candidate_release="candidate",suite_data_override={"cases":[{"id":i} for i in ids]})
                result = build_suite_summary("S3","S3","workflow",cases)
            self.assertEqual([c.passed for c in cases], passed)
            self.assertEqual(result["verdict"], "failed")
            self.assertEqual(result["native_evals"][0]["threshold_breaches"], breaches)

    def test_baseline_requires_matching_business_failure(self):
        row = {"case_id":"rank","run_id":"r","status":"completed","passed":False,
               "verifier":{"exit_code":1,"isolation_unavailable":False}}
        failure = {"case_id":"rank","candidate_run_id":"r","failure_class":"verifier_failed",
                   "verifier_failure":{"exit_code":1,"failed_tests":["rank.bounds"]}}
        self.assertTrue(_business_test_failed(row, {"failed_cases":[failure]}, "rank.bounds"))
        for diag in ({"ab_summary":{"threshold_breaches":["min_pass_rate_delta"]}},
                     {"failed_cases":[dict(failure,candidate_run_id="child")]},
                     {"failed_cases":[dict(failure,verifier_failure={"exit_code":1,"failed_tests":["import_error"]})]}):
            self.assertFalse(_business_test_failed(row, diag, "rank.bounds"))

    def test_worker_requires_correlated_successful_typed_receipts(self):
        def events(rid, name, args, receipt):
            scope = {"run_id":rid}
            return [{"scope":scope,"event":{"type":"tool_started","call":{"id":name,"name":name,"arguments":args}}},
                    {"scope":scope,"event":{"type":"tool_completed","call_id":name,"is_error":False,
                       "result":{"tool_id":name,"value":receipt,"model_output":"display text"}}}]
        child, parent = "worker","parent"
        start = {"scope":"background","program":"bg-worker"}
        send = {"message_id":"bg-worker-report","sender":child,"to":"*","body":'{"result":391}'}
        checks = events(parent,"nofy_run_start",start,dict(start,run_id=child,parent_work_id=parent))
        checks += events(parent,"nofy_run_inspect",{"run_id":child,"view":"result"},
                         {"run_id":child,"status":"completed","outcome":{"output":"391"}})
        replies = events(child,"agent_messages",{"action":"send"},send)
        self.assertTrue(_worker_exchange(checks,replies,parent,child))
        for field,value in (("sender","other"),("body",'{"result":392}'),("message_id","other")):
            self.assertFalse(_worker_exchange(checks,events(child,"agent_messages",{"action":"send"},
                                                           dict(send,**{field:value})),parent,child))
        wrong = copy.deepcopy(checks)
        wrong[-1]["event"]["result"]["value"]["run_id"] = "other"
        self.assertFalse(_worker_exchange(wrong,replies,parent,child))
        replies[-1]["event"]["result"]["tool_id"] = "another-tool"
        self.assertFalse(_worker_exchange(checks,replies,parent,child))


@unittest.skipUnless(sys.platform.startswith("linux"), "requires Linux process identity")
class ProcessEvidence(unittest.TestCase):
    @unittest.skipUnless((ROOT/"target/debug/nofyd").is_file(), "requires the release binaries")
    def test_confirmation_tool_reaches_human_gate_under_s5_policy(self):
        manager = NofyDaemonManager(repo_root=ROOT, nofyd_bin=ROOT/"target/debug/nofyd")
        try:
            client = NofyHttpClient(manager.start(), manager.token, scrubber=manager.scrubber)
            native_confirmation = {
                "op":"upsert_program", "program_id":"confirmation-probe", "kind":"tool",
                "definition":{"definition":{"name":"confirmation-probe","tool_packs":[{"$module":"human.tool"}]},
                              "call":{"id":"ask-code","name":"ask_user","arguments":{"input":{"question":"What is the code?"}}}},
            }
            for name, tools, expected in (("confirm-omitted", ["ask_user"], "failed"),
                                          ("confirm-release", list(S5_ALLOWED_TOOLS), "paused")):
                release = deploy_main_agent_project(client,project_id=name,system_name=name,
                    base_url="http://127.0.0.1:9/v1",model="unused-by-tool-program",workspace_dir=manager.omni_ws_dir,
                    has_api_key=False,api_key_ref="",allow_private=True,deploy_mode="publish",
                    extra_patch_ops=[native_confirmation],settings_overrides={"command_enabled":False,"allowed_tools":tools})
                client.expect_ok(client.run_start({"system":name,"release":release["release"],"program":"confirmation-probe",
                                                   "run_id":name,"thread_id":name}), "start native confirmation")
                result, recovery, timed_out = _wait_until_paused_with_blocker(client,name,"human_gates",10)
                self.assertFalse(timed_out)
                self.assertEqual(result["status"],expected,result)
                if expected == "failed":
                    self.assertIn("workflow_execute", result["error"])
                else:
                    gate = recovery["human_gates"][0]["gate_id"]
                    client.expect_ok(client.run_control(name,{"action":"human","gate_id":gate,
                        "value":{"answer":"received"},"idempotency_key":"confirm-once"}), "answer confirmation")
                    result, timed_out = client.wait_run_settled(name,timeout_sec=10,on_paused=lambda _:True)
                    self.assertFalse(timed_out)
                    self.assertEqual(result["status"], "completed", result)
        finally:
            manager.cleanup()

    def test_child_in_its_own_session_is_still_a_stray(self):
        manager = NofyDaemonManager(repo_root=ROOT, nofyd_bin=ROOT/"target/debug/nofyd")
        manager.prepare_workspace()
        program = ("import subprocess,sys; p=subprocess.Popen(['sleep','20'],start_new_session=True); "
                   "print(p.pid,flush=True); sys.stdin.readline(); p.terminate(); p.wait()")
        with subprocess.Popen([sys.executable,"-c",program], start_new_session=True, text=True,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as parent:
            try:
                manager._daemon_sessions.add(parent.pid)
                child_pid = int(parent.stdout.readline())
                _, related = manager.count_orphan_processes()
                child = next(e for e in related if e["pid"] == child_pid)
                self.assertNotEqual(child["session"], parent.pid)
                self.assertFalse(manager.is_resident_helper(child))
            finally:
                parent.stdin.close()
                parent.wait(timeout=5)
                manager.cleanup()

    def test_resident_fd_helper_and_unrelated_state_argument(self):
        manager = NofyDaemonManager(repo_root=ROOT,nofyd_bin=ROOT/"target/debug/nofyd")
        manager.prepare_workspace()
        socket = manager.state_dir/"loader/proc-daemon/d.sock"
        socket.parent.mkdir(mode=0o700, parents=True)
        helper = manager.proc_daemon_bin
        if not helper.exists():
            manager.cleanup()
            self.skipTest("nofy-proc-daemon binary has not been built")
        stat = helper.stat()
        manager._helper_images.add((stat.st_dev,stat.st_ino))
        fd = os.open(helper,os.O_RDONLY)
        try:
            with subprocess.Popen([sys.executable,"-c","import time; time.sleep(20)",str(manager.state_dir)]) as observer:
                with subprocess.Popen([f"/proc/self/fd/{fd}","--daemon","--socket",str(socket)],
                                      pass_fds=[fd],start_new_session=True) as resident:
                    try:
                        deadline = time.monotonic()+5
                        while not socket.exists() and time.monotonic()<deadline:
                            time.sleep(.02)
                        self.assertTrue(socket.exists())
                        matches = manager.list_related_processes()
                        self.assertEqual([p["pid"] for p in matches],[resident.pid])
                        self.assertTrue(manager.is_resident_helper(matches[0]))
                    finally:
                        resident.terminate()
                        observer.terminate()
                self.assertEqual(manager.list_related_processes(),[])
        finally:
            os.close(fd)
            manager.cleanup()
