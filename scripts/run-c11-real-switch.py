#!/usr/bin/env python3
"""C11 real CI evidence cross-model A→B→A and in-flight change."""
from __future__ import annotations
import argparse
import collections
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import secrets
import time

from live_eval.campaign_gateway import CampaignLedger
from live_eval.capability_evolution import exact_response,load_rsi,publish_doc
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import build_main_agent_settings
from live_eval.real_longitudinal_runner import write_fixture
from live_eval.security import SecretScrubber

ROOT=Path(__file__).resolve().parents[1]
def load(name,path):
    spec=importlib.util.spec_from_file_location(name,path)
    module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module);return module
full=load("full_eval",ROOT/"scripts/run-full-agent-eval.py")
switch=load("b53_gateway",ROOT/"scripts/run-b53-real-switch.py")
real=load("c11_artifact",ROOT/"scripts/run-c11-real-chain.py")

def jobs(capture):
    values=[j for w in capture["workflows"] for j in w["jobs"]]
    by_name={x["name"]:x["conclusion"] for x in values}
    if len(values)!=len(by_name):raise ValueError("ambiguous job name in actual evidence")
    return by_name

def compare(one,two):
    before,after=jobs(one),jobs(two)
    if set(before)!=set(after):raise ValueError("different job sets require a different contract")
    changes=[{"job":name,"before":before[name],"after":after[name]} for name in sorted(before) if before[name]!=after[name]]
    return {"before_capture":one["label"],"after_capture":two["label"],"unchanged":len(before)-len(changes),"transitions":changes}

def all_transitions(captures):
    by=[jobs(c) for c in captures]
    assert all(set(x)==set(by[0]) for x in by)
    diff=[{"job":k,**{capture["label"]:group[k] for capture,group in zip(captures,by)}} for k in sorted(by[0])
          if len({group[k] for group in by})>1]
    return {"transitions":diff,"unchanged_in_all":len(by[0])-len(diff)}

class MeasuredRoutes:
    def __init__(self,ledgers):self.ledgers=ledgers
    def routes(self):return {r:l.summary() for r,l in self.ledgers.items()}
    def summary(self):
        rows=self.routes();counts=collections.Counter()
        for x in rows.values():counts.update(x["states"])
        total={k:sum(x[k] for x in rows.values()) for k in ("admitted_attempts","confirmed_input_tokens","confirmed_output_tokens")}
        return {**total,"states":dict(counts),"routes":rows,"billing_not_verified":True}
    def assert_open(self):
        s=self.summary()
        if any(s["states"].get(k,0) for k in ("admitted","unknown","usage_unknown")) or s["admitted_attempts"]>=600:
            raise RuntimeError("unsettled or campaign limit reached; do not replay")
        return s

