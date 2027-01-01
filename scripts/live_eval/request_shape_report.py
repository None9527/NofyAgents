"""Read-only physical wire context accounting; never equate repetition with waste."""
from __future__ import annotations

import argparse
import collections
import contextlib
import json
from pathlib import Path
import sqlite3

from .physical_call_receipts import measured_physical_calls


def usage_categories(result):
    """Categorize only confirmed receipts; missing cache fields remain unknown."""
    stats = result["stats"]
    if not (result["checks"]["confirmed_usage"] and result["checks"]["ledger"]
            and result["checks"]["settled_gateway"]):
        raise ValueError("unreconciled usage")
    totals = collections.Counter()
    for envelope in result["events"]:
        event = envelope.get("event", {})
        if event.get("type") != "model_usage":
            continue
        provider = event.get("info", {}).get("provider", {}) or {}
        input_tokens, output_tokens = event["input_tokens"], event["output_tokens"]
        if type(input_tokens) is not int or type(output_tokens) is not int or min(input_tokens, output_tokens) < 0:
            raise ValueError("invalid usage receipt")
        totals["input"] += input_tokens
        totals["output"] += output_tokens
        totals["usage_events"] += 1
        if provider.get("purpose") == "context_compaction":
            totals["maintenance_usage_events"] += 1
            totals["maintenance_tokens"] += input_tokens + output_tokens
        cache = (provider.get("native") or {}).get("usage") or {}
        cached_tokens = (cache.get("prompt_tokens_details") or {}).get("cached_tokens")
        if type(cached_tokens) is int and 0 <= cached_tokens <= input_tokens:
            totals["cache_observations"] += 1
            totals["reported_cached"] += cached_tokens
            totals["reported_uncached"] += input_tokens - cached_tokens
        else:
            totals["cache_unknown_input"] += input_tokens
    if (totals["input"], totals["output"]) != (stats["confirmed_input_tokens"], stats["confirmed_output_tokens"]):
        raise ValueError("event usage and confirmed ledger differ")
    before, after = result["gateway_before"], result["gateway_after"]
    totals["physical_calls"] = after["admitted_attempts"] - before["admitted_attempts"]
    if totals["physical_calls"] != stats["ledger_used"]["model_calls"]:
        raise ValueError("physical dispatch does not match native task authority")
    return totals


def compare(current, prior):
    """Multiset equality plus ordered prefix, independent of duplicate IDs."""
    counts = collections.Counter(x["id"] for x in prior)
    repeated = 0
    for item in current:
        identity = item["id"]
        if counts[identity]:
            repeated += item["bytes"]
            counts[identity] -= 1
    prefix = 0
    for a, b in zip(current, prior):
        if a["id"] != b["id"]:
            break
        prefix += a["bytes"]
    return {"repeat_bytes": repeated, "new_bytes": sum(x["bytes"] for x in current) - repeated,
            "stable_prefix_bytes": prefix}


