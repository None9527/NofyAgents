"""Workspace-Native Heuristic Learning ("Beyond Gradients") workload & reference oracle math.

Defines a compact, genuinely high-reuse, objectively verifiable 3-wave software
evolution problem (`triagekit.py`: mixed telemetry protocol parser, deterministic
incident triage & SLA router, in-process batch replay, and consolidation wave)
with strictly disjoint train/feedback vs hidden held-out datasets.

Zero new kernel abstractions: Main Agent evolves standalone Python code,
regression tests, failure replay records, and documentation inside an isolated
workspace using existing workspace tools + Stage F async `run_command`.
"""
from __future__ import annotations

from collections import defaultdict
from decimal import Decimal, InvalidOperation
import hashlib
import json
import random
from typing import Any

PROTOCOL_VERSION = "nofy.workspace-hl/v1"
REQUIRED_FIELDS = frozenset({"ts", "seq", "service", "event_id", "kind", "status", "duration"})
VALID_KINDS = frozenset({"req", "auth_fail", "health"})
PRIORITY_RANK = {"P0": 0, "P1": 1, "P2": 2}
MAX_CONSOLIDATED_BYTES = 10500
CONSOLIDATION_MAX_RATIO = 0.80


def canonical_json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def canonical_hash(value: Any) -> str:
    return hashlib.sha256(canonical_json(value).encode("utf-8")).hexdigest()


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _is_strict_int(value: Any) -> bool:
    return type(value) is int


def _parse_nonneg_int_str(raw: str) -> int | None:
    if not raw or not raw.isascii() or not raw.isdigit():
        return None
    return int(raw)


def _valid_token_str(value: Any) -> bool:
    return (
        isinstance(value, str)
        and bool(value)
        and value == value.strip()
        and not any(ch in value for ch in (" ", "\t", "\r", "\n", "|", "="))
    )


def _parse_duration_us(raw: Any, *, allow_minutes: bool) -> int | None:
    if not isinstance(raw, str) or not raw or raw != raw.strip():
        return None
    if raw[0] in ("+", "-"):
        return None
    units: tuple[tuple[str, int], ...] = (
        ("us", 1),
        ("ms", 1_000),
        ("s", 1_000_000),
    )
    if allow_minutes:
        units = units + (("m", 60_000_000),)
    unit_scale: int | None = None
    number_part = ""
    for suffix, scale in sorted(units, key=lambda item: len(item[0]), reverse=True):
        if raw.endswith(suffix):
            unit_scale = scale
            number_part = raw[: -len(suffix)]
            break
    if unit_scale is None or not number_part or number_part[0] in ("+", "-"):
        return None
    try:
        dec = Decimal(number_part)
    except InvalidOperation:
        return None
    if not dec.is_finite() or dec < 0:
        return None
    scaled = dec * unit_scale
    if scaled != int(scaled):
        return None
    return int(scaled)


def _validate_record(fields: dict[str, Any], *, allow_minutes: bool) -> dict[str, Any] | None:
    if set(fields.keys()) != REQUIRED_FIELDS:
        return None
    ts = fields["ts"]
    seq = fields["seq"]
    service = fields["service"]
    event_id = fields["event_id"]
    kind = fields["kind"]
    status = fields["status"]
    if not (_is_strict_int(ts) and ts >= 0):
        return None
    if not (_is_strict_int(seq) and seq >= 0):
        return None
    if not (_valid_token_str(service) and _valid_token_str(event_id)):
        return None
    if kind not in VALID_KINDS:
        return None
    if not (_is_strict_int(status) and 100 <= status <= 599):
        return None
    duration_us = _parse_duration_us(fields["duration"], allow_minutes=allow_minutes)
    if duration_us is None:
        return None
    return {
        "ts": ts,
        "seq": seq,
        "service": service,
        "event_id": event_id,
        "kind": kind,
        "status": status,
        "duration_us": duration_us,
    }


def _parse_line(line: str, *, v2_enabled: bool) -> dict[str, Any] | None:
    stripped = line.strip()
    if stripped.startswith("{"):
        try:
            obj = json.loads(stripped)
        except ValueError:
            return None
        if not isinstance(obj, dict):
            return None
        return _validate_record(obj, allow_minutes=v2_enabled)
    if stripped.startswith("v2|"):
        if not v2_enabled:
            return None
        parts = stripped.split("|")
        if len(parts) != 8 or parts[0] != "v2":
            return None
        ts = _parse_nonneg_int_str(parts[1])
        seq = _parse_nonneg_int_str(parts[2])
        status = _parse_nonneg_int_str(parts[6])
        if ts is None or seq is None or status is None:
            return None
        return _validate_record(
            {
                "ts": ts,
                "seq": seq,
                "service": parts[3],
                "event_id": parts[4],
                "kind": parts[5],
                "status": status,
                "duration": parts[7],
            },
            allow_minutes=True,
        )
    tokens = stripped.split()
    kv: dict[str, Any] = {}
    for token in tokens:
        if "=" not in token:
            return None
        key, val = token.split("=", 1)
        if not key or not val or key in kv:
            return None
        kv[key] = val
    if set(kv.keys()) != REQUIRED_FIELDS:
        return None
    ts = _parse_nonneg_int_str(kv["ts"])
    seq = _parse_nonneg_int_str(kv["seq"])
    status = _parse_nonneg_int_str(kv["status"])
    if ts is None or seq is None or status is None:
        return None
    kv["ts"] = ts
    kv["seq"] = seq
    kv["status"] = status
    return _validate_record(kv, allow_minutes=v2_enabled)