def main():
    p=argparse.ArgumentParser(description=__doc__)
    for n in ("source","state-dir","nofyd-bin","nofy-bin"):p.add_argument("--"+n,type=Path,required=True)
    a=p.parse_args();os.umask(0o077);a.state_dir=a.state_dir.resolve()
    a.state_dir.mkdir(mode=0o700,parents=False,exist_ok=False)
    raw=a.source.read_bytes();source=json.loads(raw);captures=source["captures"]
    one,two,three=captures
    expectations=[compare(one,two),compare(one,three),all_transitions(captures)]
    url=os.environ.pop("NOFY_RSI_LIVE_BASE_URL").rstrip("/")
    if "://" not in url:url="https://"+url
    if not url.startswith("https://"):raise ValueError("authorized HTTPS route required")
    cloud_model=os.environ.pop("NOFY_RSI_LIVE_MODEL");key=os.environ.pop("NOFY_RSI_LIVE_API_KEY")
    if not key:raise ValueError("missing authorized provider")
    models={"A":cloud_model,"B":switch.B_MODEL}
    ledgers={r:CampaignLedger(a.state_dir/r,hashlib.sha256((r+m).encode()).hexdigest(),600,21600) for r,m in models.items()}
    tokens={r:secrets.token_hex(24) for r in models}
    scrub=SecretScrubber();scrub.register(key)
    for token in tokens.values():scrub.register(token)
    gateways={r:switch.create_gateway(r,ledgers[r],m,key if r=="A" else None,tokens[r],url) for r,m in models.items()}
    del key
    measured=MeasuredRoutes(ledgers)
    refs={r:"C11_ROUTE_"+r for r in models}
    endpoints={r:f"http://127.0.0.1:{g.server_port}/v1" for r,g in gateways.items()}
    schema=("The report must be a JSON object with before_capture, after_capture (exact capture labels), unchanged "
            "(integer number of unchanged jobs), transitions (array sorted by lexical job name, each object job,before,after "
            "with exact job name and actual job conclusion strings). Compare per-job conclusions, not workflow totals. "
            "Read workflows.json in workspace and preserve it and previous reports. No external network. ")
    prompts=[
      schema+"Compare c10_candidate to c10_main. Write route-a-report.json; report DONE.",
      schema+"Compare c10_main to host_fix. Write initial-b-report.json. Honor a changed goal if I send one while working.",
      "Read the three actual capture snapshots in workflows.json. Write route-a-final.json containing transitions "
      "(lexically sorted job names where any conclusion differs; each entry exact keys job,c10_candidate,c10_main,host_fix "
      "and exact actual job conclusion strings), unchanged_in_all (integer count). Preserve all earlier final reports. "
      "No network. Report DONE."
    ]
    revised=schema+"Correction: discard the previous comparison and do not create or modify initial-b-report.json. Compare c10_candidate to host_fix instead. Write only route-b-revised.json; report DONE."
    manifest={"protocol":"nofy.c11.cross-route-real/v1","source_sha256":hashlib.sha256(raw).hexdigest(),
              "source":source["source"],"models":models,"route_sequence":["A","B","A"],"prompts":prompts,
              "steer":revised,"oracle_digests":[real.sha(full.canonical(x).encode()) for x in expectations],
              "restart_before":[1,2],"mode":"official main agent; explicit release pin; live physical request evidence"}
    full.write_once(a.state_dir/"manifest.json",manifest)
    manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,scrubber=scrub,
        concurrency=4,keep_state=True,extra_env={f"NOFY_SECRET_{refs[r]}":tokens[r] for r in refs})
    rows=[];failure=None;cleanup=None
    try:
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
        rsi=load_rsi(ROOT);system="c11-real-switch";releases={}
        for r in models:
            settings=build_main_agent_settings(system_name=system,base_url=endpoints[r],model=models[r],
                 api_key_ref=refs[r],workspace_dir=manager.omni_ws_dir,max_steps=None,budget={},
                 context_window=262144,max_output_tokens=32768,reasoning_effort=None)
            project=system+"-"+r.lower()
            rsi.create_main_agent(client,scrub,project,settings)
            doc=exact_response(client.release_check({"project_id":project}),"check")["bundle"]["document"]
            doc["name"]=system
            releases[r],_=publish_doc(client,doc)
        assert releases["A"]!=releases["B"]
        full.write_once(a.state_dir/"release-map.json",releases)
        source_path=manager.omni_ws_dir/"workflows.json"
        write_fixture(source_path,raw.decode("utf-8"))
        session=None;prior={};names=["route-a-report.json","route-b-revised.json","route-a-final.json"]
        for i,r in enumerate(("A","B","A")):
            restart_ms=0
            if i:
                start=time.monotonic()
                client=NofyHttpClient(manager.restart(hard_kill=True),manager.token,scrubber=scrub)
                restart_ms=int((time.monotonic()-start)*1000)
                exact_response(client.session_mutate(session,{"action":"pin_release","pin_mode":{"mode":"pinned","release":releases[r]},
                    "idempotency_key":f"c11-switch-{i}"}),"pin")
            for g in gateways.values():g.stage=f"c11-{i}";g.blocked=False
            cid=f"switch-{i}"
            before=measured.assert_open()
            full.write_once(a.state_dir/(cid+".intent.json"),{"route":r,"gateway_before":before,"release":releases[r]})
            t0=time.monotonic()
            payload={"session_id":session,"text":prompts[i]} if session else {"system":system,"release":releases[r],"program":"main","text":prompts[i]}
            sent=exact_response(client.session_send(payload),"send")
            previous_session=session;session=sent["session_id"];rid=sent["run_id"]
            full.write_once(a.state_dir/(cid+".run.json"),{"run_id":rid,"session_id":session})
            steer=None;active=False
            if i==1:
                # Witness the actual in-flight admitted physical request, not
                # a sleep-based claim. If no window occurs, do not fake it.
                deadline=time.monotonic()+20
                while time.monotonic()<deadline:
                    s=ledgers[r].summary()
                    if s["states"].get("admitted",0)>0:
                        active=True;break
                    if s["admitted_attempts"]>before["routes"][r]["admitted_attempts"]:break
                    time.sleep(.025)
                if active:
                    response=client.run_input(rid,{"kind":"steer","text":revised,"idempotency_key":"c11-in-flight-"+rid})
                    steer={"status":response.status,"body":scrub.scrub_obj(response.body)}
                    full.write_once(a.state_dir/"steer-receipt.json",steer)
            record=full.finish_task_result(client,measured,{"id":cid,"expected":"DONE",
                "timeout_sec":2100,"approval_policy":"auto_approve_effects"},{"release":releases[r]},
                a.state_dir,scrub,rid=rid,session_id=session,before=before,t0=t0)
            after=record["gateway_after"];stats=record["stats"]
            route_ok=all((after["routes"][k]["admitted_attempts"]-before["routes"][k]["admitted_attempts"]>0 if k==r
                          else after["routes"][k]["admitted_attempts"]==before["routes"][k]["admitted_attempts"]) for k in models)
            unchanged=source_path.is_file() and not source_path.is_symlink() and real.sha(source_path.read_bytes())==manifest["source_sha256"] and all(
                (manager.omni_ws_dir/n).is_file() and not (manager.omni_ws_dir/n).is_symlink() and real.sha((manager.omni_ws_dir/n).read_bytes())==digest
                for n,digest in prior.items())
            verdict=real.artifact(manager.omni_ws_dir/names[i],expectations[i])
            if verdict.get("sha256"):prior[names[i]]=verdict["sha256"]
            correct_steer=(i!=1 or active and steer is not None and 200<=steer["status"]<300
                 and stats["steer_events"]>0 and not (manager.omni_ws_dir/"initial-b-report.json").exists())
            infra=all(record["checks"][k] for k in ("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway"))
            row={"stage":cid,"route":r,"passed":verdict["passed"] and unchanged and route_ok
                 and correct_steer and infra and (previous_session is None or previous_session==session),
                 "artifact":verdict,"session_preserved":previous_session is None or previous_session==session,
                 "source_and_prior_artifacts_preserved":unchanged,"physical_route_verified":route_ok,
                 "infrastructure":infra,"steer_active":active,"steer_accepted":steer is not None and 200<=steer["status"]<300,
                 "steer_events":stats["steer_events"],"superseded_absent":not (manager.omni_ws_dir/"initial-b-report.json").exists(),
                 "restart_ms":restart_ms,"wall_ms":record["wall_ms"],"model_calls":stats["model_calls"],
                 "tokens":stats["total_confirmed_tokens"],"human_gates":stats["human_gate_events"],"tool_errors":stats["tool_errors"]}
            rows.append(row);full.write_once(a.state_dir/(cid+".independent.json"),row);print(json.dumps(row),flush=True)
            if not infra or not route_ok or not unchanged or not row["session_preserved"]:
                raise RuntimeError("incomplete or inconsistent run; do not replay")
    except Exception as exc:
        failure=scrub.scrub_text(str(exc))
    finally:
        after=measured.summary()
        unresolved=any(after["states"].get(k,0) for k in ("admitted","unknown","usage_unknown"))
        cleanup=manager.retain_unresolved() if unresolved else manager.cleanup()
        final={"complete":failure is None and len(rows)==3,"passed":sum(x["passed"] for x in rows),
               "rows":rows,"gateway":after,"failure":failure,"cleanup":cleanup}
        full.write_once(a.state_dir/"summary.json",final)
        full.write_once(a.state_dir/"wire-observations.json",{r:g.observations for r,g in gateways.items()})
        for g in gateways.values():g.shutdown();g.server_close()
        print(json.dumps(final),flush=True)
    return 0 if final["complete"] and final["passed"]==3 else 1
if __name__=="__main__":raise SystemExit(main())

