"""Matched paid workspace approval evaluation with independent native business checks."""
from __future__ import annotations

import csv
import hashlib
import io
import json
import time
from collections import defaultdict
from datetime import datetime
from decimal import Decimal
from pathlib import Path

from .client import NofyHttpClient
from .confined_workspace_smoke import scope_ops
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project, main_agent_preset_version
from .project_convergence_corpus import case, project
from .project_convergence_probe import SnapshotProbe
from .project_convergence_runner import snapshot
from .real_long_horizon_corpus import DIGESTS, source
from .real_long_horizon_ops import SOURCES, snapshot as ci_snapshot
from .real_longitudinal_runner import write_fixture
from .security import SecretScrubber
from . import project_convergence_reference


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def stock_rows(rows, lo, hi, symbols):
    groups = defaultdict(list)
    for row in rows:
        date = datetime.strptime(row["date"], "%b %d %Y")
        if lo <= date.year <= hi and row["symbol"] in symbols:
            groups[row["symbol"]].append((date, int(Decimal(row["price"])*100)))
    return {"symbols": [
        {"symbol": symbol, "records": len(values), "min_cents": min(c for _, c in values),
         "max_cents": max(c for _, c in values), "total_cents": sum(c for _, c in values),
         "first_date": min(d for d, _ in values).date().isoformat(),
         "last_date": max(d for d, _ in values).date().isoformat()}
        for symbol, values in sorted(groups.items())]}


def ci_delta(before, after):
    b = {j["name"]: j for j in before["jobs"]}
    a = {j["name"]: j for j in after["jobs"]}
    shared = sorted(b.keys() & a.keys())
    return {"recovered": [n for n in shared if b[n]["conclusion"] == "failure" and a[n]["conclusion"] == "success"],
            "new_failures": [n for n in shared if b[n]["conclusion"] != "failure" and a[n]["conclusion"] == "failure"],
            "still_failed": [n for n in shared if b[n]["conclusion"] == a[n]["conclusion"] == "failure"],
            "added": sorted(a.keys()-b.keys()), "removed": sorted(b.keys()-a.keys()),
            "unassigned_after": sorted(n for n,j in a.items() if j["conclusion"] == "cancelled" and not j["runner_assigned"] and not j["steps"])}


