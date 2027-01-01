//! Pure `HostExtension` (`EvalGateExtension`) mounting the 5 orthogonal evaluation
//! and promotion-gate HTTP endpoints, independent background recovery worker,
//! drain/shutdown hooks, and managed SQLite registration onto `KernelHost`.

use crate::{
    diagnosis::EvalDiagnosis,
    engine::{EvalEngine, document_uses_resources},
    error::EvalError,
    spec::{EvalRunRequest, GateAbortRequest, GatePromoteRequest, MAX_WAIT_MS, bounded_identifier},
    store::{EvalStore, EvalSubmitReceipt, GateStatusView},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use nofy_agent_host::{
    HostError, Result,
    auth::Scope,
    extension::{ExtensionLifecycle, ExtensionRoutes, HostExtension, KernelContext},
};
use nofy_protocol::EvalCaseArm;
use serde::Deserialize;
use std::{path::Path as FsPath, sync::Arc};
use tokio_util::sync::CancellationToken;

const MAX_EVAL_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_ABORT_BODY_BYTES: usize = 16 * 1024;

/// Pure Layer 4 microkernel extension owning the declarative evaluation and
/// promotion/rollback gate engine.
#[derive(Clone)]
pub struct EvalGateExtension {
    engine: EvalEngine,
}

#[derive(Clone)]
struct RouteState {
    ctx: KernelContext,
    engine: EvalEngine,
}

impl EvalGateExtension {
    /// Open or initialize `<state_dir>/eval/eval.sqlite` and prepare the extension.
    pub fn open(state_dir: &FsPath) -> Result<Self> {
        let engine = EvalEngine::open(state_dir).map_err(EvalError::into_host_error)?;
        Ok(Self { engine })
    }

    pub fn engine(&self) -> &EvalEngine {
        &self.engine
    }

    pub fn with_store(store: EvalStore) -> Self {
        Self {
            engine: EvalEngine::with_store(store),
        }
    }

    pub fn with_case_host_provider(mut self, provider: Arc<dyn crate::CaseHostProvider>) -> Self {
        self.engine = self.engine.with_case_host_provider(provider);
        self
    }

    pub fn db_path(&self) -> Option<&FsPath> {
        self.engine.store().db_path()
    }
}

#[async_trait::async_trait]
impl HostExtension for EvalGateExtension {
    fn name(&self) -> &'static str {
        "eval_gate"
    }

    fn routes(&self, ctx: KernelContext) -> ExtensionRoutes {
        let state = RouteState {
            ctx,
            engine: self.engine.clone(),
        };
        let submit_routes = Router::new()
            .route("/api/v1/evals", post(submit_eval))
            .route("/api/v1/gates", post(submit_gate))
            .layer(DefaultBodyLimit::max(MAX_EVAL_BODY_BYTES));
        let control_routes = Router::new()
            .route("/api/v1/evals/{eval_id}", get(inspect_eval))
            .route("/api/v1/gates/{gate_id}", get(inspect_gate))
            .route("/api/v1/gates/{gate_id}/abort", post(abort_gate))
            .layer(DefaultBodyLimit::max(MAX_ABORT_BODY_BYTES));

        let router = Router::new()
            .merge(submit_routes)
            .merge(control_routes)
            .with_state(state);

        ExtensionRoutes {
            router,
            heavy_paths: vec!["/api/v1/evals", "/api/v1/gates"],
        }
    }

    fn lifecycle(&self, ctx: KernelContext, shutdown: CancellationToken) -> ExtensionLifecycle {
        let engine_for_bg = self.engine.clone();
        let engine_for_drain = self.engine.clone();
        let engine_for_shutdown = self.engine.clone();
        let db_path = self.engine.store().db_path().map(FsPath::to_path_buf);

        let task = Box::pin(async move { engine_for_bg.run_background_loop(ctx, shutdown).await });

        ExtensionLifecycle {
            background_tasks: vec![task],
            drain: Some(Arc::new(move || {
                let engine = engine_for_drain.clone();
                Box::pin(async move { engine.drain().await.map_err(EvalError::into_host_error) })
            })),
            on_shutdown: Some(Arc::new(move || {
                engine_for_shutdown.shutdown();
            })),
            managed_sqlite_files: db_path.into_iter().collect(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WaitQuery {
    wait_ms: u64,
    include_cases: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct EvalWaitQuery {
    wait_ms: u64,
    include_cases: bool,
    case_arm: Option<EvalCaseArm>,
}

async fn submit_eval(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Json(request): Json<EvalRunRequest>,
) -> Result<(StatusCode, Json<EvalSubmitReceipt>)> {
    state.ctx.auth().require(&headers, Scope::Execute)?;
    if request.has_any_verifier() || request.case_host.is_some() {
        state.ctx.auth().require(&headers, Scope::Resources)?;
    }
    request.validate().map_err(EvalError::into_host_error)?;
    let (receipt, created) = state
        .engine
        .submit_eval(&state.ctx, request)
        .await
        .map_err(EvalError::into_host_error)?;
    let status = if created {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(receipt)))
}

async fn inspect_eval(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Path(eval_id): Path<String>,
    Query(query): Query<EvalWaitQuery>,
) -> Result<axum::response::Response> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    bounded_identifier(&eval_id, "eval_id").map_err(EvalError::into_host_error)?;
    if query.case_arm.is_some() && !query.include_cases {
        return Err(HostError::Invalid(
            "case_arm requires include_cases=true".into(),
        ));
    }
    if query.wait_ms > MAX_WAIT_MS {
        return Err(HostError::Invalid(format!(
            "wait_ms must be <= {MAX_WAIT_MS}"
        )));
    }
    let diagnosis = state
        .engine
        .inspect_eval(&eval_id, query.wait_ms)
        .await
        .map_err(EvalError::into_host_error)?;
    if query.include_cases {
        return case_view(
            &state,
            &eval_id,
            query.case_arm.unwrap_or_default().as_str(),
            Some(&diagnosis),
        )
        .await;
    }
    Ok(Json(diagnosis).into_response())
}

async fn case_view(
    state: &RouteState,
    eval_id: &str,
    arm: &str,
    diagnosis: Option<&EvalDiagnosis>,
) -> Result<axum::response::Response> {
    // The baseline cache contains evidence from a different evaluation
    // authority. The current eval has no per-arm archive for a cache hit.
    // Never substitute a partial archive left before recovery, or relabel
    // the mutable cache as fresh evidence. A fresh paired run is required
    // for a complete per-case comparator archive.
    let baseline_source = diagnosis.filter(|_| arm == "baseline").map(|d| {
        if d.subject.baseline_release.is_none() {
            "no_baseline"
        } else if !d.verdict.is_terminal() {
            "pending"
        } else if d.ab_summary.baseline_cache_hit {
            "cache_not_archived"
        } else {
            "archived"
        }
    });
    let results = if matches!(baseline_source, Some("no_baseline" | "cache_not_archived")) {
        Default::default()
    } else {
        state
            .engine
            .store()
            .archived_case_results(eval_id, arm)
            .await
            .map_err(EvalError::into_host_error)?
    };
    let cases: Vec<_> = results.values().map(|r| serde_json::json!({
            "case_id": r.case_id, "run_id": r.run_id, "status": r.status, "passed": r.passed,
            "case_evidence": r.case_evidence,
            "case_evidence_digest": r.case_evidence_digest,
            "case_workspace_identity": r.case_workspace_identity,
            "case_effective_release": r.case_effective_release,
            "usage_evidence_complete": r.usage_evidence_complete,
            "distinct_model_runs": r.distinct_model_runs,
            "workflow_handoff_evidence": r.workflow_handoff_evidence,
            "direct_result_evidence": r.direct_result_evidence,
            "model_overlap_evidence": r.model_overlap_evidence,
            "model_failure_evidence": r.model_failure_evidence,
            "budget_stop_evidence": r.budget_stop_evidence,
            "case_verifier_evidence": r.case_verifier_evidence,
            "case_gate_observation": r.case_gate_observation,
            "business_passed": r.business_passed, "tool_contract_passed": r.tool_contract_passed,
            "upstream_fault": (r.scoring_version >= 7).then_some(r.upstream_fault),
            "semantic_stall": (r.scoring_version >= 7).then_some(r.semantic_stall),
            "scoring_version": r.scoring_version,
            "read_fallback_errors": (r.scoring_version == crate::diagnosis::SCORING_VERSION).then(|| r.assertion_diffs.iter().filter(|d| d.kind == "read_fallback").map(|d| &d.actual).collect::<Vec<_>>()),
            "attached_exchange_errors": (r.scoring_version == crate::diagnosis::SCORING_VERSION).then(|| r.assertion_diffs.iter().filter(|d| d.kind == "attached_exchange").map(|d| &d.actual).collect::<Vec<_>>()),
            "metrics": r.metrics, "failure_class": r.failure_class,
            "verifier": r.verifier.as_ref().map(|v| serde_json::json!({
                "passed": v.passed, "exit_code": v.exit_code, "signal": v.signal,
                "isolation_unavailable": v.isolation_unavailable, "tampered_paths": v.tampered_paths,
            })),
        })).collect();
    let projection = serde_json::json!({
        "eval_id": eval_id, "case_arm": arm, "cases": cases,
        "evidence_source": baseline_source.unwrap_or("archived"),
        "verdict": diagnosis.map(|d| d.verdict),
        "baseline_release": diagnosis.and_then(|d| d.subject.baseline_release.as_ref()),
        "baseline_cache_hit": diagnosis.filter(|d| d.verdict.is_terminal()).map(|d| d.ab_summary.baseline_cache_hit),
    });
    Ok(Json(projection).into_response())
}

async fn submit_gate(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Json(request): Json<GatePromoteRequest>,
) -> Result<(StatusCode, Json<GateStatusView>)> {
    state.ctx.auth().require(&headers, Scope::Publish)?;
    state.ctx.auth().require(&headers, Scope::Execute)?;
    let independent = if let Some(eval_id) = &request.eval_id {
        state
            .engine
            .store()
            .get_eval_run(eval_id)
            .await
            .map_err(EvalError::into_host_error)?
            .is_some_and(|record| record.request.case_host.is_some())
    } else {
        request
            .eval
            .as_ref()
            .is_some_and(|eval| eval.case_host.is_some())
    };
    if request.has_any_verifier() || independent {
        state.ctx.auth().require(&headers, Scope::Resources)?;
    }
    request.validate().map_err(EvalError::into_host_error)?;
    let candidate_bundle = state
        .ctx
        .control()
        .export(&request.candidate_release)
        .await?;
    if document_uses_resources(&state.ctx, &candidate_bundle.document) {
        state.ctx.auth().require(&headers, Scope::Resources)?;
    }
    if let Some(baseline_release) = state
        .engine
        .resolve_gate_baseline_release(&state.ctx, &request)
        .await
        .map_err(EvalError::into_host_error)?
    {
        let baseline_bundle = state.ctx.control().export(&baseline_release).await?;
        if document_uses_resources(&state.ctx, &baseline_bundle.document) {
            state.ctx.auth().require(&headers, Scope::Resources)?;
        }
    }
    let (view, created) = state
        .engine
        .submit_gate(&state.ctx, request)
        .await
        .map_err(EvalError::into_host_error)?;
    let status = if created {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

async fn inspect_gate(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Path(gate_id): Path<String>,
    Query(query): Query<WaitQuery>,
) -> Result<axum::response::Response> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    bounded_identifier(&gate_id, "gate_id").map_err(EvalError::into_host_error)?;
    if query.wait_ms > MAX_WAIT_MS {
        return Err(HostError::Invalid(format!(
            "wait_ms must be <= {MAX_WAIT_MS}"
        )));
    }
    let view = state
        .engine
        .inspect_gate(&gate_id, query.wait_ms)
        .await
        .map_err(EvalError::into_host_error)?;
    if query.include_cases {
        return case_view(&state, &format!("guard-{gate_id}"), "guard", None).await;
    }
    Ok(Json(view).into_response())
}

async fn abort_gate(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Path(gate_id): Path<String>,
    body: Option<Json<GateAbortRequest>>,
) -> Result<(StatusCode, Json<GateStatusView>)> {
    state.ctx.auth().require(&headers, Scope::Publish)?;
    bounded_identifier(&gate_id, "gate_id").map_err(EvalError::into_host_error)?;
    let request = body.map(|Json(v)| v).unwrap_or_default();
    let (view, already_terminal) = state
        .engine
        .abort_gate(&gate_id, request)
        .await
        .map_err(EvalError::into_host_error)?;
    let status = if already_terminal {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(view)))
}
