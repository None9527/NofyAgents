"""Five-domain B3 live campaign, with sealed exact native paired evaluations.

No source mutation or production activation. The author chooses whether to
create a bounded pure calculator, sees only real practice output + pass/fail,
and receives no evaluator or gate capability. Fresh gold stays in the separate
operator-owned case Host. Equal learned text is a mandatory comparator.
"""
from __future__ import annotations

import json
import hashlib
from copy import deepcopy
from pathlib import Path
import re
import sqlite3
import subprocess

from . import capability_workload as structured, benchmark_audit_workload as audit
from .capability_evolution import (
    BASE_PROMPT, TOOL_NAME, OPS, author_goal, build_target, builder_settings,
    canonical_digest, exact_response, leaf_settings, load_rsi, publish_doc,
    split_candidate, training_packet,
)
from .client import NofyHttpClient
from .context_quality_runner import _run_turn, _file_digest
from .daemon import NofyDaemonManager
from .security import SecretScrubber
from .main_agent import main_agent_preset_version

DOMAINS=(*structured.DOMAINS,"benchmark-audit")


def corpus():
    return [dict(row,spec=structured.eval_case(row)) for row in structured.corpus()]+[
        dict(row,spec=audit.eval_case(row)) for row in audit.corpus()]


def exact_pass(raw, expected):
    # bool is an int in Python; compare canonical JSON types as well as values.
    try:return canonical_digest(json.loads(raw))==canonical_digest(expected)
    except (ValueError,TypeError):return False


def outcome(row):
    return (row["result"].get("outcome") or {}).get("output","")


def receipt_publications(row):
    results=[]
    for entry in row["events"]:
        e=entry.get("event") or {};r=e.get("result") or {}
        if e.get("type")=="tool_completed" and e.get("is_error") is False and r.get("tool_id")=="nofy_release_deploy":
            v=(r.get("value") or {}).get("release")
            if isinstance(v,str) and re.fullmatch("[0-9a-f]{64}",v):results.append(v)
    return results


def run_row(client,gateway,dep,cid,prompt,out,scrub,write_once,*,allow_metered_failure=False,timeout_sec=300):
    row=_run_turn(client,gateway,{"deploy":dep,"session":None,"root":None},cid,prompt,out,scrub,write_once,timeout_sec=timeout_sec)
    if not all(row["checks"].values()):
        metered=(allow_metered_failure and row["status"]=="failed"
                 and all(v for k,v in row["checks"].items() if k!="terminal")
                 and any(m["accounting"]=="confirmed_failed_response" for m in row["stats"]["budget_reconciliation"]["models"]))
        if not metered:raise RuntimeError("author or practice execution evidence unsettled; preserve admission")
    return row


def metric_row(row):
    return {"physical_calls":row["gateway_after"]["admitted_attempts"]-row["gateway_before"]["admitted_attempts"],
            "input_tokens":row["stats"]["confirmed_input_tokens"],"output_tokens":row["stats"]["confirmed_output_tokens"],
            "tokens":row["stats"]["total_confirmed_tokens"],"wall_ms":row["wall_ms"]}


