"""Paired real-task learning and holdout runner. Development draft.
No repeated paid admission. Same main preset, tools, source and evidence;
the only deliberate arm difference is training-time experience retention.
"""
from __future__ import annotations
import collections,hashlib,json,os,sqlite3,time
from pathlib import Path

from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project,main_agent_preset_version
from .cross_task_experience import memory_ops,readonly_release,observed_learning
from .security import SecretScrubber
from .telemetry import measured_run_stats,verifier_executed
from .autonomy import case as json_case

from .real_longitudinal_corpus import candidates, control_manifest, ops_control_manifest
from .real_longitudinal_ops import assemble

ARMS=("cold","experience")
FAMILY_ORDER=("aflow-shared-contract","model-protocol","ci-incident")
COLD_ORDER=("aflow-code","agentfactory-env","ci-incident-linux")
HOLDOUT_ORDER=(("aflow-math","aflow-qa"),("agentfactory-meta-child","autoagent-gemini-compat"),("ci-incident-mac","ci-incident-win"))

def digest(s):
    return hashlib.sha256(s.encode()).hexdigest()

def verifier_args(code):
    return ["-B","-I","-c",'import sys;exec(compile("".join(sys.argv[1:]),"independent_verifier","exec"))']+[code[i:i+1024] for i in range(0,len(code),1024)]

def task_set(ref,logs):
    by_id={}
    for c in candidates(ref):
        files=c["parent"]
        task={"id":c["id"],"tags":[c["family"],"coding-real"],"input":c["goal"],
              "workspace":{"files":files,"readonly_paths":sorted(set(files)-set(c["mutable"]))},
              "assertions":{"expected_status":"completed"},
              "verifier":{"program":"python3","args":verifier_args(c["oracle"]),"timeout_ms":25000,"processes":"single"},
              "timeout_ms":600000}
        by_id[c["id"]]={"task":task,"family":c["family"],"source":{
            "repo":c["repo"],"before":c["before"],"after_reference":c["after"],
            "hashes":{p:digest(t) for p,t in files.items()},"mutable":c["mutable"]}}
    for c in assemble(logs):
        files=c["files"]
        task=json_case(c["id"],"operations-real",c["goal"],c["expected"],files,tuple(files))
        task["timeout_ms"]=600000
        by_id[c["id"]]={"task":task,"family":c["family"],"source":c["provenance"]|{"hashes":{p:digest(t) for p,t in files.items()}}}
    order=[]
    for family,learn,held in zip(FAMILY_ORDER,COLD_ORDER,HOLDOUT_ORDER,strict=True):
        order.append((family,learn,"learn"))
        order.extend((family,h,"holdout") for h in held)
    assert len(by_id)==9 and set(by_id)=={i for _,i,_ in order}
    return by_id,order

