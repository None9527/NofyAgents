"""Expand real independent cohorts using the existing C5 paired executor."""
from __future__ import annotations
import hashlib
import json
import sqlite3

from .main_agent import main_agent_preset_version
from .real_long_horizon_corpus import cases, native_controls
from .real_longitudinal_corpus import control_manifest_from_cases
from .real_longitudinal_runner import ARMS, run_paired_cases, validate_memory_preflight


def exclude_admitted_pairs(tasks, order, prior_states, *, cohort="data"):
    excluded=set();proofs=[]
    for state in prior_states:
        phase=state/("c6-real-long-horizon-"+cohort)
        manifest_path=phase/"manifest.json"
        summary_path=phase/"summary.json"
        manifest=json.loads(manifest_path.read_text());summary=json.loads(summary_path.read_text())
        if manifest.get("protocol")!="nofy.c6.real-long-horizon/v1":
            raise ValueError("prior campaign is not this corpus")
        for cid,task in manifest["tasks"].items():
            if cid not in tasks or task["source"]!=tasks[cid]["source"]:
                raise ValueError("prior evidence identity changed")
        with sqlite3.connect((state/"authority/dispatch.sqlite3").resolve().as_uri()+"?mode=ro",uri=True) as db:
            receipt_rows=db.execute("SELECT status, request_digest FROM attempt ORDER BY id").fetchall()
        from collections import Counter
        counts=dict(Counter(status for status,_ in receipt_rows))
        if "admitted" in counts or counts!=summary["gateway"]["states"] or len(receipt_rows)!=summary["gateway"]["admitted_attempts"]:
            raise ValueError("prior authority is not terminal")
        ids=set()
        for intent in phase.glob("*.intent.json"):
            arm,cid=intent.name.removesuffix(".intent.json").split("-",1)
            if arm not in ARMS or cid not in tasks:
                raise ValueError("unrecognized prior intent")
            ids.add(cid)
        if receipt_rows and not ids:
            raise ValueError("admitted prior campaign has no intent")
        excluded.update(ids)
        proofs.append({"manifest_sha256":hashlib.sha256(manifest_path.read_bytes()).hexdigest(),
                       "summary_sha256":hashlib.sha256(summary_path.read_bytes()).hexdigest(),
                       "receipts":counts,"excluded":sorted(ids),"model":manifest["model"],
                       "unknown_digests":[d for status,d in receipt_rows if status in ("unknown","usage_unknown")]})
    grouped={}
    for family,cid,_ in order:
        if cid not in excluded: grouped.setdefault(family,[]).append(cid)
    remaining=[(family,cid,"learn" if i==0 else "holdout") for family,ids in grouped.items()
               if len(ids)>=2 for i,cid in enumerate(ids)]
    if not remaining: raise ValueError("no independent learning and holdout pair remains")
    return {cid:tasks[cid] for _,cid,_ in remaining},remaining,proofs


def run_real_long_horizon(args, gateway, *, root, key_env, phase_dir, write_once, task_result):
    if args.case_timeout_ms <= 0 or args.observer_seconds * 1000 <= args.case_timeout_ms:
        raise ValueError("case deadline must be positive; observer must allow time for settlement")
    cohort=args.c6_cohort
    if cohort=="data":
        tasks, order, _ = cases(args.public_dir, args.case_timeout_ms)
        controls = native_controls(args.public_dir, args.case_timeout_ms)
    elif cohort=="software":
        from .real_long_horizon_software import cases as software_cases, control_cases
        tasks,order=software_cases(args.reference_root,args.case_timeout_ms)
        controls=control_cases(args.reference_root)
    elif cohort=="operations":
        from .real_long_horizon_ops import cases as operations_cases, controls as operations_controls
        tasks,order=operations_cases(args.public_dir,args.case_timeout_ms)
        controls=operations_controls(args.public_dir)
    else:
        raise ValueError("unknown real cohort")
    expected_manifest = control_manifest_from_cases(controls)
    report = json.loads(args.native_preflight.read_text())
    rows = report.get("rows", [])
    if (not report.get("valid") or report.get("paid_requests") != 0
            or report.get("manifest") != expected_manifest
            or report.get("cleanup", {}).get("remaining_orphans") != 0
            or len(rows) != len(controls) * 2
            or {(r["case"], r["control"]) for r in rows} !=
               {(c["id"], mode) for c in controls for mode in ("parent", "fixed")}
            or any(r["passed"] != (r["control"] == "fixed") or r["timeout"]
                   or r["verifier"] is None for r in rows)):
        raise RuntimeError("exact native positive/negative controls are required")
    validate_memory_preflight(args.memory_preflight)
    tasks,order,prior=exclude_admitted_pairs(tasks,order,args.prior_c6_state,cohort=cohort)
    model_settings = {"max_output_tokens": args.eval_max_output_tokens,
                      "reasoning_effort": args.eval_reasoning_effort}
    out = phase_dir(args.state_dir, "c6-real-long-horizon-"+cohort, {
        "protocol": "nofy.c6.real-long-horizon/v1",
        "cohort": cohort, "model": gateway.model,
        "preset_version": main_agent_preset_version(), "arms": ARMS,
        "order": order, "tasks": tasks,
        "native_preflight_sha256": hashlib.sha256(args.native_preflight.read_bytes()).hexdigest(),
        "memory_preflight_sha256": hashlib.sha256(args.memory_preflight.read_bytes()).hexdigest(),
        "effective_eval_request": model_settings, "case_timeout_ms": args.case_timeout_ms,
        "observer_seconds": args.observer_seconds, "campaign_request_limit": args.request_limit,
        "prior_admitted_pairs": prior, "separate_model_observations": True,
        "semantics": "same model and tool settings, independently verified artifact, optional retention in experience training; holdout read-only"})
    return run_paired_cases(args,gateway,root=root,key_env=key_env,write_once=write_once,
        task_result=task_result,out=out,by_id=tasks,order=order,
        continuity_files={},continuity=[],project_prefix="c6",
        observer_seconds=args.observer_seconds,model_settings=model_settings)
