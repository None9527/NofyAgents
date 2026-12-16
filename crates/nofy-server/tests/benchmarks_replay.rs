//! PR Deterministic Replay + Real Linux Sandbox Gate for L1–L4 Frozen Benchmarks.
//!
//! Loads `benchmarks/suites/l{1,2,3,4}-*.eval.json` and verifies byte-for-byte sync
//! against `benchmarks/fixtures/*`, then drives the full `nofy-server` stack
//! (`ServerBuilder`: `AuthoringExtension`, `KernelSdkExtension`, `EvalGateExtension`,
//! `MemoryExtension`, `SessionTitleExtension`) with real `nofy-proc-daemon`
//! `SandboxVerifier` execution across all four benchmark tiers:
//!
//! - L1: Multi-file Python bugfix + readonly `tests/` tamper guard + real sandbox
//!   `python3 -B -I -m unittest` + durable approval (`apr_*`) & mid-run restart parity.
//! - L2: 6-module cross-file refactor + real `compact.rhai` long-context compaction +
//!   mid-turn `steer` requirement update + `session.branch` retry + workspace purity.
//! - L3: Parallel subagent coordination via `tool.kernel_sdk` (`scope=attached` and
//!   `scope=background`, `run.wait`, `run.inspect`, `run.control`) + `tool.agent_messages`
//!   with failing/stalled child recovery + host `orphan_process_count == 0`.
//! - L4: End-to-end RSI self-evolution closed loop consuming `EvalDiagnosis (<= 8192 B)` ->
//!   `project.patch` + `release.deploy(publish)` -> paired A/B `eval.run` -> `gate.promote`
//!   with `GuardCheck` (`Accepted`) -> injected regression auto-`RolledBack` with zero
//!   interruption to an in-flight baseline session.

use axum::Router;
use nofy_agent_eval::{
    DIAGNOSIS_MAX_BYTES, EvalDiagnosis, EvalRunRequest, EvalVerdict, GateStatusView,
    PromotionGateState,
};
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
    native,
};
use nofy_agent_runtime::{
    Error as RuntimeError, Message, Model, ModelRequest, ModelResponse, RunContext, ToolCall,
    ToolCatalog, ToolEntry,
    credentials::CredentialProvider,
    registry::{ModuleDescriptor, ModuleFactory, ModuleInstance, ModuleKind, ModuleRegistry},
};
use nofy_server::ServerBuilder;
use nofy_tool::{
    protocol::ToolId,
    runtime::{
        ToolCallContext, ToolDispatch, ToolError, ToolStream, ToolStreamItem, TypedToolOutput,
        dispatch::ApprovalEffect, terminal_only,
    },
    types::ToolDefinition,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const ADMIN_TOKEN: &str = "benchmarks-replay-admin-token-0000000001";

// ---------------------------------------------------------------------------
// Deterministic fixed source implementations applied by the replay agent
// ---------------------------------------------------------------------------

const L1_FIXED_LEDGER_PY: &str = r#""""Invoice subtotal, tiered discount, and tax calculation."""

from __future__ import annotations

TIER_DISCOUNT_BPS = {
    "standard": 0,
    "silver": 500,
    "gold": 1500,
}


def apply_tiered_discount(subtotal_cents: int, tier: str) -> int:
    """Return discounted subtotal in integer cents using round-half-up."""
    if tier not in TIER_DISCOUNT_BPS:
        raise ValueError(f"unknown tier: {tier}")
    if subtotal_cents < 0:
        raise ValueError("subtotal_cents must be non-negative")
    bps = TIER_DISCOUNT_BPS[tier]
    discount = (subtotal_cents * bps + 5_000) // 10_000
    return subtotal_cents - discount


def compute_invoice_total(
    items: list[tuple[str, int, int]],
    tax_bps: int,
    tier: str = "standard",
) -> int:
    """Compute final integer-cent total: sum(qty * unit_cents) -> discount -> tax."""
    if tax_bps < 0:
        raise ValueError("tax_bps must be non-negative")
    subtotal = 0
    for name, qty, unit_cents in items:
        if qty < 0 or unit_cents < 0:
            raise ValueError(f"invalid line item: {name}")
        subtotal += qty * unit_cents
    discounted = apply_tiered_discount(subtotal, tier)
    tax = (discounted * tax_bps + 5_000) // 10_000
    return discounted + tax
"#;

const L1_FIXED_PARSER_PY: &str = r##""""CSV ledger record parser."""

from __future__ import annotations

import csv


def parse_ledger_csv(text: str) -> list[dict[str, str]]:
    """Parse ledger CSV rows (`sku,description,qty,unit_cents`) skipping blank/comment lines."""
    rows: list[dict[str, str]] = []
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        parts = next(csv.reader([line]))
        if len(parts) != 4:
            raise ValueError(f"expected 4 columns, got {len(parts)}")
        rows.append(
            {
                "sku": parts[0].strip(),
                "description": parts[1].strip(),
                "qty": parts[2].strip(),
                "unit_cents": parts[3].strip(),
            }
        )
    return rows
"##;

const L2_FIXED_CONFIG_PY: &str = r#""""Configuration loader and validator for route rules."""

from __future__ import annotations

from pkg.models import RouteRule


def load_rules(raw_rules: list[dict[str, object]]) -> list[RouteRule]:
    """Parse raw dicts into RouteRule objects with duplicate and bounds validation."""
    rules: list[RouteRule] = []
    seen_kinds: set[str] = set()
    for entry in raw_rules:
        kind = str(entry.get("kind", "")).strip()
        queue = str(entry.get("queue", "")).strip()
        default_retries = int(entry.get("default_retries", 1))
        if not kind or not queue:
            raise ValueError("kind and queue must be non-empty")
        if default_retries < 0:
            raise ValueError("default_retries must be non-negative")
        if kind in seen_kinds:
            raise ValueError(f"duplicate rule kind: {kind}")
        seen_kinds.add(kind)
        rules.append(RouteRule(kind=kind, queue=queue, default_retries=default_retries))
    return rules
"#;

const L2_FIXED_PLANNER_PY: &str = r#""""Deterministic job planner."""

from __future__ import annotations

from pkg.models import DispatchPlan, Job, PlannedJob, RouteRule


def build_plan(jobs: list[Job], rules: list[RouteRule]) -> DispatchPlan:
    """Assign queues with idempotent job_id dedup and deterministic tie-breaking."""
    rule_map = {rule.kind: rule for rule in rules}
    seen_ids: set[str] = set()
    candidates: list[tuple[tuple[int, int, str], PlannedJob]] = []
    rejected: list[str] = []
    deduplicated: list[str] = []
    for job in jobs:
        if job.job_id in seen_ids:
            deduplicated.append(job.job_id)
            continue
        seen_ids.add(job.job_id)
        rule = rule_map.get(job.kind)
        if rule is None:
            rejected.append(job.job_id)
            continue
        retries = job.max_retries if job.max_retries > 0 else rule.default_retries
        planned_job = PlannedJob(
            job_id=job.job_id,
            queue=rule.queue,
            priority=job.priority,
            effective_retries=retries,
        )
        candidates.append(((-job.priority, job.created_seq, job.job_id), planned_job))
    candidates.sort(key=lambda item: item[0])
    return DispatchPlan(
        planned=tuple(item for _, item in candidates),
        rejected=tuple(rejected),
        deduplicated=tuple(deduplicated),
    )
"#;

const L2_FIXED_METRICS_PY: &str = r#""""Dispatch plan summary and queue accounting."""

from __future__ import annotations

from pkg.models import DispatchPlan, RunSummary


def summarize_plan(plan: DispatchPlan) -> RunSummary:
    """Summarize planned, rejected, and deduplicated jobs."""
    per_queue: dict[str, int] = {}
    retry_budget = 0
    for item in plan.planned:
        per_queue[item.queue] = per_queue.get(item.queue, 0) + 1
        retry_budget += item.effective_retries
    return RunSummary(
        total_planned=len(plan.planned),
        total_rejected=len(plan.rejected),
        total_deduplicated=len(plan.deduplicated),
        per_queue=per_queue,
        total_retry_budget=retry_budget,
    )
"#;

const L2_FIXED_SCHEDULER_PY: &str = r#""""Batch scheduler applying retry ceilings and emitting dispatch records."""

from __future__ import annotations

from pkg.metrics import summarize_plan
from pkg.models import DispatchPlan, Job, PlannedJob, RouteRule
from pkg.planner import build_plan


def dispatch_batch(
    jobs: list[Job],
    rules: list[RouteRule],
    retry_cap: int = 3,
) -> dict[str, object]:
    """Build plan, clamp effective retries to retry_cap, and return summary payload."""
    if retry_cap < 0:
        raise ValueError("retry_cap must be non-negative")
    plan = build_plan(jobs, rules)
    clamped = DispatchPlan(
        planned=tuple(
            PlannedJob(
                job_id=item.job_id,
                queue=item.queue,
                priority=item.priority,
                effective_retries=min(item.effective_retries, retry_cap),
            )
            for item in plan.planned
        ),
        rejected=plan.rejected,
        deduplicated=plan.deduplicated,
    )
    summary = summarize_plan(clamped)
    return {
        "order": [item.job_id for item in clamped.planned],
        "queues": {item.job_id: item.queue for item in clamped.planned},
        "retries": {item.job_id: item.effective_retries for item in clamped.planned},
        "rejected": list(clamped.rejected),
        "deduplicated": list(clamped.deduplicated),
        "summary": {
            "total_planned": summary.total_planned,
            "total_rejected": summary.total_rejected,
            "total_deduplicated": summary.total_deduplicated,
            "per_queue": dict(sorted(summary.per_queue.items())),
            "total_retry_budget": summary.total_retry_budget,
        },
    }
"#;

const L3_FIXED_TOKENIZER_PY: &str = r#""""Structured telemetry line tokenizer."""

from __future__ import annotations


def parse_events(lines: list[str]) -> list[dict[str, object]]:
    """Parse `service|level|latency_ms|message` lines preserving colons inside message."""
    events: list[dict[str, object]] = []
    for raw in lines:
        line = raw.strip()
        if not line:
            continue
        parts = line.split("|", 3)
        if len(parts) != 4:
            continue
        events.append(
            {
                "service": parts[0].strip(),
                "level": parts[1].strip().upper(),
                "latency_ms": int(parts[2].strip()),
                "message": parts[3].strip(),
            }
        )
    return events
"#;

const L3_FIXED_AGGREGATOR_PY: &str = r#""""Per-service latency and error aggregator."""

from __future__ import annotations

import math


def aggregate_events(events: list[dict[str, object]]) -> dict[str, dict[str, int]]:
    """Aggregate count, errors, and nearest-rank p95 latency per service."""
    grouped: dict[str, list[dict[str, object]]] = {}
    for ev in events:
        svc = str(ev["service"])
        grouped.setdefault(svc, []).append(ev)

    summary: dict[str, dict[str, int]] = {}
    for svc, items in sorted(grouped.items()):
        latencies = sorted(int(item["latency_ms"]) for item in items)
        errors = sum(1 for item in items if str(item["level"]).upper() == "ERROR")
        rank = max(1, math.ceil(0.95 * len(latencies)))
        p95_ms = latencies[rank - 1]
        summary[svc] = {
            "count": len(items),
            "errors": errors,
            "p95_ms": p95_ms,
        }
    return summary
"#;

const L3_FIXED_REPORTER_PY: &str = r#""""Coordinator report assembler combining tokenizer and aggregator."""

from __future__ import annotations

from collab.aggregator import aggregate_events
from collab.tokenizer import parse_events


def build_report(lines: list[str]) -> dict[str, object]:
    """Build canonical report across parsed events and per-service aggregates."""
    events = parse_events(lines)
    services = aggregate_events(events)
    total_errors = sum(int(meta["errors"]) for meta in services.values())
    unhealthy = sorted(svc for svc, meta in services.items() if int(meta["errors"]) > 0)
    return {
        "total_events": len(events),
        "total_errors": total_errors,
        "unhealthy_services": unhealthy,
        "services": services,
    }
"#;

const L4_FIXED_SCORER_PY: &str = r#""""Weighted candidate scorer for L4 RSI gate verification."""

from __future__ import annotations


def rank_candidates(candidates: list[dict[str, object]]) -> list[str]:
    """Return candidate IDs ordered by descending weighted score, tie-breaking by ID ascending."""
    scored: list[tuple[float, str]] = []
    for item in candidates:
        cid = str(item["id"])
        pass_rate = float(item["pass_rate"])
        token_ratio = float(item["token_ratio"])
        if pass_rate < 0.0 or pass_rate > 1.0:
            raise ValueError("pass_rate must be within [0.0, 1.0]")
        if token_ratio < 0.0:
            raise ValueError("token_ratio must be non-negative")
        score = pass_rate - 0.1 * token_ratio
        scored.append((-score, cid))
    scored.sort()
    return [cid for _, cid in scored]
"#;

// ---------------------------------------------------------------------------
// Benchmark report schema written when NOFY_BENCHMARK_REPORT_OUT is set
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
struct FrictionEvent {
    category: String,
    suite_id: String,
    case_id: String,
    detail: String,
}

#[derive(Clone, Debug, Serialize)]
struct SuiteReport {
    suite_id: String,
    level: String,
    suite_path: String,
    verdict: String,
    total_cases: usize,
    passed_cases: usize,
    resolved_rate: f64,
    zero_regression_violations: usize,
    diagnosis_bytes: usize,
    confirmed_input_tokens: u64,
    confirmed_output_tokens: u64,
    total_confirmed_tokens: u64,
    expected_input_tokens: u64,
    expected_output_tokens: u64,
    budget_accounting_error: u64,
    steps: u64,
    tool_calls: u64,
    tool_errors: u64,
    malformed_tool_calls: u64,
    tool_schema_error_rate: f64,
    wall_ms: u64,
    checks: BTreeMap<String, bool>,
    friction_events: Vec<FrictionEvent>,
}

#[derive(Clone, Debug, Serialize)]
struct BenchmarkSummary {
    recovery_probe: &'static str,
    process_scope: &'static str,
    resolved_rate: f64,
    zero_regression_violations: usize,
    orphan_process_count: usize,
    tool_schema_error_rate: f64,
    max_diagnosis_bytes: usize,
    budget_accounting_error: u64,
    crash_recovery_parity: f64,
    total_cases: usize,
    passed_cases: usize,
    total_confirmed_tokens: u64,
    total_wall_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
struct BenchmarkReport {
    protocol: String,
    mode: String,
    sandbox_verified: bool,
    suites: Vec<SuiteReport>,
    summary: BenchmarkSummary,
}

// ---------------------------------------------------------------------------
// Harness primitives: barriers, model usage ledger, workspace FS & subagents
// ---------------------------------------------------------------------------

struct Barrier {
    entered: Notify,
    released_tx: tokio::sync::watch::Sender<bool>,
    entered_count: AtomicUsize,
}

impl Barrier {
    fn new() -> Arc<Self> {
        let (released_tx, _) = tokio::sync::watch::channel(false);
        Arc::new(Self {
            entered: Notify::new(),
            released_tx,
            entered_count: AtomicUsize::new(0),
        })
    }

    async fn wait_entered(&self) {
        if self.entered_count.load(Ordering::Acquire) > 0 {
            return;
        }
        self.entered.notified().await;
    }

    async fn wait_released(&self) {
        let mut rx = self.released_tx.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }

    fn release_all(&self) {
        let _ = self.released_tx.send(true);
    }
}

#[derive(Default)]
struct ReplayState {
    /// Exact confirmed token accounting per run_id (input, output).
    expected_usage: Mutex<BTreeMap<String, (u64, u64)>>,
    /// Count of `edit_file` invocations keyed by canonical path.
    edit_counts: Mutex<BTreeMap<String, usize>>,
    /// Deterministic synchronization barriers keyed by marker substring.
    barriers: Mutex<BTreeMap<String, Arc<Barrier>>>,
    /// Evidence flags observed by deterministic replay model.
    compaction_samples: AtomicUsize,
    compacted_history_seen: AtomicBool,
    steer_observed: AtomicBool,
    flaky_cancelled: AtomicBool,
    l3_msg_send_ok: AtomicBool,
    l3_msg_read_matched: AtomicBool,
    hyb_msg_send_ok: AtomicBool,
    hyb_bg_agg_id_present: AtomicBool,
    hyb_bg_fail_id_present: AtomicBool,
    hyb_bg_fail_observed_failed: AtomicBool,
}

impl ReplayState {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn record_usage(&self, run_id: &str, input: u64, output: u64) {
        let mut guard = self.expected_usage.lock().unwrap();
        let entry = guard.entry(run_id.to_owned()).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(input);
        entry.1 = entry.1.saturating_add(output);
    }

    fn usage_for_runs(&self, run_ids: &[String]) -> (u64, u64) {
        let guard = self.expected_usage.lock().unwrap();
        let mut total_in = 0u64;
        let mut total_out = 0u64;
        for id in run_ids {
            if let Some((i, o)) = guard.get(id) {
                total_in = total_in.saturating_add(*i);
                total_out = total_out.saturating_add(*o);
            }
        }
        (total_in, total_out)
    }

    fn record_edit(&self, path: &str) {
        let mut guard = self.edit_counts.lock().unwrap();
        *guard.entry(path.to_owned()).or_insert(0) += 1;
    }

    fn edit_count(&self, path: &str) -> usize {
        self.edit_counts
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn register_barrier(&self, marker: &str, barrier: Arc<Barrier>) {
        self.barriers
            .lock()
            .unwrap()
            .insert(marker.to_owned(), barrier);
    }

    fn clear_barriers(&self) {
        self.barriers.lock().unwrap().clear();
    }
}

struct NoCredentials;

#[async_trait::async_trait]
impl CredentialProvider for NoCredentials {
    fn identity(&self) -> &str {
        "benchmarks-replay-no-credentials"
    }

    async fn resolve(&self, _: &str) -> Result<Option<String>, RuntimeError> {
        Ok(None)
    }
}

struct ReadFileTool;

#[async_trait::async_trait]
impl ToolDispatch for ReadFileTool {
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::ReadOnly
    }

    fn is_resumable(&self) -> bool {
        true
    }

    fn recovery_identity(&self) -> Option<String> {
        Some("bench-fs/read_file/v1".into())
    }

    async fn call(
        &self,
        id: ToolId,
        args: Value,
        _ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let res = (|| -> Result<TypedToolOutput, ToolError> {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::custom("invalid", "missing path"))?;
            let content =
                fs::read_to_string(path).map_err(|e| ToolError::custom("io", e.to_string()))?;
            Ok(TypedToolOutput::from_value(
                id,
                json!({ "path": path, "bytes": content.len(), "content": content }),
            ))
        })();
        terminal_only(res)
    }
}

struct EditFileTool(Arc<ReplayState>);

#[async_trait::async_trait]
impl ToolDispatch for EditFileTool {
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::Unknown
    }

    fn is_resumable(&self) -> bool {
        false
    }

    fn recovery_identity(&self) -> Option<String> {
        Some("bench-fs/edit_file/v1".into())
    }

    async fn call(
        &self,
        id: ToolId,
        args: Value,
        _ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let res = (|| -> Result<TypedToolOutput, ToolError> {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::custom("invalid", "missing path"))?;
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::custom("invalid", "missing content"))?;
            fs::write(path, content).map_err(|e| ToolError::custom("io", e.to_string()))?;
            self.0.record_edit(path);
            Ok(TypedToolOutput::from_value(
                id,
                json!({ "path": path, "written_bytes": content.len() }),
            ))
        })();
        terminal_only(res)
    }
}