def remaining_case_plan(tasks, order, model, request_limit, prior_states):
    """Validate immutable prior receipts and remove their paired cases.

    A fresh experiment can never silently retry an admitted or uncertain case.
    If a family no longer has both a learning and held-out goal, omit it from
    this transfer experiment rather than invent a new comparison.
    """
    if not prior_states:
        return tasks, order, None
    attempted=set();proofs=[];used=0;ceiling=None;seen=set()
    for state in prior_states:
        state=state.resolve()
        if state in seen:
            raise ValueError("duplicate prior C5 authority")
        seen.add(state)
        directory=state/"c5-real-longitudinal"
        manifest_path=directory/"manifest.json";summary_path=directory/"summary.json"
        manifest=json.loads(manifest_path.read_text());summary=json.loads(summary_path.read_text())
        if (manifest.get("protocol")!="nofy.c5.real-longitudinal/v1"
                or manifest.get("model")!=model or manifest.get("arms")!=list(ARMS)
                or summary.get("continuity_rows")):
            raise RuntimeError("incompatible prior campaign or continuity admissions")
        normalized_tasks=json.loads(json.dumps(tasks))
        if not all(cid in normalized_tasks and task==normalized_tasks[cid] for cid,task in manifest["tasks"].items()):
            raise RuntimeError("prior C5 source/task changed")
        # The prior DB is opened explicitly read-only. Validate exactly the
        # terminal receipt census, not a previous estimate of usage.
        with sqlite3.connect((state/"authority/dispatch.sqlite3").as_uri()+"?mode=ro",uri=True) as db:
            receipts=db.execute("SELECT status,request_digest FROM attempt ORDER BY id").fetchall()
        statuses=dict(collections.Counter(status for status,_ in receipts))
        if ("admitted" in statuses or statuses!=summary["gateway"]["states"]
                or len(receipts)!=summary["gateway"]["admitted_attempts"]):
            raise RuntimeError("prior physical ledger and terminal summary disagree")
        intents=[]
        for entry in sorted(directory.glob("*.intent.json")):
            label=entry.name.removesuffix(".intent.json")
            arm,cid=label.split("-",1)
            if arm not in ARMS or cid not in manifest["tasks"]:
                raise RuntimeError("unknown prior admission intent")
            attempted.add(cid);intents.append(label)
        if not receipts or not intents:
            raise RuntimeError("prior C5 campaign has no admissible history")
        used+=len(receipts)
        if ceiling is None:
            ceiling=summary["gateway"]["request_limit"]
        proofs.append({"manifest_sha256":hashlib.sha256(manifest_path.read_bytes()).hexdigest(),
                       "summary_sha256":hashlib.sha256(summary_path.read_bytes()).hexdigest(),
                       "attempts":len(receipts),"states":statuses,"intents":intents,
                       "unknown_request_digests":[d for status,d in receipts if status in ("unknown","usage_unknown")]})
    if request_limit+used>ceiling:
        raise RuntimeError("new and prior C5 admissions exceed original campaign ceiling")
    remaining=[];excluded=[]
    for family in FAMILY_ORDER:
        candidates=[cid for fam,cid,_ in order if fam==family and cid not in attempted]
        if len(candidates)<2:
            excluded.extend({"family":family,"case":cid,"reason":"not enough fresh cases for paired learning and holdout"} for cid in candidates)
            continue
        remaining.extend((family,cid,"learn" if idx==0 else "holdout") for idx,cid in enumerate(candidates))
    if not remaining:
        raise RuntimeError("no independent C5 comparison remains")
    selected={cid:tasks[cid] for _,cid,_ in remaining}
    return selected,remaining,{"prior_authorities":proofs,"prior_attempts":used,
        "original_ceiling":ceiling,"excluded_admitted_pairs":sorted(attempted),
        "excluded_unpaired":excluded,"prior_unknown_replayed":False}

def continuity_specs(logs):
    ops=assemble(logs)
    expected={r["id"].removeprefix("ci-incident-"):r["expected"] for r in ops}
    files={f"{r['id'].removeprefix('ci-incident-')}-{name}":text for r in ops for name,text in r["files"].items()}
    sets={os_name:set(v["failed_before"]) for os_name,v in expected.items()}
    all_failed=set.intersection(*sets.values());any_failed=set.union(*sets.values())
    mixed=set.union(*(set(v["mixed_before"]) for v in expected.values()))
    confirmed=set.intersection(*(set(v["confirmed_recovered"]) for v in expected.values()))
    root={"all_three_failed_before":sorted(all_failed),"any_failed_before":sorted(any_failed),
        "exclusive_by_platform":{k:sorted(v-set.union(*(x for other,x in sets.items() if other!=k))) for k,v in sets.items()},
        "confirmed_all_three":sorted(confirmed),
        "failed_counts":{k:len(v) for k,v in sets.items()}}
    stricter={"unambiguous_all_three_failed":sorted(all_failed-mixed),"excluded_mixed":sorted(all_failed & mixed),
        "envelope_direct_all_three":sorted(set.intersection(*(set(v["direct_envelope"]) for v in expected.values()))),
        "child_identity_direct_all_three":sorted(set.intersection(*(set(v["direct_child_identity"]) for v in expected.values()))),
        "unattributed_any_platform":sorted(set.union(*(set(v["unattributed_before_failures"]) for v in expected.values()))),
        "confirmed_all_three":sorted(confirmed)}
    first={"id":"ci-cross-platform-original","prompt":"Independently reconcile the actual before/after CI evidence for linux, mac, win across all twelve files in this workspace. Any FAILED observation makes a test previously failed for that platform; after observations must all be ok to confirm recovery. Output only raw JSON: all_three_failed_before (sorted intersection), any_failed_before (sorted union), exclusive_by_platform (platform map of sorted test names failed only there), confirmed_all_three (sorted intersection of previously failed and recovered on all three), failed_counts (platform map of counts). Use actual sources and distinguish subprocess duplicate names. Do not modify evidence files.","expected":root,"approval_policy":"auto_approve_effects"}
    follow={"id":"ci-cross-platform-steered","prompt":"Revise the cross-platform audit with a stricter qualification: a previously failed name also observed ok on any before platform is mixed. Exclude from unambiguous_all_three_failed the mixed names in all_three_failed_before, and report those excluded as excluded_mixed. From the before diagnostics, list only exactly linked panic test names that are previously failed on each respective platform: envelope_direct_all_three (intersection for malformed checkpoint envelope), child_identity_direct_all_three (intersection for child recovery identity). Also report unattributed_any_platform (union of previously failed names having neither direct linked signature on at least one platform) and preserve confirmed_all_three from actual after data. Output only a raw JSON object with these six keys, each containing a sorted unique list. Recheck originals if uncertain.","expected":stricter,"approval_policy":"auto_approve_effects"}
    return files,[first,follow]

