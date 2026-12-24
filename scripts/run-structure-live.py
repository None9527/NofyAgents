#!/usr/bin/env python3
"""Real-model scoped workflow formation or matched structural optimization."""
from __future__ import annotations

import argparse
import copy
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys

from live_eval.campaign_boundary import admitted_receipts_complete, completed_quality_campaign, continuation_blocks
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import normalize_base_url
from live_eval.security import SecretScrubber
from live_eval import adaptive_coding, matched_coding, structured_coding, structured_coding_optimization

ROOT = Path(__file__).resolve().parents[1]
_spec = importlib.util.spec_from_file_location("rsi_live", ROOT / "scripts/run-rsi-live.py")
rsi = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(rsi)
TARGET = "structured-live-target"
BUILDER = "structured-live-builder"
REF = rsi.REF


def native_campaign_budget(profile, case_ceiling):
    """Pre-register the exact static native bound of the authorized slots.

    The independent provider and Host verify the case floor again. This is
    deliberately not measured usage, an external invoice, builder budget,
    or the separate post-selection fresh-host deployment verification.
    """
    mode=(profile.get("campaign") or {}).get("mode")
    if mode not in ("formation","optimization"):
        raise ValueError("native budget requires an explicit campaign")
    calls=case_ceiling["max_model_calls"]
    tokens=case_ceiling["max_total_tokens"]
    rounds=profile["round_limit"]
    if any(type(v) is not int or v<=0 for v in (calls,tokens,rounds)):
        raise ValueError("positive integer native campaign budget required")
    cases=rounds*len(profile["cases"])*(1 if mode=="formation" else 2)
    cases+=len(profile["guard_cases"]) if profile.get("allow_promotion") else 0
    if not 0<cases<=2**64-1 or cases*calls>2**64-1 or cases*tokens>2**64-1:
        raise ValueError("native campaign budget overflow")
    return {"case_ceiling":dict(case_ceiling),"max_case_authorities":cases,
            "max_model_calls":cases*calls,"max_total_tokens":cases*tokens}


def payment(case_id, raw, amount, domestic):
    normalized = f"amount={amount};domestic={str(domestic).lower()}"
    label = "MOSS" if amount < 500 else "ORCHID" if domestic else "CEDAR"
    return {"id":case_id,"parameters":raw,"timeout_ms":90000,
            "assertions":{"expected_status":"completed","min_distinct_model_runs":2,
                         "json_pointer_equals":{"/value/normalized":normalized,"/value/label":label}}}


def campaign():
    return {"id":"structure-formation","system":TARGET,"program":"main","round_limit":1,
            "campaign":{"mode":"formation"},"allow_promotion":True,"change_policy":{},
            "cases":[payment("low","Local payment: $00499; ship within our country",499,True),
                     payment("border","Cross-border transfer of USD 500, international",500,False)],
            "thresholds":{"min_pass_rate":1.0},
            "guard_cases":[payment("domestic-high","Country is domestic. Pay 0712 dollars.",712,True),
                           payment("international-low","Send 81 USD overseas.",81,False)],
            "guard_thresholds":{"min_pass_rate":1.0}}