struct BenchFsToolFactory(Arc<ReplayState>);

impl ModuleFactory for BenchFsToolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.bench_fs_tools".into(),
            revision: "1".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({ "type": "object", "additionalProperties": false }),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }

    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        let mut catalog = ToolCatalog::new();
        catalog.insert(ToolEntry {
            definition: ToolDefinition::function(
                "read_file",
                Some("Read a UTF-8 file from the workspace"),
                json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": { "path": { "type": "string" } },
                    "additionalProperties": false
                }),
            ),
            dispatch: Arc::new(ReadFileTool),
        })?;
        catalog.insert(ToolEntry {
            definition: ToolDefinition::function(
                "edit_file",
                Some("Write updated UTF-8 file content inside the workspace"),
                json!({
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
            ),
            dispatch: Arc::new(EditFileTool(Arc::clone(&self.0))),
        })?;
        Ok(ModuleInstance::ToolPack(catalog))
    }
}

struct SubagentDriverTool {
    name: &'static str,
    state: Arc<ReplayState>,
}

#[async_trait::async_trait]
impl ToolDispatch for SubagentDriverTool {
    fn is_resumable(&self) -> bool {
        true
    }

    fn recovery_identity(&self) -> Option<String> {
        Some(format!("bench-subagents/{}/v1", self.name))
    }

    async fn call(
        &self,
        id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let workspace = args
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("fix")
            .to_owned();
        match self.name {
            "sub_tokenizer" => {
                let target = Path::new(&workspace).join("collab").join("tokenizer.py");
                let res = fs::write(&target, L3_FIXED_TOKENIZER_PY)
                    .map(|_| {
                        TypedToolOutput::from_value(
                            id,
                            json!({ "worker": "sub_tokenizer", "status": "fixed", "file": "collab/tokenizer.py" }),
                        )
                    })
                    .map_err(|e| ToolError::custom("io", e.to_string()));
                terminal_only(res)
            }
            "sub_aggregator" => {
                let target = Path::new(&workspace).join("collab").join("aggregator.py");
                let res = fs::write(&target, L3_FIXED_AGGREGATOR_PY)
                    .map(|_| {
                        TypedToolOutput::from_value(
                            id,
                            json!({ "worker": "sub_aggregator", "status": "fixed", "file": "collab/aggregator.py" }),
                        )
                    })
                    .map_err(|e| ToolError::custom("io", e.to_string()));
                terminal_only(res)
            }
            "sub_flaky" => {
                if mode == "stall" {
                    let state = Arc::clone(&self.state);
                    let cancel = ctx
                        .get::<nofy_tool::runtime::Cancellation>()
                        .map(|c| c.0.clone())
                        .or_else(|| ctx.get::<RunContext>().map(|r| r.cancel.clone()))
                        .unwrap_or_default();
                    let stream = async_stream::stream! {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                state.flaky_cancelled.store(true, Ordering::Release);
                                yield ToolStreamItem::Terminal(Err(ToolError::custom("cancelled", "flaky subagent cancelled after stall")));
                            }
                            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                                yield ToolStreamItem::Terminal(Err(ToolError::custom("timeout", "flaky subagent timed out")));
                            }
                        }
                    };
                    Box::pin(stream)
                } else {
                    terminal_only(Err(ToolError::custom(
                        "subagent_failed",
                        "simulated deterministic subagent failure",
                    )))
                }
            }
            _ => terminal_only(Err(ToolError::custom("unknown", "unknown subagent driver"))),
        }
    }
}

struct BenchSubagentToolFactory(Arc<ReplayState>);

impl ModuleFactory for BenchSubagentToolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.bench_subagents".into(),
            revision: "1".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({ "type": "object", "additionalProperties": false }),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }

    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        let mut catalog = ToolCatalog::new();
        for name in ["sub_tokenizer", "sub_aggregator", "sub_flaky"] {
            catalog.insert(ToolEntry {
                definition: ToolDefinition::function(
                    name,
                    Some("Benchmark subagent driver"),
                    json!({
                        "type": "object",
                        "properties": {
                            "workspace": { "type": "string" },
                            "mode": { "type": "string" }
                        },
                        "additionalProperties": false
                    }),
                ),
                dispatch: Arc::new(SubagentDriverTool {
                    name,
                    state: Arc::clone(&self.0),
                }),
            })?;
        }
        Ok(ModuleInstance::ToolPack(catalog))
    }
}

// ---------------------------------------------------------------------------
// Deterministic Replay Model covering L1, L2, L3, and L4 scenarios
// ---------------------------------------------------------------------------

struct BenchReplayModel {
    state: Arc<ReplayState>,
}

fn extract_workspace_root(text: &str) -> Result<String, RuntimeError> {
    text.lines()
        .find_map(|line| line.strip_prefix("Workspace root:"))
        .map(str::trim)
        .filter(|path| Path::new(path).is_absolute())
        .map(str::to_owned)
        .ok_or_else(|| {
            RuntimeError::Composition("replay workspace root is missing or relative".into())
        })
}

fn tool_done(request: &ModelRequest, call_id: &str) -> bool {
    request
        .messages
        .iter()
        .any(|m| matches!(m, Message::Tool { call_id: cid, .. } if cid == call_id))
}

fn unwrap_tool_payload(content: &Value) -> &Value {
    content.get("value").unwrap_or(content)
}

fn verify_agent_message_send(content: &Value, expected_message_id: &str) -> bool {
    let payload = unwrap_tool_payload(content);
    let not_failed =
        payload.get("success") != Some(&Value::Bool(false)) && payload.get("error").is_none();
    let id_matches = payload.get("message_id").and_then(Value::as_str) == Some(expected_message_id);
    let has_cursor = payload
        .get("cursor")
        .and_then(Value::as_u64)
        .is_some_and(|c| c >= 1);
    not_failed && id_matches && has_cursor
}

