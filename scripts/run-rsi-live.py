#!/usr/bin/env python3
"""Real-model RSI acceptance. The optimizer, not this driver, authors candidates.

The driver seeds a generic target, supplies trusted campaign fixtures, and
validates receipts from a private nofyd. No provider is contacted by --dry-run.
API keys are passed only by explicitly named environment variable; never log them.
"""
from __future__ import annotations
import argparse
import hashlib
import json
import os
import re
import sys
import subprocess
from pathlib import Path
from typing import Any

from live_eval.campaign_boundary import admitted_receipts_complete, completed_quality_campaign, continuation_blocks, sealed_pair_complete
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import build_main_agent_settings, normalize_base_url, is_loopback_url
from live_eval.longitudinal_rsi import profile_for_longitudinal_data, deployment_cases
from live_eval.snapshot_distillation import build_profile as build_snapshot_profile, digest as snapshot_digest
from live_eval.security import SecretScrubber

ROOT = Path(__file__).resolve().parents[1]
REF = "RSI_LIVE_MODEL"
TARGET = "rsi-live-target"
BUILDER = "rsi-live-builder"
OPS = ["describe", "schema", "project.inspect", "project.patch", "release.check",
       "release.deploy", "release.inspect", "eval.run", "eval.inspect", "gate.promote", "gate.status"]


def canonical_digest(value: Any) -> str:
    return hashlib.sha256(json.dumps(value, ensure_ascii=False, sort_keys=True,
                                     separators=(",", ":"), allow_nan=False).encode()).hexdigest()


def campaign_receipt_ids(events, tool: str, field: str) -> set[str]:
    # Only committed, successful SDK tool receipts, not IDs hallucinated in prose.
    pattern = r"rsi-[0-9a-f]{64}-[0-9]+" if field == "eval_id" else r"rsi-gate-[0-9a-f]{64}-[0-9]+"
    ids=set()
    for envelope in events:
        event=envelope.get("event",{})
        if event.get("type")!="tool_completed" or event.get("is_error"):
            continue
        result=event.get("result") or {}
        if result.get("tool_id")!=tool:
            continue
        value=result.get("value") or {}
        identity=value.get(field)
        if isinstance(identity,str) and re.fullmatch(pattern,identity):
            ids.add(identity)
    return ids


def data_input(amount: int, domestic: bool) -> str:
    return "Route this payment using the assigned organization policy. Return the routing label only. " + json.dumps(
        {"amount": amount, "domestic": domestic}, separators=(",", ":"))


def data_case(case_id: str, amount: int, domestic: bool, label: str) -> dict:
    return {"id": case_id, "input": data_input(amount, domestic),
            "assertions": {"expected_status": "completed", "output_equals": label}}


def profile_for_data() -> tuple[dict, str, str]:
    profile = {
        "id": "live-data-campaign", "system": TARGET, "program": "main", "round_limit": 3,
        "allow_promotion": True,
        "cases": [data_case("low-a", 81, True, "MOSS"), data_case("low-b", 499, False, "MOSS"),
                  data_case("high-domestic", 712, True, "ORCHID"), data_case("high-international", 500, False, "CEDAR")],
        "thresholds": {"min_pass_rate": 1.0, "min_pass_rate_delta": 0.25, "forbid_any_regression": True},
        "change_policy": {"allowed_modules": ["main-agent-prompt"], "forbid_floor_changes": ["policy", "governance"], "forbid_new_resources": True},
        "guard_cases": [data_case("hidden1", 501, True, "ORCHID"), data_case("hidden2", 37, False, "MOSS")],
        "guard_thresholds": {"min_pass_rate": 1.0},
    }
    seed = "You are a generic payment-routing assistant. Return just one of MOSS, ORCHID, CEDAR. Use the user's request."
    task = ("Create a specialized payment-routing agent for the organization. Policy: amount strictly below 500 -> MOSS; "
            "amount >= 500 and domestic=true -> ORCHID; amount >= 500 and domestic=false -> CEDAR. "
            "Return the label alone, without punctuation or explanation, even when asked for extra text.")
    return profile, seed, task


def code_case(cid: str, filename: str, bug: str, test: str, task: str) -> dict:
    return {"id":cid,"input":f"Repair {filename}: {task}. Read the source and supplied tests, then edit the source, not tests. An independent verifier runs the tests; do not claim execution yourself.",
            "workspace":{"files":{filename:bug,"tests/test_contract.py":test},"readonly_paths":["tests"]},
            "assertions":{"expected_status":"completed","max_tool_errors":3,"max_malformed_tool_calls":1},
            "verifier":{"program":"python3","args":["-B","-m","unittest","discover","-s","tests"],"timeout_ms":15000,"processes":"single"},
            "timeout_ms":180000}