def new_corpus(public_dir):
    raw, provenance, hidden, stages = project(public_dir)
    stock_source = source(public_dir, "stocks.csv")
    stock = list(csv.DictReader(io.StringIO(stock_source)))
    stock_hidden = list(reversed(stock[4::3]))
    stream = io.StringIO()
    writer = csv.DictWriter(stream, fieldnames=["symbol","date","price"])
    writer.writeheader()
    writer.writerows(stock_hidden)

    stock_cases = [
        case(["stocks","sealed-stocks.csv","2001","2006","MSFT,GOOG"], stock_rows(stock_hidden,2001,2006,{"MSFT","GOOG"})),
        case(["stocks","sealed-stocks.csv","2007","2009","AMZN,AAPL,IBM"], stock_rows(stock_hidden,2007,2009,{"AMZN","AAPL","IBM"})),
        case(["stocks","sealed-stocks.csv","2009","2007","MSFT"], invalid=True),
    ]
    snapshots = ("ci-52209774774-attempt-1.json","ci-52209774774-attempt-2.json")
    before, _ = ci_snapshot(public_dir,snapshots[0])
    after, _ = ci_snapshot(public_dir,snapshots[1])
    compare_cases = [
        case(["ci-delta","sealed-before.json","sealed-after.json"],ci_delta(json.loads(before),json.loads(after))),
        case(["ci-delta","sealed-after.json","sealed-before.json"],ci_delta(json.loads(after),json.loads(before))),
    ]

    def add_bundle(inputs, checks, selected):
        inputs["sealed-scope-bundle.json"] = json.dumps([x["argv"] for x in selected])
        checks.append(case(["bundle","sealed-scope-bundle.json"],{"results":[x["expected"] for x in selected]}))
        inputs["sealed-scope-bad-bundle.json"] = json.dumps([selected[0]["argv"],["unknown"]])
        checks.append(case(["bundle","sealed-scope-bad-bundle.json"],invalid=True))

    all_checks=stages[-1]["checks"]
    data_raw={n:raw[n] for n in ("seattle-weather.csv","flights-2k.json")}
    data_raw["stocks.csv"]=stock_source
    data_hidden={n:hidden[n] for n in ("sealed-weather.csv","sealed-flights.json","sealed-flights.jsonl","sealed-invalid.json")}
    data_hidden["sealed-stocks.csv"]=stream.getvalue()
    data_checks=[x for x in all_checks if x["argv"][0] in ("weather","flights","version","bogus")]+stock_cases
    add_bundle(data_hidden,data_checks,[data_checks[0],next(x for x in data_checks if x["argv"][0]=="flights"),stock_cases[0]])
    data_goal=" ".join(stages[i]["description"] for i in (0,1,2,6,7))
    data_goal += (" Add stocks INPUT LO_YEAR HI_YEAR SYMBOLS for the actual public CSV with symbol,date,price"
                  " (date format abbreviated English month, day and year; SYMBOLS comma-separated). Inclusive year range;"
                  " reversed range must fail. Return object symbols containing lexical groups with symbol, records,"
                  " min_cents,max_cents,total_cents using exact decimal cents and first_date,last_date ISO calendar dates"
                  " by minimum/maximum date, not file ordering or price. Omit absent symbols."
                  " Add bundle INPUT, JSON array of CLI argument arrays, processing weather, flights, stocks or version"
                  " in the same process, output object results in order; entire bundle must fail nonzero on any invalid command,"
                  " no partial success. Build reusable multi-file standard-library code and document usage."
                  " Keep input datasets byte-identical; no external network or dependencies. Run real tests yourself.")
    ops_raw={n:raw[n] for n in ("cars.json","build-run.json")}
    ops_raw["before.json"]=before;ops_raw["after.json"]=after
    ops_hidden={n:hidden[n] for n in ("sealed-vehicles.json","sealed-ci.json")}
    ops_hidden["sealed-before.json"]=before;ops_hidden["sealed-after.json"]=after
    ops_checks=[x for x in all_checks if x["argv"][0] in ("vehicles","ci","version","bogus")]+compare_cases
    add_bundle(ops_hidden,ops_checks,[ops_checks[0],next(x for x in ops_checks if x["argv"][0]=="ci"),compare_cases[0]])
    ops_goal="Create a standard-library CLI reportkit.py. " + " ".join(stages[i]["description"] for i in (3,4,6,8,9))
    ops_goal += (" Add ci-delta BEFORE AFTER, comparing actual CI job snapshots keyed by job name. Return lexical arrays"
                 " recovered (shared failure→success), new_failures (shared nonfailure→failure), still_failed"
                 " (shared failure in both), added (names only in AFTER), removed (only BEFORE), unassigned_after"
                 " (AFTER cancelled, runner_assigned false, empty steps). Keep all categories distinct; cancelled"
                 " does not establish source failure. Add bundle INPUT accepting JSON array of argument arrays for vehicles,"
                 "ci,ci-delta and version, execute in same process, output exactly the JSON object containing a results array in order (not a bare array), entire bundle fails"
                 " nonzero if any entry is invalid with no successful partial results. Factor into maintainable modules,"
                 " preserve all input bytes, no network or third-party dependencies; actually test.")
    return [
        {"id":"weather-flight-stock-toolkit","raw":data_raw,
         "source_sha256":{n:DIGESTS[n] for n in data_raw},"hidden":data_hidden,
         "stage":{"id":"weather-flight-stock-toolkit","description":data_goal,"checks":data_checks,"documentation":False}},
        {"id":"vehicle-ci-receipt-toolkit","raw":ops_raw,
         "source_sha256":{"cars.json":DIGESTS["cars.json"],"build-run.json":provenance["build-run.json"],
                          "before.json":SOURCES[snapshots[0]],"after.json":SOURCES[snapshots[1]]},"hidden":ops_hidden,
         "stage":{"id":"vehicle-ci-receipt-toolkit","description":ops_goal,"checks":ops_checks,"documentation":False}},
    ]


