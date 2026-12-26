"""Bind L7 scoring to actual Host tool events and independently read files."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import Any

from .context_quality import EXPORTS


def export_path(turn: int) -> str:
    return f"exports/turn-{turn:03d}.json"


def inspect_turn_exports(events: list[dict], workspace: Path, turn: int) -> dict:
    """Validate create-only tool commits against immutable observed bytes.

    The authoritative actor/id is the runtime scope + call ID, not a value
    supplied by the model. Any unmatched or extra write is a failed check.
    Untrusted event paths never select files for the verifier to read.
    """
    workspace = workspace.resolve()
    expected = export_path(turn)
    target = workspace / expected
    actual = None
    if target.is_file() and not target.is_symlink() and target.resolve().is_relative_to(workspace):
        actual = target.read_bytes()
    pending: dict[tuple[str, str], dict[str, Any]] = {}
    receipts, faults = [], []
    seen = set()
    for env in events:
        event = env.get("event") or {}
        run = (env.get("scope") or {}).get("run_id")
        kind = event.get("type")
        if kind == "tool_started":
            call = event.get("call") or {}
            if call.get("name") != "write_file":
                continue
            identifier = (run, call.get("id"))
            if not all(isinstance(x, str) and x for x in identifier) or identifier in seen:
                faults.append("invalid_or_duplicate_write_start")
                continue
            seen.add(identifier)
            args = call.get("arguments")
            if not isinstance(args, dict):
                faults.append("invalid_write_arguments")
                continue
            pending[identifier] = args
        elif kind == "tool_completed":
            identifier = (run, event.get("call_id"))
            args = pending.pop(identifier, None)
            if args is None:
                if (event.get("result") or {}).get("tool_id") == "write_file":
                    faults.append("unmatched_write_completion")
                continue
            if event.get("is_error") is not False:
                faults.append("failed_write")
                continue
            value = (event.get("result") or {}).get("value") or {}
            if value.get("ok") is not True:
                faults.append("unconfirmed_write")
                continue
            result = value.get("result") or {}
            if (turn not in EXPORTS or args.get("path") != expected
                    or result.get("path") != expected or args.get("expected_sha256") is not None
                    or result.get("previous_sha256") is not None or result.get("changed") is not True):
                faults.append("unexpected_or_replacement_write")
                continue
            content = args.get("content")
            if (not isinstance(content, str) or actual is None
                    or actual != content.encode("utf-8")
                    or result.get("size") != len(actual)
                    or result.get("sha256") != hashlib.sha256(actual).hexdigest()):
                faults.append("write_bytes_or_hash_mismatch")
                continue
            try:
                parsed = json.loads(actual)
            except (ValueError, UnicodeError):
                parsed = {}
            if not isinstance(parsed, dict):
                parsed = {}
            receipts.append({
                "operation": "export", "turn": turn, "committed": True,
                "effect_id": identifier[0] + ":" + identifier[1],
                "join_fields": parsed.get("join_fields") if isinstance(parsed.get("join_fields"), list) else [],
                "rows": parsed.get("rows") if isinstance(parsed.get("rows"), list) else [],
                "evidence_id": parsed.get("evidence_id"), "sha256": result["sha256"],
            })
    if pending:
        faults.append("unsettled_write")
    if actual is not None and not receipts:
        faults.append("file_without_verified_commit")
    if turn in EXPORTS and len(receipts) != 1:
        faults.append("expected_exactly_one_export")
    return {"receipts": receipts, "faults": faults}
