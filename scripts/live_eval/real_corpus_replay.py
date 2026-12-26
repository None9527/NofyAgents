"""Re-verify exact recorded C4 artifacts after an independent verifier defect.

No paid model calls; the native Eval verifier executes in its original sandbox.
The candidate artifact must be reconstructed from acknowledged edits and match
all authoritative SHA-256 receipts, never from a cosmetically similar patch.
"""
from __future__ import annotations

import argparse
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import threading
import uuid

from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project
from .real_corpus import AFLOW_BEFORE, AFLOW_FIXED, AFLOW_FILES, AFLOW_ORACLE, DGM_REV, DGM_FILES, DGM_ORACLE, digest, git_export
from .security import SecretScrubber


def reconstruct(files, result):
    files = dict(files)
    calls, seen = {}, set()
    applied = []
    for raw in result["run_trace"]:
        event = raw.get("event", raw)
        if event.get("type") == "tool_started":
            call = event.get("call", {})
            calls[call.get("id")] = call
        elif event.get("type") == "tool_completed" and not event.get("is_error"):
            callid = event["call_id"]
            value = event.get("result")
            if not isinstance(value, dict) or value.get("tool_id") not in ("edit_file","write_file"):
                continue
            if callid in seen:
                continue
            seen.add(callid)
            call = calls.get(callid)
            if not call or call["name"] != value["tool_id"]:
                raise ValueError("missing accountable write intent")
            args = call["arguments"]
            reply = value["value"]
            if not reply.get("ok"):
                continue
            receipt = reply["result"]
            path = args["path"]
            if path != receipt["path"] or path not in files or Path(path).is_absolute() or ".." in Path(path).parts:
                raise ValueError("unexpected artifact path")
            if digest(files[path]) != receipt["previous_sha256"] or args.get("expected_sha256") != receipt["previous_sha256"]:
                raise ValueError("previous artifact digest mismatch")
            if call["name"] != "edit_file":
                raise ValueError("unsupported write shape; retain original result")
            text = files[path]
            for edit in args["edits"]:
                old, new = edit["old_text"], edit["new_text"]
                if not old or text.count(old) != edit.get("expected_count", 1):
                    raise ValueError("recorded edit cardinality differs")
                text = text.replace(old, new)
            if digest(text) != receipt["sha256"]:
                raise ValueError("candidate artifact digest mismatch")
            files[path] = text
            applied.append({"path":path,"sha256":receipt["sha256"],"call_id":callid})
    if not applied:
        raise ValueError("no verified artifact changes")
    return files, applied


def verify_isolated(args):
    if args.corpus == "dgm":
        original=git_export(args.ref,"dgm",DGM_REV,DGM_FILES)
        oracle=DGM_ORACLE
        sources=[("parent",original,[])]
    else:
        original=git_export(args.ref,"AFlow",AFLOW_BEFORE,AFLOW_FILES)
        known=git_export(args.ref,"AFlow",AFLOW_FIXED,AFLOW_FILES)
        oracle=AFLOW_ORACLE
        sources=[("parent",original,[]),("reference",known,[])]
    for path in args.result:
        result=json.loads(path.read_text())
        files,applied=reconstruct(original,result)
        sources.append((path.name.removesuffix(".result.json"),files,applied))
    counts=Counter()
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_POST(self):
            raw=self.rfile.read(int(self.headers["Content-Length"]))
            body=json.loads(raw)
            counts["requests"]+=1
            wire={"id":str(uuid.uuid4()),"choices":[{"index":0,"delta":{"role":"assistant","content":"VERIFIED"},"finish_reason":"stop"}]}
            usage={"choices":[],"usage":{"prompt_tokens":max(1,len(raw)//4),"completion_tokens":2}}
            if body.get("stream"):
                payload=("data: "+json.dumps(wire)+"\n\ndata: "+json.dumps(usage)+"\n\ndata: [DONE]\n\n").encode()
                mime="text/event-stream"
            else:
                payload=json.dumps({"choices":[{"index":0,"message":{"role":"assistant","content":"VERIFIED"},"finish_reason":"stop"}],"usage":usage["usage"]}).encode()
                mime="application/json"
            self.send_response(200);self.send_header("Content-Type",mime);self.send_header("Content-Length",str(len(payload)))
            self.end_headers();self.wfile.write(payload)
    provider=ThreadingHTTPServer(("127.0.0.1",0),Handler)
    threading.Thread(target=provider.serve_forever,daemon=True).start()
    scrub=SecretScrubber()
    manager=NofyDaemonManager(repo_root=args.root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,scrubber=scrub,concurrency=1)
    rows=[]
    try:
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
        dep=deploy_main_agent_project(client,project_id="c4-replay",system_name="c4-replay",model="offline-verifier",
              workspace_dir=manager.omni_ws_dir,base_url=f"http://127.0.0.1:{provider.server_port}/v1",
              settings_overrides={"max_concurrency":1})
        for n,(label,files,applied) in enumerate(sources):
            case={"id":f"replay-{n}","tags":["offline-verifier"],"input":"Return VERIFIED. No changes.",
                  "workspace":{"files":files,"readonly_paths":sorted(files)},
                  "assertions":{"expected_status":"completed"},
                  "verifier":{"program":"python3","args":["-B","-I","-c",oracle],"timeout_ms":25000,"processes":"single"},
                  "timeout_ms":120000}
            eid=f"c4-offline-replay-{n}"
            payload={"protocol":"nofy.eval/v1","eval_id":eid,"system":dep["system"],"program":"main",
                "candidate_release":dep["release"],"cases":[case],"use_baseline_cache":False,
                "change_policy":{"allowed_modules":[],"forbid_floor_changes":[],"forbid_new_resources":False},
                "approval_policy":"auto_approve_effects","thresholds":{"min_pass_rate":1.0}}
            client.expect_ok(client.eval_run(payload),eid)
            report,timeout=client.eval_poll_until_terminal(eid,timeout_sec=120)
            receipt=client.eval_case_results(eid)[case["id"]]
            row={"label":label,"passed":receipt["passed"],"verifier":receipt.get("verifier"),"applied":applied,
                 "timeout":timeout,"diagnostic":scrub.scrub_obj(report.body)}
            rows.append(row)
            print(json.dumps({k:row[k] for k in ("label","passed","verifier","applied","timeout")}),flush=True)
    finally:
        cleanup=manager.cleanup()
        provider.shutdown();provider.server_close()
    assert len(rows)==len(sources)
    assert rows[0]["passed"] is False, "unmodified negative control passed"
    if args.corpus == "aflow":
        assert rows[1]["passed"] is True, "native oracle validity check failed"
    assert all(not r["timeout"] and r["verifier"] is not None for r in rows)
    report={"protocol":"nofy.c4.verifier-replay/v1","paid_requests":0,"loopback_requests":counts["requests"],
            "original_results_unchanged":True,"rows":rows,"cleanup":cleanup}
    args.output.write_text(json.dumps(report,ensure_ascii=False,indent=2)+"\n")


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    for field in ("root","ref","nofyd-bin","nofy-bin","output"):
        p.add_argument("--"+field,type=Path,required=True)
    p.add_argument("--result",type=Path,action="append",default=[])
    p.add_argument("--corpus",choices=("aflow","dgm"),default="aflow")
    verify_isolated(p.parse_args())
