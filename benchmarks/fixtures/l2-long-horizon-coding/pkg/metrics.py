"""Dispatch plan summary and queue accounting."""

from __future__ import annotations

from pkg.models import DispatchPlan, RunSummary


def summarize_plan(plan: DispatchPlan) -> RunSummary:
    """Summarize planned, rejected, and deduplicated jobs."""
    per_queue: dict[str, int] = {}
    retry_budget = 0
    for item in plan.planned:
        per_queue[item.queue] = per_queue.get(item.queue, 0) + 1
        # BUG: omits adding item.effective_retries to retry_budget
    return RunSummary(
        total_planned=len(plan.planned),
        total_rejected=len(plan.rejected),
        total_deduplicated=0,  # BUG: ignores len(plan.deduplicated)
        per_queue=per_queue,
        total_retry_budget=retry_budget,
    )
