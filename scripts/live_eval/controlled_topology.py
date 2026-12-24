"""Frozen operator control: writer vs serial vs concurrent readonly analysts."""
from __future__ import annotations

import copy

from . import adaptive_coding as adaptive

ARMS = ("single", "serial", "parallel")
WRITER = ("You are an experienced maintenance engineer. Read the task and relevant source "
          "and readonly tests. If supplied analyst notes, treat them as hypotheses, not facts. "
          "Use the smallest complete source repair. Read current SHA before exact edits; "
          "preserve unrelated behavior, never edit tests, and never claim execution. "
          "Check relevant requirements against final source without ritual redundant reads.")
ANALYST = ("You are a readonly maintenance analyst for responsibility group {group} in the task. "
           "Inspect that group's actual source and relevant tests, identify defect and interface "
           "constraints. Read dependencies only as needed; the other analyst covers its group. "
           "Return concise evidence with actual file and proposed repair, including integration risks. "
           "Never edit or guess execution; keep your answer short.")


def ops(refs, analyst_max_steps=3):
    if analyst_max_steps not in (3, 4):
        raise ValueError("unsupported analyst step cap")
    # Reuse exact registered SDK fan-in graph, not a second bespoke schema.
    single, parallel = adaptive.candidate_ops(refs)
    def set_prompt(patches, id, text):
        item = next(p for p in patches if p.get("module_id") == id)
        item["config"]["text"] = text
    set_prompt(single, "candidate-coder", WRITER)
    set_prompt(parallel, "candidate-first", ANALYST.format(group="A"))
    set_prompt(parallel, "candidate-second", ANALYST.format(group="B"))
    # Same writer reference, name, model, prompt, bindings, constraints and
    # tool packs in every arm. Handoff data is the only input difference.
    parallel = [p for p in parallel if p.get("module_id") != "candidate-integrator"]
    graph = parallel[-1]["definition"]["document"]
    single_writer = copy.deepcopy(single[-1]["definition"]["document"]["agents"][0])
    graph["agents"][-1] = single_writer
    graph["workflows"][0]["nodes"][-1]["action"]["agent"] = single_writer["reference"]
    for agent in graph["agents"][:2]:
        agent["definition"]["settings"]["max_steps"] = analyst_max_steps
    serial = copy.deepcopy(parallel)
    serial[-1]["definition"]["document"]["workflows"][0]["parallelism"] = 1
    return {"single": single, "serial": serial, "parallel": parallel}


def validate_graph_change(serial, parallel):
    expected = copy.deepcopy(serial)
    if expected["programs"]["main"]["document"]["workflows"][0]["parallelism"] != 1:
        raise ValueError("serial scheduler is not one")
    if parallel["programs"]["main"]["document"]["workflows"][0]["parallelism"] != 2:
        raise ValueError("parallel scheduler is not two")
    expected["programs"]["main"]["document"]["workflows"][0]["parallelism"] = 2
    if expected != parallel:
        raise ValueError("serial and parallel published documents differ beyond scheduler")


def validate_writer_authority(single, serial):
    """A/B may add only the two readonly prompt modules plus the graph."""
    a = copy.deepcopy(single)
    b = copy.deepcopy(serial)
    if a["programs"]["main"]["document"]["agents"][0] != b["programs"]["main"]["document"]["agents"][-1]:
        raise ValueError("writer definition changed")
    for doc in (a,b):
        if set(doc.pop("programs"))!={"main"}:
            raise ValueError("unexpected program authority")
    added = {"candidate-first","candidate-second"}
    extra = [m for m in b["modules"] if m["reference"]["id"] in added]
    if {m["reference"]["id"] for m in extra}!=added or any(m["factory"]!="prompt.static" for m in extra):
        raise ValueError("unexpected specialist module authority")
    b["modules"]=[m for m in b["modules"] if m["reference"]["id"] not in added]
    for doc in (a,b):
        doc["modules"].sort(key=lambda m:(m["reference"]["id"],m["reference"]["version"]))
    if a!=b:
        raise ValueError("writer/pinned modules or policy/governance floor changed")


def order(case_index):
    # Rotate arm order by case, including reversed order for the fourth.
    return (ARMS, ARMS[1:] + ARMS[:1], ARMS[2:] + ARMS[:2], ARMS[::-1])[case_index % 4]


