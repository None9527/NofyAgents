"""Opt-in actual case Host integration with a deterministic local provider.

This tests wiring, isolation, released graph and scheduler behavior, not LLM
skill. Provider receives no external credential, uses fixed reference edits,
and confirms real readonly/atomic write tool calls through the runtime.
"""
import hashlib
import shutil
import socketserver
from types import SimpleNamespace
from unittest.mock import patch
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0,str(SCRIPTS))
from live_eval import topology_execution, topology_fixtures, topology_plan


def scripted_provider(fixtures, errors, lock, counts, force_waiting, trace, *, numeric=False, omit_usage=None):
    class Provider(BaseHTTPRequestHandler):
        def log_message(self,*args):
            pass
        def do_POST(self):
            try:
                request=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                contents=json.dumps(request["messages"],ensure_ascii=False)
                fixture=next(f for f in fixtures if f.task in contents)
                available={t["function"]["name"] for t in request.get("tools",[])}
                writer="write_file" in available
                previous=[call["function"]["name"] for m in request["messages"]
                          for call in m.get("tool_calls",[])]
                calls=[]
                keys=list(fixture.fixes)
                handed_off = "Readonly analysis complete." in contents
                if force_waiting.is_set() and (not numeric or not writer or handed_off):
                    if writer:
                        raise ValueError("retained fixture must not admit the writer")
                    calls=[("read_file",{"path":keys[0]})]
                elif not previous:
                    targets=keys if writer else [keys[1] if "responsibility group B in the task" in contents else keys[0]]
                    calls=[("read_file",{"path":name}) for name in targets]
                elif writer and "write_file" not in previous:
                    targets=fixture.repaired(keys)
                    calls=[("write_file",{"path":name,"content":targets[name],
                          "expected_sha256":hashlib.sha256(fixture.files[name].encode()).hexdigest()}) for name in keys]
                elif writer:
                    if sum(name=="write_file" for name in previous)!=2:
                        raise ValueError("expected two scoped file writes")
                else:
                    if "write_file" in previous:
                        raise ValueError("readonly tool authority changed")
                with lock:
                    trace.append((fixture.id, "writer" if writer else "analyst", handed_off))
                    counts["requests"]+=1
                    counts["read"]+=sum(n=="read_file" for n,_ in calls)
                    counts["write"]+=sum(n=="write_file" for n,_ in calls)
                # Deterministic artificial service time exposes scheduler
                # overlap without depending on provider queue behavior.
                time.sleep(0.18)
                call_id=uuid.uuid4().hex
                if calls:
                    delta={"role":"assistant","tool_calls":[{"index":i,"id":f"call_{call_id}_{i}",
                        "type":"function","function":{"name":n,"arguments":json.dumps(a)}} for i,(n,a) in enumerate(calls)]}
                    finish="tool_calls"
                else:
                    delta={"role":"assistant","content":"Verified source inspection and targeted repair." if writer else "Readonly analysis complete."}
                    finish="stop"
                prompt_tokens = 100 if numeric and writer and not handed_off else 10
                frames=[{"id":"test_"+call_id,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]},
                        {"id":"test_"+call_id,"choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":5}}]
                if omit_usage is not None and omit_usage.is_set():
                    frames=frames[:1]
                if request.get("stream"):
                    data=("".join("data: "+json.dumps(x)+"\n\n" for x in frames)+"data: [DONE]\n\n").encode()
                    content_type="text/event-stream"
                else:
                    message={k:v for k,v in delta.items()}
                    if "tool_calls" in message:
                        message["tool_calls"]=[{k:v for k,v in row.items() if k!="index"} for row in message["tool_calls"]]
                    response={"id":"test_"+call_id,"choices":[{"index":0,"message":message,"finish_reason":finish}]}
                    if omit_usage is None or not omit_usage.is_set():
                        response["usage"]={"prompt_tokens":prompt_tokens,"completion_tokens":5}
                    data=json.dumps(response).encode()
                    content_type="application/json"
                self.send_response(200)
                self.send_header("Content-Type",content_type);self.send_header("Content-Length",str(len(data)))
                self.end_headers();self.wfile.write(data)
            except Exception as exc:
                errors.append(str(exc))
                self.send_error(500)
    return Provider


