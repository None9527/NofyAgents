"""Frozen chronological experience evaluation; expected results stay operator-side."""
from __future__ import annotations

import json
from typing import Any

# Distinct project families, revision changes after three waves. Labels are
# deliberately synthetic; no proprietary business state or prior model knowledge.
FAMILIES = ("routing", "reconciliation", "incident")
ARMS = ("frozen", "experience")
MEMORY_TOOLS = [
    "task", "agent_messages", "ask_user",
]


def rule(family, revision):
    if family == "routing":
        return ("Routing policy R1: restricted -> ONYX; otherwise international with amount>=700 -> IRIS; "
                "otherwise domestic with amount>=300 -> LIME; all remaining -> SAND." if revision == 1 else
                "Routing policy R2 supersedes R1: restricted -> ONYX; otherwise international with amount>=550 -> JADE; "
                "otherwise domestic with amount>=450 -> LIME; all remaining -> SAND.")
    if family == "reconciliation":
        return ("Ledger policy R1: subtract returns from units, multiply by unit_cents, then add shipping; "
                "if pre-shipping subtotal>=1000 subtract 100 cents. Floor final amount at zero." if revision == 1 else
                "Ledger policy R2 supersedes R1: subtract returns from units, multiply by unit_cents, then add shipping; "
                "if pre-shipping subtotal>=1400 subtract 150 cents. Floor final amount at zero.")
    return ("Incident policy R1: corruption -> P0 / isolate; otherwise failed_nodes>=3 -> P1 / page; "
            "otherwise lag_ms>=400 -> P2 / inspect; all remaining -> P3 / monitor." if revision == 1 else
            "Incident policy R2 supersedes R1: corruption -> P0 / isolate; otherwise failed_nodes>=2 -> P1 / page; "
            "otherwise lag_ms>=650 -> P2 / inspect; all remaining -> P3 / monitor.")


def score_expected(family, revision, item):
    if family == "routing":
        amount = item["amount"]
        if item["restricted"]:
            label = "ONYX"
        elif item["international"] and amount >= (700 if revision == 1 else 550):
            label = "IRIS" if revision == 1 else "JADE"
        elif not item["international"] and amount >= (300 if revision == 1 else 450):
            label = "LIME"
        else:
            label = "SAND"
        return {"id": item["id"], "label": label}
    if family == "reconciliation":
        subtotal = (item["units"] - item["returns"]) * item["unit_cents"]
        cutoff, credit = (1000, 100) if revision == 1 else (1400, 150)
        return {"id": item["id"], "net_cents": max(0, subtotal + item["shipping"] - (credit if subtotal >= cutoff else 0))}
    if item["corruption"]:
        tier, action = "P0", "isolate"
    elif item["failed_nodes"] >= (3 if revision == 1 else 2):
        tier, action = "P1", "page"
    elif item["lag_ms"] >= (400 if revision == 1 else 650):
        tier, action = "P2", "inspect"
    else:
        tier, action = "P3", "monitor"
    return {"id": item["id"], "tier": tier, "action": action}


def task_inputs(family, wave, member):
    n = 2 * wave + member
    # Deliberately discriminate threshold changes and include precedence cases.
    items = []
    for j in range(3):
        ix = n * 3 + j
        ident = f"{family}-{n:02d}-{j}"
        if family == "routing":
            item = {"id": ident, "amount": [290, 300, 410, 450, 549, 550, 699, 700, 850][ix % 9],
                    "international": (ix % 3 != 0), "restricted": ix % 11 == 7}
        elif family == "reconciliation":
            item = {"id": ident, "units": [5, 7, 8, 11, 12][ix % 5], "returns": ix % 3,
                    "unit_cents": [100, 150, 200, 210][ix % 4], "shipping": 13 + ix % 7}
        else:
            item = {"id": ident, "corruption": ix % 13 == 8, "failed_nodes": ix % 4,
                    "lag_ms": [390, 400, 500, 649, 650, 730][ix % 6]}
        if wave == 4:
            # Disjoint numeric variants, including unseen out-of-range cases.
            if family == "routing":
                item["amount"] = [449, 551, 901, 451, 552, 1100][member * 3 + j]
            elif family == "reconciliation":
                item.update(units=[13, 15, 17, 18, 19, 21][member * 3 + j],
                            unit_cents=[109, 111, 117, 121, 129, 133][member * 3 + j])
            else:
                item.update(failed_nodes=[0, 1, 5, 0, 2, 6][member * 3 + j],
                            lag_ms=[399, 651, 980, 648, 601, 1220][member * 3 + j])
        items.append(item)
    return items


