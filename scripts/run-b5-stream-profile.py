#!/usr/bin/env python3
"""B5 offline native SSE stress profile. Never contacts a paid provider."""
from __future__ import annotations
import argparse
import collections
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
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


def process_snapshot(pid):
    """Optional Linux/WSL process counters; unavailable is not zero."""
    if pid is None:
        return None
    root=Path("/proc")/str(pid)
    try:
        stat=(root/"stat").read_text()
        fields=stat[stat.rfind(")")+2:].split()
        ticks=os.sysconf("SC_CLK_TCK")
        result={"cpu_user_ms":int(fields[11])*1000/ticks,
                "cpu_system_ms":int(fields[12])*1000/ticks,
                "process_start_ticks":int(fields[19])}
        for line in (root/"status").read_text().splitlines():
            key,_,value=line.partition(":")
            if key in ("VmRSS","VmHWM","VmSize","RssAnon","RssFile","RssShmem"):
                result[key]=int(value.split()[0])*1024
            elif key == "Threads":
                result[key]=int(value.strip())
        try:
            for line in (root/"smaps_rollup").read_text().splitlines():
                key,_,value=line.partition(":")
                if key in ("Pss","Private_Dirty","Private_Clean","Shared_Dirty","Shared_Clean"):
                    result[key]=int(value.split()[0])*1024
        except OSError:
            pass
        try:
            for line in (root/"io").read_text().splitlines():
                key,_,value=line.partition(":")
                if key in ("rchar","wchar","syscr","syscw","read_bytes","write_bytes"):
                    result[key]=int(value)
        except OSError:
            pass
        return result
    except (OSError,ValueError,IndexError,AttributeError):
        return None


