"""Top-level workflow execution orchestrator."""

from __future__ import annotations

from workflow.metrics import compute_summary
from workflow.models import PlannedExecution
from workflow.parser import parse_nodes, parse_policy
from workflow.planner import schedule_dag
from workflow.policy import apply_policy


def run_workflow(payload: dict[str, object]) -> dict[str, object]:
    """Execute parse -> policy -> schedule -> metrics pipeline."""
    raw_nodes = payload.get("nodes", [])
    raw_policy = payload.get("policy")
    raw_lane_cap = payload.get("lane_cap")
    if not isinstance(raw_nodes, list):
        raise ValueError("nodes must be a list")
    if raw_policy is not None and not isinstance(raw_policy, dict):
        raise ValueError("policy must be an object")
    lane_cap = int(raw_lane_cap) if raw_lane_cap is not None else None
    if lane_cap is not None and lane_cap <= 0:
        raise ValueError("lane_cap must be positive")

    nodes = parse_nodes(raw_nodes)
    policy = parse_policy(raw_policy)
    retained, skipped = apply_policy(nodes, policy)
    ordered = schedule_dag(retained)
    plan = PlannedExecution(nodes=tuple(ordered), skipped=skipped)
    summary = compute_summary(plan, lane_cap=lane_cap)

    summary_out: dict[str, object] = {
        "total_scheduled": summary.total_scheduled,
        "skipped_count": summary.skipped_count,
        "critical_path_ms": summary.critical_path_ms,
        "total_cost_units": summary.total_cost_units,
        "per_lane": dict(sorted(summary.per_lane.items())),
    }
    if summary.critical_path_nodes:
        summary_out["critical_path_nodes"] = list(summary.critical_path_nodes)
    if summary.lane_overflow is not None:
        summary_out["lane_overflow"] = dict(sorted(summary.lane_overflow.items()))

    return {
        "order": [n.node_id for n in plan.nodes],
        "skipped": list(plan.skipped),
        "costs": {n.node_id: n.cost_units for n in plan.nodes},
        "summary": summary_out,
    }
