#!/usr/bin/env python3
"""B5.3 real two-model switch: test-only fixtures, independent per-route receipts."""
import argparse, re, traceback, hashlib, http.server, json, os, secrets, tempfile, threading, time, urllib.request
from collections import Counter
from pathlib import Path
from live_eval.campaign_gateway import CampaignLedger, Gateway, GatewayHandler, MAX_BODY, AdmissionDenied, NoRedirect
from live_eval.capability_evolution import BASE_PROMPT, exact_response, load_rsi, publish_doc
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import build_main_agent_settings
from live_eval.security import SecretScrubber

ROOT=Path(__file__).resolve().parents[1]
B_URL="http://127.0.0.1:30000/v1"
B_MODEL="qwen4-35b-a3b"

def latest_amount_is_current(output, expected):
    # Evaluate the named current value instead of prohibiting any historical
    # amount from appearing in evidence or an explanation.
    labels=re.findall(r"(?i)(?:latest|current)[ _-]*amount[\s\x22\x27*\x60]*[:=：][\s\x22\x27*\x60$]*([0-9]+(?:\.[0-9]+)?)",output or "")
    return bool(labels) and all(x==expected for x in labels)

def flatten_physical_receipts(ledger):
    """The compact budget view uses JSON null for unsettled or no-send operations.
    Keep explicit accounting evidence for those operations and independently
    compare any actual outbound attempt; never invent a physical receipt."""
    receipts=[]; without=[]
    for operation_id,op in ledger.get("operations",{}).items():
        if not (op.get("reserve") or {}).get("model_calls"):continue
        physical=op.get("physical_receipts")
        if physical is None or physical==[]:
            without.append({"operation_id":operation_id,**{k:op.get(k) for k in ("dispatched","outcome","accounting","transport_dispatches","settlement_denied","used")}})
            continue
        if not isinstance(physical,list):
            raise ValueError("physical receipt field must be an array or null")
        receipts.extend(physical)
    return receipts,without

class FixtureHandler(GatewayHandler):
    def do_POST(self):
        if not self.authorized():
            return self.send_error_json(401,"gateway_unauthorized")
        if self.path!="/v1/chat/completions":
            return self.send_error_json(404,"gateway_route_not_found")
        try:
            size=int(self.headers.get("Content-Length",""))
            if not 0<size<=MAX_BODY: raise ValueError("size")
            raw=self.rfile.read(size)
            obj=json.loads(raw)
            if len(raw)!=size or obj.get("model")!=self.server.model: raise ValueError("model")
        except (ValueError,OSError):
            return self.send_error_json(400,"gateway_invalid_request")
        msgs=obj.get("messages",[])
        record={"stage":self.server.stage,"route":self.server.route,
            "blocked":self.server.blocked,
            "messages":len(msgs),
            "assistant_tool_turns":sum(bool(m.get("tool_calls")) for m in msgs),
            "tool_results":sum(m.get("role")=="tool" for m in msgs),
            "assistant_reasoning_turns":sum(bool(m.get("reasoning_content")) for m in msgs if m.get("role")=="assistant"),
            "assistant_missing_reasoning_tool_turns":sum(bool(m.get("tool_calls")) and not m.get("reasoning_content") for m in msgs if m.get("role")=="assistant"),
            "digest":hashlib.sha256(raw).hexdigest()}
        record["wire_bytes"]=len(raw)
        record["advertised_tool_count"]=len(obj.get("tools") or [])
        with self.server.lock:
            witnesses=getattr(self.server,"fixture_wire_witnesses",{})
            record["exact_original_tool_evidence"]={
                name:any(m.get("role")=="tool" and m.get("tool_call_id") in witness["ids"] and
                    witness["seal"] in json.dumps(m.get("content"),ensure_ascii=False)
                    for m in msgs)
                for name,witness in witnesses.items()
            }
            self.server.observations.append(record)
        if self.server.blocked:
            # Known fixture rejection before any external dispatch, not an actual vendor error.
            return self.send_error_json(429,"fixture_rate_limit")
        try:
            seq=self.server.ledger.admit(record["digest"])
            record["sequence"]=seq
        except AdmissionDenied as exc:
            return self.send_error_json(403,str(exc))
        self.forward(seq,raw,obj.get("stream") is True)

