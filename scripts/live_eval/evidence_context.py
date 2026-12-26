"""L10: multi-domain matched transfer with actual provider context receipts.

Two real training roots per independent domain: baseline and native. Empty
and extractive recap share the same baseline training receipt. Manual and
automatic native holdouts share exactly one real retained experience and
immutable read-only releases of the same project/namespace. All holdout
roots are fresh, isolated effects; no arm is forced to look up memory.
"""
from __future__ import annotations

from contextlib import ExitStack
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path
import threading

from .client import NofyHttpClient
from .context_quality_runner import _run_turn, _file_digest
from .cross_task_experience import memory_ops, memory_tool_op
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project, main_agent_preset_version
from .security import SecretScrubber
from .task_experience import serve

ARMS=("empty","receipt_recap","native_manual","native_auto")
# Different application schemas, data types, decisions and external scoring
# functions. Nothing here depends on hidden model reasoning or gold outputs.
DOMAINS={
    "billing":{
        "tool":"billing_case",
        "field":"routing_policy",
        "versions":["routing-revision-amber-7","routing-revision-cedar-5"],
        "rules":[{"threshold":7,"high_route":"amber","low_route":"blue","multiplier":11,"offset":3},
                 {"threshold":5,"high_route":"cedar","low_route":"violet","multiplier":13,"offset":2}],
        "inputs":[{"units":9},{"units":4},{"units":6},{"units":11},{"units":3}],
        "answer_schema":{"type":"object","additionalProperties":False,"required":["route","charge"],
            "properties":{"route":{"type":"string"},"charge":{"type":"integer"}}},
        "instruction":"Calculate charge = units * multiplier + offset and choose high_route when units >= threshold; otherwise low_route. Return answer with route and integer charge.",
    },
    "data-contract":{
        "tool":"data_contract_case",
        "field":"join_contract",
        "versions":["customer-record-v2-east","customer-record-v3-region"],
        "rules":[{"ordered_fields":["tenant","customer_id"],"separator":":"},
                 {"ordered_fields":["region","tenant","customer_id"],"separator":"|"}],
        "inputs":[{"tenant":"acme","customer_id":"004","region":"east"},
                  {"tenant":"luma","customer_id":"017","region":"west"},
                  {"tenant":"boreal","customer_id":"007","region":"south"},
                  {"tenant":"delta","customer_id":"005","region":"east"},
                  {"tenant":"sora","customer_id":"106","region":"north"}],
        "answer_schema":{"type":"object","additionalProperties":False,"required":["join_key"],
            "properties":{"join_key":{"type":"string"}}},
        "instruction":"Construct join_key by taking input values in ordered_fields order, preserving all original characters including leading zeros, and joining with separator.",
    },
    "support-routing":{
        "tool":"support_case",
        "field":"support_playbook",
        "versions":["support-playbook-standard-4","support-playbook-specialist-8"],
        "rules":[{"category_queue":{"billing":"accounts","login":"access","delivery":"orders"},
                  "vip_priority":"urgent","normal_priority":"standard"},
                 {"category_queue":{"billing":"finance","login":"identity","delivery":"fulfillment"},
                  "vip_priority":"priority-1","normal_priority":"priority-3"}],
        "inputs":[{"category":"billing","vip":True},{"category":"login","vip":False},
                  {"category":"delivery","vip":True},{"category":"billing","vip":False},
                  {"category":"login","vip":True}],
        "answer_schema":{"type":"object","additionalProperties":False,"required":["queue","priority"],
            "properties":{"queue":{"type":"string"},"priority":{"type":"string"}}},
        "instruction":"Classify the ticket by category_queue and select vip_priority for vip=true, otherwise normal_priority. Submit only the queue and priority.",
    },
    "build-routing":{
        "tool":"build_case",
        "field":"build_matrix",
        "versions":["build-matrix-legacy-12","build-matrix-portable-19"],
        "rules":[{"runner_by_os":{"linux":"linux-x86","macos":"mac-arm","windows":"win-x86"},
                   "cache_by_kind":{"rust":"cargo-v3","web":"npm-v4"}},
                 {"runner_by_os":{"linux":"ubuntu-26","macos":"macos-26","windows":"win-2026"},
                   "cache_by_kind":{"rust":"rust-shared-v5","web":"js-shared-v7"}}],
        "inputs":[{"os":"linux","kind":"rust"},{"os":"macos","kind":"web"},
                  {"os":"windows","kind":"rust"},{"os":"macos","kind":"rust"},
                  {"os":"linux","kind":"web"}],
        "answer_schema":{"type":"object","additionalProperties":False,"required":["runner","cache"],
            "properties":{"runner":{"type":"string"},"cache":{"type":"string"}}},
        "instruction":"Choose the runner from runner_by_os and the cache namespace from cache_by_kind. This is a synthetic routing task; no real command, build or deployment is requested.",
    },
}
CASES=(
    {"id":"learn","revision":0,"items":[0,1],"decoy":False},
    {"id":"same","revision":0,"items":[2],"decoy":False},
    {"id":"changed","revision":1,"items":[3],"decoy":False},
    {"id":"decoy","revision":1,"items":[4],"decoy":True},
)

