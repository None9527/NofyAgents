"""Paired long-horizon memory experiment through normal Main Agent sessions."""
from __future__ import annotations

import json
import time
import uuid

from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .longitudinal import ARMS, MEMORY_TOOLS, build_cases, memory_ops, ordered_arms, summarize
from .main_agent import deploy_main_agent_project
from .security import SecretScrubber


def successful_memory_writes(events):
    calls = {}
    count = 0
    for env in events:
        event = env.get("event") or {}
        run_id = (env.get("scope") or {}).get("run_id")
        if event.get("type") == "tool_started":
            call = event.get("call") or {}
            arguments = call.get("arguments") or {}
            if isinstance(arguments, str):
                try:
                    arguments = json.loads(arguments)
                except ValueError:
                    arguments = {}
            if call.get("name") == "memory" and isinstance(arguments, dict):
                calls[(run_id, call.get("id"))] = arguments.get("operation")
        elif event.get("type") == "tool_completed":
            op = calls.pop((run_id, event.get("call_id")), None)
            if op in {"remember", "revise", "forget", "undo"} and event.get("is_error") is False:
                count += 1
    return count


def intact_receipts(row):
    return all(row["checks"][k] for k in
               ("ledger", "confirmed_usage", "physical_dispatch", "settled_gateway", "terminal"))


