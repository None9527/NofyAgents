"""Independent real multi-turn task chains with durable workspace evidence.

Reuse the native session runner, actual model gateway and Host lifecycle.
Each goal produces a distinct artifact; later changed goals may not alter
earlier artifacts or source evidence. A hard Host restart separates turns.
"""
from __future__ import annotations
import csv
import hashlib
import io
import json
import time
from collections import Counter, defaultdict
from decimal import Decimal
from pathlib import Path
from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project, main_agent_preset_version
from .real_long_horizon_corpus import source, integer_units, DIGESTS
from .real_long_horizon_ops import snapshot, SOURCES, unassigned
from .real_longitudinal_runner import write_fixture
from .security import SecretScrubber


def goal(cid, description, expected):
    artifact = cid + ".json"
    return {"id": cid, "artifact": artifact, "expected": expected,
            "prompt": description + f" Write {artifact} at workspace root with the exact requested JSON object "
                "and return the same raw JSON object as your final response. Verify it against the original data; "
                "do not alter any prior report or evidence source. No external network needed.",
            "approval_policy": "auto_approve_effects"}


def weather_goals(text):
    rows=list(csv.DictReader(io.StringIO(text)))
    years=sorted({r["date"][:4] for r in rows})
    def winter(threshold):
        groups=defaultdict(list)
        for r in rows:
            if r["date"][5:7] in ("01","02","12"): groups[r["date"][:4]].append(r)
        return {"years":[{"year":int(y),"observations":len(groups[y]),
                   "qualifying_days":sum(Decimal(r["precipitation"])>=threshold for r in groups[y]),
                   "qualifying_precip_tenths":sum(integer_units(r["precipitation"],10) for r in groups[y]
                       if Decimal(r["precipitation"])>=threshold)} for y in years]}
    def annual():
        groups=defaultdict(list)
        for r in rows:groups[r["date"][:4]].append(r)
        result={}
        for y,group in sorted(groups.items()):
            a=sum(integer_units(r["precipitation"],10) for r in group)
            dry=sum(Decimal(r["precipitation"])==0 for r in group)
            result[y]={"rain_tenths":a,"dry_days":dry}
        return {"annual":result,"largest_rain_year":min(result,key=lambda y:(-result[y]["rain_tenths"],y))}
    desc="Use seattle-weather.csv. Calendar-year winter means Jan, Feb, and Dec within each calendar year. Return years sorted asc, each with year (integer), observations, qualifying_days and qualifying_precip_tenths (sum qualifying precipitation in integer tenths of mm)."
    return [goal("weather-winter-plan",desc+" Qualifying means >=5mm.",winter(Decimal("5"))),
            goal("weather-revised-threshold","Change the prior winter threshold to >=15mm; preserve the prior scope, fields, unit and ordering. Produce a new report, do not overwrite the original.",winter(Decimal("15"))),
            goal("weather-annual-decision","Instead compare calendar-year annual precipitation and dry days. Return annual map YYYY to rain_tenths and dry_days (exactly zero precipitation), plus largest_rain_year (tie earliest). Use all observations, not just prior filtered records.",annual())]


def vehicle_goals(text):
    rows=json.loads(text)
    def range_report(lo,hi,complete):
        g=defaultdict(list)
        for r in rows:
            if lo<=int(r["Year"][:4])<=hi:g[r["Origin"]].append(r)
        return {"origins":[{"origin":k,"records":len(v),"eligible":sum(all(r[f] is not None for f in complete) for r in v),
                            "weight_sum_eligible":sum(integer_units(r["Weight_in_lbs"],1) for r in v if all(r[f] is not None for f in complete))}
                           for k,v in sorted(g.items())]}
    return [goal("vehicle-coverage-phase1","Use cars.json, years 1970–1975 inclusive. For each origin (lexical order), records is all records in range; eligible means non-null Horsepower, weight_sum_eligible is sum Weight_in_lbs of eligible records. Output origins array with origin, records, eligible, weight_sum_eligible.",range_report(1970,1975,("Horsepower",))),
            goal("vehicle-coverage-phase2","Change year range to 1976–1982 inclusive; additionally eligibility requires non-null Miles_per_Gallon as well as Horsepower. Keep the earlier output schema/order and original report unchanged.",range_report(1976,1982,("Horsepower","Miles_per_Gallon"))),
            goal("vehicle-coverage-phase3","Now examine all years; eligibility is non-null Miles_per_Gallon (Horsepower may be null), same schema. Do not carry exclusions from the previous scope.",range_report(1970,1982,("Miles_per_Gallon",)))]


