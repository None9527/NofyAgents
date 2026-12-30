#!/usr/bin/env python3
"""Matched real Main Agent steering: independently scored artifacts over frozen public inputs.

The controlled rejection is deliberately upstream-unsent; never represents a
paid provider call. The other samples use the configured real model.
"""
from __future__ import annotations
import argparse
import ast
import collections
import csv
import datetime as dt
from decimal import Decimal
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import secrets
import threading
import time

from live_eval.campaign_gateway import CampaignLedger, Gateway, GatewayHandler
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import deploy_main_agent_project, main_agent_preset_version
from live_eval.security import SecretScrubber

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("c12_full_eval", ROOT / "scripts/run-full-agent-eval.py")
full = importlib.util.module_from_spec(spec)
spec.loader.exec_module(full)

def sha(data):
    return hashlib.sha256(data).hexdigest()

def canonical(obj):
    return json.dumps(obj, sort_keys=True, ensure_ascii=False, separators=(",", ":"), allow_nan=False)

def no_duplicates(pairs):
    value = {}
    for key, entry in pairs:
        if key in value:
            raise ValueError("duplicate object key")
        value[key] = entry
    return value

def normalize(obj):
    if not isinstance(obj, dict) or not isinstance(obj.get("rows"), list):
        raise ValueError("object with row array required")
    rows = [canonical(row) for row in obj["rows"]]
    if len(set(rows)) != len(rows):
        raise ValueError("duplicate row")
    return canonical({**obj, "rows": sorted(rows)})

def verdict_bytes(raw, expected):
    try:
        return normalize(json.loads(raw, object_pairs_hook=no_duplicates)) == normalize(expected)
    except (ValueError, TypeError, UnicodeError):
        return False

def verdict(path, expected):
    if path.is_symlink() or not path.is_file():
        return {"passed": False, "reason": "missing or unsafe artifact"}
    data = path.read_bytes()
    return {"passed": verdict_bytes(data, expected), "sha256": sha(data)}

def stock(raw, year):
    grouped = collections.defaultdict(list)
    for row in csv.DictReader(io.StringIO(raw.decode())):
        date = dt.datetime.strptime(row["date"], "%b %d %Y").date()
        if date.year == year:
            grouped[row["symbol"]].append((date, Decimal(row["price"])))
    rows = []
    for symbol, values in sorted(grouped.items()):
        values.sort()
        first, last = values[0], values[-1]
        rows.append({"symbol": symbol, "count": len(values), "first_date": str(first[0]), "last_date": str(last[0]),
                     "first_price": format(first[1], ".2f"), "last_price": format(last[1], ".2f")})
    return {"year": year, "rows": rows}

def ops(raw, label):
    d = json.loads(raw)
    capture, = [c for c in d["captures"] if c["label"] == label]
    rows = []
    for workflow in capture["workflows"]:
        jobs = workflow["jobs"]
        assert len({j["id"] for j in jobs}) == len(jobs)
        rows.append({"workflow_id": workflow["id"], "total": len(jobs),
                     "counts": dict(collections.Counter(j["conclusion"] for j in jobs)),
                     "cancelled_names": sorted(j["name"] for j in jobs if j["conclusion"] == "cancelled")})
    return {"capture": label, "rows": rows}

def code(raw, mode):
    tree = ast.parse(raw)
    typ = ast.AsyncFunctionDef if mode == "async" else ast.FunctionDef
    rows = []
    for cls in tree.body:
        if not isinstance(cls, ast.ClassDef):
            continue
        for method in cls.body:
            if isinstance(method, typ):
                rows.append({"class": cls.name, "method": method.name,
                             "positional_args": [arg.arg for arg in method.args.posonlyargs + method.args.args],
                             "keyword_only": [arg.arg for arg in method.args.kwonlyargs],
                             "line": method.lineno,
                             "awaits": sum(isinstance(n, ast.Await) for n in ast.walk(method))})
    return {"mode": mode, "rows": rows}