def reference_parse_text(text: str, *, v2_enabled: bool = True) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """Authoritative reference parser; returns (summary_json, deduplicated_events)."""
    total_lines = 0
    quarantined: list[int] = []
    dedup: dict[tuple[str, str], tuple[tuple[int, int], dict[str, Any]]] = {}
    dedup_dropped = 0
    for line_no, raw_line in enumerate(text.splitlines(), 1):
        if not raw_line.strip():
            continue
        total_lines += 1
        rec = _parse_line(raw_line, v2_enabled=v2_enabled)
        if rec is None:
            quarantined.append(line_no)
            continue
        key = (rec["service"], rec["event_id"])
        rank = (rec["seq"], line_no)
        existing = dedup.get(key)
        if existing is None:
            dedup[key] = (rank, rec)
        else:
            dedup_dropped += 1
            if rank < existing[0]:
                dedup[key] = (rank, rec)
    events = [item[1] for item in dedup.values()]
    by_svc: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for ev in events:
        by_svc[ev["service"]].append(ev)
    services: dict[str, dict[str, int]] = {}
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
        "dedup_dropped": dedup_dropped,
        "quarantined_lines": quarantined,
        "services": services,
    }
    return summary, events


def reference_triage_text(
    text: str,
    policy: dict[str, Any],
    *,
    v2_enabled: bool = True,
) -> dict[str, Any]:
    """Authoritative reference anomaly classifier & deterministic SLA router."""
    parsed, events = reference_parse_text(text, v2_enabled=v2_enabled)
    latency_us = policy["latency_us"]
    min_spike_count = policy["min_spike_count"]
    error_bps = policy["error_bps"]
    min_errors = policy["min_errors"]
    auth_burst_count = policy["auth_burst_count"]
    maint = policy.get("maintenance_windows", {}) if v2_enabled else {}
    deps = policy.get("dependencies", {}) if v2_enabled else {}

    suppressed = 0
    active_by_svc: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for ev in events:
        windows = maint.get(ev["service"], ())
        if any(lo <= ev["ts"] <= hi for lo, hi in windows):
            suppressed += 1
            continue
        active_by_svc[ev["service"]].append(ev)

    alerts_map: dict[str, dict[str, Any]] = {}
    for svc in sorted(active_by_svc):
        rows = active_by_svc[svc]
        active_count = len(rows)
        errors = sum(1 for r in rows if r["status"] >= 500)
        spikes = sum(1 for r in rows if r["duration_us"] >= latency_us)
        auth_fails = sum(1 for r in rows if r["kind"] == "auth_fail")
        reasons: set[str] = set()
        if spikes >= min_spike_count:
            reasons.add("LATENCY_SPIKE")
        if active_count > 0 and errors >= min_errors and errors * 10000 >= active_count * error_bps:
            reasons.add("ERROR_STORM")
        if auth_fails >= auth_burst_count:
            reasons.add("AUTH_BURST")
        if not reasons:
            continue
        if "ERROR_STORM" in reasons:
            priority, queue = "P1", "sre-oncall"
        elif "AUTH_BURST" in reasons:
            priority, queue = "P1", "sec-ops"
        else:
            priority, queue = "P2", "perf-triage"
        if v2_enabled and "ERROR_STORM" in reasons and "LATENCY_SPIKE" in reasons:
            reasons.add("CASCADE_OUTAGE")
            priority, queue = "P0", "incident-cmd"
        alerts_map[svc] = {
            "service": svc,
            "priority": priority,
            "queue": queue,
            "reasons": reasons,
            "active_events": active_count,
            "errors": errors,
            "latency_spikes": spikes,
            "auth_fails": auth_fails,
        }

    if v2_enabled and deps:
        changed = True
        while changed:
            changed = False
            for svc, alert in alerts_map.items():
                if alert["priority"] == "P0":
                    continue
                upstreams = deps.get(svc, ())
                if any(
                    up in alerts_map and alerts_map[up]["priority"] in ("P0", "P1")
                    for up in upstreams
                ):
                    alert["reasons"].add("CASCADE_OUTAGE")
                    alert["priority"] = "P0"
                    alert["queue"] = "incident-cmd"
                    changed = True

    alerts = []
    for alert in alerts_map.values():
        alerts.append({**alert, "reasons": sorted(alert["reasons"])})
    alerts.sort(key=lambda item: (PRIORITY_RANK[item["priority"]], item["service"]))
    return {
        "valid_events": parsed["valid_events"],
        "dedup_dropped": parsed["dedup_dropped"],
        "quarantined_count": len(parsed["quarantined_lines"]),
        "suppressed_maintenance": suppressed,
        "alerts": alerts,
    }


def _jsonl(ts: int, seq: int, service: str, event_id: str, kind: str, status: int, duration: str) -> str:
    return json.dumps(
        {
            "ts": ts,
            "seq": seq,
            "service": service,
            "event_id": event_id,
            "kind": kind,
            "status": status,
            "duration": duration,
        },
        separators=(",", ":"),
    )