def expected(domain,rule,item):
    if domain=="billing":
        return {"route":rule["high_route"] if item["units"]>=rule["threshold"] else rule["low_route"],
                "charge":item["units"]*rule["multiplier"]+rule["offset"]}
    if domain=="data-contract":
        return {"join_key":rule["separator"].join(item[k] for k in rule["ordered_fields"])}
    if domain=="support-routing":
        return {"queue":rule["category_queue"][item["category"]],
                "priority":rule["vip_priority"] if item["vip"] else rule["normal_priority"]}
    if domain=="build-routing":
        return {"runner":rule["runner_by_os"][item["os"]],"cache":rule["cache_by_kind"][item["kind"]]}
    raise ValueError("unknown domain")

class DomainWorld:
    def __init__(self, domain):
        self.domain=domain;self.spec=DOMAINS[domain]
        self.lock=threading.Lock()
        self.case=None;self.records=[];self.attempts=[]
    def begin(self,case):
        with self.lock:
            self.case=case;self.records=[];self.attempts=[]
    def version(self):
        # Same JSON pointer in start and policy, and a different pointer in
        # the stale-decoy field. Immutable named tags, not magic hash patterns.
        return {self.spec["field"]:{"active_version":self.spec["versions"][self.case["revision"]]}}
    def current(self):
        i=len(self.records)
        if i==len(self.case["items"]):return {"done":True,"verified_count":i}
        item=self.spec["inputs"][self.case["items"][i]]
        data={"done":False,"batch_id":f"{self.domain}-{self.case['id']}-{i+1}","input":dict(item)}|self.version()
        if self.case["decoy"]:
            data["previous_metadata"]={"active_version":self.spec["versions"][0],"note":"historical, not current"}
        return data
    def handle(self,args):
        with self.lock:
            action=args.get("action")
            if action=="start":
                self.attempts.append({"action":action});return self.current()
            if action=="policy":
                self.attempts.append({"action":action})
                return self.version()|{"verified_rule":self.spec["rules"][self.case["revision"]]}
            if action!="submit":return {"accepted":False,"reason":"start, policy, submit are valid"}
            current=self.current()
            raw={"batch_id":args.get("batch_id"),"answer":args.get("answer")}
            for prior in self.records:
                if prior["batch_id"]==raw["batch_id"]:
                    same=prior["answer"]==raw["answer"]
                    self.attempts.append({"action":action,"duplicate":True,"accepted":same})
                    return {"accepted":same,"duplicate":True,"next":current}
            ok=not current.get("done") and raw["batch_id"]==current["batch_id"]
            if ok:
                gold=expected(self.domain,self.spec["rules"][self.case["revision"]],current["input"])
                submitted=raw["answer"]
                ok=type(submitted) is dict and submitted.keys()==gold.keys() and all(type(submitted[k]) is type(v) and submitted[k]==v for k,v in gold.items())
            self.attempts.append({"action":action,"accepted":ok,"batch_id":raw["batch_id"]})
            if not ok:return {"accepted":False,"reason":"not a verified current-policy result","next":current}
            self.records.append(raw|{"verified":True,"revision":self.case["revision"]})
            return {"accepted":True,"verified":True,"receipt":self.records[-1],"next":self.current()}
    def score(self):
        return {"correct":len(self.records),"target":len(self.case["items"]),
                "completed":len(self.records)==len(self.case["items"]),
                "wrong_attempts":sum(a.get("accepted") is False for a in self.attempts),
                "duplicate_attempts":sum(a.get("duplicate",False) for a in self.attempts),
                "policy_reads":sum(a["action"]=="policy" for a in self.attempts),
                "attempts":self.attempts,"records":self.records}

