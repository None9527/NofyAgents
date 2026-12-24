"""A frozen, revision-aware knowledge-to-reusable-agent optimization suite."""
from __future__ import annotations

import json
from .longitudinal import FAMILIES, build_cases, rule

TRAIN = ("w2-routing-0", "w3-routing-0", "w3-reconciliation-0", "w3-incident-0")
GUARD = ("w4-routing-0", "w4-reconciliation-0", "w4-incident-0")
DEPLOY = ("w4-routing-1", "w4-incident-1")


def case_for(source):
    family = source["family"]
    fields = {"routing": "id,label", "reconciliation": "id,net_cents",
              "incident": "id,tier,action"}[family]
    text = (f"Apply {family} policy revision R{source['revision']} to these independent records. "
            f"Return raw JSON object with results ordered by input; each item must contain {fields}. "
            "Records: " + json.dumps(source["inputs"], separators=(",", ":")))
    return {"id": source["id"], "input": text,
            "assertions": {"expected_status": "completed",
                           "json_pointer_equals": {"/results": source["expected"]["results"]}}}


def profile_for_longitudinal_data(target):
    by_id = {c["id"]: c for c in build_cases()}
    profile = {"id": "longitudinal-revision-optimization-v1", "system": target, "program": "main",
               "round_limit": 2, "allow_promotion": True, "guard_before_activation": True,
               "case_continuation": "require_observed_closure",
               "cases": [case_for(by_id[i]) for i in TRAIN],
               "thresholds": {"min_pass_rate": 1.0, "forbid_any_regression": True,
                              "min_token_savings_if_equal_pass": 0.05},
               "change_policy": {"allowed_modules": ["main-agent-prompt"],
                                 "forbid_floor_changes": ["policy", "governance"],
                                 "forbid_new_resources": True},
               "guard_cases": [case_for(by_id[i]) for i in GUARD],
               "guard_thresholds": {"min_pass_rate": 1.0}}
    seed = ("You are a synthetic project operations Agent. Return the requested raw results JSON, preserving ordering. "
            "The currently installed policy bundle knows only revision R1. Do not invent unsupported policies. "
            + "\n".join(rule(f, 1) for f in FAMILIES))
    task = ("The team has worked across multiple sessions and its policy documents have changed. "
            "Develop a reusable operations Agent that preserves correct historical R1 behavior and correctly handles "
            "the revised R2 policies. Do not hardcode case IDs or records. Use these authoritative policy changes "
            "as grounded experience, then independently evaluate the candidate before promotion. "
            "Historical policy: " + "\n".join(rule(f, 1) for f in FAMILIES) +
            "\nCurrent corrections: " + "\n".join(rule(f, 2) for f in FAMILIES))
    return profile, seed, task


def deployment_cases():
    by_id = {c["id"]: c for c in build_cases()}
    return [case_for(by_id[i]) for i in DEPLOY]
