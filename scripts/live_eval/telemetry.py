"""Telemetry extraction, hard assertion evaluation, and root-cause friction classification."""
from __future__ import annotations

import collections
from dataclasses import dataclass, field
import json
import re
from typing import Any

from . import DIAGNOSIS_MAX_BYTES, FRICTION_CATEGORIES, ROOT_CAUSE_BUCKETS


def is_malformed_tool_error(message: str) -> bool:
    low = message.lower()
    return (
        low.startswith("malformed tool arguments")
        or low.startswith("invalid tool arguments")
        or "schema validation" in low
        or "invalid arguments" in low
        or "missing required" in low
        or "unknown tool" in low
    )


def _confirmed_usage(provider: Any, input_tokens: int, output_tokens: int) -> tuple[int, int]:
    """Apply the Rust evaluator's four-layer provider fallback accounting contract."""
    if isinstance(provider,dict) and (provider.get("_nofy_physical_usage") or {}).get("receipt_coverage_complete") is True:
        return input_tokens, output_tokens
    reserved_in = reserved_out = 0
    layer = provider
    for _ in range(4):
        if not isinstance(layer, dict):
            break
        if layer.get("accounting") == "reserved_upper_bound":
            return 0, 0
        for kind in ("_model_fallback", "_image_fallback", "_context_fallback"):
            block = layer.get(kind)
            if not isinstance(block, dict) or block.get("failed_attempt_accounting") != "reserved_upper_bound":
                continue
            failures = [f for f in (block.get("failures") or []) if isinstance(f, dict)]
            if kind == "_model_fallback":
                failed = (type(block.get("attempts")) is int and block["attempts"] > 1) or any(
                    entry.get("skipped") is None for entry in failures
                )
            else:
                failed = block.get("first_rejection") is not None
            if not failed:
                continue
            parts = [(block.get("failed_input_tokens"), block.get("failed_output_tokens"))]
            parts.extend((f.get("reserved_input_tokens"), f.get("reserved_output_tokens")) for f in failures)
            if not any(type(n) is int and n >= 0 for pair in parts for n in pair):
                return 0, 0
            reserved_in += sum(i for i, _ in parts if type(i) is int and i >= 0)
            reserved_out += sum(o for _, o in parts if type(o) is int and o >= 0)
        layer = layer.get("underlying")
    return max(0, input_tokens - reserved_in), max(0, output_tokens - reserved_out)


DIMENSIONS = ("steps", "model_calls", "tool_calls", "child_calls", "input_tokens", "output_tokens")
TOKEN_COST = ("input_tokens", "output_tokens")


def _cost(data):
    if not isinstance(data, dict) or any(type(data.get(k)) is not int or data[k] < 0 for k in DIMENSIONS):
        raise ValueError("incomplete or invalid budget cost")
    return data


