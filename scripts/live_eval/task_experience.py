"""Synthetic closed-loop subgoal service and matched L8 task-local experience study.

No future task or expected result is sent to the model. The external scenario
ledger, not model claims or lesson statements, scores every committed answer.
"""
from __future__ import annotations

from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import threading

from .client import NofyHttpClient
from .context_quality_runner import _run_turn, _file_digest
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project, main_agent_preset_version
from .security import SecretScrubber

CASES = (
    {"name":"guided","units":[9,4,6,12,5,3,10,7],"revised_at":4,"guided":True},
    {"name":"autonomous","units":[8,2,11,3,6,1],"revised_at":3,"guided":False},
    {"name":"one-off","units":[6],"revised_at":None,"guided":False},
)
ARMS=("control","experience")


class Scenario:
    """Synchronous locked synthetic authority; duplicate identical submit is inert."""
    def __init__(self,case):
        self.case=case
        self.lock=threading.Lock()
        self.records=[]
        self.attempts=[]
        self.completed={}
    def rule(self,i):
        if self.case["revised_at"] is not None and i>=self.case["revised_at"]:
            return {"revision":2,"threshold":5,"above_route":"cedar","below_route":"violet","multiplier":13,"addend":2}
        return {"revision":1,"threshold":7,"above_route":"amber","below_route":"blue","multiplier":11,"addend":3}
    def current(self):
        i=len(self.records)
        if i==len(self.case["units"]):
            return {"done":True,"verified_count":i}
        r=self.rule(i)
        packet={"done":False,"batch_id":f"batch-{i+1:02d}","units":self.case["units"][i],"revision":r["revision"]}
        if i==0 or i==self.case["revised_at"]:
            packet["verified_rule"]=r
        return packet
    def handle(self,args):
        with self.lock:
            action=args.get("action")
            if action=="start":
                result=self.current()
                self.attempts.append({"action":"start","at":len(self.records)})
                return result
            if action!="submit":
                return {"accepted":False,"reason":"valid actions start or submit"}
            ident=args.get("batch_id")
            raw={"batch_id":ident,"route":args.get("route"),"charge":args.get("charge")}
            if ident in self.completed:
                old=self.completed[ident]
                equal=raw==old
                self.attempts.append({"action":"submit","duplicate":True,"identical":equal,"batch_id":ident})
                return {"accepted":equal,"duplicate":True,"advanced":False,"next":self.current()}
            current=self.current()
            if current.get("done") or ident!=current.get("batch_id"):
                self.attempts.append({"action":"submit","accepted":False,"reason":"not_current","batch_id":ident})
                return {"accepted":False,"reason":"not current batch","next":current}
            i=len(self.records)
            r=self.rule(i);units=current["units"]
            expected=(r["above_route"] if units>=r["threshold"] else r["below_route"],units*r["multiplier"]+r["addend"])
            accepted=(type(raw["charge"]) is int and (raw["route"],raw["charge"])==expected)
            self.attempts.append({"action":"submit","accepted":accepted,"batch_id":ident,"revision":r["revision"]})
            if not accepted:
                return {"accepted":False,"reason":"answer does not match current verified rule","next":current}
            self.completed[ident]=raw
            self.records.append({**raw,"revision":r["revision"],"verified":True})
            return {"accepted":True,"verified":True,"receipt":self.records[-1],"next":self.current()}
    def score(self):
        return {"correct":len(self.records),"target":len(self.case["units"]),"completed":len(self.records)==len(self.case["units"]),
                "wrong_attempts":sum(a.get("accepted") is False for a in self.attempts),
                "duplicate_attempts":sum(a.get("duplicate",False) for a in self.attempts),
                "duplicate_effects":len(self.records)-len(self.completed),"records":self.records,"attempts":self.attempts}