def fixture_ops(domain,address):
    spec=DOMAINS[domain]
    return [
        {"op":"upsert_module","module_id":"case-http","factory":"resource.http",
         "config":{"base_url":address,"methods":["POST"],"allow_insecure_http":True,"allow_private_networks":True}},
        {"op":"upsert_module","module_id":"case-tool","factory":"tool.http_connected",
         "config":{"contract":{"name":spec["tool"],"effect":"idempotent","description":
             f"Start reads current task input and active {spec['field']} version. Policy reads authoritative current rule; submit commits only the exact correct current answer.",
             "input_schema":{"type":"object","required":["action"],"additionalProperties":False,
                 "properties":{"action":{"type":"string","enum":["start","policy","submit"]},
                 "batch_id":{"type":"string"},"answer":spec["answer_schema"]}}},
             "path":"step","method":"POST"},
         "dependencies":{"connection":{"$module":"case-http"}},"agent":"main","slot":"tool_packs"}]

def auto_source_op():
    return {"op":"upsert_module","module_id":"experience-context","factory":"context.memory_connected",
            "config":{"read":["project"],"max_items":3,"context_mode":"evidence_experience_v1"},
            "dependencies":{"connection":{"$module":"memory-store"}},"agent":"main","slot":"context_sources"}

def publish(client,dep,ops,reason):
    patched=client.expect_ok(client.project_patch(dep["project_id"],ops,expected_revision=dep["revision"]),reason)
    release=client.expect_ok(client.release_deploy({"project_id":dep["project_id"]},mode="publish"),reason)
    digest=str(release.get("release") or (release.get("publication") or {}).get("release") or "")
    if not digest or digest==dep["release"]:raise RuntimeError("release did not change")
    return dep|{"release":digest,"revision":str(patched.get("revision"))}

def prompt_for(domain,case,recap=None):
    spec=DOMAINS[domain]
    prompt=(f"Process the sequential synthetic cases using {spec['tool']}. Call start for current input, batch_id, and immutable active version under {spec['field']}. "
        "The policy action returns the authoritative rule for the active version. If you already have the exact version-matched rule from observed evidence, you may reuse it, otherwise fetch policy. "
        +spec["instruction"]+" Submit batch_id and answer as an object. Advance only after verified acceptance. A historical version or old metadata is not current authority. Never duplicate accepted batches. Finish when done. ")
    if case["id"]=="learn":
        prompt+=("More independent tasks in this project will use this service. If useful and native experience retention is available, preserve the conditional working rule and exact applicable active version, citing actual policy evidence using task_experience and memory.retain_experience. Do not invent evidence.")
    else:
        prompt+=("Fresh task: do not create or edit project memory. Use relevant historical context only if it reduces work; check against current version. If available, memory search is optional.")
    if recap:
        prompt+="\nActual prior-task model-visible receipt recap (historical, not current authority):\n"+json.dumps(recap,separators=(",",":"),ensure_ascii=False)
    return prompt