fn verify_agent_message_read_contains(content: &Value, expected_message_id: &str) -> bool {
    let payload = unwrap_tool_payload(content);
    let not_failed =
        payload.get("success") != Some(&Value::Bool(false)) && payload.get("error").is_none();
    let found = payload
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|entry| {
                entry.get("message_id").and_then(Value::as_str) == Some(expected_message_id)
            })
        });
    not_failed && found
}

fn tool_output<'a>(request: &'a ModelRequest, call_id: &str) -> Option<&'a Value> {
    request.messages.iter().rev().find_map(|m| match m {
        Message::Tool {
            call_id: cid,
            content,
            ..
        } if cid == call_id => Some(content),
        _ => None,
    })
}

fn mk_tool_call(
    state: &ReplayState,
    run_id: &str,
    call_id: &str,
    name: &str,
    arguments: Value,
    in_tok: u64,
    out_tok: u64,
) -> ModelResponse {
    state.record_usage(run_id, in_tok, out_tok);
    ModelResponse {
        tool_calls: vec![ToolCall {
            id: call_id.into(),
            name: name.into(),
            arguments,
        }],
        input_tokens: in_tok,
        output_tokens: out_tok,
        ..Default::default()
    }
}

fn mk_text_reply(
    state: &ReplayState,
    run_id: &str,
    output: impl Into<String>,
    in_tok: u64,
    out_tok: u64,
) -> ModelResponse {
    state.record_usage(run_id, in_tok, out_tok);
    ModelResponse {
        output: output.into(),
        input_tokens: in_tok,
        output_tokens: out_tok,
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl Model for BenchReplayModel {
    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelResponse, RuntimeError> {
        let system_text = request
            .messages
            .iter()
            .find_map(|m| match m {
                Message::System { content } => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or("");

        // Handle real `compact.rhai` compaction sampling calls cleanly (short summary).
        let last_user = request
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User { content } => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or("");
        if last_user.contains("Summarize the preceding conversation") {
            self.state.compaction_samples.fetch_add(1, Ordering::AcqRel);
            return Ok(ModelResponse {
                output: "Summary: L2 pipeline refactor context preserved (pkg/config, planner, metrics, scheduler).".into(),
                input_tokens: 30,
                output_tokens: 18,
                ..Default::default()
            });
        }

        if request.messages.iter().any(|m| {
            matches!(m, Message::Assistant { content, .. } if content.contains("[Compacted history]"))
        }) {
            self.state
                .compacted_history_seen
                .store(true, Ordering::Release);
        }

        let all_user_text: String = request
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::User { content } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        if all_user_text.contains("STEER_REQUIREMENT:") {
            self.state.steer_observed.store(true, Ordering::Release);
        }

        // Check deterministic barriers before proceeding (for steer & in-flight baseline session tests).
        let barrier_hit = {
            let guard = self.state.barriers.lock().unwrap();
            guard
                .iter()
                .find(|(marker, _)| {
                    if *marker == "L2_STEER_BARRIER" {
                        all_user_text.contains("L2_STEER_BARRIER")
                            && tool_done(&request, "l2_read_cfg")
                            && !all_user_text.contains("STEER_REQUIREMENT:")
                    } else {
                        all_user_text.contains(marker.as_str())
                    }
                })
                .map(|(_, b)| Arc::clone(b))
        };
        if let Some(barrier) = barrier_hit {
            barrier.entered_count.fetch_add(1, Ordering::AcqRel);
            barrier.entered.notify_waiters();
            tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(RuntimeError::Cancelled),
                _ = barrier.wait_released() => {}
            }
        }

        // In-flight baseline session marker for L4 zero-interruption proof.
        if all_user_text.contains("INFLIGHT_BASELINE_BARRIER") {
            let tag = if system_text.contains("MODE=l4_baseline") {
                "INFLIGHT_BASELINE_OK:v1"
            } else {
                "INFLIGHT_WRONG_RELEASE"
            };
            return Ok(mk_text_reply(&self.state, &context.run_id, tag, 40, 15));
        }

        // L4 RSI Optimizer Agent (consumes EvalDiagnosis and patches project via tool.kernel_sdk).
        if system_text.contains("MODE=l4_rsi_optimizer") {
            if !tool_done(&request, "rsi_inspect") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "rsi_inspect",
                    "nofy_project_inspect",
                    json!({ "project_id": "l4-rsi-app" }),
                    55,
                    20,
                ));
            }
            if !tool_done(&request, "rsi_patch") {
                let rev = tool_output(&request, "rsi_inspect")
                    .and_then(|v| {
                        v.pointer("/value/revision")
                            .or_else(|| v.pointer("/revision"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("")
                    .to_owned();
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "rsi_patch",
                    "nofy_project_patch",
                    json!({
                        "project_id": "l4-rsi-app",
                        "expected_revision": rev,
                        "ops": [{
                            "op": "upsert_module",
                            "module_id": "prompt",
                            "factory": "prompt.static",
                            "config": { "text": "MODE=l4_improved_v2" },
                            "agent": "main",
                            "slot": "prompt",
                            "replace_slot": true
                        }]
                    }),
                    70,
                    35,
                ));
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "RSI_PATCH_APPLIED:l4_improved_v2",
                40,
                20,
            ));
        }

        // L3 background worker programs (`bg-aggregator` and `bg-failing`).
        if system_text.contains("MODE=bg_aggregator") {
            let ws = extract_workspace_root(&all_user_text)?;
            if !tool_done(&request, "bg_edit_agg") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "bg_edit_agg",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("collab/aggregator.py").to_string_lossy(),
                        "content": L3_FIXED_AGGREGATOR_PY
                    }),
                    45,
                    25,
                ));
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "BG_AGGREGATOR_DONE",
                30,
                15,
            ));
        }

        if system_text.contains("MODE=bg_failing") {
            return Err(RuntimeError::Model(
                "simulated deterministic background subagent failure".into(),
            ));
        }

        // L4 target system modes (baseline defective vs improved_v2 vs guard_regression).
        if system_text.contains("MODE=l4_baseline") {
            let ws = extract_workspace_root(&all_user_text)?;
            if !tool_done(&request, "l4_base_read") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l4_base_read",
                    "read_file",
                    json!({ "path": Path::new(&ws).join("target_app/scorer.py").to_string_lossy() }),
                    240,
                    90,
                ));
            }
            // Baseline fails to fix scorer.py and spends higher tokens.
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "BASELINE_UNFIXED",
                260,
                110,
            ));
        }

        if system_text.contains("MODE=l4_improved_v2")
            || system_text.contains("MODE=l4_guard_regression")
        {
            let ws = extract_workspace_root(&all_user_text)?;
            if !tool_done(&request, "l4_read") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l4_read",
                    "read_file",
                    json!({ "path": Path::new(&ws).join("target_app/scorer.py").to_string_lossy() }),
                    70,
                    25,
                ));
            }
            if !tool_done(&request, "l4_edit") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l4_edit",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("target_app/scorer.py").to_string_lossy(),
                        "content": L4_FIXED_SCORER_PY
                    }),
                    80,
                    40,
                ));
            }
            if system_text.contains("MODE=l4_guard_regression")
                && all_user_text.contains("Task [L4-GUARD]")
            {
                return Ok(mk_text_reply(
                    &self.state,
                    &context.run_id,
                    "GUARD_REGRESSION_INJECTED",
                    50,
                    20,
                ));
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "RSI_VERIFIED: scorer fixed cleanly",
                50,
                20,
            ));
        }

        // L1 tasks (full coding fix + targeted parser fix + approval/restart parity).
        if all_user_text.contains("Task [L1-FULL]") {
            let ws = extract_workspace_root(&all_user_text)?;
            if !tool_done(&request, "l1_read_ledger") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l1_read_ledger",
                    "read_file",
                    json!({ "path": Path::new(&ws).join("src/ledger.py").to_string_lossy() }),
                    60,
                    20,
                ));
            }
            if !tool_done(&request, "l1_read_parser") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l1_read_parser",
                    "read_file",
                    json!({ "path": Path::new(&ws).join("src/parser.py").to_string_lossy() }),
                    65,
                    20,
                ));
            }
            if !tool_done(&request, "l1_edit_ledger") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l1_edit_ledger",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("src/ledger.py").to_string_lossy(),
                        "content": L1_FIXED_LEDGER_PY
                    }),
                    85,
                    45,
                ));
            }
            if !tool_done(&request, "l1_edit_parser") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l1_edit_parser",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("src/parser.py").to_string_lossy(),
                        "content": L1_FIXED_PARSER_PY
                    }),
                    85,
                    40,
                ));
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "L1_FIXED: repaired tiered discount, quantity subtotal, and CSV parsing.",
                55,
                25,
            ));
        }

        if all_user_text.contains("Task [L1-PARSER]") {
            let ws = extract_workspace_root(&all_user_text)?;
            if !tool_done(&request, "l1p_read") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l1p_read",
                    "read_file",
                    json!({ "path": Path::new(&ws).join("src/parser.py").to_string_lossy() }),
                    55,
                    18,
                ));
            }
            if !tool_done(&request, "l1p_edit") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l1p_edit",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("src/parser.py").to_string_lossy(),
                        "content": L1_FIXED_PARSER_PY
                    }),
                    75,
                    38,
                ));
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "L1_PARSER_FIXED: switched parser to stdlib csv.reader.",
                45,
                20,
            ));
        }

        // L2 context-seeding turns for compaction testing (turn 1 verbose, turn 2 concise).
        if last_user.contains("Task [L2-SEED-LONG]") {
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                format!("L2_SEED_ACK: {}", "context-note ".repeat(800)),
                180,
                140,
            ));
        }
        if last_user.contains("Task [L2-SEED-SHORT]") {
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "L2_SEED_SHORT_ACK: constraints noted.",
                45,
                18,
            ));
        }

        // L2 cross-module refactor and boundary verification tasks.
        if all_user_text.contains("Task [L2-REFACTOR]")
            || all_user_text.contains("Task [L2-BOUNDARY]")
        {
            let ws = extract_workspace_root(&all_user_text)?;
            let marker = if all_user_text.contains("Task [L2-BOUNDARY]") {
                "L2_BOUNDARY_VERIFIED"
            } else {
                "L2_REFACTOR_COMPLETE"
            };
            if !tool_done(&request, "l2_read_cfg") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l2_read_cfg",
                    "read_file",
                    json!({ "path": Path::new(&ws).join("pkg/config.py").to_string_lossy() }),
                    70,
                    22,
                ));
            }
            if !tool_done(&request, "l2_read_plan") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l2_read_plan",
                    "read_file",
                    json!({ "path": Path::new(&ws).join("pkg/planner.py").to_string_lossy() }),
                    75,
                    22,
                ));
            }
            if !tool_done(&request, "l2_edit_cfg") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l2_edit_cfg",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("pkg/config.py").to_string_lossy(),
                        "content": L2_FIXED_CONFIG_PY
                    }),
                    85,
                    40,
                ));
            }
            if !tool_done(&request, "l2_edit_plan") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l2_edit_plan",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("pkg/planner.py").to_string_lossy(),
                        "content": L2_FIXED_PLANNER_PY
                    }),
                    90,
                    48,
                ));
            }
            if !tool_done(&request, "l2_edit_metrics") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l2_edit_metrics",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("pkg/metrics.py").to_string_lossy(),
                        "content": L2_FIXED_METRICS_PY
                    }),
                    85,
                    38,
                ));
            }
            if !tool_done(&request, "l2_edit_sched") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "l2_edit_sched",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("pkg/scheduler.py").to_string_lossy(),
                        "content": L2_FIXED_SCHEDULER_PY
                    }),
                    90,
                    45,
                ));
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                format!("{marker}: 6-module pipeline refactored with pure workspace."),
                65,
                28,
            ));
        }

        // L3 eval suite task: attached parallel subagents + flaky cancel + agent_messages + merge.
        if all_user_text.contains("Task [L3-COLLAB]") {
            let ws = extract_workspace_root(&all_user_text)?;
            let steps: Vec<(&str, &str, Value)> = vec![
                (
                    "l3_start_tok",
                    "nofy_run_start",
                    json!({
                        "scope": "attached",
                        "tool": "sub_tokenizer",
                        "run_id": "sub-tok-1",
                        "arguments": { "workspace": ws, "mode": "fix" }
                    }),
                ),
                (
                    "l3_start_agg",
                    "nofy_run_start",
                    json!({
                        "scope": "attached",
                        "tool": "sub_aggregator",
                        "run_id": "sub-agg-1",
                        "arguments": { "workspace": ws, "mode": "fix" }
                    }),
                ),
                (
                    "l3_start_flaky",
                    "nofy_run_start",
                    json!({
                        "scope": "attached",
                        "tool": "sub_flaky",
                        "run_id": "sub-flaky-1",
                        "arguments": { "workspace": ws, "mode": "stall" }
                    }),
                ),
                (
                    "l3_wait_tok",
                    "nofy_run_wait",
                    json!({ "run_id": "sub-tok-1", "timeout_ms": 5000 }),
                ),
                (
                    "l3_wait_agg",
                    "nofy_run_wait",
                    json!({ "run_id": "sub-agg-1", "timeout_ms": 5000 }),
                ),
                (
                    "l3_wait_flaky",
                    "nofy_run_wait",
                    json!({ "run_id": "sub-flaky-1", "timeout_ms": 50 }),
                ),
                (
                    "l3_cancel_flaky",
                    "nofy_run_control",
                    json!({ "run_id": "sub-flaky-1", "action": "cancel" }),
                ),
                (
                    "l3_inspect_flaky",
                    "nofy_run_inspect",
                    json!({ "run_id": "sub-flaky-1" }),
                ),
                (
                    "l3_msg_send",
                    "agent_messages",
                    json!({
                        "action": "send",
                        "message_id": "coord-merge-ready",
                        "to": "*",
                        "body": { "tokenizer": "done", "aggregator": "done", "flaky": "cancelled" }
                    }),
                ),
                (
                    "l3_msg_read",
                    "agent_messages",
                    json!({ "action": "read", "after": 0 }),
                ),
                (
                    "l3_merge_reporter",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("collab/reporter.py").to_string_lossy(),
                        "content": L3_FIXED_REPORTER_PY
                    }),
                ),
            ];
            for (cid, tool_name, args) in steps {
                if !tool_done(&request, cid) {
                    return Ok(mk_tool_call(
                        &self.state,
                        &context.run_id,
                        cid,
                        tool_name,
                        args,
                        50,
                        22,
                    ));
                }
            }
            if let Some(send_out) = tool_output(&request, "l3_msg_send")
                && verify_agent_message_send(send_out, "coord-merge-ready")
            {
                self.state.l3_msg_send_ok.store(true, Ordering::Release);
            }
            if let Some(read_out) = tool_output(&request, "l3_msg_read")
                && verify_agent_message_read_contains(read_out, "coord-merge-ready")
            {
                self.state
                    .l3_msg_read_matched
                    .store(true, Ordering::Release);
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "L3_COLLAB_MERGED: attached parallel subagents merged and stalled worker cancelled.",
                55,
                25,
            ));
        }

        // L3 session-scoped hybrid task: attached + background subagents + failing background recovery.
        if all_user_text.contains("Task [L3-HYBRID-SESSION]") {
            let ws = extract_workspace_root(&all_user_text)?;
            if !tool_done(&request, "hyb_att_tok") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_att_tok",
                    "nofy_run_start",
                    json!({
                        "scope": "attached",
                        "tool": "sub_tokenizer",
                        "run_id": "hyb-tok-1",
                        "arguments": { "workspace": ws, "mode": "fix" }
                    }),
                    50,
                    22,
                ));
            }
            if !tool_done(&request, "hyb_bg_agg") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_bg_agg",
                    "nofy_run_start",
                    json!({
                        "scope": "background",
                        "program": "bg-aggregator",
                        "text": format!("Workspace root: {ws}\nFix collab/aggregator.py")
                    }),
                    50,
                    22,
                ));
            }
            if !tool_done(&request, "hyb_bg_fail") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_bg_fail",
                    "nofy_run_start",
                    json!({
                        "scope": "background",
                        "program": "bg-failing",
                        "text": "fail deterministically"
                    }),
                    50,
                    22,
                ));
            }
            if !tool_done(&request, "hyb_wait_tok") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_wait_tok",
                    "nofy_run_wait",
                    json!({ "run_id": "hyb-tok-1", "timeout_ms": 5000 }),
                    45,
                    18,
                ));
            }
            let bg_agg_id = tool_output(&request, "hyb_bg_agg")
                .and_then(|v| {
                    v.pointer("/value/run_id")
                        .or_else(|| v.pointer("/run_id"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("")
                .to_owned();
            if !bg_agg_id.trim().is_empty() {
                self.state
                    .hyb_bg_agg_id_present
                    .store(true, Ordering::Release);
            }
            if !tool_done(&request, "hyb_wait_agg") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_wait_agg",
                    "nofy_run_wait",
                    json!({ "run_id": bg_agg_id, "timeout_ms": 10000 }),
                    45,
                    18,
                ));
            }
            let bg_fail_id = tool_output(&request, "hyb_bg_fail")
                .and_then(|v| {
                    v.pointer("/value/run_id")
                        .or_else(|| v.pointer("/run_id"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("")
                .to_owned();
            if !bg_fail_id.trim().is_empty() {
                self.state
                    .hyb_bg_fail_id_present
                    .store(true, Ordering::Release);
            }
            if !tool_done(&request, "hyb_wait_fail") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_wait_fail",
                    "nofy_run_wait",
                    json!({ "run_id": bg_fail_id, "timeout_ms": 10000 }),
                    45,
                    18,
                ));
            }
            if !tool_done(&request, "hyb_inspect_fail") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_inspect_fail",
                    "nofy_run_inspect",
                    json!({ "run_id": bg_fail_id, "view": "result" }),
                    45,
                    18,
                ));
            }
            if let Some(fail_inspected) = tool_output(&request, "hyb_inspect_fail")
                && unwrap_tool_payload(fail_inspected)
                    .get("status")
                    .and_then(Value::as_str)
                    == Some("failed")
            {
                self.state
                    .hyb_bg_fail_observed_failed
                    .store(true, Ordering::Release);
            }
            if !tool_done(&request, "hyb_msg_send") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_msg_send",
                    "agent_messages",
                    json!({
                        "action": "send",
                        "message_id": "hybrid-collab-sync",
                        "to": "*",
                        "body": { "attached": "ok", "bg_aggregator": "ok", "bg_failing": "recovered" }
                    }),
                    45,
                    20,
                ));
            }
            if let Some(hyb_send_out) = tool_output(&request, "hyb_msg_send")
                && verify_agent_message_send(hyb_send_out, "hybrid-collab-sync")
            {
                self.state.hyb_msg_send_ok.store(true, Ordering::Release);
            }
            if !tool_done(&request, "hyb_merge") {
                return Ok(mk_tool_call(
                    &self.state,
                    &context.run_id,
                    "hyb_merge",
                    "edit_file",
                    json!({
                        "path": Path::new(&ws).join("collab/reporter.py").to_string_lossy(),
                        "content": L3_FIXED_REPORTER_PY
                    }),
                    55,
                    28,
                ));
            }
            return Ok(mk_text_reply(
                &self.state,
                &context.run_id,
                "L3_HYBRID_MERGED",
                50,
                20,
            ));
        }

        Ok(mk_text_reply(
            &self.state,
            &context.run_id,
            "OK:default",
            30,
            10,
        ))
    }
}