def validate_case(row, case, release):
    if row.get("case_id") != case["id"] or not row.get("run_id"):
        raise ValueError("case identity mismatch")
    if not adaptive.business_arm_complete({case["id"]: row}, [case], release):
        raise ValueError("missing independent business evidence")
    if not (row.get("case_evidence") or {}).get("authority"):
        raise ValueError("missing trial authority")
    if not row.get("metrics") or type(row.get("elapsed_process_ms")) is not int:
        raise ValueError("missing metrics or elapsed process evidence")
    if row["passed"] and not (row.get("verifier") or {}).get("passed"):
        raise ValueError("passing case lacks independent verifier")


def disposition(row, related_process_count):
    """Conservative operator policy, not a claim of terminal ledger closure.

    A budget_exceeded/paused run may be resumable and retain reservations.
    Process liveness alone cannot prove either active effects or abandonment.
    Never admit another paid case across an unresolved evaluation boundary.
    """
    if type(related_process_count) is not int or related_process_count < 0:
        raise ValueError("invalid process observation")
    observation = row.get("case_runtime_observation") or {}
    if (observation.get("state") != "bound"
            or observation.get("run_id") != row.get("run_id")
            or observation.get("authority") != (row.get("case_evidence") or {}).get("authority")
            or observation.get("scored_root_evidence_digest") != row.get("case_evidence_digest")
            or not observation.get("job_submission_digest")):
        return "retained_unclassified"
    job = observation.get("job_status")
    if job == "waiting":
        return "retained_waiting"
    if job == "failed":
        return "retained_failed"
    if related_process_count:
        return "retained_processes"
    native = observation.get("native_budget") or {}
    ledgers = native.get("root_ledgers")
    # This particular pilot declares native root governance. Do not use
    # absence/partial enumeration as evidence of settled reservations.
    if (native.get("page_exhausted") is not True or not ledgers
            or any(ledger.get("active_operations") != 0 or ledger.get("active_children") != 0
                   or set(ledger.get("reserved") or {}) != {"steps","model_calls","tool_calls","child_calls","input_tokens","output_tokens"}
                   or any(type(value) is not int or value != 0 for value in ledger["reserved"].values())
                   for ledger in ledgers)):
        return "retained_unclassified"
    if (job != "closed"
            or row.get("status") != "completed"
            or not observation.get("scored_execution_record_digest")
            or observation.get("scored_execution_record_digest") != observation.get("observed_execution_record_digest")
            or observation.get("root_tool_recovery") != "not_observed"
            or observation.get("attached_tool_recovery") != "not_observed"):
        return "retained_unclassified"
    return "scored"


def fan_in_span(row, arm):
    """Validate redacted committed fork/join proof, not just model overlap."""
    overlap = row.get("model_overlap_evidence") or {}
    proof = overlap.get("workflow_fan_in") or {}
    cap = {"serial": 1, "parallel": 2}.get(arm)
    if (cap is None or not adaptive.overlap_valid(row)
            or proof.get("root_run_id") != row.get("run_id")
            or proof.get("root_evidence_digest") != row.get("case_evidence_digest")
            or proof.get("parallelism") != cap):
        return None
    upstream = proof.get("upstream") or []
    downstream = proof.get("downstream") or {}
    if len(upstream) != 2 or {r.get("node") for r in upstream} != {"first","second"}:
        return None
    if proof.get("adapter_node") != "join" or downstream.get("node") != "repair":
        return None
    roles = {r.get("run_id"):r.get("node") for r in [*upstream,downstream]}
    if len(roles)!=3 or None in roles:
        return None
    spans = proof.get("node_spans") or []
    if len(spans)!=4 or {s.get("node") for s in spans}!={"first","second","join","repair"}:
        return None
    by_node = {s["node"]:s for s in spans}
    for span in spans:
        if not all(type(span.get(k)) is int and span[k]>=0 for k in ("start_cursor","end_cursor","start_ms","end_ms")):
            return None
        if span["start_cursor"]>=span["end_cursor"] or span["start_ms"]>span["end_ms"]:
            return None
    first,second,join,writer = [by_node[n] for n in ("first","second","join","repair")]
    if max(first["end_cursor"],second["end_cursor"])>=join["start_cursor"] or join["end_cursor"]>=writer["start_cursor"]:
        return None
    node_overlap = max(first["start_cursor"],second["start_cursor"])<min(first["end_cursor"],second["end_cursor"])
    if cap==1 and node_overlap:
        return None
    witnesses = overlap["witnesses"]
    if len(witnesses)>cap or (len(witnesses)==2 and {roles.get(w["run_id"]) for w in witnesses}!={"first","second"}):
        return None
    for w in witnesses:
        span=by_node.get(roles.get(w["run_id"]))
        if not span or not span["start_cursor"]<w["start_cursor"]<w["end_cursor"]<span["end_cursor"]:
            return None
    fork_ms=min(first["start_ms"],second["start_ms"])
    if max(first["end_ms"],second["end_ms"])>join["start_ms"] or join["end_ms"]>writer["start_ms"]:
        return None
    return {"fork_join_ms":join["end_ms"]-fork_ms,"writer_ms":writer["end_ms"]-writer["start_ms"],
            "analyst_node_overlap":node_overlap}