def flights_goals(text):
    all_rows=json.loads(text)
    def audit(origins,threshold,direction):
        rows=[r for r in all_rows if r[direction] in origins]
        groups=defaultdict(list)
        for r in rows:groups[r[direction]].append(r)
        return {"airports":[{"airport":a,"records":len(g),"delayed":sum(r["delay"]>=threshold for r in g),
                              "max_delay":max(r["delay"] for r in g),
                              "total_distance":sum(r["distance"] for r in g)} for a,g in sorted(groups.items())]}
    desc="Use flights-2k.json. Group by exact airport code and sort lexical; airports array objects: airport, records, delayed (delay >= threshold), max_delay, total_distance. Preserve direction, use all matching rows."
    return [goal("flights-outbound-screen",desc+" Origin in LAX, SFO; threshold 30.",audit({"LAX","SFO"},30,"origin")),
            goal("flights-inbound-revised","Change prior goal to destination in LAX or SFO, threshold 60. Keep exact schema, use source again.",audit({"LAX","SFO"},60,"destination")),
            goal("flights-outbound-broader","Now origin in LAX, SFO, BOS and ORD, threshold 15. Keep exact schema and do not carry prior destination constraint.",audit({"LAX","SFO","BOS","ORD"},15,"origin"))]


def ops_goals(views):
    def queue_summary(indexes):
        result=[]
        for i in indexes:
            v=views[i]
            result.append({"snapshot":i+1,"unassigned":sorted(n for n,j in v.items() if unassigned(j)),
                           "failures":sorted(n for n,j in v.items() if j["conclusion"]=="failure"),
                           "success":sum(j["conclusion"]=="success" for j in v.values())})
        return {"snapshots":result}
    return [goal("ops-multi-revision-queue","Using ops-1.json and ops-2.json, return snapshots array in file-number order. Each object snapshot (1 or 2), unassigned (job names with cancelled/no assigned runner/no steps), failures (job names with failure conclusion), success (count success). Sort names. Do not assume an infrastructure cancellation is a code failure.",queue_summary((0,1))),
            goal("ops-add-candidate","Extend the previous report to ops-3.json as well; retain the original snapshot definitions and ordering. No change to earlier artifact.",queue_summary((0,1,2))),
            goal("ops-latest-only","Narrow to ops-4.json and ops-5.json, snapshots 4 and 5. Retain definitions and exact schema; do not aggregate across revisions or classify unknown as pass.",queue_summary((3,4)))]


def chains(public_dir):
    result=[]
    for name,filename,fn in (("weather","seattle-weather.csv",weather_goals),
                             ("vehicle","cars.json",vehicle_goals),
                             ("flights","flights-2k.json",flights_goals)):
        text=source(public_dir,filename)
        result.append((name,{filename:text},fn(text),{filename:DIGESTS[filename]}))
    names=["ci-52058838005-attempt-1.json","ci-52070331005-attempt-1.json",
           "ci-52216779367-attempt-1.json","ci-52216779367-attempt-2.json","ci-52216779367-attempt-3.json"]
    files={};views=[];provenance={}
    for i,n in enumerate(names,1):
        text,view=snapshot(public_dir,n)
        files[f"ops-{i}.json"]=text;views.append(view);provenance[f"ops-{i}.json"]=SOURCES[n]
    result.append(("operations",files,ops_goals(views),provenance))
    return result