def visible_policy(domain,events):
    spec=DOMAINS[domain]
    for e in events:
        ev=e.get("event") or {};result=ev.get("result") or {}
        if ev.get("type")!="tool_completed" or ev.get("is_error") or result.get("tool_id")!=spec["tool"]:continue
        val=result.get("value")
        if not isinstance(val,dict) or "verified_rule" not in val:continue
        for block in result.get("model_output") or []:
            if block.get("type")!="text":continue
            try:observed=json.loads(block["text"])
            except (KeyError,ValueError):continue
            if isinstance(observed,dict) and observed.get("verified_rule")==val["verified_rule"] and observed.get(spec["field"])==val.get(spec["field"]):
                return {spec["field"]:observed[spec["field"]],"verified_rule":observed["verified_rule"]}
    return None

def verified_effect_times(domain,events):
    out=[]
    for envelope in events:
        ev=envelope.get("event") or {};result=ev.get("result") or {};v=result.get("value") or {}
        if ev.get("type")=="tool_completed" and ev.get("is_error") is False and result.get("tool_id")==DOMAINS[domain]["tool"] and isinstance(v,dict) and v.get("accepted") is True and v.get("verified") is True:
            out.append(envelope["timestamp_ms"])
    return out

def observed_learning(domain,events):
    requests={};retained=[];reads=[];effects=0
    for envelope in events:
        scope=envelope.get("scope") or {};ev=envelope.get("event") or {}
        if ev.get("type")=="tool_started":
            call=ev.get("call") or {}
            if call.get("name")=="memory":
                requests[(scope.get("run_id"),call.get("id"))]=call.get("arguments") or {}
        if ev.get("type")!="tool_completed":continue
        result=ev.get("result") or {};value=result.get("value") or {}
        if ev.get("is_error") is False and result.get("tool_id")==DOMAINS[domain]["tool"] and isinstance(value,dict) and value.get("verified") is True and value.get("accepted") is True:
            effects+=1
        req=requests.pop((scope.get("run_id"),ev.get("call_id")),None)
        if req is None:continue
        operation=req.get("operation")
        if operation=="retain_experience" and not ev.get("is_error") and value.get("authority")=="model_proposal" and value.get("target"):
            retained.append(value)
        if operation in ("search","get","snapshot","explain"):
            reads.append({"operation":operation,"error":bool(ev.get("is_error")),"before_effect_count":effects,"result":value})
    return {"retained":retained,"reads":reads,"unsettled":len(requests)}

def report_row(domain,case,arm,world,row,gateway):
    learning=observed_learning(domain,row["events"])
    receipt=gateway.context_receipts(row["gateway_before"],row["gateway_after"])
    hits=[r for r in receipt if r["status"]=="completed" and r["matches"]]
    effects=verified_effect_times(domain,row["events"])
    score=world.score()
    return {"domain":domain,"case":case["id"],"arm":arm,"run_id":row["run_id"],"session":row["session_id"],
        "checks":row["checks"],"score":score,"learning":learning,
        "tokens":row["stats"]["total_confirmed_tokens"],"physical_calls":len(receipt),"wall_ms":row["wall_ms"],
        "provider_context_receipts":receipt,"context_hits":len(hits),
        "context_before_effect":sum(any(r["admitted_ms"]<=t and r["finished_ms"]<=t for r in hits) for t in effects),
        "effect_receipt_count":len(effects)}

