#!/usr/bin/env python3
"""Native two-gateway failover/crash fixture. Loopback only; no paid provider."""
from __future__ import annotations
import argparse
import json
import socket
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import threading
from live_eval.capability_evolution import BASE_PROMPT, exact_response, load_rsi, publish_doc
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import build_main_agent_settings
from live_eval.security import SecretScrubber

ROOT = Path(__file__).resolve().parents[1]

def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin",type=Path,required=True)
    p.add_argument("--nofy-bin",type=Path,required=True)
    args = p.parse_args()
    observations, errors = [], []
    accepted_crash, release_crash = threading.Event(), threading.Event()
    marker = "NATIVE_HISTORY_MARKER_119"
    def make_provider(route):
        class Provider(BaseHTTPRequestHandler):
            def log_message(self,*_): pass
            def do_POST(self):
                try:
                    req=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    prompt=next(m["content"] for m in reversed(req["messages"]) if m["role"]=="user")
                    history=marker in json.dumps(req["messages"][:-1])
                    observations.append({"route":route,"prompt":prompt,"model":req["model"],"marker_in_history":history})
                    if route=="A" and prompt=="SAFE_SWITCH":
                        raw=json.dumps({"error":{"message":"rate limit","code":"rate_limit_exceeded"}}).encode()
                        self.send_response(429);self.send_header("Content-Type","application/json")
                        self.send_header("Content-Length",str(len(raw)));self.end_headers();self.wfile.write(raw)
                        return
                    if route=="A" and prompt=="UNCERTAIN_SWITCH":
                        # Upstream accepted but reports a gateway failure; not proof
                        # of no admission or no usage.
                        self.send_error(503)
                        return
                    if route=="A" and prompt=="CRASH_AFTER_ACCEPT":
                        accepted_crash.set();release_crash.wait(45)
                        self.connection.shutdown(socket.SHUT_RDWR);self.connection.close()
                        return
                    if prompt=="SAFE_SWITCH" and (route!="B" or not history):
                        raise AssertionError("backup did not inherit original context")
                    result=marker if prompt=="ESTABLISH_HISTORY" else "BACKUP_CONTINUED" if prompt=="SAFE_SWITCH" else "FRESH_OK"
                    uid=f"{route}-{len(observations)}"
                    parts=[
                        {"id":uid,"choices":[{"index":0,"delta":{"role":"assistant","content":result},"finish_reason":"stop"}]},
                        {"id":uid,"choices":[],"usage":{"prompt_tokens":17,"completion_tokens":3}},
                    ]
                    raw=b"".join(("data: "+json.dumps(x)+"\n\n").encode() for x in parts)+b"data: [DONE]\n\n"
                    self.send_response(200);self.send_header("Content-Type","text/event-stream")
                    self.send_header("Content-Length",str(len(raw)));self.end_headers();self.wfile.write(raw)
                except (BrokenPipeError,ConnectionResetError,OSError):
                    pass
                except Exception as exc:
                    errors.append(repr(exc));self.send_error(500)
        h=ThreadingHTTPServer(("127.0.0.1",0),Provider)
        threading.Thread(target=h.serve_forever,daemon=True).start()
        return h
    providers=[make_provider("A"),make_provider("B")]
    scrub=SecretScrubber()
    host=NofyDaemonManager(repo_root=ROOT,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,scrubber=scrub,concurrency=2)
    try:
        c=NofyHttpClient(host.start(),host.token,scrubber=scrub)
        project="b52-native-failover"
        endpoints=[f"http://127.0.0.1:{server.server_port}/v1" for server in providers]
        settings=build_main_agent_settings(system_name=project,base_url=endpoints[0],
            model="offline-primary",workspace_enabled=False,command_enabled=False,budget={},max_steps=None,
            context_window=262144,max_output_tokens=4096,allowed_tools=["b3_compute"])
        settings["model_supply"]={
            "enabled":True,"backup_enabled":True,"backup_connection_enabled":True,
            "backup_model":"offline-backup",
            "backup_connection":{"base_url":endpoints[1]+"/","models":["offline-backup"],
                "allow_insecure_http":True,"max_concurrency":2,"timeout_ms":15000,"idle_timeout_ms":5000},
        }
        settings["connection"]["timeout_ms"]=15000
        settings["connection"]["idle_timeout_ms"]=10000
        rsi=load_rsi(ROOT)
        rsi.create_leaf_project(c,scrub,None,settings,BASE_PROMPT,target=project)
        doc=exact_response(c.release_check({"project_id":project}),"check")["bundle"]["document"]
        release,_=publish_doc(c,doc)
        def start(prompt, session=None):
            payload={"session_id":session,"text":prompt} if session else {"system":project,"release":release,"program":"main","text":prompt}
            return exact_response(c.session_send(payload),"send")
        def finish(run,prompt, expected_status):
            result,timed_out=c.wait_run_settled(run,timeout_sec=90,auto_approve=False)
            assert not timed_out and result["status"]==expected_status,(prompt,result["status"],result.get("error"),result.get("outcome",{}).get("reason"))
            ledger=c.budget_ledger(run)
            assert ledger is not None
            ops=[v for v in ledger["operations"].values() if v["reserve"]["model_calls"]]
            events=[e["event"] for e in c.collect_run_events(run)]
            print(json.dumps({"prompt":prompt,"status":result["status"],"output":(result.get("outcome") or {}).get("output"),
                "counts":[(x["accounting"],x["transport_dispatches"],x.get("physical_receipts")) for x in ops],
                "metered":[[e["input_tokens"],e["output_tokens"]] for e in events if e["type"]=="model_usage"],
                "ledger_used":ledger["used"],"ledger_reserved":ledger["reserved"],"observations":list(observations)}),flush=True)
            return result,ops,events
        first=start("ESTABLISH_HISTORY")
        result,ops,events=finish(first["run_id"],"first","completed")
        assert result["outcome"]["output"]==marker
        assert len(ops)==1 and len(ops[0]["physical_receipts"])==1
        assert ops[0]["physical_receipts"][0]["observation"]=={"kind":"usage","input_tokens":17,"output_tokens":3}
        second=start("SAFE_SWITCH",first["session_id"])
        result,ops,events=finish(second["run_id"],"safe","completed")
        assert result["outcome"]["output"]=="BACKUP_CONTINUED"
        assert len(ops)==1
        physical=ops[0]["physical_receipts"]
        assert len(physical)==2 and physical[0]["request"]["route"]!=physical[1]["request"]["route"]
        assert physical[0]["observation"]=={"kind":"http_status","status":429}
        assert physical[1]["observation"]=={"kind":"usage","input_tokens":17,"output_tokens":3}
        assert ops[0]["accounting"]=="partial_provider_usage"
        assert [(e["input_tokens"],e["output_tokens"]) for e in events if e["type"]=="model_usage"]==[(17,3)]
        third=start("UNCERTAIN_SWITCH",second["session_id"])
        result,ops,events=finish(third["run_id"],"uncertain_503","paused")
        assert [o["route"] for o in observations if o["prompt"]=="UNCERTAIN_SWITCH"]==["A"]
        assert any(op["used"] is None for op in ops)
        recovery=exact_response(c.run_inspect(third["run_id"],view="recovery"),"recover")
        assert recovery["reconciliation"]["models"][0]["physical_receipts"][0]["observation"]=={"kind":"http_status","status":503}
        # A separate new logical task remains admissible despite the paused one.
        fourth=start("FRESH_TASK")
        result,ops,events=finish(fourth["run_id"],"fresh","completed")
        assert result["outcome"]["output"]=="FRESH_OK"
        crash=start("CRASH_AFTER_ACCEPT")
        assert accepted_crash.wait(30),"provider never admitted crash fixture"
        host.kill_hard()
        release_crash.set()
        c=NofyHttpClient(host.start(),host.token,scrubber=scrub)
        result,ops,events=finish(crash["run_id"],"crash_restart","paused")
        assert [o["route"] for o in observations if o["prompt"]=="CRASH_AFTER_ACCEPT"]==["A"]
        assert exact_response(c.run_inspect(crash["run_id"],view="recovery"),"recover")["reconciliation"]["models"][0]["physical_receipts"][0]["observation"] is None
        assert not errors,errors
        print(json.dumps({"proof":"native-switch-crash","physical":len(observations),"errors":errors}),flush=True)
    finally:
        release_crash.set()
        print("cleanup",host.cleanup(),flush=True)
        for server in providers:server.shutdown();server.server_close()

if __name__=="__main__":main()
