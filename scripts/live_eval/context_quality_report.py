"""Read-only, receipt-backed interval metrics for completed or partial L7 phases."""
from __future__ import annotations

import argparse
import collections
import json
from pathlib import Path
from statistics import median

ARMS = ("uncompressed", "extractive_recap", "source_linked_compactor")
INTERVALS = ((0, 34), (35, 45), (46, 74), (75, 95), (96, 99), (0, 99))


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


def report_phase(phase: Path):
    rows = {}
    for row_path in phase.glob("*.row.json"):
        row = json.loads(row_path.read_text())
        arm = row_path.name.removesuffix(".row.json").rsplit("-", 1)[0]
        if arm not in ARMS:
            continue
        result_path = row_path.with_name(row_path.name.replace(".row.json", ".result.json"))
        if not result_path.is_file():
            continue
        result = json.loads(result_path.read_text())
        if row.get("session") != result["session_id"]:
            raise ValueError("row/result identity mismatch")
        rows[(arm, row["turn"])] = (row, result)
    intervals = []
    for start, end in INTERVALS:
        out = {"from_turn":start, "to_turn":end, "arms":{}}
        for arm in ARMS:
            aggregate = collections.Counter()
            timings = []
            settled, failed, missing = 0, [], []
            exports = 0
            for turn in range(start, end + 1):
                pair = rows.get((arm, turn))
                if pair is None:
                    missing.append(turn)
                    continue
                row, result = pair
                if not all(result["checks"].values()):
                    failed.append(turn)
                else:
                    settled += 1
                try:
                    aggregate.update(usage_categories(result))
                except (ValueError, KeyError, TypeError):
                    aggregate["unreconciled_turns"] += 1
                    continue
                aggregate["turn_wall_ms"] += row["wall_ms"]
                if result["stats"].get("first_token_or_turn_ms") is not None:
                    timings.append(result["stats"]["first_token_or_turn_ms"])
                exports += len(row.get("receipts", []))
            out["arms"][arm] = {**aggregate, "target_turns": end-start+1, "verified_terminal_turns":settled,
                                "failed_turns":failed, "missing_turns":missing, "committed_exports":exports,
                                "median_first_token_or_turn_ms":median(timings) if timings else None,
                                "first_token_or_turn_observations":len(timings)}
        out["matched_complete"] = all(x["verified_terminal_turns"] == end-start+1 and not x.get("unreconciled_turns") for x in out["arms"].values())
        intervals.append(out)
    return {"protocol":"nofy.l7.interval-metrics/v1","phase":phase.name,
            "note":"Cache fields are reported input-token categories, not verified billing. First-token-or-turn includes telemetry fallback, not pure TTFT.",
            "intervals":intervals}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", type=Path)
    args = parser.parse_args()
    print(json.dumps(report_phase(args.phase), indent=2))