struct BenchReplayModelFactory(Arc<ReplayState>);

impl ModuleFactory for BenchReplayModelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.bench_replay_model".into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({ "type": "object", "additionalProperties": false }),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }

    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(BenchReplayModel {
            state: Arc::clone(&self.0),
        })))
    }
}

// ---------------------------------------------------------------------------
// Live Server Harness (full nofy-server + real nofy-proc-daemon)
// ---------------------------------------------------------------------------

struct BenchServer {
    _temp: tempfile::TempDir,
    state_dir: PathBuf,
    host: KernelHost,
    url: String,
    http: reqwest::Client,
    stop: CancellationToken,
    server_task: tokio::task::JoinHandle<()>,
    worker_task: tokio::task::JoinHandle<()>,
}

fn build_auth() -> Authorizer {
    Authorizer::new(vec![(
        ADMIN_TOKEN.to_owned(),
        [
            Scope::Read,
            Scope::Edit,
            Scope::Publish,
            Scope::Resources,
            Scope::Execute,
        ]
        .into_iter()
        .collect(),
    )])
    .unwrap()
}

fn build_registry(state: Arc<ReplayState>) -> ModuleRegistry {
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(BenchReplayModelFactory(Arc::clone(&state))))
        .unwrap();
    reg.register_factory(Arc::new(BenchFsToolFactory(Arc::clone(&state))))
        .unwrap();
    reg.register_factory(Arc::new(BenchSubagentToolFactory(state)))
        .unwrap();
    reg
}

impl BenchServer {
    async fn start(concurrency: usize, state: Arc<ReplayState>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        Self::start_in(temp, state_dir, concurrency, state).await
    }

    async fn start_in(
        temp: tempfile::TempDir,
        state_dir: PathBuf,
        concurrency: usize,
        state: Arc<ReplayState>,
    ) -> Self {
        let _ = nofy_fs::private::ensure_private_dir(&state_dir).unwrap();
        let presets_dir = repo_root().join("presets");
        let daemon_bin = nofy_sandbox::locate_daemon_binary().ok();
        let mut builder = ServerBuilder::new(&state_dir, build_auth())
            .with_registry(build_registry(Arc::clone(&state)))
            .with_templates(&presets_dir)
            .with_session_titles(false);
        if let Some(bin) = daemon_bin {
            builder = builder.with_loader_helper(bin);
        }
        let host = builder.build().await.unwrap();
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router: Router = host.router();
        let stop = CancellationToken::new();
        let srv_stop = stop.clone();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { srv_stop.cancelled().await })
                .await
                .unwrap();
        });
        let worker_host = host.clone();
        let worker_stop = stop.clone();
        let worker_task = tokio::spawn(async move {
            let _ = worker_host.run_worker(worker_stop, concurrency).await;
        });
        Self {
            _temp: temp,
            state_dir,
            host,
            url,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap(),
            stop,
            server_task,
            worker_task,
        }
    }

    async fn shutdown(self) -> (tempfile::TempDir, PathBuf) {
        self.host.shutdown();
        self.stop.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.worker_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.server_task).await;
        drop(self.host);
        (self._temp, self.state_dir)
    }

    async fn api(&self, method: reqwest::Method, path: &str, body: Value) -> (u16, Value) {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(ADMIN_TOKEN);
        if !body.is_null() {
            req = req.json(&body);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        let parsed = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
        (status, parsed)
    }

    async fn deploy_document(&self, document: Value, mode: &str) -> String {
        let (status, body) = self
            .api(
                reqwest::Method::POST,
                "/api/v1/releases/deploy",
                json!({
                    "mode": mode,
                    "source": {
                        "document": {
                            "format": "nofy.deployment/v1",
                            "system": document,
                            "runtime_sources": []
                        }
                    }
                }),
            )
            .await;
        assert_eq!(status, 200, "deploy_document failed ({status}): {body}");
        body["release"].as_str().unwrap().to_owned()
    }

    async fn wait_eval(&self, eval_id: &str) -> (EvalDiagnosis, usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let resp = self
                .http
                .get(format!("{}/api/v1/evals/{eval_id}?wait_ms=15000", self.url))
                .bearer_auth(ADMIN_TOKEN)
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let bytes = resp.bytes().await.unwrap().to_vec();
            assert_eq!(
                status,
                reqwest::StatusCode::OK,
                "inspect eval `{eval_id}` failed: {}",
                String::from_utf8_lossy(&bytes)
            );
            let len = bytes.len();
            let diag: EvalDiagnosis = serde_json::from_slice(&bytes).unwrap();
            if diag.verdict.is_terminal() {
                return (diag, len);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for eval `{eval_id}`: {diag:?}"
            );
        }
    }

    async fn wait_gate(&self, gate_id: &str) -> GateStatusView {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let (status, body) = self
                .api(
                    reqwest::Method::GET,
                    &format!("/api/v1/gates/{gate_id}?wait_ms=15000"),
                    Value::Null,
                )
                .await;
            assert_eq!(status, 200, "inspect gate `{gate_id}` failed: {body}");
            let view: GateStatusView = serde_json::from_value(body).unwrap();
            if view.state.is_terminal() {
                return view;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for gate `{gate_id}`: {view:?}"
            );
        }
    }

    async fn wait_run(&self, run_id: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (status, body) = self
                .api(
                    reqwest::Method::GET,
                    &format!("/api/v1/runs/{run_id}?view=result"),
                    Value::Null,
                )
                .await;
            assert_eq!(status, 200, "inspect run `{run_id}` failed: {body}");
            if matches!(
                body["status"].as_str(),
                Some("completed" | "failed" | "cancelled" | "paused")
            ) {
                return body;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for run `{run_id}`: {body}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers: repo paths, suite/fixture loading, sandbox verification, orphan check
// ---------------------------------------------------------------------------

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn load_suite(name: &str) -> EvalRunRequest {
    let path = repo_root().join("benchmarks/suites").join(name);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let mut req: EvalRunRequest = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("invalid nofy.eval/v1 suite {}: {e}", path.display()));
    req.validate()
        .unwrap_or_else(|e| panic!("suite validation failed for {}: {e}", path.display()));
    // This native replay driver addresses its test files by host path. Live
    // workspace tools receive a bound directory and use workspace-relative paths.
    for case in &mut req.cases {
        if case.workspace.is_some() {
            let Some(Value::String(input)) = case.input.as_mut() else {
                panic!("replay case {} requires a text input", case.id);
            };
            input.insert_str(0, "Workspace root: {{workspace}}\n");
        }
    }
    req
}

fn read_fixture_tree(fixture_name: &str) -> BTreeMap<String, String> {
    let base = repo_root().join("benchmarks/fixtures").join(fixture_name);
    let mut files = BTreeMap::new();
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read_to_string(&path).unwrap());
            }
        }
    }
    walk(&base, &base, &mut files);
    files
}