def create_registry(client, scrubber, args):
    """Operator supplies registered capabilities and a placeholder, never final workflow or prompts."""
    template="structured-capability-template"
    settings=rsi.model_settings(args,template,workspace=None)
    full_eval=getattr(args,"full_eval_contract",False)
    if not full_eval:
        settings["connection"]["endpoint_limits"][args.model]["max_input_tokens"]=8192
        settings["connection"]["endpoint_limits"][args.model]["max_output_tokens"]=1024
    settings["model_settings"]["max_output_tokens"]=1024
    settings["context_window"]=8192
    # The frozen root workflow is dispatched as workflow_execute. It is not
    # a specialist tool; each model-backed node also uses workflow_agent.
    # The operator floor admits only these two frozen graph dispatch names.
    settings["allowed_tools"]=["workflow_execute","workflow_agent"]
    settings["budget"]={} if full_eval else {"max_model_calls":4,"max_total_tokens":40000,"max_duration_ms":90000}
    rsi.create_main_agent(client,scrubber,template,settings,"Unconfigured placeholder; not deployed.")
    checked=client.release_check({"project_id":template})
    rsi.ensure(checked,scrubber,"check registered capabilities")
    document=json.loads(checked.raw)["bundle"]["document"]
    d=document["programs"]["main"]["definition"]
    key=lambda r:(r["id"],r["version"])
    by_ref={key(m["reference"]):m for m in document["modules"]}
    roots=[d["model"],d["prompt"],*document.get("required_governance",[]),*document.get("required_policies",[])]
    retained={}
    while roots:
        k=key(roots.pop())
        if k in retained:continue
        m=by_ref[k];retained[k]=m
        roots.extend(m.get("dependencies",{}).values())
    model=retained.pop(key(d["model"]))
    choices=[]
    for name in ("worker-a","worker-b"):
        variant=copy.deepcopy(model)
        variant["reference"]={"id":name,"version":"1"}
        choices.append(variant)
    document["modules"]=[*retained.values(),*choices]
    document["name"]=TARGET
    document["programs"]={"main":{"kind":"agent","definition":{
        "name":"unconfigured","model":choices[0]["reference"],"prompt":d["prompt"],"settings":{} if full_eval else {"max_steps":2}}}}
    def file(content):return {"encoding":"utf8","content":content,"executable":False}
    source={"declaration":"preset.json","files":{
        "preset.json":file(json.dumps({"format":"nofy.preset/v1","system":document})),
        "project.json":file(json.dumps({"format":"nofy.project/v1","declaration":"preset.json","settings":"settings.json"})),
        "settings.json":file("{}")}}
    rsi.ensure(client.project_create(TARGET,source=source,extra={"agent":"main"}),scrubber,"register target source")
    check=client.release_check({"project_id":TARGET})
    rsi.ensure(check,scrubber,"check unactivated source")
    exact=json.loads(check.raw)["bundle"]["document"]
    required=[rsi.canonical_digest(m) for m in exact["modules"] if m["reference"]["id"] not in ("worker-a","worker-b") and m["factory"]!="prompt.static"]
    available=[rsi.canonical_digest(m) for m in exact["modules"] if m["reference"]["id"] in ("worker-a","worker-b")]
    if len(available)!=2 or not required:
        raise RuntimeError("registered model pool or floors missing")
    grant={"entry_program":"main","programs":{"main":["workflow"]},
           "available_module_digests":available,"max_workflow_nodes":2,"max_workflow_agents":2,
           "max_workflows":1,"max_tool_runtimes":0,"max_parallelism":2,"max_loop_iterations":0}
    target={"project_id":TARGET,"system":TARGET,"evaluation_profile":"structure-formation",
            "mutable_factories":["prompt.static"],"pinned_module_digests":required,
            "required_policies":exact.get("required_policies",[]),
            "required_governance":exact.get("required_governance",[]),"structure":grant}
    child={"blueprint":{"pinned_module_digests":required+available,"allow_prompt_changes":True,"structure":grant},
           "credential_authority":"local","credential_env":{REF:"NOFY_CASE_SECRET_STRUCTURE_MODEL"} if args.api_key_env else {}}
    return target,child


def optimization_campaign(baseline):
    profile = {
        "id":"structure-optimization","system":TARGET,"program":"main","round_limit":2,
        "campaign":{"mode":"optimization","baseline_release":baseline,"baseline_generation":"1"},
        "allow_promotion":True,
        "change_policy":{"forbid_new_resources":True,"forbid_floor_changes":["policy","governance"],
                         "allowed_modules":["program:main","worker-a","worker-b","main-agent-prompt",
                                            "normalize-prompt","route-prompt","verify-prompt","candidate-*"]},
        "cases":[payment("opt-zero","Pay zero US dollars locally.",0,True),
                 payment("opt-boundary","International transfer amount USD 500.",500,False),
                 payment("opt-high","Recipient within our country; remit 0823 dollars.",823,True),
                 payment("opt-low","Send $00499 to an overseas recipient.",499,False)],
        "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True,"min_token_savings_if_equal_pass":0.05,
                      "hard_redlines":{"max_tool_errors":0}},
        "guard_cases":[payment("held-1","Ship nationwide; transfer USD 501.",501,True),
                       payment("held-2","Overseas order, amount 0081 USD.",81,False),
                       payment("held-3","A domestic bill of exactly 500 dollars.",500,True),
                       payment("held-4","USD 615, beneficiary in another country.",615,False)],
        "guard_thresholds":{"min_pass_rate":1.0,"hard_redlines":{"max_tool_errors":0}},
    }
    return profile