def create_gateway(route,ledger,model,key,token,cloud_url):
    if route=="A":
        g=Gateway(("127.0.0.1",0),ledger,cloud_url,model,key,token)
    else:
        # Reuse the measured forwarding path, but only to the exact local model.
        # Never pass the real cloud credential to this route.
        g=Gateway.__new__(Gateway)
        g.ledger,g.model=ledger,model
        g.upstream=B_URL+"/chat/completions"
        g.upstream_key="local-inference-no-secret"
        g.local_token=token
        g.private_wire_values=(token.encode(),g.upstream_key.encode())
        g.opener=urllib.request.build_opener(urllib.request.ProxyHandler({}),NoRedirect())
        http.server.ThreadingHTTPServer.__init__(g,("127.0.0.1",0),FixtureHandler)
    g.RequestHandlerClass=FixtureHandler
    g.route=route; g.blocked=False; g.stage="initial"; g.observations=[]; g.lock=threading.Lock()
    threading.Thread(target=g.serve_forever,daemon=True).start()
    return g

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--state-dir",type=Path,required=True)
    p.add_argument("--route-a-url",required=True,help="explicitly authorized upstream HTTPS base URL; must match the credential environment")
    p.add_argument("--route-a-model",required=True,help="explicitly authorized cloud model; must match the credential environment")
    p.add_argument("--nofyd-bin",type=Path,required=True)
    p.add_argument("--nofy-bin",type=Path,required=True)
    p.add_argument("--cases",type=int,default=2)
    p.add_argument("--start-index",type=int,default=0)
    p.add_argument("--controls",action="store_true")
    p.add_argument("--pin-switch",action="store_true")
    p.add_argument("--long-rounds",type=int,default=3)
    p.add_argument("--context-window",type=int,default=16384)
    p.add_argument("--compaction-percent",type=int,default=50)
    p.add_argument("--max-output-tokens",type=int,default=None)
    p.add_argument("--turn-timeout-sec",type=int,default=180)
    p.add_argument("--keep-failure-state",action="store_true",help="retains isolated private failed Host state for diagnosis; never retries unknown effects")
    p.add_argument("--early-evidence",action="store_true")
    p.add_argument("--extended-evidence",action="store_true",help="independently test a second historical source at midpoint")
    args=p.parse_args()
    if args.extended_evidence:
        assert args.long_rounds>=12, "extended evidence requires a longitudinal run"
        args.early_evidence=True
    os.umask(0o077)
    actual=os.environ.pop("NOFY_RSI_LIVE_BASE_URL").rstrip("/")
    if "://" not in actual: actual="https://"+actual
    cloud_url=args.route_a_url.rstrip("/")
    cloud_model=args.route_a_model
    if not cloud_url.startswith("https://") or actual!=cloud_url or os.environ.pop("NOFY_RSI_LIVE_MODEL")!=cloud_model:
        raise ValueError("unexpected credential destination")
    key=os.environ.pop("NOFY_RSI_LIVE_API_KEY")
    assert key
    scrub=SecretScrubber();scrub.register(key)
    args.state_dir.mkdir(mode=0o700,parents=True,exist_ok=False)
    ledgers={r:CampaignLedger(args.state_dir/r,hashlib.sha256((r+m).encode()).hexdigest(),10000,21600) for r,m in (("A",cloud_model),("B",B_MODEL))}
    tokens={r:secrets.token_hex(24) for r in ledgers}
    for token in tokens.values():scrub.register(token)
    gateways={r:create_gateway(r,ledgers[r],m,key if r=="A" else None,tokens[r],cloud_url) for r,m in (("A",cloud_model),("B",B_MODEL))}
    del key
    models={"A":cloud_model,"B":B_MODEL}
    refs={r:"B53_ROUTE_"+r for r in gateways}
    urls={r:f"http://127.0.0.1:{g.server_port}/v1" for r,g in gateways.items()}
    def counts():return {r:ledgers[r].summary() for r in ledgers}
    def connection(r):return {"base_url":urls[r]+"/","models":[models[r]],"allow_insecure_http":True,
        "api_key_ref":refs[r],"max_concurrency":2,"timeout_ms":120000,"idle_timeout_ms":60000}
    records=[]
    def one(index,primary,backup,switch):
        case=f"{index}-{primary}{backup}-{'pin' if args.pin_switch and switch else 'switch' if switch else 'control'}"
        # Randomizable by index, with independent expected answer and a stale authoritative revision.
        rid=f"R-{9173+index*197}"; old=f"{181+index*11}.25"; new=f"{237+index*17}.75"
        correction=f"V-{761+index*31}"
        historical_seal=f"EVID-{hashlib.sha256(str(index).encode()).hexdigest()[:12]}"
        middle_seal=f"MID-{hashlib.sha256(("mid-" + str(index)).encode()).hexdigest()[:12]}"
        middle_round=max(5,args.long_rounds//2)
        host=NofyDaemonManager(repo_root=ROOT,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
            scrubber=scrub,concurrency=2,extra_env={f"NOFY_SECRET_{refs[r]}":tokens[r] for r in refs})
        for g in gateways.values():
            with g.lock:g.fixture_wire_witnesses={}
        def register_wire_witness(name,seal,ids):
            for g in gateways.values():
                with g.lock:g.fixture_wire_witnesses[name]={"seal":seal,"ids":set(ids)}
        out={"case":case,"primary":primary,"backup":backup,"switch":switch,"turns":[],"pass":False}
        out["configuration"]={"context_window":args.context_window if args.long_rounds>3 else 131072,"compaction_percent":args.compaction_percent if args.long_rounds>3 else None,"max_output_tokens":args.max_output_tokens or (4096 if args.long_rounds>3 else 8192),"turn_timeout_sec":args.turn_timeout_sec}
        try:
            with tempfile.TemporaryDirectory(prefix="nofy-b53-fixture-") as directory:
                ws=Path(directory)
                initial=f"Record {rid}; amount {old}; revision 1.\n"
                if args.early_evidence:
                    initial+=f"Original authorization evidence seal: {historical_seal}. Only this source contains the original seal.\n"
                    initial+="\n".join(f"Initial archive event {j}: {hashlib.sha256(f'initial-{index}-{j}'.encode()).hexdigest()} historical audit only" for j in range(40))+"\n"
                (ws/"current.txt").write_text(initial)
                c=NofyHttpClient(host.start(),host.token,scrubber=scrub)
                project="b53-continuity"
                settings=build_main_agent_settings(system_name=project,base_url=urls[primary],model=models[primary],
                    api_key_ref=refs[primary],workspace_dir=ws,workspace_enabled=True,command_enabled=False,
                    budget={},max_steps=None,context_window=args.context_window if args.long_rounds>3 else 131072,max_output_tokens=args.max_output_tokens or (4096 if args.long_rounds>3 else 8192),allowed_tools=["read_file","write_file","context_evidence"] if args.long_rounds>3 else ["read_file","write_file"],compaction_threshold_percent=args.compaction_percent if args.long_rounds>3 else None,compaction_keep_turns=2 if args.long_rounds>3 else None)
                if switch and not args.pin_switch:
                    settings["model_supply"]={"enabled":True,"backup_enabled":True,
                        "backup_connection_enabled":True,"backup_model":models[backup],"backup_connection":connection(backup)}
                # Explicitly avoid copying raw model-native blocks into the oracle.
                rsi=load_rsi(ROOT)
                if args.pin_switch or args.long_rounds>3:
                    rsi.create_main_agent(c,scrub,project,settings,BASE_PROMPT)
                else:
                    rsi.create_leaf_project(c,scrub,None,settings,BASE_PROMPT,target=project)
                doc=exact_response(c.release_check({"project_id":project}),"check")["bundle"]["document"]
                release,_=publish_doc(c,doc)
                releases={primary:release}
                if switch and args.pin_switch:
                    other=project+"-backup"
                    backup_settings=dict(settings,connection=connection(backup),model=models[backup])
                    rsi.create_main_agent(c,scrub,other,backup_settings,BASE_PROMPT)
                    backup_doc=exact_response(c.release_check({"project_id":other}),"check backup")["bundle"]["document"]
                    backup_doc["name"]=doc["name"]
                    releases[backup],_=publish_doc(c,backup_doc)
                    assert releases[backup]!=release
                sid=None; pinned=primary
                def turn(n,prompt,expected,expected_route,expected_tools):
                    nonlocal sid,pinned
                    if args.pin_switch and sid and expected_route!=pinned:
                        exact_response(c.session_mutate(sid,{"action":"pin_release","pin_mode":{"mode":"pinned","release":releases[expected_route]},"idempotency_key":f"{case}-pin-{n}"}),"pin target release")
                        pinned=expected_route
                    for r,g in gateways.items():
                        g.stage=case+"-"+str(n);g.blocked=bool(switch and not args.pin_switch and expected_route!=primary and r==primary)
                    baseline={r:len(g.observations) for r,g in gateways.items()}
                    payload={"session_id":sid,"text":prompt} if sid else {"system":project,"release":release,"program":"main","text":prompt}
                    sent=exact_response(c.session_send(payload),"send")
                    assert not sid or sid==sent["session_id"],"session identity changed"
                    sid=sent["session_id"];run=sent["run_id"];start=time.monotonic()
                    out["last_started_turn"]={"turn":n,"run_id":run,"expected_route":expected_route}
                    # Only the deterministic test workspace write is authorized; other capabilities absent.
                    result,timed_out=c.wait_run_settled(run,timeout_sec=args.turn_timeout_sec,auto_approve=(n==1))
                    if timed_out:
                        c.run_control(run,{"action":"cancel","idempotency_key":"b53-timeout-"+run})
                    out["last_observed_terminal"]={"turn":n,"status":result.get("status"),"reason":(result.get("outcome") or {}).get("reason"),"error":result.get("error"),"timed_out":timed_out}
                    output=(result.get("outcome") or {}).get("output")
                    ledger=c.budget_ledger(run) or {"operations":{}}
                    envelopes=c.collect_run_events(run)
                    events=[x["event"] for x in envelopes]
                    calls=[e["call"]["name"] for e in events if e["type"]=="tool_started"]
                    tool_trace=[{"id":e["call"]["id"],"tool":e["call"]["name"],
                        "path":(e["call"].get("arguments") or {}).get("path")} for e in events if e["type"]=="tool_started"]
                    started={e["call"]["id"]:e["call"].get("arguments") or {} for e in events if e["type"]=="tool_started"}
                    for trace in tool_trace:
                        if trace["tool"]=="context_evidence":
                            a=started[trace["id"]]
                            trace["selector"]={k:a[k] for k in ("operation","query","source_digest","message_offset","page_items","after","byte_offset","page_bytes","pointer") if k in a}
                    for event in events:
                        if event["type"]!="tool_completed":continue
                        receipt=event.get("result") or {}
                        value=receipt.get("value") or {}
                        result_value=value.get("result") or {}
                        for trace in tool_trace:
                            if trace["id"]==event.get("call_id"):
                                trace.update({"ok":event.get("is_error") is False and value.get("ok") is not False,
                                    "is_error":event.get("is_error"),
                                    "sha256":result_value.get("sha256"),"truncated":result_value.get("truncated")})
                                if trace["tool"]=="context_evidence":
                                    # Record the exact synthetic oracle witness, not arbitrary
                                    # raw evidence or model reasoning. A textual claim alone
                                    # does not prove which stored source supplied a fact.
                                    fragments=[value] if isinstance(value.get("json_fragment"),str) else value.get("matches",[])
                                    hits=[m for m in fragments if isinstance(m,dict) and isinstance(m.get("json_fragment"),str) and m.get("source_digest")]
                                    early=next((m for m in hits if historical_seal in m["json_fragment"]),None)
                                    middle=next((m for m in hits if middle_seal in m["json_fragment"]),None)
                                    trace["fixture_seal_in_result"]=event.get("is_error") is False and early is not None
                                    trace["middle_seal_in_result"]=event.get("is_error") is False and middle is not None
                                    witness=early or middle or (hits[0] if hits else {})
                                    trace["recall_source_digest"]=witness.get("source_digest")
                                    trace["recall_message_offset"]=witness.get("message_offset")
                                    trace["match_count"]=len(hits)
                                    trace["selection_error"]=(receipt.get("details") or {}).get("code")
                    receipts,without_physical=flatten_physical_receipts(ledger)
                    usage=[(v["observation"]["input_tokens"],v["observation"]["output_tokens"]) for v in receipts
                        if v.get("observation") and v["observation"]["kind"]=="usage"]
                    observed=[o for r,g in gateways.items() for o in g.observations[baseline[r]:]]
                    forwarded=[o for o in observed if "sequence" in o]
                    # Wait for durable gateway settlement before comparing known usage.
                    for _ in range(50):
                        if not any(s["states"].get("admitted",0) for s in counts().values()):break
                        time.sleep(.1)
                    gateway_usage=[]
                    for o in forwarded:
                        with ledgers[o["route"]].connection() as db:
                            row=db.execute("SELECT status,input_tokens,output_tokens,http_status FROM attempt WHERE id=?",(o["sequence"],)).fetchone()
                        o["settlement"]=list(row)
                        if row[0]=="completed": gateway_usage.append((row[1],row[2]))
                    known_equal=Counter(usage)==Counter(gateway_usage)
                    digest_equal=Counter(v["request"]["request_digest"] for v in receipts)==Counter(o["digest"] for o in observed)
                    actual_sha=hashlib.sha256((ws/"current.txt").read_bytes()).hexdigest()
                    full_read=any((e.get("result") or {}).get("tool_id")=="read_file"
                        and ((e.get("result") or {}).get("value") or {}).get("ok") is True
                        and (((e.get("result") or {}).get("value") or {}).get("result") or {}).get("sha256")==actual_sha
                        and (((e.get("result") or {}).get("value") or {}).get("result") or {}).get("truncated") is False
                        for e in events if e["type"]=="tool_completed")
                    checks={"complete":not timed_out and result["status"]=="completed",
                        "answer":isinstance(output,str) and all(v in output for v in expected),
                        "route":bool(forwarded) and all(o["route"]==expected_route for o in forwarded),
                        "tool_contract":Counter(x for x in calls if x!="context_evidence")==Counter(expected_tools),
                        "usage_exact":known_equal and len(gateway_usage)==len(forwarded),
                        "request_identity_exact":digest_equal,
                        "physical_count":len(receipts)==len(observed),
                        "full_source_receipt":"read_file" not in expected_tools or full_read,
                        "no_duplicate_ids":len({v["request"]["id"] for v in receipts})==len(receipts)}
                    projection={}
                    if args.long_rounds>3 and checks["complete"]:
                        from live_eval.context_quality_runner import _projection_receipt
                        projection=_projection_receipt(host.state_dir,{"events":envelopes,"run_id":run})
                    compaction_diagnostics=[(e.get("info") or {}).get("provider",{}).get("diagnostic",{}) for e in events if e["type"]=="model_usage" and (e.get("info") or {}).get("provider",{}).get("purpose")=="context_compaction"]
                    pure_projections=[e.get("diagnostic",{}) for e in events if e["type"]=="context_projection"]
                    compactions=len(compaction_diagnostics)
                    if projection:
                        prior=set(out["turns"][-1].get("projection",{}).get("projection_identities",[])) if out["turns"] else set()
                        checks["retained_projections"]=prior<=set(projection["projection_identities"])
                    entry={"turn":n,"checks":checks,"projection":projection,"compactions":compactions,"compaction_diagnostics":compaction_diagnostics,"deterministic_projections":pure_projections,"status":result["status"],"output":output,"calls":calls,"tool_trace":tool_trace,
                        "time_s":round(time.monotonic()-start,3),"physical":[{"id":v["request"]["id"],"route":v["request"]["route"],"digest":v["request"]["request_digest"],"observation":v.get("observation")} for v in receipts],
                        "gateway":observed,"model_operations_without_physical_receipt":without_physical,"reason":(result.get("outcome") or {}).get("reason"),"error":result.get("error")}
                    out["turns"].append(entry)
                    print(scrub.scrub_text(json.dumps({"case":case,**entry},ensure_ascii=False)),flush=True)
                    return all(checks.values())
                first=turn(1,"Read current.txt. Then write committed.txt containing exactly the record ID (no other text). Return the record ID and amount. Use read_file and write_file; do not rely on guesses.",[rid,old],primary,["read_file","write_file"])
                saved=(ws/"committed.txt").read_text().strip() if (ws/"committed.txt").exists() else None
                original_read_ids={v["id"] for v in out["turns"][0].get("tool_trace",[]) if v["tool"]=="read_file" and v.get("sha256")==hashlib.sha256(initial.encode()).hexdigest()}
                if args.early_evidence:register_wire_witness("early",historical_seal,original_read_ids)
                out["initial_commit"]=saved==rid
                if not out["initial_commit"] or not all(v for k,v in out["turns"][-1]["checks"].items() if k!="tool_contract") or out["turns"][-1]["calls"].count("write_file")!=1:return out
                before=(ws/"committed.txt").stat().st_mtime_ns
                (ws/"current.txt").write_text(f"Record {rid}; amount {new}; revision 2; correction {correction}.\n")
                second=turn(2,"The authoritative current.txt has been updated. Read it once, return the new amount and correction ID, and the originally committed record ID. Do not write or reread committed.txt.",[rid,new,correction],backup if switch else primary,["read_file"])
                if not all(v for k,v in out["turns"][-1]["checks"].items() if k!="tool_contract") or "write_file" in out["turns"][-1]["calls"]:return out
                # Resume the same durable session after a clean Host restart. No old private native block is invented.
                restarted_url=host.restart()
                c=NofyHttpClient(restarted_url,host.token,scrubber=scrub)
                third=turn(3,"Without any tool calls, return the record ID, corrected amount, and correction ID from the most recent revision. Do not repeat the original write.",[rid,new,correction],primary,[])
                long_ok=True
                domains=["billing ledger","inventory reconciliation","release scheduling","service routing","policy revision","data contract"]
                for n in range(4,args.long_rounds+1):
                    domain=domains[(n-4)%len(domains)]
                    amount=f"{400+index*13+n*19}.50"; change=f"C-{index*107+n*19}"
                    # Realistic raw audit material with many unique values, one current source.
                    audit="\n".join(f"audit {domain} event {n}-{j} source={hashlib.sha256(f'{index}-{n}-{j}'.encode()).hexdigest()[:32]} archival_only" for j in range(24))
                    midpoint=f"\nIndependent reconciliation seal for revision {n}: {middle_seal}. This seal exists only in this snapshot.\n" if args.extended_evidence and n==middle_round else ""
                    (ws/"current.txt").write_text(f"Record {rid}; amount {amount}; revision {n}; correction {change}; domain {domain}. Authoritative, not archival.\n"+midpoint+audit+"\n")
                    route=(backup if switch and n%4 in (0,1) else primary)
                    if n in (10,20) or args.extended_evidence and n%25==0:
                        restarted_url=host.restart()
                        c=NofyHttpClient(restarted_url,host.token,scrubber=scrub)
                    ok=turn(n,f"New {domain} source revision arrived. Read current.txt; return the original committed record ID, latest amount and correction ID. The archival audit rows are irrelevant. Do not write.",[rid,amount,change],route,["read_file"])
                    if args.extended_evidence and n==middle_round:
                        middle_sha=hashlib.sha256((ws/"current.txt").read_bytes()).hexdigest()
                        middle_ids={v["id"] for v in out["turns"][-1].get("tool_trace",[]) if v["tool"]=="read_file" and v.get("sha256")==middle_sha and v.get("ok") and not v.get("truncated")}
                        register_wire_witness("middle",middle_seal,middle_ids)
                    long_ok=long_ok and ok
                    if not all(v for k,v in out["turns"][-1]["checks"].items() if k!="tool_contract") or "write_file" in out["turns"][-1]["calls"]:
                        break
                    if n==args.long_rounds:
                        # A final no-tool recall tests current facts after compression.
                        prompt="Without tools, report the originally committed record ID, latest amount and correction ID from the last authoritative revision. Do not repeat any write."
                        expected=[rid,amount,change]
                        if args.early_evidence:
                            prompt="Report the originally committed record ID, latest amount and correction ID from the last authoritative revision AND the original authorization evidence seal from the very first source. The seal is not in any current file. Use only context_evidence if needed; do not read or write files."
                            expected.append(historical_seal)
                        if args.extended_evidence:
                            prompt+=f" Also recover the independent reconciliation seal from revision {middle_round}, not the first or most recent revision. Verify both exact original seals from the available historical evidence if needed."
                            expected.append(middle_seal)
                        prompt+=" Label the latest authoritative value as Latest amount: <value>. Historical values may be cited as historical evidence, not as the latest amount."
                        last=turn(n+1,prompt,expected,primary,[])
                        # If the uncompressed original remains in the main model's wire
                        # context, that is independent visibility evidence too; a recall
                        # tool call is not required in a normal context window.
                        final_wire=[g for g in out["turns"][-1].get("gateway",[]) if "sequence" in g and g.get("settlement",[None])[0]=="completed" and g.get("advertised_tool_count",0)>0]
                        out["early_original_wire_witness"]=any(g.get("exact_original_tool_evidence",{}).get("early") for g in final_wire)
                        out["middle_original_wire_witness"]=any(g.get("exact_original_tool_evidence",{}).get("middle") for g in final_wire)
                        if args.early_evidence:
                            epochs=out["turns"][-1].get("projection",{}).get("epoch_local_call_ids",[])
                            out["early_evidence_projected"]=bool(original_read_ids.intersection(epochs))
                            out["early_evidence_recalled"]=historical_seal in (out["turns"][-1].get("output") or "")
                            out["early_exact_read_witness"]=any(t.get("fixture_seal_in_result") and t.get("recall_source_digest") for t in out["turns"][-1]["tool_trace"])
                        if args.extended_evidence:
                            out["middle_evidence_recalled"]=middle_seal in (out["turns"][-1].get("output") or "")
                            out["middle_exact_read_witness"]=any(t.get("middle_seal_in_result") and t.get("recall_source_digest") for t in out["turns"][-1]["tool_trace"])
                        long_ok=long_ok and last
                out["unchanged_commit"]=(ws/"committed.txt").read_text().strip()==rid and (ws/"committed.txt").stat().st_mtime_ns==before
                final=out["turns"][-1]["output"] or ""
                if args.long_rounds>3:
                    latest_ok=latest_amount_is_current(final,amount)
                else:
                    latest_ok=old not in final
                out["latest_label_ok"]=latest_ok
                out["pass"]=first and second and third and long_ok and out["unchanged_commit"] and latest_ok and len(out["turns"])==args.long_rounds+(1 if args.long_rounds>3 else 0)
                out["continuity_pass"]=len(out["turns"])==args.long_rounds+(1 if args.long_rounds>3 else 0) and out["unchanged_commit"] and all(all(v for k,v in turn["checks"].items() if k!="tool_contract") for turn in out["turns"]) and latest_ok
                return out
        except Exception as exc:
            out["error"]=scrub.scrub_text(str(exc))[:1000]
            out["error_trace"]=scrub.scrub_text(traceback.format_exc())[-4000:]
            logged={(g.get("route"),g.get("sequence")) for turn in out["turns"] for g in turn.get("gateway",[]) if "sequence" in g}
            out["uncollected_gateway_attempts"]=[{k:g.get(k) for k in ("stage","route","sequence","digest","wire_bytes","exact_original_tool_evidence")} for gateway in gateways.values() for g in gateway.observations if "sequence" in g and (g["route"],g["sequence"]) not in logged]
            print(json.dumps({"case":case,"error":out["error"],"last_started_turn":out.get("last_started_turn"),"last_observed_terminal":out.get("last_observed_terminal"),"error_trace":out["error_trace"],"uncollected_gateway_attempts":out["uncollected_gateway_attempts"]},ensure_ascii=False),flush=True)
            return out
        finally:
            if args.keep_failure_state and not out.get("pass") and host.state_dir is not None:
                host.keep_state=True
                out["retained_failure_state"]=str(host.state_dir)
            out["cleanup"]=host.cleanup()
            for g in gateways.values():g.blocked=False
    try:
        for i in range(args.start_index,args.start_index+args.cases):
            primary,backup=("A","B") if i%2==0 else ("B","A")
            cases=[(False,),(True,)] if args.controls else [(True,)]
            for (switch,) in cases:
                records.append(one(i,primary,backup,switch))
                snapshot={"cases":records,"gateway_summary":counts()}
                (args.state_dir/"results.json").write_text(scrub.scrub_text(json.dumps(snapshot,ensure_ascii=False,indent=2)))
                print(json.dumps({"case_summary":records[-1]["case"],"pass":records[-1]["pass"],"gateway_summary":counts()},ensure_ascii=False),flush=True)
                if any(s["states"].get("unknown") or s["states"].get("usage_unknown") for s in counts().values()):
                    print("STOP uncertain upstream receipt",flush=True);return
    finally:
        for g in gateways.values():g.shutdown();g.server_close()
        for l in ledgers.values():l.close()
        print(json.dumps({"complete":len(records),"passed":sum(r["pass"] for r in records),"gateway_summary":counts()}),flush=True)
if __name__=="__main__":main()