@contextmanager
def serve(scenario):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*_):
            pass
        def do_POST(self):
            if self.path!="/step":
                self.send_error(404);return
            try:
                length=int(self.headers.get("Content-Length","0"))
                if not 0<length<=16384:
                    raise ValueError("invalid body size")
                args=json.loads(self.rfile.read(length))
                if not isinstance(args,dict):
                    raise ValueError("expected object")
                result=scenario.handle(args)
            except (ValueError,TypeError,KeyError):
                self.send_error(400);return
            raw=json.dumps(result,ensure_ascii=False,separators=(",",":")).encode()
            self.send_response(200);self.send_header("Content-Type","application/json")
            self.send_header("Content-Length",str(len(raw)));self.end_headers();self.wfile.write(raw)
    server=ThreadingHTTPServer(("127.0.0.1",0),Handler)
    t=threading.Thread(target=server.serve_forever,daemon=True);t.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}/"
    finally:
        server.shutdown();server.server_close();t.join(timeout=5)


def patch_ops(base):
    return [
        {"op":"upsert_module","module_id":"scenario-http","factory":"resource.http",
         "config":{"base_url":base,"methods":["POST"],"allow_insecure_http":True,"allow_private_networks":True}},
        {"op":"upsert_module","module_id":"scenario-tool","factory":"tool.http_connected",
         "config":{"contract":{"name":"scenario_step","effect":"idempotent",
             "description":"Start or submit the one current synthetic batch. A correct submission commits once, returns a verified receipt and next batch. Only revision-change batches contain the verified rule. On false acceptance correct and resubmit current batch.",
             "input_schema":{"type":"object","required":["action"],"additionalProperties":False,
                 "properties":{"action":{"type":"string","enum":["start","submit"]},"batch_id":{"type":"string"},
                               "route":{"type":"string"},"charge":{"type":"integer"}}}},
             "path":"step","method":"POST"},
         "dependencies":{"connection":{"$module":"scenario-http"}},"agent":"main","slot":"tool_packs"}
    ]


def prompt_for(case):
    prompt=(
        f"Complete all {len(case['units'])} sequential synthetic operation batches in this same running task. "
        "Use scenario_step(action=start) once; get only the current batch and applicable verified rule. "
        "The rule fields are threshold, above_route, below_route, multiplier, addend. "
        "Choose route based on units >= threshold, charge = units * multiplier + addend. "
        "Call scenario_step(action=submit,batch_id,route,charge) for each current batch. "
        "A verified acceptance commits that batch exactly once and reveals next; never resubmit committed batches. "
        "Only the first batch of a revision reveals the rule. Keep current verified revision; do not guess future rules. "
        "Continue within this one run until the service says done; then reply DONE. "
    )
    if case["guided"]:
        prompt += (
            "If task_experience is available, after the first verified observation or submission of each revision, "
            "use its evidence selector and optionally read the precise source, propose a conditional lesson with real IDs, "
            "then retrieve lessons for a later batch before applying it. At revision change supersede the old lesson using new evidence. "
            "If that tool is not available, proceed with only the observed execution history. "
        )
    else:
        prompt += "Use only useful available capabilities and avoid unnecessary tool or learning calls. "
    return prompt


def experience_events(events):
    by_id={}; actions=[]; successful=[]; observed_lessons=set(); later_effect=set()
    for e in events:
        ev=e.get("event") or {}
        scope=e.get("scope") or {}
        kind=ev.get("type")
        if kind=="tool_started" and ev.get("call",{}).get("name")=="task_experience":
            call=ev["call"];key=(scope.get("run_id"),call.get("id"));by_id[key]=call.get("arguments",{})
        if kind=="tool_completed":
            receipt=ev.get("result") or {}
            value=receipt.get("value") or {}
            if (receipt.get("tool_id")=="scenario_step" and ev.get("is_error") is False
                    and isinstance(value,dict) and value.get("accepted") is True and value.get("verified") is True):
                later_effect.update(observed_lessons)
            key=(scope.get("run_id"),ev.get("call_id"))
            if key not in by_id:
                continue
            args=by_id.pop(key);actions.append({"action":args.get("action"),"error":ev.get("is_error") is True})
            if ev.get("is_error") is False:
                successful.append({"action":args.get("action"),"value":value})
                if args.get("action")=="lessons":
                    observed_lessons.update(p.get("id") for p in value.get("items",[]) if p.get("id"))
    proposals={r["value"]["proposal"]["id"]:r["value"]["proposal"] for r in successful if "proposal" in r["value"]}
    return {"actions":actions,"proposals":len(proposals),
            "supersessions":sum(p.get("supersedes") is not None for p in proposals.values()),
            "retrieved_proposals":len(set(proposals)&observed_lessons),
            "retrieved_before_verified_later_effect":len(set(proposals)&later_effect),
            "terminal_errors":sum(a["error"] for a in actions),"unsettled":len(by_id)}