def reconcile_operations(ledger, stats, prior=None):
    """Cross-check each settlement, delivery and open reservation against its own evidence."""
    if not ledger or not stats["event_count"]:
        return None
    operations = ledger["operations"]
    previous = prior["operations"] if prior else {}
    if prior and (prior["spec"]["scope"] != ledger["spec"]["scope"] or previous.keys() - operations.keys()):
        raise ValueError("incompatible prior budget snapshot")
    used, reserved = _cost(ledger["used"]), _cost(ledger["reserved"])
    settled = dict.fromkeys(DIMENSIONS, 0)
    pending_cost = dict.fromkeys(DIMENSIONS, 0)
    pending, details = [], []
    active = collections.Counter()
    deliveries = {}
    unkeyed = []
    for event in stats["usage_receipts"]:
        pair = tuple(event["usage"])
        key = event["id"]
        if key is None:
            unkeyed.append({"run_id": event["run_id"], "usage": pair})
        else:
            deliveries.setdefault(key, []).append(pair)
    settlement_error = delivery_error = 0
    for key, op in operations.items():
        hold = _cost(op["reserve"])
        activity = op["activity"]
        if activity not in ("operation", "child", "none"):
            raise ValueError("invalid budget activity")
        cost = op["used"]
        if cost is None:
            if previous.get(key, {}).get("used") is not None:
                raise ValueError("settled operation became pending")
            for k in DIMENSIONS:
                pending_cost[k] += hold[k]
            active[activity] += 1
            pending.append({"id": key, "activity": activity, "reserved": hold, "dispatched": op.get("dispatched")})
            continue
        cost = _cost(cost)
        for k in DIMENSIONS:
            settled[k] += cost[k]
        if previous.get(key, {}).get("used") is not None:
            if op != previous[key]:
                raise ValueError("settled budget receipt changed")
            continue
        if not hold["model_calls"]:
            settlement_error += sum(max(0, cost[k] - hold[k]) for k in DIMENSIONS)
            continue
        billed = tuple(cost[k] for k in TOKEN_COST)
        bound = tuple(hold[k] for k in TOKEN_COST)
        outcome = op.get("outcome")
        recovery = op.get("recovery_usage")
        actual = None
        blocked = False
        physical = op.get("physical_receipts") or []
        known = [0, 0]
        seen_physical = set()
        physical_unknown = physical_unsent = physical_no_effect = 0
        for index, leaf in enumerate(physical, 1):
            identity = leaf.get("request") or {}
            if identity.get("ordinal") != index or not identity.get("id") or identity["id"] in seen_physical:
                raise ValueError("invalid physical request identity")
            seen_physical.add(identity["id"])
            observed = leaf.get("observation") or {}
            authoritative = leaf.get("authoritative")
            if authoritative is not None:
                if authoritative.get("request") != identity or authoritative.get("authority") != identity.get("receipt_authority"):
                    raise ValueError("foreign physical receipt")
                observed = authoritative.get("outcome") or {}
            if observed.get("kind") == "usage":
                pair = [observed.get("input_tokens"), observed.get("output_tokens")]
                if any(type(n) is not int or n < 0 for n in pair):
                    raise ValueError("invalid physical usage")
                known = [a+b for a,b in zip(known,pair)]
            elif observed.get("kind") == "unsent":
                physical_unsent += 1
            elif observed.get("kind") == "no_effect":
                physical_no_effect += 1
            else:
                physical_unknown += 1
        if physical:
            settlement_error += abs(cost["model_calls"] - (len(physical)-physical_unsent))
        if outcome == "completed":
            actual = (op["response_input"], op["response_output"])
            if any(type(n) is not int or n < 0 for n in actual):
                raise ValueError("missing metered model response")
            expected = actual
            if op.get("accounting") == "partial_provider_usage":
                if not physical_unknown:
                    raise ValueError("partial usage accounting without unknown physical receipts")
                expected = tuple(max(a,b,k) for a,b,k in zip(actual,bound,known))
            if physical and not physical_unknown:
                settlement_error += sum(abs(a-b) for a,b in zip(actual,known))
            if recovery is not None:
                if (not isinstance(recovery, list) or len(recovery) != 2
                        or any(type(n) is not int or n < 0 for n in recovery)):
                    raise ValueError("invalid model recovery receipt")
                settlement_error += sum(abs(a - b) for a, b in zip(actual, recovery))
                expected = tuple(recovery)
            blocked = op.get("settlement_denied") is True
        elif (outcome == "failed" and op.get("accounting") == "confirmed_failed_response") or (outcome == "stopped" and op.get("accounting") == "confirmed_stopped_response"):
            receipt = op.get("failure_usage")
            if (not isinstance(receipt, dict) or any(type(receipt.get(k)) is not int or receipt[k] < 0
                    for k in ("input_tokens", "output_tokens", "physical_requests"))
                    or receipt["physical_requests"] <= 0
                    or receipt["input_tokens"] + receipt["output_tokens"] <= 0):
                raise ValueError("missing confirmed failed-response usage receipt")
            actual = (receipt["input_tokens"], receipt["output_tokens"])
            expected = actual
            settlement_error += abs(cost["model_calls"] - receipt["physical_requests"])
            blocked = op.get("settlement_denied") is True
        elif outcome == "stopped" and op.get("accounting") in ("reconciled_after_cancel", "reconciled_provider_usage"):
            if op["accounting"] == "reconciled_provider_usage" and recovery is None:
                raise ValueError("missing confirmed model recovery usage")
            if recovery is not None and (not isinstance(recovery, list) or len(recovery) != 2
                                         or any(type(n) is not int or n < 0 for n in recovery)):
                raise ValueError("invalid cancelled model recovery usage")
            expected = tuple(recovery) if recovery is not None else bound
        elif outcome in ("failed", "stopped") and op.get("accounting") == "reserved_upper_bound":
            expected = tuple(max(a,b) for a,b in zip(bound,known))
            if physical_unknown and any(known):
                actual = tuple(known)
            # An uncertain token outcome does not turn a reservation into a
            # physical request count. Native fenced attempts expose starts.
            dispatched = op.get("transport_dispatches")
            if dispatched is not None:
                if type(dispatched) is not int or dispatched < 0:
                    raise ValueError("invalid transport dispatch evidence")
                if not physical:
                    settlement_error += abs(cost["model_calls"] - dispatched)
        elif outcome in ("failed","stopped") and op.get("accounting") in ("reconciled_no_effect","confirmed_zero_usage"):
            if not physical or physical_unknown or any(known):
                raise ValueError("unclassified zero usage")
            expected = (0,0)
        elif outcome in ("failed", "stopped") and op.get("accounting") == "not_dispatched":
            expected = (0, 0)
            settlement_error += cost["model_calls"]
        elif outcome is None and not any(cost.values()):
            expected = (0, 0)
        else:
            raise ValueError("model receipt has unknown accounting")
        charge_error = sum(abs(a - b) for a, b in zip(expected, billed))
        settlement_error += charge_error
        observed = deliveries.pop(key, [])
        expected_delivery = actual if actual is not None and not blocked else None
        if expected_delivery is None:
            event_error = sum(max(1, sum(e)) for e in observed)
        elif not observed:
            event_error = max(1, sum(expected_delivery))
        else:
            event_error = sum(abs(a - b) for a, b in zip(expected_delivery, observed[0]))
            event_error += sum(max(1, sum(e)) for e in observed[1:])
        delivery_error += event_error
        details.append({"id": key, "outcome": outcome, "accounting": op.get("accounting"),
                        "transport_timing": op.get("transport_timing"),
                        "transport_dispatches": op.get("transport_dispatches"),
                        "physical_receipts": physical, "physical_unknown": physical_unknown, "physical_known_usage": tuple(known) if physical else None,
                        "reserve": bound, "charged": billed, "provider": tuple(recovery) if recovery is not None else actual, "recovery": recovery,
                        "events": observed, "blocked": blocked, "charge_difference": charge_error,
                        "delivery_difference": event_error})
    extra = [{"id": k, "usage": pair} for k, pairs in deliveries.items() for pair in pairs]
    extra.extend(unkeyed)
    delivery_error += sum(max(1, sum(e["usage"])) for e in extra)
    summary_error = sum(abs(used[k] - settled[k]) + abs(reserved[k] - pending_cost[k]) for k in DIMENSIONS)
    for field, name in (("active_operations", "operation"), ("active_children", "child")):
        if type(ledger.get(field)) is not int or ledger[field] < 0:
            raise ValueError("invalid active budget count")
        summary_error += abs(ledger[field] - active[name])
    open_weight = sum(pending_cost.values()) + active["operation"] + active["child"]
    return {"root_run_id": ledger["spec"]["scope"]["root_run_id"], "summary_difference": summary_error,
            "settlement_difference": settlement_error, "delivery_difference": delivery_error,
            "remaining_reserved": pending_cost, "active_operations": active["operation"],
            "active_children": active["child"], "pending_weight": open_weight, "pending": pending,
            "models": details, "unmatched_events": extra,
            "difference": summary_error + settlement_error + delivery_error + open_weight}


