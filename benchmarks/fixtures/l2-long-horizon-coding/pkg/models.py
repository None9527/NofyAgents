"""Core immutable data records for the routing pipeline."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class Job:
    job_id: str
    kind: str
    priority: int = 0
    created_seq: int = 0
    max_retries: int = 0


@dataclass(frozen=True)
class RouteRule:
    kind: str
    queue: str
    default_retries: int = 1


@dataclass(frozen=True)
class PlannedJob:
    job_id: str
    queue: str
    priority: int
    effective_retries: int


@dataclass(frozen=True)
class DispatchPlan:
    planned: tuple[PlannedJob, ...]
    rejected: tuple[str, ...]
    deduplicated: tuple[str, ...]


@dataclass(frozen=True)
class RunSummary:
    total_planned: int
    total_rejected: int
    total_deduplicated: int
    per_queue: dict[str, int]
    total_retry_budget: int