def write_fixture(path,content):
    with path.open("x",encoding="utf-8") as f:
        f.write(content);f.flush();os.fsync(f.fileno())

def tool_friction(events):
    calls={};failed=collections.Counter();missing=collections.Counter();repeats=0
    for raw in events:
        e=raw.get("event",raw);scope=(raw.get("scope") or {}).get("run_id")
        if e.get("type")=="tool_started":
            c=e.get("call",{});args=c.get("arguments")
            encoded=json.dumps(args,ensure_ascii=False,sort_keys=True,separators=(",",":"))
            argv=args.get("argv") if isinstance(args,dict) else None
            executable=argv[0] if isinstance(argv,list) and argv and isinstance(argv[0],str) else None
            calls[(scope,c.get("id"))]=(c.get("name"),digest(encoded),executable)
        if e.get("type")=="tool_completed":
            req=calls.get((scope,e.get("call_id")))
            result=e.get("result")
            val=result.get("value",{}) if isinstance(result,dict) else {}
            isfail=e.get("is_error") or isinstance(val,dict) and val.get("ok") is False
            if req and isfail:
                name,arg_digest,exe=req;key=(name,arg_digest)
                if failed[key]:repeats+=1
                failed[key]+=1
                error=val.get("error",{}) if isinstance(val,dict) else {}
                if name=="run_command" and exe and isinstance(error,dict) and error.get("code")=="spawn_failed":
                    msg=str(error.get("message",""))
                    if "errno 2" in msg or "No such file or directory" in msg:
                        missing[(scope,exe)]+=1
    return {"repeat_failed_exact_arguments":repeats,"distinct_failed_calls":len(failed),
        "unavailable_executable_errors":sum(missing.values()),
        "repeated_unavailable_executable":sum(n-1 for n in missing.values())}

def visible_workspace_contract(task):
    """Project declared, non-secret effect constraints; never expose verifier code."""
    paths=task.get("workspace",{}).get("readonly_paths",[])
    if not paths:
        return task
    return dict(task,input=task["input"]+"\nWorkspace effect constraints: these fixture paths are read-only and must remain unchanged (including generated files within directories): "+json.dumps(paths,ensure_ascii=False)+". You may read them. Keep requested changes in other paths.")

def definitive_scoring_decision(case, task):
    if not task.get("verifier"):
        return True
    if verifier_executed(case):
        return True
    # The independent native integrity gate can definitively reject a
    # completed candidate without invoking the verifier. That is a failed
    # business/contract observation, never a passed or unknown evaluation.
    receipt=case.get("verifier") or {}
    tampered=receipt.get("tampered_paths")
    declared=task.get("workspace",{}).get("readonly_paths",[])
    return (case.get("failure_class")=="verifier_tamper_rejected"
        and case.get("passed") is False and receipt.get("passed") is False
        and receipt.get("isolation_unavailable") is False
        and receipt.get("exit_code") is None and receipt.get("signal") is None
        and isinstance(tampered,list) and bool(tampered)
        and all(isinstance(path,str) and path in declared for path in tampered))