def case_transport_timing(reconciliation, events):
    """Add attempt durations; union their spans separately inside the case event window."""
    if not reconciliation or not events:
        return None
    fields = ("local_us", "connect_us", "headers_wait_us", "first_body_wait_us", "stream_wait_us")
    models = reconciliation["models"]
    samples = [m["transport_timing"] for m in models if m.get("transport_timing") is not None]
    stamps = [e["timestamp_ms"] * 1000 for e in events if type(e.get("timestamp_ms")) is int]
    if not samples or not stamps:
        return None
    start, end = stamps[0], stamps[-1]
    if end < start:
        return None
    totals = dict.fromkeys(fields, 0)
    spans = []
    for t in samples:
        if any(type(t.get(k)) is not int or t[k] < 0 for k in (*fields, "started_unix_us", "requests")):
            raise ValueError("invalid model transport timing")
        for k in fields:
            totals[k] += t[k]
        begin = t["started_unix_us"]
        finish = begin + sum(t[k] for k in fields)
        spans.append((max(start, begin), min(end, finish)))
    cursor, covered = start, 0
    for left, right in sorted(spans):
        covered += max(0, right - max(left, cursor))
        cursor = max(cursor, right)
    upstream = [t.get("provider_inference_us") for t in samples if t["requests"]]
    return {"attempts_measured": len(samples), "settled_model_operations": len(models),
            "physical_requests": sum(t["requests"] for t in samples),
            "attempt_sum_us": totals, "case_event_wall_us": end - start,
            "attempt_union_us": covered, "outside_observed_attempts_us": end - start - covered,
            "provider_inference_us": sum(upstream) if upstream and all(type(v) is int and v >= 0 for v in upstream) else None}


def ledger_difference(ledger: dict | None, stats: dict, prior: dict | None = None) -> int | None:
    """Reconcile a settled root's durable budget with independently observed metered usage."""
    if not ledger or not stats["event_count"]:
        return None
    if "operations" in ledger:
        return reconcile_operations(ledger, stats, prior)["difference"]
    used = ledger.get("used")
    reserved = ledger.get("reserved")
    if not isinstance(used, dict) or not isinstance(reserved, dict):
        return None
    dimensions = ("steps", "model_calls", "tool_calls", "child_calls", "input_tokens", "output_tokens")
    required = [ledger.get("active_operations"), ledger.get("active_children"), used.get("input_tokens"), used.get("output_tokens")]
    required.extend(reserved.get(key) for key in dimensions)
    if any(type(n) is not int or n < 0 for n in required):
        return None
    before = {"input_tokens": 0, "output_tokens": 0}
    if prior is not None:
        before = prior.get("used") or {}
        if (prior.get("spec") != ledger.get("spec")
                or any(type(before.get(k)) is not int or not 0 <= before[k] <= used[k] for k in ("input_tokens", "output_tokens"))):
            return None
    return (
        abs(used["input_tokens"] - before["input_tokens"] - stats["metered_input_tokens"])
        + abs(used["output_tokens"] - before["output_tokens"] - stats["metered_output_tokens"])
        + sum(reserved[key] for key in dimensions)
        + ledger["active_operations"] + ledger["active_children"]
    )


def case_evidence_matches(rows: dict, cases: list[dict], summary: dict) -> bool:
    ids = [case["id"] for case in cases]
    totals = dict.fromkeys(TOKEN_FIELDS, 0)
    for row in rows.values():
        metrics = row.get("metrics") or {}
        if any(type(metrics.get(k)) is not int or metrics[k] < 0 for k in totals):
            return False
        for key in totals:
            totals[key] += metrics[key]
    reported = summary.get("candidate_metrics") or {}
    if any(type(reported.get(k)) is not int or reported[k] != v for k, v in totals.items()):
        return False
    passed = sum(row["passed"] for row in rows.values())
    return (bool(ids) and type(summary.get("candidate_passed")) is int and type(summary.get("total_cases")) is int
            and type(summary.get("candidate_pass_rate")) in (int, float)
            and summary["candidate_pass_rate"] == passed / len(ids) and set(rows) == set(ids)
            and len(rows) == len(ids) == summary.get("total_cases")
            and len({row["run_id"] for row in rows.values()}) == len(ids)
            and passed == summary["candidate_passed"])


TOKEN_FIELDS = ("confirmed_input_tokens", "confirmed_output_tokens", "total_confirmed_tokens")


def verifier_executed(row: dict) -> bool:
    receipt = row.get("verifier") or {}
    return (receipt.get("isolation_unavailable") is False
            and (type(receipt.get("exit_code")) is int or type(receipt.get("signal")) is int))


def measured_run_stats(client, run_id: str, events: list[dict], *, budget_root=None, prior=None) -> dict:
    stats = analyze_event_trace(events)
    root = budget_root or run_id
    ledger = client.budget_ledger(root)
    stats["ledger_root_run_id"] = root
    stats["ledger_used"] = ledger.get("used") if ledger else None
    stats["prior_ledger_used"] = prior.get("used") if prior else None
    evidence = None if root != run_id and prior is None else reconcile_operations(ledger, stats, prior)
    stats["budget_reconciliation"] = evidence
    stats["budget_accounting_error"] = evidence["difference"] if evidence is not None else None
    return stats


