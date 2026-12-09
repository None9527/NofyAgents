"""Structured telemetry line tokenizer."""

from __future__ import annotations


def parse_events(lines: list[str]) -> list[dict[str, object]]:
    """Parse `service|level|latency_ms|message` lines (needs colon-safe and blank-line handling)."""
    events: list[dict[str, object]] = []
    for raw in lines:
        line = raw.strip()
        if not line:
            continue
        # BUG: splits on ':' instead of '|' and drops normalized level
        parts = line.split(":")
        if len(parts) < 4:
            continue
        events.append(
            {
                "service": parts[0].strip(),
                "level": parts[1].strip(),
                "latency_ms": int(parts[2].strip()),
                "message": parts[3].strip(),
            }
        )
    return events
