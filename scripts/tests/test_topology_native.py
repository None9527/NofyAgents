"""Opt-in actual case Host integration with a deterministic local provider.

This tests wiring, isolation, released graph and scheduler behavior, not LLM
skill. Provider receives no external credential, uses fixed reference edits,
and confirms real readonly/atomic write tool calls through the runtime.
"""
import hashlib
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
from live_eval import topology_fixtures, topology_plan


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

    def test_scripted_three_arm_case_hosts(self):
        fixtures=topology_fixtures.fixtures()
        errors=[]
        lock=threading.Lock()
        counts={"read":0,"write":0,"requests":0}
        force_waiting=threading.Event()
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
                    if force_waiting.is_set():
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
                    frames=[{"id":"test_"+call_id,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]},
                            {"id":"test_"+call_id,"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}]
                    if request.get("stream"):
                        data=("".join("data: "+json.dumps(x)+"\n\n" for x in frames)+"data: [DONE]\n\n").encode()
                        content_type="text/event-stream"
                    else:
                        message={k:v for k,v in delta.items()}
                        if "tool_calls" in message:
                            message["tool_calls"]=[{k:v for k,v in row.items() if k!="index"} for row in message["tool_calls"]]
                        data=json.dumps({"id":"test_"+call_id,"choices":[{"index":0,"message":message,"finish_reason":finish}],
                                         "usage":{"prompt_tokens":10,"completion_tokens":5}}).encode()
                        content_type="application/json"
                    self.send_response(200)
                    self.send_header("Content-Type",content_type);self.send_header("Content-Length",str(len(data)))
                    self.end_headers();self.wfile.write(data)
                except Exception as exc:
                    errors.append(str(exc))
                    self.send_error(500)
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