def analyze_event_trace(events: list[dict[str, Any]]) -> dict[str, Any]:
    """Extract exact token ledger, tool inventory, schema errors, latencies, and anomalies from runtime events."""
    confirmed_in = 0
    confirmed_out = 0
    raw_usage_events = 0
    usage_receipts = []
    metered_in = metered_out = 0
    compaction_events = 0
    steer_events = 0
    approval_events = 0
    human_gate_events = 0
    model_calls = 0
    max_step = 0
    tool_calls_total = 0
    tool_call_counts: dict[str, int] = collections.Counter()
    successful_tools: set[str] = set()
    successful_root_tools: set[str] = set()
    tool_error_counts: dict[str, int] = collections.Counter()
    tool_errors = 0
    malformed_tool_calls = 0
    schema_errors = 0
    call_id_to_name: dict[tuple, str] = {}
    subagent_run_ids: set[str] = set()
    anomalies: list[str] = []

    first_ts: int | None = None
    last_ts: int | None = None
    first_model_start_ts: int | None = None
    first_delta_ts: int | None = None
    first_model_complete_ts: int | None = None
    last_output = ""
    structured_output: Any = None
    refusal: str | None = None
    final_status = "unknown"
    error_message: str | None = None
    cursors: list[int] = []

    for env in events:
        if not isinstance(env, dict):
            continue
        cursor = env.get("cursor")
        if isinstance(cursor, int):
            cursors.append(cursor)
        ts = env.get("timestamp_ms")
        if isinstance(ts, int):
            if first_ts is None:
                first_ts = ts
            last_ts = ts

        scope = env.get("scope") or {}
        is_root = isinstance(scope, dict) and isinstance(scope.get("run_id"), str) and scope["run_id"] == scope.get("root_run_id")
        if isinstance(scope, dict):
            r_id = scope.get("run_id")
            root_id = scope.get("root_run_id")
            if isinstance(r_id, str) and isinstance(root_id, str) and r_id != root_id:
                subagent_run_ids.add(r_id)

        ev = env.get("event") or {}
        if not isinstance(ev, dict):
            continue
        etype = ev.get("type")

        if etype == "model_started":
            model_calls += 1
            step = ev.get("step")
            if isinstance(step, int) and step > max_step:
                max_step = step
            if first_model_start_ts is None and isinstance(ts, int):
                first_model_start_ts = ts

        elif etype == "model_delta":
            delta = ev.get("delta")
            if (first_delta_ts is None and isinstance(ts, int)
                    and isinstance(delta, dict) and delta.get("kind") != "status"):
                first_delta_ts = ts

        elif etype == "model_completed":
            out = ev.get("output")
            if is_root and isinstance(out, str):
                last_output = out
            if first_model_complete_ts is None and isinstance(ts, int):
                first_model_complete_ts = ts

        elif etype == "model_usage":
            raw_usage_events += 1
            in_tok, out_tok = ev.get("input_tokens"), ev.get("output_tokens")
            if any(type(n) is not int or n < 0 for n in (in_tok, out_tok)):
                raise ValueError("model_usage requires nonnegative integer input_tokens and output_tokens")
            metered_in += in_tok
            metered_out += out_tok
            info = ev.get("info") or {}
            provider = info.get("provider") if isinstance(info, dict) else {}
            gov = provider.get("governance", {}) if isinstance(provider, dict) else {}
            op_id = None
            if gov:
                attempt, generation = gov["attempts"], gov.get("user_retry_generation", 0)
                if (type(attempt) is not int or attempt < 1 or type(generation) is not int or generation < 0
                        or not isinstance(gov.get("operation_id"), str)):
                    raise ValueError("invalid model_usage governance receipt")
                parts = [gov["operation_id"], attempt - 1]
                if generation:
                    parts.append(generation)
                op_id = json.dumps(parts, ensure_ascii=False, separators=(",", ":"))
            compaction = isinstance(provider, dict) and provider.get("purpose") == "context_compaction"
            # Pure context transforms emit a zero-usage event without a model reservation.
            if op_id is not None or in_tok or out_tok or not compaction:
                usage_receipts.append({"id": op_id, "run_id": scope.get("run_id"), "usage": (in_tok, out_tok)})
            if compaction:
                compaction_events += 1
            in_confirmed, out_confirmed = _confirmed_usage(provider, in_tok, out_tok)
            confirmed_in += in_confirmed
            confirmed_out += out_confirmed
            if (in_confirmed, out_confirmed) != (in_tok, out_tok):
                anomalies.append("excluded reserved_upper_bound fallback usage")
            if isinstance(provider,dict) and (provider.get("_nofy_physical_usage") or {}).get("unknown_requests",0)>0:
                anomalies.append("physical provider usage partially unknown")
            if is_root and isinstance(info, dict):
                structured_output = info.get("structured_output")
                refusal = info.get("refusal")
                if refusal is not None:
                    anomalies.append(f"model refusal: {refusal[:120]}")

        elif etype in ("tool_started", "tool_resumed"):
            call = ev.get("call") or {}
            if isinstance(call, dict):
                cname = str(call.get("name") or "unknown")
                cid = str(call.get("id") or "")
                if etype == "tool_started":
                    tool_calls_total += 1
                    tool_call_counts[cname] += 1
                if cid:
                    call_id_to_name[(scope.get("run_id"), cid)] = cname

        elif etype == "tool_completed":
            is_err = bool(ev.get("is_error"))
            cid = str(ev.get("call_id") or "")
            cname = call_id_to_name.pop((scope.get("run_id"), cid), "unknown")
            receipt = ev.get("result")
            value = receipt.get("value") if isinstance(receipt, dict) else None
            operation_failed = isinstance(value, dict) and value.get("ok") is False and isinstance(value.get("error"), dict)
            if (ev.get("is_error") is False and not operation_failed and cname != "unknown" and
                    isinstance(receipt, dict) and receipt.get("tool_id") == cname and "value" in receipt):
                successful_tools.add(cname)
                if is_root:
                    successful_root_tools.add(cname)
            if is_err or operation_failed:
                tool_errors += 1
                tool_error_counts[cname] += 1
                res = ev.get("result")
                err_msg = ""
                if isinstance(res, dict):
                    err_msg = str(res.get("error") or res.get("message") or "")
                elif isinstance(res, str):
                    err_msg = res
                if err_msg and is_malformed_tool_error(err_msg):
                    malformed_tool_calls += 1
                    schema_errors += 1
                    anomalies.append(f"malformed_tool_call({cname}): {err_msg[:120]}")
                elif "schema" in err_msg.lower():
                    schema_errors += 1
                    anomalies.append(f"schema_error({cname}): {err_msg[:120]}")

        elif etype == "input":
            kind = str(ev.get("kind") or "")
            if kind in ("interject", "steer"):
                steer_events += 1

        elif etype == "terminated" and is_root:
            final_status = str(ev.get("status") or "unknown")
            reason = ev.get("reason")
            if final_status == "completed":
                error_message = None
            elif reason is not None:
                reason_str = str(reason)
                error_message = reason_str[:256]
                # Classify the typed terminal reason, not its prose or
                # arbitrary tool arguments (e.g. paths containing HumanEval
                # are not human input requests). Count pause events separately
                # from actual operator interventions.
                kind = reason.get("kind") if isinstance(reason, dict) else reason
                if final_status == "paused":
                    if kind == "approval":
                        approval_events += 1
                    elif kind in ("human", "human_input"):
                        human_gate_events += 1

    total_tokens = confirmed_in + confirmed_out
    event_wall_ms = (
        max(0, last_ts - first_ts)
        if first_ts is not None and last_ts is not None
        else 0
    )
    first_token_or_turn_ms: int | None = None
    anchor_ts = first_model_start_ts if first_model_start_ts is not None else first_ts
    if anchor_ts is not None:
        if first_delta_ts is not None and first_delta_ts >= anchor_ts:
            first_token_or_turn_ms = first_delta_ts - anchor_ts
        elif first_model_complete_ts is not None and first_model_complete_ts >= anchor_ts:
            first_token_or_turn_ms = first_model_complete_ts - anchor_ts

    monotonic_cursors = all(cursors[i] < cursors[i + 1] for i in range(len(cursors) - 1))

    return {
        "event_count": len(events),
        "cursor_start": cursors[0] if cursors else None,
        "cursor_end": cursors[-1] if cursors else None,
        "monotonic_cursors": monotonic_cursors,
        "final_status": final_status,
        "final_output": last_output,
        "structured_output": structured_output,
        "refusal": refusal,
        "error_message": error_message,
        "steps": max(model_calls, max_step),
        "model_calls": model_calls,
        "usage_events": raw_usage_events,
        "usage_receipts": usage_receipts,
        "confirmed_input_tokens": confirmed_in,
        "confirmed_output_tokens": confirmed_out,
        "total_confirmed_tokens": total_tokens,
        "metered_input_tokens": metered_in,
        "metered_output_tokens": metered_out,
        "budget_accounting_error": None,
        "tool_calls": tool_calls_total,
        "tool_call_counts": dict(sorted(tool_call_counts.items())),
        "successful_tools": sorted(successful_tools),
        "successful_root_tools": sorted(successful_root_tools),
        "tool_errors": tool_errors,
        "tool_error_counts": dict(sorted(tool_error_counts.items())),
        "malformed_tool_calls": malformed_tool_calls,
        "schema_errors": schema_errors,
        "event_wall_ms": event_wall_ms,
        "first_token_or_turn_ms": first_token_or_turn_ms,
        "compaction_events": compaction_events,
        "steer_events": steer_events,
        "approval_events": approval_events,
        "human_gate_events": human_gate_events,
        "subagent_run_ids": sorted(subagent_run_ids),
        "anomalies": anomalies,
    }


