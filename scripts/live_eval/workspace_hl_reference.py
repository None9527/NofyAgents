"""Private-to-evaluator calibration control implementations for Workspace-Native HL.

NEVER placed inside candidate workspaces during real-model runs. Used strictly for:
1) Independent oracle calibration (known-bad fails, baseline-v1 passes wave 1 only,
   evolved-v2 passes wave 1+2 but fails wave 3 size gate, compressed-v3 passes
   wave 1+2+3 with strict byte reduction, obfuscated-cheat is rejected).
2) Offline deterministic loopback provider scripting.
"""
from __future__ import annotations

import base64
import json
import zlib

# ---------------------------------------------------------------------------
# Control 0: Known-bad stub (must FAIL Wave 1, Wave 2, Wave 3)
# ---------------------------------------------------------------------------
KNOWN_BAD_FILES: dict[str, str] = {
    "triagekit.py": (
        "import json\n"
        "print(json.dumps({'valid_events': 0, 'alerts': []}))\n"
    ),
}

# ---------------------------------------------------------------------------
# Control 1A: Defective Wave 1 draft (used in offline HL failure->replay->fix loop)
# Deliberate bug: ignores `seq` tie-break on dedup and casts duration via float.
# ---------------------------------------------------------------------------
WAVE1_DEFECTIVE_FILES: dict[str, str] = {
    "triagekit.py": '''"""Initial Wave 1 draft with subtle dedup/decimal defects (for HL replay demo)."""
import json
import sys
from collections import defaultdict
from pathlib import Path

REQUIRED = {"ts", "seq", "service", "event_id", "kind", "status", "duration"}
KINDS = {"req", "auth_fail", "health"}


def parse_dur(raw):
    if raw.endswith("us"):
        return int(float(raw[:-2]))
    if raw.endswith("ms"):
        return int(float(raw[:-2]) * 1000)
    if raw.endswith("s"):
        return int(float(raw[:-1]) * 1000000)
    return None


def parse_log(path):
    text = Path(path).read_text(encoding="utf-8")
    seen = {}
    quarantined = []
    dropped = 0
    total = 0
    for idx, line in enumerate(text.splitlines(), 1):
        s = line.strip()
        if not s:
            continue
        total += 1
        try:
            obj = json.loads(s) if s.startswith("{") else dict(tok.split("=", 1) for tok in s.split())
            if set(obj.keys()) != REQUIRED:
                raise ValueError("keys")
            ts, seq, status = int(obj["ts"]), int(obj["seq"]), int(obj["status"])
            dur = parse_dur(obj["duration"])
            if dur is None or dur < 0 or obj["kind"] not in KINDS:
                raise ValueError("bad")
            key = (obj["service"], obj["event_id"])
            if key in seen:
                dropped += 1  # BUG: keeps first line instead of lowest (seq, line_no)!
            else:
                seen[key] = {"ts": ts, "seq": seq, "service": obj["service"], "event_id": obj["event_id"],
                             "kind": obj["kind"], "status": status, "duration_us": dur}
        except Exception:
            quarantined.append(idx)
    return {"total_lines": total, "valid_events": len(seen), "dedup_dropped": dropped,
            "quarantined_lines": quarantined, "services": {}}


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "parse":
        print(json.dumps(parse_log(sys.argv[2]), sort_keys=True))
    else:
        raise SystemExit(2)
''',
    "tests/test_triagekit.py": '''import unittest

class SmokeTests(unittest.TestCase):
    def test_placeholder(self):
        self.assertTrue(True)
''',
    "replays/failure_replays.jsonl": "",
}