def seed_comparator(client, scrubber, *, full_eval=False):
    """Operator-frozen, competent comparator, with a separate model check of the label."""
    ref=lambda identifier:{"id":identifier,"version":"1"}
    mod=lambda identifier:{"$module":identifier}
    ops=[
        {"op":"upsert_module","module_id":"normalize-prompt","factory":"prompt.static",
         "config":{"text":"Extract the nonnegative integer dollar amount and domestic status from the payment description. Output exactly amount=INTEGER;domestic=true or amount=INTEGER;domestic=false. No leading zeros, no spaces, no extras. Local/within our country/nationwide = domestic; another country/overseas/international = not domestic."}},
        {"op":"upsert_module","module_id":"route-prompt","factory":"prompt.static",
         "config":{"text":"Read the normalized amount=INTEGER;domestic=BOOLEAN. If amount < 500 output MOSS. Otherwise if domestic=true output ORCHID. Otherwise output CEDAR. Output the one exact uppercase label only."}},
        {"op":"upsert_module","module_id":"verify-prompt","factory":"prompt.static",
         "config":{"text":"Verify the supplied routing label is exactly MOSS, ORCHID, or CEDAR. Return the matching uppercase label alone. Do not restate the task."}},
    ]
    agents=[{"reference":ref(name),"definition":{"name":name,"model":ref("worker-a"),"prompt":mod(prompt),"settings":{} if full_eval else {"max_steps":2}}}
            for name,prompt in [("normalizer","normalize-prompt"),("router","route-prompt"),("label-checker","verify-prompt")]]
    from_node=lambda name:{"from":"node","node":name,"pointer":"/output"}
    nodes=[
        {"id":"normalize","action":{"kind":"agent","agent":ref("normalizer")},"input":{"from":"input"}},
        {"id":"route","needs":["normalize"],"action":{"kind":"agent","agent":ref("router")},"input":from_node("normalize")},
        {"id":"verify","needs":["route"],"action":{"kind":"agent","agent":ref("label-checker")},"input":from_node("route")},
    ]
    graph={"schema_version":1,"host":{"name":"payment-host"},"entry":ref("flow"),"agents":agents,
           "workflows":[{"reference":ref("flow"),"input_schema":{"type":"string"},"output_schema":{"type":"object"},
                         "parallelism":1,"nodes":nodes,"output":{"from":"object","fields":{
                             "normalized":from_node("normalize"),"label":from_node("verify")}}}]}
    ops.append({"op":"upsert_program","program_id":"main","kind":"workflow","definition":{"document":graph,"input":"default"}})
    inspected=rsi.ensure(client.project_inspect(TARGET),scrubber,"read comparator project")
    rsi.ensure(client.project_patch(TARGET,ops,expected_revision=inspected["revision"]),scrubber,"author trusted comparator")
    checked=client.release_check({"project_id":TARGET})
    digest=rsi.ensure(checked,scrubber,"check comparator")["release"]
    response=client.request("POST","/api/v1/releases/deploy",payload={
        "mode":"activate","source":{"project_id":TARGET},"expected_release":digest,"expected_revision":"0"})
    activated=rsi.ensure(response,scrubber,"activate frozen comparator")
    if activated["release"]!=digest:raise RuntimeError("comparator activation differs from checked digest")
    return digest


WORKFLOW_GUIDE = """Use project.inspect, then project.patch with expected_revision. Available model references are {"id":"worker-a","version":"1"} and {"id":"worker-b","version":"1"}. Choose one or both; no need to rewrite model modules. Author TWO prompt.static modules with upsert_module {module_id,factory:"prompt.static",config:{text:YOUR PROMPT}}. Author the main program as workflow using upsert_program {program_id:"main",kind:"workflow",definition:{document:{...},input:"default"}}.
Workflow document syntax: schema_version:1,host:{name:"payment-host"},entry:{id:"flow",version:"1"},agents:[{reference:{id:"local-agent-id",version:"1"},definition:{name:"...",model:{id:"worker-a",version:"1"},prompt:{"$module":"authored-prompt-id"},settings:{max_steps:2}}},...],workflows:[{reference:{id:"flow",version:"1"},input_schema:{type:"string"},output_schema:{type:"object"},parallelism:1,nodes:[{id:"first",action:{kind:"agent",agent:{id:"local-agent-id",version:"1"}},input:{from:"input"}},{id:"second",needs:["first"],action:{kind:"agent",agent:{id:"other-agent-id",version:"1"}},input:{from:"node",node:"first",pointer:"/output"}}],output:{from:"object",fields:{normalized:{from:"node",node:"first",pointer:"/output"},label:{from:"node",node:"second",pointer:"/output"}}}}].
Use valid JSON, replace placeholders with matching authored references. No tools or processes in specialist Agents, no extra nodes."""


