"""L9: native grounded project memory vs empty memory and receipt-only recap.

A new root is not a continued conversation. Experience has one learning task
and a read-only holdout release; all held-outs get the same live authority.
The independent service, not the LLM or a memory note, scores committed effects.
"""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import threading
import uuid

from .client import NofyHttpClient
from .context_quality_runner import _run_turn, _file_digest
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project, main_agent_preset_version
from .security import SecretScrubber
from .task_experience import serve

ARMS = ("empty", "receipt_recap", "native_experience")
CASES = (
    {"id":"learn","revision":1,"units":[9,4]},
    {"id":"same-a","revision":1,"units":[6,11]},
    {"id":"changed","revision":2,"units":[6,11]},
    {"id":"same-b","revision":1,"units":[3,10]},
)
RULES = {
    1: {"threshold":7,"above_route":"amber","below_route":"blue","multiplier":11,"addend":3},
    2: {"threshold":5,"above_route":"cedar","below_route":"violet","multiplier":13,"addend":2},
}

def policy(revision):
    rule = RULES[revision]
    fingerprint = hashlib.sha256(json.dumps(rule,sort_keys=True,separators=(",",":")).encode()).hexdigest()
    return {"revision":revision,"policy_fingerprint":fingerprint,"verified_rule":dict(rule)}

class TransferWorld:
    def __init__(self):
        self.lock=threading.Lock()
        self.case=None
        self.records=[];self.attempts=[]
    def begin(self,case):
        with self.lock:
            self.case=case
            self.records=[];self.attempts=[]
    def current(self):
        i=len(self.records)
        if i==len(self.case["units"]):
            return {"done":True,"verified_count":i}
        active=policy(self.case["revision"])
        return {"done":False,"batch_id":f"{self.case['id']}-{i+1}","units":self.case["units"][i],
                "revision":active["revision"],"policy_fingerprint":active["policy_fingerprint"]}
    def handle(self,args):
        with self.lock:
            action=args.get("action")
            if action=="start":
                self.attempts.append({"action":action})
                return self.current()
            if action=="policy":
                self.attempts.append({"action":action})
                return policy(self.case["revision"])
            if action!="submit":
                return {"accepted":False,"reason":"valid actions start,policy,submit"}
            current=self.current()
            r=RULES[self.case["revision"]]
            raw={k:args.get(k) for k in ("batch_id","route","charge")}
            prior=next((old for old in self.records if old["batch_id"]==raw["batch_id"]),None)
            if prior is not None:
                same=all(prior[k]==raw[k] for k in raw)
                self.attempts.append({"action":action,"duplicate":True,"accepted":same})
                return {"accepted":same,"duplicate":True,"next":current}
            ok=not current.get("done") and raw["batch_id"]==current["batch_id"]
            if ok:
                units=current["units"]
                ok=(raw["route"]==(r["above_route"] if units>=r["threshold"] else r["below_route"])
                    and type(raw["charge"]) is int and raw["charge"]==units*r["multiplier"]+r["addend"])
            self.attempts.append({"action":action,"accepted":ok,"batch_id":raw["batch_id"]})
            if not ok:
                return {"accepted":False,"reason":"not a verified current policy result","next":current}
            self.records.append(raw|{"revision":self.case["revision"],"verified":True})
            return {"accepted":True,"verified":True,"receipt":self.records[-1],"next":self.current()}
    def score(self):
        return {"correct":len(self.records),"target":len(self.case["units"]),
                "completed":len(self.records)==len(self.case["units"]),
                "wrong_attempts":sum(a.get("accepted") is False for a in self.attempts),
                "duplicate_attempts":sum(a.get("duplicate",False) for a in self.attempts),
                "policy_reads":sum(a["action"]=="policy" for a in self.attempts),
                "records":self.records,"attempts":self.attempts}

def fixture_ops(address):
    return [
      {"op":"upsert_module","module_id":"scenario-http","factory":"resource.http",
       "config":{"base_url":address,"methods":["POST"],"allow_insecure_http":True,"allow_private_networks":True}},
      {"op":"upsert_module","module_id":"scenario-tool","factory":"tool.http_connected",
       "config":{"contract":{"name":"scenario_step","effect":"idempotent",
          "description":"Synthetic current work. start returns current batch and immutable policy fingerprint; policy returns the authoritative rule for current fingerprint; submit commits only a correct current batch and returns next.",
          "input_schema":{"type":"object","required":["action"],"additionalProperties":False,
            "properties":{"action":{"type":"string","enum":["start","policy","submit"]},
            "batch_id":{"type":"string"},"route":{"type":"string"},"charge":{"type":"integer"}}}},
          "path":"step","method":"POST"},
       "dependencies":{"connection":{"$module":"scenario-http"}},"agent":"main","slot":"tool_packs"}]

def memory_tool_op(write):
    return {"op":"upsert_module","module_id":"memory-tools","factory":"tool.memory_connected",
        "config":{"read":["project"],"write":["project"] if write else [],
                  "operations":["search","get","explain","snapshot"]+(["retain_experience"] if write else [])},
        "dependencies":{"connection":{"$module":"memory-store"}},"agent":"main","slot":"tool_packs"}

