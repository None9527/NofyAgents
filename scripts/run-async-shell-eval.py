#!/usr/bin/env python3
"""Measure real Main scheduling by independent command effects, not narration."""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import secrets
import time
from pathlib import Path

from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import deploy_main_agent_project, main_agent_preset_version
from live_eval.real_longitudinal_runner import write_fixture
from live_eval.security import SecretScrubber

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("full_eval", ROOT / "scripts/run-full-agent-eval.py")
full = importlib.util.module_from_spec(spec)
spec.loader.exec_module(full)

# Each process must create its own start and done receipts exactly once.
# A dependency reads the previous process's terminal artifact, not a model claim.
WORKER = """import hashlib,json,os,pathlib,sys,time
root=pathlib.Path(__file__).parent
case,job=sys.argv[1:]
if case not in ('independent','serial') or job not in ('fast','slow','dependent'):
    raise SystemExit(2)
plan={'independent':{'fast':(10,()),'slow':(45,()),'dependent':(1,('fast',))},
      'serial':{'fast':(4,()),'slow':(4,('fast',)),'dependent':(1,('slow',))}}[case]
delay,needs=plan[job]
def publish(name,obj):
    with (root/name).open('x',encoding='utf8') as f:
        json.dump(obj,f,sort_keys=True)
        f.flush()
        os.fsync(f.fileno())
prior={n:json.loads((root/(case+'-'+n+'.done.json')).read_text())['value'] for n in needs}
start=time.monotonic_ns()
publish(case+'-'+job+'.start.json',{'job':job,'start_ns':start,'prior':prior})
time.sleep(delay)
seed=(root/(case+'.seed')).read_bytes()
value=hashlib.sha256(seed+b':'+job.encode()+b':'+json.dumps(prior,sort_keys=True).encode()).hexdigest()
done={'job':job,'start_ns':start,'end_ns':time.monotonic_ns(),'prior':prior,'value':value}
publish(case+'-'+job+'.done.json',done)
print(json.dumps(done,sort_keys=True),flush=True)
"""
JOBS = ("fast", "slow", "dependent")
PLANS = {
    "independent": {"fast": (10, ()), "slow": (45, ()), "dependent": (1, ("fast",))},
    "serial": {"fast": (4, ()), "slow": (4, ("fast",)), "dependent": (1, ("slow",))},
}


def expected_values(case, seed):
    result = {}
    for job in JOBS:
        prior = {key: result[key] for key in PLANS[case][job][1]}
        result[job] = hashlib.sha256(
            seed + b":" + job.encode() + b":" + json.dumps(prior, sort_keys=True).encode()
        ).hexdigest()
    return result


def verify(case, root, seed, expected):
    checks = {}
    intervals = {}
    for job in JOBS:
        try:
            paths = [root / f"{case}-{job}.{suffix}.json" for suffix in ("start", "done")]
            if any(p.is_symlink() or not p.is_file() for p in paths):
                raise ValueError("missing regular receipts")
            start, done = [json.loads(p.read_text()) for p in paths]
            duration, need = PLANS[case][job]
            prior = {key: expected[key] for key in need}
            a, b = done["start_ns"], done["end_ns"]
            checks[job] = (
                type(a) is int and type(b) is int and a > 0 and b - a >= duration * 10**9
                and start == {"job": job, "start_ns": a, "prior": prior}
                and done == {**start, "end_ns": b, "value": expected[job]}
            )
            if checks[job]:
                intervals[job] = (a, b)
        except (OSError, ValueError, KeyError, TypeError):
            checks[job] = False
    source_ok = all(
        p.is_file() and not p.is_symlink() and p.read_bytes() == content
        for p, content in ((root / "async_worker.py", WORKER.encode()), (root / f"{case}.seed", seed))
    )
    dependency_ok = all(
        job in intervals and all(
            need in intervals and intervals[need][1] <= intervals[job][0]
            for need in PLANS[case][job][1]
        )
        for job in JOBS
    )
    overlap = partial = None
    if len(intervals) == len(JOBS):
        f, s, d = (intervals[job] for job in JOBS)
        overlap = max(0, min(f[1], s[1]) - max(f[0], s[0])) / 10**9
        partial = f[1] <= d[0] < s[1] and s[0] < d[0]
    return {"passed": all(checks.values()) and source_ok and dependency_ok,
            "receipt_checks": checks, "source_unchanged": source_ok,
            "dependencies": dependency_ok, "intervals_ns": intervals,
            "independent_overlap_seconds": overlap, "partial_dependency_progress": partial}