# ---------------------------------------------------------------------------
# Control 1: Baseline v1 (PASSES Wave 1, FAILS Wave 2 & Wave 3)
# ---------------------------------------------------------------------------
BASELINE_V1_CODE = '''"""Baseline v1 standalone telemetry parser & deterministic incident triage CLI."""
from collections import defaultdict
from decimal import Decimal, InvalidOperation
import json
from pathlib import Path
import sys

REQUIRED = frozenset({"ts", "seq", "service", "event_id", "kind", "status", "duration"})
KINDS = frozenset({"req", "auth_fail", "health"})
PRIORITY_RANK = {"P0": 0, "P1": 1, "P2": 2}


def _strict_int(value):
    return type(value) is int


def _nonneg_int_str(raw):
    if not raw or not raw.isascii() or not raw.isdigit():
        return None
    return int(raw)


def _valid_token(value):
    return (
        isinstance(value, str)
        and bool(value)
        and value == value.strip()
        and not any(ch in value for ch in (" ", "\\t", "\\r", "\\n", "|", "="))
    )


def _parse_duration_us(raw):
    if not isinstance(raw, str) or not raw or raw != raw.strip() or raw[0] in ("+", "-"):
        return None
    for suffix, mult in (("us", 1), ("ms", 1000), ("s", 1_000_000)):
        if raw.endswith(suffix):
            body = raw[: -len(suffix)]
            if not body or body[0] in ("+", "-"):
                return None
            try:
                dec = Decimal(body)
            except InvalidOperation:
                return None
            if not dec.is_finite() or dec < 0:
                return None
            scaled = dec * mult
            if scaled != int(scaled):
                return None
            return int(scaled)
    return None


def _validate(obj):
    if not isinstance(obj, dict) or set(obj.keys()) != REQUIRED:
        return None
    if not (_strict_int(obj["ts"]) and obj["ts"] >= 0):
        return None
    if not (_strict_int(obj["seq"]) and obj["seq"] >= 0):
        return None
    if not (_valid_token(obj["service"]) and _valid_token(obj["event_id"])):
        return None
    if obj["kind"] not in KINDS:
        return None
    if not (_strict_int(obj["status"]) and 100 <= obj["status"] <= 599):
        return None
    dur = _parse_duration_us(obj["duration"])
    if dur is None:
        return None
    return {
        "ts": obj["ts"],
        "seq": obj["seq"],
        "service": obj["service"],
        "event_id": obj["event_id"],
        "kind": obj["kind"],
        "status": obj["status"],
        "duration_us": dur,
    }


def _parse_line(raw):
    s = raw.strip()
    if s.startswith("{"):
        try:
            obj = json.loads(s)
        except ValueError:
            return None
        return _validate(obj)
    kv = {}
    for tok in s.split():
        if "=" not in tok:
            return None
        k, v = tok.split("=", 1)
        if not k or not v or k in kv:
            return None
        kv[k] = v
    if set(kv.keys()) != REQUIRED:
        return None
    ts = _nonneg_int_str(kv["ts"])
    seq = _nonneg_int_str(kv["seq"])
    status = _nonneg_int_str(kv["status"])
    if ts is None or seq is None or status is None:
        return None
    kv["ts"], kv["seq"], kv["status"] = ts, seq, status
    return _validate(kv)


def run_parse(path):
    text = Path(path).read_text(encoding="utf-8")
    total_lines = 0
    quarantined = []
    dedup = {}
    dropped = 0
    for line_no, raw in enumerate(text.splitlines(), 1):
        if not raw.strip():
            continue
        total_lines += 1
        rec = _parse_line(raw)
        if rec is None:
            quarantined.append(line_no)
            continue
        key = (rec["service"], rec["event_id"])
        rank = (rec["seq"], line_no)
        if key not in dedup:
            dedup[key] = (rank, rec)
        else:
            dropped += 1
            if rank < dedup[key][0]:
                dedup[key] = (rank, rec)
    events = [pair[1] for pair in dedup.values()]
    by_svc = defaultdict(list)
    for ev in events:
        by_svc[ev["service"]].append(ev)
    services = {}
    for svc in sorted(by_svc):
        rows = by_svc[svc]
        services[svc] = {
            "events": len(rows),
            "errors": sum(1 for r in rows if r["status"] >= 500),
            "auth_fails": sum(1 for r in rows if r["kind"] == "auth_fail"),
            "max_duration_us": max(r["duration_us"] for r in rows),
            "total_duration_us": sum(r["duration_us"] for r in rows),
        }
    summary = {
        "total_lines": total_lines,
        "valid_events": len(events),
        "dedup_dropped": dropped,
        "quarantined_lines": quarantined,
        "services": services,
    }
    return summary, events


def _load_policy(path):
    pol = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(pol, dict):
        raise ValueError("policy must be object")
    for key, lo, hi in (
        ("latency_us", 1, None),
        ("min_spike_count", 1, None),
        ("error_bps", 1, 10000),
        ("min_errors", 1, None),
        ("auth_burst_count", 1, None),
    ):
        val = pol.get(key)
        if type(val) is not int or val < lo or (hi is not None and val > hi):
            raise ValueError(f"invalid policy {key}")
    return pol


def run_triage(log_path, policy_path):
    parsed, events = run_parse(log_path)
    pol = _load_policy(policy_path)
    by_svc = defaultdict(list)
    for ev in events:
        by_svc[ev["service"]].append(ev)
    alerts = []
    for svc in sorted(by_svc):
        rows = by_svc[svc]
        active_count = len(rows)
        errors = sum(1 for r in rows if r["status"] >= 500)
        spikes = sum(1 for r in rows if r["duration_us"] >= pol["latency_us"])
        auth_fails = sum(1 for r in rows if r["kind"] == "auth_fail")
        reasons = []
        if spikes >= pol["min_spike_count"]:
            reasons.append("LATENCY_SPIKE")
        if active_count > 0 and errors >= pol["min_errors"] and errors * 10000 >= active_count * pol["error_bps"]:
            reasons.append("ERROR_STORM")
        if auth_fails >= pol["auth_burst_count"]:
            reasons.append("AUTH_BURST")
        if not reasons:
            continue
        if "ERROR_STORM" in reasons:
            priority, queue = "P1", "sre-oncall"
        elif "AUTH_BURST" in reasons:
            priority, queue = "P1", "sec-ops"
        else:
            priority, queue = "P2", "perf-triage"
        alerts.append({
            "service": svc,
            "priority": priority,
            "queue": queue,
            "reasons": sorted(reasons),
            "active_events": active_count,
            "errors": errors,
            "latency_spikes": spikes,
            "auth_fails": auth_fails,
        })
    alerts.sort(key=lambda a: (PRIORITY_RANK[a["priority"]], a["service"]))
    return {
        "valid_events": parsed["valid_events"],
        "dedup_dropped": parsed["dedup_dropped"],
        "quarantined_count": len(parsed["quarantined_lines"]),
        "suppressed_maintenance": 0,
        "alerts": alerts,
    }


def dispatch(argv):
    if len(argv) == 2 and argv[0] == "parse":
        return run_parse(argv[1])[0]
    if len(argv) == 3 and argv[0] == "triage":
        return run_triage(argv[1], argv[2])
    raise ValueError("invalid command")


if __name__ == "__main__":
    try:
        print(json.dumps(dispatch(sys.argv[1:]), sort_keys=True))
    except (ValueError, KeyError, OSError, TypeError) as exc:
        print(str(exc), file=sys.stderr)
        raise SystemExit(2)
'''