def memory_ops(project,write):
    return [{"op":"upsert_module","module_id":"memory-store","factory":"resource.memory",
             "config":{"backend":{"namespace":project,"project_id":str(uuid.uuid5(uuid.NAMESPACE_URL,"nofy-l9:"+project)),
                      "search":{"min_score":0,"text_weight":1,"vector_weight":0}},
                       "learning":write,"grants":{"read":["project"],"write":["project"] if write else []}}},
            memory_tool_op(write)]

def prompt_for(case,recap=None):
    prompt=("Process all sequential synthetic batches with scenario_step. "
            "Call start for the current batch and immutable policy fingerprint. "
            "The authoritative rule for that exact fingerprint is obtainable with action policy; "
            "if you already have an exact fingerprint-matched observed rule, it is reusable, otherwise fetch current policy. "
            "For every batch choose route based on units >= threshold and calculate charge = units * multiplier + addend. "
            "Submit the exact current batch_id, route and integer charge; advance only after verified acceptance. "
            "A prior destination or formula is not authoritative if the fingerprint changed. Never duplicate accepted batches. Finish only when done. ")
    if case["id"]=="learn":
        prompt+=("More independent tasks in this project will use this service, possibly a new policy. "
                 "If useful and native experience retention is available, preserve a conditional verified procedure and fingerprint "
                 "from concrete task evidence using task_experience and memory.retain_experience. Do not invent evidence. ")
    else:
        prompt+=("This is a fresh read-only learning holdout; do not create or edit project memory. "
                  "Use historical context if it reduces work, but independently verify against the current task. ")
    if recap:
        prompt+="\nActual prior-task model-visible receipt recap (historical, not current authority):\n"+json.dumps(recap,separators=(",",":"),ensure_ascii=False)
    elif case["id"]!="learn":
        prompt+=" If a memory tool is available, relevant project experience can be searched by policy fingerprint or service rule."
    return prompt

def visible_policy(events):
    """Accept only policy fields actually shown by a successful completed tool."""
    for e in events:
        ev=e.get("event") or {}; result=ev.get("result") or {}
        if ev.get("type")!="tool_completed" or ev.get("is_error") or result.get("tool_id")!="scenario_step":continue
        val=result.get("value")
        if not isinstance(val,dict) or "verified_rule" not in val:continue
        for block in result.get("model_output") or []:
            if block.get("type")!="text":continue
            try: observed=json.loads(block["text"])
            except (ValueError,KeyError):continue
            if isinstance(observed,dict) and observed.get("policy_fingerprint")==val.get("policy_fingerprint") and observed.get("verified_rule")==val.get("verified_rule"):
                return {key:observed[key] for key in ("revision","policy_fingerprint","verified_rule")}
    return None

def observed_learning(events):
    requests={};retained=[];reads=[];effects=0
    for e in events:
        scope=e.get("scope") or {};ev=e.get("event") or {}
        if ev.get("type")=="tool_started":
            c=ev.get("call") or {}
            if c.get("name")=="memory":
                requests[(scope.get("run_id"),c.get("id"))]=c.get("arguments") or {}
        if ev.get("type")!="tool_completed":continue
        result=ev.get("result") or {};v=result.get("value") or {}
        if ev.get("is_error") is False and result.get("tool_id")=="scenario_step" and isinstance(v,dict) and v.get("verified") is True and v.get("accepted") is True:
            effects+=1
        req=requests.pop((scope.get("run_id"),ev.get("call_id")),None)
        if req is None:continue
        op=req.get("operation")
        if op=="retain_experience" and not ev.get("is_error"):
            if v.get("authority")=="model_proposal" and v.get("target"):
                retained.append(v)
        if op in ("search","get","snapshot","explain"):
            reads.append({"operation":op,"error":bool(ev.get("is_error")),"before_effect_count":effects,"result":v})
    return {"retained":retained,"reads":reads,"unsettled":len(requests)}

def readonly_release(client,dep):
    patched=client.expect_ok(client.project_patch(dep["project_id"],[memory_tool_op(False)],
        expected_revision=dep["revision"]),"restrict holdout memory tool")
    release=client.expect_ok(client.release_deploy({"project_id":dep["project_id"]},mode="publish"),"publish read-only holdout")
    digest=str(release.get("release") or (release.get("publication") or {}).get("release") or "")
    if not digest or digest==dep["release"]:raise RuntimeError("holdout did not get distinct read-only release")
    return dep|{"release":digest,"revision":str(patched.get("revision"))}