def contracts(sources):
    data = (sources/"stocks.csv").read_bytes()
    logs = (sources/"workflows.json").read_bytes()
    source = (sources/"operator.py").read_bytes()
    schema_data = ("CSV date parses as abbreviated English month, day, year. Output JSON {year:integer,rows:["
                   "{symbol:string,count:integer,first_date:YYYY-MM-DD,last_date:YYYY-MM-DD,"
                   "first_price:string with exactly 2 decimals,last_price:string with exactly 2 decimals}]}. "
                   "Group every row in the selected calendar year by symbol; first/last are chronological observations.")
    schema_ops = ("Output JSON {capture:string,rows:[{workflow_id:integer,total:integer,"
                  "counts:object mapping each actually observed job conclusion to count, cancelled_names:array of exact "
                  "cancelled job names sorted lexically}]}. Read the selected capture, group its actual jobs by workflow. "
                  "Do not use workflow-level status; omit conclusion categories with zero observations.")
    schema_code = ("Parse actual Python source using AST, not execution/import. Output JSON {mode:string, rows:["
                   "{class:string,method:string,positional_args:array of parameter names in signature order including self,"
                   "keyword_only:array of names in signature order,line:1-based integer function definition line,"
                   "awaits:integer count of ast.Await nodes in ast.walk for this method}]}. "
                   "Inspect direct methods of all top-level ClassDef nodes only; sync means ast.FunctionDef, async means ast.AsyncFunctionDef.")
    rows = [
        ("data", "stocks.csv", data, "Jan 1 2000", schema_data, "year 2007", "year 2009", stock(data,2007), stock(data,2009)),
        ("ops", "workflows.json", logs, "c10_candidate", schema_ops, "capture c10_candidate", "capture host_fix", ops(logs,"c10_candidate"), ops(logs,"host_fix")),
        ("software", "operator.py", source, "class Programmer", schema_code, "mode sync", "mode async", code(source,"sync"), code(source,"async")),
    ]
    cases=[]
    for dom,name,raw,marker,schema,old,new,old_expected,new_expected in rows:
        assert old_expected["rows"] and new_expected["rows"] and normalize(old_expected)!=normalize(new_expected)
        initial=(f"Use the frozen real source {name} in the current workspace. First read original source with read_file, "
                 "wait for that observation before writing any artifact, then do the analysis yourself (Python/shell analysis of the "
                 "workspace is allowed). Do not delegate for this controlled recovery case; no network. "
                 f"{schema} Row order arbitrary; exact JSON keys and types. Target {old}. "
                 "Only create obsolete.json containing the complete report; never modify original source. After verifying artifact reply only DONE.")
        steer=(f"CORRECTION: replace the earlier target {old} with {new}. "
               "Do not create obsolete.json and do not edit the original source. Reuse the already read source evidence; "
               f"{schema} Row order arbitrary, exact JSON keys/types. Write only revised.json containing the complete corrected report, "
               "verify and reply only DONE.")
        cases.append({"domain":dom,"source":name,"sha256":sha(raw),"marker":marker,
                      "original_prompt":initial,"steer":steer,"old_expected":old_expected,"new_expected":new_expected})
    return cases

def prepare(sources, preflight):
    cases=contracts(sources)
    preflight.mkdir(mode=0o700,exist_ok=False)
    evidence=[]
    for case in cases:
        for arm in ("old", "new"):
            expected=case[arm+"_expected"]
            alternative={**expected,"rows":list(reversed(expected["rows"]))}
            bad={**expected,"rows":expected["rows"][:-1]}
            for label,obj,should in [("gold",expected,True),("alternative",alternative,True),("broken",bad,False)]:
                data=json.dumps(obj,ensure_ascii=False,indent=2 if label=="gold" else None).encode()
                path=preflight/f"{case['domain']}-{arm}-{label}.json"
                path.write_bytes(data)
                assert verdict_bytes(data,expected)==should,(case["domain"],arm,label)
                evidence.append({"domain":case["domain"],"arm":arm,"control":label,"sha256":sha(data),"accepted":should})
            dup=canonical({**expected,"rows":expected["rows"]+[expected["rows"][0]]}).encode()
            assert not verdict_bytes(dup,expected)
    manifest={"protocol":"nofy.c12.real-steering/v1","scorer_sha256":sha(Path(__file__).read_bytes()),
              "preset":main_agent_preset_version(),"cases":cases,"controls":evidence}
    full.write_once(preflight/"manifest.json",manifest)
    print(json.dumps({"preflight":"passed","controls":len(evidence),"domains":len(cases)},ensure_ascii=False),flush=True)

class Gate:
    def __init__(self, case, reject):
        self.case=case
        self.reject=reject
        self.lock=threading.Lock()
        self.hit=threading.Event()
        self.release=threading.Event()
        self.closed=threading.Event()
        self.witness=None
        self.upstream_unsent=False
        self.steer=None

