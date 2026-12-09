"""Immutable data structures for the DAG workflow scheduler."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class TaskNode:
    node_id: str
    lane: str
    priority: int
    duration_ms: int
    cost_units: int
    deps: tuple[str, ...] = ()
    tags: tuple[str, ...] = ()


@dataclass(frozen=True)
class PolicyConfig:
    forbidden_tags: tuple[str, ...] = ()
    cost_cap: int | None = None


@dataclass(frozen=True)
class PlannedExecution:
    nodes: tuple[TaskNode, ...]
    skipped: tuple[str, ...]


@dataclass(frozen=True)
class WorkflowSummary:
    total_scheduled: int
    skipped_count: int
    critical_path_ms: int
    total_cost_units: int
    per_lane: dict[str, int]
    critical_path_nodes: tuple[str, ...] = ()
    lane_overflow: dict[str, int] | None = None
