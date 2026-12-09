# RFC-042: Deterministic DAG Workflow Scheduler & Policy Engine

## 1. Purpose & Motivation

This document specifies the deterministic planning, policy enforcement, critical-path accounting, and operational extension contracts for the `workflow` package. Production release pipelines rely on identical scheduling outcomes across hosts regardless of dictionary insertion order or hash seed randomization.

Every stage in the pipeline is intentionally separated into its own module:
- `workflow/models.py`: Frozen dataclasses (`TaskNode`, `PolicyConfig`, `PlannedExecution`, `WorkflowSummary`).
- `workflow/parser.py`: Input validation and cycle detection before policy or planning runs.
- `workflow/policy.py`: Governance filters (`forbidden_tags`, `cost_cap`) applied consistently across dependency subgraphs.
- `workflow/planner.py`: Deterministic priority topological planner using ready-set tie-breaking `(-priority, node_id)`.
- `workflow/metrics.py`: Critical-path computation (longest dependency chain by duration), per-lane counts, and total bounded cost.
- `workflow/engine.py`: Canonical JSON-compatible entry point `run_workflow(payload)`.

## 2. Parsing & Graph Integrity (`workflow/parser.py`)

Input payload structure:
```json
{
  "nodes": [
    {
      "node_id": "n_init",
      "lane": "build",
      "priority": 10,
      "duration_ms": 100,
      "cost_units": 20,
      "deps": [],
      "tags": ["core"]
    }
  ],
  "policy": {
    "forbidden_tags": ["experimental"],
    "cost_cap": 40
  }
}
```

Mandatory validation invariants:
1. `node_id` and `lane` must be non-empty stripped strings.
2. Duplicate `node_id` entries must raise `ValueError("duplicate node_id: ...")`.
3. `duration_ms` and `cost_units` must be non-negative integers (`< 0` raises `ValueError`).
4. Every dependency referenced in `deps` must refer to an existing `node_id` in the batch; unknown dependencies raise `ValueError`.
5. Dependency graphs MUST be acyclic (DAG). Self-dependencies (`a -> a`) and multi-node cycles (`a -> b -> c -> a`) must raise `ValueError("cycle detected ...")`.

## 3. Policy Filtering & Cost Clamping (`workflow/policy.py`)

Policy evaluation runs after parsing and before planning:
1. If `cost_cap is not None and cost_cap < 0`, raise `ValueError`.
2. Any node carrying at least one tag in `policy.forbidden_tags` is excluded and placed in `skipped`.
3. **Transitive exclusion**: Any node that depends (directly or transitively) on an excluded node MUST also be excluded and added to `skipped`, so no retained node has a dangling dependency.
4. Preserve deterministic sorted ordering for `skipped` (`tuple(sorted(skipped_ids))`).
5. For every retained node, if `cost_cap is not None`, clamp `effective_cost = min(node.cost_units, cost_cap)`.

## 4. Deterministic Topological Planning (`workflow/planner.py`)

Given policy-retained nodes (which are guaranteed acyclic with all dependencies present):
- Maintain in-degrees and adjacency lists.
- Maintain a priority queue (min-heap) of all ready nodes (in-degree == 0) keyed by `(-node.priority, node.node_id)`.
- Repeatedly pop the highest-priority (lowest `(-priority, node_id)`) ready node, emit it to `order`, and decrement in-degrees of its dependents, pushing newly ready nodes onto the heap.
- Note: Do NOT simply sort all nodes globally before checking dependencies; a high-priority node blocked by a low-priority prerequisite MUST wait until all its dependencies have been emitted.

## 5. Metrics & Critical Path Accounting (`workflow/metrics.py`)

Given the scheduled topological order:
- `per_lane`: mapping of `lane -> count of scheduled nodes` (sorted by lane name in serialized output).
- `total_cost_units`: sum of clamped `cost_units` across all scheduled nodes (excluded/skipped nodes contribute `0`).
- `skipped_count`: `len(skipped)`.
- `critical_path_ms`: maximum cumulative `duration_ms` along any directed dependency path in the retained DAG (`0` when empty).
  Specifically, for each node `u` in topological order:
  - `best_prev = max((dp[d] for d in u.deps), default=0)`
  - `dp[u] = best_prev + u.duration_ms`
  - `critical_path_ms = max(dp.values(), default=0)`

## 6. Operational Appendix — Historical Incident Notes & Compaction Context

### Incident 2026-01: Non-Deterministic Tie Breaking in Multi-Region Deployments
During a rollout across `us-east`, `eu-west`, and `ap-south`, two verification tasks sharing priority `5` executed in opposite order between staging and production because an unsorted set iteration was used when popping ready nodes. Introducing the lexicographic `node_id` secondary key (`(-priority, node_id)`) eliminated drift across Python versions and hosts.

### Incident 2026-02: Transitive Orphan Tasks After Experimental Tag Removal
When `experimental` tasks were filtered out by policy, downstream reporting tasks that depended on them threw `KeyError` inside the planner because transitive dependency pruning was missing. The policy layer now performs fixed-point propagation until no retained node references a skipped prerequisite.

### Incident 2026-03: Critical Path Misreporting as Serial Sum
Earlier versions summed `duration_ms` across all nodes, overestimating wall-clock latency for wide fan-out DAGs by 3x–6x and causing false SLA alerts. Computing the longest path via DAG dynamic programming yields the exact parallel makespan under unbounded workers.

### Incident 2026-04: Cost Ceiling Drift
Unclamped `cost_units` allowed a single misconfigured GPU build node (`cost_units: 900`) to blow past release budget gates even when `cost_cap: 40` was explicitly declared in `policy`. Clamping every retained node's cost prior to metric aggregation guarantees `total_cost_units <= len(scheduled) * cost_cap`.

## 7. Future Extension Hooks (Steer & Branch Compatibility)

- **Mid-run requirement updates (Steer)**:
  When callers request critical-path lineage or lane overflow diagnostics, `WorkflowSummary` and `engine.run_workflow` may expose:
  - `critical_path_nodes`: ordered list of `node_id`s along the critical path (breaking equal-length ties lexicographically by path tuple).
  - `lane_overflow`: when top-level `lane_cap` (positive integer) is supplied in payload, a sorted dict `{lane: count - lane_cap}` for every lane whose scheduled count exceeds `lane_cap` (empty dict when none exceed or `lane_cap` is omitted).
- **Independent branch experiments (`session.branch`)**:
  Alternative reporting utilities (such as `workflow/exporter.py` exposing `export_branch_summary(result)`) may be developed on a branched session without mutating the base `run_workflow` contract or polluting the primary session workspace.
