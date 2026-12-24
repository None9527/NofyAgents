#!/usr/bin/env python3
"""Verify the real nofyd independent-case profile and credential boundary.

Default: local deterministic OpenAI-compatible SSE fixture. Explicit --base-url
and --api-key-env opt into one bounded real model request, no optimizer trial.
"""
from __future__ import annotations
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading

from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import normalize_base_url
from live_eval.security import SecretScrubber

ROOT = Path(__file__).resolve().parents[1]
REF = "CASE_MODEL"
CASE_ENV = "NOFY_CASE_SECRET_MODEL"

def digest(value):
    return hashlib.sha256(json.dumps(value,sort_keys=True,ensure_ascii=False,separators=(",",":")).encode()).hexdigest()

def mock_server(token):
    calls = []
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            accepted = self.headers.get("Authorization") == "Bearer " + token
            calls.append(accepted)
            if not accepted:
                self.send_error(401)
                return
            model = body["model"]
            frames = [
                {"id":"local","object":"chat.completion.chunk","created":1,"model":model,
                 "choices":[{"index":0,"delta":{"role":"assistant","content":"CEDAR"},"finish_reason":None}]},
                {"id":"local","object":"chat.completion.chunk","created":1,"model":model,
                 "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]},
                {"id":"local","object":"chat.completion.chunk","created":1,"model":model,
                 "choices":[],"usage":{"prompt_tokens":42,"completion_tokens":1,"total_tokens":43}},
            ]
            payload = "".join("data: "+json.dumps(frame)+"\n\n" for frame in frames)+"data: [DONE]\n\n"
            data = payload.encode()
            self.send_response(200)
            self.send_header("Content-Type","text/event-stream")
            self.send_header("Content-Length",str(len(data)))
            self.end_headers()
            self.wfile.write(data)
    server = ThreadingHTTPServer(("127.0.0.1",0), Handler)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    return server, calls

def build_doc(url,model,local):
    doc = json.loads((ROOT/"crates/nofy-agent-host/examples/system.json").read_text())["system"]
    doc["name"]="independent-case-smoke"
    modules={m["reference"]["id"]:m for m in doc["modules"]}
    connection=modules["provider"]["config"]
    connection.update(base_url=normalize_base_url(url), models=[model],
        header_credentials={"authorization":{"reference":REF,"prefix":"Bearer "}},
        endpoint_limits={model:{"max_input_tokens":8192,"max_output_tokens":1024}},
        timeout_ms=30000 if local else 120000,idle_timeout_ms=15000 if local else 60000,allow_insecure_http=local,allow_private_networks=local)
    modules["model"]["config"]["model"]=model
    modules["prompt"]["config"]["text"]="Return exactly CEDAR, with no punctuation, reasoning or explanation."
    r=lambda name: {"id":name,"version":"1"}
    doc["modules"].extend([
        {"reference":r("ledger"),"factory":"resource.budget","config":{}},
        {"reference":r("quota"),"factory":"governance.budget","config":{"limits":{"max_model_calls":1,"max_total_tokens":16384}},"dependencies":{"budget":r("ledger")}},
    ])
    doc["required_governance"]=[r("quota")]
    settings={"temperature":0,"max_output_tokens":1024}
    if not local: settings["reasoning_effort"]="low"
    doc["programs"]["chat"]["definition"]["settings"]={"max_steps":1,"model":settings}
    for module in doc["modules"]: module.setdefault("dependencies",{})
    return doc

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin",required=True)
    p.add_argument("--nofy-bin",required=True)
    p.add_argument("--base-url")
    p.add_argument("--model",default="case-mock")
    p.add_argument("--api-key-env")
    p.add_argument("--out",required=True)
    args=p.parse_args()
    real=args.base_url is not None
    if real and not args.api_key_env: p.error("real smoke requires an explicit API key environment reference")
    if not real and args.api_key_env: p.error("API key only valid with --base-url")
    token=os.environ.get(args.api_key_env,"") if real else secrets.token_hex(24)
    if not token: p.error("selected API key environment variable is empty")
    scrub=SecretScrubber()
    scrub.register(token)
    mock,calls=(None,[]) if real else mock_server(token)
    url=args.base_url if real else f"http://127.0.0.1:{mock.server_port}/v1/"
    scrub.register(url)
    doc=build_doc(url,args.model,not real)
    config={"blueprint":{"pinned_module_digests":[digest(m) for m in doc["modules"]],"allow_prompt_changes":False},
            "credential_authority":"local","credential_env":{REF:CASE_ENV}}
    manager=None
    report={"mode":"real" if real else "mock","status":"incomplete"}
    try:
        with tempfile.TemporaryDirectory(prefix="nofy-case-profile-") as tmp:
            profile_file=Path(tmp)/"case.json"
            profile_file.write_text(json.dumps(config))
            profile_file.chmod(0o600)
            profile=subprocess.check_output([args.nofyd_bin,"case-host-profile-id","--file",str(profile_file)],text=True).strip()
        assert len(profile)==64
        manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),
            scrubber=scrub,load_authoring_registries=False,case_host_profile=config,
            extra_env={CASE_ENV:token,"NOFY_SECRET_"+REF:""},concurrency=2)
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
        response=client.request("POST","/api/v1/releases/deploy",payload={"mode":"publish","source":{"document":doc}})
        if response.status!=200: raise RuntimeError("publish: "+str(scrub.scrub_obj(response.body)))
        release=response.body["release"]
        started=client.eval_run({"eval_id":"case-smoke","system":doc["name"],"program":"chat","candidate_release":release,
            "case_host":profile,"use_baseline_cache":False,"thresholds":{"min_pass_rate":1.0},
            "cases":[{"id":"label","input":"Return the required label.","assertions":{"output_equals":"CEDAR"},"timeout_ms":90000}]})
        if started.status!=202: raise RuntimeError("Eval admission: "+str(scrub.scrub_obj(started.body)))
        diag,timed_out=client.eval_poll_until_terminal("case-smoke",timeout_sec=120)
        results=client.eval_case_results("case-smoke")
        result=results.get("label",{})
        report.update(verdict=diag.body.get("verdict"),case=scrub.scrub_obj(result),
                      diagnosis=scrub.scrub_obj(diag.body),mock_calls=len(calls) if not real else None)
        # Read only the retained child-root status and transport category. Never
        # dump the snapshot or credential-bearing payload into a report.
        authority=result.get("case_evidence",{}).get("authority","")
        if len(authority)==64 and all(c in "0123456789abcdef" for c in authority):
            db=manager.state_dir/"eval"/"case-hosts"/authority/"host"/"runtime.sqlite"
            if db.is_file():
                with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as conn:
                    row=conn.execute("select json_extract(payload,'$.error'),json_extract(payload,'$.model_failure.category'),json_extract(payload,'$.model_failure.status'),json_extract(payload,'$.model_failure.retryable') from agent_runtime_runs where id=?",(result["run_id"],)).fetchone()
                    if row:
                        report["child_failure"]=scrub.scrub_obj({"error":str(row[0])[:512] if row[0] else None,"category":row[1],"http_status":row[2],"retryable":row[3]})
        if timed_out or report["verdict"]!="passed" or not result.get("passed") or not result.get("case_evidence_digest"):
            report["status"]="eval_timeout" if timed_out else "model_case_rejected"
            return 1
        if not real and calls != [True]:
            raise RuntimeError("mock did not receive exactly one child-credential-authenticated call")
        report["status"]="independent_case_model_verified"
        return 0
    except Exception as exc:
        report["status"]="failed"
        report["error"]=scrub.scrub_text(str(exc))
        return 1
    finally:
        if manager is not None: manager.cleanup()
        if mock is not None: mock.shutdown(); mock.server_close()
        Path(args.out).write_text(json.dumps(report,indent=2)+"\n")
        print(report["status"])

if __name__=="__main__":
    raise SystemExit(main())