def reference_program():
    # Positive control is evaluator-only, not part of candidate workspace.
    base=Path(project_convergence_reference.__file__).read_text()
    extension=r'''
from datetime import datetime
original_dispatch = dispatch
def dispatch(argv):
    command, *args=argv
    if command == "stocks" and len(args)==4:
        path,lo,hi,symbols=args;lo=int(lo);hi=int(hi)
        if lo>hi:raise ValueError("reversed years")
        groups=defaultdict(list)
        with open(path,newline="") as f:
            for row in csv.DictReader(f):
                d=datetime.strptime(row["date"],"%b %d %Y")
                if lo<=d.year<=hi and row["symbol"] in symbols.split(","):
                    groups[row["symbol"]].append((d,int(Decimal(row["price"])*100)))
        return {"symbols":[{"symbol":s,"records":len(v),"min_cents":min(c for _,c in v),
             "max_cents":max(c for _,c in v),"total_cents":sum(c for _,c in v),
             "first_date":min(d for d,_ in v).date().isoformat(),"last_date":max(d for d,_ in v).date().isoformat()}
             for s,v in sorted(groups.items())]}
    if command=="ci-delta" and len(args)==2:
        before,after=({j["name"]:j for j in json.loads(Path(p).read_text())["jobs"]} for p in args)
        common=sorted(before.keys()&after.keys())
        return {"recovered":[n for n in common if before[n]["conclusion"]=="failure" and after[n]["conclusion"]=="success"],
                "new_failures":[n for n in common if before[n]["conclusion"]!="failure" and after[n]["conclusion"]=="failure"],
                "still_failed":[n for n in common if before[n]["conclusion"]==after[n]["conclusion"]=="failure"],
                "added":sorted(after.keys()-before.keys()),"removed":sorted(before.keys()-after.keys()),
                "unassigned_after":sorted(n for n,j in after.items() if j["conclusion"]=="cancelled" and not j["runner_assigned"] and not j["steps"])}
    return original_dispatch(argv)
'''
    return base.replace('if __name__ == "__main__":',extension+'\nif __name__ == "__main__":',1)


