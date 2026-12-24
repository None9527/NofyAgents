"""Read-only cold reference on the exact sealed snapshot reuse tasks."""
from __future__ import annotations

import importlib.util
import json
import subprocess
from types import SimpleNamespace

from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .security import SecretScrubber
from .snapshot_distillation import task_cases, case_spec


def run_snapshot_cold(args,gateway,*,root,key_env,phase_dir,write_once):
    cases=[case_spec(r) for r in task_cases() if r["split"]=="guard"]
    out=phase_dir(args.state_dir,"snapshot-cold",{"protocol":"nofy.full-agent-eval/v1",
        "stage":"sealed-cold-reference","model":gateway.model,"cases":cases,
        "note":"same model, closed leaf tool rights, no experience; no training or guard feedback"})
    spec=importlib.util.spec_from_file_location("rsi_live",root/"scripts/run-rsi-live.py")
    rsi=importlib.util.module_from_spec(spec)
    spec.loader.exec_module(rsi)
    scrubber=SecretScrubber()
    scrubber.register(gateway.token)
    manager=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
                              scrubber=scrubber,api_key_env=key_env,api_key_ref=rsi.REF,
                              concurrency=2,keep_state=True)
    report={"status":"incomplete"}
    try:
        before=gateway.assert_open()
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrubber)
        target="snapshot-cold-target"
        exp=SimpleNamespace(base_url=gateway.base_url,model=gateway.model,api_key_env=key_env,
                            task="data",full_eval_contract=True)
        settings=rsi.model_settings(exp,target,workspace=None)
        prompt=("You are the project operations Agent. Honor the requested policy revision, not unrelated distractors. "
                "Return exact ordered results JSON; if the relevant project policy is missing, do not invent it.")
        rsi.create_leaf_project(client,scrubber,exp,settings,prompt,target=target)
        checked=client.release_check({"project_id":target})
        rsi.ensure(checked,scrubber,"check cold reference")
        document=json.loads(checked.raw)["bundle"]["document"]
        pins=[rsi.canonical_digest(m) for m in document["modules"] if m["factory"]!="prompt.static"]
        active=rsi.activate(client,scrubber,target)
        blueprint={"blueprint":{"pinned_module_digests":pins,"allow_prompt_changes":True},
                   "credential_authority":"local","credential_env":{rsi.REF:"NOFY_CASE_SECRET_RSI_MODEL"}}
        profile_file=manager.work_dir/"cold-case-profile.json"
        profile_file.write_text(json.dumps(blueprint))
        profile_file.chmod(0o600)
        profile_id=subprocess.check_output([args.nofyd_bin,"case-host-profile-id","--file",str(profile_file)],text=True).strip()
        manager.case_host_profile=blueprint
        manager.extra_env["NOFY_CASE_SECRET_RSI_MODEL"]=manager.api_key_value
        client=NofyHttpClient(manager.restart(),manager.token,scrubber=scrubber)
        eval_id="snapshot-cold-sealed"
        payload={"protocol":"nofy.eval/v1","eval_id":eval_id,"system":target,"program":"main",
                 "candidate_release":active["release"],"cases":cases,"case_host":profile_id,
                 "case_continuation":"require_observed_closure","use_baseline_cache":False,
                 "approval_policy":"fail_on_pause","thresholds":{"min_pass_rate":1.0},
                 "change_policy":{"forbid_new_resources":False,"allowed_modules":[],"forbid_floor_changes":[]}}
        client.expect_ok(client.eval_run(payload),"sealed cold reference")
        response,timed_out=client.eval_poll_until_terminal(eval_id,timeout_sec=600)
        report.update(diagnostic=response.body,gateway_before=before,gateway_after=gateway.summary(),
                      release=active["release"])
        if not timed_out and response.body.get("verdict") in ("passed","rejected"):
            report["cases"]=client.eval_case_results(eval_id)
            report["status"]="complete"
    except (RuntimeError,OSError,KeyError,ValueError,subprocess.SubprocessError) as exc:
        report["error"]=scrubber.scrub_text(exc)
    finally:
        report["cleanup"]=manager.cleanup()
    write_once(out/"summary.json",scrubber.scrub_obj(report))
    print(json.dumps({"phase":"snapshot-cold","status":report["status"]},ensure_ascii=False),flush=True)
    return 0 if report["status"]=="complete" else 1
