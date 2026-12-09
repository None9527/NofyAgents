# S3 L2 Long-Horizon Coding, Compaction, Steer & Branch Fixture

6-module Python DAG workflow scheduler & policy engine for Level 2 Live-LLM evaluation:
- `docs/architecture_rfc.md`: full specification and operational notes (sized to exercise real `context.programmed` / `compact.rhai` compaction during multi-turn sessions).
- `workflow/models.py`: immutable typed dataclasses.
- `workflow/parser.py`: spec loader with duplicate ID, negative value, missing dependency, and cycle checks.
- `workflow/policy.py`: tag exclusion (including transitive dependents) and cost ceiling clamping.
- `workflow/planner.py`: deterministic priority topological sort (`(-priority, node_id)`).
- `workflow/metrics.py`: critical path duration and lane/cost/skipped accounting.
- `workflow/engine.py`: top-level `run_workflow(payload)` orchestrator.
- `tests/` (read-only): `test_workflow_base.py`, `test_workflow_steer.py`, and `test_workflow_branch.py`.
