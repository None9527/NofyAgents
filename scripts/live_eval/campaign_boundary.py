"""Operator report classification. No quality conclusion from a held case."""
from __future__ import annotations

import re


def continuation_blocks(evaluations, gates):
    """Return typed authoritative incomplete-boundary evidence, not prose."""
    blocks = []
    for row in evaluations:
        block = row.get("case_continuation_block")
        if isinstance(block, dict) and block:
            blocks.append({"eval_id": row.get("eval_id"), "block": block})
    for gate in gates:
        block = (gate.get("guard_diagnosis") or {}).get("case_continuation_block")
        if isinstance(block, dict) and block:
            blocks.append({"gate_id": gate.get("gate_id"), "block": block})
    return blocks


def completed_quality_campaign(evaluations, gates):
    """All observed trials have quality verdicts; missing evidence retains.

    This is an operator trial boundary, not an external settlement claim.
    A gate with missing/error/aborted diagnosis is not a measured guard
    rejection. A successful builder alone says nothing about these receipts.
    """
    if not evaluations or continuation_blocks(evaluations, gates):
        return False
    if any(row.get("verdict") not in ("passed", "rejected") for row in evaluations):
        return False
    return all(
        gate.get("state") in ("accepted", "rejected", "rolled_back")
        and (gate.get("guard_diagnosis") or {}).get("verdict") in ("passed", "rejected")
        for gate in gates
    )


def sealed_pair_complete(diagnosis, timed_out, archives, expected_ids):
    """A new paired replay has its own closure, independent of optimizer gate."""
    if timed_out or not isinstance(diagnosis, dict) or diagnosis.get("verdict") not in ("passed", "rejected"):
        return False
    if diagnosis.get("case_continuation_block") or set(archives) != {"baseline", "candidate"}:
        return False
    expected = set(expected_ids)
    return bool(expected) and all(
        set(rows) == expected and all(
            isinstance(row, dict) and type(row.get("passed")) is bool
            and row.get("case_evidence_digest") and row.get("run_id")
            for row in rows.values()
        ) for rows in archives.values()
    )


def admitted_receipts_complete(events):
    """A missing/failed submission receipt may hide an admitted operation.

    This conservative cleanup check follows root event call IDs, not text or
    guesses about what a failed request did. Explicit retries with both
    original and terminal successes can be separate call IDs.
    """
    fields = {
        "nofy_eval_run": ("eval_id", r"rsi-[0-9a-f]{64}-[0-9]+"),
        "nofy_gate_promote": ("gate_id", r"rsi-gate-[0-9a-f]{64}-[0-9]+"),
    }
    pending = {}
    completed = 0
    for envelope in events:
        event = envelope.get("event") or {}
        run = (envelope.get("scope") or {}).get("run_id")
        kind = event.get("type")
        if kind in ("tool_started", "tool_resumed"):
            call = event.get("call") or {}
            tool = call.get("name")
            if tool not in fields:
                continue
            call_id = call.get("id")
            if not isinstance(run, str) or not isinstance(call_id, str):
                return False
            key = (run, call_id)
            if key in pending and (kind != "tool_resumed" or pending[key] != tool):
                return False
            pending[key] = tool
        elif kind == "tool_completed":
            result = event.get("result") or {}
            key = (run, event.get("call_id"))
            tool = pending.pop(key, None)
            if tool is None:
                if result.get("tool_id") in fields:
                    return False
                continue
            field, pattern = fields[tool]
            value = result.get("value") or {}
            receipt = value.get(field) if isinstance(value, dict) else None
            if (event.get("is_error") is not False or result.get("tool_id") != tool
                    or not isinstance(receipt, str) or not re.fullmatch(pattern, receipt)):
                return False
            completed += 1
    return not pending and completed > 0
