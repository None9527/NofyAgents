"""B4.2: sealed real-model routing experiment; independently score every admitted case."""
from __future__ import annotations
import json, sqlite3, subprocess, time
from pathlib import Path
from .capability_evolution import (BASE_PROMPT, TOOL_NAME, author_goal, build_target, builder_settings,
    canonical_digest, exact_response, leaf_settings, load_rsi, publish_doc, split_candidate, training_packet)
from .capability_evolution_runner import exact_pass, outcome, receipt_publications, run_row, metric_row, child_evidence, totals
from .verified_evolution import direct_build_target, verified_author_goal, validate_direct, observe_patch, verify_observe
from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .security import SecretScrubber
from . import routing_workload
COUNTERS=(("physical_calls","admitted_attempts"),("input_tokens","confirmed_input_tokens"),("output_tokens","confirmed_output_tokens"))

def author_wait(gateway):
    # Harness observation watchdog only, not a Main Agent round or token cap.
    deadline=gateway.summary().get("deadline")
    return max(1,min(1800,deadline-time.time())) if deadline else 1800

def case_eval(client,judge,gateway,project,profile,c,arm,release,out,write_once):
    pre=gateway.assert_open()
    name=arm+"-"+c["id"]
    request={"eval_id":name,"system":project,"program":"main","candidate_release":release,"case_host":profile,
        "use_baseline_cache":False,"case_continuation":"require_observed_closure","cases":[c["spec"]],
        "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True}}
    score_dir=judge.state_dir/"eval/case-admission-intents"
    known=set(score_dir.glob("*.score"))
    write_once(out/(name+".intent.json"),{"request_digest":canonical_digest(request),"gateway_before":pre})
    exact_response(client.eval_run(request),name)
    diag,timed_out=client.eval_poll_until_terminal(name,timeout_sec=900)
    verdict=diag.body.get("verdict")
    if timed_out or verdict not in ("passed","rejected","error"):raise RuntimeError("unresolved independent case "+name)
    new=set(score_dir.glob("*.score"))-known
    if len(new)!=1:raise RuntimeError("expected one independent score "+name)
    score=json.loads(next(iter(new)).read_text())["result"]
    if score["case_id"]!=c["id"] or score["case_evidence"]["profile"]!=profile:raise RuntimeError("score identity mismatch "+name)
    row=child_evidence(judge,score,release)
    db=score_dir.parent/"case-hosts"/row["case_authority"]/"host/runtime.sqlite"
    with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as con:
        ev=[json.loads(x[0])["event"] for x in con.execute("select payload from agent_runtime_events where root_id=? order by id",(row["run_id"],))]
    terminal=[e for e in ev if e["type"]=="terminated"]
    if len(terminal)!=1 or score["status"] not in ("completed","failed"):raise RuntimeError("unclosed independent case")
    reason=terminal[0].get("reason") or {}
    if score["status"]=="failed" and (reason.get("model_failure") or {}).get("code")!="completion_length":
        raise RuntimeError("non-quality failed case "+name)
    proof=reason.get("direct_result")
    if proof:
        completed=[e for e in ev if e["type"]=="tool_completed" and not e["is_error"] and (e.get("result") or {}).get("direct_result_proof")]
        if arm!="direct" or len(completed)!=1:raise RuntimeError("illegal terminal delivery")
        p=completed[0]["result"]["direct_result_proof"]
        if p["operation_id"]!=proof["operation_id"] or p["result_sha256"]!=proof["result_sha256"]:raise RuntimeError("terminal proof mismatch")
    signatures=[canonical_digest({"name":e["call"]["name"],"arguments":e["call"]["arguments"]}) for e in ev if e["type"]=="tool_started"]
    if arm in ("seed","text") and row["artifact_invocations"]:raise RuntimeError("comparator illegally invoked artifact")
    post=gateway.summary()
    if not all(post[g]-pre[g]==row[k] for k,g in COUNTERS) or any(post["states"].get(k,0) for k in ("admitted","unknown","usage_unknown")):
        raise RuntimeError("independent physical ledger mismatch "+name)
    row.update(case=c["id"],split=c["split"],route=c.get("route","eligible"),arm=arm,
        status=score["status"],failure_class=score.get("failure_class"),verdict=verdict,direct_delivered=bool(proof),
        logical_rounds=sum(e["type"]=="model_started" for e in ev),
        repeated_tool_signatures=len(signatures)-len(set(signatures)),
        event_counts={k:sum(e["type"]==k for e in ev) for k in sorted({e["type"] for e in ev})},
        gateway_before=pre,gateway_after=post)
    write_once(out/(name+".result.json"),row)
    return row

def aggregate(rows):
    ans=totals(rows)
    for k in ("logical_rounds","direct_delivered","repeated_tool_signatures","tool_calls","tool_errors"):
        ans[k]=sum(r[k] for r in rows)
    ans["eligible"]=sum(r["route"]=="eligible" for r in rows)
    ans["bypass"]=sum(r["route"]=="bypass" for r in rows)
    ans["bypass_tool_calls"]=sum(r["tool_calls"] for r in rows if r["route"]=="bypass")
    ans["bypass_passed"]=sum(r["passed"] for r in rows if r["route"]=="bypass")
    return ans

def run_domain(args,gateway,root,key_env,domain,cases,out,scrub,write_once):
    rsi=load_rsi(root);project="b4-"+domain
    author=NofyDaemonManager(repo_root=root,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),
        api_key_env=key_env,scrubber=scrub,concurrency=2,keep_state=True)
    judge=None;training=[];result={"domain":domain,"complete":False};before=gateway.assert_open()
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
        for case in (c for c in cases if c["split"]=="practice"):
            row=run_row(client,gateway,dep,"practice-"+case["id"],case["spec"]["input"],out,scrub,write_once,allow_metered_failure=True,timeout_sec=author_wait(gateway))
            answer=outcome(row);passed=exact_pass(answer,case["expected"])
            packets.append(training_packet(case["spec"],answer,passed))
            training.append(metric_row(row)|{"passed":passed})
        def author_stage(label,stage_doc,prior_receipt):
            builder=project+"-"+label+"-author"
            settings=builder_settings(builder,gateway.base_url,gateway.model,
                (direct_build_target(project,stage_doc) if label=="artifact" else build_target(project,stage_doc,label)),author.api_key_ref,context_window=262144,
                output_tokens=16384,length_retries=1)
            # B4 continuation: long streamed authoring may spend significant
            # time in native event persistence beyond upstream generation.
            settings["connection"]["timeout_ms"]=600000
            rsi.create_main_agent(client,scrub,builder,settings)
            builder_release=rsi.activate(client,scrub,builder)["release"]
            row=run_row(client,gateway,{"system":builder,"release":builder_release},"author-"+label,
                (verified_author_goal(project,stage_doc,packets) if label=="artifact" else author_goal(project,stage_doc,packets,label,efficient_feedback=True)),out,scrub,write_once,
                allow_metered_failure=True,timeout_sec=author_wait(gateway))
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
        text_author,text_receipt,text,text_outcome=author_stage("text",seed,seed_release)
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
                proof=validate_direct(text,candidate)
            except (ValueError,KeyError,TypeError) as exc:
                artifact_outcome.update(status="invalid_candidate",reason=str(exc))
                candidate_receipt,candidate=text_receipt,text
                proof=None
        else:
            artifact_outcome={"status":"not_attempted_after_text_failure","receipts":[]}
            candidate_receipt,candidate=text_receipt,text
            proof=None
            artifact_cost={k:0 for k in text_cost};artifact_root=None
        docs={"seed":seed,"text":text}
        release_map={"seed":seed_release,"text":text_receipt}
        if proof is not None:
            rev=exact_response(client.project_inspect(project),"observe inspect")["revision"]
            exact_response(client.project_patch(project,observe_patch(text,candidate),expected_revision=rev),"observe patch")
            check=exact_response(client.release_check({"project_id":project}),"observe check")
            observe=check["bundle"]["document"]
            proof=verify_observe(text,candidate,observe)
            observe_id,observed=publish_doc(client,observe)
            assert observe_id==check["release"] and observed==observe
            docs.update(observe=observe,direct=candidate)
            release_map.update(observe=observe_id,direct=candidate_receipt)
        # Neither judge source nor any evaluation case is available inside author Host.
        author.cleanup()
        profile={"blueprint":{"pinned_module_digests":sorted({canonical_digest(m) for doc in docs.values() for m in doc["modules"]}),
                              "allow_prompt_changes":False},"credential_authority":"local",
                 "credential_env":{author.api_key_ref:"NOFY_CASE_SECRET_B4_GATEWAY"}}
        judge=NofyDaemonManager(repo_root=root,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),
            scrubber=scrub,load_authoring_registries=False,case_host_profile=profile,concurrency=2,keep_state=True,
            extra_env={"NOFY_CASE_SECRET_B4_GATEWAY":gateway.token})
        judge_client=NofyHttpClient(judge.start(),judge.token,scrubber=scrub)
        profile_file=judge.work_dir/"b4-profile.json";profile_file.write_text(json.dumps(profile));profile_file.chmod(0o600)
        pid=subprocess.check_output([str(args.nofyd_bin),"case-host-profile-id","--file",str(profile_file)],text=True).strip()
        for arm,doc in docs.items():
            rel,resolved=publish_doc(judge_client,doc)
            if resolved!=doc or rel!=release_map[arm]:
                raise RuntimeError("independent import release changed")
        write_once(out/"frozen.json",{"releases":release_map,"proof":proof,"text_author_root":text_author["run_id"],
            "artifact_author_root":artifact_root,"profile":pid,"judge_state_dir":str(judge.state_dir)})
        rows=[]
        for split in ("guard","fresh"):
            selected=[c for c in cases if c["split"]==split]
            arms=([a for a in ("text","observe","direct") if a in docs] if split=="guard" else list(docs))
            # Paired samples with deterministic rotation of arm order to avoid
            # confounding every direct run with later wall-clock conditions.
            for i,c in enumerate(selected):
                order=arms[i%len(arms):]+arms[:i%len(arms)]
                for arm in order:
                    row=case_eval(judge_client,judge,gateway,project,pid,c,arm,release_map[arm],out,write_once)
                    rows.append(row)
                    print(json.dumps({"domain":domain,"split":split,"case":c["id"],"arm":arm,
                        "passed":row["passed"],"rounds":row["logical_rounds"],"physical":row["physical_calls"],
                        "direct":row["direct_delivered"],"wall_ms":row["wall_ms"]}),flush=True)
        by_split={s:{a:aggregate([r for r in rows if r["split"]==s and r["arm"]==a]) for a in docs if any(r["split"]==s and r["arm"]==a for r in rows)} for s in ("guard","fresh")}
        actual=training+[text_cost,artifact_cost]+rows
        matched=all(sum(r[k] for r in actual)==gateway.summary()[g]-before[g] for k,g in COUNTERS)
        if not matched:raise RuntimeError("domain ledger mismatch")
        result.update(complete=True,practice=training,text_author_cost=text_cost,artifact_author_cost=artifact_cost,
                      proof=proof,author_outcomes={"text":text_outcome,"artifact":artifact_outcome},
                      guard=by_split["guard"],fresh=by_split["fresh"],rows=rows,ledger_matches=matched,
                      actual_physical_calls=sum(r["physical_calls"] for r in actual),
                      actual_input_tokens=sum(r["input_tokens"] for r in actual),
                      actual_output_tokens=sum(r["output_tokens"] for r in actual))
    except Exception as exc:
        result["failure"]=scrub.scrub_text(str(exc))
    finally:
        result["cleanup"]={"author":author.cleanup(),"judge":judge.cleanup() if judge else None}
    return result