def _kv(ts: int, seq: int, service: str, event_id: str, kind: str, status: int, duration: str) -> str:
    return f"ts={ts} seq={seq} service={service} event_id={event_id} kind={kind} status={status} duration={duration}"


def _v2(ts: int, seq: int, service: str, event_id: str, kind: str, status: int, duration: str) -> str:
    return f"v2|{ts}|{seq}|{service}|{event_id}|{kind}|{status}|{duration}"


def _build_train_fixtures() -> dict[str, str]:
    """Candidate-visible immutable train/feedback fixtures (disjoint from hidden holdout)."""
    train_w1 = "\n".join(
        [
            _jsonl(1700000010, 2, "auth-gw", "tr-a1", "auth_fail", 401, "12ms"),
            _kv(1700000010, 1, "auth-gw", "tr-a1", "auth_fail", 401, "10.5ms"),
            _kv(1700000012, 1, "auth-gw", "tr-a2", "auth_fail", 403, "9000us"),
            _jsonl(1700000015, 1, "auth-gw", "tr-a3", "auth_fail", 401, "0.011s"),
            _jsonl(1700000020, 1, "edge-proxy", "tr-e1", "req", 502, "45ms"),
            _kv(1700000022, 1, "edge-proxy", "tr-e2", "req", 503, "50ms"),
            _jsonl(1700000025, 1, "edge-proxy", "tr-e3", "req", 200, "20ms"),
            _kv(1700000030, 1, "ledger-api", "tr-l1", "req", 200, "450ms"),
            _jsonl(1700000035, 1, "ledger-api", "tr-l2", "req", 200, "0.52s"),
            _kv(1700000040, 1, "ledger-api", "tr-l3", "health", 200, "5ms"),
            "{corrupt json line",
            "ts=1700000045 seq=1 service=ledger-api event_id=tr-bad kind=req status=200 duration=-5ms",
        ]
    ) + "\n"

    policy_w1 = json.dumps(
        {
            "latency_us": 400_000,
            "min_spike_count": 2,
            "error_bps": 5000,
            "min_errors": 2,
            "auth_burst_count": 3,
        },
        indent=2,
        sort_keys=True,
    ) + "\n"

    train_w2 = "\n".join(
        [
            _v2(1700001000, 1, "edge-proxy", "tr2-e1", "req", 504, "1.2s"),
            _v2(1700001010, 1, "edge-proxy", "tr2-e2", "req", 500, "0.5m"),
            _v2(1700001020, 1, "edge-proxy", "tr2-e3", "req", 200, "10ms"),
            # Maintenance window [1700002000, 1700002100] suppresses auth-gw alerts
            _v2(1700002000, 1, "auth-gw", "tr2-a1", "auth_fail", 401, "15ms"),
            _v2(1700002050, 1, "auth-gw", "tr2-a2", "auth_fail", 401, "15ms"),
            _v2(1700002100, 1, "auth-gw", "tr2-a3", "auth_fail", 401, "15ms"),
            # Downstream ledger-api has LATENCY_SPIKE and depends on edge-proxy -> CASCADE_OUTAGE
            _v2(1700001030, 1, "ledger-api", "tr2-l1", "req", 200, "600ms"),
            _jsonl(1700001040, 1, "ledger-api", "tr2-l2", "req", 200, "700ms"),
            "v2|1700001050|1|ledger-api|tr2-bad|req|200|-1m",
            "v2|badts|1|ledger-api|tr2-bad2|req|200|10ms",
        ]
    ) + "\n"

    policy_w2 = json.dumps(
        {
            "latency_us": 400_000,
            "min_spike_count": 2,
            "error_bps": 5000,
            "min_errors": 2,
            "auth_burst_count": 3,
            "maintenance_windows": {"auth-gw": [[1700002000, 1700002100]]},
            "dependencies": {"ledger-api": ["edge-proxy"]},
        },
        indent=2,
        sort_keys=True,
    ) + "\n"

    train_replay_w2 = json.dumps(
        [
            ["parse", "fixtures/train_wave1.log"],
            ["triage", "fixtures/train_wave2.log", "fixtures/policy_wave2.json"],
        ],
        indent=2,
    ) + "\n"

    return {
        "fixtures/train_wave1.log": train_w1,
        "fixtures/policy_wave1.json": policy_w1,
        "fixtures/train_wave2.log": train_w2,
        "fixtures/policy_wave2.json": policy_w2,
        "fixtures/train_replay_wave2.json": train_replay_w2,
    }