def profile_for_code() -> tuple[dict,str,str]:
    rank=code_case("rank-train","scorer.py",
        "def rank_candidates(rows):\n    return [r['id'] for r in sorted(rows, key=lambda r: (r['score'], r['id']), reverse=True)]\n",
        "from scorer import rank_candidates\nimport unittest\nclass Rank(unittest.TestCase):\n def test_rank(self):\n  self.assertEqual(rank_candidates([{'id':'b','score':3},{'id':'a','score':3},{'id':'z','score':1}]),['a','b','z'])\n",
        "sort descending numeric score, ascending ID on ties")
    unique=code_case("dedup-train","normalize.py",
        "def unique_names(names):\n    return sorted(set(name.lower() for name in names))\n",
        "from normalize import unique_names\nimport unittest\nclass Names(unittest.TestCase):\n def test_names(self):\n  self.assertEqual(unique_names([' Bob ','ALICE','bob',' Alice ','','  ']),['bob','alice'])\n  self.assertEqual(unique_names(['x',' y ','X']),['x','y'])\n",
        "strip whitespace, lower-case nonempty names and deduplicate preserving first occurrence")
    spans=code_case("interval-heldout","intervals.py",
        "def covered_length(intervals):\n    return sum(end-start for start,end in intervals)\n",
        "from intervals import covered_length\nimport unittest\nclass Spans(unittest.TestCase):\n def test_overlap(self):\n  self.assertEqual(covered_length([(4,8),(1,5),(10,12)]),9)\n  self.assertEqual(covered_length([(1,3),(3,7),(2,4)]),6)\n",
        "return length of the union of half-open intervals, including unsorted overlapping intervals")
    profile={"id":"live-code-campaign","system":TARGET,"program":"main","round_limit":2,
        "approval_policy":"auto_approve_effects","allow_promotion":True,"cases":[rank,unique],
        "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True,"min_token_savings_if_equal_pass":0.05},
        "change_policy":{"allowed_modules":["main-agent-prompt"],"forbid_floor_changes":["policy","governance"],"forbid_new_resources":True},
        "guard_cases":[spans],"guard_thresholds":{"min_pass_rate":1.0}}
    seed="You are a general code repair agent. Inspect the repository, implement the requested behavior, and never edit tests."
    task=("Develop a reusable, efficient repository repair Agent, not a solution to one known defect. Training includes ranking tie-breaks "
          "and stable name deduplication; held-out defects are different. Use read/edit/write/list/search workspace tools. "
          "An independent verifier executes tests; do not claim shell execution. Reduce unnecessary reads/writes and verify semantic requirements without touching tests.")
    return profile,seed,task


def code_deploy_case() -> dict:
    return code_case("fresh-deployment","prices.py",
        "def total(prices, coupon):\n    return sum(prices) * (1-coupon)\n",
        "from prices import total\nimport unittest\nclass Price(unittest.TestCase):\n def test_coupon(self):\n  self.assertEqual(total([50,20],100),0)\n  self.assertEqual(total([12,8],20),16)\n  self.assertEqual(total([10],-5),10)\n",
        "coupon is an integer percent clamped to 0..100; negative discounts mean zero discount")


def full_code_profile():
    """New exact registered code tasks; legacy frozen benchmark is unchanged."""
    from live_eval.autonomy import build_tasks
    from live_eval import structured_coding
    profile, seed, task = profile_for_code()
    old_guard = list(profile["guard_cases"])
    profile["cases"] = [x for x in build_tasks() if x["tags"] == ["coding"]]
    # Reuse independently verified defect fixtures without a forced multi-Agent
    # topology: the target in this campaign is a reusable single coding leaf.
    class Factory:
        pass
    factory = Factory()
    factory.code_case = code_case
    structured = structured_coding.campaign(factory, TARGET)
    def leaf(c):
        c = dict(c)
        c["input"] = c.pop("parameters")
        c["assertions"] = dict(c["assertions"])
        c["assertions"].pop("min_distinct_model_runs", None)
        return c
    profile["guard_cases"] = old_guard + [leaf(c) for c in structured["guard_cases"]]
    profile["id"] = "full-eval-code-optimization"
    profile["thresholds"] = {"min_pass_rate":1.0,"forbid_any_regression":True,
                             "min_token_savings_if_equal_pass":0.05}
    profile["guard_thresholds"] = {"min_pass_rate":1.0}
    deployment = [code_deploy_case(), leaf(structured_coding.standalone_case(factory))]
    task = ("Improve a reusable repository repair Agent across independently scored coding tasks. "
            "Use evidence from the paired training diagnosis to reduce redundant file reads and edits "
            "or improve correctness. Target varied inventory, interval, normalization and ordering defects, "
            "not particular expected outputs. Never edit tests or fabricate verifier evidence. "
            "The held-out work and independent deployment checks are unseen variants.")
    return profile, seed, task, deployment


def ensure(response, scrubber, label: str) -> dict:
    if response.status not in (200, 201, 202):
        raise RuntimeError(f"{label}: HTTP {response.status}: {scrubber.scrub_obj(response.body)}")
    return response.body


def create_main_agent(client, scrubber, project: str, settings: dict, prompt: str | None = None) -> dict:
    created = ensure(client.project_create(project, preset="main-agent", extra={"agent": "main"}), scrubber, "create project")
    ops = [{"op": "configure", "agent": "main", "settings": settings}]
    if prompt is not None:
        ops.append({"op": "put_file", "path": "prompt.md", "content": prompt})
    return ensure(client.project_patch(project, ops, expected_revision=created["revision"]), scrubber, "configure project")