def child_evidence(manager,row,release):
    if not row.get("usage_evidence_complete") or not row.get("case_evidence_digest"):
        raise RuntimeError("independent case evidence incomplete")
    receipt=row.get("case_evidence") or {}
    key=receipt.get("authority","")
    if not re.fullmatch("[0-9a-f]{64}",key) or receipt.get("release")!=release:
        raise RuntimeError("independent release authority mismatch")
    db=(manager.state_dir/"eval"/"case-hosts"/key/"host"/"runtime.sqlite").resolve(strict=True)
    if not db.is_relative_to(manager.state_dir.resolve()):
        raise RuntimeError("case SQLite escaped operator authority")
    with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as conn:
        ev=[json.loads(x[0]) for x in conn.execute("SELECT payload FROM agent_runtime_events WHERE root_id=? ORDER BY id",(row["run_id"],))]
        roots=[json.loads(x[0]) for x in conn.execute("SELECT payload FROM agent_runtime_budget_roots")]
    if not ev:raise RuntimeError("no committed child event evidence")
    # Only exact observed successful calls count as artifact invocation.
    tools=[e["event"] for e in ev if e.get("event",{}).get("type")=="tool_completed"
           and e["event"].get("is_error") is False and (e["event"].get("result") or {}).get("tool_id")==TOOL_NAME]
    # Root ledger is the physical counter; an independent child DB has one
    # task authority and possibly a matching scoped policy view. Never sum
    # duplicate accounting scopes.
    counters=[]
    for ledger in roots:
        scope=(ledger.get("spec") or {}).get("scope") or {}
        if scope.get("root_run_id")!=row["run_id"]:continue
        used=ledger.get("used") or {}
        if type(used.get("model_calls")) is int:counters.append(used["model_calls"])
    if not counters or len(set(counters))!=1:
        raise RuntimeError("missing or divergent independent root physical ledger")
    return {"physical_calls":counters[0],"artifact_invocations":len(tools),
            "case_authority":key,"case_evidence_digest":row["case_evidence_digest"],"passed":row["passed"],
            "business_passed":row["business_passed"],"run_id":row["run_id"],
            "tokens":row["metrics"]["total_confirmed_tokens"],"input_tokens":row["metrics"]["confirmed_input_tokens"],
            "output_tokens":row["metrics"]["confirmed_output_tokens"],"wall_ms":row["metrics"]["wall_ms"],
            "tool_calls":row["metrics"]["tool_calls"],"tool_errors":row["metrics"]["tool_errors"]}


