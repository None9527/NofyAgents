#!/usr/bin/env python3
"""One bounded B4.2 campaign, pinned build, no implicit restart or production activation."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
from live_eval import routing_workload
from live_eval.routing_evolution_runner import run_domain, COUNTERS
from live_eval.context_quality_runner import _file_digest
from live_eval.security import SecretScrubber
ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("full_eval_entry",ROOT/"scripts/run-full-agent-eval.py")
entry=importlib.util.module_from_spec(spec);spec.loader.exec_module(entry)

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--state-dir",type=Path,required=True)
    p.add_argument("--nofyd-bin",type=Path,required=True)
    p.add_argument("--nofy-bin",type=Path,required=True)
    a=p.parse_args();os.umask(0o077)
    a.state_dir=a.state_dir.resolve();a.state_dir.mkdir(mode=0o700,parents=True,exist_ok=False)
    cases=[dict(c,spec=routing_workload.eval_case(c)) for c in routing_workload.corpus()]
    assert len(cases)==84 and len({c["id"] for c in cases})==84
    with entry.GatewaySession(a.state_dir,request_limit=600) as gateway:
        initial=gateway.assert_open();assert initial["admitted_attempts"]==0
        specfiles=[ROOT/"scripts/live_eval"/f for f in ("routing_workload.py","verified_evolution.py","routing_evolution_runner.py","campaign_gateway.py","capability_evolution.py","capability_evolution_runner.py")]+[Path(__file__),ROOT/"scripts/run-full-agent-eval.py"]
        out=entry.phase_dir(a.state_dir,"b4.2",{"protocol":"nofy.b4.2/v1","cases":cases,"model":gateway.model,
            "sources":{f.name:_file_digest(f) for f in specfiles},"binary_sha256":{"nofyd":_file_digest(a.nofyd_bin),"nofy":_file_digest(a.nofy_bin)}})
        if entry.run_pilot(a,gateway)!=0:
            entry.write_once(out/"summary.json",{"complete":False,"failure":"real pilot failed","gateway_after":gateway.summary()});return 1
        before=gateway.assert_open();domains=[]
        scrub=SecretScrubber();scrub.register(gateway.token)
        for domain in routing_workload.DOMAINS:
            d=out/domain;d.mkdir(mode=0o700)
            result=run_domain(a,gateway,ROOT,entry.LOCAL_KEY_ENV,domain,[c for c in cases if c["domain"]==domain],d,scrub,entry.write_once)
            domains.append(result);entry.write_once(d/"summary.json",result)
            print(json.dumps({k:v for k,v in result.items() if k not in ("rows","practice")},ensure_ascii=False),flush=True)
            if not result["complete"] or any(v is None or v["remaining_orphans"] for v in result["cleanup"].values()):break
        after=gateway.summary()
        matched=all(sum(d.get("actual_"+k,0) for d in domains)==after[g]-before[g] for k,g in COUNTERS)
        completed=len(domains)==len(routing_workload.DOMAINS) and all(d["complete"] and all(v is not None and not v["remaining_orphans"] for v in d["cleanup"].values()) for d in domains)
        entry.write_once(out/"summary.json",{"complete":completed,"ledger_matches":matched,"domains":[{k:v for k,v in d.items() if k!="rows"} for d in domains],"gateway_before":before,"gateway_after":after})
        return 0 if completed and matched else 1
if __name__=="__main__":raise SystemExit(main())