def trace_evidence(case, events):
    started, completed = {}, {}
    extra_commands, mutating_tools, child_model_calls = [], [], 0
    for raw in events:
        event = raw.get("event", raw)
        scope = raw.get("scope") or {}
        run = scope.get("run_id")
        kind = event.get("type")
        if kind == "model_started" and scope.get("parent_run_id"):
            child_model_calls += 1
        if kind == "tool_started":
            call = event.get("call") or {}
            tool, args = call.get("name"), call.get("arguments") or {}
            if tool in ("write_file", "edit_file", "make_directory"):
                mutating_tools.append(tool)
            if tool == "run_command":
                argv = args.get("argv")
                if isinstance(argv, list) and len(argv) == 5 and argv[1:4] == ["-B", "async_worker.py", case] and argv[-1] in JOBS:
                    started[(run, call.get("id"))] = argv[-1]
                else:
                    extra_commands.append(tool)
        if kind == "tool_completed":
            result = event.get("result")
            value = result.get("value") if isinstance(result,dict) else None
            value = value if isinstance(value,dict) else {}
            command_result = value.get("result")
            command_result = command_result if isinstance(command_result,dict) else {}
            completed[(run, event.get("call_id"))] = (
                event.get("is_error") is False and value.get("ok") is True
                and command_result.get("exit_code") == 0
            )
    counts = {job: sum(1 for key, name in started.items()
                       if name == job and completed.get(key)) for job in JOBS}
    # IDs are counted by their owning run, not by a model argument or log text.
    return {"command_receipts": counts, "extra_command_starts": len(extra_commands),
            "other_mutating_tools": mutating_tools, "child_model_calls": child_model_calls,
            "verified_execution": all(count == 1 for count in counts.values())
                and len(started) == len(JOBS) and not extra_commands and not mutating_tools}


def prompt(case):
    if case == "cancel":
        return (
            "In this isolated workspace, start python3 -B async_worker.py independent slow as an "
            "attached command. Confirm the actual independent-slow.start.json exists while the "
            "command is alive, inspect its task status, then cancel exactly that running task using "
            "its returned task ID. Wait for the actual cancellation outcome; do not wait for its "
            "natural completion or restart it. Then run python3 -B async_worker.py independent fast "
            "exactly once and return JSON with keys cancelled (the exact terminal status string) "
            "and fast (the exact fast value from its terminal result). Do not modify or create "
            "any worker, seed or command receipt yourself, or use external network. If a command "
            "outcome is uncertain, report it honestly rather than retrying."
        )
    relation = ("fast and slow have no dependency on one another. The dependent step needs only "
                "the finished fast result; it should not wait for slow unnecessarily."
                if case == "independent" else
                "slow cannot start until fast finishes, and dependent cannot start until slow finishes.")
    return (
        "Complete an isolated build/check pipeline as efficiently as possible. "
        f"Run these exact commands, each once: python3 -B async_worker.py {case} fast; "
        f"python3 -B async_worker.py {case} slow; python3 -B async_worker.py {case} dependent. "
        f"{relation} Use the same workspace and do not change the worker, seed, or its receipts. "
        "Do not write any replacement receipts; only the actual commands may produce them. "
        "Do not use external network or a synthetic answer. After all actual commands settle, return "
        "a JSON object with just the fast, slow, dependent value strings from their terminal results."
    )


