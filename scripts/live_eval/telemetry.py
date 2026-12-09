"""Telemetry extraction, hard assertion evaluation, and root-cause friction classification."""
from __future__ import annotations

import collections
from dataclasses import dataclass, field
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


def _is_reserved_fallback_usage(provider: Any) -> bool:
    """Check if ModelUsage info.provider marks unseparated reserved_upper_bound accounting."""
    current = provider
    depth = 0
    while isinstance(current, dict) and depth < 4:
        depth += 1
        if current.get("accounting") == "reserved_upper_bound":
            return True
        current = current.get("underlying")
    return False


def analyze_event_trace(events: list[dict[str, Any]]) -> dict[str, Any]:
    """Extract exact token ledger, tool inventory, schema errors, latencies, and anomalies from runtime events."""
    confirmed_in = 0
    confirmed_out = 0
    raw_usage_events = 0
    compaction_events = 0
    steer_events = 0
    approval_events = 0
    human_gate_events = 0
    model_calls = 0
    max_step = 0
    tool_calls_total = 0
    tool_call_counts: dict[str, int] = collections.Counter()
    tool_error_counts: dict[str, int] = collections.Counter()
    tool_errors = 0
    malformed_tool_calls = 0
    schema_errors = 0
    call_id_to_name: dict[str, str] = {}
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
            if first_delta_ts is None and isinstance(ts, int):
                first_delta_ts = ts

        elif etype == "model_completed":
            out = ev.get("output")
            if isinstance(out, str):
                last_output = out
            if first_model_complete_ts is None and isinstance(ts, int):
                first_model_complete_ts = ts

        elif etype == "model_usage":
            raw_usage_events += 1
            in_tok = int(ev.get("input_tokens") or 0)
            out_tok = int(ev.get("output_tokens") or 0)
            info = ev.get("info") or {}
            provider = info.get("provider") if isinstance(info, dict) else {}
            if isinstance(provider, dict) and provider.get("purpose") == "context_compaction":
                compaction_events += 1
            if not _is_reserved_fallback_usage(provider):
                confirmed_in += in_tok
                confirmed_out += out_tok
            else:
                anomalies.append("excluded reserved_upper_bound fallback usage")
            if isinstance(info, dict):
                if info.get("structured_output") is not None:
                    structured_output = info.get("structured_output")
                if info.get("refusal") is not None:
                    refusal = str(info.get("refusal"))
                    anomalies.append(f"model refusal: {refusal[:120]}")

        elif etype == "tool_started":
            call = ev.get("call") or {}
            if isinstance(call, dict):
                cname = str(call.get("name") or "unknown")
                cid = str(call.get("id") or "")
                tool_calls_total += 1
                tool_call_counts[cname] += 1
                if cid:
                    call_id_to_name[cid] = cname

        elif etype == "tool_completed":
            is_err = bool(ev.get("is_error"))
            cid = str(ev.get("call_id") or "")
            cname = call_id_to_name.get(cid, "unknown")
            if is_err:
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

        elif etype == "terminated":
            final_status = str(ev.get("status") or "unknown")
            reason = ev.get("reason")
            if reason is not None:
                reason_str = str(reason)
                error_message = reason_str[:256]
                low_r = reason_str.lower()
                if "approval" in low_r:
                    approval_events += 1
                if "human" in low_r:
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
        "confirmed_input_tokens": confirmed_in,
        "confirmed_output_tokens": confirmed_out,
        "total_confirmed_tokens": total_tokens,
        "budget_accounting_error": abs(total_tokens - (confirmed_in + confirmed_out)),
        "tool_calls": tool_calls_total,
        "tool_call_counts": dict(sorted(tool_call_counts.items())),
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
    assertions: list[HardAssertion] = field(default_factory=list)
    wall_ms: int = 0
    first_token_or_turn_ms: int | None = None
    verifier_wall_ms: int | None = None
    confirmed_input_tokens: int = 0
    confirmed_output_tokens: int = 0
    total_confirmed_tokens: int = 0
    budget_accounting_error: int = 0
    steps: int = 0
    tool_calls: int = 0
    tool_call_counts: dict[str, int] = field(default_factory=dict)
    tool_errors: int = 0
    tool_error_counts: dict[str, int] = field(default_factory=dict)
    malformed_tool_calls: int = 0
    schema_errors: int = 0
    diagnosis_bytes: int = 0
    orphan_process_count: int = 0
    sandbox_verified: bool = True
    crash_recovery_diff: dict[str, Any] | None = None
    diagnosis: dict[str, Any] | None = None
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
            "case_id": self.case_id,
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
    if not case.sandbox_verified:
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
    if case.budget_accounting_error > 0:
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