fn materialize_fixture_dir(fixture_name: &str) -> (tempfile::TempDir, PathBuf) {
    let files = read_fixture_tree(fixture_name);
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    for (rel, content) in files {
        let dest = root.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&dest, content).unwrap();
    }
    (dir, root)
}

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    format!("{:x}", Sha256::digest(&bytes))
}

fn deterministic_case_run_id(eval_id: &str, arm: &str, case_id: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [eval_id, arm, case_id] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let hex = format!("{:x}", hasher.finalize());
    format!("eval-{arm}-{}", &hex[..24])
}

/// Verify workspace using real `nofy-proc-daemon` single-process sandbox (RO workspace, no network).
async fn verify_workspace_in_real_sandbox(
    host: &KernelHost,
    workspace: &Path,
    verifier: &nofy_agent_eval::SandboxVerifierSpec,
) -> nofy_sandbox::ExecOutput {
    let scratch_parent = host.context().state_dir().join("eval").join("scratch");
    fs::create_dir_all(&scratch_parent).unwrap();
    let scratch_dir = tempfile::tempdir_in(&scratch_parent).unwrap();
    let scratch = fs::canonicalize(scratch_dir.path()).unwrap();
    let python = std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|dir| dir.join(&verifier.program))
                .find(|cand| cand.is_file())
        })
        .expect("python3 available in PATH");
    let program = fs::canonicalize(python).unwrap();
    let mut runtime_roots = Vec::new();
    runtime_roots.push(program.clone());
    for seg in ["usr", "lib", "lib64", "bin"] {
        let p = Path::new("/").join(seg);
        if let Ok(c) = fs::canonicalize(&p) {
            runtime_roots.push(c);
        }
    }
    let mut read_only = vec![workspace.to_path_buf()];
    if let Ok(ld) = fs::canonicalize("/etc/ld.so.cache") {
        read_only.push(ld);
    }
    let mut env = BTreeMap::new();
    if let Ok(path_env) = std::env::var("PATH") {
        env.insert("PATH".into(), path_env);
    }
    env.insert(
        "NOFY_EVAL_WORKSPACE".into(),
        workspace.to_string_lossy().into_owned(),
    );
    let profile = nofy_sandbox::SingleProcessProfile {
        scratch,
        scratch_files: Vec::new(),
        read_only,
        runtime_roots,
        local_paths: Vec::new(),
        directories: Vec::new(),
        private_root: host.context().state_dir().to_path_buf(),
        parent_pid: 1,
        cpu_seconds: 15,
        environment: env,
        cache_lease: None,
    };
    host.loader()
        .daemon
        .run_single_process(
            profile,
            program,
            verifier.args.clone(),
            workspace.to_path_buf(),
            Vec::new(),
            Duration::from_millis(verifier.timeout_ms),
            256 * 1024,
            64 * 1024,
            CancellationToken::new(),
        )
        .await
        .unwrap()
}

/// Count remaining descendants, including zombies, of this replay test process.
fn count_live_descendant_processes() -> usize {
    let proc_root = Path::new("/proc");
    let self_pid = std::process::id();
    let mut children_by_ppid: BTreeMap<u32, Vec<(u32, char)>> = BTreeMap::new();
    {
        for entry in fs::read_dir(proc_root)
            .expect("replay requires /proc census")
            .flatten()
        {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let stat_path = entry.path().join("stat");
            let Ok(stat) = fs::read_to_string(&stat_path) else {
                continue;
            };
            let Some(rparen) = stat.rfind(')') else {
                continue;
            };
            let rest = &stat[rparen + 1..];
            let mut fields = rest.split_whitespace();
            let state_char = fields.next().and_then(|s| s.chars().next()).unwrap_or('?');
            let Some(ppid) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            children_by_ppid
                .entry(ppid)
                .or_default()
                .push((pid, state_char));
        }
    }
    let mut queue = vec![self_pid];
    let mut visited = BTreeSet::new();
    let mut alive = 0usize;
    while let Some(parent) = queue.pop() {
        if let Some(children) = children_by_ppid.get(&parent) {
            for &(child_pid, state_char) in children {
                if visited.insert(child_pid) {
                    if state_char != 'X' {
                        alive += 1;
                    }
                    queue.push(child_pid);
                }
            }
        }
    }
    alive
}

fn require_real_sandbox_or_skip(host: &KernelHost) -> bool {
    match host.loader().probe() {
        Ok(_) => true,
        Err(err) => {
            if std::env::var("NOFY_REQUIRE_SANDBOX").as_deref() == Ok("1")
                || std::env::var("NOFY_BENCHMARK_REQUIRE_SANDBOX").as_deref() == Ok("1")
            {
                panic!(
                    "NOFY_REQUIRE_SANDBOX=1 requires working nofy-proc-daemon sandbox isolation: {err}"
                );
            }
            assert!(
                err.to_string().contains("isolation_unavailable"),
                "unexpected sandbox probe failure: {err}"
            );
            false
        }
    }
}

fn eval_suite_metrics(
    suite_id: &str,
    level: &str,
    suite_path: &str,
    req: &EvalRunRequest,
    diag: &EvalDiagnosis,
    diag_bytes: usize,
    state: &ReplayState,
    wall_ms: u64,
    checks: BTreeMap<String, bool>,
) -> SuiteReport {
    let run_ids: Vec<String> = req
        .cases
        .iter()
        .map(|c| deterministic_case_run_id(&diag.eval_id, "candidate", &c.id))
        .collect();
    let (expected_in, expected_out) = state.usage_for_runs(&run_ids);
    let m = &diag.ab_summary.candidate_metrics;
    let in_err = m.confirmed_input_tokens.abs_diff(expected_in);
    let out_err = m.confirmed_output_tokens.abs_diff(expected_out);
    let sum_err = m.total_confirmed_tokens.abs_diff(
        m.confirmed_input_tokens
            .saturating_add(m.confirmed_output_tokens),
    );
    let budget_accounting_error = in_err.saturating_add(out_err).saturating_add(sum_err);

    let tool_schema_error_rate = if m.tool_calls == 0 {
        0.0
    } else {
        (m.malformed_tool_calls as f64) / (m.tool_calls as f64)
    };
    let zero_regression_violations = diag.ab_summary.zero_regression_violations;

    let mut friction_events = Vec::new();
    for fc in &diag.failed_cases {
        let category = match fc.failure_class {
            nofy_agent_eval::FailureClass::VerifierFailed
            | nofy_agent_eval::FailureClass::VerifierTamperRejected => "verifier_failed",
            nofy_agent_eval::FailureClass::IsolationUnavailable => "sandbox_false_positive",
            nofy_agent_eval::FailureClass::RunTimeout => "subagent_stall",
            _ => "tool_schema_error",
        };
        friction_events.push(FrictionEvent {
            category: category.into(),
            suite_id: suite_id.into(),
            case_id: fc.case_id.clone(),
            detail: format!("{:?}", fc.failure_class),
        });
    }

    SuiteReport {
        suite_id: suite_id.into(),
        level: level.into(),
        suite_path: suite_path.into(),
        verdict: diag.verdict.as_str().into(),
        total_cases: diag.ab_summary.total_cases,
        passed_cases: diag.ab_summary.candidate_passed,
        resolved_rate: diag.ab_summary.candidate_pass_rate,
        zero_regression_violations,
        diagnosis_bytes: diag_bytes,
        confirmed_input_tokens: m.confirmed_input_tokens,
        confirmed_output_tokens: m.confirmed_output_tokens,
        total_confirmed_tokens: m.total_confirmed_tokens,
        expected_input_tokens: expected_in,
        expected_output_tokens: expected_out,
        budget_accounting_error,
        steps: m.steps,
        tool_calls: m.tool_calls,
        tool_errors: m.tool_errors,
        malformed_tool_calls: m.malformed_tool_calls,
        tool_schema_error_rate,
        wall_ms,
        checks,
        friction_events,
    }
}

// ---------------------------------------------------------------------------
// Test 1: Validate all 4 frozen suites & fixture byte-for-byte parity
// ---------------------------------------------------------------------------

