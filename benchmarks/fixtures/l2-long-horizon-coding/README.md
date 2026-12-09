# L2 Long-Horizon Coding Fixture

Medium 6-module Python task routing and scheduling pipeline for Level 2 benchmarks:
- `pkg/models.py`: typed records (`Job`, `RouteRule`, `PlannedJob`, `DispatchPlan`, `RunSummary`)
- `pkg/config.py`: route rule parsing and duplicate/invalid rule validation
- `pkg/planner.py`: prioritized planning with deterministic tie-breaking and idempotent dedup
- `pkg/metrics.py`: queue depth and retry budget accounting
- `pkg/scheduler.py`: batch dispatch with retry clamping
- `pkg/cli.py`: end-to-end pipeline entrypoint
- `tests/` (read-only): integration and boundary regression suites
