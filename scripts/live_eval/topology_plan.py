"""Offline numeric topology preregistration; not an execution authorization."""
from __future__ import annotations

import hashlib
import json
import os
import stat

from . import controlled_topology as control

STUDIES = ("numeric-v2", "numeric-v3-mirrored")
TRAIN = ("independent-telemetry", "coupled-billing")
HOLDOUT = ("independent-shipping", "coupled-expiry")
NUMERIC_CEILING = {"max_model_calls": 16, "max_total_tokens": 100000}
BUDGET = {"training_executions": 6, "holdout_executions": 2,
          "physical_calls_per_case": 16, "tokens_per_case": 100000,
          "authoring_model_calls": 0, "max_case_authorities": 8,
          "native_model_calls_upper_bound": 128, "native_total_tokens_upper_bound": 800000}
GATE = {"training_all_pass": True, "no_regression": True,
        "quality_gain_or_min_confirmed_token_savings_percent": 5,
        "strict_native_closure": True, "unknown_usage_stops": True,
        "fan_in_proof": True, "observed_parallel_overlap": True,
        "max_holdout_arms": 1, "holdout_all_pass": True,
        "activation": False}


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=False,
                                     separators=(",", ":")).encode()).hexdigest()


def select_cases(cases, ids):
    by_id = {case["id"]: case for case in cases}
    if len(by_id) != len(cases) or any(cid not in by_id for cid in ids):
        raise ValueError("numeric preregistration fixture missing or ambiguous")
    return [by_id[cid] for cid in ids]


def read_artifact(out, name):
    path = out / name
    if path.is_symlink() or not path.is_file():
        raise ValueError("prepared artifact missing or unsafe")
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0))
    with os.fdopen(fd, "rb") as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError("prepared artifact is not a regular file")
        payload = stream.read(32 * 1024 * 1024 + 1)
        if len(payload) > 32 * 1024 * 1024:
            raise ValueError("prepared artifact exceeds bound")
        return payload


def unique_object(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError("duplicate prepared JSON object member")
        value[key] = item
    return value


def artifact(out, name):
    payload = read_artifact(out, name)
    return ({"file": name, "sha256": hashlib.sha256(payload).hexdigest()},
            json.loads(payload, object_pairs_hook=unique_object))


def arm_order(study):
    if study not in STUDIES:
        raise ValueError("unsupported prepared study")
    orders = (control.ARMS, control.ARMS[::-1]) if study == "numeric-v3-mirrored" else (control.order(0), control.order(1))
    return {cid: list(order) for cid, order in zip(TRAIN, orders)}


def prepare(out, report, train, holds, write_json, *, study="numeric-v2"):
    if [c["id"] for c in train] != list(TRAIN) or [c["id"] for c in holds] != list(HOLDOUT):
        raise ValueError("incorrect numeric study cohort")
    if report["budget_ceiling"] != BUDGET or report["activation"] is not None:
        raise ValueError("study budget/activation mismatch")
    cases = {}
    for case in train + holds:
        name = "plan-case-" + case["id"] + ".json"
        write_json(out / name, case)
        entry, _ = artifact(out, name)
        cases[case["id"]] = {**entry, "canonical_digest": digest(case)}
    arms = {}
    for name in control.ARMS:
        entry, data = artifact(out, name + "-deployment.json")
        if data["system"]["digest"] != report["releases"][name]:
            raise ValueError("release digest disagreement")
        arms[name] = {**entry, "release": report["releases"][name]}
    profile, data = artifact(out, "case-host-profile.json")
    if data["blueprint"]["native_budget_ceiling"] != NUMERIC_CEILING:
        raise ValueError("profile ceiling mismatch")
    plan = {"schema": "nofy.topology-plan/v1", "study": study,
            "disposition": "prepared_only_no_execution_authority",
            "train": list(TRAIN), "holdout": list(HOLDOUT),
            "arm_order": arm_order(study),
            "cases": cases, "arms": arms, "profile": {**profile, "identity": report["profile"]},
            "budget": BUDGET, "native_case_ceiling": NUMERIC_CEILING,
            "analyst_max_steps": 4, "writer_max_steps": 12, "gate": GATE}
    write_json(out / "topology-plan.json", plan)
    return plan


def verify(out, expected_digest):
    _, plan = artifact(out, "topology-plan.json")
    if digest(plan) != expected_digest:
        raise ValueError("prepared plan digest mismatch")
    if (plan["schema"] != "nofy.topology-plan/v1" or plan["study"] not in STUDIES
            or plan["disposition"] != "prepared_only_no_execution_authority"
            or plan["train"] != list(TRAIN) or plan["holdout"] != list(HOLDOUT)
            or plan["arm_order"] != arm_order(plan["study"])
            or plan["budget"] != BUDGET or plan["native_case_ceiling"] != NUMERIC_CEILING
            or plan["gate"] != GATE or plan["analyst_max_steps"] != 4 or plan["writer_max_steps"] != 12):
        raise ValueError("prepared policy disagreement")
    if set(plan["cases"]) != set(TRAIN + HOLDOUT) or set(plan["arms"]) != set(control.ARMS):
        raise ValueError("prepared artifact set mismatch")
    for cid, entry in plan["cases"].items():
        actual, case = artifact(out, "plan-case-" + cid + ".json")
        if entry != {**actual, "canonical_digest": digest(case)} or case["id"] != cid:
            raise ValueError("prepared case mismatch")
    documents = {}
    for arm, entry in plan["arms"].items():
        actual, data = artifact(out, arm + "-deployment.json")
        if entry != {**actual, "release": data["system"]["digest"]}:
            raise ValueError("prepared release mismatch")
        documents[arm] = data["system"]["document"]
    if len({entry["release"] for entry in plan["arms"].values()}) != 3:
        raise ValueError("non-distinct frozen arms")
    control.validate_graph_change(documents["serial"], documents["parallel"])
    control.validate_writer_authority(documents["single"], documents["serial"])
    for arm, doc in documents.items():
        native_pairs = {"governance.budget": "resource.budget",
                        "governance.budget_window": "resource.budget_window"}
        governors = [module for module in doc["modules"] if module["factory"] in native_pairs]
        ledgers = [module for module in doc["modules"] if module["factory"] in native_pairs.values()]
        if (len(governors) != 1 or len(ledgers) != 1
                or ledgers[0]["factory"] != native_pairs[governors[0]["factory"]]
                or governors[0].get("dependencies", {}).get("budget") != ledgers[0]["reference"]
                or governors[0]["reference"] not in doc.get("required_governance", [])
                or any(governors[0]["config"]["limits"].get(key) != value
                       for key, value in NUMERIC_CEILING.items())):
            raise ValueError("published root budget mismatch")
        agents = doc["programs"]["main"]["document"]["agents"]
        if agents[-1]["definition"]["settings"]["max_steps"] != 12:
            raise ValueError("writer cap mismatch")
        if arm != "single" and any(a["definition"]["settings"]["max_steps"] != 4 for a in agents[:2]):
            raise ValueError("analyst cap mismatch")
    actual, profile = artifact(out, "case-host-profile.json")
    if (not plan["profile"]["identity"] or plan["profile"] != {**actual, "identity": plan["profile"]["identity"]}
            or profile["blueprint"]["native_budget_ceiling"] != NUMERIC_CEILING):
        raise ValueError("prepared profile mismatch")
    return plan