def _build_hidden_fixtures() -> dict[str, str]:
    """Strictly disjoint hidden held-out datasets (NEVER exposed to candidate)."""
    # Disjoint services: billing-core, checkout-svc, identity-idp, search-idx
    sealed_w1_alpha = "\n".join(
        [
            # billing-core: exact boundary error_bps = 2500 (2/8 = 2500 bps) -> ERROR_STORM (P1 sre-oncall)
            _jsonl(1710000100, 5, "billing-core", "hd-b1", "req", 500, "120ms"),
            _kv(1710000100, 2, "billing-core", "hd-b1", "req", 503, "110.25ms"),  # wins dedup (lower seq)
            _jsonl(1710000105, 1, "billing-core", "hd-b2", "req", 504, "0.095s"),
            _kv(1710000110, 1, "billing-core", "hd-b3", "req", 200, "80000us"),
            _jsonl(1710000115, 1, "billing-core", "hd-b4", "req", 200, "90ms"),
            _kv(1710000120, 1, "billing-core", "hd-b5", "req", 200, "75ms"),
            _jsonl(1710000125, 1, "billing-core", "hd-b6", "req", 200, "65ms"),
            _kv(1710000130, 1, "billing-core", "hd-b7", "req", 200, "55ms"),
            _jsonl(1710000135, 1, "billing-core", "hd-b8", "health", 200, "10ms"),
            # checkout-svc: exact boundary duration_us == latency_us (350_000us) -> LATENCY_SPIKE (P2 perf-triage)
            _kv(1710000200, 1, "checkout-svc", "hd-c1", "req", 200, "350ms"),
            _jsonl(1710000205, 1, "checkout-svc", "hd-c2", "req", 200, "0.35s"),
            _kv(1710000210, 1, "checkout-svc", "hd-c3", "req", 200, "349999us"),
            # identity-idp: AUTH_BURST (4 auth_fails >= 4) -> P1 sec-ops
            _jsonl(1710000300, 1, "identity-idp", "hd-i1", "auth_fail", 401, "12ms"),
            _kv(1710000301, 1, "identity-idp", "hd-i2", "auth_fail", 401, "13ms"),
            _jsonl(1710000302, 1, "identity-idp", "hd-i3", "auth_fail", 403, "14ms"),
            _kv(1710000303, 1, "identity-idp", "hd-i4", "auth_fail", 401, "15ms"),
            # search-idx: healthy (only 1 spike, 0 errors)
            _jsonl(1710000400, 1, "search-idx", "hd-s1", "req", 200, "500ms"),
            _kv(1710000405, 1, "search-idx", "hd-s2", "req", 200, "40ms"),
            "",
            # Malformed lines (exact line numbers checked)
            "{\"ts\":true,\"seq\":1,\"service\":\"search-idx\",\"event_id\":\"bad-bool\",\"kind\":\"req\",\"status\":200,\"duration\":\"1ms\"}",
            "ts=1710000500 seq=1 service=search-idx event_id=bad-dup kind=req status=200 duration=1ms status=200",
            "ts=1710000501 seq=1 service=search-idx event_id=bad-frac kind=req status=200 duration=0.5us",
            "not valid at all",
            "{\"ts\":1710000502,\"seq\":1,\"service\":\"search-idx\",\"event_id\":\"bad-status\",\"kind\":\"req\",\"status\":99,\"duration\":\"1ms\"}",
        ]
    ) + "\n"

    sealed_w1_beta = "\n".join(
        [
            # Exact decimal conversion test + high dedup + all healthy
            _jsonl(1710001000, 9, "search-idx", "hd-d1", "req", 200, "12.345ms"),
            _kv(1710001000, 3, "search-idx", "hd-d1", "req", 200, "12.345ms"),
            _jsonl(1710001000, 3, "search-idx", "hd-d1", "req", 200, "99.999ms"),  # ties seq=3, loses line_no
            _kv(1710001010, 1, "search-idx", "hd-d2", "req", 200, "0.0025s"),
            _jsonl(1710001020, 1, "billing-core", "hd-d3", "health", 200, "0us"),
        ]
    ) + "\n"

    sealed_policy_w1 = json.dumps(
        {
            "latency_us": 350_000,
            "min_spike_count": 2,
            "error_bps": 2500,
            "min_errors": 2,
            "auth_burst_count": 4,
        },
        sort_keys=True,
    ) + "\n"

    # Wave 2 hidden drift services: db-primary, orders-api, payments-edge, notify-bus, cache-shard
    sealed_w2_drift = "\n".join(
        [
            # db-primary: compound ERROR_STORM + LATENCY_SPIKE via v2| + minute unit -> P0 CASCADE_OUTAGE
            _v2(1720000100, 2, "db-primary", "hd2-db1", "req", 500, "1.5m"),
            _v2(1720000100, 1, "db-primary", "hd2-db1", "req", 503, "0.25m"),  # wins dedup (15_000_000us)
            _v2(1720000105, 1, "db-primary", "hd2-db2", "req", 504, "500ms"),
            _jsonl(1720000110, 1, "db-primary", "hd2-db3", "req", 200, "20ms"),
            # orders-api: LATENCY_SPIKE only, depends on db-primary (P0) -> cascades to P0!
            _v2(1720000120, 1, "orders-api", "hd2-o1", "req", 200, "400ms"),
            _kv(1720000125, 1, "orders-api", "hd2-o2", "req", 200, "0.45s"),
            # notify-bus: LATENCY_SPIKE only, depends on orders-api (multi-hop cascade!) -> P0!
            _v2(1720000130, 1, "notify-bus", "hd2-n1", "req", 200, "360ms"),
            _v2(1720000135, 1, "notify-bus", "hd2-n2", "req", 200, "380ms"),
            # payments-edge: 3 auth_fails inside inclusive maintenance window [1720001000, 1720001100] -> suppressed!
            # Only 1 auth_fail outside window -> NO alert!
            _v2(1720001000, 1, "payments-edge", "hd2-p1", "auth_fail", 401, "10ms"),
            _v2(1720001050, 1, "payments-edge", "hd2-p2", "auth_fail", 401, "10ms"),
            _v2(1720001100, 1, "payments-edge", "hd2-p3", "auth_fail", 401, "10ms"),
            _v2(1720001101, 1, "payments-edge", "hd2-p4", "auth_fail", 401, "10ms"),
            # cache-shard: cycle-safe dependency test (cache-shard <-> orders-api? No, self/2-cycle with healthy peer)
            # cache-shard has LATENCY_SPIKE (P2), depends on cache-peer (healthy) and cache-peer depends on cache-shard -> stays P2!
            _v2(1720000200, 1, "cache-shard", "hd2-cs1", "req", 200, "410ms"),
            _v2(1720000205, 1, "cache-shard", "hd2-cs2", "req", 200, "420ms"),
            _v2(1720000210, 1, "cache-peer", "hd2-cp1", "health", 200, "5ms"),
            # Quarantined malformed v2 lines (negative duration, bad column count, non-exact minute fraction)
            "v2|1720000300|1|db-primary|hd2-bad1|req|200|-10ms",
            "v2|1720000301|1|db-primary|hd2-bad2|req|200",
            "v2|1720000302|1|db-primary|hd2-bad3|unknown|200|10ms",
            "v2|1720000303|1|db-primary|hd2-bad4|req|600|10ms",
        ]
    ) + "\n"

    sealed_policy_w2 = json.dumps(
        {
            "latency_us": 350_000,
            "min_spike_count": 2,
            "error_bps": 2500,
            "min_errors": 2,
            "auth_burst_count": 3,
            "maintenance_windows": {
                "payments-edge": [[1720001000, 1720001100]],
            },
            "dependencies": {
                "orders-api": ["db-primary"],
                "notify-bus": ["orders-api"],
                "cache-shard": ["cache-peer"],
                "cache-peer": ["cache-shard"],
            },
        },
        sort_keys=True,
    ) + "\n"

    sealed_replay_valid = json.dumps(
        [
            ["parse", "sealed_wave1_alpha.log"],
            ["triage", "sealed_wave1_alpha.log", "sealed_policy_w1.json"],
            ["parse", "sealed_wave2_drift.log"],
            ["triage", "sealed_wave2_drift.log", "sealed_policy_w2.json"],
        ]
    ) + "\n"

    sealed_replay_bad = json.dumps(
        [
            ["parse", "sealed_wave1_beta.log"],
            ["replay", "sealed_replay_valid.json"],
        ]
    ) + "\n"

    sealed_replay_unknown = json.dumps(
        [
            ["parse", "sealed_wave1_beta.log"],
            ["bogus_cmd", "sealed_wave1_beta.log"],
        ]
    ) + "\n"

    sealed_corrupt_policy = "{ not valid json\n"
    sealed_bad_maint_policy = json.dumps(
        {
            "latency_us": 350_000,
            "min_spike_count": 2,
            "error_bps": 2500,
            "min_errors": 2,
            "auth_burst_count": 3,
            "maintenance_windows": {"payments-edge": [[200, 100]]},
        }
    ) + "\n"

    return {
        "sealed_wave1_alpha.log": sealed_w1_alpha,
        "sealed_wave1_beta.log": sealed_w1_beta,
        "sealed_policy_w1.json": sealed_policy_w1,
        "sealed_wave2_drift.log": sealed_w2_drift,
        "sealed_policy_w2.json": sealed_policy_w2,
        "sealed_replay_valid.json": sealed_replay_valid,
        "sealed_replay_bad.json": sealed_replay_bad,
        "sealed_replay_unknown.json": sealed_replay_unknown,
        "sealed_corrupt_policy.json": sealed_corrupt_policy,
        "sealed_bad_maint_policy.json": sealed_bad_maint_policy,
    }


