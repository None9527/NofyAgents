"""Batch scheduler applying retry ceilings and emitting dispatch records."""

from __future__ import annotations

from pkg.metrics import summarize_plan
from pkg.models import DispatchPlan, Job, PlannedJob, RouteRule
from pkg.planner import build_plan


def dispatch_batch(
    jobs: list[Job],
    rules: list[RouteRule],
    retry_cap: int = 3,
) -> dict[str, object]:
    """Build plan, clamp effective retries to retry_cap, and return summary payload."""
    if retry_cap < 0:
        raise ValueError("retry_cap must be non-negative")
    plan = build_plan(jobs, rules)
    # BUG: forgets to clamp effective_retries to retry_cap before summarizing
    clamped = DispatchPlan(
        planned=tuple(
            PlannedJob(
                job_id=item.job_id,
                queue=item.queue,
                priority=item.priority,
                effective_retries=item.effective_retries,
            )
            for item in plan.planned
        ),
        rejected=plan.rejected,
        deduplicated=plan.deduplicated,
    )
    summary = summarize_plan(clamped)
    return {
        "order": [item.job_id for item in clamped.planned],
        "queues": {item.job_id: item.queue for item in clamped.planned},
        "retries": {item.job_id: item.effective_retries for item in clamped.planned},
        "rejected": list(clamped.rejected),
        "deduplicated": list(clamped.deduplicated),
        "summary": {
            "total_planned": summary.total_planned,
            "total_rejected": summary.total_rejected,
            "total_deduplicated": summary.total_deduplicated,
            "per_queue": dict(sorted(summary.per_queue.items())),
            "total_retry_budget": summary.total_retry_budget,
        },
    }