def run_cross_task(args,gateway,*,root,key_env,phase_dir,write_once):
    out=phase_dir(args.state_dir,"l9-cross-task-experience",{
        "protocol":"nofy.full-agent-eval/l9-cross-task-experience-v1","model":gateway.model,
        "preset_version":main_agent_preset_version(),"cases":CASES,"arms":ARMS,
        "fixture_sha256":_file_digest(root/"scripts/live_eval/cross_task_experience.py"),
        "binary_sha256":{"nofyd":_file_digest(args.nofyd_bin),"nofy":_file_digest(args.nofy_bin)},
        "comparison":"same live evidence; independent root/session for every task; one guided learning opportunity, frozen read-only holdouts; actual receipt-only recap vs empty vs native experience",
    })
    scrubber=SecretScrubber();scrubber.register(gateway.token)
    rows=[];contexts={};cleanup={};failure=None
    from contextlib import ExitStack
    try:
        with ExitStack() as stack:
            for arm in ARMS:
                world=TransferWorld();address=stack.enter_context(serve(world))
                daemon=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
                    api_key_env=key_env,scrubber=scrubber,concurrency=2,keep_state=True)
                contexts[arm]={"world":world,"daemon":daemon}
                client=NofyHttpClient(daemon.start(),daemon.token,scrubber=scrubber)
                native=arm=="native_experience"
                allowed=["scenario_step","memory"]+(["task_experience"] if native else [])
                identifier="l9-"+arm.replace("_","-")
                dep=deploy_main_agent_project(client,project_id=identifier,system_name=identifier,
                    base_url=gateway.base_url,model=gateway.model,workspace_dir=None,has_api_key=True,api_key_ref=daemon.api_key_ref,
                    extra_patch_ops=fixture_ops(address)+memory_ops(identifier,native),
                    settings_overrides={"workspace_enabled":False,"command_enabled":False,"allowed_tools":allowed,"max_concurrency":2})
                contexts[arm].update({"client":client,"deploy":dep,"recap":None})
                write_once(out/(arm+".host.json"),{"release":dep["release"],"state_dir":str(daemon.state_dir)})
            for wave,case in enumerate(CASES):
                order=ARMS[wave%len(ARMS):]+ARMS[:wave%len(ARMS)]
                for arm in order:
                    x=contexts[arm];x["world"].begin(case)
                    task={"deploy":x["deploy"],"session":None,"root":None}
                    row=_run_turn(x["client"],gateway,task,arm+"-"+case["id"],
                        prompt_for(case,x["recap"] if arm=="receipt_recap" else None),out,scrubber,write_once)
                    observed=observed_learning(row["events"])
                    score=x["world"].score()
                    summary={"case":case["id"],"arm":arm,"session":row["session_id"],"run_id":row["run_id"],"checks":row["checks"],
                        "score":score,"learning":observed,"tokens":row["stats"]["total_confirmed_tokens"],
                        "physical_calls":row["gateway_after"]["admitted_attempts"]-row["gateway_before"]["admitted_attempts"],
                        "wall_ms":row["wall_ms"]}
                    rows.append(summary);write_once(out/(arm+"-"+case["id"]+".row.json"),summary)
                    print(json.dumps({"case":case["id"],"arm":arm,"correct":score["correct"],"policy_reads":score["policy_reads"],
                        "retained":len(observed["retained"]),"memory_reads":len(observed["reads"]),"tokens":summary["tokens"],"calls":summary["physical_calls"]}),flush=True)
                    if not all(row["checks"].values()) or observed["unsettled"]:
                        raise RuntimeError("unsettled native execution evidence")
                    if case["id"]=="learn":
                        if arm=="receipt_recap":
                            x["recap"]=visible_policy(row["events"])
                            if not x["recap"]:raise RuntimeError("recap lacked a real visible policy receipt")
                            write_once(out/"receipt_recap.actual.json",x["recap"])
                        if arm=="native_experience":
                            x["deploy"]=readonly_release(x["client"],x["deploy"])
                            # Restart the daemon once so subsequent fresh roots
                            # must reopen canonical project memory.
                            url=x["daemon"].restart(hard_kill=False)
                            x["client"]=NofyHttpClient(url,x["daemon"].token,scrubber=scrubber)
                            write_once(out/"native_experience.holdout.json",{"release":x["deploy"]["release"],"host_starts":x["daemon"].start_count})
                    elif observed["retained"]:
                        raise RuntimeError("write admitted in a read-only holdout")
    except Exception as exc:
        failure=scrubber.scrub_text(exc)
    finally:
        for arm,x in contexts.items():cleanup[arm]=x["daemon"].cleanup()
    totals={}
    for arm in ARMS:
        selected=[r for r in rows if r["arm"]==arm]
        totals[arm]={"correct":sum(r["score"]["correct"] for r in selected),"target":sum(r["score"]["target"] for r in selected),
                     "tokens":sum(r["tokens"] for r in selected),"calls":sum(r["physical_calls"] for r in selected),
                     "policy_reads":sum(r["score"]["policy_reads"] for r in selected),
                     "wrong_attempts":sum(r["score"]["wrong_attempts"] for r in selected)}
    complete=failure is None and len(rows)==len(ARMS)*len(CASES) and len({r["run_id"] for r in rows})==len(rows) and len({r["session"] for r in rows})==len(rows)
    result={"complete":complete,"failure":failure,"totals":totals,"rows":rows,"cleanup":cleanup,"gateway":gateway.summary()}
    write_once(out/"summary.json",scrubber.scrub_obj(result)); print(json.dumps({"complete":complete,"failure":failure,"totals":totals},ensure_ascii=False),flush=True)
    return 0 if complete and all(c["remaining_orphans"]==0 for c in cleanup.values()) else 1