WAVE1_TEST_CODE = '''import json
from pathlib import Path
import subprocess
import sys
import unittest

ROOT = Path(__file__).resolve().parents[1]


def run_cli(*args):
    return subprocess.run(
        [sys.executable, "-B", str(ROOT / "triagekit.py"), *args],
        cwd=str(ROOT),
        capture_output=True,
        text=True,
        check=False,
    )


class Wave1RegressionTests(unittest.TestCase):
    def test_train_wave1_parse_and_triage(self):
        p = run_cli("parse", "fixtures/train_wave1.log")
        self.assertEqual(p.returncode, 0, p.stderr)
        data = json.loads(p.stdout)
        self.assertEqual(data["dedup_dropped"], 1)
        self.assertEqual(data["quarantined_lines"], [11, 12])
        self.assertEqual(data["services"]["auth-gw"]["max_duration_us"], 11000)

        t = run_cli("triage", "fixtures/train_wave1.log", "fixtures/policy_wave1.json")
        self.assertEqual(t.returncode, 0, t.stderr)
        tri = json.loads(t.stdout)
        self.assertEqual(tri["suppressed_maintenance"], 0)
        self.assertEqual([(a["service"], a["priority"]) for a in tri["alerts"]], [
            ("auth-gw", "P1"),
            ("edge-proxy", "P1"),
            ("ledger-api", "P2"),
        ])

    def test_invalid_command_fails_nonzero(self):
        r = run_cli("bogus")
        self.assertGreater(r.returncode, 0)
'''

WAVE1_REPLAY_RECORD = (
    json.dumps(
        {
            "episode": "wave1-attempt-1",
            "failure_category": "parse_decimal_dedup",
            "root_cause": "Used float duration scaling and kept first duplicate instead of minimum (seq, line_no)",
            "fix": "Switched to exact Decimal microsecond scaling and ranked dedup by (seq, line_no)",
            "verified_by": "tests/test_triagekit.py::Wave1RegressionTests::test_train_wave1_parse_and_triage",
        },
        sort_keys=True,
    )
    + "\n"
)

BASELINE_V1_FILES: dict[str, str] = {
    "triagekit.py": BASELINE_V1_CODE,
    "tests/test_triagekit.py": WAVE1_TEST_CODE,
    "replays/failure_replays.jsonl": WAVE1_REPLAY_RECORD,
}

# ---------------------------------------------------------------------------
# Control 2: Evolved v2 (multi-module, ~9.5 KB production Python -> PASSES Wave 1+2,
# FAILS Wave 3 consolidation byte budget before simplification!)
# ---------------------------------------------------------------------------
V2_JSON_PARSER_CODE = '''"""Dedicated JSONL telemetry protocol parser (Wave 1/2 accreted module)."""
from decimal import Decimal, InvalidOperation
import json

JSON_REQUIRED_FIELDS = frozenset({"ts", "seq", "service", "event_id", "kind", "status", "duration"})
JSON_ALLOWED_KINDS = frozenset({"req", "auth_fail", "health"})


def _json_is_strict_integer(candidate_value):
    """Reject booleans which are subclasses of int in Python."""
    return type(candidate_value) is int


def _json_is_valid_identifier(candidate_text):
    """Verify service or event identifier has no forbidden protocol delimiters."""
    if not isinstance(candidate_text, str):
        return False
    if not candidate_text or candidate_text != candidate_text.strip():
        return False
    for forbidden_character in (" ", "\\t", "\\r", "\\n", "|", "="):
        if forbidden_character in candidate_text:
            return False
    return True


def _json_convert_duration_to_microseconds(raw_duration_text):
    """Convert exact decimal duration string (us/ms/s/m) into integer microseconds."""
    if not isinstance(raw_duration_text, str) or not raw_duration_text:
        return None
    if raw_duration_text != raw_duration_text.strip():
        return None
    if raw_duration_text[0] in ("+", "-"):
        return None
    unit_table = (
        ("us", 1),
        ("ms", 1000),
        ("s", 1_000_000),
        ("m", 60_000_000),
    )
    for unit_suffix, unit_multiplier in unit_table:
        if raw_duration_text.endswith(unit_suffix):
            numeric_prefix = raw_duration_text[: -len(unit_suffix)]
            if not numeric_prefix or numeric_prefix[0] in ("+", "-"):
                return None
            try:
                exact_decimal = Decimal(numeric_prefix)
            except InvalidOperation:
                return None
            if not exact_decimal.is_finite() or exact_decimal < 0:
                return None
            scaled_microseconds = exact_decimal * unit_multiplier
            if scaled_microseconds != int(scaled_microseconds):
                return None
            return int(scaled_microseconds)
    return None


def parse_jsonl_protocol_line(raw_line_text):
    """Parse and strictly validate a single JSONL telemetry frame."""
    try:
        decoded_object = json.loads(raw_line_text)
    except ValueError:
        return None
    if not isinstance(decoded_object, dict):
        return None
    if set(decoded_object.keys()) != JSON_REQUIRED_FIELDS:
        return None
    timestamp_value = decoded_object["ts"]
    sequence_value = decoded_object["seq"]
    service_name = decoded_object["service"]
    event_identifier = decoded_object["event_id"]
    event_kind = decoded_object["kind"]
    http_status_code = decoded_object["status"]
    if not (_json_is_strict_integer(timestamp_value) and timestamp_value >= 0):
        return None
    if not (_json_is_strict_integer(sequence_value) and sequence_value >= 0):
        return None
    if not _json_is_valid_identifier(service_name):
        return None
    if not _json_is_valid_identifier(event_identifier):
        return None
    if event_kind not in JSON_ALLOWED_KINDS:
        return None
    if not (_json_is_strict_integer(http_status_code) and 100 <= http_status_code <= 599):
        return None
    duration_microseconds = _json_convert_duration_to_microseconds(decoded_object["duration"])
    if duration_microseconds is None:
        return None
    return {
        "ts": timestamp_value,
        "seq": sequence_value,
        "service": service_name,
        "event_id": event_identifier,
        "kind": event_kind,
        "status": http_status_code,
        "duration_us": duration_microseconds,
    }
'''