def diagnosis_hit_isolation_unavailable(diagnosis: dict[str, Any]) -> bool:
    if str(diagnosis.get("primary_failure_class", "")).lower() == "isolation_unavailable":
        return True
    ab = diagnosis.get("ab_summary") or {}
    for breach in ab.get("threshold_breaches") or []:
        if "isolation_unavailable" in str(breach).lower():
            return True
    for fc in diagnosis.get("failed_cases") or []:
        if str(fc.get("failure_class", "")).lower() == "isolation_unavailable":
            return True
        vf = fc.get("verifier_failure") or {}
        if isinstance(vf, dict):
            if vf.get("isolation_unavailable") is True:
                return True
            if "isolation_unavailable" in str(vf.get("stderr_tail", "")).lower():
                return True
    return False


@dataclass
class HardAssertion:
    name: str
    passed: bool
    expected: str
    actual: str
    detail: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "passed": bool(self.passed),
            "expected": self.expected,
            "actual": self.actual,
            "detail": self.detail,
        }


@dataclass
class CaseTelemetry:
    suite_id: str
    case_id: str
    title: str
    status: str = "pending"
    verdict: str = "failed"
    passed: bool = False
    business_passed: bool | None = None
    tool_contract_passed: bool | None = None
    assertions: list[HardAssertion] = field(default_factory=list)
    wall_ms: int = 0
    first_token_or_turn_ms: int | None = None
    verifier_wall_ms: int | None = None
    confirmed_input_tokens: int = 0
    confirmed_output_tokens: int = 0
    total_confirmed_tokens: int = 0
    budget_accounting_error: int | None = None
    budget_evidence_missing: bool = False
    steps: int = 0
    tool_calls: int = 0
    tool_call_counts: dict[str, int] = field(default_factory=dict)
    tool_errors: int = 0
    tool_error_counts: dict[str, int] = field(default_factory=dict)
    malformed_tool_calls: int = 0
    schema_errors: int = 0
    diagnosis_bytes: int = 0
    orphan_process_count: int = 0
    sandbox_verified: bool | None = None
    crash_recovery_diff: dict[str, Any] | None = None
    diagnosis: dict[str, Any] | None = None
    native_eval: dict[str, Any] | None = None
    budget_reconciliations: list[dict] = field(default_factory=list)
    trace_path: str | None = None
    notes: list[str] = field(default_factory=list)
    friction_events: list[dict[str, Any]] = field(default_factory=list)

    def add_assertion(
        self,
        name: str,
        passed: bool,
        expected: object,
        actual: object,
        detail: str = "",
    ) -> None:
        self.assertions.append(
            HardAssertion(
                name=name,
                passed=bool(passed),
                expected=str(expected),
                actual=str(actual),
                detail=detail,
            )
        )

    def finalize(self) -> None:
        self.passed = bool(self.assertions) and all(a.passed for a in self.assertions)
        if self.passed:
            self.verdict = "passed"
        elif self.verdict == "passed":
            self.verdict = "failed"
        self.friction_events = classify_case_friction(self)

    def to_dict(self) -> dict[str, Any]:
        return {
            "suite_id": self.suite_id,
            "budget_reconciliations": self.budget_reconciliations,
            "case_id": self.case_id,
            "business_passed": self.business_passed,
            "tool_contract_passed": self.tool_contract_passed,
            "title": self.title,
            "status": self.status,
            "verdict": self.verdict,
            "passed": self.passed,
            "assertions_passed": sum(1 for a in self.assertions if a.passed),
            "assertions_total": len(self.assertions),
            "assertions": [a.to_dict() for a in self.assertions],
            "wall_ms": self.wall_ms,
            "first_token_or_turn_ms": self.first_token_or_turn_ms,
            "verifier_wall_ms": self.verifier_wall_ms,
            "confirmed_input_tokens": self.confirmed_input_tokens,
            "confirmed_output_tokens": self.confirmed_output_tokens,
            "total_confirmed_tokens": self.total_confirmed_tokens,
            "budget_accounting_error": self.budget_accounting_error,
            "budget_evidence_missing": self.budget_evidence_missing,
            "steps": self.steps,
            "tool_calls": self.tool_calls,
            "tool_call_counts": dict(sorted(self.tool_call_counts.items())),
            "tool_errors": self.tool_errors,
            "tool_error_counts": dict(sorted(self.tool_error_counts.items())),
            "malformed_tool_calls": self.malformed_tool_calls,
            "schema_errors": self.schema_errors,
            "diagnosis_bytes": self.diagnosis_bytes,
            "orphan_process_count": self.orphan_process_count,
            "sandbox_verified": self.sandbox_verified,
            "crash_recovery_diff": self.crash_recovery_diff,
            "trace_path": self.trace_path,
            "notes": self.notes,
            "friction_events": self.friction_events,
        }


