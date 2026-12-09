"""Deterministic job planner."""

from __future__ import annotations

from pkg.models import DispatchPlan, Job, PlannedJob, RouteRule


def build_plan(jobs: list[Job], rules: list[RouteRule]) -> DispatchPlan:
    """Assign queues to jobs (needs dedup, priority + created_seq + job_id sorting)."""
    rule_map = {rule.kind: rule for rule in rules}
    planned: list[PlannedJob] = []
    rejected: list[str] = []
    # BUG: does not deduplicate repeated job_ids or sort deterministically
    for job in jobs:
        rule = rule_map.get(job.kind)
        if rule is None:
            rejected.append(job.job_id)
            continue
        retries = job.max_retries if job.max_retries > 0 else rule.default_retries
        planned.append(
            PlannedJob(
                job_id=job.job_id,
                queue=rule.queue,
                priority=job.priority,
                effective_retries=retries,
            )
        )
    return DispatchPlan(
        planned=tuple(planned),
        rejected=tuple(rejected),
        deduplicated=(),
    )