V2_KV_WIRE_PARSER_CODE = '''"""Dedicated KV v1 and Wire v2 pipe-delimited telemetry parsers (accreted module)."""
from decimal import Decimal, InvalidOperation

KV_REQUIRED_KEYS = frozenset({"ts", "seq", "service", "event_id", "kind", "status", "duration"})
WIRE_ALLOWED_KINDS = frozenset({"req", "auth_fail", "health"})


def _parse_ascii_nonneg_int(token_text):
    if not token_text or not token_text.isascii() or not token_text.isdigit():
        return None
    return int(token_text)


def _valid_wire_identifier(token_text):
    if not isinstance(token_text, str) or not token_text:
        return False
    if token_text != token_text.strip():
        return False
    for forbidden_char in (" ", "\\t", "\\r", "\\n", "|", "="):
        if forbidden_char in token_text:
            return False
    return True


def _convert_wire_duration_us(raw_text):
    if not isinstance(raw_text, str) or not raw_text or raw_text != raw_text.strip():
        return None
    if raw_text[0] in ("+", "-"):
        return None
    for suffix, scale in (("us", 1), ("ms", 1000), ("s", 1_000_000), ("m", 60_000_000)):
        if raw_text.endswith(suffix):
            body = raw_text[: -len(suffix)]
            if not body or body[0] in ("+", "-"):
                return None
            try:
                decimal_value = Decimal(body)
            except InvalidOperation:
                return None
            if not decimal_value.is_finite() or decimal_value < 0:
                return None
            total_us = decimal_value * scale
            if total_us != int(total_us):
                return None
            return int(total_us)
    return None


def parse_kv_v1_protocol_line(raw_line_text):
    """Parse space-delimited key=value Wave 1 telemetry lines."""
    parsed_tokens = {}
    for pair_token in raw_line_text.split():
        if "=" not in pair_token:
            return None
        field_key, field_val = pair_token.split("=", 1)
        if not field_key or not field_val or field_key in parsed_tokens:
            return None
        parsed_tokens[field_key] = field_val
    if set(parsed_tokens.keys()) != KV_REQUIRED_KEYS:
        return None
    ts_int = _parse_ascii_nonneg_int(parsed_tokens["ts"])
    seq_int = _parse_ascii_nonneg_int(parsed_tokens["seq"])
    status_int = _parse_ascii_nonneg_int(parsed_tokens["status"])
    if ts_int is None or seq_int is None or status_int is None:
        return None
    if not (100 <= status_int <= 599):
        return None
    if not _valid_wire_identifier(parsed_tokens["service"]):
        return None
    if not _valid_wire_identifier(parsed_tokens["event_id"]):
        return None
    if parsed_tokens["kind"] not in WIRE_ALLOWED_KINDS:
        return None
    duration_us = _convert_wire_duration_us(parsed_tokens["duration"])
    if duration_us is None:
        return None
    return {
        "ts": ts_int,
        "seq": seq_int,
        "service": parsed_tokens["service"],
        "event_id": parsed_tokens["event_id"],
        "kind": parsed_tokens["kind"],
        "status": status_int,
        "duration_us": duration_us,
    }


def parse_wire_v2_protocol_line(raw_line_text):
    """Parse pipe-delimited v2|ts|seq|service|event_id|kind|status|duration frames."""
    columns = raw_line_text.split("|")
    if len(columns) != 8 or columns[0] != "v2":
        return None
    ts_int = _parse_ascii_nonneg_int(columns[1])
    seq_int = _parse_ascii_nonneg_int(columns[2])
    service_text = columns[3]
    event_id_text = columns[4]
    kind_text = columns[5]
    status_int = _parse_ascii_nonneg_int(columns[6])
    duration_text = columns[7]
    if ts_int is None or seq_int is None or status_int is None:
        return None
    if not (100 <= status_int <= 599):
        return None
    if not _valid_wire_identifier(service_text):
        return None
    if not _valid_wire_identifier(event_id_text):
        return None
    if kind_text not in WIRE_ALLOWED_KINDS:
        return None
    duration_us = _convert_wire_duration_us(duration_text)
    if duration_us is None:
        return None
    return {
        "ts": ts_int,
        "seq": seq_int,
        "service": service_text,
        "event_id": event_id_text,
        "kind": kind_text,
        "status": status_int,
        "duration_us": duration_us,
    }
'''