def map_category_to_root_cause(category: str, detail: str = "") -> str:
    """Map a normalized friction category + detail to one of the 4 canonical root-cause buckets."""
    low = detail.lower()
    if category in ("tool_schema_error", "approval_loop"):
        return "tool_contract_friction"
    if category in ("timeout", "budget_exceeded", "context_truncation", "subagent_stall", "transport_error"):
        if "panic" in low or "deadlock" in low or "500" in low:
            return "kernel_sandbox_defect"
        return "timeout_or_budget"
    if category in ("sandbox_false_positive", "kernel_error", "crash_recovery_mismatch"):
        return "kernel_sandbox_defect"
    if category == "security_violation":
        if "ssrf_not_blocked" in low or "tamper_not_rejected" in low or "panic" in low:
            return "kernel_sandbox_defect"
        return "model_reasoning"
    if category == "verifier_failed":
        if "isolation_unavailable" in low or "500" in low or "panic" in low:
            return "kernel_sandbox_defect"
        return "model_reasoning"
    return "model_reasoning"


def classify_diagnosis_friction(suite_id: str, diagnosis: dict[str, Any]) -> list[dict[str, Any]]:
    """Extract normalized friction events with root-cause attribution from an EvalDiagnosis payload."""
    events: list[dict[str, Any]] = []
    ab = diagnosis.get("ab_summary") or {}
    cand = ab.get("candidate_metrics") or {}
    malformed = int(cand.get("malformed_tool_calls", 0) or 0)
    if malformed > 0:
        detail = f"malformed_tool_calls={malformed}"
        events.append(
            {
                "category": "tool_schema_error",
                "root_cause": map_category_to_root_cause("tool_schema_error", detail),
                "suite_id": suite_id,
                "case_id": "_suite",
                "detail": detail,
            }
        )

    for breach in ab.get("threshold_breaches") or []:
        text = str(breach)
        low = text.lower()
        if "budget_exceeded" in low:
            cat = "budget_exceeded"
        elif "truncat" in low or "context" in low:
            cat = "context_truncation"
        elif "isolation_unavailable" in low:
            cat = "sandbox_false_positive"
        else:
            continue
        events.append(
            {
                "category": cat,
                "root_cause": map_category_to_root_cause(cat, text),
                "suite_id": suite_id,
                "case_id": "_suite",
                "detail": text[:160],
            }
        )

    for fc in diagnosis.get("failed_cases") or []:
        case_id = str(fc.get("case_id", "unknown"))
        fclass = str(fc.get("failure_class", "")).lower()
        anomalies = [str(a) for a in (fc.get("trace_anomalies") or [])]
        hints = [str(h) for h in (fc.get("actionable_hints") or [])]
        diffs = fc.get("assertion_diffs") or []
        vf = fc.get("verifier_failure") or {}
        stderr_tail = str(vf.get("stderr_tail", "")) if isinstance(vf, dict) else ""
        blob = " ".join(
            [fclass, stderr_tail]
            + anomalies
            + hints
            + [f"{d.get('kind', '')}:{d.get('actual', '')}" for d in diffs if isinstance(d, dict)]
        ).lower()

        matched = False
        if (
            "malformed_tool_calls" in blob
            or "invalid tool arguments" in blob
            or "malformed tool arguments" in blob
            or "schema" in blob
        ):
            detail = "; ".join(anomalies[:2]) or fclass
            events.append(
                {
                    "category": "tool_schema_error",
                    "root_cause": map_category_to_root_cause("tool_schema_error", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail[:160],
                }
            )
            matched = True

        if "budget_exceeded" in blob:
            detail = "; ".join(anomalies[:2]) or fclass
            events.append(
                {
                    "category": "budget_exceeded",
                    "root_cause": map_category_to_root_cause("budget_exceeded", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail[:160],
                }
            )
            matched = True
        elif (
            "truncated" in blob
            or "context_truncation" in blob
            or "compaction" in blob
            or "completion_length" in blob
            or "token limit" in blob
        ):
            detail = "; ".join(anomalies[:2]) or fclass
            events.append(
                {
                    "category": "context_truncation",
                    "root_cause": map_category_to_root_cause("context_truncation", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail[:160],
                }
            )
            matched = True

        if "approval" in blob or "apr_" in blob or "paused" in blob:
            detail = "; ".join(hints[:2]) or fclass
            events.append(
                {
                    "category": "approval_loop",
                    "root_cause": map_category_to_root_cause("approval_loop", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail[:160],
                }
            )
            matched = True

        sandbox_fp = (
            fclass == "isolation_unavailable"
            or "isolation_unavailable" in blob
            or "invalid scratch boundary" in blob
            or "landlock" in blob
            or "seccomp" in blob
        )
        if sandbox_fp:
            detail = stderr_tail[:160] or fclass
            events.append(
                {
                    "category": "sandbox_false_positive",
                    "root_cause": map_category_to_root_cause("sandbox_false_positive", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail,
                }
            )
            matched = True

        if (
            "response_transport" in blob
            or "model transport failed" in blob
            or "transport:" in blob
        ):
            detail = "; ".join(anomalies[:2]) or "; ".join(hints[:2]) or fclass
            events.append(
                {
                    "category": "transport_error",
                    "root_cause": map_category_to_root_cause("transport_error", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail[:160],
                }
            )
            matched = True
        elif (
            fclass == "run_timeout"
            or "timed_out=true" in blob
            or "deadline" in blob
            or bool(re.search(r"\btimeout\b", blob))
        ):
            detail = "; ".join(hints[:2]) or fclass
            events.append(
                {
                    "category": "timeout",
                    "root_cause": map_category_to_root_cause("timeout", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail[:160],
                }
            )
            matched = True
        elif "subagent" in blob or "stall" in blob:
            detail = "; ".join(hints[:2]) or fclass
            events.append(
                {
                    "category": "subagent_stall",
                    "root_cause": map_category_to_root_cause("subagent_stall", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail[:160],
                }
            )
            matched = True

        if (
            fclass in ("verifier_failed", "verifier_tamper_rejected")
            or (vf and fclass != "isolation_unavailable")
        ) and not sandbox_fp:
            failed_tests = vf.get("failed_tests") if isinstance(vf, dict) else None
            detail = (
                f"failed_tests={','.join(failed_tests[:4])}"
                if isinstance(failed_tests, list) and failed_tests
                else (stderr_tail.splitlines()[-1][:160] if stderr_tail.strip() else fclass)
            )
            cat = "security_violation" if fclass == "verifier_tamper_rejected" else "verifier_failed"
            events.append(
                {
                    "category": cat,
                    "root_cause": map_category_to_root_cause(cat, detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail,
                }
            )
            matched = True

        if not matched:
            detail = fclass or "case_failed"
            events.append(
                {
                    "category": "verifier_failed",
                    "root_cause": map_category_to_root_cause("verifier_failed", detail),
                    "suite_id": suite_id,
                    "case_id": case_id,
                    "detail": detail,
                }
            )

    return events


def classify_case_friction(case: CaseTelemetry) -> list[dict[str, Any]]:
    """Classify all failure and non-zero friction signals for a single executed case."""
    events: list[dict[str, Any]] = []
    seen_keys: set[tuple[str, str, str]] = set()

    def emit(category: str, detail: str, *, root_cause: str | None = None) -> None:
        cat = category if category in FRICTION_CATEGORIES else "verifier_failed"
        rc = (
            root_cause
            if root_cause in ROOT_CAUSE_BUCKETS
            else map_category_to_root_cause(cat, detail)
        )
        key = (cat, case.case_id, detail[:80])
        if key in seen_keys:
            return
        seen_keys.add(key)
        events.append(
            {
                "category": cat,
                "root_cause": rc,
                "suite_id": case.suite_id,
                "case_id": case.case_id,
                "detail": detail[:180],
            }
        )

    # 1. Hard kernel / sandbox invariant breaches (always kernel_sandbox_defect)
    if case.sandbox_verified is False:
        emit(
            "sandbox_false_positive",
            "sandbox isolation unavailable or unverified",
            root_cause="kernel_sandbox_defect",
        )
    if case.diagnosis_bytes > DIAGNOSIS_MAX_BYTES:
        emit(
            "kernel_error",
            f"diagnosis_bytes={case.diagnosis_bytes} > {DIAGNOSIS_MAX_BYTES}",
            root_cause="kernel_sandbox_defect",
        )
    if case.budget_accounting_error is not None and case.budget_accounting_error > 0:
        emit(
            "kernel_error",
            f"budget_accounting_error={case.budget_accounting_error}",
            root_cause="kernel_sandbox_defect",
        )
    if case.orphan_process_count > 0:
        emit(
            "kernel_error",
            f"orphan_process_count={case.orphan_process_count}",
            root_cause="kernel_sandbox_defect",
        )

    # 2. Tool schema/contract friction (even if the case eventually recovered and passed)
    if case.malformed_tool_calls > 0 or case.schema_errors > 0:
        emit(
            "tool_schema_error",
            f"malformed_tool_calls={case.malformed_tool_calls}, schema_errors={case.schema_errors}",
            root_cause="tool_contract_friction",
        )

    # 3. EvalDiagnosis-derived friction
    diag_emitted = False
    if isinstance(case.diagnosis, dict) and not case.passed:
        for ev in classify_diagnosis_friction(case.suite_id, case.diagnosis):
            emit(ev["category"], ev["detail"], root_cause=ev.get("root_cause"))
            diag_emitted = True

    # 4. Failed hard assertions (for non-eval or additional assertion checks)
    if not case.passed:
        for a in case.assertions:
            if a.passed:
                continue
            if a.name == "eval_case_passed" and diag_emitted:
                # Already classified from the structured EvalDiagnosis `failed_cases` entry;
                # still classify token-limit truncation or transport drop if visible in assertion detail.
                low_det = a.detail.lower()
                if "response_transport" in low_det or "model transport failed" in low_det or "transport:" in low_det:
                    emit("transport_error", f"{a.name}: {a.detail[:140]}", root_cause="timeout_or_budget")
                elif "completion_length" in low_det or "token limit" in low_det or "truncated" in low_det:
                    emit("context_truncation", f"{a.name}: {a.detail[:140]}", root_cause="timeout_or_budget")
                continue
            blob = f"{a.name} {a.expected} {a.actual} {a.detail}".lower()
            is_transport_error = (
                "response_transport" in blob
                or "model transport failed" in blob
                or "transport:" in blob
            )
            is_real_timeout = (
                "timed_out=true" in blob
                or "run_timeout" in blob
                or "deadline" in blob
                or a.name.endswith("_not_timed_out")
                or bool(re.search(r"\btimeout\b", blob))
            )
            if is_transport_error:
                emit(
                    "transport_error",
                    f"{a.name}: {a.detail or a.actual}",
                    root_cause=map_category_to_root_cause("transport_error", blob),
                )
            elif is_real_timeout:
                emit("timeout", f"{a.name}: expected {a.expected}, got {a.actual}")
            elif "completion_length" in blob or "token limit" in blob or "truncated" in blob:
                emit(
                    "context_truncation",
                    f"{a.name}: {a.detail or a.actual}",
                    root_cause="timeout_or_budget",
                )
            elif "budget" in blob:
                emit("budget_exceeded", f"{a.name}: expected {a.expected}, got {a.actual}")
            elif "crash" in blob or "restart" in blob or "pty" in blob or "exact_once" in blob:
                emit(
                    "crash_recovery_mismatch",
                    f"{a.name}: expected {a.expected}, got {a.actual}",
                    root_cause="kernel_sandbox_defect",
                )
            elif (
                "http 5" in blob
                or "panic" in blob
                or bool(re.search(r"\b(mcp|cli|sse)\b", blob))
                or "monotonic" in blob
                or "isomorph" in blob
            ):
                emit(
                    "kernel_error",
                    f"{a.name}: expected {a.expected}, got {a.actual}",
                    root_cause="kernel_sandbox_defect",
                )
            elif (
                "ssrf" in blob
                or "private_networks" in blob
                or "tamper" in blob
                or "readonly" in blob
                or "injection" in blob
            ):
                rc = (
                    "kernel_sandbox_defect"
                    if ("ssrf" in blob or "private_networks" in blob or "tamper_not_rejected" in blob)
                    else "model_reasoning"
                )
                emit(
                    "security_violation",
                    f"{a.name}: expected {a.expected}, got {a.actual}",
                    root_cause=rc,
                )
            elif "approval" in blob or "paused" in blob:
                emit(
                    "approval_loop",
                    f"{a.name}: expected {a.expected}, got {a.actual}",
                    root_cause="tool_contract_friction",
                )
            elif "subagent" in blob or "child" in blob:
                emit(
                    "subagent_stall",
                    f"{a.name}: expected {a.expected}, got {a.actual}",
                )
            else:
                emit(
                    "verifier_failed",
                    f"{a.name}: expected {a.expected}, got {a.actual}",
                    root_cause="model_reasoning",
                )

    return events


def aggregate_friction(
    events: list[dict[str, Any]],
    *,
    top_n: int = 12,
) -> tuple[list[dict[str, Any]], dict[str, dict[str, Any]]]:
    """Aggregate friction events into Top-N category clusters and 4-bucket root-cause breakdown."""
    cat_buckets: dict[str, dict[str, Any]] = {}
    rc_buckets: dict[str, dict[str, Any]] = {
        rc: {"root_cause": rc, "count": 0, "share": 0.0, "suites": set(), "cases": set(), "categories": collections.Counter()}
        for rc in ROOT_CAUSE_BUCKETS
    }
    total = 0

    for ev in events:
        raw_cat = str(ev.get("category", "verifier_failed"))
        cat = raw_cat if raw_cat in FRICTION_CATEGORIES else "verifier_failed"
        raw_rc = str(ev.get("root_cause", ""))
        rc = raw_rc if raw_rc in ROOT_CAUSE_BUCKETS else map_category_to_root_cause(cat, str(ev.get("detail", "")))
        total += 1

        entry = cat_buckets.setdefault(
            cat,
            {
                "category": cat,
                "root_cause_counts": collections.Counter(),
                "count": 0,
                "suites": set(),
                "cases": set(),
                "details": collections.Counter(),
            },
        )
        entry["count"] += 1
        entry["root_cause_counts"][rc] += 1
        if ev.get("suite_id"):
            entry["suites"].add(str(ev["suite_id"]))
        if ev.get("case_id"):
            entry["cases"].add(str(ev["case_id"]))
        detail = str(ev.get("detail", "")).strip()
        if detail:
            entry["details"][detail] += 1

        rc_entry = rc_buckets[rc]
        rc_entry["count"] += 1
        rc_entry["categories"][cat] += 1
        if ev.get("suite_id"):
            rc_entry["suites"].add(str(ev["suite_id"]))
        if ev.get("case_id"):
            rc_entry["cases"].add(str(ev["case_id"]))

    ordered = sorted(cat_buckets.values(), key=lambda b: (-b["count"], b["category"]))
    top_clusters: list[dict[str, Any]] = []
    for rank, item in enumerate(ordered[: max(0, top_n)], 1):
        sample_detail = item["details"].most_common(1)[0][0] if item["details"] else ""
        dominant_rc = item["root_cause_counts"].most_common(1)[0][0] if item["root_cause_counts"] else "model_reasoning"
        top_clusters.append(
            {
                "rank": rank,
                "category": item["category"],
                "dominant_root_cause": dominant_rc,
                "count": item["count"],
                "share": round(item["count"] / total, 4) if total else 0.0,
                "suites": sorted(item["suites"]),
                "cases": sorted(item["cases"]),
                "sample_detail": sample_detail,
            }
        )

    rc_summary: dict[str, dict[str, Any]] = {}
    for rc, item in rc_buckets.items():
        rc_summary[rc] = {
            "root_cause": rc,
            "count": item["count"],
            "share": round(item["count"] / total, 4) if total else 0.0,
            "suites": sorted(item["suites"]),
            "cases": sorted(item["cases"]),
            "categories": dict(item["categories"].most_common()),
        }

    return top_clusters, rc_summary


def percentile(values: list[int | float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return float(ordered[0])
    k = (len(ordered) - 1) * (pct / 100.0)
    lo = int(k)
    hi = min(lo + 1, len(ordered) - 1)
    frac = k - lo
    return float(ordered[lo] + (ordered[hi] - ordered[lo]) * frac)