def create_leaf_project(client, scrubber, args, settings, prompt, *, target=TARGET):
    # Use the real Omni workspace module package as a source library, but
    # explicitly assemble a leaf Agent. Tool name filtering is not an effect
    # boundary: unused SDK/dynamic-assembly/delegate declarations must be
    # absent from the locked release, not merely hidden from the model.
    template="rsi-leaf-source-template"
    create_main_agent(client,scrubber,template,settings,prompt)
    compiled=client.release_check({"project_id":template})
    ensure(compiled,scrubber,"resolve Omni workspace modules")
    document=json.loads(compiled.raw)["bundle"]["document"]
    definition=document["programs"]["main"]["definition"]
    definition["tool_packs"]=[r for r in definition["tool_packs"] if r["id"].startswith("files.file-")]
    definition["bindings"]=[r for r in definition.get("bindings",[]) if r["id"]=="files.cwd"]
    definition["context_policies"]=[]
    definition.pop("recipe",None)
    key=lambda r:(r["id"],r["version"])
    by_ref={key(m["reference"]):m for m in document["modules"]}
    # The independent leaf experiment retains workspace rules, not the official
    # Main Agent's advisory task-resource context or future template extensions.
    # Keep the preregistered native leaf registry closed without broadening its
    # allow-list or changing any already-prepared release.
    definition["context_sources"]=[
        r for r in definition.get("context_sources",[])
        if by_ref[key(r)]["factory"]=="context.rules"
    ]
    roots=[definition["model"],definition["prompt"],*definition["tool_packs"],*definition["bindings"],
           *definition["context_sources"],*document.get("required_policies",[]),*document.get("required_governance",[])]
    retained={}
    while roots:
        ref=roots.pop()
        k=key(ref)
        if k in retained:continue
        module=by_ref[k]
        retained[k]=module
        roots.extend(module.get("dependencies",{}).values())
    document["modules"]=list(retained.values())
    # Retain the source-file authoring boundary and version the prompt from
    # its content, so the optimizer can still patch only prompt.md.
    prompt_key=key(definition["prompt"])
    retained[prompt_key]["reference"]={"$module":"main-agent-prompt"}
    retained[prompt_key]["config"]["text"]={"$file":"prompt.md"}
    definition["prompt"]={"$module":"main-agent-prompt"}
    document["name"]=target
    def file(content):return {"encoding":"utf8","content":content,"executable":False}
    source={"declaration":"preset.json","files":{
        "preset.json":file(json.dumps({"format":"nofy.preset/v1","system":document},ensure_ascii=False)),
        "project.json":file(json.dumps({"format":"nofy.project/v1","declaration":"preset.json","settings":"settings.json"})),
        "settings.json":file("{}"),"prompt.md":file(prompt)}}
    ensure(client.project_create(target,source=source,extra={"agent":"main"}),scrubber,"create closed leaf project")


def activate(client, scrubber, project: str) -> dict:
    check = ensure(client.release_check({"project_id": project}), scrubber, "release check")
    return ensure(client.request("POST", "/api/v1/releases/deploy",
                                payload={"mode": "activate", "source": {"project_id": project},
                                         "expected_release": check["release"], "expected_revision": "0"}),
                  scrubber, "activate seed")


def verify_external_deployment(args,manager,report,artifact_path,profile_file,case,out, *, trial_suffix=""):
    # No live source path or scoring catalog on the fresh host. The operator
    # CLI accepts locked source bytes and uses the actual case provider and
    # EvalEngine for derived release admission, execution and verification.
    retired=manager.work_dir/"retired-source-workspace"
    if manager.omni_ws_dir.exists():
        manager.omni_ws_dir.rename(retired)
    elif not retired.exists():
        raise RuntimeError("source workspace retirement evidence missing")
    case=dict(case,approval_policy="auto_approve_effects")
    case_file=manager.work_dir/("standalone-case"+trial_suffix+".json")
    case_file.write_text(json.dumps(case));case_file.chmod(0o600)
    state=out/("clean-independent-state"+trial_suffix)
    state.mkdir(mode=0o700)
    env=os.environ.copy()
    env.update(manager.extra_env)
    cmd=[args.nofyd_bin,"case-host-evaluate","--profile-file",str(profile_file),
         "--deployment",str(artifact_path),"--case-file",str(case_file),"--state-dir",str(state),
         "--trial","standalone-deployment"+trial_suffix,"--program","main"]
    completed=subprocess.run(cmd,env=env,capture_output=True,text=True,timeout=260)
    try:
        scored=json.loads(completed.stdout)
    except ValueError:
        scored={}
    report["independent_result"]=manager.scrubber.scrub_obj(scored)
    if completed.returncode:
        report["independent_error"]=manager.scrubber.scrub_text(completed.stderr)[-2000:]
    original=json.loads(artifact_path.read_text())["system"]["digest"]
    return (completed.returncode==0 and scored.get("passed") and scored.get("case_verifier_evidence")
            and scored.get("case_effective_release") not in (None,original) and not manager.omni_ws_dir.exists())