def summarize(rows, cases):
    ids = [c["id"] for c in cases]
    if len(ids) != len(set(ids)) or set(rows) != set(ARMS):
        raise ValueError("invalid arm or case set")
    seen = set()
    for arm in ARMS:
        if set(rows[arm]) != set(ids):
            raise ValueError("incomplete arm")
        for cid in ids:
            row = rows[arm][cid]
            identity = row["case_evidence"]["authority"]
            if identity in seen:
                raise ValueError("reused case authority")
            seen.add(identity)
    result = {}
    for stratum in ("all", "disjoint", "coupled"):
        selected = [c["id"] for c in cases if stratum == "all" or "topology:" + stratum in c["tags"]]
        if not selected:
            continue
        result[stratum] = {}
        for arm in ARMS:
            items = [rows[arm][cid] for cid in selected]
            valid_overlap = all(adaptive.overlap_valid(r) for r in items)
            fork_joins = [fan_in_span(r,arm) for r in items] if arm!="single" else []
            fan_in_complete=bool(fork_joins) and all(r is not None for r in fork_joins)
            result[stratum][arm] = {
                "cases": len(items), "passed": sum(r["passed"] for r in items),
                "business_passed": sum(r["business_passed"] for r in items),
                "confirmed_tokens": sum(r["metrics"]["total_confirmed_tokens"] for r in items)
                    if all(r.get("usage_evidence_complete") is True for r in items) else None,
                "case_wall_ms_sum": sum(r["metrics"]["wall_ms"] for r in items),
                "process_elapsed_ms_sum": sum(r["elapsed_process_ms"] for r in items),
                "tool_calls": sum(r["metrics"]["tool_calls"] for r in items),
                "distinct_model_runs": [r.get("distinct_model_runs") for r in items],
                "peak_completed_overlap": [r["model_overlap_evidence"]["peak_completed_overlap"] for r in items]
                    if valid_overlap else None,
                "fan_in_complete":fan_in_complete,
                "fork_join_ms_sum":sum(r["fork_join_ms"] for r in fork_joins) if fan_in_complete else None,
                "writer_ms_sum":sum(r["writer_ms"] for r in fork_joins) if fan_in_complete else None,
            }
    return result


def selection(summary, rows):
    """Research qualification only; never activate any release."""
    overall = summary["all"]
    baseline = overall["single"]
    if baseline["confirmed_tokens"] is None:
        return None
    qualified = []
    for name in ("serial", "parallel"):
        arm = overall[name]
        if arm["passed"] != arm["cases"] or arm["confirmed_tokens"] is None:
            continue
        if any(rows["single"][cid]["passed"] and not row["passed"] for cid, row in rows[name].items()):
            continue
        # Same graph with serial cap must be observed not overlapping; for
        # the parallel arm require witness of actual completed overlap.
        peaks = arm["peak_completed_overlap"]
        if peaks is None or not arm["fan_in_complete"] or any(v != 3 for v in arm["distinct_model_runs"]):
            continue
        if name == "serial" and any(v != 1 for v in peaks):
            continue
        if name == "parallel":
            control = overall["serial"]
            if (not control["fan_in_complete"] or control["peak_completed_overlap"] is None
                    or any(v != 1 for v in control["peak_completed_overlap"])
                    or not any(v == 2 for v in peaks) or any(v > 2 for v in peaks)):
                continue
        if (arm["passed"] > baseline["passed"] or
                (baseline["confirmed_tokens"] > 0 and
                 arm["confirmed_tokens"] * 100 <= baseline["confirmed_tokens"] * 95)):
            qualified.append(name)
    return min(qualified, key=lambda a: (overall[a]["confirmed_tokens"], a)) if qualified else None
