"""Physical dispatch measurement distinct from logical main-loop starts."""
from __future__ import annotations


def measured_physical_calls(stats: dict) -> int:
    """Exact native task-ledger delta, including compaction/repair calls.

    Never estimate from model_started or model usage events: a single logical
    sample may dispatch multiple provider requests, and a context-policy sample
    may not emit model_started at all. Require reconciled, complete evidence.
    """
    if stats.get("budget_accounting_error") != 0:
        raise ValueError("task ledger not exactly reconciled")
    used = stats.get("ledger_used") or {}
    prior = stats.get("prior_ledger_used") or {}
    current, previous = used.get("model_calls"), prior.get("model_calls", 0)
    if type(current) is not int or type(previous) is not int or previous < 0 or current < previous:
        raise ValueError("task ledger physical call counter missing or invalid")
    return current - previous


def physical_dispatch_matches(stats: dict, before: dict, after: dict) -> bool:
    try:
        native = measured_physical_calls(stats)
    except ValueError:
        return False
    first, last = before.get("admitted_attempts"), after.get("admitted_attempts")
    return type(first) is int and type(last) is int and native == last - first > 0
