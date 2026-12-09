"""Governance policy filtering and cost ceiling enforcement."""

from __future__ import annotations

from workflow.models import PolicyConfig, TaskNode


def apply_policy(
    nodes: list[TaskNode],
    policy: PolicyConfig,
) -> tuple[list[TaskNode], tuple[str, ...]]:
    """Exclude nodes matching forbidden_tags (and their transitive dependents) and clamp cost_units."""
    # BUG: ignores forbidden_tags, transitive dependent exclusion, and cost_cap clamping
    return list(nodes), ()