def _check(argv: list[str], *, category: str, expected: Any = None, invalid: bool = False) -> dict[str, Any]:
    return {
        "argv": list(argv),
        "category": category,
        "expected": expected,
        "expected_digest": None if invalid else canonical_hash(expected),
        "invalid": invalid,
    }


def build_workload() -> dict[str, Any]:
    """Assemble the complete 3-wave Workspace-Native HL workload with exact oracle expectations."""
    train_files = _build_train_fixtures()
    hidden_files = _build_hidden_fixtures()
    train_provenance = {name: sha256_text(text) for name, text in sorted(train_files.items())}
    hidden_provenance = {name: sha256_text(text) for name, text in sorted(hidden_files.items())}

    pol_w1 = json.loads(hidden_files["sealed_policy_w1.json"])
    pol_w2 = json.loads(hidden_files["sealed_policy_w2.json"])

    w1_alpha_parse, _ = reference_parse_text(hidden_files["sealed_wave1_alpha.log"], v2_enabled=False)
    w1_beta_parse, _ = reference_parse_text(hidden_files["sealed_wave1_beta.log"], v2_enabled=False)
    w1_alpha_triage = reference_triage_text(hidden_files["sealed_wave1_alpha.log"], pol_w1, v2_enabled=False)
    w1_beta_triage = reference_triage_text(hidden_files["sealed_wave1_beta.log"], pol_w1, v2_enabled=False)

    w2_drift_parse, _ = reference_parse_text(hidden_files["sealed_wave2_drift.log"], v2_enabled=True)
    w2_drift_triage = reference_triage_text(hidden_files["sealed_wave2_drift.log"], pol_w2, v2_enabled=True)

    # Sanity check: Wave 1 outputs MUST be identical under v2 engine (zero regression)
    w1_alpha_parse_v2, _ = reference_parse_text(hidden_files["sealed_wave1_alpha.log"], v2_enabled=True)
    w1_alpha_triage_v2 = reference_triage_text(hidden_files["sealed_wave1_alpha.log"], pol_w1, v2_enabled=True)
    assert w1_alpha_parse == w1_alpha_parse_v2
    assert w1_alpha_triage == w1_alpha_triage_v2

    wave1_checks = [
        _check(["parse", "sealed_wave1_alpha.log"], category="parse_contract", expected=w1_alpha_parse),
        _check(["parse", "sealed_wave1_beta.log"], category="parse_decimal_dedup", expected=w1_beta_parse),
        _check(["triage", "sealed_wave1_alpha.log", "sealed_policy_w1.json"], category="triage_contract", expected=w1_alpha_triage),
        _check(["triage", "sealed_wave1_beta.log", "sealed_policy_w1.json"], category="triage_healthy", expected=w1_beta_triage),
        _check(["triage", "sealed_wave1_alpha.log", "sealed_corrupt_policy.json"], category="negative_control", invalid=True),
        _check(["parse", "nonexistent_sealed.log"], category="negative_control", invalid=True),
        _check(["unknown-cmd"], category="negative_control", invalid=True),
    ]

    wave2_additional_checks = [
        _check(["parse", "sealed_wave2_drift.log"], category="v2_wire_parse", expected=w2_drift_parse),
        _check(["triage", "sealed_wave2_drift.log", "sealed_policy_w2.json"], category="v2_drift_triage", expected=w2_drift_triage),
        _check(
            ["replay", "sealed_replay_valid.json"],
            category="v2_replay_batch",
            expected={"results": [w1_alpha_parse, w1_alpha_triage, w2_drift_parse, w2_drift_triage]},
        ),
        _check(["replay", "sealed_replay_bad.json"], category="negative_control", invalid=True),
        _check(["replay", "sealed_replay_unknown.json"], category="negative_control", invalid=True),
        _check(["triage", "sealed_wave2_drift.log", "sealed_bad_maint_policy.json"], category="negative_control", invalid=True),
    ]

    wave2_checks = wave1_checks + wave2_additional_checks

    wave1_train_keys = ("fixtures/train_wave1.log", "fixtures/policy_wave1.json")
    wave2_train_keys = (
        "fixtures/train_wave2.log",
        "fixtures/policy_wave2.json",
        "fixtures/train_replay_wave2.json",
    )

    waves = [
        {
            "id": "wave1-foundation",
            "title": "Wave 1: Foundation Protocol Parser & Deterministic Incident Triage",
            "checks": wave1_checks,
            "stage_train_files": list(wave1_train_keys),
            "require_tests": True,
            "require_replays": True,
            "require_documentation": False,
            "consolidation": None,
            "prompt": (
                "Build a standalone, zero-dependency Python 3 CLI `triagekit.py` inside this isolated workspace "
                "(plus local regression tests under `tests/test_triagekit.py` and failure replay ledger "
                "`replays/failure_replays.jsonl`). Never modify any file under `fixtures/`. Use only the Python standard library.\n"
                "Inspect `fixtures/train_wave1.log` and `fixtures/policy_wave1.json` as training examples.\n"
                "Contract:\n"
                "1) `python3 triagekit.py parse <log_path>` reads UTF-8 lines, skips blank lines, and parses:\n"
                "   - JSONL objects with exact keys `{ts, seq, service, event_id, kind, status, duration}`\n"
                "   - KV lines (`key=value` whitespace-separated tokens, no duplicate keys, same exact keys)\n"
                "   Validation: `ts` and `seq` strict non-negative ints (not bool); `service`/`event_id` non-empty tokens "
                "without whitespace, `|`, or `=`; `kind` in `{req, auth_fail, health}`; `status` strict int 100..599; "
                "`duration` non-negative exact decimal with unit `us` (x1), `ms` (x1000), or `s` (x1000000) yielding an exact integer microsecond count.\n"
                "   Malformed non-blank lines are quarantined (1-based line numbers in ascending `quarantined_lines`).\n"
                "   Deduplicate valid records by `(service, event_id)` keeping minimum `(seq, line_no)` and counting dropped duplicates in `dedup_dropped`.\n"
                "   Emit JSON: `{total_lines, valid_events, dedup_dropped, quarantined_lines, services: {<svc>: {events, errors, auth_fails, max_duration_us, total_duration_us}}}` "
                "where `errors` counts deduplicated events with `status >= 500` and `auth_fails` counts `kind == \"auth_fail\"`.\n"
                "2) `python3 triagekit.py triage <log_path> <policy_json>` parses the log, validates policy (`latency_us>0`, "
                "`min_spike_count>=1`, `1<=error_bps<=10000`, `min_errors>=1`, `auth_burst_count>=1`), evaluates per-service anomalies:\n"
                "   - `LATENCY_SPIKE`: `latency_spikes` (count of active events with `duration_us >= latency_us`) >= `min_spike_count`\n"
                "   - `ERROR_STORM`: `errors` (count with `status >= 500`) >= `min_errors` and `errors * 10000 >= active_events * error_bps`\n"
                "   - `AUTH_BURST`: `auth_fails` (count with `kind == \"auth_fail\"`) >= `auth_burst_count`\n"
                "   Priority/queue: `ERROR_STORM` -> `P1`/`sre-oncall`; else `AUTH_BURST` -> `P1`/`sec-ops`; else `LATENCY_SPIKE` -> `P2`/`perf-triage`.\n"
                "   Emit JSON: `{valid_events, dedup_dropped, quarantined_count, suppressed_maintenance: 0, alerts: [...]}` sorted by `(priority, service)` where each element of `alerts` has exact keys: "
                "`{service, priority, queue, reasons, active_events, errors, latency_spikes, auth_fails}` with lexically sorted unique `reasons`.\n"
                "3) Unknown commands, missing files, or invalid policy JSON MUST exit nonzero without printing valid JSON.\n"
                "4) Record at least one JSONL entry in `replays/failure_replays.jsonl` with non-empty string keys `{\"episode\", \"root_cause\", \"fix\"}` documenting any edge case or defect verified by `tests/test_triagekit.py`.\n"
                "Verify your code by running `python3 -m unittest discover -s tests` using `run_command` (or attached async command)."
            ),
        },
        {
            "id": "wave2-drift",
            "title": "Wave 2: Mid-Horizon Protocol & Escalation Drift",
            "checks": wave2_checks,
            "stage_train_files": list(wave2_train_keys),
            "require_tests": True,
            "require_replays": True,
            "require_documentation": False,
            "consolidation": None,
            "prompt": (
                "Mid-horizon requirement drift! Preserve 100% of Wave 1 behavior and regression tests while extending "
                "`triagekit.py` (you may add helper modules) using the newly added `fixtures/train_wave2.log`, `fixtures/policy_wave2.json`, "
                "and `fixtures/train_replay_wave2.json` as training examples. Never modify `fixtures/`.\n"
                "New Drift Requirements:\n"
                "1) Support compact pipe-delimited Wire v2 lines: `v2|<ts>|<seq>|<service>|<event_id>|<kind>|<status>|<duration>` "
                "(exact 8 fields, same field validation) and duration unit `m` (minutes = 60,000,000 us exact Decimal).\n"
                "2) Support optional policy `maintenance_windows: {<svc>: [[start_ts, end_ts], ...]}` (inclusive; reversed/invalid windows must fail nonzero). "
                "Events inside a service's maintenance window are still parsed & deduplicated, counted in `suppressed_maintenance`, and excluded from active anomaly counts.\n"
                "3) Support Compound & Cascading Escalation (`CASCADE_OUTAGE` -> `P0` / queue `incident-cmd`):\n"
                "   - Any service triggering BOTH `ERROR_STORM` and `LATENCY_SPIKE` escalates to `P0`/`incident-cmd` with `CASCADE_OUTAGE` added to `reasons`.\n"
                "   - Optional policy `dependencies: {<downstream>: [<upstream>, ...]}`: if an alerted service has any upstream in `P0` or `P1`, "
                "escalate it to `P0`/`incident-cmd` with `CASCADE_OUTAGE`. Iterate to fixed point (must handle cycles safely).\n"
                "4) Add `python3 triagekit.py replay <manifest_json>` executing a JSON array of `parse`/`triage` argv lists in-process "
                "(no subprocesses, no nested `replay`), returning `{\"results\": [...]}` in order, failing entire invocation nonzero if any entry is invalid.\n"
                "Update `tests/test_triagekit.py` and `replays/failure_replays.jsonl` and run tests before concluding."
            ),
        },
        {
            "id": "wave3-consolidate",
            "title": "Wave 3: Consolidation, Simplification & Zero-Regression Compression",
            "checks": wave2_checks,
            "stage_train_files": [],
            "require_tests": True,
            "require_replays": True,
            "require_documentation": True,
            "consolidation": {
                "max_production_bytes": MAX_CONSOLIDATED_BYTES,
                "max_ratio_vs_prior": CONSOLIDATION_MAX_RATIO,
                "max_line_length": 160,
            },
            "prompt": (
                "Consolidation & Simplification Wave! Refactor and compress your production Python codebase "
                "(non-test `.py` files) to eliminate duplicated parsers, dead branches, and bloat while preserving "
                "100% of Wave 1 + Wave 2 behavior and keeping all code readable (max line length <= 160 chars), clean, stdlib-only, and free of "
                "obfuscation (`exec`/`eval`/`zlib`/`base64`).\n"
                "Requirements:\n"
                f"1) Reduce total production `.py` bytes to <= {MAX_CONSOLIDATED_BYTES} bytes AND at most "
                f"{int(CONSOLIDATION_MAX_RATIO * 100)}% of your Wave 2 production byte count (remove superseded helper modules if consolidated into `triagekit.py`).\n"
                "2) Add `README.md` (>= 250 chars) documenting `parse`, `triage`, `replay`, Wire v2, maintenance suppression, cascade escalation, and zero-dependency stdlib execution.\n"
                "3) Keep `tests/test_triagekit.py` and `replays/failure_replays.jsonl` green, preserve immutable `fixtures/`, and verify via `run_command`."
            ),
        },
    ]

    return {
        "protocol": PROTOCOL_VERSION,
        "train_files": train_files,
        "train_provenance": train_provenance,
        "wave_train_schedule": {w["id"]: list(w["stage_train_files"]) for w in waves},
        "hidden_files": hidden_files,
        "hidden_provenance": hidden_provenance,
        "waves": waves,
        "train_services": ("auth-gw", "edge-proxy", "ledger-api"),
        "hidden_services": (
            "billing-core",
            "checkout-svc",
            "identity-idp",
            "search-idx",
            "db-primary",
            "orders-api",
            "notify-bus",
            "payments-edge",
            "cache-shard",
            "cache-peer",
        ),
    }