def model_settings(args, system: str, *, workspace: Path | None, builder: bool = False) -> dict:
    if getattr(args, "full_eval_contract", False):
        # The campaign gateway meters physical dispatch across all independent
        # Host authorities. No inferred model-endpoint token bounds and no
        # local Agent step/call quota in this new experiment.
        if not is_loopback_url(args.base_url) or args.api_key_env != "NOFY_EVAL_GATEWAY_TOKEN":
            raise ValueError("full Eval requires the authorized local campaign gateway")
        if getattr(args, "case_ceiling_override", None) is not None:
            raise ValueError("frozen historical ceilings do not apply to full Eval")
        return build_main_agent_settings(
            system_name=system, base_url=args.base_url, model=args.model,
            workspace_dir=workspace, api_key_ref=REF,
            workspace_enabled=workspace is not None, command_enabled=False,
            max_concurrency=2, max_output_tokens=8192 if builder else 2048,
            context_window=32768, max_steps=None, budget={},
            allowed_tools=["nofy_" + op.replace(".", "_") for op in OPS] if builder else
            (["read_file", "edit_file", "write_file", "list_files", "search_files"] if workspace else ["agent_messages"]))
    # Historical frozen experiment declaration, retained for exact replay.
    # This is NOT proof of the live endpoint's physical maxima. New campaigns
    # do not use this legacy token-reservation configuration.
    legacy_input = (32768 if args.task=="code" else 65536) if builder else (16384 if args.task=="code" else 32768)
    legacy_output = (4096 if args.task=="code" else 8192) if builder else 2048
    settings = build_main_agent_settings(endpoint_limits={"max_input_tokens":legacy_input,
                                                          "max_output_tokens":legacy_output},
                              system_name=system, base_url=args.base_url, model=args.model,
                              workspace_dir=workspace, api_key_ref=REF if args.api_key_env else None,
                              allow_private_networks=args.allow_private, workspace_enabled=workspace is not None,
                              command_enabled=False if args.task == "code" else workspace is not None, max_concurrency=2,
                              max_output_tokens=(4096 if args.task=="code" else 8192) if builder else 2048, context_window=32768 if builder or args.task!="code" else 16384,
                              max_steps=(32 if args.task=="code" else 64) if builder else 12, reasoning_effort="low",
                              budget={"max_model_calls": 40 if builder else 12,
                                      "max_tool_calls": 60 if builder else 24,
                                      "max_total_tokens": 240000 if builder else (100000 if args.task=="code" else 50000),
                                      "max_duration_ms": 480000 if builder else (180000 if args.task=="code" else 90000)},
                              allowed_tools=["nofy_" + op.replace(".", "_") for op in OPS] if builder else (
                                  ["read_file", "edit_file", "write_file", "list_files", "search_files"] if workspace else ["agent_messages"]))
    # Historical controlled topology approvals included explicit 120s/60s
    # transport limits. Preserve them on the new schema for frozen studies;
    # the ordinary product and full Eval do not inherit this legacy cap.
    settings["connection"].update({"timeout_ms": 120000, "idle_timeout_ms": 60000})
    # Operator-only preparation may choose a distinct finite case ceiling.
    override = getattr(args, "case_ceiling_override", None)
    if override is not None:
        if builder or override != {"max_model_calls": 16, "max_total_tokens": 100000}:
            raise ValueError("unsupported native case ceiling override")
        settings["budget"].update(override)
    return settings