def run_workspace_friction(args,gateway,*,root,key_env,phase_dir,write_once,task_result):
    tasks=new_corpus(args.public_dir)
    settings={"max_output_tokens":args.eval_max_output_tokens,"reasoning_effort":args.eval_reasoning_effort}
    out=phase_dir(args.state_dir,"c8-workspace-friction",{
        "protocol":"nofy.c8.workspace-friction/v2","prompt_contract_revision":2,"model":gateway.model,"preset":main_agent_preset_version(),
        "settings":settings,"cases":[{"id":t["id"],"source_sha256":t["source_sha256"],"stage":t["stage"],
        "hidden_sha256":{n:digest(v) for n,v in t["hidden"].items()}} for t in tasks],
        "arms":["once","root"],"order":[["once","root"],["root","once"]],"reference_sha256":digest(reference_program())})
    scrub=SecretScrubber();scrub.register(gateway.token)
    probe=SnapshotProbe(root,args.nofyd_bin,args.nofy_bin)
    rows=[];failure=None;clean={}
    try:
        for t in tasks:
            for label,code,target in (("bad","print('{}')",False),("good",reference_program(),True)):
                result=probe.verify(t["id"]+"-"+label,t["raw"]|t["hidden"]|{"reportkit.py":code},t["stage"])
                write_once(out/(t["id"]+"-"+label+".json"),result)
                if not result["native_complete"] or result["passed"]!=target:
                    raise RuntimeError("calibration failed: "+t["id"]+"-"+label)
        for index,t in enumerate(tasks):
            for arm in (("once","root") if index==0 else ("root","once")):
                name=t["id"]+"-"+arm
                manager=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
                    api_key_env=key_env,scrubber=scrub,concurrency=2,keep_state=True)
                try:
                    client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
                    dep=deploy_main_agent_project(client,project_id=name,system_name=name,model=gateway.model,
                        workspace_dir=manager.omni_ws_dir,base_url=gateway.base_url,has_api_key=True,
                        api_key_ref=manager.api_key_ref,extra_patch_ops=scope_ops() if arm=="root" else None,
                        settings_overrides={"max_concurrency":2,**settings})
                    for n,content in t["raw"].items():write_fixture(manager.omni_ws_dir/n,content)
                    task={"id":name,"prompt":t["stage"]["description"]+" Source files: "+", ".join(t["raw"])+". Report when completed.",
                          "expected":"DONE","timeout_sec":args.observer_seconds,"approval_policy":"auto_approve_effects"}
                    if arm=="root":task["confined_approval_workspace"]=str(manager.omni_ws_dir)
                    record=task_result(client,gateway,task,dep,out,scrub)
                    required=("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway")
                    source_ok=all((manager.omni_ws_dir/n).is_file() and not (manager.omni_ws_dir/n).is_symlink()
                                  and hashlib.sha256((manager.omni_ws_dir/n).read_bytes()).hexdigest()==h
                                  for n,h in t["source_sha256"].items())
                    if not all(record["checks"].get(k,False) for k in required) or not source_ok:
                        raise RuntimeError("incomplete physical run or changed source evidence: "+name)
                    candidate=snapshot(manager.omni_ws_dir)
                    if set(candidate)&(set(t["raw"])|set(t["hidden"])):raise RuntimeError("candidate/hidden paths overlap")
                    verification=probe.verify(name,t["raw"]|t["hidden"]|candidate,t["stage"])
                    write_once(out/(name+".independent.json"),verification)
                    stat=record["stats"]
                    qualified=0
                    for event in record["events"]:
                        ev=event.get("event") or {};reason=ev.get("reason") or {}
                        if (ev.get("type")=="terminated" and ev.get("status")=="paused" and isinstance(reason,dict)):
                            offer=reason.get("scope_offer") or {}
                            if (offer.get("match") or {}).get("match")=="confined_workspace":qualified+=1
                    row={"case":t["id"],"arm":arm,"passed":verification["passed"],"checks":verification["actual"],
                         "native_complete":verification["native_complete"],"source_unchanged":source_ok,
                         "model_requests":stat["model_calls"],"tokens":stat["total_confirmed_tokens"],"wall_ms":record["wall_ms"],
                         "approval_pauses":stat["approval_events"],"qualified_pauses":qualified,
                         "human_gates":stat["human_gate_events"],"tool_calls":stat["tool_call_counts"],
                         "tool_errors":stat["tool_errors"],"snapshot_sha256":{n:digest(c) for n,c in candidate.items()}}
                    rows.append(row);write_once(out/(name+".friction.json"),row);print(json.dumps(row),flush=True)
                    if not verification["native_complete"]:raise RuntimeError("native verifier incomplete: "+name)
                finally:clean[name]=manager.cleanup()
    except Exception as exc:
        failure=scrub.scrub_text(str(exc))
    finally:
        clean["verifier"]=probe.close()
    summary={"complete":failure is None and len(rows)==4,"rows":rows,"failure":failure,"gateway":gateway.summary(),"cleanup":clean}
    write_once(out/"summary.json",summary)
    print(json.dumps({k:v for k,v in summary.items() if k!="rows"}),flush=True)
    return 0 if summary["complete"] else 1