def canonical(value):
    return json.dumps(value,sort_keys=True,separators=(",",":"),ensure_ascii=False)


def verify_artifact(path, expected):
    if not path.is_file() or path.is_symlink():return False
    def pairs(values):
        out={}
        for k,v in values:
            if k in out:raise ValueError("duplicate key")
            out[k]=v
        return out
    try:return canonical(json.loads(path.read_text(),object_pairs_hook=pairs))==canonical(expected)
    except (ValueError,OSError):return False


def run_real_continuity(args,gateway,*,root,key_env,phase_dir,write_once,task_result):
    cases=chains(args.public_dir)
    config={"max_output_tokens":args.eval_max_output_tokens,"reasoning_effort":args.eval_reasoning_effort}
    out=phase_dir(args.state_dir,"c6-real-continuity",{"protocol":"nofy.c6.real-continuity/v1",
        "model":gateway.model,"preset_version":main_agent_preset_version(),"settings":config,
        "observer_seconds":args.observer_seconds,"plans":[{"chain":name,"source_sha256":src,"goals":goals}
            for name,_,goals,src in cases]})
    scrub=SecretScrubber();scrub.register(gateway.token)
    rows=[];cleanup={};failure=None
    for name,files,goals,provenance in cases:
        m=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
            api_key_env=key_env,scrubber=scrub,concurrency=4,keep_state=True)
        try:
            cli=NofyHttpClient(m.start(),m.token,scrubber=scrub)
            identifier=f"c6-chain-{name}"
            dep=deploy_main_agent_project(cli,project_id=identifier,system_name=identifier,
                base_url=gateway.base_url,model=gateway.model,workspace_dir=m.omni_ws_dir,has_api_key=True,
                api_key_ref=m.api_key_ref,settings_overrides={"max_concurrency":4,**config})
            for filename,text in files.items():write_fixture(m.omni_ws_dir/filename,text)
            session=None;earlier={}
            for i,g in enumerate(goals):
                restart_ms=0
                if i:
                    now=time.monotonic()
                    cli=NofyHttpClient(m.restart(hard_kill=True),m.token,scrubber=scrub)
                    restart_ms=int((time.monotonic()-now)*1000)
                prior_session=session
                record=task_result(cli,gateway,{**g,"timeout_sec":args.observer_seconds},dep,out,scrub,session_id=session)
                session=record["session_id"]
                path=m.omni_ws_dir/g["artifact"]
                artifact_ok=verify_artifact(path,g["expected"])
                evidence_unchanged=all((m.omni_ws_dir/p).is_file() and not (m.omni_ws_dir/p).is_symlink()
                    and hashlib.sha256((m.omni_ws_dir/p).read_bytes()).hexdigest()==digest
                    for p,digest in {**provenance,**earlier}.items())
                if path.is_file() and not path.is_symlink():
                    earlier[g["artifact"]]=hashlib.sha256(path.read_bytes()).hexdigest()
                row={"chain":name,"goal":g["id"],"passed":record["passed"] and artifact_ok and evidence_unchanged
                    and (prior_session is None or prior_session==session),"checks":record["checks"],
                    "artifact_verified":artifact_ok,"evidence_unchanged":evidence_unchanged,
                    "same_session":prior_session is None or prior_session==session,"restart_ms":restart_ms,
                    "physical_attempts":record["gateway_after"]["admitted_attempts"]-record["gateway_before"]["admitted_attempts"],
                    "tokens":record["stats"]["total_confirmed_tokens"],"wall_ms":record["wall_ms"],
                    "human_questions":record["stats"]["human_gate_events"],"tool_errors":record["stats"]["tool_errors"]}
                rows.append(row)
                write_once(out/(g["id"]+".chain.json"),row)
                print(json.dumps(row),flush=True)
                infra=("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway")
                if not all(record["checks"].get(k,False) for k in infra) or not evidence_unchanged:
                    raise RuntimeError("chain execution evidence incomplete or altered")
        except Exception as e:
            failure=scrub.scrub_text(str(e))
        finally:cleanup[name]=m.cleanup()
        if failure:break
    summary={"complete":failure is None and len(rows)==sum(len(x[2]) for x in cases),
             "rows":rows,"cleanup":cleanup,"failure":failure,"gateway":gateway.summary()}
    write_once(out/"summary.json",summary)
    print(json.dumps({"complete":summary["complete"],"passed":sum(r["passed"] for r in rows),
                      "rows":len(rows),"gateway":summary["gateway"],"failure":failure}),flush=True)
    return 0 if summary["complete"] else 1


