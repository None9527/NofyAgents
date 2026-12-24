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
from live_eval import topology_fixtures


@unittest.skipUnless(os.getenv("NOFY_TOPOLOGY_NATIVE_BIN"),"opt-in real nofyd case Host")
class NativeTopologyTest(unittest.TestCase):
    def test_scripted_three_arm_case_hosts(self):
        fixtures=topology_fixtures.fixtures()
        errors=[]
        lock=threading.Lock()
        counts={"read":0,"write":0,"requests":0}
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
                    if not previous:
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
            finally:
                server.shutdown();thread.join(timeout=5)


if __name__=="__main__":
    unittest.main()