def report(directory: Path):
    db_path = directory / "authority/dispatch.sqlite3"
    with contextlib.closing(sqlite3.connect(db_path.resolve().as_uri()+"?mode=ro", uri=True)) as db:
        rows = db.execute("""
            SELECT a.id,a.status,a.input_tokens,a.output_tokens,a.admitted,a.finished,s.shape
            FROM attempt a LEFT JOIN request_shape_v1 s ON a.id=s.attempt_id ORDER BY a.id
        """).fetchall()
    by_attempt = {x[0]: x for x in rows}
    turns = sorted((json.loads(p.read_text()) for p in directory.glob("*.result.json")),
                   key=lambda r: r["gateway_before"]["admitted_attempts"])
    covered = set()
    previous = {}
    out = []
    for turn in turns:
        lo = turn["gateway_before"]["admitted_attempts"]
        hi = turn["gateway_after"]["admitted_attempts"]
        session = turn["session_id"]
        if hi-lo != measured_physical_calls(turn["stats"]):
            raise ValueError("unreconciled physical count")
        if not all(turn["checks"].get(k) for k in ("ledger", "physical_dispatch", "confirmed_usage", "settled_gateway")):
            raise ValueError("unreconciled turn")
        independent = directory / (turn["case"]+".independent.json")
        quality = json.loads(independent.read_text()).get("passed") if independent.is_file() else None
        totals = collections.Counter()
        try:
            event_usage = dict(usage_categories(turn))
        except (KeyError, TypeError, ValueError):
            event_usage = None
        # Purpose is not in the provider wire. Link exact unique token pairs
        # only; aggregated/ambiguous or missing native events stay unknown.
        event_pairs = collections.defaultdict(list)
        projections = collections.Counter()
        for envelope in turn.get("events", []):
            event = envelope.get("event") or {}
            kind = event.get("type")
            provider = (event.get("info") or {}).get("provider") or {}
            if kind == "model_usage":
                pair = (event.get("input_tokens"), event.get("output_tokens"))
                event_pairs[pair].append(provider.get("purpose") or "model_usage_unlabelled")
            if kind == "context_projection" or (kind == "model_usage" and provider.get("purpose") == "context_compaction"):
                diagnostic = event.get("diagnostic") if kind == "context_projection" else provider.get("diagnostic")
                diagnostic = diagnostic or {}
                projections["observed_events"] += 1
                if diagnostic.get("retained_original") is True:
                    projections["retained_original"] += 1
                elif diagnostic.get("deterministic_projection") is True and diagnostic.get("native_epoch_applied") is True:
                    projections["applied_deterministic_native_epoch"] += 1
                else:
                    # The event alone is not proof of semantic success.
                    projections["other_projection_event"] += 1
        physical_pairs = collections.Counter((by_attempt[i][2],by_attempt[i][3]) for i in range(lo+1,hi+1))
        request_rows = []
        for i in range(lo+1, hi+1):
            if i in covered:
                raise ValueError("overlapping physical intervals")
            covered.add(i)
            _, status, tokens_in, tokens_out, admitted, finished, evidence = by_attempt[i]
            if status not in ("completed", "rejected") or evidence is None or finished is None:
                raise ValueError("missing terminal provider shape")
            shape = json.loads(evidence)
            messages, tools = shape["messages"], shape["tools"]
            roles, kinds = collections.Counter(), collections.Counter()
            for m in messages:
                roles[m["role"]] += m["bytes"]
                for part in m["parts"]:
                    kinds[part["kind"]] += part["bytes"]
            schema_bytes = sum(x["bytes"] for x in tools)
            if sum(roles.values()) + schema_bytes + shape["container_and_settings_bytes"] != shape["canonical_bytes"]:
                raise ValueError("component size reconciliation failed")
            last = previous.get(session)
            same_epoch = last is not None and last.get("identity_epoch") == shape.get("identity_epoch")
            pair = (tokens_in,tokens_out)
            purpose = event_pairs[pair][0] if event_usage is not None and len(event_pairs[pair]) == 1 and physical_pairs[pair] == 1 else None
            response = shape.get("response") or {}
            cached = response.get("cached_input_tokens")
            if cached is not None and (type(cached) is not int or tokens_in is None or not 0 <= cached <= tokens_in):
                raise ValueError("invalid reported cached input")
            data = {"id": i, "terminal":status, "input_tokens":tokens_in, "output_tokens":tokens_out,
                    "wire_bytes":shape["wire_bytes"], "canonical_bytes":shape["canonical_bytes"],
                    "message_count":len(messages), "message_bytes_by_role":dict(roles),
                    "content_part_bytes_by_kind":dict(kinds), "tool_count":len(tools),
                    "tool_schema_bytes":schema_bytes, "container_and_settings_bytes":shape["container_and_settings_bytes"],
                    "first_session_request":last is None, "native_usage_purpose":purpose,
                    "same_observation_epoch": same_epoch if last and shape.get("identity_epoch") is not None else None,
                    "messages_vs_previous":compare(messages,last["messages"] if same_epoch else []),
                    "tools_vs_previous":compare(tools,last["tools"] if same_epoch else []),
                    "tool_schema_sizes_bytes":sorted((x["bytes"] for x in tools),reverse=True),
                    "gateway_wall_ms": round((finished-admitted)*1000, 3),
                    "provider_response": response or None}
            previous[session] = shape
            if tokens_in is not None:
                totals["input_tokens"] += tokens_in
                totals["output_tokens"] += tokens_out
                if cached is None:
                    totals["cache_unknown_input_tokens"] += tokens_in
                else:
                    totals["reported_cached_input_tokens"] += cached
                    totals["reported_uncached_input_tokens"] += tokens_in-cached
            for name in ("wire_bytes","canonical_bytes","tool_schema_bytes"):
                totals[name] += data[name]
            for name in ("messages","tools"):
                totals[name+"_repeat_bytes"] += data[name+"_vs_previous"]["repeat_bytes"]
            request_rows.append(data)
        if (totals["input_tokens"], totals["output_tokens"]) != (
                turn["stats"]["confirmed_input_tokens"],turn["stats"]["confirmed_output_tokens"]):
            raise ValueError("physical provider usage does not match task ledger")
        out.append({"case":turn["case"],"independent_goal_passed": quality,
                    "terminal":turn["checks"].get("terminal"), "wall_ms":turn["wall_ms"],
                    "physical_requests": hi-lo, "tool_calls":turn["stats"].get("tool_calls"),
                    "human_gates":turn["stats"].get("human_gate_events"),
                    "compaction_usage_events":turn["stats"].get("compaction_events"),
                    "projection_evidence":dict(projections),
                    "totals":dict(totals),"native_event_usage":event_usage,"requests":request_rows})
    return {"protocol":"nofy.context-wire-audit/v1", "turns":out,
            "uncovered_attempts":sorted(set(by_attempt)-covered),
            "notes":["Component sizes are canonical JSON bytes, not token attribution.",
                     "Part bytes are a nested view, not additive to message role bytes.",
                     "Repeated exact content is not a measure of semantic redundancy or provider cache.",
                     "First data is an SSE transport milestone, not pure model TTFT.",
                     "Missing reported cache remains unknown. First session request does not imply an uncached provider.",
                     "Older shape rows without an identity epoch can only be compared within an uninterrupted gateway process."]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    print(json.dumps(report(parser.parse_args().directory), indent=2))