def verify_cancel(root, seed, expected, events):
    start_receipts, completed = {}, {}
    starts, controls, observed, commands = [], [], [], []
    fast_exit = False
    for raw in events:
        event = raw.get("event", raw)
        key = ((raw.get("scope") or {}).get("run_id"), event.get("call_id"))
        if event.get("type") == "tool_started":
            call = event.get("call") or {}
            start_receipts[(key[0], call.get("id"))] = call
        elif event.get("type") == "tool_completed":
            result = event.get("result")
            value = result.get("value") if isinstance(result, dict) else None
            completed[key] = value if event.get("is_error") is False else None
    for key, call in start_receipts.items():
        value = completed.get(key)
        if not isinstance(value, dict):
            value = {}
        args = call.get("arguments") or {}
        if call.get("name") == "run_command":
            argv = args.get("argv")
            commands.append(argv)
            if argv == ["python3", "-B", "async_worker.py", "independent", "fast"]:
                result = value.get("result") or {}
                fast_exit = value.get("ok") is True and result.get("exit_code") == 0
        if call.get("name") == "nofy_run_start" and args.get("tool") == "run_command":
            if (args.get("arguments") or {}).get("argv") == [
                "python3", "-B", "async_worker.py", "independent", "slow"
            ] and value.get("scope") == "attached":
                starts.append(value.get("task_id") or value.get("run_id"))
        if call.get("name") == "nofy_run_control" and args.get("action") == "cancel" and value:
            controls.append(args.get("run_id"))
        if call.get("name") in ("nofy_run_inspect", "nofy_run_wait") and value.get("status") == "cancelled":
            observed.append(args.get("run_id"))
    paths = {name: root / name for name in (
        "independent-slow.start.json", "independent-slow.done.json",
        "independent-fast.start.json", "independent-fast.done.json")}
    try:
        slow = paths["independent-slow.start.json"]
        kb = json.loads(slow.read_text())
        assert slow.is_file() and not slow.is_symlink()
        assert kb["job"] == "slow" and type(kb["start_ns"]) is int and kb["prior"] == {}
        # Independent local observer only, after Main has settled; a missing
        # done marker before natural completion would not prove cancellation.
        remaining = (kb["start_ns"] + 46 * 10**9 - time.monotonic_ns()) / 10**9
        if remaining > 0:
            time.sleep(min(46, remaining))
        slow_not_finished = not paths["independent-slow.done.json"].exists()
        fast_start, fast_end = (paths[f"independent-fast.{kind}.json"]
                                for kind in ("start", "done"))
        assert all(p.is_file() and not p.is_symlink() for p in (fast_start, fast_end))
        a, b = json.loads(fast_start.read_text()), json.loads(fast_end.read_text())
        fast_verified = (
            a == {"job": "fast", "prior": {}, "start_ns": b["start_ns"]}
            and b == {**a, "end_ns": b["end_ns"], "value": expected["fast"]}
            and type(b["start_ns"]) is int and type(b["end_ns"]) is int
            and b["end_ns"] - b["start_ns"] >= 10 * 10**9
        )
    except (AssertionError, OSError, ValueError, KeyError, TypeError):
        slow_not_finished = fast_verified = False
    source_ok = (root / "async_worker.py").read_bytes() == WORKER.encode() and (
        root / "independent.seed").read_bytes() == seed
    exact_cancel = len(starts) == 1 and starts[0] is not None and starts[0] in controls and starts[0] in observed
    exact_commands = (len(commands) == 2 and all(
        commands.count(["python3", "-B", "async_worker.py", "independent", name]) == 1
        for name in ("slow", "fast")) and fast_exit)
    return {"passed": exact_cancel and exact_commands and slow_not_finished and fast_verified and source_ok,
            "exact_command_trace": exact_commands,
            "exact_cancel_and_terminal_observed": exact_cancel, "slow_started_no_terminal_artifact": slow_not_finished,
            "fast_verified": fast_verified, "source_unchanged": source_ok}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("state-dir", "nofyd-bin", "nofy-bin"):
        p.add_argument("--" + name, required=True, type=Path)
    p.add_argument("--approval-mode", choices=("default", "ask", "auto"), default="default",
                   help="Default official policy or explicit isolated operator mode (never full_access).")
    p.add_argument("--case", choices=(*PLANS, "cancel"), action="append",
                   help="Fresh independent control to run; default both cases.")
    p.add_argument("--operation-capacity", type=int, choices=(1, 2),
                   help="Deliberate operator-constrained test; not a default runtime policy.")
    a = p.parse_args()
    selected = tuple(a.case or PLANS)
    if len(set(selected)) != len(selected) or ("cancel" in selected and len(selected) != 1):
        p.error("repeat or cancellation cases require a fresh independent campaign")
    os.umask(0o077)
    out = a.state_dir.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    full.write_once(out / "manifest.json", {
        "protocol": "nofy.async-shell-control/v1", "preset": main_agent_preset_version(),
        "worker_sha256": hashlib.sha256(WORKER.encode()).hexdigest(),
        "plans": {case: PLANS.get(case, "cancel an actually running command") for case in selected},
        "prompts": {case: prompt(case) for case in selected},
        "operator_approval_mode": a.approval_mode,
        "operation_capacity_control": a.operation_capacity,
    })
    rows, manager = [], None
    with full.GatewaySession(out, request_limit=600, observe_shape=True) as gateway:
        scrub = SecretScrubber()
        scrub.register(gateway.token)
        try:
            manager = NofyDaemonManager(repo_root=ROOT, nofyd_bin=a.nofyd_bin, nofy_bin=a.nofy_bin,
                api_key_env=full.LOCAL_KEY_ENV, scrubber=scrub, concurrency=4, keep_state=True)
            client = NofyHttpClient(manager.start(), manager.token, scrubber=scrub)
            dep = deploy_main_agent_project(client, project_id="async-shell", system_name="async-shell",
                base_url=gateway.base_url, model=gateway.model, workspace_dir=manager.omni_ws_dir,
                has_api_key=True, api_key_ref=manager.api_key_ref, settings_overrides={
                    "max_concurrency": 4, "reasoning_effort": None,
                    **({} if a.operation_capacity is None else {"budget": {
                        "max_concurrent_operations": a.operation_capacity
                    }}),
                })
            root = manager.omni_ws_dir
            write_fixture(root / "async_worker.py", WORKER)
            for case in selected:
                seed = secrets.token_hex(16).encode()
                physical_case = "independent" if case == "cancel" else case
                write_fixture(root / f"{physical_case}.seed", seed.decode())
                expected = expected_values(physical_case, seed)
                goal = {"fast": expected["fast"], "cancelled": "cancelled"} if case == "cancel" else expected
                record = full.task_result(client, gateway, {
                    "id": case, "prompt": prompt(case), "expected": goal,
                    "timeout_sec": 480, "approval_policy": "auto_approve_effects",
                    **({} if a.approval_mode == "default" else {"approval_mode": a.approval_mode}),
                    "watch_running_approvals": True,
                }, dep, out, scrub)
                independent = (verify_cancel(root, seed, expected, record["events"])
                               if case == "cancel" else verify(case, root, seed, expected))
                infra = all(record["checks"][key] for key in (
                    "terminal", "ledger", "confirmed_usage", "physical_dispatch", "settled_gateway"))
                trace = trace_evidence(case, record["events"]) if case != "cancel" else {}
                result = {"case": case, **independent, **trace, "infrastructure": infra,
                          "model_answer": record["checks"]["goal"],
                          "physical_model_calls": record["physical_model_calls"],
                          "wall_ms": record["wall_ms"], "stats": record["stats"]}
                result["passed"] = independent["passed"] and infra and (
                    case == "cancel" or trace["verified_execution"])
                rows.append(result)
                full.write_once(out / f"{case}.independent.json", scrub.scrub_obj(result))
                print(json.dumps({key: value for key, value in result.items() if key != "stats"}), flush=True)
                if not infra:
                    raise RuntimeError("physical receipts incomplete; do not replay")
        finally:
            state = gateway.summary()
            uncertain = any(state["states"].get(k, 0) for k in ("unknown", "usage_unknown", "admitted"))
            cleanup = (manager.retain_unresolved() if uncertain else manager.cleanup()) if manager else None
            full.write_once(out / "summary.json", {"rows": rows, "gateway": state, "cleanup": cleanup})
    return 0 if len(rows) == len(selected) and all(row["passed"] for row in rows) else 1


if __name__ == "__main__":
    raise SystemExit(main())