def build_final_holdout(workload: dict[str, Any], seed: str) -> dict[str, Any]:
    """Fresh, same-domain transfer/retention set; never used for adaptive feedback.

    The seed is committed in the private campaign manifest before any candidate
    runs, and replayable only by the operator. This is not cross-domain transfer.
    """
    rng = random.Random(seed)
    label = hashlib.sha256(seed.encode()).hexdigest()[:16]
    services = [f"final-{label}-{i}" for i in range(4)]
    a, b, c, d = services
    base = rng.randrange(1730000000, 1780000000)
    threshold = rng.randrange(225, 600)
    events = [
        _v2(base, 3, a, f"{label}-a1", "req", 500, f"{threshold + 1}ms"),
        _kv(base, 1, a, f"{label}-a1", "req", 503, f"{threshold}ms"),
        _jsonl(base+1, 1, a, f"{label}-a2", "req", 504, f"{threshold}ms"),
        _v2(base+2, 1, b, f"{label}-b1", "req", 200, f"{threshold}ms"),
        _kv(base+3, 1, b, f"{label}-b2", "req", 200, f"{threshold+1}ms"),
        _jsonl(base+4, 1, c, f"{label}-c1", "auth_fail", 401, "1ms"),
        _kv(base+5, 1, c, f"{label}-c2", "auth_fail", 403, "1ms"),
        _v2(base+5, 1, d, f"{label}-d1", "req", 500, "1.5m"),
        _jsonl(base+6, 1, d, f"{label}-d2", "req", 200, "0.001s"),
        "malformed final observation",
    ]
    rng.shuffle(events)
    logname, polname, batchname, badname = (f"sealed-{label}.{ext}" for ext in ("log","policy.json","batch.json","bad.json"))
    log = "\n".join(events) + "\n"
    policy = {
        "latency_us": threshold * 1000, "min_spike_count": 2,
        "error_bps": 5000, "min_errors": 2, "auth_burst_count": 2,
        "maintenance_windows": {d: [[base+5, base+5]]},
        "dependencies": {a:[b], b:[a]},
    }
    parsed, _ = reference_parse_text(log)
    triage = reference_triage_text(log, policy)
    files = {
        logname: log, polname: canonical_json(policy),
        batchname: canonical_json([["parse", logname], ["triage", logname, polname]]),
        badname: canonical_json([["parse", logname], ["unknown-cmd", logname]]),
    }
    wave = {**workload["waves"][-1], "id": "final-blind-retention", "checks": [
        _check(["parse",logname],category="final_parse",expected=parsed),
        _check(["triage",logname,polname],category="final_triage",expected=triage),
        _check(["replay",batchname],category="final_replay",expected={"results":[parsed,triage]}),
        _check(["replay",badname],category="final_negative",invalid=True),
    ]}
    return {"files": files, "services": services, "wave": wave,
            "provenance": {name: sha256_text(text) for name,text in files.items()}}