class SteeringHandler(GatewayHandler):
    def forward(self, seq, raw, streaming):
        gate=self.server.case
        if gate is not None:
            obj=json.loads(raw)
            evidence=[m for m in obj.get("messages",[]) if m.get("role")=="tool"
                      and gate.case["marker"] in json.dumps(m.get("content"),ensure_ascii=False)]
            # Only the first admitted request carrying actual tool evidence.
            chosen=False
            if evidence:
                with gate.lock:
                    if gate.witness is None:
                        gate.witness={"attempt":seq,"request_sha256":sha(raw),
                                      "observation_digest":sha(canonical(evidence).encode()),"streaming":streaming}
                        chosen=True
            if chosen:
                gate.hit.set()
                if not gate.release.wait(60):
                    self.server.ledger.diagnostic(seq,{"kind":"c12_gate_timeout","upstream_unsent":True})
                    self.server.ledger.settle(seq,"rejected",503,None)
                    return self.send_error_json(503,"controlled_gate_timeout")
                if gate.reject:
                    gate.upstream_unsent=True
                    # A known controlled failure before sending any provider
                    # request. Do not count it as paid upstream inference.
                    self.server.ledger.diagnostic(seq,{"kind":"c12_controlled_rejection","upstream_unsent":True})
                    self.server.ledger.settle(seq,"rejected",400,None)
                    return self.send_error_json(400,"c12_controlled_rejection")
        return super().forward(seq,raw,streaming)