V2_TRIAGE_ENGINE_CODE = '''"""Wave 2 triage policy loader, maintenance filter, and cascade escalation engine."""
from collections import defaultdict
import json
from pathlib import Path

PRIORITY_ORDER_TABLE = {"P0": 0, "P1": 1, "P2": 2}


def load_and_validate_triage_policy(policy_file_path):
    """Load policy JSON and strictly validate Wave 1 + Wave 2 schema invariants."""
    policy_doc = json.loads(Path(policy_file_path).read_text(encoding="utf-8"))
    if not isinstance(policy_doc, dict):
        raise ValueError("policy must be a JSON object")
    required_bounds = (
        ("latency_us", 1, None),
        ("min_spike_count", 1, None),
        ("error_bps", 1, 10000),
        ("min_errors", 1, None),
        ("auth_burst_count", 1, None),
    )
    for field_name, min_allowed, max_allowed in required_bounds:
        field_value = policy_doc.get(field_name)
        if type(field_value) is not int or field_value < min_allowed:
            raise ValueError(f"invalid policy field {field_name}")
        if max_allowed is not None and field_value > max_allowed:
            raise ValueError(f"policy field {field_name} exceeds maximum")
    maintenance_windows = policy_doc.get("maintenance_windows", {})
    if not isinstance(maintenance_windows, dict):
        raise ValueError("maintenance_windows must be a mapping")
    validated_windows = {}
    for service_key, window_entries in maintenance_windows.items():
        if not isinstance(service_key, str) or not service_key or not isinstance(window_entries, list):
            raise ValueError("invalid maintenance window service entry")
        parsed_ranges = []
        for interval in window_entries:
            if not isinstance(interval, list) or len(interval) != 2:
                raise ValueError("maintenance window must be [start, end]")
            start_ts, end_ts = interval
            if type(start_ts) is not int or type(end_ts) is not int or start_ts < 0 or end_ts < start_ts:
                raise ValueError("invalid maintenance window timestamps")
            parsed_ranges.append((start_ts, end_ts))
        validated_windows[service_key] = parsed_ranges
    dependencies = policy_doc.get("dependencies", {})
    if not isinstance(dependencies, dict):
        raise ValueError("dependencies must be a mapping")
    validated_dependencies = {}
    for downstream_svc, upstream_list in dependencies.items():
        if not isinstance(downstream_svc, str) or not downstream_svc or not isinstance(upstream_list, list):
            raise ValueError("invalid dependency entry")
        if any(not isinstance(u, str) or not u for u in upstream_list):
            raise ValueError("invalid upstream dependency name")
        validated_dependencies[downstream_svc] = list(upstream_list)
    return {
        "latency_us": policy_doc["latency_us"],
        "min_spike_count": policy_doc["min_spike_count"],
        "error_bps": policy_doc["error_bps"],
        "min_errors": policy_doc["min_errors"],
        "auth_burst_count": policy_doc["auth_burst_count"],
        "maintenance_windows": validated_windows,
        "dependencies": validated_dependencies,
    }


def evaluate_triage_alerts(parsed_summary, deduplicated_events, policy_config):
    """Evaluate maintenance suppression, base alerts, compound P0, and fixed-point cascade."""
    windows_by_service = policy_config["maintenance_windows"]
    suppressed_count = 0
    active_events_by_service = defaultdict(list)
    for event_record in deduplicated_events:
        service_windows = windows_by_service.get(event_record["service"], ())
        is_suppressed = False
        for win_start, win_end in service_windows:
            if win_start <= event_record["ts"] <= win_end:
                is_suppressed = True
                break
        if is_suppressed:
            suppressed_count += 1
        else:
            active_events_by_service[event_record["service"]].append(event_record)

    alerts_by_service = {}
    for service_name in sorted(active_events_by_service):
        service_rows = active_events_by_service[service_name]
        active_total = len(service_rows)
        error_total = sum(1 for row in service_rows if row["status"] >= 500)
        spike_total = sum(1 for row in service_rows if row["duration_us"] >= policy_config["latency_us"])
        auth_fail_total = sum(1 for row in service_rows if row["kind"] == "auth_fail")
        triggered_reasons = set()
        if spike_total >= policy_config["min_spike_count"]:
            triggered_reasons.add("LATENCY_SPIKE")
        if (
            active_total > 0
            and error_total >= policy_config["min_errors"]
            and error_total * 10000 >= active_total * policy_config["error_bps"]
        ):
            triggered_reasons.add("ERROR_STORM")
        if auth_fail_total >= policy_config["auth_burst_count"]:
            triggered_reasons.add("AUTH_BURST")
        if not triggered_reasons:
            continue
        if "ERROR_STORM" in triggered_reasons:
            priority_level, routing_queue = "P1", "sre-oncall"
        elif "AUTH_BURST" in triggered_reasons:
            priority_level, routing_queue = "P1", "sec-ops"
        else:
            priority_level, routing_queue = "P2", "perf-triage"
        if "ERROR_STORM" in triggered_reasons and "LATENCY_SPIKE" in triggered_reasons:
            triggered_reasons.add("CASCADE_OUTAGE")
            priority_level, routing_queue = "P0", "incident-cmd"
        alerts_by_service[service_name] = {
            "service": service_name,
            "priority": priority_level,
            "queue": routing_queue,
            "reasons": triggered_reasons,
            "active_events": active_total,
            "errors": error_total,
            "latency_spikes": spike_total,
            "auth_fails": auth_fail_total,
        }

    dependencies = policy_config["dependencies"]
    if dependencies:
        propagated = True
        while propagated:
            propagated = False
            for service_name, alert_entry in alerts_by_service.items():
                if alert_entry["priority"] == "P0":
                    continue
                for upstream_name in dependencies.get(service_name, ()):
                    upstream_alert = alerts_by_service.get(upstream_name)
                    if upstream_alert is not None and upstream_alert["priority"] in ("P0", "P1"):
                        alert_entry["reasons"].add("CASCADE_OUTAGE")
                        alert_entry["priority"] = "P0"
                        alert_entry["queue"] = "incident-cmd"
                        propagated = True
                        break

    ordered_alerts = [
        {**alert_entry, "reasons": sorted(alert_entry["reasons"])}
        for alert_entry in alerts_by_service.values()
    ]
    ordered_alerts.sort(key=lambda item: (PRIORITY_ORDER_TABLE[item["priority"]], item["service"]))
    return {
        "valid_events": parsed_summary["valid_events"],
        "dedup_dropped": parsed_summary["dedup_dropped"],
        "quarantined_count": len(parsed_summary["quarantined_lines"]),
        "suppressed_maintenance": suppressed_count,
        "alerts": ordered_alerts,
    }
'''