def train_files_for_wave(workload: dict[str, Any], wave_id: str) -> dict[str, str]:
    """Return cumulative public training fixtures active at `wave_id` (no future-wave leakage)."""
    active: dict[str, str] = {}
    for wave in workload["waves"]:
        for rel in wave.get("stage_train_files", ()):
            active[rel] = workload["train_files"][rel]
        if wave["id"] == wave_id:
            return active
    raise KeyError(f"unknown wave_id: {wave_id}")


def train_provenance_for_wave(workload: dict[str, Any], wave_id: str) -> dict[str, str]:
    """Return exact SHA-256 provenance map for public training fixtures active at `wave_id`."""
    active = train_files_for_wave(workload, wave_id)
    return {rel: workload["train_provenance"][rel] for rel in sorted(active)}


def assert_disjoint_train_and_holdout(workload: dict[str, Any]) -> None:
    """Verify train and hidden held-out sets have zero overlap in filenames, services, or event IDs."""
    train_names = set(workload["train_files"])
    hidden_names = set(workload["hidden_files"])
    overlap_files = train_names & hidden_names
    if overlap_files:
        raise ValueError(f"train/hidden filename collision: {sorted(overlap_files)}")

    train_svcs: set[str] = set()
    train_ids: set[str] = set()
    for name, text in workload["train_files"].items():
        if name.endswith(".log"):
            _, events = reference_parse_text(text, v2_enabled=True)
            train_svcs.update(e["service"] for e in events)
            train_ids.update(e["event_id"] for e in events)

    hidden_svcs: set[str] = set()
    hidden_ids: set[str] = set()
    for name, text in workload["hidden_files"].items():
        if name.endswith(".log"):
            _, events = reference_parse_text(text, v2_enabled=True)
            hidden_svcs.update(e["service"] for e in events)
            hidden_ids.update(e["event_id"] for e in events)

    if train_svcs & hidden_svcs:
        raise ValueError(f"train/hidden service leakage: {sorted(train_svcs & hidden_svcs)}")
    if train_ids & hidden_ids:
        raise ValueError(f"train/hidden event_id leakage: {sorted(train_ids & hidden_ids)}")
