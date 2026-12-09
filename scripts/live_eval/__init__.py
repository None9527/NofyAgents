"""Production Live-LLM evaluation runner, telemetry collector, and report engine for Nofy."""
from __future__ import annotations

REPORT_PROTOCOL = "nofy.live_eval_report/v1"
EVAL_SPEC_PROTOCOL = "nofy.eval/v1"
DIAGNOSIS_MAX_BYTES = 8192

ROOT_CAUSE_BUCKETS = (
    "model_reasoning",
    "tool_contract_friction",
    "kernel_sandbox_defect",
    "timeout_or_budget",
)

FRICTION_CATEGORIES = (
    "tool_schema_error",
    "context_truncation",
    "approval_loop",
    "sandbox_false_positive",
    "subagent_stall",
    "verifier_failed",
    "budget_exceeded",
    "timeout",
    "transport_error",
    "kernel_error",
    "security_violation",
    "crash_recovery_mismatch",
)