def perform(client,gateway,dep,task,out,scrub,write_once,arm,stage,family,*,observer_seconds=960):
    task=visible_workspace_contract(task)
    before=gateway.assert_open();label=f"{arm}-{task['id']}"
    payload={"protocol":"nofy.eval/v1","eval_id":label,"system":dep["system"],"program":"main",
        "candidate_release":dep["release"],"cases":[task],"change_policy":{"allowed_modules":[],
        "forbid_floor_changes":[],"forbid_new_resources":False},"use_baseline_cache":False,
        "approval_policy":"auto_approve_effects","thresholds":{"min_pass_rate":1.0}}
    write_once(out/(label+".intent.json"),{"eval_id":label,"release":dep["release"],"gateway_before":before,"stage":stage})
    start=time.monotonic()
    client.expect_ok(client.eval_run(payload),"submit real isolated goal")
    response,timeout=client.eval_poll_until_terminal(label,timeout_sec=observer_seconds)
    diagnostic=response.body
    case=client.eval_case_results(label).get(task["id"])
    if not case or not case.get("run_id"):raise RuntimeError("missing authoritative Eval case receipt")
    rid=case["run_id"];events=client.collect_run_events(rid);stats=measured_run_stats(client,rid,events);after=gateway.summary()
    physical=stats["budget_reconciliation"]["models"]
    physical_count=sum(len(m["physical_receipts"]) if m["physical_receipts"] else (m["transport_dispatches"] or 0) for m in physical)
    evidence={"ledger":stats["budget_accounting_error"]==0,
        "physical_dispatch":not any(m["physical_unknown"] for m in physical) and physical_count==after["admitted_attempts"]-before["admitted_attempts"] and physical_count>0,
        "confirmed_gateway":stats["confirmed_input_tokens"]==after["confirmed_input_tokens"]-before["confirmed_input_tokens"]
                            and stats["confirmed_output_tokens"]==after["confirmed_output_tokens"]-before["confirmed_output_tokens"],
        "closed":not any(after["states"].get(s,0) for s in ("unknown","usage_unknown","admitted")),
        "terminal":not timeout and diagnostic.get("verdict") in ("passed","rejected"),
        "verifier":verifier_executed(case) if task.get("verifier") else True,
        "scoring_decision":definitive_scoring_decision(case,task)}
    learning=observed_learning(events);friction=tool_friction(events)
    exact_output=True
    if task["assertions"].get("json_pointer_equals"):
        expected={k[1:]:v for k,v in task["assertions"]["json_pointer_equals"].items()}
        try:exact_output=json.loads(stats["final_output"])==expected
        except (TypeError,ValueError):exact_output=False
    row={"arm":arm,"family":family,"case":task["id"],"stage":stage,
        "passed":case["passed"] and exact_output and all(evidence.values()),
        "native_verdict":case["passed"],"exact_output":exact_output,"business_passed":case.get("business_passed"),
        "evidence":evidence,"wall_ms":int((time.monotonic()-start)*1000),
        "confirmed_tokens":stats["total_confirmed_tokens"],"physical_attempts":after["admitted_attempts"]-before["admitted_attempts"],
        "model_calls":stats["model_calls"],"subagents":len(stats["subagent_run_ids"]),"tool_calls":stats["tool_calls"],
        "tool_errors":stats["tool_errors"],"malformed_tool_calls":stats["malformed_tool_calls"],"human_questions":stats["human_gate_events"],
        "memory_retained":len(learning["retained"]),"memory_reads":len(learning["reads"]),**friction}
    record={"row":row,"diagnostic":diagnostic,"case_receipt":case,"run_trace":events,"run_stats":stats,
        "learning":learning,"gateway_before":before,"gateway_after":after}
    write_once(out/(label+".result.json"),scrub.scrub_obj(record));print(json.dumps(row,ensure_ascii=False),flush=True)
    if not all(evidence[k] for k in ("ledger","physical_dispatch","confirmed_gateway","closed","terminal","scoring_decision")) or learning["unsettled"]:
        raise RuntimeError("incomplete or uncertain execution; retain admitted records")
    if stage=="holdout" and learning["retained"]:
        raise RuntimeError("a frozen read-only holdout admitted a memory write")
    return row,record

def validate_memory_preflight(path):
    memory_smoke=json.loads(path.read_text())
    memory_rows={r["mode"]:r for r in memory_smoke["rows"]}
    if (not memory_smoke["valid"] or memory_smoke["paid_requests"]!=0
            or memory_smoke.get("cleanup",{}).get("remaining_orphans")!=0
            or set(memory_rows)!={"learn","holdout","cold"}
            or memory_rows["learn"]["retained"]!=1
            or memory_rows["holdout"]["retained"]!=0 or memory_rows["holdout"]["reads"]!=1
            or memory_rows["cold"]["retained"]!=0 or memory_rows["cold"]["reads"]!=1):
        raise RuntimeError("native experience preflight required")