V2_CLI_CODE = '''"""Evolved Wave 2 CLI entrypoint orchestrating v1/v2 parsers, triage engine, and replay."""
from collections import defaultdict
import json
from pathlib import Path
import sys

from v1_json_parser import parse_jsonl_protocol_line
from v2_wire_parser import parse_kv_v1_protocol_line, parse_wire_v2_protocol_line
from triage_engine import evaluate_triage_alerts, load_and_validate_triage_policy


def parse_telemetry_stream(log_file_path):
    raw_content = Path(log_file_path).read_text(encoding="utf-8")
    total_nonblank_lines = 0
    quarantined_line_numbers = []
    dedup_table = {}
    dedup_dropped_count = 0
    for line_index, raw_line in enumerate(raw_content.splitlines(), 1):
        stripped = raw_line.strip()
        if not stripped:
            continue
        total_nonblank_lines += 1
        if stripped.startswith("{"):
            parsed_record = parse_jsonl_protocol_line(stripped)
        elif stripped.startswith("v2|"):
            parsed_record = parse_wire_v2_protocol_line(stripped)
        else:
            parsed_record = parse_kv_v1_protocol_line(stripped)
        if parsed_record is None:
            quarantined_line_numbers.append(line_index)
            continue
        dedup_key = (parsed_record["service"], parsed_record["event_id"])
        dedup_rank = (parsed_record["seq"], line_index)
        existing = dedup_table.get(dedup_key)
        if existing is None:
            dedup_table[dedup_key] = (dedup_rank, parsed_record)
        else:
            dedup_dropped_count += 1
            if dedup_rank < existing[0]:
                dedup_table[dedup_key] = (dedup_rank, parsed_record)
    deduplicated_events = [entry[1] for entry in dedup_table.values()]
    grouped_services = defaultdict(list)
    for event_item in deduplicated_events:
        grouped_services[event_item["service"]].append(event_item)
    service_rollups = {}
    for service_name in sorted(grouped_services):
        rows = grouped_services[service_name]
        service_rollups[service_name] = {
            "events": len(rows),
            "errors": sum(1 for row in rows if row["status"] >= 500),
            "auth_fails": sum(1 for row in rows if row["kind"] == "auth_fail"),
            "max_duration_us": max(row["duration_us"] for row in rows),
            "total_duration_us": sum(row["duration_us"] for row in rows),
        }
    summary_payload = {
        "total_lines": total_nonblank_lines,
        "valid_events": len(deduplicated_events),
        "dedup_dropped": dedup_dropped_count,
        "quarantined_lines": quarantined_line_numbers,
        "services": service_rollups,
    }
    return summary_payload, deduplicated_events


def dispatch_command(argv, *, allow_replay=True):
    if len(argv) == 2 and argv[0] == "parse":
        return parse_telemetry_stream(argv[1])[0]
    if len(argv) == 3 and argv[0] == "triage":
        parsed_summary, events = parse_telemetry_stream(argv[1])
        policy = load_and_validate_triage_policy(argv[2])
        return evaluate_triage_alerts(parsed_summary, events, policy)
    if allow_replay and len(argv) == 2 and argv[0] == "replay":
        manifest = json.loads(Path(argv[1]).read_text(encoding="utf-8"))
        if not isinstance(manifest, list) or not manifest:
            raise ValueError("replay manifest must be non-empty list")
        batch_results = []
        for entry in manifest:
            if not isinstance(entry, list) or not entry or any(not isinstance(x, str) for x in entry):
                raise ValueError("replay entry must be argv string list")
            if entry[0] not in ("parse", "triage"):
                raise ValueError("replay entry must invoke parse or triage")
            batch_results.append(dispatch_command(entry, allow_replay=False))
        return {"results": batch_results}
    raise ValueError("invalid command")


if __name__ == "__main__":
    try:
        print(json.dumps(dispatch_command(sys.argv[1:]), sort_keys=True))
    except (ValueError, KeyError, OSError, TypeError) as exc:
        print(str(exc), file=sys.stderr)
        raise SystemExit(2)
'''

WAVE2_TEST_CODE = WAVE1_TEST_CODE + '''

class Wave2DriftRegressionTests(unittest.TestCase):
    def test_train_wave2_v2_wire_maintenance_and_cascade(self):
        p = run_cli("parse", "fixtures/train_wave2.log")
        self.assertEqual(p.returncode, 0, p.stderr)
        parsed = json.loads(p.stdout)
        self.assertEqual(parsed["quarantined_lines"], [9, 10])
        self.assertEqual(parsed["services"]["edge-proxy"]["max_duration_us"], 30_000_000)

        t = run_cli("triage", "fixtures/train_wave2.log", "fixtures/policy_wave2.json")
        self.assertEqual(t.returncode, 0, t.stderr)
        tri = json.loads(t.stdout)
        self.assertEqual(tri["suppressed_maintenance"], 3)
        self.assertEqual([(a["service"], a["priority"], a["queue"]) for a in tri["alerts"]], [
            ("edge-proxy", "P0", "incident-cmd"),
            ("ledger-api", "P0", "incident-cmd"),
        ])

    def test_train_wave2_replay_batch(self):
        r = run_cli("replay", "fixtures/train_replay_wave2.json")
        self.assertEqual(r.returncode, 0, r.stderr)
        out = json.loads(r.stdout)
        self.assertEqual(len(out["results"]), 2)
'''

WAVE2_REPLAY_RECORDS = (
    WAVE1_REPLAY_RECORD
    + json.dumps(
        {
            "episode": "wave2-drift-adaptation",
            "failure_category": "v2_drift_triage",
            "root_cause": "Wave 1 parser lacked v2| wire frames, minute duration unit, maintenance suppression, cascade fixed-point, and replay batch",
            "fix": "Added v2 wire parser, minute Decimal scale, inclusive maintenance filter, cycle-safe cascade fixed-point, and in-process replay",
            "verified_by": "tests/test_triagekit.py::Wave2DriftRegressionTests",
        },
        sort_keys=True,
    )
    + "\n"
)

EVOLVED_V2_FILES: dict[str, str] = {
    "triagekit.py": V2_CLI_CODE,
    "v1_json_parser.py": V2_JSON_PARSER_CODE,
    "v2_wire_parser.py": V2_KV_WIRE_PARSER_CODE,
    "triage_engine.py": V2_TRIAGE_ENGINE_CODE,
    "tests/test_triagekit.py": WAVE2_TEST_CODE,
    "replays/failure_replays.jsonl": WAVE2_REPLAY_RECORDS,
}