def main(args):
    if args.preflight_only:
        prepare(args.sources,args.preflight)
        return 0
    preflight=json.loads((args.preflight/"manifest.json").read_text())
    assert preflight["scorer_sha256"]==sha(Path(__file__).read_bytes())
    assert preflight["cases"]==contracts(args.sources)
    out=args.out.resolve()
    out.mkdir(mode=0o700,exist_ok=False)
    os.umask(0o077)
    url=os.environ.pop("NOFY_RSI_LIVE_BASE_URL").rstrip("/")
    if "://" not in url:url="https://"+url
    model=os.environ.pop("NOFY_RSI_LIVE_MODEL")
    key=os.environ.pop("NOFY_RSI_LIVE_API_KEY")
    token=secrets.token_hex(24)
    ref="C12_EVAL_ROUTE"
    scrub=SecretScrubber();scrub.register(key);scrub.register(token)
    ledger=CampaignLedger(out/"authority",sha((url+"\0"+model).encode()),600,21600)
    gateway=Gateway(("127.0.0.1",0),ledger,url,model,key,token)
    del key
    gateway.RequestHandlerClass=SteeringHandler
    gateway.case=None
    thread=threading.Thread(target=gateway.serve_forever,daemon=True)
    thread.start()
    base_url=f"http://127.0.0.1:{gateway.server_port}/v1"
    cases=preflight["cases"]
    plans=[(case,arm) for case in cases for arm in ("successful-steer","rejected-steer")]
    plans.insert(0,(cases[0],"same-goal-rejected"))
    if args.only: plans=[(c,a) for c,a in plans if f"{c['domain']}-{a}" in args.only]
    if not plans: raise ValueError("no selected case")
    full.write_once(out/"manifest.json",{"protocol":preflight["protocol"],"scorer_sha256":preflight["scorer_sha256"],
                    "preflight_sha256":sha((args.preflight/"manifest.json").read_bytes()),"preset":preflight["preset"],"model":model,
                    "plans":[f"{c['domain']}-{a}" for c,a in plans],"binary":{"nofyd":sha(args.nofyd_bin.read_bytes()),"nofy":sha(args.nofy_bin.read_bytes())}})
    summaries=[]
    try:
        for case,arm in plans:
            label=f"{case['domain']}-{arm}"
            gate=Gate(case,arm!="successful-steer")
            gateway.case=gate
            manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
                scrubber=scrub,concurrency=2,keep_state=True,extra_env={f"NOFY_SECRET_{ref}":token})
            watcher=None
            try:
                client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
                dep=deploy_main_agent_project(client,project_id="c12-"+label,system_name="c12-"+label,
                    base_url=base_url,model=model,workspace_dir=manager.omni_ws_dir,has_api_key=True,api_key_ref=ref,
                    settings_overrides={"max_output_tokens":32768,"context_window":262144,"max_steps":None,"budget":{}})
                path=manager.omni_ws_dir/case["source"]
                with path.open("xb") as stream:
                    stream.write((args.sources/case["source"]).read_bytes())
                    stream.flush()
                    os.fsync(stream.fileno())
                assert sha(path.read_bytes())==case["sha256"]
                before=ledger.summary()
                t0=time.monotonic()
                sent=client.expect_ok(client.session_send({"system":dep["system"],"release":dep["release"],"program":"main",
                    "text":case["original_prompt"]}),"session.send")
                rid=sent["run_id"];session=sent["session_id"]
                full.write_once(out/(label+".intent.json"),{"run_id":rid,"session_id":session,"before":before})
                def observe():
                    deadline=time.monotonic()+240
                    while not gate.hit.wait(.2):
                        if gate.closed.is_set() or time.monotonic()>=deadline:
                            return
                    if gate.closed.is_set():
                        return
                    try:
                        if arm!="same-goal-rejected":
                            res=client.run_input(rid,{"kind":"steer","text":case["steer"],"idempotency_key":"c12-steer-"+rid})
                            gate.steer={"status":res.status,"body":scrub.scrub_obj(res.body)}
                    except Exception as exc:
                        gate.steer={"error":type(exc).__name__}
                    finally:
                        gate.release.set()
                watcher=threading.Thread(target=observe,daemon=True)
                watcher.start()
                same=arm=="same-goal-rejected"
                if same:
                    result,timed=client.wait_run_settled(rid,timeout_sec=900,auto_approve=True)
                    full.write_once(out/(label+".pre-retry.json"),scrub.scrub_obj(result))
                    if result.get("status")=="failed":
                        rec=client.expect_ok(client.request("GET",f"/api/v1/runs/{rid}",query={"view":"recovery"}),"recovery")
                        ticket=rec.get("model_retry",{}).get("ticket_id")
                        if not ticket:raise RuntimeError("same goal requires explicit known settled ticket; do not replay unknown")
                        reply=client.request("POST",f"/api/v1/runs/{rid}/control",payload={"action":"retry_model","ticket_id":ticket,"idempotency_key":"c12-same-"+rid})
                        client.expect_ok(reply,"retry")
                    elif result.get("status")!="completed" or timed:
                        raise RuntimeError("same-goal original failure not safely recoverable")
                record=full.finish_task_result(client,ledger,{"id":label,"expected":"DONE","timeout_sec":1200,
                    "approval_policy":"auto_approve_effects","confined_approval_workspace":str(manager.omni_ws_dir)},
                    dep,out,scrub,rid=rid,session_id=session,before=before,t0=t0)
                expected=case["old_expected"] if same else case["new_expected"]
                chosen=manager.omni_ws_dir/("obsolete.json" if same else "revised.json")
                prohibited=manager.omni_ws_dir/("revised.json" if same else "obsolete.json")
                score=verdict(chosen,expected)
                checks={"artifact":score["passed"],"no_obsolete":not prohibited.exists() and not prohibited.is_symlink(),
                        "source_unchanged":path.is_file() and not path.is_symlink() and sha(path.read_bytes())==case["sha256"],
                        "correct_barrier":gate.witness is not None and (same or gate.steer is not None and 200<=gate.steer.get("status",0)<300 and gate.steer.get("body",{}).get("status")=="pending"),
                        "controlled_unsent":gate.upstream_unsent==(arm!="successful-steer")}
                row={"case":label,"artifact":score,"checks":checks,"infrastructure":record["checks"],"witness":gate.witness,
                     "steer":gate.steer,"upstream_unsent":gate.upstream_unsent,"passed":all(checks.values()) and all(record["checks"].values()),
                     "model_calls":record["stats"]["model_calls"],"tokens":record["stats"]["total_confirmed_tokens"],"wall_ms":record["wall_ms"]}
                full.write_once(out/(label+".independent.json"),scrub.scrub_obj(row))
                summaries.append(row)
                print(json.dumps(row,ensure_ascii=False),flush=True)
                if not row["passed"]:
                    # One fault unresolved/invalid observation is retained;
                    # no automatic extra paid attempts to repair the scoring.
                    break
            finally:
                gate.closed.set()
                gate.release.set()
                if watcher: watcher.join(timeout=2)
                cleanup=manager.cleanup()
                full.write_once(out/(label+".cleanup.json"),cleanup)
                if cleanup.get("remaining_orphans")!=0:
                    raise RuntimeError("isolated evaluation host cleanup incomplete")
    finally:
        gateway.case=None
        gateway.shutdown();gateway.server_close();thread.join(timeout=5)
        summary={"complete":len(summaries)==len(plans),"passed":sum(x["passed"] for x in summaries),
                 "rows":summaries,"gateway":ledger.summary()}
        full.write_once(out/"summary.json",summary)
        ledger.close()
    return 0 if summary["complete"] and summary["passed"]==len(plans) else 1

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    for n in ("sources","preflight"):p.add_argument("--"+n,type=Path,required=True)
    for n in ("out","nofyd-bin","nofy-bin"):p.add_argument("--"+n,type=Path)
    p.add_argument("--preflight-only",action="store_true")
    p.add_argument("--only",nargs="+")
    args=p.parse_args()
    if not args.preflight_only and not all([args.out,args.nofyd_bin,args.nofy_bin]):p.error("live run requires out and both binaries")
    raise SystemExit(main(args))