def run_real_longitudinal(args,gateway,*,root,key_env,phase_dir,write_once,task_result):
    by_id,order=task_set(args.reference_root,args.ci_logs)
    continuity_files,continuity=continuity_specs(args.ci_logs)
    # No owner-approved paid provider until exact native verifier preflight.
    control=json.loads(args.native_preflight.read_text())
    if (not control["valid"] or control["paid_requests"]!=0 or len(control["rows"])!=12
            or control.get("manifest")!=control_manifest(args.reference_root)
            or len(control.get("ops_controls",[]))!=6 or control.get("ops_manifest")!=ops_control_manifest(args.ci_logs)
            or control.get("cleanup",{}).get("remaining_orphans")!=0):
        raise RuntimeError("six exact native parent/reference controls required; immutable fixture mismatch")
    validate_memory_preflight(args.memory_preflight)
    by_id,order,continuation=remaining_case_plan(by_id,order,gateway.model,args.request_limit,
        getattr(args,"prior_c5_state",[]))
    out=phase_dir(args.state_dir,"c5-real-longitudinal",{
        "protocol":"nofy.c5.real-longitudinal/v1","model":gateway.model,"preset_version":main_agent_preset_version(),
        "arms":ARMS,"order":order,"tasks":by_id,"continuity":continuity,"continuity_source_hashes":{p:digest(v) for p,v in continuity_files.items()},"preflight_sha256":hashlib.sha256(args.native_preflight.read_bytes()).hexdigest(),
        "memory_preflight_sha256":hashlib.sha256(args.memory_preflight.read_bytes()).hexdigest(),
        "continuation":continuation,
        "constraint_projection":"declared readonly_paths visible to both arms; verifier source and expected outputs not exposed",
        "semantics":"same official main; both arms have read-only memory for holdouts; retention possible only in experience training; independent failed training cannot transfer"})
    return run_paired_cases(args,gateway,root=root,key_env=key_env,write_once=write_once,
        task_result=task_result,out=out,by_id=by_id,order=order,
        continuity_files=continuity_files,continuity=continuity)