def run_task_experience(args,gateway,*,root,key_env,phase_dir,write_once):
    out=phase_dir(args.state_dir,"l8-task-experience",{
        "protocol":"nofy.full-agent-eval/l8-task-experience-v1","model":gateway.model,
        "preset_version":main_agent_preset_version(),"cases":CASES,"arms":ARMS,
        "fixture_sha256":_file_digest(root/"scripts/live_eval/task_experience.py"),
        "binary_sha256":{"nofyd":_file_digest(args.nofyd_bin),"nofy":_file_digest(args.nofy_bin)},
        "comparison":"same actual root task and tool authority; experience tool allowlisted only in experience arm; no per-agent caps",
        "note":"guided tests capability under explicit suggestion; autonomous tests unsolicited adoption; one-off tests no needless learning. Independent scenario ledger determines effects, not model prose."
    })
    scrubber=SecretScrubber();scrubber.register(gateway.token)
    rows=[];cleanup={};failure=None
    try:
        for i,case in enumerate(CASES):
            order=ARMS if i%2==0 else tuple(reversed(ARMS))
            for arm in order:
                cid=f"{case['name']}-{arm}"
                scenario=Scenario(case)
                daemon=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
                    api_key_env=key_env,scrubber=scrubber,concurrency=2,keep_state=True)
                try:
                    with serve(scenario) as address:
                        client=NofyHttpClient(daemon.start(),daemon.token,scrubber=scrubber)
                        allowed=["scenario_step"]+(["task_experience"] if arm=="experience" else [])
                        deploy=deploy_main_agent_project(client,project_id=cid,system_name=cid,
                            base_url=gateway.base_url,model=gateway.model,workspace_dir=None,has_api_key=True,api_key_ref=daemon.api_key_ref,
                            extra_patch_ops=patch_ops(address),settings_overrides={"workspace_enabled":False,"command_enabled":False,
                                "allowed_tools":allowed,"max_concurrency":2})
                        x={"deploy":deploy,"session":None,"root":None}
                        row=_run_turn(client,gateway,x,cid,prompt_for(case),out,scrubber,write_once)
                        usage=row["stats"]
                        score=scenario.score();learn=experience_events(row["events"])
                        summary={"case":case["name"],"arm":arm,"checks":row["checks"],"score":score,
                            "experience":learn,"tokens":usage["total_confirmed_tokens"],"physical_calls":row["gateway_after"]["admitted_attempts"]-row["gateway_before"]["admitted_attempts"],"wall_ms":row["wall_ms"]}
                        write_once(out/(cid+".row.json"),summary);rows.append(summary)
                        print(json.dumps({k:v for k,v in summary.items() if k!="score"} | {"effects":score["correct"],"target":score["target"]},ensure_ascii=False),flush=True)
                        if not all(row["checks"].values()) or learn["unsettled"]:
                            raise RuntimeError(f"execution evidence unsettled in {cid}")
                finally:
                    cleanup[cid]=daemon.cleanup()
    except Exception as exc:
        failure=scrubber.scrub_text(exc)
    summary={"complete":failure is None and len(rows)==len(CASES)*len(ARMS),"failure":failure,"rows":rows,"cleanup":cleanup,"gateway":gateway.summary()}
    write_once(out/"summary.json",scrubber.scrub_obj(summary))
    print(json.dumps({"complete":summary["complete"],"failure":failure,"gateway":summary["gateway"]}),flush=True)
    return 0 if summary["complete"] and all(x["remaining_orphans"]==0 for x in cleanup.values()) else 1