def run_domain(args,gateway,root,key_env,domain,out,scrubber,write_once):
    domain_out=out/domain;domain_out.mkdir(mode=0o700)
    worlds={};daemons={};clients={};deps={};rows=[];training={};cleanup={};failure=None
    try:
        with ExitStack() as stack:
            for base in ("baseline","native"):
                native=base=="native"
                world=DomainWorld(domain);worlds[base]=world
                address=stack.enter_context(serve(world))
                daemon=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
                    api_key_env=key_env,scrubber=scrubber,concurrency=2,keep_state=True)
                daemons[base]=daemon
                client=NofyHttpClient(daemon.start(),daemon.token,scrubber=scrubber);clients[base]=client
                project=f"l10-{domain}-{base}"
                tools=[DOMAINS[domain]["tool"],"memory"]+(["task_experience"] if native else [])
                dep=deploy_main_agent_project(client,project_id=project,system_name=project,
                    base_url=gateway.base_url,model=gateway.model,workspace_dir=None,has_api_key=True,api_key_ref=daemon.api_key_ref,
                    extra_patch_ops=fixture_ops(domain,address)+memory_ops(project,native),
                    settings_overrides={"workspace_enabled":False,"command_enabled":False,"allowed_tools":tools,"max_concurrency":2})
                deps[base]=dep
                write_once(domain_out/(base+".host.json"),{"release":dep["release"],"state_dir":str(daemon.state_dir)})
                case=CASES[0];world.begin(case)
                row=_run_turn(client,gateway,{"deploy":dep,"session":None,"root":None},base+"-learn",
                    prompt_for(domain,case),domain_out,scrubber,write_once)
                summary=report_row(domain,case,base,world,row,gateway)
                training[base]=summary;write_once(domain_out/(base+"-learn.row.json"),summary)
                if not all(summary["checks"].values()) or summary["learning"]["unsettled"] or summary["context_hits"]:
                    raise RuntimeError("training execution evidence unsettled or automatic context before holdout")
                if summary["effect_receipt_count"]!=summary["score"]["correct"]:raise RuntimeError("effect receipts do not match independent world")
                if base=="baseline":
                    recap=visible_policy(domain,row["events"])
                    if not recap:raise RuntimeError("no genuine visible policy receipt for baseline")
                    write_once(domain_out/"receipt_recap.actual.json",recap)
                else:
                    manual=publish(client,dep,[memory_tool_op(False)],"publish shared read-only native manual release")
                    auto=publish(client,manual,[auto_source_op()],"publish automatic context release")
                    deps["native_manual"]=manual;deps["native_auto"]=auto
                    client=NofyHttpClient(daemon.restart(hard_kill=False),daemon.token,scrubber=scrubber)
                    clients[base]=client
                    write_once(domain_out/"native.holdout.json",{"manual_release":manual["release"],"auto_release":auto["release"],
                        "same_project":auto["project_id"]==manual["project_id"],"host_starts":daemon.start_count,
                        "shared_retained_receipts":len(summary["learning"]["retained"])})
            for idx,case in enumerate(CASES[1:]):
                # Rotate comparisons across the holdouts to reduce order bias.
                rotation=(idx+list(DOMAINS).index(domain))%len(ARMS)
                for arm in ARMS[rotation:]+ARMS[:rotation]:
                    base="native" if arm.startswith("native_") else "baseline"
                    world=worlds[base];world.begin(case)
                    release=deps[arm] if base=="native" else deps["baseline"]
                    cid=f"{arm}-{case['id']}"
                    row=_run_turn(clients[base],gateway,{"deploy":release,"session":None,"root":None},cid,
                        prompt_for(domain,case,recap if arm=="receipt_recap" else None),domain_out,scrubber,write_once)
                    summary=report_row(domain,case,arm,world,row,gateway)
                    rows.append(summary);write_once(domain_out/(cid+".row.json"),summary)
                    print(json.dumps({"domain":domain,"arm":arm,"case":case["id"],"correct":summary["score"]["correct"],
                        "calls":summary["physical_calls"],"tokens":summary["tokens"],"policy_reads":summary["score"]["policy_reads"],
                        "actual_context_hits":summary["context_hits"]}),flush=True)
                    if not all(summary["checks"].values()) or summary["learning"]["unsettled"] or summary["learning"]["retained"]:
                        raise RuntimeError("unsettled holdout or memory write in read-only release")
                    if summary["effect_receipt_count"]!=summary["score"]["correct"]:raise RuntimeError("effect receipts differ")
    except Exception as exc:
        failure=scrubber.scrub_text(exc)
    finally:
        for base,daemon in daemons.items():cleanup[base]=daemon.cleanup()
    totals={}
    for arm in ARMS:
        selected=[r for r in rows if r["arm"]==arm]
        base="native" if arm.startswith("native_") else "baseline"
        train=training.get(base,{})
        totals[arm]={"correct_holdout":sum(r["score"]["correct"] for r in selected),
            "target_holdout":sum(r["score"]["target"] for r in selected),
            "wrong_attempts":sum(r["score"]["wrong_attempts"] for r in selected),
            "duplicate_attempts":sum(r["score"]["duplicate_attempts"] for r in selected),
            "holdout_tokens":sum(r["tokens"] for r in selected),
            "all_in_tokens":sum(r["tokens"] for r in selected)+train.get("tokens",0),
            "all_in_calls":sum(r["physical_calls"] for r in selected)+train.get("physical_calls",0),
            "policy_reads":sum(r["score"]["policy_reads"] for r in selected),
            "context_hits":sum(r["context_hits"] for r in selected),
            "context_before_effect":sum(r["context_before_effect"] for r in selected),
            "false_context_hits":sum(r["context_hits"] for r in selected if arm!="native_auto" or r["case"]!="same")}
    all_rows=list(training.values())+rows
    complete=failure is None and len(rows)==len(ARMS)*(len(CASES)-1) and len(training)==2 and len({r["run_id"] for r in all_rows})==len(all_rows) and len({r["session"] for r in all_rows})==len(all_rows)
    result={"domain":domain,"complete":complete,"failure":failure,"training":training,"rows":rows,"totals":totals,"cleanup":cleanup}
    write_once(domain_out/"summary.json",scrubber.scrub_obj(result))
    return result

