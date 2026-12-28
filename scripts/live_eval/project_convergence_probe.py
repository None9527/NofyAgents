"""Native isolated verification of a code snapshot, without oracle disclosure."""
from __future__ import annotations
import hashlib
import json
import sqlite3
import threading
import uuid
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from pathlib import Path
from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project
from .security import SecretScrubber
from .real_longitudinal_runner import verifier_args
from .project_convergence_corpus import probe_program,score_probe


class SnapshotProbe:
    def __init__(self, root, nofyd_bin, nofy_bin):
        self.scrub=SecretScrubber()
        self.manager=NofyDaemonManager(repo_root=root,nofyd_bin=nofyd_bin,nofy_bin=nofy_bin,
            scrubber=self.scrub,concurrency=1,keep_state=True)
        self.calls=0
        owner=self
        class Handler(BaseHTTPRequestHandler):
            def log_message(self,*_):pass
            def do_POST(self):
                body=self.rfile.read(int(self.headers["Content-Length"]))
                owner.calls+=1
                x=json.loads(body)
                usage={"prompt_tokens":max(1,len(body)//4),"completion_tokens":2}
                w={"id":uuid.uuid4().hex,"choices":[{"index":0,"delta":{"role":"assistant","content":"VERIFIED"},"finish_reason":"stop"}]}
                if x.get("stream"):
                    data=("data: "+json.dumps(w)+"\n\ndata: "+json.dumps({"choices":[],"usage":usage})+"\n\ndata: [DONE]\n\n").encode()
                    mime="text/event-stream"
                else:
                    data=json.dumps({"choices":[{"message":{"content":"VERIFIED"},"finish_reason":"stop"}],"usage":usage}).encode()
                    mime="application/json"
                self.send_response(200);self.send_header("Content-Type",mime);self.send_header("Content-Length",str(len(data)));self.end_headers();self.wfile.write(data)
        self.server=ThreadingHTTPServer(("127.0.0.1",0),Handler)
        threading.Thread(target=self.server.serve_forever,daemon=True).start()
        try:
            self.client=NofyHttpClient(self.manager.start(),self.manager.token,scrubber=self.scrub)
            self.dep=deploy_main_agent_project(self.client,project_id="c7-native-probe",system_name="c7-native-probe",
                model="offline-verifier",workspace_dir=self.manager.omni_ws_dir,
                base_url=f"http://127.0.0.1:{self.server.server_port}/v1",settings_overrides={"max_concurrency":1})
        except BaseException:
            self.close();raise

    def verify(self,eid,files,stage):
        program=probe_program(stage)
        # Expected digests are not serialized into verifier args, workspace or
        # deterministic model prompt. Native run only captures child outputs.
        case={"id":eid,"tags":["c7-independent-code-probe"],"input":"Return VERIFIED. No changes.",
              "workspace":{"files":files,"readonly_paths":sorted(files)},
              "assertions":{"expected_status":"completed"},
              "verifier":{"program":"python3","args":verifier_args(program),
                          "timeout_ms":120000,"processes":"tree"},"timeout_ms":180000}
        self.client.expect_ok(self.client.eval_run({"protocol":"nofy.eval/v1","eval_id":eid,
            "system":self.dep["system"],"program":"main","candidate_release":self.dep["release"],
            "cases":[case],"use_baseline_cache":False,
            "change_policy":{"allowed_modules":[],"forbid_floor_changes":[],"forbid_new_resources":False},
            "approval_policy":"auto_approve_effects","thresholds":{"min_pass_rate":1.0}}),eid)
        response,timeout=self.client.eval_poll_until_terminal(eid,timeout_sec=240)
        projected=self.client.eval_case_results(eid)[eid]
        # Isolated evaluator SQLite full receipt (read only, no user state).
        # The API gives a narrow projection; check run identity and archive.
        dbs=list(Path(self.manager.state_dir).rglob("eval.sqlite"))
        if len(dbs)!=1:raise RuntimeError("isolated evaluator archive absent or ambiguous")
        with sqlite3.connect(dbs[0].resolve().as_uri()+"?mode=ro",uri=True) as db:
            raw=db.execute("select result_json from eval_case_results where eval_id=? and case_id=? and arm='candidate'",(eid,eid)).fetchall()
        if len(raw)!=1:raise RuntimeError("missing native archived receipt")
        receipt=json.loads(raw[0][0])
        if receipt.get("run_id")!=projected.get("run_id"):raise RuntimeError("native archive identity mismatch")
        verifier=receipt.get("verifier") or {}
        observation=score_probe(stage,verifier)
        complete=(not timeout and projected.get("status")=="completed" and verifier.get("exit_code")==0
                  and projected.get("verifier",{}).get("isolation_unavailable") is False and not verifier.get("tampered_paths")
                  and observation["complete"])
        return {"native_complete":complete,"passed":complete and observation["passed"],
                "actual":observation,"native_verdict":projected.get("passed"),
                "native_run":projected.get("run_id"),"archive_sha256":hashlib.sha256(raw[0][0].encode()).hexdigest(),
                "probe_program_sha256":hashlib.sha256(program.encode()).hexdigest(),
                "native_verifier":self.scrub.scrub_obj(verifier),"diagnostic":self.scrub.scrub_obj(response.body)}

    def close(self):
        self.server.shutdown();self.server.server_close()
        return self.manager.cleanup()