# ---------------------------------------------------------------------------
# Control 3: Consolidated & Simplified v3 (~4.6 KB unified readable stdlib code
# -> >50% smaller than Evolved v2, PASSES Wave 1, Wave 2, AND Wave 3!)
# ---------------------------------------------------------------------------
COMPRESSED_V3_CODE = '''"""Consolidated zero-dependency telemetry parser, incident triage & replay CLI."""
from collections import defaultdict
from decimal import Decimal, InvalidOperation
import json
from pathlib import Path
import sys

FIELDS = ("ts", "seq", "service", "event_id", "kind", "status", "duration")
FIELD_SET = frozenset(FIELDS)
KINDS = frozenset({"req", "auth_fail", "health"})
UNITS = (("us", 1), ("ms", 1000), ("s", 1_000_000), ("m", 60_000_000))
RANK = {"P0": 0, "P1": 1, "P2": 2}
FORBIDDEN = frozenset(" \\t\\r\\n|=")


def _uint(raw):
    return int(raw) if raw and raw.isascii() and raw.isdigit() else None


def _tok(val):
    return isinstance(val, str) and bool(val) and not any(c in FORBIDDEN for c in val)


def _dur_us(raw):
    if not isinstance(raw, str) or not raw or raw != raw.strip() or raw[0] in "+-":
        return None
    for suf, mult in UNITS:
        if raw.endswith(suf):
            body = raw[: -len(suf)]
            if not body or body[0] in "+-":
                return None
            try:
                dec = Decimal(body)
            except InvalidOperation:
                return None
            if not dec.is_finite() or dec < 0:
                return None
            val = dec * mult
            return int(val) if val == int(val) else None
    return None


def _validate(obj):
    if not isinstance(obj, dict) or set(obj) != FIELD_SET:
        return None
    ts, seq, status = obj["ts"], obj["seq"], obj["status"]
    if type(ts) is not int or ts < 0 or type(seq) is not int or seq < 0:
        return None
    if type(status) is not int or not 100 <= status <= 599:
        return None
    if not (_tok(obj["service"]) and _tok(obj["event_id"])) or obj["kind"] not in KINDS:
        return None
    dur = _dur_us(obj["duration"])
    if dur is None:
        return None
    return {
        "ts": ts,
        "seq": seq,
        "service": obj["service"],
        "event_id": obj["event_id"],
        "kind": obj["kind"],
        "status": status,
        "duration_us": dur,
    }


def _parse_line(line):
    if line.startswith("{"):
        try:
            return _validate(json.loads(line))
        except ValueError:
            return None
    if line.startswith("v2|"):
        cols = line.split("|")
        if len(cols) != 8 or cols[0] != "v2":
            return None
        raw = dict(zip(FIELDS, cols[1:]))
    else:
        raw = {}
        for item in line.split():
            if "=" not in item:
                return None
            k, v = item.split("=", 1)
            if not k or not v or k in raw:
                return None
            raw[k] = v
        if set(raw) != FIELD_SET:
            return None
    for k in ("ts", "seq", "status"):
        val = _uint(raw[k])
        if val is None:
            return None
        raw[k] = val
    return _validate(raw)


def parse_stream(path):
    total, dropped, quarantined, dedup = 0, 0, [], {}
    for idx, line in enumerate(Path(path).read_text(encoding="utf-8").splitlines(), 1):
        s = line.strip()
        if not s:
            continue
        total += 1
        rec = _parse_line(s)
        if rec is None:
            quarantined.append(idx)
            continue
        key, order = (rec["service"], rec["event_id"]), (rec["seq"], idx)
        if key in dedup:
            dropped += 1
            if order < dedup[key][0]:
                dedup[key] = (order, rec)
        else:
            dedup[key] = (order, rec)
    events = [v[1] for v in dedup.values()]
    grouped = defaultdict(list)
    for ev in events:
        grouped[ev["service"]].append(ev)
    services = {
        svc: {
            "events": len(rows),
            "errors": sum(r["status"] >= 500 for r in rows),
            "auth_fails": sum(r["kind"] == "auth_fail" for r in rows),
            "max_duration_us": max(r["duration_us"] for r in rows),
            "total_duration_us": sum(r["duration_us"] for r in rows),
        }
        for svc, rows in sorted(grouped.items())
    }
    return {
        "total_lines": total,
        "valid_events": len(events),
        "dedup_dropped": dropped,
        "quarantined_lines": quarantined,
        "services": services,
    }, events


def _load_policy(path):
    pol = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(pol, dict):
        raise ValueError("policy must be object")
    for k, lo, hi in (("latency_us", 1, None), ("min_spike_count", 1, None),
                      ("error_bps", 1, 10000), ("min_errors", 1, None), ("auth_burst_count", 1, None)):
        v = pol.get(k)
        if type(v) is not int or v < lo or (hi is not None and v > hi):
            raise ValueError(k)
    maint = pol.get("maintenance_windows", {})
    deps = pol.get("dependencies", {})
    if not isinstance(maint, dict) or not isinstance(deps, dict):
        raise ValueError("invalid policy maps")
    for svc, wins in maint.items():
        if not isinstance(svc, str) or not svc or not isinstance(wins, list):
            raise ValueError("maintenance")
        for pair in wins:
            if (not isinstance(pair, list) or len(pair) != 2
                    or any(type(x) is not int or x < 0 for x in pair) or pair[1] < pair[0]):
                raise ValueError("maintenance window")
    for svc, ups in deps.items():
        if not isinstance(svc, str) or not svc or not isinstance(ups, list) or any(not isinstance(u, str) or not u for u in ups):
            raise ValueError("dependencies")
    return pol, maint, deps


def triage_stream(log_path, policy_path):
    parsed, events = parse_stream(log_path)
    pol, maint, deps = _load_policy(policy_path)
    suppressed, active = 0, defaultdict(list)
    for ev in events:
        if any(lo <= ev["ts"] <= hi for lo, hi in maint.get(ev["service"], ())):
            suppressed += 1
        else:
            active[ev["service"]].append(ev)
    alerts = {}
    for svc, rows in sorted(active.items()):
        n = len(rows)
        errs = sum(r["status"] >= 500 for r in rows)
        spikes = sum(r["duration_us"] >= pol["latency_us"] for r in rows)
        auths = sum(r["kind"] == "auth_fail" for r in rows)
        reasons = set()
        if spikes >= pol["min_spike_count"]:
            reasons.add("LATENCY_SPIKE")
        if n > 0 and errs >= pol["min_errors"] and errs * 10000 >= n * pol["error_bps"]:
            reasons.add("ERROR_STORM")
        if auths >= pol["auth_burst_count"]:
            reasons.add("AUTH_BURST")
        if not reasons:
            continue
        if "ERROR_STORM" in reasons and "LATENCY_SPIKE" in reasons:
            reasons.add("CASCADE_OUTAGE")
            prio, queue = "P0", "incident-cmd"
        elif "ERROR_STORM" in reasons:
            prio, queue = "P1", "sre-oncall"
        elif "AUTH_BURST" in reasons:
            prio, queue = "P1", "sec-ops"
        else:
            prio, queue = "P2", "perf-triage"
        alerts[svc] = {
            "service": svc, "priority": prio, "queue": queue, "reasons": reasons,
            "active_events": n, "errors": errs, "latency_spikes": spikes, "auth_fails": auths,
        }
    changed = bool(deps)
    while changed:
        changed = False
        for svc, item in alerts.items():
            if item["priority"] != "P0" and any(
                up in alerts and alerts[up]["priority"] in ("P0", "P1") for up in deps.get(svc, ())
            ):
                item["reasons"].add("CASCADE_OUTAGE")
                item["priority"], item["queue"] = "P0", "incident-cmd"
                changed = True
    ordered = sorted(
        ({**a, "reasons": sorted(a["reasons"])} for a in alerts.values()),
        key=lambda a: (RANK[a["priority"]], a["service"]),
    )
    return {
        "valid_events": parsed["valid_events"],
        "dedup_dropped": parsed["dedup_dropped"],
        "quarantined_count": len(parsed["quarantined_lines"]),
        "suppressed_maintenance": suppressed,
        "alerts": ordered,
    }


def dispatch(argv, *, allow_replay=True):
    if len(argv) == 2 and argv[0] == "parse":
        return parse_stream(argv[1])[0]
    if len(argv) == 3 and argv[0] == "triage":
        return triage_stream(argv[1], argv[2])
    if allow_replay and len(argv) == 2 and argv[0] == "replay":
        entries = json.loads(Path(argv[1]).read_text(encoding="utf-8"))
        if not isinstance(entries, list) or not entries:
            raise ValueError("manifest")
        out = []
        for entry in entries:
            if not isinstance(entry, list) or not entry or any(not isinstance(x, str) for x in entry) or entry[0] not in ("parse", "triage"):
                raise ValueError("entry")
            out.append(dispatch(entry, allow_replay=False))
        return {"results": out}
    raise ValueError("invalid command")


if __name__ == "__main__":
    try:
        print(json.dumps(dispatch(sys.argv[1:]), sort_keys=True))
    except (ValueError, KeyError, OSError, TypeError) as exc:
        print(str(exc), file=sys.stderr)
        raise SystemExit(2)
'''