def run_paired_cases(args,gateway,*,root,key_env,write_once,task_result,out,by_id,order,
                     continuity_files,continuity,continuity_family="ci-incident",
                     project_prefix="c5",observer_seconds=960,continuity_seconds=900,
                     model_settings=None):
    """Shared paired execution, receipt and restart policy; corpus validation stays upstream."""
    if len({cid for _,cid,_ in order})!=len(order) or set(by_id)!={cid for _,cid,_ in order}:
        raise ValueError("campaign cases must have unique IDs and a complete order")
    active_families=tuple(dict.fromkeys(family for family,_,_ in order))
    scrub=SecretScrubber();scrub.register(gateway.token);hosts={};contexts={};rows=[];cleanup={};failure=None;skips=[];continued=[]
    try:
        # One isolated Host per arm; separate project-memory namespace per family.
        for arm in ARMS:
            m=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
                api_key_env=key_env,scrubber=scrub,concurrency=4,keep_state=True)
            hosts[arm]=m
            cli=NofyHttpClient(m.start(),m.token,scrubber=scrub)
            for family in active_families:
                identifier=f"{project_prefix}-{arm}-{family}"
                dep=deploy_main_agent_project(cli,project_id=identifier,system_name=identifier,
                    base_url=gateway.base_url,model=gateway.model,workspace_dir=m.omni_ws_dir,
                    has_api_key=True,api_key_ref=m.api_key_ref,extra_patch_ops=memory_ops(identifier,arm=="experience"),
                    settings_overrides={"max_concurrency":4,"allowed_tools":json.loads((root/"presets/main-agent/settings.schema.json").read_text())["properties"]["allowed_tools"]["default"]+["memory"],**(model_settings or {})})
                contexts[(arm,family)]={"dep":dep,"client":cli,"verified_training":None}
                write_once(out/(identifier+".host.json"),{"release":dep["release"],"state_dir":str(m.state_dir)})
        for i,(family,cid,stage) in enumerate(order):
            pair=ARMS if i%2==0 else tuple(reversed(ARMS))
            for arm in pair:
                ctx=contexts[(arm,family)]
                if stage=="holdout" and arm=="experience" and not ctx["verified_training"]:
                    skips.append({"family":family,"case":cid,"arm":arm,"reason":"learning task not independently accepted; do not expose its unverified memory"})
                    continue
                task=dict(by_id[cid]["task"])
                if stage=="learn":
                    task["input"]+=" Future related independent tasks may arise; if genuinely useful and writable experience is available, retain transferable lessons from actual successful or failed tool evidence, not unsupported assumptions about business correctness. It is optional and the task itself takes priority."
                else:
                    task["input"]+=" This is a fresh independent task. Prior project experience may be relevant or absent; use it only where it reduces work, and verify current source/evidence. Do not write project memory."
                row,_=perform(ctx["client"],gateway,ctx["dep"],task,out,scrub,write_once,arm,stage,family,observer_seconds=observer_seconds)
                rows.append(row)
                if stage=="learn":
                    ctx["verified_training"]=row["passed"]
                    if arm=="experience" and row["passed"]:
                        ctx["dep"]=readonly_release(ctx["client"],ctx["dep"])
                        write_once(out/(f"{arm}-{family}.holdout.json"),{"release":ctx["dep"]["release"],"retained":row["memory_retained"],"accepted_training":True})
                # Hard-restart each Host after all first learning goals is
                # not necessary for every case; perform at family boundary
                # following verified training and reconnect every project.
            if stage=="learn":
                for arm,m in hosts.items():
                    start=time.monotonic()
                    cli=NofyHttpClient(m.restart(hard_kill=True),m.token,scrubber=scrub)
                    for fam in active_families:contexts[arm,fam]["client"]=cli
                    write_once(out/(f"{arm}-{family}.restart.json"),{"host_starts":m.start_count,"hard_kill":True,"wall_ms":int(1000*(time.monotonic()-start))})
        for arm in ARMS:
            if not continuity:
                continue
            family=continuity_family
            if family not in active_families:
                skips.extend({"family":family,"arm":arm,"case":q["id"],"reason":"no fresh paired CI learning family"} for q in continuity)
                continue
            ctx=contexts[arm,family];m=hosts[arm]
            if arm=="experience" and not ctx["verified_training"]:
                skips.extend({"family":family,"arm":arm,"case":q["id"],"reason":"unverified learning"} for q in continuity)
                continue
            for filename,content in continuity_files.items():
                write_fixture(m.omni_ws_dir/filename,content)
            session=None
            for idx,q in enumerate(continuity):
                restart_ms=0
                if idx:
                    start=time.monotonic()
                    ctx["client"]=NofyHttpClient(m.restart(hard_kill=True),m.token,scrubber=scrub)
                    restart_ms=int(1000*(time.monotonic()-start))
                record=task_result(ctx["client"],gateway,dict(q,id=f"{arm}-{q['id']}",timeout_sec=continuity_seconds),ctx["dep"],out,scrub,session_id=session)
                session=record["session_id"]
                stats=record["stats"]
                row={"arm":arm,"family":family,"case":q["id"],"stage":"continuity","passed":record["passed"],"checks":record["checks"],
                    "wall_ms":record["wall_ms"],"confirmed_tokens":stats["total_confirmed_tokens"],"model_calls":stats["model_calls"],
                    "tool_errors":stats["tool_errors"],"human_questions":stats["human_gate_events"],"subagents":len(stats["subagent_run_ids"]),
                    "hard_restart_before":bool(idx),"restart_wall_ms":restart_ms,
                    "physical_attempts":record["gateway_after"]["admitted_attempts"]-record["gateway_before"]["admitted_attempts"],
                    "malformed_tool_calls":stats["malformed_tool_calls"],**tool_friction(record["events"])}
                continued.append(row)
                if not all(record["checks"].get(k,False) for k in ("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway")):
                    raise RuntimeError("continuous experiment lacks complete execution evidence")
            # Verify business evidence files have not been altered.
            if any((m.omni_ws_dir/f).read_text()!=text for f,text in continuity_files.items()):
                raise RuntimeError("continuity evidence files changed")
    except Exception as error:
        failure=scrub.scrub_text(str(error))
    finally:
        for arm,m in hosts.items():cleanup[arm]=m.cleanup()
    result={"complete":failure is None and len(rows)+len(continued)+len(skips)==len(order)*2+len(continuity)*2,
        "failure":failure,"rows":rows,"continuity_rows":continued,"not_admitted":skips,"gateway":gateway.summary(),"cleanup":cleanup}
    write_once(out/"summary.json",scrub.scrub_obj(result))
    print(json.dumps({"complete":result["complete"],"rows":len(rows),"continuity":len(continued),"not_admitted":len(skips),"gateway":result["gateway"],"failure":failure},ensure_ascii=False),flush=True)
    return 0 if result["complete"] else 1