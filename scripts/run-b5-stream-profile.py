#!/usr/bin/env python3
"""B5 offline native SSE stress profile. Never contacts a paid provider."""
from __future__ import annotations
import argparse
import collections
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import threading
import sqlite3
import time
from live_eval.capability_evolution import BASE_PROMPT, exact_response, load_rsi, publish_doc
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import build_main_agent_settings
from live_eval.security import SecretScrubber

ROOT=Path(__file__).resolve().parents[1]


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin",type=Path,required=True)
    p.add_argument("--nofy-bin",type=Path,required=True)
    p.add_argument("--frames",type=int,default=7000)
    p.add_argument("--history-turns",type=int,default=12)
    p.add_argument("--history-bytes",type=int,default=14000)
    p.add_argument("--timeout-ms",type=int,default=120000)
    p.add_argument("--checkpoint-profile",action="store_true",help="Report aggregate physical checkpoint rows and sizes, not content.")
    p.add_argument("--restart-after",type=int,default=None,help="Hard restart the isolated fixture after this completed turn.")
    a=p.parse_args()
    observations=[]
    errors=[]
    class Provider(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_POST(self):
            try:
                raw=self.rfile.read(int(self.headers["Content-Length"]))
                body=json.loads(raw)
                msg=next(m for m in reversed(body["messages"]) if m["role"]=="user")
                stress=str(msg["content"]).startswith("PROFILE_STRESS")
                n=a.frames if stress else 0
                record={"stress":stress,"bytes":len(raw),"messages":len(body["messages"]),"frames":n,"arrival":time.monotonic()}
                observations.append(record)
                uid="offline-profile-"+str(len(observations))
                def frame(delta=None,stop=None,usage=None):
                    payload={"id":uid,"choices":[{"index":0,"delta":delta or {},"finish_reason":stop}] if usage is None else []}
                    if usage is not None:payload["usage"]=usage
                    return ("data: "+json.dumps(payload,separators=(",",":"))+"\n\n").encode()
                parts=[frame({"role":"assistant","reasoning_content":f"r{i:05} "}) for i in range(n)]
                parts.extend((frame({"role":"assistant","content":"OK"},"stop"),
                              frame(usage={"prompt_tokens":len(raw)//4,"completion_tokens":n+1}),b"data: [DONE]\n\n"))
                data=b"".join(parts)
                self.send_response(200);self.send_header("Content-Type","text/event-stream")
                self.send_header("Content-Length",str(len(data)));self.end_headers()
                self.wfile.write(data);self.wfile.flush()
                record["provider_send_ms"]=round((time.monotonic()-record["arrival"])*1000,3)
            except (BrokenPipeError,ConnectionResetError):
                observations[-1]["disconnected"]=True
            except Exception as exc:
                errors.append(repr(exc));self.send_error(500)
    provider=ThreadingHTTPServer(("127.0.0.1",0),Provider)
    threading.Thread(target=provider.serve_forever,daemon=True).start()
    scrub=SecretScrubber()
    host=NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,scrubber=scrub,concurrency=2)
    try:
        c=NofyHttpClient(host.start(),host.token,scrubber=scrub)
        project="b5-stream-profile"
        settings=build_main_agent_settings(system_name=project,base_url=f"http://127.0.0.1:{provider.server_port}/v1",
            model="offline-profile",workspace_enabled=False,command_enabled=False,budget={},max_steps=None,
            context_window=262144,max_output_tokens=16384,allowed_tools=["b3_compute"])
        settings["connection"]["timeout_ms"]=a.timeout_ms
        rsi=load_rsi(ROOT)
        rsi.create_leaf_project(c,scrub,None,settings,BASE_PROMPT,target=project)
        doc=exact_response(c.release_check({"project_id":project}),"check")["bundle"]["document"]
        release,_=publish_doc(c,doc)
        session=None
        prompts=["PROFILE_STRESS small"]
        prompts.extend(f"FILLER {i} "+("record:value;"*(a.history_bytes//13)) for i in range(a.history_turns))
        prompts.append("PROFILE_STRESS long")
        for i, prompt in enumerate(prompts):
            payload={"text":prompt,"session_id":session} if session else {"system":project,"release":release,"program":"main","text":prompt}
            before=len(observations);start=time.monotonic()
            admission=exact_response(c.session_send(payload),"send")
            session=admission["session_id"];rid=admission["run_id"]
            result,timed_out=c.wait_run_settled(rid,timeout_sec=max(300,a.timeout_ms/1000*4),auto_approve=False)
            elapsed=time.monotonic()-start
            events=[e["event"] for e in c.collect_run_events(rid)]
            usage=[e for e in events if e["type"]=="model_usage"]
            counts=collections.Counter(e["type"] for e in events)
            ledger=c.budget_ledger(rid)
            calls=observations[before:]
            row={"turn":i,"stress":prompt.startswith("PROFILE_STRESS"),"status":result["status"],"timeout":timed_out,
                 "wall_s":round(elapsed,3),"physical":len(calls),"events":dict(counts),"usage":[[u["input_tokens"],u["output_tokens"]] for u in usage],
                 "provider":calls,"error":str(result.get("error"))[:300],"ledger_used": (ledger or {}).get("used")}
            if a.checkpoint_profile:
                db=host.state_dir/"runtime.sqlite"
                with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as conn:
                    groups=conn.execute("""SELECT CASE WHEN key LIKE 'history-segment-v1:%' THEN 'segment' WHEN key LIKE 'context-source-v1:%' THEN 'archive' WHEN json_extract(payload,'$.version')=2 THEN 'segmented_root' ELSE 'legacy_root' END AS shape,count(*),sum(length(CAST(payload AS BLOB))),max(length(CAST(payload AS BLOB))) FROM agent_runtime_checkpoints GROUP BY shape""").fetchall()
                row["checkpoint_io"]={kind:{"rows":n,"bytes":total,"max_row_bytes":maximum} for kind,n,total,maximum in groups}
            print(json.dumps(row),flush=True)
            assert not errors,errors
            if not row["stress"]:assert not timed_out and result["status"]=="completed"
            if row["stress"] and result["status"]=="completed":
                assert result["outcome"]["output"]=="OK"
                assert len(calls)==1
                deltas=[e["delta"] for e in events if e["type"]=="model_delta"]
                reasoning=[d["text"] for d in deltas if d["kind"]=="reasoning"]
                assert reasoning==[f"r{i:05} " for i in range(a.frames)],"missing/reordered streamed reasoning"
                assert [d["text"] for d in deltas if d["kind"]=="text"]==["OK"]
                types=[e["type"] for e in events]
                assert max(i for i,k in enumerate(types) if k=="model_delta")<types.index("model_usage")<types.index("model_completed")<types.index("terminated")
                assert row["usage"]==[[calls[0]["bytes"]//4,a.frames+1]],row
            if result["status"]!="completed":break
            if a.restart_after==i:
                c=NofyHttpClient(host.restart(hard_kill=True),host.token,scrubber=scrub)
                print("hard_restart_after_turn",i,flush=True)
    finally:
        print("cleanup",host.cleanup(),flush=True)
        provider.shutdown();provider.server_close()

if __name__=="__main__":main()