def process_delta(before,after):
    if not before or not after or before["process_start_ticks"]!=after["process_start_ticks"]:
        return None
    return {k:after[k]-before[k] for k in ("cpu_user_ms","cpu_system_ms","rchar","wchar","syscr","syscw","read_bytes","write_bytes")
            if k in before and k in after}


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin",type=Path,required=True)
    p.add_argument("--nofy-bin",type=Path,required=True)
    p.add_argument("--frames",type=int,default=7000)
    p.add_argument("--history-turns",type=int,default=12)
    p.add_argument("--history-bytes",type=int,default=14000)
    p.add_argument("--timeout-ms",type=int,default=120000)
    p.add_argument("--checkpoint-profile",action="store_true",help="Report aggregate physical checkpoint rows and sizes, not content.")
    p.add_argument("--process-profile",action="store_true",help="Optional process-resolved timings/RSS/IO snapshots on Linux/WSL.")
    p.add_argument("--bootstrap-profile",action="store_true",help="Report isolated Host startup/project preparation and release publication process snapshots.")
    p.add_argument("--bootstrap-only",action="store_true",help="Stop after isolated Host is ready; no project or model request.")
    p.add_argument("--without-authoring",action="store_true",help="Bootstrap-only control without template/module repository registries.")
    p.add_argument("--single-stress",action="store_true",help="Seed identical filler history then measure only one stress turn.")
    p.add_argument("--restart-after",type=int,default=None,help="Hard restart the isolated fixture after this completed turn.")
    a=p.parse_args()
    if a.without_authoring and not a.bootstrap_only:
        p.error("--without-authoring is only an idle Host diagnostic")
    observations=[]
    errors=[]
    class Provider(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_POST(self):
            try:
                ingress=time.monotonic()
                raw=self.rfile.read(int(self.headers["Content-Length"]))
                body=json.loads(raw)
                msg=next(m for m in reversed(body["messages"]) if m["role"]=="user")
                stress=str(msg["content"]).startswith("PROFILE_STRESS")
                n=a.frames if stress else 0
                record={"stress":stress,"bytes":len(raw),"request_sha256":hashlib.sha256(raw).hexdigest(),"messages":len(body["messages"]),"frames":n,"arrival":time.monotonic(),"ingress":ingress}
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
                record["send_complete"]=time.monotonic()
                record["provider_send_ms"]=round((record["send_complete"]-record["arrival"])*1000,3)
            except (BrokenPipeError,ConnectionResetError):
                observations[-1]["disconnected"]=True
            except Exception as exc:
                errors.append(repr(exc));self.send_error(500)
    provider=ThreadingHTTPServer(("127.0.0.1",0),Provider)
    threading.Thread(target=provider.serve_forever,daemon=True).start()
    scrub=SecretScrubber()
    host=NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,scrubber=scrub,concurrency=2,
                           load_authoring_registries=not a.without_authoring)
    try:
        bootstrap_start=time.monotonic()
        bootstrap=[]
        def capture_bootstrap(stage):
            if a.bootstrap_profile or a.bootstrap_only:
                bootstrap.append({"stage":stage,"elapsed_ms":round((time.monotonic()-bootstrap_start)*1000,3),
                                  "host":process_snapshot(host.proc.pid if host.proc else None)})
        c=NofyHttpClient(host.start(),host.token,scrubber=scrub)
        capture_bootstrap("host_ready")
        if a.bootstrap_only:
            assert not observations
            print("bootstrap",json.dumps(bootstrap),flush=True)
            return
        project="b5-stream-profile"
        settings=build_main_agent_settings(system_name=project,base_url=f"http://127.0.0.1:{provider.server_port}/v1",
            model="offline-profile",workspace_enabled=False,command_enabled=False,budget={},max_steps=None,
            context_window=262144,max_output_tokens=16384,allowed_tools=["b3_compute"])
        settings["connection"]["timeout_ms"]=a.timeout_ms
        rsi=load_rsi(ROOT)
        rsi.create_leaf_project(c,scrub,None,settings,BASE_PROMPT,target=project)
        capture_bootstrap("project_created")
        doc=exact_response(c.release_check({"project_id":project}),"check")["bundle"]["document"]
        capture_bootstrap("release_checked")
        release,_=publish_doc(c,doc)
        capture_bootstrap("release_published")
        if a.bootstrap_profile:
            print("bootstrap",json.dumps(bootstrap),flush=True)
        session=None
        prompts=[] if a.single_stress else ["PROFILE_STRESS small"]
        prompts.extend(f"FILLER {i} "+("record:value;"*(a.history_bytes//13)) for i in range(a.history_turns))
        prompts.append("PROFILE_STRESS long")
        for i, prompt in enumerate(prompts):
            payload={"text":prompt,"session_id":session} if session else {"system":project,"release":release,"program":"main","text":prompt}
            before=len(observations)
            host_pid=host.proc.pid if host.proc is not None else None
            before_process={k:process_snapshot(pid) for k,pid in (("host",host_pid),("client",os.getpid()))} if a.process_profile else {}
            start=time.monotonic()
            admission=exact_response(c.session_send(payload),"send")
            admitted=time.monotonic()
            session=admission["session_id"];rid=admission["run_id"]
            result,timed_out=c.wait_run_settled(rid,timeout_sec=max(300,a.timeout_ms/1000*4),auto_approve=False)
            settled=time.monotonic()
            elapsed=settled-start
            settled_process={k:process_snapshot(pid) for k,pid in (("host",host_pid),("client",os.getpid()))} if a.process_profile else {}
            envelopes=c.collect_run_events(rid)
            collected=time.monotonic()
            events=[e["event"] for e in envelopes]
            usage=[e for e in events if e["type"]=="model_usage"]
            counts=collections.Counter(e["type"] for e in events)
            ledger=c.budget_ledger(rid)
            calls=observations[before:]
            row={"turn":i,"stress":prompt.startswith("PROFILE_STRESS"),"status":result["status"],"timeout":timed_out,
                 "wall_s":round(elapsed,3),"physical":len(calls),"events":dict(counts),"usage":[[u["input_tokens"],u["output_tokens"]] for u in usage],
                 "provider":calls,"error":str(result.get("error"))[:300],"ledger_used": (ledger or {}).get("used")}
            if a.process_profile:
                collected_process={k:process_snapshot(pid) for k,pid in (("host",host_pid),("client",os.getpid()))}
                row["timing_ms"]={"session_send":round((admitted-start)*1000,3),
                    "wait_after_admission":round((settled-admitted)*1000,3),
                    "collect_after_settle":round((collected-settled)*1000,3),
                    # Provider and the fixture client run on the same monotonic clock.
                    # Admission response and dispatch may overlap; don't clamp a
                    # negative offset or interpret polling as Host CPU time.
                    "provider_timeline":[{
                        "request_ingress_from_send":round((call["ingress"]-start)*1000,3),
                        "request_body_read_and_decode":round((call["arrival"]-call["ingress"])*1000,3),
                        "response_send_complete_from_send":round((call["send_complete"]-start)*1000,3) if "send_complete" in call else None,
                        "provider_send_complete_to_observed_settle":round((settled-call["send_complete"])*1000,3) if "send_complete" in call else None,
                        } for call in calls]}
                timed_events=[(e["event"]["type"],e["timestamp_ms"]) for e in envelopes
                              if isinstance(e.get("timestamp_ms"),int)]
                starts=[ms for kind,ms in timed_events if kind=="model_started"]
                deltas=[ms for kind,ms in timed_events if kind=="model_delta"]
                completed=[ms for kind,ms in timed_events if kind=="model_completed"]
                terminals=[ms for kind,ms in timed_events if kind=="terminated"]
                row["event_clock_ms"]={
                    "model_start_to_first_delta":deltas[0]-starts[0] if starts and deltas else None,
                    "delta_span":deltas[-1]-deltas[0] if deltas else None,
                    "last_delta_to_model_completed":completed[-1]-deltas[-1] if completed and deltas else None,
                    "model_completed_to_terminal":terminals[-1]-completed[-1] if terminals and completed else None,
                    "note":"event timestamps, not API subscriber arrival"}
                row["process_profile"]={k:{"before":before_process[k],"settled":settled_process[k],
                    "collected":collected_process[k],"run_delta":process_delta(before_process[k],settled_process[k]),
                    "collector_delta":process_delta(settled_process[k],collected_process[k])}
                    for k in before_process}
            if a.checkpoint_profile:
                db=host.state_dir/"runtime.sqlite"
                with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as conn:
                    groups=conn.execute("""SELECT CASE WHEN key LIKE 'history-segment-v1:%' THEN 'segment' WHEN key LIKE 'context-source-v1:%' THEN 'archive' WHEN json_extract(payload,'$.version')=2 THEN 'segmented_root' WHEN json_extract(payload,'$.version')=3 THEN 'catalog_root' ELSE 'legacy_root' END AS shape,count(*),sum(length(CAST(payload AS BLOB))),max(length(CAST(payload AS BLOB))) FROM agent_runtime_checkpoints GROUP BY shape""").fetchall()
                    if conn.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='agent_runtime_history_blobs_v1'").fetchone():
                        groups += conn.execute("SELECT 'catalog_blob',count(*),COALESCE(sum(byte_len),0),COALESCE(max(byte_len),0) FROM agent_runtime_history_blobs_v1").fetchall()
                        groups += conn.execute("SELECT 'catalog_node',count(*),COALESCE(sum(length(CAST(payload AS BLOB))),0),COALESCE(max(length(CAST(payload AS BLOB))),0) FROM agent_runtime_history_nodes_v1").fetchall()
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