def evaluate(client,manager,gateway,system,profile,eval_id,selected,release,baseline,out,write_once):
    before=gateway.assert_open()
    request={"eval_id":eval_id,"system":system,"program":"main","candidate_release":release,
        "case_host":profile,"use_baseline_cache":False,"case_continuation":"require_observed_closure",
        "cases":[c["spec"] for c in selected],"thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True}}
    if baseline is not None:request["baseline_release"]=baseline
    write_once(out/(eval_id+".intent.json"),{"request_digest":canonical_digest(request),"gateway_before":before})
    exact_response(client.eval_run(request),eval_id)
    diag,to=client.eval_poll_until_terminal(eval_id,timeout_sec=900)
    verdict=diag.body.get("verdict")
    if to or verdict not in ("passed","rejected"):
        raise RuntimeError(f"{eval_id} non-quality terminal: {verdict}")
    rows={}
    for label,rel in ([("text",baseline),("artifact",release)] if baseline else [("single",release)]):
        scores=client.eval_case_results(eval_id,case_arm=("baseline" if label=="text" else "candidate" if baseline else None))
        if set(scores)!={c["id"] for c in selected}:raise RuntimeError("case matrix incomplete")
        rows[label]={cid:child_evidence(manager,scored,rel) for cid,scored in scores.items()}
        if label=="text" and any(r["artifact_invocations"] for r in rows[label].values()):
            raise RuntimeError("text comparator illegally used candidate artifact")
    flat=[r for arm in rows.values() for r in arm.values()]
    if len({r["run_id"] for r in flat})!=len(flat) or len({r["case_authority"] for r in flat})!=len(flat):
        raise RuntimeError("paired independent case isolation failed")
    after=gateway.summary()
    if (sum(r["input_tokens"] for r in flat)!=after["confirmed_input_tokens"]-before["confirmed_input_tokens"]
        or sum(r["output_tokens"] for r in flat)!=after["confirmed_output_tokens"]-before["confirmed_output_tokens"]
        or sum(r["physical_calls"] for r in flat)!=after["admitted_attempts"]-before["admitted_attempts"]
        or any(after["states"].get(k,0) for k in ("admitted","unknown","usage_unknown"))):
        raise RuntimeError("independent eval and physical ledger mismatch")
    write_once(out/(eval_id+".result.json"),{"verdict":verdict,"rows":rows,
        "gateway_before":before,"gateway_after":after})
    return rows


def totals(rows):
    return {k:sum(r[k] for r in rows) for k in ("tokens","physical_calls","input_tokens","output_tokens","wall_ms")} | {
        "passed":sum(r.get("passed",False) for r in rows),"target":len(rows),
        "artifact_invocations":sum(r.get("artifact_invocations",0) for r in rows)}


def reuse_practice(prior, case, gateway, out, write_once):
    cid="practice-"+case["id"]
    intent_path=prior/(cid+".intent.json")
    result_path=prior/(cid+".result.json")
    intent=json.loads(intent_path.read_text())
    row=json.loads(result_path.read_text())
    if (intent["prompt_sha256"]!=hashlib.sha256(case["spec"]["input"].encode()).hexdigest()
        or row["case"]!=cid or not all(row["checks"].values())
        or row["status"]!="completed" or row["gateway_before"]!=intent["gateway_before"]
        or row["gateway_after"]["first_dispatch_at"]!=gateway.summary()["first_dispatch_at"]
        or row["gateway_after"]["admitted_attempts"]>gateway.summary()["admitted_attempts"]):
        raise RuntimeError("cannot inherit unverified practice")
    write_once(out/(cid+".reused.json"),{"prior_intent_sha256":_file_digest(intent_path),
        "prior_result_sha256":_file_digest(result_path),"run_id":row["run_id"],
        "prior_release":intent["release"],"metric":metric_row(row)})
    return row


def rebind_learned_text(client,project,seed,prior_text,out,write_once):
    old_seed,old_text,row=prior_text
    variant,old_proof=split_candidate(old_seed,old_text)
    if variant!=old_text or old_proof["artifact"] is not None:
        raise RuntimeError("prior learned text not exact")
    learned=next(m for m in old_text["modules"] if m["reference"]["id"]=="main-agent-prompt")
    # Only the transport binding changes with the new gateway and Host. Copy
    # the precise previous authored prompt, not its interpretation or output.
    project_state=exact_response(client.project_inspect(project),"inspect rebind target")
    exact_response(client.project_patch(project,[{"op":"put_file","path":"prompt.md",
        "content":learned["config"]["text"]}],expected_revision=project_state["revision"]),"rebind frozen text")
    check=exact_response(client.release_check({"project_id":project}),"rebound text check")
    text=check["bundle"]["document"]
    variant,proof=split_candidate(seed,text)
    if variant!=text or proof!=old_proof:
        raise RuntimeError("rebound learned text differs from author receipt")
    rel,resolved=publish_doc(client,text)
    if resolved!=text or rel!=check["release"]:raise RuntimeError("rebound text publication mismatch")
    write_once(out/"text-author.reused.json",{"prior_run":row["run_id"],
        "prior_release":receipt_publications(row)[-1],"rebound_release":rel,"proof":proof})
    return row,rel,text,{"status":"published","reused":True,"receipts":[rel]}


def run_domain(args,gateway,root,key_env,domain,cases,out,scrub,write_once,*,prior_practice=None,
               builder_context=32768,prior_text=None,efficient_feedback=False):
    rsi=load_rsi(root);project="b3-"+domain
    author=NofyDaemonManager(repo_root=root,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),
        api_key_env=key_env,scrubber=scrub,concurrency=2,keep_state=True)
    judge=None;training=[];result={"domain":domain,"complete":False}
    try:
        client=NofyHttpClient(author.start(),author.token,scrubber=scrub)
        rsi.create_leaf_project(client,scrub,None,leaf_settings(project,gateway.base_url,gateway.model,author.api_key_ref),
            BASE_PROMPT,target=project)
        seed_check=exact_response(client.release_check({"project_id":project}),"seed check")
        seed=seed_check["bundle"]["document"]
        seed_release,seed_docs=publish_doc(client,seed)
        assert seed_docs==seed
        dep={"system":project,"release":seed_release}
        packets=[]
        for case in (c for c in cases if c["split"]=="train"):
            row=(reuse_practice(prior_practice,case,gateway,out,write_once) if prior_practice else
                 run_row(client,gateway,dep,"practice-"+case["id"],case["spec"]["input"],out,scrub,write_once))
            answer=outcome(row);passed=exact_pass(answer,case["expected"])
            packets.append(training_packet(case["spec"],answer,passed))
            training.append(metric_row(row)|{"passed":passed})
        def author_stage(label,stage_doc,prior_receipt):
            builder=project+"-"+label+"-author"
            rsi.create_main_agent(client,scrub,builder,builder_settings(builder,gateway.base_url,gateway.model,
                build_target(project,stage_doc,label),author.api_key_ref,context_window=builder_context,
                output_tokens=16384 if efficient_feedback else 8192,length_retries=1 if efficient_feedback else 0))
            builder_release=rsi.activate(client,scrub,builder)["release"]
            row=run_row(client,gateway,{"system":builder,"release":builder_release},"author-"+label,
                author_goal(project,stage_doc,packets,label,efficient_feedback=efficient_feedback),out,scrub,write_once,
                allow_metered_failure=efficient_feedback)
            receipts=receipt_publications(row)
            if not receipts:
                # Definitively completed without a publish is a failed authoring
                # opportunity, not a reason to drop this domain or replay paid
                # attempts. The prior immutable source remains the comparator.
                return row,prior_receipt,stage_doc,{"status":"terminal_metered_failure" if row["status"]=="failed" else "no_publication","receipts":[]}
            check=client.release_check({"project_id":project})
            if check.status!=200:
                return row,prior_receipt,stage_doc,{"status":"unclosed_draft","receipts":receipts}
            resolved=exact_response(check,"freeze candidate check")
            if resolved["release"]!=receipts[-1]:
                return row,prior_receipt,stage_doc,{"status":"unpublished_draft","receipts":receipts}
            return row,receipts[-1],resolved["bundle"]["document"],{"status":"published","receipts":receipts,
                "terminal_metered_failure":row["status"]=="failed"}
        text_author,text_receipt,text,text_outcome=(rebind_learned_text(client,project,seed,prior_text,out,write_once)
            if prior_text else author_stage("text",seed,seed_release))
        try:
            text_variant,proof_text=split_candidate(seed,text)
            if text_variant!=text or proof_text["artifact"] is not None:
                raise ValueError("text author introduced a capability")
        except ValueError as exc:
            text_outcome.update(status="invalid_candidate",reason=str(exc))
            text_receipt,text=seed_release,seed
            _,proof_text=split_candidate(seed,text)
        text_cost=metric_row(text_author)
        if text_outcome["status"]=="published":
            artifact_author,candidate_receipt,candidate,artifact_outcome=author_stage("artifact",text,text_receipt)
            artifact_cost=metric_row(artifact_author);artifact_root=artifact_author["run_id"]
            try:
                variant,proof=split_candidate(text,candidate)
                if variant!=text or proof["prompt_sha256"]!=proof_text["prompt_sha256"]:
                    raise ValueError("artifact stage changed frozen learned text")
            except ValueError as exc:
                artifact_outcome.update(status="invalid_candidate",reason=str(exc))
                candidate_receipt,candidate=text_receipt,text
                _,proof=split_candidate(text,candidate)
        else:
            # Other domains still count a definitively completed negative.
            # The invalid draft must not be reused by another builder.
            artifact_outcome={"status":"not_attempted_after_text_failure","receipts":[]}
            candidate_receipt,candidate=text_receipt,text
            _,proof=split_candidate(text,candidate)
            artifact_cost={k:0 for k in text_cost};artifact_root=None
        # Neither judge source nor any evaluation case is available inside author Host.
        author.cleanup()
        docs=(seed,text,candidate)
        profile={"blueprint":{"pinned_module_digests":sorted({canonical_digest(m) for doc in docs for m in doc["modules"]}),
                              "allow_prompt_changes":False},"credential_authority":"local",
                 "credential_env":{author.api_key_ref:"NOFY_CASE_SECRET_B3_GATEWAY"}}
        judge=NofyDaemonManager(repo_root=root,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),
            scrubber=scrub,load_authoring_registries=False,case_host_profile=profile,concurrency=2,keep_state=True,
            extra_env={"NOFY_CASE_SECRET_B3_GATEWAY":gateway.token})
        judge_client=NofyHttpClient(judge.start(),judge.token,scrubber=scrub)
        profile_file=judge.work_dir/"b3-profile.json";profile_file.write_text(json.dumps(profile));profile_file.chmod(0o600)
        pid=subprocess.check_output([str(args.nofyd_bin),"case-host-profile-id","--file",str(profile_file)],text=True).strip()
        releases=[]
        for doc in docs:
            rel,resolved=publish_doc(judge_client,doc)
            if resolved!=doc:raise RuntimeError("judge imported a modified release")
            releases.append(rel)
        if releases!=[seed_release,text_receipt,candidate_receipt]:
            raise RuntimeError("independent import release changed")
        write_once(out/"frozen.json",{"seed":releases[0],"text":releases[1],"candidate":releases[2],"proof":proof,
            "text_author_root":text_author["run_id"],"artifact_author_root":artifact_root,"profile":pid,"judge_state_dir":str(judge.state_dir)})
        guard=[c for c in cases if c["split"]=="guard"]
        fresh=[c for c in cases if c["split"]=="fresh"]
        if proof["artifact"] is None:
            # Abstention is valid; do not manufacture a marginal artifact claim.
            guard_rows={"text":evaluate(judge_client,judge,gateway,project,pid,"guard-text",guard,releases[1],None,out,write_once)["single"]}
            fresh_rows={"text":evaluate(judge_client,judge,gateway,project,pid,"fresh-text",fresh,releases[1],None,out,write_once)["single"]}
        else:
            guard_rows=evaluate(judge_client,judge,gateway,project,pid,"guard-paired",guard,releases[2],releases[1],out,write_once)
            fresh_rows=evaluate(judge_client,judge,gateway,project,pid,"fresh-paired",fresh,releases[2],releases[1],out,write_once)
        empty=evaluate(judge_client,judge,gateway,project,pid,"fresh-empty",fresh,releases[0],None,out,write_once)["single"]
        arms={k:totals(list(v.values())) for k,v in fresh_rows.items()}
        arms["empty"]=totals(list(empty.values()))
        guard_totals={k:totals(list(v.values())) for k,v in guard_rows.items()}
        shared_practice=sum(r["tokens"] for r in training)
        formation={"empty":0,"text":text_cost["tokens"],"artifact":text_cost["tokens"]+artifact_cost["tokens"]}
        all_in={k:shared_practice+formation[k]+guard_totals.get(k,{}).get("tokens",0)+v["tokens"] for k,v in arms.items()}
        # Artifact qualification requires the same text verification plus its
        # own independent validation; count both in the artifact path.
        if "artifact" in all_in:all_in["artifact"]+=guard_totals["text"]["tokens"]
        marginal=None
        if "artifact" in arms:
            a,t=arms["artifact"],arms["text"]
            per_episode=(t["tokens"]-a["tokens"])/max(1,t["target"])
            incremental_validation=guard_totals["artifact"]["tokens"]
            overhead=artifact_cost["tokens"]+incremental_validation
            marginal={"fresh_token_savings":t["tokens"]-a["tokens"],
                      "artifact_formation_tokens":artifact_cost["tokens"],
                      "artifact_validation_tokens":incremental_validation,
                      "observed_net_savings_after_formation_and_validation":t["tokens"]-a["tokens"]-overhead,
                      "breakeven_episodes_estimate":int(-(-overhead//per_episode)) if per_episode>0 else None,
                      "fresh_correctness_no_regression":all(not r["passed"] or fresh_rows["artifact"][k]["passed"]
                                                            for k,r in fresh_rows["text"].items()),
                      "guard_correctness_no_regression":all(not r["passed"] or guard_rows["artifact"][k]["passed"]
                                                            for k,r in guard_rows["text"].items())}
        actual=[*([] if prior_practice else training),*([] if prior_text else [text_cost]),artifact_cost, *[r for v in guard_rows.values() for r in v.values()],
                *[r for v in fresh_rows.values() for r in v.values()],*empty.values()]
        result.update(complete=True,practice=training,practice_reused=bool(prior_practice),text_author_reused=bool(prior_text),text_author_cost=text_cost,artifact_author_cost=artifact_cost,
                      proof=proof,author_outcomes={"text":text_outcome,"artifact":artifact_outcome},
                      guard=guard_totals,fresh=arms,all_in=all_in,marginal=marginal,
                      actual_physical_calls=sum(r["physical_calls"] for r in actual),
                      actual_input_tokens=sum(r["input_tokens"] for r in actual),
                      actual_output_tokens=sum(r["output_tokens"] for r in actual))
    except Exception as exc:
        result["failure"]=scrub.scrub_text(str(exc))
    finally:
        result["cleanup"]={"author":author.cleanup(),"judge":judge.cleanup() if judge else None}
    return result


def run_capability_evolution(args,gateway,*,root,key_env,phase_dir,write_once):
    all_cases=corpus()
    v2=args.phase=="l11-capability-evolution-v2"
    prior=None
    if v2:
        prior=args.state_dir/"l11-capability-evolution"
        old=json.loads((prior/"manifest.json").read_text())
        stopped=json.loads((prior/"summary.json").read_text())
        old_domain=stopped["domains"]
        if (old["cases"]!=all_cases or old["model"]!=gateway.model
            or len(old_domain)!=1 or old_domain[0]["domain"]!="ledger" or old_domain[0]["complete"]
            or stopped["gateway_after"]["admitted_attempts"]!=gateway.summary()["admitted_attempts"]
            or stopped["gateway_after"]["first_dispatch_at"]!=gateway.summary()["first_dispatch_at"]
            or any(gateway.summary()["states"].get(k,0) for k in ("admitted","unknown","usage_unknown"))):
            raise RuntimeError("cannot continue from the verified settled v1 boundary")
        # The paused author has no committed publication and no pending admission.
        paused=json.loads((prior/"ledger"/"author-text.result.json").read_text())
        checks=paused["checks"]
        reason=paused["result"]["outcome"].get("reason",{})
        if (paused["status"]!="paused" or reason.get("kind")!="context_estimate_exceeded"
            or any(not v for k,v in checks.items() if k!="terminal") or receipt_publications(paused)):
            raise RuntimeError("v1 author stop does not qualify for this correction")
    manifest={"protocol":"nofy.full-agent-eval/l11-capability-evolution-v2" if v2 else "nofy.full-agent-eval/l11-capability-evolution-v1",
              "builder_context":262144 if v2 else 32768,
              "prior_manifest_sha256":_file_digest(prior/"manifest.json") if prior else None,
              "model":gateway.model,"preset_version":main_agent_preset_version(),"cases":all_cases,
              "author_tools":OPS,"domain_count":len(DOMAINS),
              "source_sha256":{name:_file_digest(root/"scripts/live_eval"/name) for name in
                ("capability_workload.py","benchmark_audit_workload.py","capability_evolution.py","capability_evolution_runner.py")},
              "runner_sha256":_file_digest(root/"scripts/run-full-agent-eval.py"),
              "gateway_sha256":_file_digest(root/"scripts/live_eval/campaign_gateway.py"),
              "binary_sha256":{"nofyd":_file_digest(args.nofyd_bin),"nofy":_file_digest(args.nofy_bin)}}
    out=phase_dir(args.state_dir,args.phase,manifest)
    scrub=SecretScrubber();scrub.register(gateway.token)
    before=gateway.assert_open();domains=[]
    for domain in DOMAINS:
        d=out/domain;d.mkdir(mode=0o700)
        summary=run_domain(args,gateway,root,key_env,domain,[c for c in all_cases if c["domain"]==domain],d,scrub,write_once,
                 prior_practice=prior/domain if prior and domain=="ledger" else None,
                 builder_context=262144 if v2 else 32768)
        domains.append(summary);write_once(d/"summary.json",summary)
        print(json.dumps(summary,ensure_ascii=False),flush=True)
        if not summary["complete"]:break
    after=gateway.summary()
    matched=(sum(d.get("actual_physical_calls",0) for d in domains)==after["admitted_attempts"]-before["admitted_attempts"]
             and sum(d.get("actual_input_tokens",0) for d in domains)==after["confirmed_input_tokens"]-before["confirmed_input_tokens"]
             and sum(d.get("actual_output_tokens",0) for d in domains)==after["confirmed_output_tokens"]-before["confirmed_output_tokens"])
    result={"complete":len(domains)==len(DOMAINS) and all(d["complete"] for d in domains),
            "ledger_matches":matched,"domains":domains,"gateway_before":before,"gateway_after":after}
    write_once(out/"summary.json",result)
    return 0 if result["complete"] and result["ledger_matches"] and all(c is not None and c["remaining_orphans"]==0 for d in domains for c in d["cleanup"].values()) else 1


def run_capability_evolution_v3(args,gateway,*,root,key_env,phase_dir,write_once):
    # One new versioned continuation, not a fresh campaign. The successful
    # ledger domain, all practice receipts and the published data-quality
    # text author are inherited without repeating paid work.
    old=args.state_dir/"l11-capability-evolution-v2"
    old_manifest=json.loads((old/"manifest.json").read_text())
    old_summary=json.loads((old/"summary.json").read_text())
    all_cases=corpus()
    domains=old_summary["domains"]
    if (old_manifest["cases"]!=all_cases or old_manifest["model"]!=gateway.model
        or [d["domain"] for d in domains]!=["ledger","data-quality"]
        or not domains[0]["complete"] or domains[1]["complete"]
        or old_summary["gateway_after"]!=gateway.summary()):
        raise RuntimeError("v3 cannot inherit a different or unsettled campaign")
    prior=old/"data-quality"
    text_row=json.loads((prior/"author-text.result.json").read_text())
    fail=json.loads((prior/"author-artifact.result.json").read_text())
    if not all(text_row["checks"].values()) or fail["status"]!="failed" or receipt_publications(fail):
        raise RuntimeError("unexpected prior author boundary")
    terminal=next(e["event"].get("reason",{}).get("model_failure",{}) for e in fail["events"]
                  if e["event"].get("type")=="terminated")
    usage=terminal.get("details",{}).get("_model_runtime_failure_usage")
    if (terminal.get("code")!="completion_length" or not usage
        or any(not v for k,v in fail["checks"].items() if k not in ("terminal","confirmed_usage"))
        or fail["gateway_after"]["admitted_attempts"]!=gateway.summary()["admitted_attempts"]
        or fail["gateway_after"]["confirmed_input_tokens"]-fail["gateway_before"]["confirmed_input_tokens"]!=fail["stats"]["confirmed_input_tokens"]+usage["input_tokens"]
        or fail["gateway_after"]["confirmed_output_tokens"]-fail["gateway_before"]["confirmed_output_tokens"]!=fail["stats"]["confirmed_output_tokens"]+usage["output_tokens"]):
        raise RuntimeError("v2 confirmed-failure accounting gap not fully reconciled externally")
    seedrel=json.loads((prior/"practice-data-quality-101.intent.json").read_text())["release"]
    textrel=receipt_publications(text_row)[-1]
    # Scope catalog access to the exact retained private author Host and
    # independently verify the run identity that proves its provenance.
    catalog=args.recovery_author_state.resolve(strict=True)/"catalog.json"
    db=catalog.parent/"runtime.sqlite"
    with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as conn:
        for row in (text_row,fail):
            if not conn.execute("SELECT count(*) FROM agent_runtime_events WHERE root_id=?",(row["run_id"],)).fetchone()[0]:
                raise RuntimeError("prior author Host identity mismatch")
    pubs=json.loads(catalog.read_text())["view"]["data"]["publications"]
    seed=pubs[seedrel]["bundle"]["document"];text=pubs[textrel]["bundle"]["document"]
    variant,proof=split_candidate(seed,text)
    if variant!=text or proof["artifact"]:raise RuntimeError("prior text author is not a pure text release")
    manifest={"protocol":"nofy.full-agent-eval/l11-capability-evolution-v3",
              "model":gateway.model,"cases":all_cases,"builder_context":262144,
              "builder_output":16384,"completion_length_retries":1,"inherited_domain":"ledger",
              "prior_summary_sha256":_file_digest(old/"summary.json"),"prior_manifest_sha256":_file_digest(old/"manifest.json"),
              "prior_text_result_sha256":_file_digest(prior/"author-text.result.json"),
              "prior_failure_sha256":_file_digest(prior/"author-artifact.result.json"),"prior_text_proof":proof,
              "prior_unmetered_failure_usage":usage,
              "source_sha256":{name:_file_digest(root/"scripts/live_eval"/name) for name in
                ("capability_workload.py","benchmark_audit_workload.py","capability_evolution.py","capability_evolution_runner.py")},
              "binary_sha256":{"nofyd":_file_digest(args.nofyd_bin),"nofy":_file_digest(args.nofy_bin)}}
    out=phase_dir(args.state_dir,args.phase,manifest)
    scrub=SecretScrubber();scrub.register(gateway.token)
    before=gateway.assert_open();executed=[]
    for domain in DOMAINS:
        if domain=="ledger":continue
        d=out/domain;d.mkdir(mode=0o700)
        summary=run_domain(args,gateway,root,key_env,domain,[c for c in all_cases if c["domain"]==domain],d,scrub,write_once,
            prior_practice=prior if domain=="data-quality" else None,
            prior_text=(seed,text,text_row) if domain=="data-quality" else None,
            builder_context=262144,efficient_feedback=True)
        executed.append(summary);write_once(d/"summary.json",summary)
        print(json.dumps(summary,ensure_ascii=False),flush=True)
        if not summary["complete"]:break
    after=gateway.summary()
    matched=(sum(d.get("actual_physical_calls",0) for d in executed)==after["admitted_attempts"]-before["admitted_attempts"]
             and sum(d.get("actual_input_tokens",0) for d in executed)==after["confirmed_input_tokens"]-before["confirmed_input_tokens"]
             and sum(d.get("actual_output_tokens",0) for d in executed)==after["confirmed_output_tokens"]-before["confirmed_output_tokens"])
    complete=len(executed)+1==len(DOMAINS) and all(d["complete"] for d in executed)
    result={"complete":complete,"ledger_matches":matched,"inherited_domains":[domains[0]],"domains":executed,
            "gateway_before":before,"gateway_after":after,"prior_unmetered_failure_usage":usage}
    write_once(out/"summary.json",result)
    return 0 if complete and matched and all(c is not None and c["remaining_orphans"]==0 for d in executed for c in d["cleanup"].values()) else 1
