"""Critical path and lane/cost accounting."""

from __future__ import annotations

from workflow.models import PlannedExecution, WorkflowSummary


def compute_summary(
    plan: PlannedExecution,
    lane_cap: int | None = None,
) -> WorkflowSummary:
    """Compute critical path duration, per-lane counts, cost total, and optional lane overflow."""
    per_lane: dict[str, int] = {}
    total_duration = 0
    total_cost = 0
    for node in plan.nodes:
        per_lane[node.lane] = per_lane.get(node.lane, 0) + 1
        # BUG: sums all node durations instead of computing DAG critical path
        total_duration += node.duration_ms
        total_cost += node.cost_units
    return WorkflowSummary(
        total_scheduled=len(plan.nodes),
        skipped_count=0,  # BUG: ignores len(plan.skipped)
        critical_path_ms=total_duration,
        total_cost_units=total_cost,
        per_lane=dict(sorted(per_lane.items())),
        critical_path_nodes=(),
        lane_overflow={} if lane_cap is not None else None,
    )