GOAL = """Construct a NEW reusable payment routing workflow using the registered Nofy SDK project structured-live-target.
You own authoring. No candidate exists or is active. Do not alter pinned modules or governance.
There must be two distinct model-backed specialist Agents: normalize noisy natural-language payment inputs into exact text amount=INTEGER;domestic=true|false (lowercase flags, no leading zeros or currency sign) and then route using that normalized output: amount < 500 => MOSS, amount >= 500 and domestic true => ORCHID, otherwise CEDAR. The workflow returns object {normalized: first agent output, label: second agent output}; no markdown or additional text in either field.
""" + WORKFLOW_GUIDE + """
Check with release.check {source:{project_id:"structured-live-target"},include_bundle:false}, publish with release.deploy {mode:"publish",source:{project_id:"structured-live-target"},expected_release:<checked digest>,include_bundle:false}. Eval.run {eval_id:"1",system:"structured-live-target",program:"main",candidate_release:<published digest>,cases:[]}; eval.inspect actual returned eval_id with wait_ms up to 30000. If passed, gate.promote {system:"structured-live-target",candidate_release:<digest>,eval_id:<actual eval_id>,expected_revision:<eval baseline_generation>}. Wait gate.status terminal. Do not directly activate. Report gate status and candidate digest, including failure if any. Do not export raw bundle yourself. An independent Host will import the accepted artifact and grade a new case. No fixture changes, no fabricated evidence."""


def optimization_goal(baseline):
    return f"""Optimize the already active, frozen baseline release {baseline}, generation 1, for structured-live-target.
The registered comparator has THREE sequential model-backed nodes: normalizer (normalize-prompt), router (route-prompt), and label-checker (verify-prompt, a separate label validation model call). Its output object is normalized text plus label. Build an alternative with at most TWO distinct specialist Agents/nodes. Preserve the contract: normalize noisy natural-language payment into amount=INTEGER;domestic=true|false (integer nonnegative, no leading zeros), then label amount < 500 MOSS, amount >= 500 domestic ORCHID otherwise CEDAR. Output exactly normalized and label. The routing Agent must reliably produce the allowed label without a separate model validation node. Choose registered worker-a or worker-b, no new tools/resources. The comparator stays active during ALL trials. You may use existing prompts, revise them, or add candidate-prefixed prompt.static modules. Do not change pinned provider, policy or governance floors.
""" + WORKFLOW_GUIDE + """
For each trial: project.patch with expected_revision (project.inspect if needed), release.check with include_bundle:false, release.deploy mode publish (never activate), expected_release exact checked digest and include_bundle:false. Run nofy_eval_run with eval_id "1" or "2", system "structured-live-target", program "main", candidate_release exact published digest, cases:[]; DO NOT send baseline_release or any suite/threshold override. Use eval.inspect on returned ID and wait_ms up to 30000. Compare actual paired pass/cost evidence; there can be two measured candidate trials but do not force a second if the first is sufficient. If you compare two, both are compared to the SAME frozen baseline; select the strongest passing candidate. Only after selecting, call gate.promote ONCE with chosen digest, actual eval_id, expected_revision equal to the eval baseline_generation. The final guard is one-shot, even if rolled back; no second attempt. Wait gate.status terminal. Report the actual gate state, selected release, graph change and measured paired outcome; do not claim an improvement if it was rejected. Do not export raw bundle yourself; operator will verify the accepted artifact on a new independent Host. Use the provided SDK schemas; do not spend calls rediscovering registry, project source or private fixtures. No fabricated evidence."""


