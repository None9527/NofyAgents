"""Structured JSONL telemetry ingestor with malformed-line quarantine."""

from __future__ import annotations

import json


def ingest_jsonl(lines: list[str]) -> tuple[list[dict[str, object]], list[str]]:
    """Parse JSONL telemetry lines into (valid_records, quarantined_raw_lines).

    Each valid line is a JSON object containing:
    - `tenant`: non-empty string (stripped)
    - `ok`: boolean (must be bool, not int/str)
    - `latency_ms`: non-negative integer (not bool)

    Blank/whitespace-only lines are ignored (neither valid nor quarantined).
    Malformed JSON or objects missing/violating required fields must be appended
    verbatim (stripped) to `quarantined_raw_lines` instead of raising an exception.
    """
    valid: list[dict[str, object]] = []
    quarantined: list[str] = []
    for raw in lines:
        line = raw.strip()
        if not line:
            continue
        # BUG: crashes on invalid JSON instead of quarantining and fails to validate field types
        obj = json.loads(line)
        valid.append(
            {
                "tenant": str(obj.get("tenant", "")),
                "ok": bool(obj.get("ok", True)),
                "latency_ms": int(obj.get("latency_ms", 0)),
            }
        )
    return valid, quarantined