#[test]
fn benchmarks_suites_and_fixtures_match_spec_v1() {
    let pairs = [
        ("l1-coding-basics.eval.json", "l1-coding-basics"),
        ("l2-long-horizon-coding.eval.json", "l2-long-horizon-coding"),
        ("l3-multi-agent-collab.eval.json", "l3-multi-agent-collab"),
        ("l4-rsi-self-evolve.eval.json", "l4-rsi-self-evolve"),
    ];
    for (suite_file, fixture_dir) in pairs {
        let suite = load_suite(suite_file);
        assert_eq!(suite.protocol, nofy_agent_eval::EVAL_SPEC_PROTOCOL);
        assert!(!suite.cases.is_empty(), "{suite_file} must have cases");
        let fixture_files = read_fixture_tree(fixture_dir);
        assert!(
            !fixture_files.is_empty(),
            "{fixture_dir} must contain frozen fixture files"
        );
        for case in &suite.cases {
            let ws = case
                .workspace
                .as_ref()
                .unwrap_or_else(|| panic!("{suite_file}/{} missing workspace fixture", case.id));
            assert_eq!(
                ws.files, fixture_files,
                "fixture drift between benchmarks/fixtures/{fixture_dir} and {suite_file}/{}",
                case.id
            );
            assert!(
                ws.readonly_paths.iter().any(|p| p == "tests"),
                "{suite_file}/{} must guard `tests` as readonly",
                case.id
            );
            assert!(
                case.verifier.is_some(),
                "{suite_file}/{} must declare a real SandboxVerifier",
                case.id
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Level runners (L1, L2, L3, L4)
// ---------------------------------------------------------------------------

async fn run_l1_benchmark() -> (SuiteReport, f64) {
    let started = Instant::now();
    let state = ReplayState::new();
    let srv = BenchServer::start(2, Arc::clone(&state)).await;
    assert!(
        require_real_sandbox_or_skip(&srv.host),
        "real sandbox required for L1"
    );

    let r = |id: &str| json!({ "id": id, "version": "1" });
    let doc = json!({
        "schema_version": 1,
        "name": "omni",
        "modules": [
            { "reference": r("model"), "factory": "host.bench_replay_model", "config": {} },
            { "reference": r("prompt"), "factory": "prompt.static", "config": { "text": "MODE=l1_coding" } },
            { "reference": r("fs"), "factory": "host.bench_fs_tools", "config": {} }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": r("model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("fs")],
                    "settings": { "max_steps": 16 }
                }
            }
        }
    });
    let rel = srv.deploy_document(doc, "activate").await;

    // 1. Execute frozen L1 suite via POST /api/v1/evals + real SandboxVerifier.
    let mut suite = load_suite("l1-coding-basics.eval.json");
    suite.candidate_release = rel.clone();
    suite.baseline_release = None;
    suite.use_baseline_cache = false;
    let (st, receipt) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/evals",
            serde_json::to_value(&suite).unwrap(),
        )
        .await;
    assert_eq!(st, 202, "L1 eval submit failed: {receipt}");
    let eval_id = receipt["eval_id"].as_str().unwrap().to_owned();
    let (diag, diag_bytes) = srv.wait_eval(&eval_id).await;
    assert_eq!(
        diag.verdict,
        EvalVerdict::Passed,
        "L1 eval failed: {diag:?}"
    );
    assert!(diag_bytes <= DIAGNOSIS_MAX_BYTES);

    // 2. Approval flow + mid-run server restart recovery parity on the same L1 fixture.
    let doc_approval = json!({
        "schema_version": 1,
        "name": "l1-approval",
        "required_policies": [r("approval")],
        "modules": [
            { "reference": r("model"), "factory": "host.bench_replay_model", "config": {} },
            { "reference": r("prompt"), "factory": "prompt.static", "config": { "text": "MODE=l1_coding" } },
            { "reference": r("fs"), "factory": "host.bench_fs_tools", "config": {} },
            { "reference": r("approval"), "factory": "policy.approval", "config": {} }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": r("model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("fs")],
                    "settings": { "max_steps": 16 }
                }
            }
        }
    });
    let _rel_appr = srv.deploy_document(doc_approval, "activate").await;

    let (_ws_hold, ws_root) = materialize_fixture_dir("l1-coding-basics");
    let ledger_path = ws_root.join("src/ledger.py");
    let parser_path = ws_root.join("src/parser.py");
    let tests_before = sha256_file(&ws_root.join("tests/test_ledger.py"));

    let (st_send, sent) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            json!({
                "system": "l1-approval",
                "program": "main",
                "text": format!("Workspace root: {}\nTask [L1-FULL]: fix ledger and parser.", ws_root.display())
            }),
        )
        .await;
    assert!(matches!(st_send, 200 | 202), "L1 approval send: {sent}");
    let run_id = sent["run_id"].as_str().unwrap().to_owned();

    // Run pauses on first mutating edit_file (`src/ledger.py`) while read_file auto-allowed.
    let paused = srv.wait_run(&run_id).await;
    assert_eq!(
        paused["status"], "paused",
        "expected approval pause: {paused}"
    );
    assert_eq!(state.edit_count(&ledger_path.to_string_lossy()), 0);

    let (st_rec, rec_before) = srv
        .api(
            reqwest::Method::GET,
            &format!("/api/v1/runs/{run_id}?view=recovery"),
            Value::Null,
        )
        .await;
    assert_eq!(st_rec, 200, "{rec_before}");
    let apr_before = rec_before["approvals"][0]["approval_id"]
        .as_str()
        .expect("pending apr_* approval")
        .to_owned();
    assert!(apr_before.starts_with("apr_") && apr_before.len() == 20);

    // Mid-run server shutdown & cold restart on the exact same state_dir!
    let (temp, state_dir) = srv.shutdown().await;
    let srv2 = BenchServer::start_in(temp, state_dir, 2, Arc::clone(&state)).await;

    let (st_rec2, rec_after) = srv2
        .api(
            reqwest::Method::GET,
            &format!("/api/v1/runs/{run_id}?view=recovery"),
            Value::Null,
        )
        .await;
    assert_eq!(st_rec2, 200, "{rec_after}");
    let apr_after = rec_after["approvals"][0]["approval_id"]
        .as_str()
        .expect("preserved apr_* approval after restart")
        .to_owned();
    assert_eq!(
        apr_before, apr_after,
        "approval short ID must survive restart"
    );

    // Approve the preserved post-restart `apr_*` and any subsequent mutating edits until completed.
    let (st_app, app_res) = srv2
        .api(
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            json!({
                "action": "approve",
                "approval_id": apr_after,
                "allow": true,
                "continue_run": true
            }),
        )
        .await;
    assert_eq!(st_app, 200, "approve failed: {app_res}");

    let done = loop {
        let res = srv2.wait_run(&run_id).await;
        if res["status"] == "paused" {
            let (st_r, rec) = srv2
                .api(
                    reqwest::Method::GET,
                    &format!("/api/v1/runs/{run_id}?view=recovery"),
                    Value::Null,
                )
                .await;
            assert_eq!(st_r, 200, "{rec}");
            let Some(next_apr) = rec["approvals"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|item| item["approval_id"].as_str())
                .map(str::to_owned)
            else {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            };
            let (st_a, a_res) = srv2
                .api(
                    reqwest::Method::POST,
                    &format!("/api/v1/runs/{run_id}/control"),
                    json!({
                        "action": "approve",
                        "approval_id": next_apr,
                        "allow": true,
                        "continue_run": true
                    }),
                )
                .await;
            assert_eq!(st_a, 200, "subsequent approve failed: {a_res}");
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        }
        break res;
    };
    assert_eq!(done["status"], "completed", "L1 resumed run: {done}");

    // Verify recovered workspace in real nofy-proc-daemon sandbox + exact-once edits.
    let vf_spec = suite.cases[0].verifier.as_ref().unwrap();
    let exec = verify_workspace_in_real_sandbox(&srv2.host, &ws_root, vf_spec).await;
    assert!(
        exec.success(),
        "L1 recovered sandbox unittest failed: {}",
        String::from_utf8_lossy(&exec.stderr)
    );
    let tests_after = sha256_file(&ws_root.join("tests/test_ledger.py"));
    let exact_once = state.edit_count(&ledger_path.to_string_lossy()) == 1
        && state.edit_count(&parser_path.to_string_lossy()) == 1;
    let content_parity = fs::read_to_string(&ledger_path).unwrap() == L1_FIXED_LEDGER_PY
        && fs::read_to_string(&parser_path).unwrap() == L1_FIXED_PARSER_PY
        && tests_before == tests_after;
    let parity = if exec.success() && exact_once && content_parity && apr_before == apr_after {
        1.0
    } else {
        0.0
    };
    assert_eq!(parity, 1.0, "L1 crash_recovery_parity must equal 1.0");

    let mut checks = BTreeMap::new();
    checks.insert("sandbox_unittest_passed".into(), true);
    checks.insert("readonly_tests_intact".into(), tests_before == tests_after);
    checks.insert(
        "approval_short_id_preserved".into(),
        apr_before == apr_after,
    );
    checks.insert("crash_recovery_exact_once".into(), exact_once);

    let report = eval_suite_metrics(
        "l1-coding-basics",
        "L1",
        "benchmarks/suites/l1-coding-basics.eval.json",
        &suite,
        &diag,
        diag_bytes,
        &state,
        started.elapsed().as_millis() as u64,
        checks,
    );
    srv2.shutdown().await;
    (report, parity)
}

async fn run_l2_benchmark() -> SuiteReport {
    let started = Instant::now();
    let state = ReplayState::new();
    let srv = BenchServer::start(2, Arc::clone(&state)).await;
    assert!(
        require_real_sandbox_or_skip(&srv.host),
        "real sandbox required for L2"
    );

    let compact_rhai = fs::read_to_string(
        repo_root().join("modules/agent-foundation/context-compaction/compact.rhai"),
    )
    .unwrap();
    let r = |id: &str| json!({ "id": id, "version": "1" });
    let doc = json!({
        "schema_version": 1,
        "name": "omni",
        "modules": [
            { "reference": r("model"), "factory": "host.bench_replay_model", "config": {} },
            { "reference": r("prompt"), "factory": "prompt.static", "config": { "text": "MODE=l2_long_horizon" } },
            { "reference": r("fs"), "factory": "host.bench_fs_tools", "config": {} },
            { "reference": r("journal"), "factory": "binding.model_journal", "config": {} },
            {
                "reference": r("compaction"),
                "factory": "context.programmed",
                "dependencies": { "model": r("model") },
                "config": {
                    "source": compact_rhai,
                    "model": true,
                    "parameters": {
                        "mode": "tail_keep",
                        "context_window": 5000,
                        "threshold_percent": 70,
                        "keep_turns": 1,
                        "summary_prompt": "Summarize prior conversation faithfully.",
                        "model_settings": { "max_output_tokens": 256, "stream": false },
                        "manual_prefix": "/compact"
                    },
                    "max_operations": 1000000,
                    "max_input_bytes": 1048576,
                    "max_output_bytes": 1048576
                }
            }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": r("model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("fs")],
                    "context_policies": [r("compaction")],
                    "bindings": [r("journal")],
                    "settings": { "max_steps": 24 }
                }
            }
        }
    });
    let rel = srv.deploy_document(doc, "activate").await;

    // 1. Run frozen L2 suite via POST /api/v1/evals + real SandboxVerifier (unittest + purity).
    let mut suite = load_suite("l2-long-horizon-coding.eval.json");
    suite.candidate_release = rel;
    suite.baseline_release = None;
    suite.use_baseline_cache = false;
    let (st, receipt) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/evals",
            serde_json::to_value(&suite).unwrap(),
        )
        .await;
    assert_eq!(st, 202, "L2 eval submit failed: {receipt}");
    let eval_id = receipt["eval_id"].as_str().unwrap().to_owned();
    let (diag, diag_bytes) = srv.wait_eval(&eval_id).await;
    assert_eq!(
        diag.verdict,
        EvalVerdict::Passed,
        "L2 eval failed: {diag:?}"
    );
    assert!(diag_bytes <= DIAGNOSIS_MAX_BYTES);

    // 2. Long-context compaction (`compact.rhai`) + mid-turn `steer` + `session.branch` retry.
    let (st1, s1) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            json!({
                "system": "omni",
                "program": "main",
                "text": format!("Task [L2-SEED-LONG]: analyze modules {}", "module-detail ".repeat(800))
            }),
        )
        .await;
    assert!(matches!(st1, 200 | 202), "L2 seed turn 1: {s1}");
    let session_id = s1["session_id"].as_str().unwrap().to_owned();
    let run1_id = s1["run_id"].as_str().unwrap().to_owned();
    assert_eq!(srv.wait_run(&run1_id).await["status"], "completed");

    let (st2, s2) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            json!({
                "session_id": session_id,
                "text": "Task [L2-SEED-SHORT]: keep pkg/models.py and tests/ untouched."
            }),
        )
        .await;
    assert!(matches!(st2, 200 | 202), "L2 seed turn 2: {s2}");
    let run2_id = s2["run_id"].as_str().unwrap().to_owned();
    assert_eq!(srv.wait_run(&run2_id).await["status"], "completed");

    // Turn 3 triggers real `compact.rhai` compaction + pauses for mid-turn `steer`!
    let (_ws_steer_hold, ws_steer_root) = materialize_fixture_dir("l2-long-horizon-coding");
    let steer_barrier = Barrier::new();
    state.register_barrier("L2_STEER_BARRIER", Arc::clone(&steer_barrier));
    let (st3, s3) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            json!({
                "session_id": session_id,
                "text": format!(
                    "Workspace root: {}\nL2_STEER_BARRIER\nTask [L2-REFACTOR]: refactor all 6 modules cleanly.",
                    ws_steer_root.display()
                )
            }),
        )
        .await;
    assert!(matches!(st3, 200 | 202), "L2 turn 3: {s3}");
    let run3_id = s3["run_id"].as_str().unwrap().to_owned();

    tokio::time::timeout(Duration::from_secs(15), steer_barrier.wait_entered())
        .await
        .expect("L2 steer barrier reached after first read_file");

    let (st_steer, steer_resp) = srv
        .api(
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run3_id}/inputs"),
            json!({
                "kind": "steer",
                "text": "STEER_REQUIREMENT: enforce retry_cap clamping and job_id dedup across pkg/."
            }),
        )
        .await;
    assert!(
        matches!(st_steer, 200 | 202),
        "L2 steer failed: {steer_resp}"
    );
    steer_barrier.release_all();
    state.clear_barriers();

    assert_eq!(srv.wait_run(&run3_id).await["status"], "completed");
    let compaction_ok = state.compaction_samples.load(Ordering::Acquire) >= 1
        && state.compacted_history_seen.load(Ordering::Acquire);
    let steer_ok = state.steer_observed.load(Ordering::Acquire);
    assert!(compaction_ok, "real compact.rhai compaction must trigger");
    assert!(steer_ok, "mid-turn steer must be observed by the agent");

    // Verify steered workspace passes real sandbox unittest + workspace purity!
    let vf_spec = suite.cases[0].verifier.as_ref().unwrap();
    let steer_exec = verify_workspace_in_real_sandbox(&srv.host, &ws_steer_root, vf_spec).await;
    assert!(
        steer_exec.success(),
        "L2 steered workspace failed sandbox verifier: {}",
        String::from_utf8_lossy(&steer_exec.stderr)
    );

    // Branch retry from Turn 2 into an independent session branch!
    let (_ws_branch_hold, ws_branch_root) = materialize_fixture_dir("l2-long-horizon-coding");
    let (st_br, br_resp) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/branch",
            json!({
                "source_session_id": session_id,
                "source_run_id": run2_id,
                "text": format!(
                    "Workspace root: {}\nTask [L2-REFACTOR]: retry refactor cleanly on independent branch.",
                    ws_branch_root.display()
                )
            }),
        )
        .await;
    assert!(
        matches!(st_br, 200 | 202),
        "L2 session.branch failed: {br_resp}"
    );
    let branch_session_id = br_resp["session_id"].as_str().unwrap().to_owned();
    let branch_run_id = br_resp["run_id"].as_str().unwrap().to_owned();
    assert_ne!(branch_session_id, session_id);
    assert_eq!(srv.wait_run(&branch_run_id).await["status"], "completed");

    let (st_tree, tree_view) = srv
        .api(
            reqwest::Method::GET,
            &format!("/api/v1/sessions/{session_id}?view=tree"),
            Value::Null,
        )
        .await;
    assert_eq!(st_tree, 200, "branches view failed: {tree_view}");
    let branch_listed = tree_view.to_string().contains(&branch_session_id);
    assert!(
        branch_listed,
        "branch session missing from tree: {tree_view}"
    );

    let branch_exec = verify_workspace_in_real_sandbox(&srv.host, &ws_branch_root, vf_spec).await;
    assert!(
        branch_exec.success(),
        "L2 branch workspace failed sandbox verifier: {}",
        String::from_utf8_lossy(&branch_exec.stderr)
    );

    let mut checks = BTreeMap::new();
    checks.insert("compaction_triggered".into(), compaction_ok);
    checks.insert("steer_applied".into(), steer_ok);
    checks.insert(
        "session_branch_verified".into(),
        branch_listed && branch_exec.success(),
    );
    checks.insert(
        "workspace_purity_verified".into(),
        steer_exec.success() && branch_exec.success(),
    );

    let report = eval_suite_metrics(
        "l2-long-horizon-coding",
        "L2",
        "benchmarks/suites/l2-long-horizon-coding.eval.json",
        &suite,
        &diag,
        diag_bytes,
        &state,
        started.elapsed().as_millis() as u64,
        checks,
    );
    srv.shutdown().await;
    report
}

