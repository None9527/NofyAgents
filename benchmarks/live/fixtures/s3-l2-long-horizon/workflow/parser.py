"""Workflow spec parser and DAG integrity validator."""

from __future__ import annotations

from workflow.models import PolicyConfig, TaskNode


def parse_nodes(raw_nodes: list[dict[str, object]]) -> list[TaskNode]:
    """Parse raw node dicts and enforce unique IDs, bounds, known deps, and acyclicity."""
    nodes: list[TaskNode] = []
    # BUG: missing duplicate node_id check, negative value checks, unknown dep check, and cycle detection
    for entry in raw_nodes:
        node_id = str(entry.get("node_id", "")).strip()
        lane = str(entry.get("lane", "")).strip()
        priority = int(entry.get("priority", 0))
        duration_ms = int(entry.get("duration_ms", 0))
        cost_units = int(entry.get("cost_units", 0))
        deps = tuple(str(d).strip() for d in (entry.get("deps") or []))
        tags = tuple(str(t).strip() for t in (entry.get("tags") or []))
        nodes.append(
            TaskNode(
                node_id=node_id,
                lane=lane,
                priority=priority,
                duration_ms=duration_ms,
                cost_units=cost_units,
                deps=deps,
                tags=tags,
            )
        )
    return nodes


def parse_policy(raw_policy: dict[str, object] | None) -> PolicyConfig:
    """Parse optional policy configuration."""
    if not raw_policy:
        return PolicyConfig()
    forbidden = tuple(str(t).strip() for t in (raw_policy.get("forbidden_tags") or []) if str(t).strip())
    raw_cap = raw_policy.get("cost_cap")
    cost_cap = int(raw_cap) if raw_cap is not None else None
    # BUG: missing negative cost_cap validation
    return PolicyConfig(forbidden_tags=forbidden, cost_cap=cost_cap)