@unittest.skipUnless(os.getenv("NOFY_TOPOLOGY_NATIVE_BIN"),"opt-in real nofyd case Host")
class NativeTopologyTest(unittest.TestCase):
    def test_numeric_plan_is_frozen_and_never_dispatches(self):
        requests = []
        class NoDispatch(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass
            def reject(self):
                requests.append(self.path)
                self.send_error(500)
            do_GET = do_POST = do_HEAD = reject
        with ThreadingHTTPServer(("127.0.0.1", 0), NoDispatch) as server, tempfile.TemporaryDirectory() as tmp:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                out = Path(tmp) / "prepared"
                cmd = [sys.executable, str(SCRIPTS / "run-topology-live.py"),
                       "--study", "numeric-v2", "--base-url", f"http://127.0.0.1:{server.server_port}/v1",
                       "--model", "local-plan-only", "--allow-private",
                       "--nofyd-bin", os.environ["NOFY_TOPOLOGY_NATIVE_BIN"],
                       "--nofy-bin", os.environ["NOFY_TOPOLOGY_CLIENT_BIN"], "--out-dir", str(out)]
                # Non-dry execution must fail before even creating a directory.
                refused = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
                self.assertNotEqual(refused.returncode, 0)
                self.assertFalse(out.exists())
                completed = subprocess.run(cmd + ["--dry-run"], capture_output=True, text=True, timeout=90)
                report = json.loads((out / "topology-report.json").read_text())
                self.assertEqual(completed.returncode, 0, (completed.stderr, report.get("error")))
                self.assertEqual(report["status"], "prepared_no_model_calls")
                self.assertEqual(report["budget_ceiling"], topology_plan.BUDGET)
                self.assertIsNone(report["activation"])
                self.assertTrue(all(not rows for rows in report["rows"].values()))
                digest = report["prepared_plan_digest"]
                plan = topology_plan.verify(out, digest)
                self.assertEqual(plan["train"], list(topology_plan.TRAIN))
                self.assertEqual(plan["holdout"], list(topology_plan.HOLDOUT))
                self.assertEqual(plan["profile"]["identity"], subprocess.check_output(
                    [os.environ["NOFY_TOPOLOGY_NATIVE_BIN"], "case-host-profile-id", "--file",
                     str(out / "case-host-profile.json")], text=True).strip())
                with self.assertRaises(ValueError):
                    topology_plan.verify(out, "wrong")
                filenames = ["case-host-profile.json", "single-deployment.json",
                             "serial-deployment.json", "parallel-deployment.json",
                             *("plan-case-" + cid + ".json" for cid in topology_plan.TRAIN + topology_plan.HOLDOUT)]
                for name in filenames:
                    path = out / name
                    before = path.read_bytes()
                    path.write_bytes(before + bytes([32]))
                    with self.assertRaises(ValueError, msg=name):
                        topology_plan.verify(out, digest)
                    path.write_bytes(before)
                p = out / "plan-case-independent-telemetry.json"
                hidden = out / "same-data.json"
                p.rename(hidden)
                p.symlink_to(hidden.name)
                with self.assertRaises(ValueError):
                    topology_plan.verify(out, digest)
                self.assertEqual(requests, [])
            finally:
                server.shutdown()
                thread.join()

    def test_approved_live_static_binding_and_single_use(self):
        connections = []
        class NoDispatch(socketserver.BaseRequestHandler):
            def handle(self):
                connections.append(True)
        with socketserver.ThreadingTCPServer(("127.0.0.1", 0), NoDispatch) as server, tempfile.TemporaryDirectory() as tmp:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                root = Path(tmp)
                source = root / "prepared"
                auth = root / "authorization"
                auth.mkdir(mode=0o700)
                binary = os.environ["NOFY_TOPOLOGY_NATIVE_BIN"]
                endpoint = f"https://127.0.0.1:{server.server_address[1]}/v1/"
                model = "offline-live-contract"
                dummy = "not-a-real-credential-test-only"
                env = dict(os.environ, NOFY_FAKE_PREP="placeholder-only")
                cmd = [sys.executable, str(SCRIPTS/"run-topology-live.py"),
                       "--study", "numeric-v3-mirrored", "--dry-run", "--base-url", endpoint,
                       "--model", model, "--api-key-env", "NOFY_FAKE_PREP",
                       "--nofyd-bin", binary, "--nofy-bin", os.environ["NOFY_TOPOLOGY_CLIENT_BIN"],
                       "--out-dir", str(source)]
                run = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=90)
                report = json.loads((source/"topology-report.json").read_bytes())
                self.assertEqual(run.returncode, 0, report.get("error"))
                digest = report["prepared_plan_digest"]
                plan = topology_plan.verify(source, digest)
                self.assertEqual(plan["arm_order"], {topology_plan.TRAIN[0]: ["single","serial","parallel"],
                    topology_plan.TRAIN[1]: ["parallel","serial","single"]})
                topology_execution.write_json(auth/topology_execution.LIVE_APPROVAL,
                    {"schema":"nofy.live-topology-authorization/v1", "approval_reference":"offline-test",
                     "plan_digest":digest, "budget":topology_plan.BUDGET, "activation":False})
                approved = [sys.executable, str(SCRIPTS/"run-topology-approved-live.py"),
                    "--approved-live", "--plan-dir", str(source), "--plan-digest", digest,
                    "--approval-dir", str(auth), "--nofyd-bin", binary]
                live_env = dict(os.environ, NOFY_RSI_LIVE_BASE_URL=endpoint, NOFY_RSI_LIVE_MODEL=model,
                                NOFY_RSI_LIVE_API_KEY=dummy, HTTP_PROXY="https://not-allowed.invalid",
                                NOFY_SECRET_OTHER="never-forward")
                pre = subprocess.run(approved+["--preflight-only"], env=live_env,
                                     capture_output=True, text=True, timeout=60)
                self.assertEqual(pre.returncode, 0, pre.stderr)
                self.assertFalse((auth/topology_execution.MARKER).exists())
                self.assertFalse((source/topology_execution.MARKER).exists())
                for key,wrong in (("NOFY_RSI_LIVE_BASE_URL","https://wrong.invalid/v1"),
                        ("NOFY_RSI_LIVE_MODEL","wrong-model"), ("NOFY_RSI_LIVE_API_KEY","")):
                    fail = subprocess.run(approved+["--preflight-only"], env=dict(live_env, **{key:wrong}),
                                          capture_output=True,text=True,timeout=60)
                    self.assertNotEqual(fail.returncode,0)
                self.assertEqual(connections, [])
                duplicate=root/"copy"
                shutil.copytree(source,duplicate)
                args=SimpleNamespace(plan_dir=str(source),plan_digest=digest,approval_dir=str(auth),
                                     nofyd_bin=binary,out_dir=str(root/"execution"))
                slots=[]
                def unknown_case(args,out,case,arm,release,profile,env,scrubber,*,prepared):
                    slots.append((case["id"],arm))
                    self.assertEqual(env[topology_execution.LIVE_CHILD_ENV],dummy)
                    self.assertNotIn("HTTP_PROXY",env)
                    self.assertNotIn("NOFY_SECRET_OTHER",env)
                    self.assertNotIn("NOFY_RSI_LIVE_API_KEY",env)
                    self.assertNotIn(dummy, str(prepared))
                    raise RuntimeError("simulated unknown case disposition")
                with patch.dict(os.environ,live_env,clear=True):
                    self.assertEqual(topology_execution.execute(args,unknown_case,approved_live=True),1)
                    self.assertEqual(slots,[(topology_plan.TRAIN[0],"single")])
                    self.assertTrue((auth/topology_execution.MARKER).exists())
                    self.assertTrue((source/topology_execution.MARKER).exists())
                    result=json.loads((root/"execution"/"topology-report.json").read_bytes())
                    self.assertEqual(result["status"],"incomplete_unknown_slot")
                    self.assertEqual(len(result["slots"]),1)
                    with self.assertRaisesRegex(ValueError,"already consumed"):
                        topology_execution.execute(SimpleNamespace(**{**vars(args),"plan_dir":str(duplicate),
                            "out_dir":str(root/"repeat")}),unknown_case,approved_live=True)
                self.assertEqual(connections,[])
                self.assertNotIn(dummy,(root/"execution"/"topology-report.json").read_text())
            finally:
                server.shutdown()
                thread.join()

    def test_prepared_numeric_exact_execution(self):
        fixtures=topology_fixtures.fixtures()
        errors=[]; lock=threading.Lock(); trace=[]
        counts={"read":0,"write":0,"requests":0}; waiting=threading.Event(); omit_usage=threading.Event()
        provider=scripted_provider(fixtures,errors,lock,counts,waiting,trace,numeric=True,omit_usage=omit_usage)
        with ThreadingHTTPServer(("127.0.0.1",0),provider) as server, tempfile.TemporaryDirectory() as tmp:
            thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
            try:
                root=Path(tmp)
                binary=os.environ["NOFY_TOPOLOGY_NATIVE_BIN"]
                def prepare(name):
                    out=root/name
                    cmd=[sys.executable,str(SCRIPTS/"run-topology-live.py"),"--study","numeric-v3-mirrored",
                         "--dry-run","--base-url",f"http://127.0.0.1:{server.server_port}/v1",
                         "--model","local-numeric-fixture","--allow-private","--nofyd-bin",binary,
                         "--nofy-bin",os.environ["NOFY_TOPOLOGY_CLIENT_BIN"],"--out-dir",str(out)]
                    before=counts.copy()
                    run=subprocess.run(cmd,capture_output=True,text=True,timeout=90)
                    report=json.loads((out/"topology-report.json").read_text())
                    self.assertEqual(run.returncode,0,(run.stderr,report.get("error")))
                    self.assertEqual(counts,before,"preparation must never dispatch")
                    return out,report["prepared_plan_digest"]
                def command(source,digest,out):
                    return [sys.executable,str(SCRIPTS/"run-topology-prepared.py"),"--synthetic-local",
                            "--plan-dir",str(source),"--plan-digest",digest,"--out-dir",str(out),
                            "--nofyd-bin",binary]
                source,digest=prepare("frozen-plan")
                plan=topology_plan.verify(source,digest)
                out=root/"execution"
                wrong=subprocess.run(command(source,"wrong",out),capture_output=True,text=True,timeout=15)
                self.assertNotEqual(wrong.returncode,0)
                self.assertFalse(out.exists())
                self.assertEqual(counts["requests"],0)
                # Native must independently reject a changed advertised lock
                # even if an operator mistakenly hashes the changed bytes.
                corrupt=root/"bad-deployment.json"
                changed=json.loads((source/"parallel-deployment.json").read_bytes())
                changed["system"]["digest"]="0"*64
                corrupt.write_text(json.dumps(changed))
                preflight=[binary,"case-host-preflight","--profile-file",str(source/"case-host-profile.json"),
                           "--deployment",str(corrupt),"--program","main","--case-file",
                           str(source/"plan-case-independent-telemetry.json")]
                refused=subprocess.run(preflight,cwd=root,capture_output=True,text=True,timeout=15)
                self.assertNotEqual(refused.returncode,0)
                self.assertFalse((root/"case-hosts").exists())
                self.assertEqual(counts["requests"],0)
                self.assertFalse((source/topology_execution.MARKER).exists())
                result=subprocess.run(command(source,digest,out),capture_output=True,text=True,timeout=240)
                report=json.loads((out/"topology-report.json").read_text())
                self.assertEqual(result.returncode,0,(result.stderr,report.get("error")))
                self.assertFalse(errors,errors)
                self.assertEqual(report["status"],"candidate_holdout_qualified_not_activated",report)
                self.assertTrue(report["native_preflight"])
                self.assertIsNone(report["activation"])
                self.assertEqual(report["prepared_plan_digest"],digest)
                self.assertEqual(report["budget_ceiling"],topology_plan.BUDGET)
                self.assertEqual(report["qualified_for_holdout"],"parallel")
                self.assertEqual(set(report["holds"]),set(topology_plan.HOLDOUT))
                self.assertEqual(len(report["slots"]),8)
                expected=[(cid,arm) for cid in plan["train"] for arm in plan["arm_order"][cid]]
                expected += [(cid,"parallel") for cid in plan["holdout"]]
                self.assertEqual([(s["intent"]["case_id"],s["intent"]["arm"]) for s in report["slots"]],expected)
                self.assertEqual(len({s["receipt"]["authority"] for s in report["slots"]}),8)
                self.assertTrue(all(s["disposition"]=="scored" and s["receipt"]["quality_passed"]
                                    and s["receipt"]["original_score_digest"] for s in report["slots"]))
                for slot in report["slots"]:
                    index=slot["intent"]["index"]
                    self.assertEqual(json.loads((out/f"slot-{index:02d}-intent.json").read_text()),slot["intent"])
                    self.assertEqual(json.loads((out/f"slot-{index:02d}-receipt.json").read_text()),slot["receipt"])
                    self.assertEqual(slot["intent"]["profile"],plan["profile"]["identity"])
                    self.assertEqual(slot["intent"]["release"],plan["arms"][slot["intent"]["arm"]]["release"])
                self.assertEqual(topology_plan.verify(out/"frozen",digest),plan)
                self.assertEqual(json.loads((source/topology_execution.MARKER).read_text()),
                                 json.loads((out/topology_execution.MARKER).read_text()))
                self.assertEqual(counts["write"],16)
                self.assertEqual(counts["requests"],48)
                first_holdout=next(i for i,item in enumerate(trace) if item[0] in topology_plan.HOLDOUT)
                self.assertEqual(first_holdout,34)
                before=counts.copy()
                replay=root/"must-not-replay"
                repeated=subprocess.run(command(source,digest,replay),capture_output=True,text=True,timeout=15)
                self.assertNotEqual(repeated.returncode,0)
                self.assertFalse(replay.exists())
                snapshot_replay=root/"must-not-execute-snapshot"
                repeated=subprocess.run(command(out/"frozen",digest,snapshot_replay),capture_output=True,text=True,timeout=15)
                self.assertNotEqual(repeated.returncode,0)
                self.assertFalse(snapshot_replay.exists())
                self.assertEqual(counts,before)
                # New, separate synthetic plan: the first single writer
                # closes, then a readonly analyst is forced to its local
                # step cap. No parallel arm, second case or holdout follows.
                stopped_source,stopped_digest=prepare("stopped-plan")
                waiting.set()
                stopped=root/"stopped-execution"
                before=len(trace)
                run=subprocess.run(command(stopped_source,stopped_digest,stopped),
                                   capture_output=True,text=True,timeout=180)
                report=json.loads((stopped/"topology-report.json").read_text())
                self.assertEqual(run.returncode,1,(run.stderr,report.get("error")))
                self.assertEqual(report["status"],"incomplete_retained_case",report)
                self.assertEqual(len(report["slots"]),2)
                self.assertEqual(report["slots"][0]["disposition"],"scored")
                self.assertEqual(report["slots"][1]["disposition"],"retained_waiting")
                self.assertEqual(report["slots"][1]["receipt"]["status"],"retained_waiting")
                self.assertTrue(report["slots"][1]["receipt"]["original_score_digest"])
                retained=report["rows"]["serial"][topology_plan.TRAIN[0]]
                evidence=retained["budget_stop_evidence"]
                self.assertEqual(evidence["root_evidence_digest"],retained["case_evidence_digest"])
                self.assertEqual(evidence["omitted"],0)
                leaves=[r for r in evidence["receipts"] if r["reason"]["kind"]=="agent_step_limit"]
                self.assertEqual(len(leaves),1)
                self.assertTrue(leaves[0]["parent_run_id"])
                self.assertEqual(leaves[0]["reason"],{"kind":"agent_step_limit","steps":4,"max_steps":4})
                self.assertTrue(any(r["run_id"]==retained["run_id"] and r["reason"]["kind"]=="unclassified"
                                    for r in evidence["receipts"]))
                ledger=retained["case_runtime_observation"]["native_budget"]["root_ledgers"][0]
                self.assertLess(ledger["charged_used"]["model_calls"],ledger["effective_limits"]["max_model_calls"])
                self.assertEqual(ledger["active_children"],1)

                self.assertEqual({r[0] for r in trace[before:]},{topology_plan.TRAIN[0]})
                self.assertFalse((stopped/"slot-03-intent.json").exists())
                self.assertFalse(report["holds"])
                self.assertFalse(errors,errors)
                before=counts.copy()
                repeated=subprocess.run(command(stopped_source,stopped_digest,root/"must-not-resume"),
                                       capture_output=True,text=True,timeout=15)
                self.assertNotEqual(repeated.returncode,0)
                self.assertEqual(counts,before)
                # Independent new plan: the provider returns a tool-call
                # choice without required usage. Native bounded execution
                # rejects it as usage_unavailable and retains the original
                # reservation as unknown accounting, not fabricated usage.
                # Worker capacity is released without releasing the cap.
                waiting.clear(); omit_usage.set()
                unknown_source,unknown_digest=prepare("unknown-usage-plan")
                unknown=root/"unknown-usage-execution"
                before=len(trace)
                run=subprocess.run(command(unknown_source,unknown_digest,unknown),
                                   capture_output=True,text=True,timeout=120)
                report=json.loads((unknown/"topology-report.json").read_text())
                self.assertEqual(run.returncode,1,(run.stderr,report.get("error")))
                self.assertEqual(report["status"],"incomplete_retained_case",report)
                self.assertEqual(len(report["slots"]),1)
                self.assertEqual(report["slots"][0]["disposition"],"retained_failed")
                row=report["rows"]["single"][topology_plan.TRAIN[0]]
                self.assertFalse(row["passed"],row)
                self.assertEqual(row["status"],"failed")
                self.assertFalse(row["usage_evidence_complete"])
                self.assertEqual(row["model_start_count"],1)
                self.assertEqual(row["model_usage_event_count"],0)
                self.assertEqual(row["metrics"]["total_confirmed_tokens"],0)
                self.assertEqual(row["strict_boundary_at_score"],"retained_job")
                self.assertEqual([(r["category"],r["code"],r["retryable"]) for r in
                                  row["model_failure_evidence"]["receipts"]],
                                 [("protocol","usage_unavailable",False)])
                observation=row["case_runtime_observation"]
                self.assertEqual(observation["job_status"],"failed")
                native = observation["native_budget"]
                self.assertTrue(native["page_exhausted"])
                self.assertEqual(len(native["root_ledgers"]), 1)
                held = native["root_ledgers"][0]
                self.assertEqual(held["reserved"]["model_calls"], 1)
                self.assertEqual(held["reserved"]["input_tokens"], 16384)
                self.assertEqual(held["reserved"]["output_tokens"], 2048)
                self.assertEqual(held["charged_used"]["model_calls"], 0)
                self.assertEqual(held["charged_used"]["input_tokens"], 0)
                self.assertEqual(held["charged_used"]["output_tokens"], 0)
                self.assertEqual(held["active_operations"], 0)
                self.assertEqual(held["active_children"], 0)
                self.assertEqual(held["effective_limits"]["max_model_calls"], 16)
                self.assertEqual(held["effective_limits"]["max_total_tokens"], 100000)
                self.assertEqual(len(trace[before:]),1)
                self.assertEqual({r[0] for r in trace[before:]},{topology_plan.TRAIN[0]})
                self.assertFalse((unknown/"slot-02-intent.json").exists())
                self.assertFalse(report["holds"])
                self.assertFalse(errors,errors)
            finally:
                server.shutdown();thread.join(timeout=5)

    def test_scripted_three_arm_case_hosts(self):
        fixtures=topology_fixtures.fixtures()
        errors=[]
        lock=threading.Lock()
        counts={"read":0,"write":0,"requests":0}
        force_waiting=threading.Event()
        Provider=scripted_provider(fixtures,errors,lock,counts,force_waiting,[])
        with ThreadingHTTPServer(("127.0.0.1",0),Provider) as server, tempfile.TemporaryDirectory() as tmp:
            thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
            try:
                out=Path(tmp)/"trial"
                cmd=[sys.executable,str(SCRIPTS/"run-topology-live.py"),"--base-url",
                     f"http://127.0.0.1:{server.server_port}/v1","--model","local-fixture",
                     "--allow-private","--nofyd-bin",os.environ["NOFY_TOPOLOGY_NATIVE_BIN"],
                     "--nofy-bin",os.environ["NOFY_TOPOLOGY_CLIENT_BIN"],"--out-dir",str(out)]
                completed=subprocess.run(cmd,capture_output=True,text=True,timeout=240)
                report=json.loads((out/"topology-report.json").read_text())
                self.assertFalse(errors,errors)
                self.assertEqual(completed.returncode,0,(completed.stderr,report.get("error")))
                self.assertEqual(report["status"],"no_qualified_candidate")
                self.assertTrue(report["same_writer_definition"])
                self.assertTrue(report["same_writer_and_pinned_authority"])
                self.assertTrue(report["serial_parallel_scheduler_only"])
                self.assertIsNone(report["activation"])
                self.assertEqual(report["holds"],{})
                arms=report["summary"]["all"]
                self.assertEqual([arms[k]["passed"] for k in ("single","serial","parallel")],[4,4,4])
                self.assertEqual(arms["single"]["peak_completed_overlap"],[1]*4)
                self.assertFalse(arms["single"]["fan_in_complete"])
                self.assertEqual(arms["serial"]["peak_completed_overlap"],[1]*4)
                self.assertEqual(arms["parallel"]["peak_completed_overlap"],[2]*4)
                self.assertTrue(arms["serial"]["fan_in_complete"], report["rows"]["serial"])
                self.assertTrue(arms["parallel"]["fan_in_complete"], report["rows"]["parallel"])
                self.assertGreater(arms["serial"]["fork_join_ms_sum"],0)
                self.assertGreater(arms["parallel"]["fork_join_ms_sum"],0)
                self.assertEqual(arms["serial"]["confirmed_tokens"],arms["parallel"]["confirmed_tokens"])
                self.assertGreater(arms["serial"]["confirmed_tokens"],arms["single"]["confirmed_tokens"])
                self.assertEqual(counts["write"],24)

                # A new synthetic local-only trial deliberately consumes its
                # readonly specialist's own step limit. Exercise the public
                # operator CLI with its exact unmodified score, not the
                # campaign's enriched report and never an existing paid case.
                force_waiting.set()
                cid=next(iter(report["rows"]["serial"]))
                retained=Path(tmp)/"operator-retained-state"
                retained.mkdir(mode=0o700)
                profile=out/"case-host-profile.json"
                evaluate=[os.environ["NOFY_TOPOLOGY_NATIVE_BIN"],"case-host-evaluate",
                    "--profile-file",str(profile),"--deployment",str(out/"serial-deployment.json"),
                    "--case-file",str(out/(cid+"-serial-case.json")),"--state-dir",str(retained),
                    "--trial","synthetic-explicit-finalization","--program","main"]
                paused=subprocess.run(evaluate,capture_output=True,text=True,timeout=60)
                score=json.loads(paused.stdout)
                self.assertEqual(paused.returncode,1,paused.stderr)
                self.assertFalse(score["passed"])
                self.assertEqual(score["case_runtime_observation"]["job_status"],"waiting")
                authority=score["case_evidence"]["authority"]
                inspect=[os.environ["NOFY_TOPOLOGY_NATIVE_BIN"],"case-host-inspect",
                    "--state-dir",str(retained),"--authority",authority,"--case-id",score["case_id"]]
                # This is retained evidence, not a worker startup. A normal
                # session manager cannot parse the deliberate invalid record.
                sentinel=retained/"eval"/"case-hosts"/authority/"host"/"loader"/"process-sessions"/"inspect-sentinel.json"
                sentinel.parent.mkdir(parents=True,exist_ok=True)
                sentinel.write_text("synthetic invalid process session")
                before_finalize=counts.copy()
                status=subprocess.run(inspect,capture_output=True,text=True,timeout=15)
                self.assertEqual(status.returncode,0,status.stderr)
                observed=json.loads(status.stdout)
                self.assertEqual(observed["finalization_observation"],"no_intent_observed")
                self.assertEqual(observed["native_at_score"]["job_status"],"waiting")
                self.assertEqual(observed["strict_boundary_at_score"],"retained_job")
                self.assertEqual(observed["quality_passed"],score["passed"])
                exported=subprocess.run(inspect+["--view","score"],capture_output=True,text=True,timeout=15)
                self.assertEqual(exported.returncode,0,exported.stderr)
                self.assertEqual(json.loads(exported.stdout),score)
                for flag,value in (("--case-id","wrong-case"),("--authority","../invalid")):
                    wrong=inspect.copy()
                    wrong[wrong.index(flag)+1]=value
                    invalid=subprocess.run(wrong,capture_output=True,text=True,timeout=15)
                    self.assertNotEqual(invalid.returncode,0)
                missing=Path(tmp)/"missing-operator-state"
                wrong=inspect.copy()
                wrong[wrong.index("--state-dir")+1]=str(missing)
                invalid=subprocess.run(wrong,capture_output=True,text=True,timeout=15)
                self.assertNotEqual(invalid.returncode,0)
                self.assertFalse(missing.exists(),"inspection must not seed missing state")
                self.assertEqual(sentinel.read_text(),"synthetic invalid process session")
                self.assertEqual(counts,before_finalize,"inspection must not call the model")
                score_path=Path(tmp)/"frozen-operator-score.json"
                score_path.write_text(exported.stdout)
                score_path.chmod(0o600)
                finalize=[os.environ["NOFY_TOPOLOGY_NATIVE_BIN"],"case-host-finalize",
                    "--profile-file",str(profile),"--score-file",str(score_path),"--state-dir",str(retained),
                    "--reason","synthetic readonly step cap; retain evidence"]
                before_finalize=counts.copy()
                rejected=subprocess.run(finalize,capture_output=True,text=True,timeout=15)
                self.assertNotEqual(rejected.returncode,0)
                self.assertIn("acknowledge-unresolved",rejected.stderr)
                committed=subprocess.run(finalize+["--acknowledge-unresolved"],capture_output=True,text=True,timeout=30)
                self.assertEqual(committed.returncode,0,committed.stderr)
                receipt=json.loads(committed.stdout)
                self.assertFalse(receipt["replayed"])
                self.assertEqual(receipt["receipt"]["abandonment"]["run_id"],score["run_id"])
                self.assertGreater(receipt["receipt"]["abandonment"]["child_count"],0)
                sealed=subprocess.run(inspect,capture_output=True,text=True,timeout=15)
                self.assertEqual(sealed.returncode,0,sealed.stderr)
                seal_status=json.loads(sealed.stdout)
                self.assertEqual(seal_status["finalization_observation"],"receipt_observed")
                self.assertEqual(seal_status["native_at_score"]["job_status"],"waiting")
                self.assertEqual(seal_status["finalization_receipt"],receipt["receipt"])
                self.assertEqual(seal_status["command_id"],receipt["receipt"]["abandonment"]["command_id"])
                # Only the parent receipt is temporarily hidden in this new
                # disposable fixture. Native abandonment actually committed;
                # inspection must not guess whether it occurred.
                seal_file=retained/"eval"/"case-admission-intents"/(authority+".finalize-receipt")
                hidden=seal_file.with_suffix(".test-hidden")
                seal_file.rename(hidden)
                try:
                    pending=subprocess.run(inspect,capture_output=True,text=True,timeout=15)
                    self.assertEqual(pending.returncode,0,pending.stderr)
                    pending_status=json.loads(pending.stdout)
                    self.assertEqual(pending_status["finalization_observation"],"intent_observed")
                    self.assertNotIn("finalization_receipt",pending_status)
                    self.assertEqual(pending_status["command_id"],seal_status["command_id"])
                finally:
                    hidden.rename(seal_file)
                repeated=subprocess.run(finalize+["--acknowledge-unresolved"],capture_output=True,text=True,timeout=30)
                self.assertEqual(repeated.returncode,0,repeated.stderr)
                replay=json.loads(repeated.stdout)
                self.assertTrue(replay["replayed"])
                self.assertEqual(replay["receipt"],receipt["receipt"])
                score_receipt=retained/"eval"/"case-admission-intents"/(authority+".score")
                original=score_receipt.read_bytes()
                try:
                    tampered=json.loads(original)
                    tampered["result"]["passed"]=not score["passed"]
                    score_receipt.write_text(json.dumps(tampered))
                    rejected_score=subprocess.run(inspect+["--view","score"],capture_output=True,text=True,timeout=15)
                    self.assertNotEqual(rejected_score.returncode,0)
                finally:
                    score_receipt.write_bytes(original)
                original=seal_file.read_bytes()
                try:
                    tampered=json.loads(original)
                    tampered["payload"]["case_id"]="wrong-case"
                    seal_file.write_text(json.dumps(tampered))
                    rejected_status=subprocess.run(inspect,capture_output=True,text=True,timeout=15)
                    self.assertNotEqual(rejected_status.returncode,0)
                finally:
                    seal_file.write_bytes(original)
                historical=subprocess.run(evaluate,capture_output=True,text=True,timeout=30)
                self.assertEqual(historical.returncode,1)
                self.assertEqual(json.loads(historical.stdout),score)
                self.assertEqual(sentinel.read_text(),"synthetic invalid process session")
                self.assertEqual(counts,before_finalize,"inspection/finalization/replay must not call the model")
                self.assertEqual(counts["write"],24)
                self.assertFalse(errors,errors)
            finally:
                server.shutdown();thread.join(timeout=5)


if __name__=="__main__":
    unittest.main()