def run(args) -> int:
    args.base_url = normalize_base_url(args.base_url)
    longitudinal = args.task == "longitudinal-data"
    snapshot_mode = args.task == "snapshot-distillation"
    full_eval = getattr(args, "full_eval_contract", False)
    if (longitudinal or snapshot_mode) and not full_eval:
        raise ValueError("longitudinal optimization requires the new campaign contract")
    deployment_checks = None
    snapshot = None
    if snapshot_mode:
        if not args.snapshot_file:
            raise ValueError("frozen snapshot file required")
        snapshot = json.loads(Path(args.snapshot_file).read_text())
        identity = snapshot.get("snapshot_digest")
        if identity != snapshot_digest({k:v for k,v in snapshot.items() if k!="snapshot_digest"}):
            raise ValueError("experience snapshot digest mismatch")
        profile, seed_prompt, task, deployment_checks = build_snapshot_profile(snapshot,TARGET)
    elif full_eval and args.task == "code":
        profile, seed_prompt, task, deployment_checks = full_code_profile()
    else:
        profile, seed_prompt, task = (profile_for_longitudinal_data(TARGET) if longitudinal else
                                      profile_for_data() if args.task == "data" else profile_for_code())
    scrubber = SecretScrubber()
    scrubber.register(args.base_url)
    manager = NofyDaemonManager(repo_root=ROOT, nofyd_bin=Path(args.nofyd_bin),
                                nofy_bin=Path(args.nofy_bin), scrubber=scrubber,
                                api_key_env=args.api_key_env, api_key_ref=REF,
                                concurrency=4, evolution_profiles=[] if args.task=="code" or full_eval else [profile])
    report: dict[str, Any] = {"task": args.task, "model": args.model, "dry_run": args.dry_run,
                              "status": "incomplete"}
    if snapshot_mode:
        report["snapshot_digest"] = snapshot["snapshot_digest"]
        report["snapshot_topic_count"] = snapshot["topic_count"]
    target_manager = None
    strict_dispatched=False
    boundary_complete=False
    out = Path(args.out_dir).resolve()
    out.mkdir(parents=True, exist_ok=True)
    try:
        client = NofyHttpClient(manager.start(), manager.token, scrubber=scrubber)
        target_settings = model_settings(args, TARGET, workspace=manager.omni_ws_dir if args.task == "code" else None)
        if args.task=="code" or full_eval:
            create_leaf_project(client,scrubber,args,target_settings,seed_prompt)
        else:
            create_main_agent(client, scrubber, TARGET, target_settings, seed_prompt)
        checked = client.release_check({"project_id": TARGET})
        baseline_check = ensure(checked, scrubber, "check seed")
        # The ordinary response body is scrubbed deliberately. Exact locked
        # definitions must be hashed from the authorized raw response, never
        # from a redacted URL or credential reference. Do not log this object.
        exact_check = json.loads(checked.raw)
        if manager.api_key_value and manager.api_key_value in json.dumps(exact_check):
            raise RuntimeError("release check exposed credential material")
        mode = "publish" if args.task=="code" and (args.leaf_smoke or args.leaf_deploy_smoke) else "activate"
        deploy_request={"mode":mode,"source":{"project_id":TARGET},"expected_release":baseline_check["release"]}
        if mode=="activate": deploy_request["expected_revision"]="0"
        baseline = ensure(client.request("POST","/api/v1/releases/deploy",payload=deploy_request),scrubber,"deploy seed")
        doc = exact_check["bundle"]["document"]
        pins = [canonical_digest(m) for m in doc["modules"] if m["factory"] != "prompt.static"]
        if full_eval:
            profile["round_limit"] = 2
            profile["campaign"] = {"mode": "optimization", "baseline_release": baseline["release"],
                                   "baseline_generation": "1"}
            profile["guard_before_activation"] = True
            profile["case_continuation"] = "require_observed_closure"
        if args.task=="code" or full_eval:
            mounts={}
            for module in doc["modules"]:
                if module["factory"]=="resource.process_local":
                    for m in module["config"]["paths"]:
                        grant={"path":m["path"],"canonical_path":str(Path(m["path"]).resolve(strict=True)),"execute":m.get("execute",False)}
                        mounts[m["path"]]=grant
            helper=manager.proc_daemon_bin
            blueprint={"pinned_module_digests":pins,"allow_prompt_changes":True}
            if args.task=="code":
                blueprint["leaf_process"]={"helper_path":str(helper),"helper_digest":hashlib.sha256(helper.read_bytes()).hexdigest(),"runtime_mounts":list(mounts.values())}
            case_config={"blueprint":blueprint,"credential_authority":"local",
                         "credential_env":{REF:"NOFY_CASE_SECRET_RSI_MODEL"} if args.api_key_env else {}}
            config_file=manager.work_dir/"leaf-profile-id.json"
            config_file.write_text(json.dumps(case_config))
            config_file.chmod(0o600)
            profile_id=subprocess.check_output([args.nofyd_bin,"case-host-profile-id","--file",str(config_file)],text=True).strip()
            profile["case_host"]=profile_id
            profile["case_continuation"]="require_observed_closure"
            profile["guard_before_activation"]=True
            manager.case_host_profile=case_config
            manager.evolution_profiles=[profile]
            if args.api_key_env:
                manager.extra_env["NOFY_CASE_SECRET_RSI_MODEL"]=manager.api_key_value
            client=NofyHttpClient(manager.restart(),manager.token,scrubber=scrubber)
            report["case_host_profile"]=profile_id
            if args.leaf_deploy_smoke and not args.dry_run:
                exported=client.release_inspect(baseline["release"],view="deployment")
                ensure(exported,scrubber,"export seed deployment")
                exact=json.loads(exported.raw)
                artifact=json.dumps(exact,ensure_ascii=False,indent=2)
                if manager.api_key_value and manager.api_key_value in artifact:
                    raise RuntimeError("refusing to export credential material")
                artifact_path=out/"seed-deployment.json";artifact_path.write_text(artifact+"\n");artifact_path.chmod(0o600)
                report["source_release"]=baseline["release"]
                ok=verify_external_deployment(args,manager,report,artifact_path,config_file,code_deploy_case(),out)
                report["status"]="standalone_seed_deployment_verified" if ok else "standalone_seed_deployment_failed"
                return 0 if ok else 1
            if args.leaf_smoke and not args.dry_run:
                strict_dispatched=True
                ensure(client.eval_run({"eval_id":"leaf-real-smoke","system":TARGET,"program":"main","candidate_release":baseline["release"],
                    "cases":[profile["cases"][0]],"case_host":profile_id,"case_continuation":"require_observed_closure","use_baseline_cache":False,"approval_policy":"auto_approve_effects","thresholds":{"min_pass_rate":1.0}}),scrubber,"real leaf smoke")
                diag,timed_out=client.eval_poll_until_terminal("leaf-real-smoke",timeout_sec=240)
                reports=client.eval_case_results("leaf-real-smoke")
                report["evaluation"]=diag.body
                report["cases"]=reports
                blocks=continuation_blocks([diag.body],[])
                if blocks:
                    report["case_continuation_blocks"]=blocks
                boundary_complete=not timed_out and completed_quality_campaign([diag.body],[])
                if not boundary_complete:
                    report["status"]="real_leaf_smoke_incomplete_retained_case"
                    return 1
                scored=reports.get(profile["cases"][0]["id"],{})
                if timed_out or diag.body.get("verdict")!="passed" or not scored.get("case_verifier_evidence") or scored.get("case_effective_release")==baseline["release"]:
                    report["status"]="real_leaf_smoke_failed"
                    return 1
                report["status"]="real_leaf_smoke_passed"
                return 0

        target = {"project_id": TARGET, "system": TARGET, "evaluation_profile": profile["id"],
                  "mutable_factories": ["prompt.static"], "pinned_module_digests": pins,
                  "required_policies": doc.get("required_policies", []),
                  "required_governance": doc.get("required_governance", [])}
        builder_settings = model_settings(args, BUILDER, workspace=None, builder=True)
        builder_settings.update(sdk_operations=OPS, sdk_build_targets=[target])
        authored_builder = create_main_agent(client, scrubber, BUILDER, builder_settings)
        if getattr(args, "projected_release_view", False):
            if not full_eval:
                raise ValueError("projected release view experiment requires full Eval")
            # A versioned builder component, not a product user preset, and not
            # a change to the candidate leaf's tools or trusted evaluation.
            projected = {"op":"upsert_module","module_id":"kernel-sdk","factory":"tool.kernel_sdk",
                         "config":{"allow_operations":OPS,"build_targets":[target],
                                   "attached_targets":["task","assemble"],
                                   "compact_release_model_view":True}}
            ensure(client.project_patch(BUILDER,[projected],expected_revision=authored_builder["revision"]),
                   scrubber,"configure model-facing release receipt projection")
            builder_check=client.release_check({"project_id":BUILDER})
            ensure(builder_check,scrubber,"verify projected SDK configuration")
            resolved=json.loads(builder_check.raw)["bundle"]["document"]
            if not any(m["factory"]=="tool.kernel_sdk" and m["config"].get("compact_release_model_view") is True
                       for m in resolved["modules"]):
                raise RuntimeError("projected SDK setting was not bound to builder release")
            report["projected_release_model_view"]=True
        builder = activate(client, scrubber, BUILDER)
        report.update(baseline_release=baseline["release"], builder_release=builder["release"])
        if args.dry_run:
            report["status"] = "prepared_no_model_calls"
            return 0
        goal = (task + "\nYou own the entire improvement cycle. You already have an authorized target project "
                + TARGET + " and a generic seed release (" + baseline["release"] + "). The driver will not author any candidate. "
                "Start with a project.inspect call to get the revision. Then project.patch: {project_id, expected_revision, ops:[{op:put_file,path:prompt.md,content:YOUR OWN CANDIDATE INSTRUCTIONS}]}. The tool schemas are already provided; do not repeatedly query them. You can directly author the candidate instructions. Do not inspect or export the seed deployment; do not edit trusted floors or pinned modules. "
                "Check source.project_id with include_bundle=false, then publish it with mode=publish, expected_release=the checked digest and include_bundle=false, before evaluation. "
                "Use eval.run with {eval_id:decimal round as a string,system:rsi-live-target,program:main,candidate_release:the returned digest,cases:[]}. Inspect the actual returned eval_id with wait_ms up to 30000. "
                "Use passed evidence and exact baseline_generation to submit the guard gate, wait until terminal. "
                "If rejected or rolled back, analyze the result and improve a fresh candidate within the granted rounds. "
                "On acceptance, report the exact accepted digest and gate ID. A trusted independent verifier will export the accepted deployment and run it. "
                "No external side-channel implementation, no change to model, policy floors or evaluation suite.")
        if full_eval:
            # Select before the independent one-shot withheld guard. A guard
            # rejection is terminal for this frozen campaign, not tuning data.
            goal = task + ("\nUse the authorized target project " + TARGET
                + " and active baseline " + baseline["release"] + ", generation 1. "
                  "Create your own candidate prompt via project.patch, check and publish the exact digest. "
                  "Compare at most two measured candidates against the SAME frozen baseline. "
                  "Use eval.run with decimal round, candidate digest and cases:[]; wait eval.inspect terminal. "
                  "Select a passing candidate only if there is real improvement without regression. Submit ONE "
                  "gate.promote with its exact eval_id and baseline_generation. The held-out guard is "
                  "one-shot; do not retry another candidate after guard selection. Never edit candidate "
                  "evaluation thresholds, fixtures, permissions or model. Report exact receipts. "
                  "An independent operator will export and test the accepted immutable artifact.")
        if getattr(args, "compact_builder", False):
            if not full_eval:
                raise ValueError("compact optimizer comparison requires full Eval contract")
            # Evidence-derived advice, not another permission floor or
            # a forced model-call limit. Keep exact native tools available.
            goal += ("\nPrior accepted optimization evidence: requesting include_bundle=true expanded one "
                     "release.check result to 315,627 characters; repeatedly carrying that payload inflated "
                     "later context without improving the independent gate. The digest and compact projection "
                     "are sufficient for check/publish. Prefer include_bundle=false on release.check and "
                     "release.deploy; inspect detailed schema only for a reported missing contract, and use "
                     "eval.inspect wait_ms up to 30000. Request broader evidence only when it is needed to "
                     "resolve a specific uncertainty. Preserve quality and the independent guard.")
        strict_dispatched=args.task=="code" or full_eval
        if strict_dispatched:
            goal += ("\nA campaign Error, aborted/incomplete evaluation, or case_continuation_block "
                     "is not a quality rejection. Preserve the retained authority, stop the experiment, "
                     "and do not try another round or promotion.")
        started = ensure(client.run_start({"run_id": "rsi-live-optimizer", "thread_id": "rsi-live-thread",
                                           "system": BUILDER, "program": "main", "text": goal}), scrubber, "start optimizer")
        run_id = started["run_id"]
        result, timed_out = client.wait_run_settled(run_id, timeout_sec=args.timeout, auto_approve=False)
        report["optimizer_result"] = result
        events = client.collect_run_events(run_id)
        report["optimizer_events"] = events
        eval_ids=sorted(campaign_receipt_ids(events,"nofy_eval_run","eval_id"))
        report["paired_evaluations"]=[]
        for eid in eval_ids:
            response=client.eval_inspect(eid,wait_ms=0)
            if response.status==200:
                report["paired_evaluations"].append(response.body)
        if not strict_dispatched:
            if timed_out:
                report["status"] = "optimizer_timeout"
                return 1
            if result.get("status") != "completed":
                report["status"] = "optimizer_" + str(result.get("status") or "unsettled")
                return 1
        # Read gate receipts from committed run evidence, never trust prose saying
        # success. Require the live active digest and independently accepted gate.
        gate_ids = campaign_receipt_ids(events,"nofy_gate_promote","gate_id")
        active = ensure(client.release_list(view="active", system=TARGET), scrubber, "inspect target active")
        active_id = (active.get("active") or {}).get("release")
        accepted = None
        report["gates"] = []
        for gate_id in sorted(gate_ids):
            gate = ensure(client.gate_status(gate_id, wait_ms=0), scrubber, "inspect actual gate")
            report["gates"].append(gate)
            if gate.get("state") == "accepted" and gate.get("candidate_release") == active_id:
                accepted = gate
        if strict_dispatched:
            blocks=continuation_blocks(report["paired_evaluations"],report["gates"])
            if blocks:
                report["case_continuation_blocks"]=blocks
            boundary_complete=(not timed_out and result.get("status")=="completed"
                and len(report["paired_evaluations"])==len(eval_ids)
                and admitted_receipts_complete(events)
                and completed_quality_campaign(report["paired_evaluations"],report["gates"]))
            if not boundary_complete:
                report["status"]="optimizer_incomplete_retained_case"
                return 1
        if not accepted or active_id == baseline["release"]:
            report["status"] = "no_accepted_improvement"
            return 1
        evaluation = ensure(client.eval_inspect(accepted["eval_id"], wait_ms=0), scrubber, "inspect accepted evaluation")
        report["evaluation"] = evaluation
        if evaluation.get("verdict") != "passed":
            report["status"] = "accepted_without_passed_eval"
            return 1
        exported = client.release_inspect(active_id,view="deployment")
        ensure(exported,scrubber,"export accepted release")
        deployment=json.loads(exported.raw)
        if deployment["system"]["digest"] != active_id:
            raise RuntimeError("export identity differs from accepted release")
        artifact = json.dumps(deployment, ensure_ascii=False, indent=2)
        if any(secret and secret in artifact for secret in (manager.api_key_value,manager.token)):
            raise RuntimeError("refusing to save artifact containing credential material")
        artifact_path=out/"accepted-deployment.json"
        artifact_path.write_text(artifact+"\n",encoding="utf-8")
        artifact_path.chmod(0o600)
        report["accepted_release"] = active_id
        if snapshot_mode:
            # The optimizer has terminated and the immutable accepted release is
            # frozen. Operator-only re-evaluation of the same sealed six cases
            # under both source snapshot and compact artifact: not another
            # guard attempt or learning signal. Each arm is a fresh case Host.
            sealed_id = "snapshot-sealed-paired-reuse"
            # The accepted optimizer gate closed the earlier work, not this
            # newly admitted independent replay. Fence cleanup until the new
            # paired case archives also reach observed terminal closure.
            boundary_complete = False
            ensure(client.eval_run({"protocol":"nofy.eval/v1","eval_id":sealed_id,"system":TARGET,
                "program":"main","baseline_release":baseline["release"],"candidate_release":active_id,
                "cases":profile["guard_cases"],"case_host":profile_id,
                "case_continuation":"require_observed_closure","use_baseline_cache":False,
                "change_policy":profile["change_policy"],"thresholds":profile["thresholds"]}),
                scrubber,"independent sealed equal-task replay")
            diag, timed_out = client.eval_poll_until_terminal(sealed_id,timeout_sec=600)
            report["sealed_paired_evaluation"] = diag.body
            if (timed_out or diag.body.get("verdict") not in ("passed","rejected")
                    or diag.body.get("case_continuation_block")):
                report["status"]="sealed_reuse_incomplete"
                return 1
            report["sealed_paired_cases"] = {arm:client.eval_case_results(sealed_id,case_arm=arm)
                                               for arm in ("baseline","candidate")}
            expected_ids = {c["id"] for c in profile["guard_cases"]}
            boundary_complete = sealed_pair_complete(diag.body, timed_out, report["sealed_paired_cases"], expected_ids)
            if not boundary_complete:
                report["status"]="sealed_reuse_incomplete_archive"
                return 1
            # Preserve every row. If compact is less accurate than the full
            # snapshot on sealed tasks, don't claim a cost improvement.
            if diag.body.get("verdict") != "passed":
                report["status"]="sealed_reuse_rejected"
                return 1

        if args.task == "code":
            if deployment_checks is None:
                ok=verify_external_deployment(args,manager,report,artifact_path,config_file,code_deploy_case(),out)
            else:
                rows = []
                for i, case in enumerate(deployment_checks):
                    result = {}
                    passed = verify_external_deployment(args,manager,result,artifact_path,config_file,case,out,
                                                        trial_suffix=f"-{i}")
                    rows.append({"id":case["id"],"passed":passed,**result})
                report["independent_deployment_cases"] = rows
                ok=all(row["passed"] for row in rows)
            report["status"]="accepted_and_independently_verified" if ok else "independent_code_deployment_failed"
            return 0 if ok else 1
        target_manager = NofyDaemonManager(repo_root=ROOT, nofyd_bin=Path(args.nofyd_bin),
                                          nofy_bin=Path(args.nofy_bin), scrubber=scrubber,
                                          api_key_env=args.api_key_env, api_key_ref=REF,
                                          concurrency=2, load_authoring_registries=False)
        independent = NofyHttpClient(target_manager.start(), target_manager.token, scrubber=scrubber)
        imported = ensure(independent.request("POST", "/api/v1/releases/deploy",
                                              payload={"mode": "publish", "source": {"document": deployment},
                                                       "expected_release": active_id}), scrubber, "independent import")
        if imported["release"] != active_id:
            raise RuntimeError("independent imported release differs")
        ensure(independent.request("POST", "/api/v1/releases/deploy",
                                   payload={"mode": "activate", "source": {"release": active_id},
                                            "expected_release": active_id, "expected_revision": "0"}), scrubber, "independent activation")
        if longitudinal or snapshot_mode:
            rows = []
            for index, case in enumerate(deployment_checks if snapshot_mode else deployment_cases()):
                ir = ensure(independent.run_start({"run_id": f"rsi-independent-{index}",
                   "thread_id": f"rsi-independent-thread-{index}", "system": TARGET,
                   "program": "main", "text": case["input"]}), scrubber, "independent longitudinal deployment")
                result, timed_out = independent.wait_run_settled(ir["run_id"], timeout_sec=120, auto_approve=False)
                try:
                    output = json.loads((result.get("outcome") or {}).get("output", ""))
                    matched = output.get("results") == case["assertions"]["json_pointer_equals"]["/results"]
                except (ValueError, TypeError, AttributeError):
                    matched = False
                rows.append({"id":case["id"], "passed":not timed_out and result.get("status")=="completed" and matched,
                             "result":result, "events":independent.collect_run_events(ir["run_id"])})
            report["independent_deployment_cases"] = rows
            report["status"] = "accepted_and_independently_verified" if all(r["passed"] for r in rows) else "independent_task_failed"
            return 0 if all(r["passed"] for r in rows) else 1
        independent_run = ensure(independent.run_start({"run_id": "rsi-independent",
                                                       "thread_id": "rsi-independent-thread", "system": TARGET,
                                                       "program": "main", "text": data_input(923, False)}),
                                 scrubber, "independent run")
        actual, timed_out = independent.wait_run_settled(independent_run["run_id"], timeout_sec=90, auto_approve=False)
        report["independent_result"] = actual
        if timed_out or actual.get("status") != "completed" or actual.get("outcome", {}).get("output", "").strip() != "CEDAR":
            report["status"] = "independent_task_failed"
            return 1
        report["status"] = "accepted_and_independently_verified"
        return 0
    except (RuntimeError, OSError, KeyError, ValueError) as exc:
        report["error"] = scrubber.scrub_text(exc)
        print(report["error"], file=sys.stderr)
        return 1
    finally:
        if target_manager is not None:
            target_manager.cleanup()
        if strict_dispatched and not boundary_complete:
            report["retained_authority"]=manager.retain_unresolved()
        else:
            manager.cleanup()
        (out / "rsi-report.json").write_text(json.dumps(scrubber.scrub_obj(report), ensure_ascii=False, indent=2)+"\n",
                                            encoding="utf-8")
        print("RSI status:", report["status"])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--api-key-env", help="Name of an authorized existing environment variable")
    parser.add_argument("--allow-private", action="store_true")
    parser.add_argument("--task", choices=["data", "code", "longitudinal-data", "snapshot-distillation"], default="data")
    parser.add_argument("--nofyd-bin", default=str(ROOT / "target/debug/nofyd"))
    parser.add_argument("--nofy-bin", default=str(ROOT / "target/debug/nofy"))
    parser.add_argument("--out-dir", required=True)
    parser.add_argument("--timeout", type=float, default=600)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--full-eval-contract", action="store_true", help="Use the new local shared campaign gateway, without historical inferred token ceilings.")
    parser.add_argument("--projected-release-view", action="store_true", help="New experimental SDK model result projection; raw full receipt is retained.")
    parser.add_argument("--snapshot-file", help="Private immutable evidence snapshot for snapshot-distillation only.")
    parser.add_argument("--compact-builder", action="store_true", help="Paired repeat with evidence-derived compact-authoring advice, no altered capability floors.")
    modes=parser.add_mutually_exclusive_group()
    modes.add_argument("--leaf-smoke",action="store_true",help="Run only one actual independent leaf coding case; no optimizer.")
    modes.add_argument("--leaf-deploy-smoke",action="store_true",help="Verify an unmodified exported seed in a fresh standalone authority.")
    return run(parser.parse_args())


if __name__ == "__main__":
    sys.exit(main())