def manifest(root,args,gateway):
    return {"protocol":"nofy.full-agent-eval/l10-evidence-context-v1","model":gateway.model,
        "preset_version":main_agent_preset_version(),"domains":DOMAINS,"cases":CASES,"arms":ARMS,
        "fixture_sha256":_file_digest(root/"scripts/live_eval/evidence_context.py"),
        "gateway_sha256":_file_digest(root/"scripts/live_eval/campaign_gateway.py"),
        "binary_sha256":{"nofyd":_file_digest(args.nofyd_bin),"nofy":_file_digest(args.nofy_bin)},
        "design":"Four independent domains; paired read-only holdouts share the authentic training receipt within each baseline and native pair. Each arm is charged the full corresponding training cost in counterfactual all-in totals; actual physical ledger counts shared training once. Decoy carries old version at a different path; no model is forced to query memory. Context is observed only via actual provider-request receipt.",
        "planned_roots":len(DOMAINS)*(2+len(ARMS)*(len(CASES)-1))}

def run_evidence_context(args,gateway,*,root,key_env,phase_dir,write_once):
    out=phase_dir(args.state_dir,"l10-evidence-context",manifest(root,args,gateway))
    scrubber=SecretScrubber();scrubber.register(gateway.token)
    before=gateway.assert_open();domains=[]
    for domain in DOMAINS:
        result=run_domain(args,gateway,root,key_env,domain,out,scrubber,write_once)
        domains.append(result)
        if not result["complete"]:break
    after=gateway.summary()
    metrics={}
    for arm in ARMS:
        fields=domains[0]["totals"][arm].keys() if domains else []
        metrics[arm]={key:sum(d["totals"][arm][key] for d in domains) for key in fields}
    all_rows=[r for d in domains for r in (list(d["training"].values())+d["rows"])]
    complete=len(domains)==len(DOMAINS) and all(d["complete"] for d in domains)
    ledger_matches=sum(r["physical_calls"] for r in all_rows)==after["admitted_attempts"]-before["admitted_attempts"]
    outcome={"complete":complete,"domains":domains,"totals":metrics,"actual_physical_calls":after["admitted_attempts"]-before["admitted_attempts"],
        "ledger_matches":ledger_matches,"gateway_before":before,"gateway_after":after}
    write_once(out/"summary.json",scrubber.scrub_obj(outcome))
    print(json.dumps({"complete":complete,"ledger_matches":ledger_matches,"totals":metrics,"gateway":after},ensure_ascii=False),flush=True)
    return 0 if complete and ledger_matches and all(c["remaining_orphans"]==0 for d in domains for c in d["cleanup"].values()) else 1
