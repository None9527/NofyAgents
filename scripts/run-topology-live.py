#!/usr/bin/env python3
"""Controlled topology research through real independent case Hosts.

Unlike the RSI optimizer, this is an operator experiment: no model authors
the graph, no release is activated, and no promotion gate or routing is
claimed. Dry run publishes three exact releases without any model request.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager, find_state_dir_processes
from live_eval.main_agent import normalize_base_url
from live_eval.security import SecretScrubber
from live_eval import controlled_topology as control, structured_coding, topology_fixtures, topology_plan

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("topology_rsi", ROOT / "scripts/run-rsi-live.py")
rsi = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rsi)
TARGET = "controlled-topology-target"
CASE_TIMEOUT_SEC = 220


def private_json(path, value):
    with path.open("x", encoding="utf-8") as stream:
        path.chmod(0o600)
        json.dump(value, stream, ensure_ascii=False, indent=2)
        stream.write("\n")


def export_arm(client, scrubber, patches, name, out, manager):
    current = rsi.ensure(client.project_inspect(TARGET), scrubber, "inspect controlled project")
    rsi.ensure(client.project_patch(TARGET, patches, expected_revision=current["revision"]),
               scrubber, "patch controlled graph")
    digest = rsi.ensure(client.release_check({"project_id": TARGET}), scrubber, "check arm")["release"]
    result = rsi.ensure(client.request("POST", "/api/v1/releases/deploy", payload={
        "mode": "publish", "source": {"project_id": TARGET}, "expected_release": digest,
        "include_bundle": False}), scrubber, "publish arm")
    if result["release"] != digest:
        raise RuntimeError("publication identity mismatch")
    response = client.release_inspect(digest, view="deployment")
    rsi.ensure(response, scrubber, "export locked arm")
    deployment = json.loads(response.raw)
    if deployment["system"]["digest"] != digest:
        raise RuntimeError("export identity mismatch")
    material = json.dumps(deployment)
    if any(secret and secret in material for secret in (manager.api_key_value, manager.token)):
        raise RuntimeError("credential material in deployment")
    private_json(out / (name + "-deployment.json"), deployment)
    return digest, deployment["system"]["document"]


NATIVE_CASE_CEILING = {"max_model_calls": 12, "max_total_tokens": 100000}


def strict_boundary_observation(raw, status, expected_ceiling):
    # Use the native frozen-score classifier, not a second implementation of
    # provider accounting in Python. A missing observation is never approval.
    if (raw.get("native_case_budget_ceiling") != expected_ceiling
            or status.get("evidence") != raw.get("case_evidence")
            or status.get("case_id") != raw.get("case_id")
            or status.get("original_score_digest") != rsi.canonical_digest(raw)
            or status.get("quality_passed") is not raw.get("passed")
            or status.get("native_at_score") != raw.get("case_runtime_observation")
            or status.get("finalization_observation") != "no_intent_observed"
            or "strict_boundary_at_score" not in status):
        raise ValueError("missing or mismatched frozen native boundary inspection")
    reason = status["strict_boundary_at_score"]
    if reason is not None and (not isinstance(reason,str) or not reason):
        raise ValueError("invalid native boundary reason")
    return reason


def trial(args, out, case, arm, release, profile, env, scrubber, *, prepared=None):
    # Legacy operator pilot writes its own input; exact prepared execution
    # dispatches the byte-identical snapshot and a fresh explicit trial ID.
    prefix = case["id"] + "-" + arm
    if prepared is None:
        case_path = out / (prefix + "-case.json")
        private_json(case_path, case)
        deployment_path = out / (arm + "-deployment.json")
        trial_id = prefix
        ceiling = NATIVE_CASE_CEILING
    else:
        case_path = prepared["case_path"]
        deployment_path = prepared["deployment_path"]
        trial_id = prepared["trial_id"]
        ceiling = prepared["ceiling"]
    state = out / (prefix + "-state")
    state.mkdir(mode=0o700)
    command = [args.nofyd_bin, "case-host-evaluate", "--profile-file", str(profile),
               "--deployment", str(deployment_path),
               "--case-file", str(case_path), "--state-dir", str(state),
               "--trial", trial_id, "--program", "main"]
    start = time.monotonic()
    if prepared is None:
        completed = subprocess.run(command, env=env, capture_output=True, text=True, timeout=CASE_TIMEOUT_SEC)
    else:
        completed = prepared["invoke"](command, env, out, prefix, CASE_TIMEOUT_SEC)
    elapsed = round((time.monotonic() - start) * 1000)
    try:
        raw = json.loads(completed.stdout)
        row = dict(raw)
    except ValueError:
        raise RuntimeError("independent scoring did not produce a result") from None
    row["elapsed_process_ms"] = elapsed
    row["process_exit_code"] = completed.returncode
    control.validate_case(row, case, release)
    if prepared is not None and (row["case_evidence"].get("profile") != prepared["profile_id"]
            or row["run_id"] != "case-run-" + row["case_evidence"]["authority"]
            or row.get("native_case_budget_ceiling") != ceiling):
        raise ValueError("prepared case native identity mismatch")
    if (completed.returncode == 0) != row["passed"]:
        raise RuntimeError("independent scoring exit/result disagreement")
    # A scored failure is not necessarily a terminal runtime job. Record
    # the observed boundary before deciding whether to admit another trial.
    residual = [p for p in find_state_dir_processes(state) if p["state"] != "Z"]
    # Idle-stop acceptance is not physical exit. Allow a bounded grace
    # period only for a fully observed closed scoring boundary; never
    # wait/retry a paid case or attempt to terminate retained work.
    if residual and control.disposition(row, 0) == "scored":
        deadline = time.monotonic() + 3
        while residual and time.monotonic() < deadline:
            time.sleep(0.05)
            residual = [p for p in find_state_dir_processes(state) if p["state"] != "Z"]
    row["related_process_count"] = len(residual)
    row["trial_disposition"] = control.disposition(row, len(residual))
    if row["trial_disposition"] == "scored" or prepared is not None:
        # A Closed score and zero observed reservations alone are not proof
        # of complete native model accounting. Inspect the immutable score
        # using the same strict classifier as paired Eval/guard continuation.
        inspect = [args.nofyd_bin, "case-host-inspect", "--state-dir", str(state),
                   "--authority", row["case_evidence"]["authority"],
                   "--case-id", row["case_id"]]
        try:
            observed = subprocess.run(inspect, env=env if prepared is not None else None,
                                      capture_output=True, text=True, timeout=15)
            if observed.returncode != 0:
                raise RuntimeError("native boundary inspection failed")
            status = json.loads(observed.stdout)
            reason = strict_boundary_observation(raw, status, ceiling)
            row["strict_boundary_at_score"] = reason
            row["original_score_digest"] = status["original_score_digest"]
            if reason is not None and row["trial_disposition"] == "scored":
                row["trial_disposition"] = "retained_unclassified"
        except (RuntimeError, ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
            if row["trial_disposition"] == "scored":
                row["trial_disposition"] = "retained_unclassified"
            row["native_boundary_error"] = scrubber.scrub_text(error)
    write_result = private_json if prepared is None else prepared["write_result"]
    write_result(out / (prefix + "-result.json"), scrubber.scrub_obj(row))
    return row


def run(args):
    study = getattr(args, "study", "full-v1")
    if study in topology_plan.STUDIES and not args.dry_run:
        raise ValueError("numeric-v2 is preparation only; no execution path is authorized")
    ceiling = topology_plan.NUMERIC_CEILING if study in topology_plan.STUDIES else NATIVE_CASE_CEILING
    if study in topology_plan.STUDIES:
        args.case_ceiling_override = dict(ceiling)
    args.base_url = normalize_base_url(args.base_url)
    args.task = "code"
    args.coding_adaptive_matched = True  # opt into the same bounded length retry
    scrubber = SecretScrubber([args.base_url])
    if args.api_key_env:
        scrubber.register(os.environ.get(args.api_key_env))
    out = Path(args.out_dir).resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    manager = NofyDaemonManager(repo_root=ROOT, nofyd_bin=Path(args.nofyd_bin), nofy_bin=Path(args.nofy_bin),
                                scrubber=scrubber, api_key_env=args.api_key_env, api_key_ref=rsi.REF)
    report = {"status": "incomplete", "mode": "controlled_topology", "dry_run": args.dry_run,
              "claim": "fixed three-arm control, no activation or dynamic routing",
              "provider_overlap_claim": "Host-observed completed spans only",
              "rows": {a: {} for a in control.ARMS}, "holds": {}, "releases": {}, "arm_order": {}}
    try:
        client = NofyHttpClient(manager.start(), manager.token, scrubber=scrubber)
        _, child, refs = structured_coding.create_registry(rsi, client, scrubber, args, manager, TARGET, adaptive=True)
        patches = control.ops(refs, analyst_max_steps=4 if study in topology_plan.STUDIES else 3)
        documents = {}
        for name in control.ARMS:
            digest, document = export_arm(client, scrubber, patches[name], name, out, manager)
            report["releases"][name] = digest
            documents[name] = document
        if len(set(report["releases"].values())) != 3:
            raise RuntimeError("three distinct frozen releases required")
        control.validate_graph_change(documents["serial"], documents["parallel"])
        report["serial_parallel_scheduler_only"] = True
        report["graph"] = {name: control.adaptive.inspect_graph(doc["programs"]["main"]) for name,doc in documents.items()}
        control.validate_writer_authority(documents["single"], documents["serial"])
        report["same_writer_definition"] = True
        report["same_writer_and_pinned_authority"] = True
        # All three case authorities get the same pinned package grant.
        profile = out / "case-host-profile.json"
        child["blueprint"]["native_budget_ceiling"] = dict(ceiling)
        private_json(profile, child)
        report["profile"] = subprocess.check_output(
            [args.nofyd_bin, "case-host-profile-id", "--file", str(profile)], text=True).strip()
        train = topology_fixtures.cases(rsi, "train")
        holds = topology_fixtures.cases(rsi, "guard")
        if study in topology_plan.STUDIES:
            train = topology_plan.select_cases(train, topology_plan.TRAIN)
            holds = topology_plan.select_cases(holds, topology_plan.HOLDOUT)
        slots = len(train)*len(control.ARMS) + len(holds)
        report["budget_ceiling"] = {"training_executions":len(train)*len(control.ARMS),
                                    "holdout_executions":len(holds), "physical_calls_per_case":ceiling["max_model_calls"],
                                    "tokens_per_case":ceiling["max_total_tokens"], "authoring_model_calls":0,
                                    "max_case_authorities":slots,
                                    "native_model_calls_upper_bound":slots*ceiling["max_model_calls"],
                                    "native_total_tokens_upper_bound":slots*ceiling["max_total_tokens"]}
        report["case_digests"] = {c["id"]:hashlib.sha256(json.dumps(c,sort_keys=True).encode()).hexdigest()
                                  for c in train+holds}
        active = client.release_list(view="active", system=TARGET)
        if active.status != 200 or (active.body.get("active") or {}).get("release"):
            raise RuntimeError("research control must not activate any release")
        report["activation"] = None
        env = os.environ.copy()
        if args.api_key_env:
            env["NOFY_CASE_SECRET_STRUCTURE_MODEL"] = manager.api_key_value
        manager.cleanup()
        if manager.omni_ws_dir.exists():
            raise RuntimeError("authoring workspace not retired")
        if args.dry_run:
            if study in topology_plan.STUDIES:
                report["study"] = study
                report["arm_order"] = topology_plan.arm_order(study)
                plan = topology_plan.prepare(out, report, train, holds, private_json, study=study)
                report["prepared_plan_digest"] = topology_plan.digest(plan)
                topology_plan.verify(out, report["prepared_plan_digest"])
            report["status"] = "prepared_no_model_calls"
            return 0
        for index, case in enumerate(train):
            report["arm_order"][case["id"]] = control.order(index)
            for arm in control.order(index):
                row = trial(args,out,case,arm,report["releases"][arm],profile,env,scrubber)
                report["rows"][arm][case["id"]] = row
                if row["trial_disposition"] != "scored":
                    report["status"] = "incomplete_retained_case"
                    report["retained_case"] = {"case":case["id"],"arm":arm,"disposition":row["trial_disposition"]}
                    return 1
        report["summary"] = control.summarize(report["rows"],train)
        chosen = control.selection(report["summary"],report["rows"])
        report["qualified_for_holdout"] = chosen
        if chosen is None:
            report["status"] = "no_qualified_candidate"
            return 0
        for case in holds:
            row = trial(args,out,case,chosen,report["releases"][chosen],profile,env,scrubber)
            report["holds"][case["id"]] = row
            if row["trial_disposition"] != "scored":
                report["status"] = "incomplete_retained_case"
                report["retained_case"] = {"case":case["id"],"arm":chosen,"disposition":row["trial_disposition"]}
                return 1
        identities = [r["case_evidence"]["authority"] for arm in report["rows"].values() for r in arm.values()]
        identities.extend(r["case_evidence"]["authority"] for r in report["holds"].values())
        if len(identities) != len(set(identities)):
            raise RuntimeError("holdout authority reused")
        report["status"] = ("candidate_holdout_qualified_not_activated"
                            if all(r["passed"] and r.get("usage_evidence_complete") is True
                                   and control.fan_in_span(r,chosen) is not None
                                   for r in report["holds"].values())
                            else "candidate_holdout_rejected")
        return 0
    except (RuntimeError, ValueError, KeyError, OSError, subprocess.SubprocessError) as exc:
        # Timeout's command can contain temporary paths; redact all known
        # secret values before recording any failure and do not retry.
        report["error"] = scrubber.scrub_text(exc)
        return 1
    finally:
        manager.cleanup()
        private_json(out / "topology-report.json", scrubber.scrub_obj(report))
        print("Topology status:", report["status"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url",required=True)
    parser.add_argument("--model",required=True)
    parser.add_argument("--api-key-env")
    parser.add_argument("--allow-private",action="store_true")
    parser.add_argument("--nofyd-bin",default=str(ROOT/"target/debug/nofyd"))
    parser.add_argument("--nofy-bin",default=str(ROOT/"target/debug/nofy"))
    parser.add_argument("--out-dir",required=True)
    parser.add_argument("--study",choices=("full-v1",*topology_plan.STUDIES),default="full-v1")
    parser.add_argument("--dry-run",action="store_true")
    sys.exit(run(parser.parse_args()))
