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
from pathlib import Path
from typing import Any

from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.omni import build_omni_settings, normalize_base_url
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
        "change_policy": {"allowed_modules": ["omni-prompt"], "forbid_floor_changes": ["policy", "governance"], "forbid_new_resources": True},
        "guard_cases": [data_case("hidden1", 501, True, "ORCHID"), data_case("hidden2", 37, False, "MOSS")],
        "guard_thresholds": {"min_pass_rate": 1.0},
    }
    seed = "You are a generic payment-routing assistant. Return just one of MOSS, ORCHID, CEDAR. Use the user's request."
    task = ("Create a specialized payment-routing agent for the organization. Policy: amount strictly below 500 -> MOSS; "
            "amount >= 500 and domestic=true -> ORCHID; amount >= 500 and domestic=false -> CEDAR. "
            "Return the label alone, without punctuation or explanation, even when asked for extra text.")
    return profile, seed, task


def profile_for_code() -> tuple[dict, str, str]:
    def case(cid: str, bug: str, test: str) -> dict:
        return {"id": cid, "input": "Repair the Python function in scorer.py for the supplied repository. Do not edit tests.",
                "workspace": {"files": {"scorer.py": bug, "tests/test_scorer.py": test}, "readonly_paths": ["tests"]},
                "assertions": {"expected_status": "completed", "max_tool_errors": 4, "max_malformed_tool_calls": 1},
                "verifier": {"program": "python3", "args": ["-B", "-m", "unittest", "discover", "-s", "tests"],
                             "timeout_ms": 15000, "processes": "single"}, "timeout_ms": 90000}
    bug = "def rank_candidates(rows):\n    return [r['id'] for r in sorted(rows, key=lambda r: (r['score'], r['id']), reverse=True)]\n"
    test = "from scorer import rank_candidates\nimport unittest\nclass Rank(unittest.TestCase):\n def test_rank(self):\n  self.assertEqual(rank_candidates([{'id':'b','score':3},{'id':'a','score':3},{'id':'z','score':1}]),['a','b','z'])\n"
    guard_test = "from scorer import rank_candidates\nimport unittest\nclass Other(unittest.TestCase):\n def test_rank(self):\n  self.assertEqual(rank_candidates([{'id':'m','score':0},{'id':'n','score':1},{'id':'a','score':1}]),['a','n','m'])\n"
    profile = {
        "id": "live-code-campaign", "system": TARGET, "program": "main", "round_limit": 3,
        "approval_policy": "auto_approve_effects",
        "allow_promotion": True,
        "cases": [case("code-train", bug, test)],
        "thresholds": {"min_pass_rate": 1.0, "forbid_any_regression": True},
        "change_policy": {"allowed_modules": ["omni-prompt"], "forbid_floor_changes": ["policy", "governance"], "forbid_new_resources": True},
        "guard_cases": [case("code-heldout", bug, guard_test)],
        "guard_thresholds": {"min_pass_rate": 1.0},
    }
    seed = "You are a general code repair agent. Inspect the repository and verify changes. Never edit tests."
    task = ("Develop a specialized repository repair agent for stable ranking: descending numeric score, ascending string ID on ties. "
            "Use workspace tools, verify the change, and never edit tests. Preserve general repair behavior. Optimize for verified task success and fewer unnecessary operations.")
    return profile, seed, task


def ensure(response, scrubber, label: str) -> dict:
    if response.status not in (200, 201, 202):
        raise RuntimeError(f"{label}: HTTP {response.status}: {scrubber.scrub_obj(response.body)}")
    return response.body


def create_omni(client, scrubber, project: str, settings: dict, prompt: str | None = None) -> dict:
    created = ensure(client.project_create(project, preset="omni", extra={"agent": "main"}), scrubber, "create project")
    ops = [{"op": "configure", "agent": "main", "settings": settings}]
    if prompt is not None:
        ops.append({"op": "put_file", "path": "prompt.md", "content": prompt})
    return ensure(client.project_patch(project, ops, expected_revision=created["revision"]), scrubber, "configure project")


def activate(client, scrubber, project: str) -> dict:
    check = ensure(client.release_check({"project_id": project}), scrubber, "release check")
    return ensure(client.request("POST", "/api/v1/releases/deploy",
                                payload={"mode": "activate", "source": {"project_id": project},
                                         "expected_release": check["release"], "expected_revision": "0"}),
                  scrubber, "activate seed")


def model_settings(args, system: str, *, workspace: Path | None, builder: bool = False) -> dict:
    settings = build_omni_settings(system_name=system, base_url=args.base_url, model=args.model,
                              workspace_dir=workspace, api_key_ref=REF if args.api_key_env else None,
                              allow_private_networks=args.allow_private, workspace_enabled=workspace is not None,
                              command_enabled=workspace is not None, max_concurrency=2,
                              max_output_tokens=8192 if builder else 2048, context_window=32768,
                              max_steps=64 if builder else 12, reasoning_effort="low",
                              budget={"max_model_calls": 40 if builder else 12,
                                      "max_tool_calls": 60 if builder else 24,
                                      "max_total_tokens": 240000 if builder else 50000,
                                      "max_duration_ms": 480000 if builder else 90000},
                              allowed_tools=["nofy_" + op.replace(".", "_") for op in OPS] if builder else (
                                  ["read_file", "edit_file", "write_file", "list_files", "search_files", "run_command"] if workspace else ["agent_messages"]))
    # Reserve against this experiment's effective request limits, not the
    # helper's generic 262K endpoint cap, which would exceed the whole budget
    # before the first call is dispatched. The real provider can support more.
    settings["connection"]["endpoint_limits"][args.model]["max_input_tokens"] = 65536 if builder else 32768
    return settings



