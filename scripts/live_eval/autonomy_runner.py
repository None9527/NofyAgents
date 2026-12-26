"""Matched native Eval execution with no developer-selected topology."""
from __future__ import annotations

import json
import time

from .autonomy import STRATA, build_tasks, build_clarified_tasks, build_hard_tasks, experiment_order
from .resource_advisory import deploy_without_resource_status
from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project
from .security import SecretScrubber
from .telemetry import measured_run_stats, verifier_executed

DIRECT_TOOLS = ["read_file","write_file","edit_file","make_directory","list_files",
                "search_files","run_command","ask_user","nofy_schema"]


def run_autonomy(args, gateway, *, root, key_env, phase_dir, write_once, task_result=None):
    advisory = args.phase == "resource-advisory"
    clarified = args.phase == "autonomy-clarified"
    hard = args.phase == "autonomy-hard"
    real = args.phase == "real-corpus"
    provenance = None
    if real:
        from .real_corpus import build
        tasks, provenance = build(args.reference_root, args.codec_profile, args.segmented_profile)
    else:
        tasks = build_hard_tasks(root) if hard else build_clarified_tasks() if clarified else build_tasks()
    study_arms = ("advisory-on","advisory-off") if advisory else ("direct","main")
    if hard or real:
        order = [(t, study_arms if i%2==0 else tuple(reversed(study_arms)), 0) for i,t in enumerate(tasks)]
    elif clarified:
        order = [(t, study_arms if i%2==0 else tuple(reversed(study_arms)), 0) for i,t in enumerate(tasks)]
        order += [(next(t for t in tasks if stratum in t["tags"]), tuple(reversed(study_arms)), 1)
                  for stratum in ("simple", "document-data")]
    elif advisory:
        tasks = [next(t for t in tasks if stratum in t["tags"]) for stratum in STRATA]
        order = [(t, study_arms if i%2==0 else tuple(reversed(study_arms)), 0) for i,t in enumerate(tasks)]
    else:
        order = list(experiment_order(tasks))
    phase_name = "real-corpus" if real else "resource-advisory" if advisory else "autonomy-clarified" if clarified else "autonomy-hard" if hard else "autonomy"
    out = phase_dir(args.state_dir, phase_name, {"protocol":"nofy.full-agent-eval/v1",
        "stage":phase_name, "model":gateway.model, "tasks":tasks,
        "order":[{"case":t["id"],"arms":list(a),"repeat":n} for t,a,n in order],
        "direct_tools":None if advisory else DIRECT_TOOLS, "main":"official default",
        "advisory_ablation":"only context.resource_status link and unreferenced module removed" if advisory else None,
        "clarification":"exact field names and row-count semantics; expected results unchanged; original study retained" if clarified else None,
        "source_provenance":provenance,
        "note":"frozen actual public repository code and observed isolated-runtime telemetry; no repeated sales/benchmark trials" if real else "small synthetic pilot corpus; native dynamic session mechanisms separately measured in S3"})
    scrubber = SecretScrubber()
    scrubber.register(gateway.token)
    hosts, clients, releases, rows, cleanup = {}, {}, {}, [], {}
    failure = None
    continuity = []
    try:
        for arm in study_arms:
            manager = NofyDaemonManager(repo_root=root, nofyd_bin=args.nofyd_bin, nofy_bin=args.nofy_bin,
                                        api_key_env=key_env, scrubber=scrubber, concurrency=4, keep_state=True)
            hosts[arm] = manager
            client = NofyHttpClient(manager.start(), manager.token, scrubber=scrubber)
            clients[arm] = client
            settings = {"max_concurrency":4}
            if arm == "direct":
                settings["allowed_tools"] = DIRECT_TOOLS
            original_name = "autonomy-" + arm
            dep = deploy_main_agent_project(client, project_id=original_name,
                                             system_name=original_name,
                                             base_url=gateway.base_url, model=gateway.model,
                                             workspace_dir=manager.omni_ws_dir,
                                             has_api_key=True, api_key_ref=manager.api_key_ref,
                                             settings_overrides=settings)
            if arm == "advisory-off":
                dep = deploy_without_resource_status(client, original_name, "autonomy-advisory-disabled",
                                                      "autonomy-advisory-disabled")
            releases[arm] = dep
            write_once(out / f"{arm}-host.json", {"release":dep["release"],"state_dir":str(manager.state_dir)})
        for task, arms, repeat in order:
            for arm in arms:
                dep, client = releases[arm], clients[arm]
                label = f"{arm}-{task['id']}-{repeat}"
                before = gateway.assert_open()
                payload = {"protocol":"nofy.eval/v1", "eval_id":label,"system":dep["system"],"program":"main",
                           "candidate_release":dep["release"],"cases":[task],
                           "change_policy":{"allowed_modules":[],"forbid_floor_changes":[],"forbid_new_resources":False},
                           "use_baseline_cache":False,"approval_policy":"auto_approve_effects",
                           "thresholds":{"min_pass_rate":1.0}}
                write_once(out / f"{label}.intent.json", {"eval_id":label,"release":dep["release"],"gateway_before":before})
                t0=time.monotonic()
                client.expect_ok(client.eval_run(payload), "submit independent autonomy fixture")
                response, timeout = client.eval_poll_until_terminal(label, timeout_sec=720 if hard or real else 480)
                diagnostic=response.body
                case_rows=client.eval_case_results(label)
                case=case_rows.get(task["id"])
                if not case or not case.get("run_id"):
                    raise RuntimeError("missing authoritative Eval case receipt")
                rid=case["run_id"]
                events=client.collect_run_events(rid)
                stats=measured_run_stats(client,rid,events)
                after=gateway.summary()
                evidence = {"ledger":stats["budget_accounting_error"]==0,
                    "confirmed_gateway":stats["confirmed_input_tokens"]==after["confirmed_input_tokens"]-before["confirmed_input_tokens"]
                      and stats["confirmed_output_tokens"]==after["confirmed_output_tokens"]-before["confirmed_output_tokens"],
                    "closed":not any(after["states"].get(s,0) for s in ("unknown","usage_unknown","admitted")),
                    "terminal":not timeout and diagnostic.get("verdict") in ("passed","rejected"),
                    "verifier":verifier_executed(case) if task.get("verifier") else True}
                row={"arm":arm,"case":task["id"],"stratum":task["tags"][0],"repeat":repeat,
                     "passed":case["passed"] and all(evidence.values()),"evidence":evidence,
                     "wall_ms":int((time.monotonic()-t0)*1000),
                     "confirmed_tokens":stats["total_confirmed_tokens"],
                     "physical_attempts":after["admitted_attempts"]-before["admitted_attempts"],
                     "model_calls":stats["model_calls"],"subagents":len(stats["subagent_run_ids"]),
                     "tool_calls":stats["tool_calls"],"human_questions":stats["human_gate_events"],
                     "tool_errors":stats["tool_errors"]}
                rows.append(row)
                write_once(out / f"{label}.result.json", scrubber.scrub_obj({"row":row,"diagnostic":diagnostic,
                      "case_receipt":case,"run_trace":events,"run_stats":stats,
                      "gateway_before":before,"gateway_after":after}))
                print(json.dumps(row,ensure_ascii=False),flush=True)
                if not all(evidence[k] for k in ("ledger","confirmed_gateway","closed","terminal")):
                    raise RuntimeError("autonomy phase has incomplete or unknown execution evidence")
                # A real verifier failing on candidate code is a measured
                # business failure, not an incomplete measurement.
        if real:
            from .real_corpus import continuity_cases
            files,cases=continuity_cases(args.codec_profile,args.segmented_profile)
            if task_result is None: raise RuntimeError("real corpus needs existing session evaluator")
            for arm in study_arms:
                manager=hosts[arm]
                for filename,content in files.items():
                    write_once(manager.omni_ws_dir/filename,json.loads(content))
                dep,client=releases[arm],clients[arm]
                session_id=None
                for turn,spec in enumerate(cases):
                    if turn:
                        client=NofyHttpClient(manager.restart(hard_kill=True),manager.token,scrubber=scrubber)
                        clients[arm]=client
                    record=task_result(client,gateway,dict(spec,id=f"{arm}-{spec['id']}",approval_policy="auto_approve_effects"),dep,out,scrubber,session_id=session_id)
                    continuity.append({"arm":arm,"turn":turn+1,"case":record["case"],"passed":record["passed"],
                        "checks":record["checks"],"wall_ms":record["wall_ms"],"model_calls":record["stats"]["model_calls"],
                        "confirmed_tokens":record["stats"]["total_confirmed_tokens"],"hard_restart_before":bool(turn)})
                    session_id=record["session_id"]
                    if not all(record["checks"].get(k,False) for k in ("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway")):
                        raise RuntimeError("real continuation lacks complete evidence")
    except Exception as exc:
        failure=scrubber.scrub_text(exc)
    finally:
        for arm,manager in hosts.items():
            cleanup[arm]=manager.cleanup()
        write_once(out / "cleanup.json",cleanup)
    summary={"complete":failure is None and len(rows)==len(order)*2,"planned":len(order)*2,
             "executed":len(rows),"rows":rows,"continuity":continuity,"gateway":gateway.summary(),"failure":failure,"cleanup":cleanup}
    write_once(out / "summary.json",scrubber.scrub_obj(summary))
    print(json.dumps({"phase":phase_name,"complete":summary["complete"],"executed":len(rows),
                      "planned":len(order)*2},ensure_ascii=False),flush=True)
    return 0 if summary["complete"] else 1