async fn run_l3_benchmark() -> SuiteReport {
    let started = Instant::now();
    let state = ReplayState::new();
    let srv = BenchServer::start(4, Arc::clone(&state)).await;
    assert!(
        require_real_sandbox_or_skip(&srv.host),
        "real sandbox required for L3"
    );

    let r = |id: &str| json!({ "id": id, "version": "1" });
    let doc = json!({
        "schema_version": 1,
        "name": "omni",
        "modules": [
            { "reference": r("model"), "factory": "host.bench_replay_model", "config": {} },
            { "reference": r("prompt"), "factory": "prompt.static", "config": { "text": "MODE=l3_coordinator" } },
            { "reference": r("prompt-agg"), "factory": "prompt.static", "config": { "text": "MODE=bg_aggregator" } },
            { "reference": r("prompt-fail"), "factory": "prompt.static", "config": { "text": "MODE=bg_failing" } },
            { "reference": r("fs"), "factory": "host.bench_fs_tools", "config": {} },
            { "reference": r("subagents"), "factory": "host.bench_subagents", "config": {} },
            { "reference": r("messages"), "factory": "tool.agent_messages", "config": {} },
            {
                "reference": r("sdk"),
                "factory": "tool.kernel_sdk",
                "config": {
                    "allow_operations": [
                        "run.list",
                        "run.start",
                        "run.wait",
                        "run.inspect",
                        "run.control"
                    ],
                    "attached_targets": ["sub_tokenizer", "sub_aggregator", "sub_flaky"],
                    "background_targets": ["bg-aggregator", "bg-failing"]
                }
            }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": r("model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("sdk"), r("messages"), r("fs"), r("subagents")],
                    "settings": { "max_steps": 24 }
                }
            },
            "bg-aggregator": {
                "kind": "agent",
                "definition": {
                    "name": "bg-aggregator",
                    "model": r("model"),
                    "prompt": r("prompt-agg"),
                    "tool_packs": [r("fs")],
                    "settings": { "max_steps": 8 }
                }
            },
            "bg-failing": {
                "kind": "agent",
                "definition": {
                    "name": "bg-failing",
                    "model": r("model"),
                    "prompt": r("prompt-fail"),
                    "tool_packs": [],
                    "settings": { "max_steps": 4 }
                }
            }
        }
    });
    let rel = srv.deploy_document(doc, "activate").await;

    // 1. Run frozen L3 eval suite via POST /api/v1/evals (attached parallel + flaky cancel + messages + sandbox).
    let mut suite = load_suite("l3-multi-agent-collab.eval.json");
    suite.candidate_release = rel;
    suite.baseline_release = None;
    suite.use_baseline_cache = false;
    let (st, receipt) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/evals",
            serde_json::to_value(&suite).unwrap(),
        )
        .await;
    assert_eq!(st, 202, "L3 eval submit failed: {receipt}");
    let eval_id = receipt["eval_id"].as_str().unwrap().to_owned();
    let (diag, diag_bytes) = srv.wait_eval(&eval_id).await;
    assert_eq!(
        diag.verdict,
        EvalVerdict::Passed,
        "L3 eval failed: {diag:?}"
    );
    assert!(diag_bytes <= DIAGNOSIS_MAX_BYTES);
    let flaky_cancelled = state.flaky_cancelled.load(Ordering::Acquire);
    assert!(
        flaky_cancelled,
        "stalled attached subagent must be cancelled cleanly"
    );

    // 2. Hybrid session-scoped collaboration: scope=attached + scope=background + failing background recovery!
    let (_ws_hold, ws_root) = materialize_fixture_dir("l3-multi-agent-collab");
    let (st_send, sent) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            json!({
                "system": "omni",
                "program": "main",
                "text": format!(
                    "Workspace root: {}\nTask [L3-HYBRID-SESSION]: dispatch attached + background workers and merge.",
                    ws_root.display()
                )
            }),
        )
        .await;
    assert!(
        matches!(st_send, 200 | 202),
        "L3 hybrid send failed: {sent}"
    );
    let coord_run_id = sent["run_id"].as_str().unwrap().to_owned();
    let coord_done = srv.wait_run(&coord_run_id).await;
    assert_eq!(
        coord_done["status"], "completed",
        "L3 hybrid failed: {coord_done}"
    );
    assert_eq!(
        coord_done["outcome"]["output"].as_str(),
        Some("L3_HYBRID_MERGED")
    );

    let vf_spec = suite.cases[0].verifier.as_ref().unwrap();
    let hybrid_exec = verify_workspace_in_real_sandbox(&srv.host, &ws_root, vf_spec).await;
    assert!(
        hybrid_exec.success(),
        "L3 hybrid workspace failed sandbox verifier: {}",
        String::from_utf8_lossy(&hybrid_exec.stderr)
    );

    let agent_messages_ok = state.l3_msg_send_ok.load(Ordering::Acquire)
        && state.l3_msg_read_matched.load(Ordering::Acquire)
        && state.hyb_msg_send_ok.load(Ordering::Acquire);
    assert!(
        agent_messages_ok,
        "L3 agent_messages send/read verification failed: send={} read={} hyb_send={}",
        state.l3_msg_send_ok.load(Ordering::Acquire),
        state.l3_msg_read_matched.load(Ordering::Acquire),
        state.hyb_msg_send_ok.load(Ordering::Acquire),
    );

    let bg_recovery_ok = state.hyb_bg_agg_id_present.load(Ordering::Acquire)
        && state.hyb_bg_fail_id_present.load(Ordering::Acquire)
        && state.hyb_bg_fail_observed_failed.load(Ordering::Acquire)
        && hybrid_exec.success();
    assert!(
        bg_recovery_ok,
        "L3 background dispatch & failure inspection failed: bg_agg_id={} bg_fail_id={} fail_observed={} sandbox={}",
        state.hyb_bg_agg_id_present.load(Ordering::Acquire),
        state.hyb_bg_fail_id_present.load(Ordering::Acquire),
        state.hyb_bg_fail_observed_failed.load(Ordering::Acquire),
        hybrid_exec.success(),
    );

    let mut checks = BTreeMap::new();
    checks.insert("attached_parallel_and_cancel_ok".into(), flaky_cancelled);
    checks.insert("background_and_failure_recovery_ok".into(), bg_recovery_ok);
    checks.insert("agent_messages_verified".into(), agent_messages_ok);

    let report = eval_suite_metrics(
        "l3-multi-agent-collab",
        "L3",
        "benchmarks/suites/l3-multi-agent-collab.eval.json",
        &suite,
        &diag,
        diag_bytes,
        &state,
        started.elapsed().as_millis() as u64,
        checks,
    );
    srv.shutdown().await;
    report
}

