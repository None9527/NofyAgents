"""Top-level pipeline entrypoint combining config, models, and scheduler."""

from __future__ import annotations

from pkg.config import load_rules
from pkg.models import Job
from pkg.scheduler import dispatch_batch


def run_pipeline(payload: dict[str, object]) -> dict[str, object]:
    """Execute full routing pipeline from JSON-compatible payload."""
    raw_rules = payload.get("rules", [])
    raw_jobs = payload.get("jobs", [])
    retry_cap = int(payload.get("retry_cap", 3))
    if not isinstance(raw_rules, list) or not isinstance(raw_jobs, list):
        raise ValueError("rules and jobs must be lists")
    rules = load_rules(raw_rules)
    jobs: list[Job] = []
    for entry in raw_jobs:
        if not isinstance(entry, dict):
            raise ValueError("each job must be an object")
        job_id = str(entry.get("job_id", "")).strip()
        kind = str(entry.get("kind", "")).strip()
        if not job_id or not kind:
            raise ValueError("job_id and kind must be non-empty")
        jobs.append(
            Job(
                job_id=job_id,
                kind=kind,
                priority=int(entry.get("priority", 0)),
                created_seq=int(entry.get("created_seq", 0)),
                max_retries=int(entry.get("max_retries", 0)),
            )
        )
    return dispatch_batch(jobs, rules, retry_cap=retry_cap)