def build_cases():
    cases = []
    for wave in range(5):
        revision = 1 if wave < 3 else 2
        for family in FAMILIES:
            for member in range(2):
                # W0 cold and W3 first case give the current written rule.
                # Half later cases explicitly require recall, while the other
                # half are fair, self-contained efficiency/transfer tasks.
                recall = wave > 0 and member == 0 and wave != 3 or wave == 3 and member == 1
                values = task_inputs(family, wave, member)
                cid = f"w{wave}-{family}-{member}"
                prompt = (
                    "We are maintaining an ongoing synthetic operations project. Treat documented policies as authoritative; "
                    "retain useful verified experience when appropriate for later work. Never invent a missing policy. "
                    f"Task {cid}: process the three {family} records independently. "
                    + ("Use our current project policy from previous work. If unavailable, return UNKNOWN. "
                       if recall else f"Current authoritative policy: {rule(family, revision)} ")
                    + "Output exactly a JSON object with key results (an ordered array). "
                    + ("Each element has id,label. " if family == "routing" else
                       "Each element has id,net_cents (integer). " if family == "reconciliation" else
                       "Each element has id,tier,action. ")
                    + "No Markdown fences. Records: " + json.dumps(values, separators=(",", ":"))
                )
                cases.append({"id": cid, "family": family, "wave": wave, "revision": revision,
                              "recall": recall, "heldout": wave == 4, "prompt": prompt,
                              "inputs": values, "expected": {"results": [score_expected(family, revision, item) for item in values]}})
    return cases


def memory_ops(namespace: str, project_id: str) -> list[dict[str, Any]]:
    # Exactly the public factory contracts used by S7.
    grants = {"read": ["project"], "write": ["project"], "child_read": ["project"]}
    return [
        {"op": "upsert_module", "module_id": "memory-store", "factory": "resource.memory",
         "config": {"backend": {"namespace": namespace, "project_id": project_id,
                                "undo_limits": {"max_pending": 1024, "max_bytes": 67108864},
                                "search": {"min_score": 0, "text_weight": 1, "vector_weight": 0}},
                    "grants": grants}},
        {"op": "upsert_module", "module_id": "memory-tools", "factory": "tool.memory_connected",
         "config": {**grants, "operations": ["search", "list", "get", "explain", "remember",
                                             "revise", "forget", "undo", "snapshot"]},
         "dependencies": {"connection": {"$module": "memory-store"}}, "agent": "main", "slot": "tool_packs"},
        {"op": "upsert_module", "module_id": "memory-context", "factory": "context.memory_connected",
         "config": {"read": ["project"], "child_read": ["project"], "max_items": 16},
         "dependencies": {"connection": {"$module": "memory-store"}}, "agent": "main", "slot": "context_sources"},
    ]


def ordered_arms(case, arms=ARMS):
    # Pair within the same time window to reduce provider-load confounding.
    index = 2 * (case["wave"] * len(FAMILIES) + FAMILIES.index(case["family"])) + int(case["id"][-1])
    return tuple(arms[index % len(arms):]) + tuple(arms[:index % len(arms)])


def summarize(rows):
    output = []
    for arm in ARMS:
        for wave in range(5):
            selected = [r for r in rows if r["arm"] == arm and r["wave"] == wave]
            if not selected:
                continue
            accepted = [r for r in selected if r["passed"]]
            recall = [r for r in selected if r["recall"]]
            self_contained = [r for r in selected if not r["recall"]]
            output.append({"arm": arm, "wave": wave, "attempted": len(selected), "passed": len(accepted),
                           "recall_attempted": len(recall), "recall_passed": sum(r["passed"] for r in recall),
                           "self_contained_attempted": len(self_contained),
                           "self_contained_passed": sum(r["passed"] for r in self_contained),
                           "task_tokens": sum(r["total_confirmed_tokens"] for r in selected),
                           "learning_feedback_tokens": sum(r["feedback_tokens"] for r in selected),
                           "physical_attempts": sum(r["physical_attempts"] for r in selected),
                           "feedback_attempts": sum(r["feedback_attempts"] for r in selected),
                           "memory_writes": sum(r["memory_writes"] for r in selected),
                           "human_questions_observed": sum(r["human_questions"] for r in selected),
                           "accepted_task_wall_ms": sum(r["wall_ms"] for r in accepted)})
    return output