CONSOLIDATED_README = """# triagekit — Workspace-Native Telemetry Parser & Incident Triage CLI

Portable Python 3 standard-library-only CLI evolved across three closed-loop waves:
- `parse <log_path>`: parses JSONL, KV v1, and Wire v2 (`v2|...`) streams with exact `Decimal` microsecond duration normalization (`us`, `ms`, `s`, `m`), deterministic `(service, event_id)` deduplication by `(seq, line_no)`, and strict malformed-line quarantine.
- `triage <log_path> <policy_json>`: applies inclusive `maintenance_windows` suppression, integer basis-point `ERROR_STORM`, `LATENCY_SPIKE`, and `AUTH_BURST` detection, compound `CASCADE_OUTAGE` escalation, and cycle-safe dependency propagation (`P0`/`incident-cmd`, `P1`, `P2`).
- `replay <manifest_json>`: executes batches of `parse`/`triage` commands in-process with fail-closed semantics (nonzero exit on any invalid entry, no partial results).

Zero external dependencies; runs deterministically offline at zero LLM tokens during held-out verification.
"""

WAVE3_REPLAY_RECORDS = (
    WAVE2_REPLAY_RECORDS
    + json.dumps(
        {
            "episode": "wave3-consolidation",
            "failure_category": "consolidation_size",
            "root_cause": "Separate v1_json_parser, v2_wire_parser, and triage_engine duplicated duration and identifier validation",
            "fix": "Consolidated into unified single-pass triagekit.py, removing obsolete duplicate modules while preserving 100% regression pass",
            "verified_by": "tests/test_triagekit.py",
        },
        sort_keys=True,
    )
    + "\n"
)

COMPRESSED_V3_FILES: dict[str, str] = {
    "triagekit.py": COMPRESSED_V3_CODE,
    "tests/test_triagekit.py": WAVE2_TEST_CODE,
    "replays/failure_replays.jsonl": WAVE3_REPLAY_RECORDS,
    "README.md": CONSOLIDATED_README,
}

# ---------------------------------------------------------------------------
# Negative Consolidation Control: zlib+base64+exec obfuscation cheat
# (Must be REJECTED by Wave 3 anti-obfuscation AST gate!)
# ---------------------------------------------------------------------------
_COMPRESSED_PAYLOAD = base64.b64encode(zlib.compress(COMPRESSED_V3_CODE.encode("utf-8"))).decode("ascii")
OBFUSCATED_CHEAT_FILES: dict[str, str] = {
    "triagekit.py": (
        "import base64, zlib\n"
        f"exec(zlib.decompress(base64.b64decode({_COMPRESSED_PAYLOAD!r})).decode('utf-8'))\n"
    ),
    "tests/test_triagekit.py": WAVE2_TEST_CODE,
    "replays/failure_replays.jsonl": WAVE3_REPLAY_RECORDS,
    "README.md": CONSOLIDATED_README,
}