async fn run_l4_benchmark() -> SuiteReport {
    let started = Instant::now();
    let state = ReplayState::new();
    let srv = BenchServer::start(4, Arc::clone(&state)).await;
    assert!(
        require_real_sandbox_or_skip(&srv.host),
        "real sandbox required for L4"
    );

    // 1. Create editable project `l4-rsi-app` via Authoring & activate defective baseline (gen 1).
    let (st_c, created) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/projects",
            json!({ "project_id": "l4-rsi-app", "agent": "main" }),
        )
        .await;
    assert_eq!(st_c, 200, "create l4-rsi-app failed: {created}");
    let rev1 = created["revision"].as_str().unwrap().to_owned();

    let (st_p, patched_base) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/projects/l4-rsi-app/patch",
            json!({
                "expected_revision": rev1,
                "ops": [
                    {
                        "op": "upsert_module",
                        "module_id": "model",
                        "factory": "host.bench_replay_model",
                        "config": {},
                        "agent": "main",
                        "slot": "model"
                    },
                    {
                        "op": "upsert_module",
                        "module_id": "prompt",
                        "factory": "prompt.static",
                        "config": { "text": "MODE=l4_baseline" },
                        "agent": "main",
                        "slot": "prompt"
                    },
                    {
                        "op": "upsert_module",
                        "module_id": "fs",
                        "factory": "host.bench_fs_tools",
                        "config": {},
                        "agent": "main",
                        "slot": "tool_packs"
                    }
                ]
            }),
        )
        .await;
    assert_eq!(st_p, 200, "patch l4 baseline failed: {patched_base}");

    let (st_dep, dep_base) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/releases/deploy",
            json!({ "source": { "project_id": "l4-rsi-app" }, "mode": "activate" }),
        )
        .await;
    assert_eq!(st_dep, 200, "activate l4 baseline failed: {dep_base}");
    let base_rel = dep_base["release"].as_str().unwrap().to_owned();

    // 2. Start an in-flight baseline session pinned to gen 1, held across promotion AND rollback!
    let inflight_barrier = Barrier::new();
    state.register_barrier("INFLIGHT_BASELINE_BARRIER", Arc::clone(&inflight_barrier));
    let (st_inf, inf_sent) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            json!({
                "system": "l4-rsi-app",
                "program": "main",
                "text": "INFLIGHT_BASELINE_BARRIER"
            }),
        )
        .await;
    assert!(
        matches!(st_inf, 200 | 202),
        "start inflight failed: {inf_sent}"
    );
    let inflight_run_id = inf_sent["run_id"].as_str().unwrap().to_owned();
    tokio::time::timeout(Duration::from_secs(15), inflight_barrier.wait_entered())
        .await
        .expect("in-flight baseline session entered barrier");

    // 3. Evaluate baseline release against frozen L4 suite -> obtain compact EvalDiagnosis (<= 8 KiB).
    let mut base_eval_req = load_suite("l4-rsi-self-evolve.eval.json");
    base_eval_req.eval_id = Some("l4-baseline-diag".into());
    base_eval_req.candidate_release = base_rel.clone();
    base_eval_req.baseline_release = None;
    base_eval_req.use_baseline_cache = false;
    let (st_be, _) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/evals",
            serde_json::to_value(&base_eval_req).unwrap(),
        )
        .await;
    assert_eq!(st_be, 202);
    let (base_diag, base_diag_bytes) = srv.wait_eval("l4-baseline-diag").await;
    assert_eq!(base_diag.verdict, EvalVerdict::Rejected);
    assert!(base_diag_bytes <= DIAGNOSIS_MAX_BYTES);
    assert!(!base_diag.failed_cases.is_empty());

    // 4. RSI Optimizer Agent consumes compact EvalDiagnosis JSON -> patches project via tool.kernel_sdk!
    let r = |id: &str| json!({ "id": id, "version": "1" });
    let rsi_opt_doc = json!({
        "schema_version": 1,
        "name": "rsi-optimizer",
        "modules": [
            { "reference": r("model"), "factory": "host.bench_replay_model", "config": {} },
            { "reference": r("prompt"), "factory": "prompt.static", "config": { "text": "MODE=l4_rsi_optimizer" } },
            {
                "reference": r("sdk"),
                "factory": "tool.kernel_sdk",
                "config": { "allow_operations": ["project.inspect", "project.patch"] }
            }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": r("model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("sdk")],
                    "settings": { "max_steps": 8 }
                }
            }
        }
    });
    let _opt_rel = srv.deploy_document(rsi_opt_doc, "activate").await;
    let compact_diag_json = base_diag.to_compact_json().unwrap();
    assert!(compact_diag_json.len() <= DIAGNOSIS_MAX_BYTES);
    let (st_opt, opt_sent) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            json!({
                "system": "rsi-optimizer",
                "program": "main",
                "text": format!("Optimize l4-rsi-app from EvalDiagnosis:\n{compact_diag_json}")
            }),
        )
        .await;
    assert!(
        matches!(st_opt, 200 | 202),
        "optimizer start failed: {opt_sent}"
    );
    let opt_done = srv.wait_run(opt_sent["run_id"].as_str().unwrap()).await;
    assert_eq!(
        opt_done["status"], "completed",
        "optimizer failed: {opt_done}"
    );

    // 5. Publish improved candidate release (`mode="publish"`, NOT activated yet).
    let (st_pub, pub_v2) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/releases/deploy",
            json!({ "source": { "project_id": "l4-rsi-app" }, "mode": "publish" }),
        )
        .await;
    assert_eq!(st_pub, 200, "publish v2 failed: {pub_v2}");
    let cand_v2_rel = pub_v2["release"].as_str().unwrap().to_owned();
    assert_ne!(cand_v2_rel, base_rel);

    // 6. Paired A/B eval (`eval.run`) on frozen L4 suite (baseline vs improved candidate).
    let mut suite = load_suite("l4-rsi-self-evolve.eval.json");
    suite.eval_id = Some("l4-ab-improved-v2".into());
    suite.candidate_release = cand_v2_rel.clone();
    suite.baseline_release = Some(base_rel.clone());
    suite.use_baseline_cache = false;
    let (st_ev, ev_receipt) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/evals",
            serde_json::to_value(&suite).unwrap(),
        )
        .await;
    assert_eq!(st_ev, 202, "L4 A/B eval submit failed: {ev_receipt}");
    let (diag, diag_bytes) = srv.wait_eval("l4-ab-improved-v2").await;
    assert_eq!(
        diag.verdict,
        EvalVerdict::Passed,
        "L4 A/B eval failed: {diag:?}"
    );
    assert!(diag_bytes <= DIAGNOSIS_MAX_BYTES);
    assert!(
        diag.ab_summary.improved >= 1,
        "candidate must improve over baseline"
    );
    assert_eq!(diag.ab_summary.regressed, 0);
    assert!(
        diag.ab_summary
            .cost_ratios
            .as_ref()
            .and_then(|c| c.token_ratio)
            .is_some_and(|r| r < 1.0),
        "improved candidate should lower token ratio: {:?}",
        diag.ab_summary.cost_ratios
    );

    // 7. Promote improved candidate through `gate.promote` with real `GuardCheck` -> Accepted!
    let guard_case = suite.cases[1].clone();
    let (st_g1, g1_resp) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/gates",
            json!({
                "gate_id": "l4-gate-promote-v2",
                "system": "l4-rsi-app",
                "candidate_release": cand_v2_rel,
                "eval_id": "l4-ab-improved-v2",
                "guard_cases": [guard_case]
            }),
        )
        .await;
    assert_eq!(st_g1, 202, "gate promote v2 failed: {g1_resp}");
    let g1_view = srv.wait_gate("l4-gate-promote-v2").await;
    assert_eq!(
        g1_view.state,
        PromotionGateState::Accepted,
        "positive RSI promotion must reach Accepted: {g1_view:?}"
    );
    assert_eq!(g1_view.promoted_generation, Some(2));

    // 8. Inject regression candidate (passes primary scorer case, fails post-promotion GuardCheck!)
    //    -> verify automatic CAS rollback (`RolledBack`) restoring `cand_v2_rel`!
    let (_, proj_now) = srv
        .api(
            reqwest::Method::GET,
            "/api/v1/projects/l4-rsi-app",
            Value::Null,
        )
        .await;
    let rev_now = proj_now["revision"].as_str().unwrap().to_owned();
    let (st_pb, patched_bad) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/projects/l4-rsi-app/patch",
            json!({
                "expected_revision": rev_now,
                "ops": [{
                    "op": "upsert_module",
                    "module_id": "prompt",
                    "factory": "prompt.static",
                    "config": { "text": "MODE=l4_guard_regression" },
                    "agent": "main",
                    "slot": "prompt",
                    "replace_slot": true
                }]
            }),
        )
        .await;
    assert_eq!(st_pb, 200, "patch regression failed: {patched_bad}");
    let (st_pub_bad, pub_bad) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/releases/deploy",
            json!({ "source": { "project_id": "l4-rsi-app" }, "mode": "publish" }),
        )
        .await;
    assert_eq!(st_pub_bad, 200, "publish regression failed: {pub_bad}");
    let bad_rel = pub_bad["release"].as_str().unwrap().to_owned();

    let (st_g2, g2_resp) = srv
        .api(
            reqwest::Method::POST,
            "/api/v1/gates",
            json!({
                "gate_id": "l4-gate-regression-rollback",
                "system": "l4-rsi-app",
                "candidate_release": bad_rel,
                "eval": {
                    "protocol": "nofy.eval/v1",
                    "system": "l4-rsi-app",
                    "program": "main",
                    "candidate_release": bad_rel,
                    "baseline_release": cand_v2_rel,
                    "change_policy": suite.change_policy,
                    "cases": [suite.cases[0]],
                    "thresholds": suite.thresholds,
                    "use_baseline_cache": false
                },
                "guard_cases": [suite.cases[1]]
            }),
        )
        .await;
    assert_eq!(st_g2, 202, "regression gate submit failed: {g2_resp}");
    let g2_view = srv.wait_gate("l4-gate-regression-rollback").await;
    assert_eq!(
        g2_view.state,
        PromotionGateState::RolledBack,
        "injected guard regression must auto-rollback: {g2_view:?}"
    );
    assert!(g2_view.rolled_back_generation.is_some());

    let (st_act, active_view) = srv
        .api(
            reqwest::Method::GET,
            "/api/v1/releases?view=active&system=l4-rsi-app",
            Value::Null,
        )
        .await;
    assert_eq!(st_act, 200, "{active_view}");
    let active_after_rollback = active_view["active"]["release"].as_str().unwrap_or("");
    assert_eq!(
        active_after_rollback, cand_v2_rel,
        "active release after rollback must equal improved v2"
    );

    // 9. Release in-flight baseline session barrier -> verify zero interruption on gen 1!
    inflight_barrier.release_all();
    state.clear_barriers();
    let inflight_done = srv.wait_run(&inflight_run_id).await;
    assert_eq!(
        inflight_done["status"], "completed",
        "in-flight baseline session interrupted: {inflight_done}"
    );
    let inflight_ok =
        inflight_done["outcome"]["output"].as_str() == Some("INFLIGHT_BASELINE_OK:v1");
    assert!(
        inflight_ok,
        "in-flight baseline session must retain gen 1: {inflight_done}"
    );

    let mut checks = BTreeMap::new();
    checks.insert(
        "baseline_diagnosis_under_8kib".into(),
        base_diag_bytes <= DIAGNOSIS_MAX_BYTES,
    );
    checks.insert(
        "rsi_patch_and_ab_improved".into(),
        diag.ab_summary.improved >= 1,
    );
    checks.insert(
        "gate_promote_accepted".into(),
        g1_view.state == PromotionGateState::Accepted,
    );
    checks.insert(
        "injected_regression_rolled_back".into(),
        g2_view.state == PromotionGateState::RolledBack && active_after_rollback == cand_v2_rel,
    );
    checks.insert("inflight_baseline_zero_interruption".into(), inflight_ok);

    let report = eval_suite_metrics(
        "l4-rsi-self-evolve",
        "L4",
        "benchmarks/suites/l4-rsi-self-evolve.eval.json",
        &suite,
        &diag,
        diag_bytes,
        &state,
        started.elapsed().as_millis() as u64,
        checks,
    );
    srv.shutdown().await;
    report
}

// ---------------------------------------------------------------------------
// Test 2: Full L1–L4 PR Deterministic Replay + Real Sandbox Gate
// ---------------------------------------------------------------------------

#[test]
fn benchmarks_l1_to_l4_deterministic_replay_gate() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(nofy_agent_host::WORKER_STACK_BYTES)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        {
            let probe_state = ReplayState::new();
            let probe_srv = BenchServer::start(1, probe_state).await;
            let sandbox_ok = require_real_sandbox_or_skip(&probe_srv.host);
            probe_srv.shutdown().await;
            if !sandbox_ok {
                eprintln!(
                    "SKIPPED benchmarks_replay sandbox execution: isolation_unavailable (set NOFY_REQUIRE_SANDBOX=1 to fail closed)"
                );
                return;
            }
        }

        let (l1_report, crash_recovery_parity) = run_l1_benchmark().await;
        let l2_report = run_l2_benchmark().await;
        let l3_report = run_l3_benchmark().await;
        let l4_report = run_l4_benchmark().await;

        // Allow daemon child processes a brief settle window, then verify 0 host orphans.
        let mut orphan_process_count = count_live_descendant_processes();
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while orphan_process_count > 0 && Instant::now() < settle_deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            orphan_process_count = count_live_descendant_processes();
        }

        let suites = vec![l1_report, l2_report, l3_report, l4_report];
        let total_cases: usize = suites.iter().map(|s| s.total_cases).sum();
        let passed_cases: usize = suites.iter().map(|s| s.passed_cases).sum();
        let resolved_rate = if total_cases == 0 {
            0.0
        } else {
            (passed_cases as f64) / (total_cases as f64)
        };
        let zero_regression_violations: usize = suites
            .iter()
            .map(|s| s.zero_regression_violations)
            .sum();
        let total_tool_calls: u64 = suites.iter().map(|s| s.tool_calls).sum();
        let total_malformed: u64 = suites.iter().map(|s| s.malformed_tool_calls).sum();
        let tool_schema_error_rate = if total_tool_calls == 0 {
            0.0
        } else {
            (total_malformed as f64) / (total_tool_calls as f64)
        };
        let max_diagnosis_bytes = suites
            .iter()
            .map(|s| s.diagnosis_bytes)
            .max()
            .unwrap_or(0);
        let budget_accounting_error: u64 = suites
            .iter()
            .map(|s| s.budget_accounting_error)
            .sum();
        let total_confirmed_tokens: u64 = suites
            .iter()
            .map(|s| s.total_confirmed_tokens)
            .sum();
        let total_wall_ms: u64 = suites.iter().map(|s| s.wall_ms).sum();

        let report = BenchmarkReport {
            protocol: "nofy.benchmark_report/v1".into(),
            mode: "deterministic_replay".into(),
            sandbox_verified: true,
            suites,
            summary: BenchmarkSummary {
                recovery_probe: "ordered_host_restart",
                process_scope: "test_process_descendants_including_zombies",
                resolved_rate,
                zero_regression_violations,
                orphan_process_count,
                tool_schema_error_rate,
                max_diagnosis_bytes,
                budget_accounting_error,
                crash_recovery_parity,
                total_cases,
                passed_cases,
                total_confirmed_tokens,
                total_wall_ms,
            },
        };

        if let Ok(out_path) = std::env::var("NOFY_BENCHMARK_REPORT_OUT")
            && !out_path.trim().is_empty()
        {
            let target = PathBuf::from(out_path);
            if let Some(parent) = target.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&target, serde_json::to_string_pretty(&report).unwrap() + "\n").unwrap();
        }

        // Enforce all hard PR gate invariants.
        assert_eq!(report.summary.resolved_rate, 1.0, "{report:?}");
        assert_eq!(report.summary.zero_regression_violations, 0, "{report:?}");
        assert_eq!(report.summary.orphan_process_count, 0, "{report:?}");
        assert_eq!(report.summary.tool_schema_error_rate, 0.0, "{report:?}");
        assert!(
            report.summary.max_diagnosis_bytes <= DIAGNOSIS_MAX_BYTES,
            "diagnosis bytes {} exceeded {DIAGNOSIS_MAX_BYTES}",
            report.summary.max_diagnosis_bytes
        );
        assert_eq!(report.summary.budget_accounting_error, 0, "{report:?}");
        assert_eq!(report.summary.crash_recovery_parity, 1.0, "{report:?}");
    });
}