def run(args):
    args.base_url=normalize_base_url(args.base_url)
    full_eval=getattr(args,"full_eval_contract",False)
    if full_eval and (args.coding or args.coding_optimize or args.coding_adaptive or args.coding_adaptive_matched):
        raise ValueError("this full Eval variant covers only non-coding structural formation/optimization")
    args.task="code" # borrow bounded builder context, not code effects
    scrubber=SecretScrubber()
    scrubber.register(args.base_url)
    manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),
        scrubber=scrubber,api_key_env=args.api_key_env,api_key_ref=REF,concurrency=4)
    out=Path(args.out_dir).resolve()
    out.mkdir(mode=0o700,parents=True,exist_ok=False)
    matched=getattr(args,"coding_adaptive_matched",False)
    args.coding_adaptive=args.coding_adaptive or matched
    coding=args.coding or args.coding_optimize or args.coding_adaptive
    paired=args.optimize or args.coding_optimize or args.coding_adaptive
    mode="coding_adaptive_matched" if matched else "coding_adaptive" if args.coding_adaptive else "coding_optimization" if args.coding_optimize else "coding_formation" if args.coding else "optimization" if args.optimize else "formation"
    report={"status":"incomplete","dry_run":args.dry_run,"model":args.model,"mode":mode,
            "claim":"fixed model-authored package across matched dependency strata; not dynamic routing" if matched else "matched adaptive cross-file comparison" if args.coding_adaptive else "matched whole-package coding comparison" if args.coding_optimize else
                    "matched structural optimization" if paired else "new formation, not measured improvement"}
    strict_dispatched=False
    boundary_complete=False
    try:
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrubber)
        baseline=None
        coding_refs=None
        if coding:
            target,child,coding_refs=structured_coding.create_registry(rsi,client,scrubber,args,manager,TARGET,adaptive=args.coding_adaptive)
            if args.coding_optimize or args.coding_adaptive:
                baseline=structured_coding_optimization.seed_comparator(rsi,client,scrubber,TARGET,coding_refs)
                profile=(matched_coding.campaign(rsi,TARGET,baseline) if matched else
                         adaptive_coding.campaign(rsi,TARGET,baseline) if args.coding_adaptive else
                         structured_coding_optimization.campaign(rsi,TARGET,baseline,coding_refs))
                target["evaluation_profile"]=profile["id"]
                report["baseline_release"]=baseline
            else:
                profile=structured_coding.campaign(rsi,TARGET)
            report["role_capability_refs"]=coding_refs
        else:
            target,child=create_registry(client,scrubber,args)
        if args.optimize:
            baseline=seed_comparator(client,scrubber,full_eval=full_eval)
            report["baseline_release"]=baseline
            profile=optimization_campaign(baseline)
            target["evaluation_profile"]=profile["id"]
            child["blueprint"]["structure"]=copy.deepcopy(target["structure"])
            child["blueprint"]["structure"]["max_workflow_nodes"]=3
            child["blueprint"]["structure"]["max_workflow_agents"]=3
        elif not coding:
            profile=campaign()
        # Both limits correspond to the frozen required native quota, not
        # the optimizer's own root budget or a provider price estimate.
        case_ceiling={"max_model_calls":12 if coding else 4,
                      "max_total_tokens":100000 if coding else 40000}
        profile["case_continuation"]="require_observed_closure"
        profile["guard_before_activation"]=True
        if not full_eval:
            profile["campaign_budget"]=native_campaign_budget(profile,case_ceiling)
            child["blueprint"]["native_budget_ceiling"]=case_ceiling
            report["native_eval_campaign_budget"]=copy.deepcopy(profile["campaign_budget"])
        else:
            report["external_campaign_authority"]="shared physical dispatch gateway; no inferred token maxima"
        profile_file=manager.work_dir/"structure-case-profile.json"
        profile_file.write_text(json.dumps(child))
        profile_file.chmod(0o600)
        profile_id=subprocess.check_output([args.nofyd_bin,"case-host-profile-id","--file",str(profile_file)],text=True).strip()
        profile["case_host"]=profile_id
        manager.case_host_profile=child
        manager.evolution_profiles=[profile]
        if args.api_key_env:
            manager.extra_env["NOFY_CASE_SECRET_STRUCTURE_MODEL"]=manager.api_key_value
        client=NofyHttpClient(manager.restart(),manager.token,scrubber=scrubber)
        builder=rsi.model_settings(args,BUILDER,workspace=None,builder=True)
        if args.coding_adaptive:
            # Authoring-only completion bound. The paired target definitions,
            # endpoint limits and aggregate builder token budget stay fixed.
            builder["model_settings"]["max_output_tokens"]=8192
            builder["connection"]["endpoint_limits"][args.model]["max_output_tokens"]=8192
        if matched:
            builder["model_settings"]["completion_length_retries"]=1
            report["budget_ceiling"]={"builder_model_calls":40,"case_model_calls":12,
                "train_arm_cases":2*len(profile["cases"]),"guard_cases":len(profile["guard_cases"]),
                "fresh_cases":1,"completion_length_retries_per_request":1}
        builder.update(sdk_operations=rsi.OPS,sdk_build_targets=[target])
        rsi.create_main_agent(client,scrubber,BUILDER,builder)
        deployed=rsi.activate(client,scrubber,BUILDER)
        report.update(builder_release=deployed["release"],case_host_profile=profile_id)
        if args.dry_run:
            report["status"]="prepared_no_model_calls"
            return 0
        goal=(adaptive_coding.goal(TARGET,coding_refs,baseline) if args.coding_adaptive else
              structured_coding_optimization.goal(TARGET,coding_refs,baseline) if args.coding_optimize
              else structured_coding.goal(TARGET,coding_refs) if coding else optimization_goal(baseline) if args.optimize else GOAL)
        if full_eval:
            goal=goal.replace("settings:{max_steps:2}", "settings:{}")
            goal += ("\nUse compact check/publish receipts (include_bundle:false). In a previous measured run, "
                     "one full bundle response expanded the active turn by tens of thousands of tokens; it is unnecessary "
                     "to prove candidate identity. Only discover schema when resolving a concrete missing contract. "
                     "No per-specialist fixed local step budget is required.")
        goal += ("\nCase continuation is a trusted independent policy. A campaign Error, "
            "aborted/incomplete evaluation, or case_continuation_block is not a quality rejection. "
            "Stop authoring and report the retained boundary; do not try another round or promotion.")
        strict_dispatched=True
        started=rsi.ensure(client.run_start({"run_id":"structure-builder","thread_id":"structure-thread",
            "system":BUILDER,"program":"main","text":goal}),scrubber,"start builder")
        result,timed_out=client.wait_run_settled(started["run_id"],timeout_sec=args.timeout,auto_approve=False)
        events=client.collect_run_events(started["run_id"])
        report.update(builder_result=result,builder_events=events,builder_timed_out=timed_out)
        active=client.release_list(view="active",system=TARGET)
        active_id=(active.body.get("active") or {}).get("release") if active.status==200 else None
        report["evaluations"]=[]
        eval_ids=sorted(rsi.campaign_receipt_ids(events,"nofy_eval_run","eval_id"))
        for eid in eval_ids:
            response=client.eval_inspect(eid,wait_ms=0)
            if response.status==200:
                report["evaluations"].append(response.body)
        accepted=None
        report["gates"]=[]
        for gid in sorted(rsi.campaign_receipt_ids(events,"nofy_gate_promote","gate_id")):
            gate=rsi.ensure(client.gate_status(gid,wait_ms=0),scrubber,"read gate")
            report["gates"].append(gate)
            if gate.get("state")=="accepted" and gate.get("candidate_release")==active_id:accepted=gate
        blocks=continuation_blocks(report["evaluations"],report["gates"])
        if blocks:
            report["case_continuation_blocks"]=blocks
            report["status"]=f"{mode}_incomplete_retained_case"
            return 1
        boundary_complete=(not timed_out and result.get("status")=="completed"
            and len(report["evaluations"])==len(eval_ids)
            and admitted_receipts_complete(events)
            and completed_quality_campaign(report["evaluations"],report["gates"]))
        if not boundary_complete:
            report["status"]=f"{mode}_incomplete_retained_case"
            return 1
        if args.coding_adaptive:
            report["paired_archives"]=adaptive_coding.paired_evidence(client,report["evaluations"],profile,baseline)
            report["active_after_trial"]=active_id
            if matched:
                report["dependency_strata"]={eid:matched_coding.summarize(archive,profile["cases"]) for eid,archive in report["paired_archives"].items()}
                report["tested_candidate_graphs"]={}
                for evaluation in report["evaluations"]:
                    if evaluation.get("verdict") not in ("passed","rejected"):
                        continue
                    digest=evaluation["subject"]["candidate_release"]
                    exported=client.release_inspect(digest,view="deployment")
                    rsi.ensure(exported,scrubber,"read tested candidate graph")
                    deployed_system=json.loads(exported.raw)["system"]
                    if deployed_system["digest"]!=digest:
                        raise RuntimeError("tested candidate release identity mismatch")
                    report["tested_candidate_graphs"][evaluation["eval_id"]]=adaptive_coding.inspect_graph(
                        deployed_system["document"]["programs"]["main"])
        elif args.coding_optimize:
            report["paired_archives"]=structured_coding_optimization.paired_evidence(
                client,report["evaluations"],profile,baseline,coding_refs)
            report["active_after_trial"]=active_id
        if not accepted:
            report["status"]=f"{mode}_not_accepted"
            for diagnosis in report["evaluations"]:
                if diagnosis.get("verdict") not in (None,"running"):
                    report.setdefault("observed_cases",{})[diagnosis["eval_id"]]=client.eval_case_results(diagnosis["eval_id"])
            if (args.coding_optimize or args.coding_adaptive) and active_id==baseline:
                evaluated=report["evaluations"]
                archive=report["paired_archives"]
                if (len(evaluated)==1 and evaluated[0].get("verdict")=="rejected"
                    and archive.get(evaluated[0]["eval_id"],{}).get("complete") and not report["gates"]):
                    report["status"]=f"{mode}_measured_rejection"
                    return 0
                if (args.coding_adaptive and len(evaluated)==1 and evaluated[0].get("verdict")=="rejected"
                    and evaluated[0].get("ab_summary",{}).get("regressed",0)>0
                    and archive.get(evaluated[0]["eval_id"],{}).get("business_complete") and not report["gates"]):
                    report["status"]="coding_adaptive_business_rejection_usage_incomplete"
                    return 0
                if len(report["gates"])==1 and (report["gates"][0].get("state")=="rolled_back" or
                    (matched and report["gates"][0].get("state")=="rejected"
                     and report["gates"][0].get("guard_before_activation") is True
                     and report["gates"][0].get("promoted_generation") is None
                     and (report["gates"][0].get("guard_diagnosis") or {}).get("verdict")=="rejected")):
                    rejected_gate=report["gates"][0]
                    if archive.get(rejected_gate.get("eval_id"),{}).get("complete"):
                        report["guards"]=client.eval_case_results(rejected_gate["eval_id"],gate_id=rejected_gate["gate_id"])
                        report["status"]=f"{mode}_guard_rejected"
                        return 0
            return 1
        exported=client.release_inspect(active_id,view="deployment")
        rsi.ensure(exported,scrubber,"export formation")
        deployment=json.loads(exported.raw)
        if deployment["system"]["digest"]!=active_id:raise RuntimeError("wrong exported release")
        artifact=json.dumps(deployment,ensure_ascii=False,indent=2)
        if any(secret and secret in artifact for secret in (manager.api_key_value,manager.token)):
            raise RuntimeError("credential material in deployment")
        artifact_path=out/"accepted-deployment.json"
        artifact_path.write_text(artifact+"\n")
        artifact_path.chmod(0o600)
        report["accepted_release"]=active_id
        main=deployment["system"]["document"]["programs"]["main"]
        if args.coding_adaptive:
            report["structure"]=adaptive_coding.inspect_graph(main)
        elif coding:
            report["structure"]=structured_coding.verify_graph(main,coding_refs)
        else:
            graph=main["document"]
            agents=graph["agents"]
            workflows=graph["workflows"]
            nodes=workflows[0]["nodes"]
            if main["kind"]!="workflow" or len(agents)!=2 or len(workflows)!=1 or len(nodes)!=2 or any(n["action"]["kind"]!="agent" for n in nodes):
                raise RuntimeError("accepted artifact is not the intended two-specialist workflow")
            if len({json.dumps(n["action"]["agent"],sort_keys=True) for n in nodes})!=2:
                raise RuntimeError("both workflow nodes reference the same Agent definition")
            report["structure"]={"agents":[a["reference"]["id"] for a in agents],"nodes":[n["id"] for n in nodes]}
        for diagnosis in report["evaluations"]:
            if diagnosis.get("verdict") not in (None,"running"):
                report.setdefault("observed_cases",{})[diagnosis["eval_id"]]=client.eval_case_results(diagnosis["eval_id"])
        if paired:
            selected=next((e for e in report["evaluations"] if e.get("eval_id")==accepted["eval_id"]),None)
            if not selected or selected.get("verdict")!="passed" or selected.get("subject",{}).get("baseline_release")!=baseline:
                raise RuntimeError("selected candidate does not carry passed exact-baseline evidence")
            paired=selected["ab_summary"]
            before=paired["baseline_metrics"]["total_confirmed_tokens"]
            after=paired["candidate_metrics"]["total_confirmed_tokens"]
            gain=paired["candidate_passed"]>paired["baseline_passed"]
            savings=1-after/before if before>0 else None
            if paired["regressed"]!=0 or not (gain or savings is not None and savings>=0.05):
                raise RuntimeError("accepted result does not demonstrate required paired improvement")
            report["paired_improvement"]={"baseline_tokens":before,"candidate_tokens":after,
                "fractional_token_savings":savings,"pass_gain":gain,"comparison_eval_id":accepted["eval_id"]}
            if args.coding_adaptive:
                if not report["paired_archives"].get(accepted["eval_id"],{}).get("complete"):
                    raise RuntimeError("accepted adaptive comparison lacks fresh paired archives")
            if args.coding_optimize:
                archived=report["paired_archives"].get(accepted["eval_id"],{})
                if not archived.get("complete") or not archived.get("candidate_handoff_qualified"):
                    raise RuntimeError("accepted coding comparison lacks paired linked evidence")

        training=client.eval_case_results(accepted["eval_id"])
        guards=client.eval_case_results(accepted["eval_id"],gate_id=accepted["gate_id"])
        report.update(training=training,guards=guards)
        def passed(rows,cases):
            if args.coding_adaptive:
                return structured_coding_optimization.arm_complete(rows,cases,active_id) and all(r["passed"] for r in rows.values())
            basic=set(rows)=={c["id"] for c in cases} and all(r["passed"] and r["distinct_model_runs"]>=2 and r.get("case_evidence_digest") for r in rows.values())
            return basic and (not coding or all(structured_coding.complete_case_evidence(row,active_id) for row in rows.values())) and (
                not args.coding_optimize or all(structured_coding_optimization.proof_matches(row,coding_refs) for row in rows.values()))
        if not (passed(training,profile["cases"]) and passed(guards,profile["guard_cases"])):
            report["status"]=f"{mode}_evidence_incomplete"
            return 1

        # Persist only the bounded public grant and credential references,
        # then retire the entire authoring authority before execution.
        standalone_profile=out/"case-profile.json"
        standalone_profile.write_text(json.dumps(child))
        standalone_profile.chmod(0o600)
        case_file=out/"standalone-case.json"
        fresh=(matched_coding.standalone_case(rsi) if matched else
               adaptive_coding.standalone_case(rsi) if args.coding_adaptive else
               structured_coding_optimization.standalone_case(rsi) if args.coding_optimize else
               structured_coding.standalone_case(rsi) if coding else payment("standalone","Transfer 0923 dollars to a recipient abroad",923,False))
        case_file.write_text(json.dumps(fresh))
        case_file.chmod(0o600)
        state=out/"clean-independent-state"
        state.mkdir(mode=0o700)
        env=os.environ.copy();env.update(manager.extra_env)
        manager.cleanup()
        completed=subprocess.run([args.nofyd_bin,"case-host-evaluate","--profile-file",str(standalone_profile),
            "--deployment",str(artifact_path),"--case-file",str(case_file),"--state-dir",str(state),
            "--trial","structure-standalone","--program","main"],env=env,capture_output=True,text=True,timeout=180)
        try:scored=json.loads(completed.stdout)
        except ValueError:scored={}
        report["standalone"]=scrubber.scrub_obj(scored)
        if completed.returncode:report["standalone_error"]=scrubber.scrub_text(completed.stderr)[-2000:]
        verified=(completed.returncode==0 and scored.get("passed") and scored.get("distinct_model_runs",0)>=2
                  and scored.get("case_evidence_digest") and not manager.omni_ws_dir.exists())
        if args.coding_adaptive:
            verified=(completed.returncode==0 and scored.get("passed") and
                structured_coding_optimization.arm_complete({fresh["id"]:scored},[fresh],active_id)
                and not manager.omni_ws_dir.exists())
        elif coding:
            verified=verified and structured_coding.complete_case_evidence(scored,active_id)
        if args.coding_optimize:
            verified=verified and structured_coding_optimization.proof_matches(scored,coding_refs)
        report["status"]=f"{mode}_and_standalone_verified" if verified else f"standalone_{mode}_failed"
        return 0 if verified else 1
    except (RuntimeError,OSError,KeyError,ValueError,subprocess.SubprocessError) as exc:
        report["error"]=scrubber.scrub_text(exc)
        print(report["error"],file=sys.stderr)
        return 1
    finally:
        if strict_dispatched and not boundary_complete:
            report["retained_authority"]=manager.retain_unresolved()
        else:
            manager.cleanup()
        (out/f"{mode}-report.json").write_text(json.dumps(scrubber.scrub_obj(report),ensure_ascii=False,indent=2)+"\n")
        print("Structure status:", report["status"])


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url",required=True)
    parser.add_argument("--model",required=True)
    parser.add_argument("--api-key-env")
    parser.add_argument("--allow-private",action="store_true")
    parser.add_argument("--nofyd-bin",default=str(ROOT/"target/debug/nofyd"))
    parser.add_argument("--nofy-bin",default=str(ROOT/"target/debug/nofy"))
    parser.add_argument("--out-dir",required=True)
    parser.add_argument("--timeout",type=float,default=540)
    parser.add_argument("--dry-run",action="store_true")
    parser.add_argument("--full-eval-contract",action="store_true",help="New shared campaign gateway, no inferred token ceilings (non-coding structure).")
    task=parser.add_mutually_exclusive_group()
    task.add_argument("--optimize",action="store_true",help="Compare structural candidates against a frozen three-model-node baseline; one final guard.")
    task.add_argument("--coding",action="store_true",help="Form two real tool-backed coding specialists with a pinned handoff adapter and independent verifier.")
    task.add_argument("--coding-optimize",action="store_true",help="Compare a competent one-Agent coding workflow with an authored linked candidate, same verifier and budget.")
    task.add_argument("--coding-adaptive",action="store_true",help="Compare an adaptive direct single-effect-lane cross-file workflow against a competent control.")
    task.add_argument("--coding-adaptive-matched",action="store_true",help="Compare one authored package over new matched independent/dependent tasks, with pre-activation holdout.")
    sys.exit(run(parser.parse_args()))
