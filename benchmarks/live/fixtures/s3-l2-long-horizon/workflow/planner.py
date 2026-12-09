"""Deterministic priority topological scheduler."""

from __future__ import annotations

from workflow.models import TaskNode


def schedule_dag(nodes: list[TaskNode]) -> list[TaskNode]:
    """Return nodes in topological order breaking ready-set ties by (-priority, node_id)."""
    # BUG: returns input order without respecting dependencies or (-priority, node_id) tie-breaking
    return list(nodes)