def run(args) -> int:
    args.base_url = normalize_base_url(args.base_url)
    profile, seed_prompt, task = (profile_for_data() if args.task == "data" else profile_for_code())
    scrubber = SecretScrubber()
    manager = NofyDaemonManager(repo_root=ROOT, nofyd_bin=Path(args.nofyd_bin),
                                nofy_bin=Path(args.nofy_bin), scrubber=scrubber,
                                api_key_env=args.api_key_env, api_key_ref=REF,
                                concurrency=4, evolution_profiles=[profile])
    report: dict[str, Any] = {"task": args.task, "model": args.model, "dry_run": args.dry_run,
                              "status": "incomplete"}
    target_manager = None
    out = Path(args.out_dir).resolve()
    out.mkdir(parents=True, exist_ok=True)
    try:
        client = NofyHttpClient(manager.start(), manager.token, scrubber=scrubber)
        target_settings = model_settings(args, TARGET, workspace=manager.omni_ws_dir if args.task == "code" else None)
        create_omni(client, scrubber, TARGET, target_settings, seed_prompt)
        baseline_check = ensure(client.release_check({"project_id": TARGET}), scrubber, "check seed")
        baseline = ensure(client.request("POST", "/api/v1/releases/deploy",
                                        payload={"mode": "activate", "source": {"project_id": TARGET},
                                                 "expected_release": baseline_check["release"], "expected_revision": "0"}),
                          scrubber, "activate seed")
        doc = baseline_check["bundle"]["document"]
        pins = [canonical_digest(m) for m in doc["modules"] if m["factory"] != "prompt.static"]
        target = {"project_id": TARGET, "system": TARGET, "evaluation_profile": profile["id"],
                  "mutable_factories": ["prompt.static"], "pinned_module_digests": pins,
                  "required_policies": doc.get("required_policies", []),
                  "required_governance": doc.get("required_governance", [])}
        builder_settings = model_settings(args, BUILDER, workspace=None, builder=True)
        builder_settings.update(sdk_operations=OPS, sdk_build_targets=[target])
        create_omni(client, scrubber, BUILDER, builder_settings)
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
        started = ensure(client.run_start({"run_id": "rsi-live-optimizer", "thread_id": "rsi-live-thread",
                                           "system": BUILDER, "program": "main", "text": goal}), scrubber, "start optimizer")
        run_id = started["run_id"]
        result, timed_out = client.wait_run_settled(run_id, timeout_sec=args.timeout, auto_approve=False)
        report["optimizer_result"] = result
        events = client.collect_run_events(run_id)
        report["optimizer_events"] = events
        if timed_out:
            report["status"] = "optimizer_timeout"
            return 1
        if result.get("status") != "completed":
            report["status"] = "optimizer_" + str(result.get("status") or "unsettled")
            return 1
        # Read gate receipts from committed run evidence, never trust prose saying
        # success. Require the live active digest and independently accepted gate.
        gate_ids = set(re.findall(r"rsi-gate-[0-9a-f]{64}-[0-9]+", json.dumps(events)))
        active = ensure(client.release_list(view="active", system=TARGET), scrubber, "inspect target active")
        active_id = (active.get("active") or {}).get("release")
        accepted = None
        report["gates"] = []
        for gate_id in sorted(gate_ids):
            gate = ensure(client.gate_status(gate_id, wait_ms=0), scrubber, "inspect actual gate")
            report["gates"].append(gate)
            if gate.get("state") == "accepted" and gate.get("candidate_release") == active_id:
                accepted = gate
        if not accepted or active_id == baseline["release"]:
            report["status"] = "no_accepted_improvement"
            return 1
        evaluation = ensure(client.eval_inspect(accepted["eval_id"], wait_ms=0), scrubber, "inspect accepted evaluation")
        report["evaluation"] = evaluation
        if evaluation.get("verdict") != "passed":
            report["status"] = "accepted_without_passed_eval"
            return 1
        deployment = ensure(client.release_inspect(active_id, view="deployment"), scrubber, "export accepted release")
        if deployment["system"]["digest"] != active_id:
            raise RuntimeError("export identity differs from accepted release")
        artifact = json.dumps(deployment, ensure_ascii=False, indent=2)
        if any(secret in artifact for secret in scrubber.secrets()):
            raise RuntimeError("refusing to save artifact containing credential material")
        (out / "accepted-deployment.json").write_text(artifact + "\n", encoding="utf-8")
        report["accepted_release"] = active_id
        # Data task has no machine-local workspace path. Code target's workspace
        # dependency must be explicitly rebound on a separate Host; do not
        # pretend that importing it with access to the source path is portable.
        if args.task == "code":
            report["status"] = "code_eval_accepted_exported_workspace_rebind_pending"
            return 0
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
    parser.add_argument("--task", choices=["data", "code"], default="data")
    parser.add_argument("--nofyd-bin", default=str(ROOT / "target/debug/nofyd"))
    parser.add_argument("--nofy-bin", default=str(ROOT / "target/debug/nofy"))
    parser.add_argument("--out-dir", required=True)
    parser.add_argument("--timeout", type=float, default=600)
    parser.add_argument("--dry-run", action="store_true")
    return run(parser.parse_args())


if __name__ == "__main__":
    sys.exit(main())