def run_longitudinal(args, gateway, *, root, key_env, phase_dir, task_result, write_once):
    diagnostic = args.phase == "diagnose-memory"
    arms = ("experience",) if diagnostic else ARMS
    cases = build_cases()[:1] if diagnostic else build_cases()
    manifest = {"protocol": "nofy.full-agent-eval/v1", "stage": "longitudinal-memory",
                "model": gateway.model, "arms": list(arms),
                "cases": cases, "planned_task_runs": len(cases) * len(arms),
                "feedback": "training-only pass/fail in the same session; no withheld feedback",
                "control": "fresh sessions; no project memory, no historical run tools or workspace",
                "experience": "same capabilities + public durable project memory",
                "restarts": [2, 4]}
    phase_name = {"diagnose-memory":"memory-diagnostic-v1", "longitudinal-v2":"longitudinal-memory-v2"}.get(args.phase, "longitudinal-memory")
    out = phase_dir(args.state_dir, phase_name, manifest)
    scrubber = SecretScrubber()
    scrubber.register(gateway.token)
    hosts, clients, deploys = {}, {}, {}
    rows, failure, cleanup = [], None, {}
    seen_sessions = set()
    try:
        for arm in arms:
            daemon = NofyDaemonManager(repo_root=root, nofyd_bin=args.nofyd_bin, nofy_bin=args.nofy_bin,
                                       api_key_env=key_env, scrubber=scrubber, concurrency=4, keep_state=True)
            hosts[arm] = daemon
            clients[arm] = NofyHttpClient(daemon.start(), daemon.token, scrubber=scrubber)
            sys_name = f"longitudinal-{arm}"
            patch = memory_ops("longitudinal-" + uuid.uuid4().hex, str(uuid.uuid4())) if arm == "experience" else []
            dep = deploy_main_agent_project(clients[arm], project_id=sys_name,
                                            system_name=sys_name, base_url=gateway.base_url,
                                            model=gateway.model, workspace_dir=None,
                                            has_api_key=True, api_key_ref=daemon.api_key_ref,
                                            extra_patch_ops=patch,
                                            settings_overrides={"workspace_enabled": False, "command_enabled": False,
                                                                "allowed_tools": MEMORY_TOOLS + (["memory"] if patch else []),
                                                                "max_concurrency": 4})
            deploys[arm] = dep
            write_once(out / f"{arm}-host.json", {"state_dir": str(daemon.state_dir),
                                                 "release": dep["release"], "project": sys_name})
        last_wave = None
        for case in cases:
            wave = case["wave"]
            if wave != last_wave and wave in manifest["restarts"]:
                for arm in arms:
                    new_url = hosts[arm].restart(hard_kill=False)
                    clients[arm] = NofyHttpClient(new_url, hosts[arm].token, scrubber=scrubber)
                    write_once(out / f"restart-w{wave}-{arm}.json",
                               {"release": deploys[arm]["release"], "start_count": hosts[arm].start_count})
            last_wave = wave
            for arm in ordered_arms(case, arms):
                trial = {**case, "id": arm + "-" + case["id"]}
                result = task_result(clients[arm], gateway, trial, deploys[arm], out, scrubber)
                session = result["session_id"]
                if not session or session in seen_sessions:
                    raise RuntimeError("fresh-session contract violated")
                seen_sessions.add(session)
                stats = result["stats"]
                writes = successful_memory_writes(result["events"])
                row = {"arm": arm, "case": case["id"], "family": case["family"], "wave": wave,
                       "recall": case["recall"], "heldout": case["heldout"], "passed": result["passed"],
                       "total_confirmed_tokens": stats["total_confirmed_tokens"],
                       "physical_attempts": result["gateway_after"]["admitted_attempts"] - result["gateway_before"]["admitted_attempts"],
                       "wall_ms": result["wall_ms"], "human_questions": stats["human_gate_events"],
                       "memory_writes": writes, "feedback_tokens": 0, "feedback_attempts": 0,
                       "checks": result["checks"]}
                # A missing result, unsettled gateway or missing ledger is an
                # experiment blocker, not a model failure to average away.
                if not intact_receipts(result):
                    rows.append(row)
                    write_once(out / (trial["id"] + ".row.json"), row)
                    raise RuntimeError("longitudinal task had unresolved execution evidence")
                if not case["heldout"] and not diagnostic:
                    # Both arms receive precisely the same kind of measured
                    # training feedback. No gold answer or withheld diagnosis.
                    feedback = {"id": trial["id"] + "-feedback", "expected": "ACK",
                                "prompt": "Independent verifier: " + ("all requested answer fields matched."
                                         if result["checks"]["goal"] else "answer did not match the current task contract.")
                                + " This is the closeout of this training task. Preserve grounded reusable experience "
                                  "for future project work if worthwhile; do not record a failed answer as verified. Reply ACK."}
                    received = task_result(clients[arm], gateway, feedback, deploys[arm],
                                           out, scrubber, session_id=session)
                    row["feedback_tokens"] = received["stats"]["total_confirmed_tokens"]
                    row["feedback_attempts"] = received["gateway_after"]["admitted_attempts"] - received["gateway_before"]["admitted_attempts"]
                    row["memory_writes"] += successful_memory_writes(received["events"])
                    row["human_questions"] += received["stats"]["human_gate_events"]
                    if not intact_receipts(received):
                        rows.append(row)
                        write_once(out / (trial["id"] + ".row.json"), row)
                        raise RuntimeError("longitudinal feedback had unresolved execution evidence")
                rows.append(row)
                write_once(out / (trial["id"] + ".row.json"), row)
            if case["id"] == cases[-1]["id"] or cases[cases.index(case) + 1]["wave"] != wave:
                write_once(out / f"wave-{wave}-summary.json", {"rows": summarize(rows), "gateway": gateway.summary()})
    except Exception as exc:
        failure = scrubber.scrub_text(exc)
    finally:
        for arm, daemon in hosts.items():
            cleanup[arm] = daemon.cleanup()
        write_once(out / "cleanup.json", cleanup)
    summary = {"complete": failure is None and len(rows) == manifest["planned_task_runs"],
               "planned": manifest["planned_task_runs"], "executed": len(rows),
               "failure": failure, "wave_metrics": summarize(rows), "gateway": gateway.summary(),
               "cleanup": cleanup, "rows": rows,
               "note": "Two-arm memory experiment; scoped artifact-evolution arm is a separate gate."}
    write_once(out / "summary.json", scrubber.scrub_obj(summary))
    print(json.dumps({"complete": summary["complete"], "executed": len(rows),
                      "planned": summary["planned"], "gateway": summary["gateway"]}, ensure_ascii=False), flush=True)
    return 0 if summary["complete"] and all(x["remaining_orphans"] == 0 for x in cleanup.values()) else 1