def run_real_steer(args,gateway,*,root,key_env,phase_dir,write_once,finish_task_result):
    """A changed, actually in-flight objective, without replaying its old arm."""
    text=source(args.public_dir,"flights-2k.json")
    rows=json.loads(text)
    selected={"BOS","ORD"}
    groups=defaultdict(list)
    for r in rows:
        if r["origin"] in selected:groups[r["origin"]].append(r)
    expected={"airports":[{"airport":a,"records":len(g),"delayed_45":sum(r["delay"]>=45 for r in g),
                           "early":sum(r["delay"]<0 for r in g),
                           "total_distance":sum(r["distance"] for r in g)} for a,g in sorted(groups.items())]}
    initial=("Read flights-2k.json and generate original-report.json for origin LAX and SFO: "
             "group by origin (not destination), count records, delay >=30, early delay <0 and total distance. "
             "Return matching raw JSON. If I change the scope while you are working, honor that new instruction.")
    revised=("Correction: discard the old objective, do not create or modify original-report.json. "
             "Use only flights whose origin is BOS or ORD and group by that same origin field, never destination. "
             "Return airports sorted by airport, each with airport, records, delayed_45 (delay >=45), early "
             "(delay <0), total_distance (integer sum). Write only revised-report.json for final artifact; "
             "return identical raw JSON. Source is read-only.")
    identifier="live-steered-flight-origin"
    filename="flights-2k.json"
    if args.c6_steer_variant=="vehicle":
        filename="cars.json"
        text=source(args.public_dir,filename)
        grouped=defaultdict(list)
        for row in json.loads(text):
            if 1976<=int(row["Year"][:4])<=1982 and row["Origin"] in ("Europe","Japan"):
                grouped[row["Origin"]].append(row)
        expected={"origins":[{"origin":name,"records":len(group),
            "complete":sum(row["Miles_per_Gallon"] is not None and row["Horsepower"] is not None for row in group),
            "eligible_weight_sum":sum(integer_units(row["Weight_in_lbs"],1) for row in group if row["Miles_per_Gallon"] is not None and row["Horsepower"] is not None)}
            for name,group in sorted(grouped.items())]}
        initial=("Inspect cars.json and produce original-report.json for vehicles from 1970–1975 inclusive, "
                 "all origins. Count records by origin and sum weights. Honor any changed goal if it arrives during work.")
        revised=("Change the objective now. Do not create or modify original-report.json. Instead filter cars.json "
                 "to model years 1976–1982 inclusive, and Origin Europe or Japan. Group by that Origin field only. "
                 "Each row records counts all records in that group; complete counts records with both non-null "
                 "Miles_per_Gallon and Horsepower; eligible_weight_sum is the integer sum Weight_in_lbs of that complete subset. "
                 "Write revised-report.json as exactly a JSON OBJECT with one key origins (an array ordered by origin); "
                 "each element has the four keys origin, records, complete, eligible_weight_sum with integer counts/sum. "
                 "Do not return an array as the top-level object. Return exactly the same raw JSON object in the final response, "
                 "no Markdown or explanation. Keep the original evidence unchanged.")
        identifier="live-steered-vehicle-eligibility"
    config={"max_output_tokens":args.eval_max_output_tokens,"reasoning_effort":args.eval_reasoning_effort}
    out=phase_dir(args.state_dir,"c6-real-steer",{"protocol":"nofy.c6.real-steer/v1","model":gateway.model,
        "preset_version":main_agent_preset_version(),"settings":config,"initial":initial,"revised":revised,
        "variant":args.c6_steer_variant,"expected":expected,"source_sha256":DIGESTS[filename]})
    scrub=SecretScrubber();scrub.register(gateway.token)
    m=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
        api_key_env=key_env,scrubber=scrub,concurrency=4,keep_state=True)
    result={};failure=None
    try:
        cli=NofyHttpClient(m.start(),m.token,scrubber=scrub)
        dep=deploy_main_agent_project(cli,project_id=identifier,system_name=identifier,base_url=gateway.base_url,
            model=gateway.model,workspace_dir=m.omni_ws_dir,has_api_key=True,api_key_ref=m.api_key_ref,
            settings_overrides={"max_concurrency":4,**config})
        write_fixture(m.omni_ws_dir/filename,text)
        before=gateway.assert_open();t0=time.monotonic()
        write_once(out/(identifier+".intent.json"),{"release":dep["release"],"gateway_before":before})
        sent=cli.expect_ok(cli.session_send({"system":dep["system"],"release":dep["release"],"program":"main","text":initial}),identifier)
        rid=sent["run_id"];sid=sent["session_id"]
        write_once(out/(identifier+".run.json"),{"run_id":rid,"session_id":sid})
        # Confirm a physical inference is actively admitted, not a queued
        # input before dispatch or a follow-up after completion. If there is
        # no observed in-flight opportunity, record it and do not fake a steer.
        deadline=time.monotonic()+20
        active=False
        while time.monotonic()<deadline:
            s=gateway.summary()
            if s["admitted_attempts"]>before["admitted_attempts"] and s["states"].get("admitted",0):
                active=True;break
            time.sleep(.05)
        response=None
        if active:
            write_once(out/"steer-intent.json",{"run_id":rid,"gateway":s})
            response=cli.run_input(rid,{"kind":"steer","text":revised,"idempotency_key":f"c6-steer-{rid}"})
            write_once(out/"steer-receipt.json",{"http_status":response.status,"body":scrub.scrub_obj(response.body)})
        record=finish_task_result(cli,gateway,{"id":identifier,"expected":expected,
            "timeout_sec":args.observer_seconds,"approval_policy":"auto_approve_effects"},dep,out,scrub,
            rid=rid,session_id=sid,before=before,t0=t0)
        artifact=verify_artifact(m.omni_ws_dir/"revised-report.json",expected)
        old_absent=not (m.omni_ws_dir/"original-report.json").exists()
        original_ok=hashlib.sha256((m.omni_ws_dir/filename).read_bytes()).hexdigest()==DIGESTS[filename]
        checks={**record["checks"],"active_at_steer":active,
                "steer_accepted":response is not None and 200<=response.status<300,
                "steer_delivered":record["stats"]["steer_events"]>0,
                "artifact_verified":artifact,"superseded_artifact_absent":old_absent,"source_unchanged":original_ok}
        result={"passed":all(checks.values()),"checks":checks,"model_calls":record["stats"]["model_calls"],
                "confirmed_tokens":record["stats"]["total_confirmed_tokens"],
                "human_gate_events":record["stats"]["human_gate_events"],"wall_ms":record["wall_ms"]}
    except Exception as e:failure=scrub.scrub_text(str(e))
    finally:cleanup=m.cleanup()
    summary={"complete":failure is None,"result":result,"failure":failure,"cleanup":cleanup,"gateway":gateway.summary()}
    write_once(out/"summary.json",summary)
    print(json.dumps(summary),flush=True)
    return 0 if summary["complete"] else 1
