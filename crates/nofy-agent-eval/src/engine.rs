//! Evaluation runner, Baseline A/B cache, promotion/auto-rollback state machine,
//! and crash-recovery background worker.

use crate::{
    diagnosis::{
        AbSummary, CaseClassification, CaseExecutionResult, EvalDiagnosis, EvalStage, EvalSubject,
        EvalVerdict, FailureClass, VerifierOutcome, truncate_utf8_prefix, truncate_utf8_tail,
    },
    error::{EvalError, Result},
    policy::{check_change_policy, document_has_resources},
    spec::{
        DEFAULT_CASE_TIMEOUT_MS, EVAL_REPORT_PROTOCOL, EvalCaseSpec, EvalRunRequest,
        EvalThresholds, GateAbortRequest, GatePromoteRequest, MAX_WAIT_MS, PromotionGateState,
        STDERR_TAIL_MAX_BYTES, parse_case_input,
    },
    store::{EvalRunRecord, EvalStore, EvalSubmitReceipt, GateStatusView, PromotionGateRecord},
    trace::{evaluate_ab_gate, extract_run_trace, score_case_execution},
    verifier::{
        PreparedWorkspace, VerifierAgentContext, run_sandbox_verifier,
        validate_verifier_paths_eager, validate_workspace_fixture_eager,
    },
};
use nofy_agent_host::extension::KernelContext;
use nofy_agent_runtime::{
    control::{ApplyCommand, ControlError},
    mailbox::{InputAddress, MailboxSender},
    registry::ModuleKind,
    supervisor::{
        ExecutionRecord,
        jobs::{JobStatus, ManagedRunRequest},
    },
    system::{CompiledSystem, SystemBundle, content_digest},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const FALLBACK_TICK: Duration = Duration::from_millis(500);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct EvalEngine {
    store: EvalStore,
    active_steps: Arc<AtomicUsize>,
    step_done: Arc<Notify>,
    engine_stop: CancellationToken,
}

struct ActiveStepGuard {
    counter: Arc<AtomicUsize>,
    done: Arc<Notify>,
}

impl Drop for ActiveStepGuard {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.done.notify_waiters();
        }
    }
}

impl EvalEngine {
    pub fn open(state_dir: &Path) -> Result<Self> {
        let store = EvalStore::open(state_dir)?;
        Ok(Self {
            store,
            active_steps: Arc::new(AtomicUsize::new(0)),
            step_done: Arc::new(Notify::new()),
            engine_stop: CancellationToken::new(),
        })
    }

    pub fn store(&self) -> &EvalStore {
        &self.store
    }

    fn enter_active_step(&self) -> ActiveStepGuard {
        self.active_steps.fetch_add(1, Ordering::AcqRel);
        ActiveStepGuard {
            counter: self.active_steps.clone(),
            done: self.step_done.clone(),
        }
    }

    pub fn shutdown(&self) {
        self.engine_stop.cancel();
        self.store.notify_change();
    }

    /// Wait for any in-flight evaluation or gate step to settle before quiesce/shutdown.
    pub async fn drain(&self) -> Result<()> {
        let deadline = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        while self.active_steps.load(Ordering::Acquire) > 0 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(EvalError::Unavailable(
                    "eval gate extension drain timed out with active step(s)".into(),
                ));
            }
            let notified = self.step_done.notified();
            if self.active_steps.load(Ordering::Acquire) == 0 {
                break;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
        Ok(())
    }

    /// Submit a declarative evaluation run (`POST /api/v1/evals`).
    pub async fn submit_eval(
        &self,
        ctx: &KernelContext,
        request: EvalRunRequest,
    ) -> Result<(EvalSubmitReceipt, bool)> {
        request.validate()?;
        validate_cases_eager(&request.cases, ctx.state_dir()).await?;
        let candidate_bundle =
            load_release_for_system(ctx, &request.system, &request.candidate_release).await?;
        if !candidate_bundle
            .document
            .programs
            .contains_key(&request.program)
        {
            return Err(EvalError::Invalid(format!(
                "program `{}` not found in candidate release `{}`",
                request.program, request.candidate_release
            )));
        }

        let resolved_baseline = match &request.baseline_release {
            Some(base) => {
                let _ = load_release_for_system(ctx, &request.system, base).await?;
                Some(base.clone())
            }
            None => current_active_release(ctx, &request.system)
                .await?
                .map(|a| a.release),
        };

        let eval_id = request
            .eval_id
            .clone()
            .or_else(|| request.idempotency_key.clone())
            .unwrap_or_else(|| format!("eval-{}", uuid::Uuid::new_v4()));
        let req_digest = content_digest(&request)?;

        let initial_diag = EvalDiagnosis::pending(
            eval_id.clone(),
            EvalStage::Queued,
            EvalSubject {
                system: request.system.clone(),
                program: request.program.clone(),
                candidate_release: request.candidate_release.clone(),
                baseline_release: resolved_baseline.clone(),
                changed_modules: Vec::new(),
            },
            request.cases.len(),
        );

        let (record, created) = self
            .store
            .insert_eval_run(
                eval_id,
                req_digest,
                resolved_baseline,
                request,
                initial_diag,
            )
            .await?;

        Ok((
            EvalSubmitReceipt {
                eval_id: record.eval_id,
                status: record.status,
                stage: record.stage,
                system: record.system,
                program: record.program,
                candidate_release: record.candidate_release,
                baseline_release: record.baseline_release,
            },
            created,
        ))
    }

    /// Inspect an evaluation run (`GET /api/v1/evals/{eval_id}?wait_ms=...`),
    /// returning a compact `EvalDiagnosis` strictly `<= 8192` bytes.
    pub async fn inspect_eval(&self, eval_id: &str, wait_ms: u64) -> Result<EvalDiagnosis> {
        let clamped_wait = wait_ms.min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped_wait);
        let mut rx = self.store.observe();

        loop {
            let observed = *rx.borrow_and_update();
            let record = self
                .store
                .get_eval_run(eval_id)
                .await?
                .ok_or_else(|| EvalError::NotFound(format!("eval not found: {eval_id}")))?;
            let diag = diagnosis_for_record(&record)?;
            if diag.verdict.is_terminal() || clamped_wait == 0 {
                return Ok(diag);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(diag);
            }
            if *rx.borrow_and_update() != observed {
                continue;
            }
            let wait_res = tokio::select! {
                biased;
                _ = self.engine_stop.cancelled() => return Ok(diag),
                _ = tokio::time::sleep(remaining) => return Ok(diag),
                changed = rx.changed() => changed,
            };
            if wait_res.is_err() {
                return Ok(diag);
            }
        }
    }

    /// Resolve the effective `baseline_release` that a promotion gate would roll back
    /// to if `guard_check` fails or `abort` is invoked. Used by both HTTP auth checks
    /// and gate submission so `Scope::Resources` enforcement stays exact.
    pub async fn resolve_gate_baseline_release(
        &self,
        ctx: &KernelContext,
        request: &GatePromoteRequest,
    ) -> Result<Option<String>> {
        if let Some(base) = &request.baseline_release {
            return Ok(Some(base.clone()));
        }
        if let Some(active) = current_active_release(ctx, &request.system).await? {
            return Ok(Some(active.release));
        }
        if let Some(existing_eval_id) = &request.eval_id {
            if let Some(eval_rec) = self.store.get_eval_run(existing_eval_id).await? {
                return Ok(eval_rec.baseline_release);
            }
            return Ok(None);
        }
        if let Some(eval_req) = &request.eval {
            return Ok(eval_req.baseline_release.clone());
        }
        Ok(None)
    }

    /// Submit a promotion gate (`POST /api/v1/gates`).
    pub async fn submit_gate(
        &self,
        ctx: &KernelContext,
        request: GatePromoteRequest,
    ) -> Result<(GateStatusView, bool)> {
        request.validate()?;
        validate_cases_eager(&request.guard_cases, ctx.state_dir()).await?;
        let candidate_bundle =
            load_release_for_system(ctx, &request.system, &request.candidate_release).await?;

        let active = current_active_release(ctx, &request.system).await?;
        let expected_generation = match (request.expected_revision, request.expected_generation) {
            (Some(rev), Some(generation)) if rev.value() != generation => {
                return Err(EvalError::Invalid(
                    "conflicting expected_revision and expected_generation".into(),
                ));
            }
            (Some(rev), _) => (rev.value() != 0).then_some(rev.value()),
            (None, Some(generation)) => Some(generation),
            (None, None) => active.as_ref().map(|a| a.generation),
        };
        let mut resolved_baseline = match &request.baseline_release {
            Some(base) => {
                let _ = load_release_for_system(ctx, &request.system, base).await?;
                Some(base.clone())
            }
            None => active.as_ref().map(|a| a.release.clone()),
        };

        let gate_id = request
            .gate_id
            .clone()
            .or_else(|| request.idempotency_key.clone())
            .unwrap_or_else(|| format!("gate-{}", uuid::Uuid::new_v4()));
        let req_digest = content_digest(&request)?;

        let (eval_id, eval_program, inline_eval) = if let Some(existing_eval_id) = &request.eval_id
        {
            let eval_rec = self
                .store
                .get_eval_run(existing_eval_id)
                .await?
                .ok_or_else(|| {
                    EvalError::NotFound(format!("eval not found: {existing_eval_id}"))
                })?;
            if eval_rec.system != request.system
                || eval_rec.candidate_release != request.candidate_release
            {
                return Err(EvalError::Invalid(
                    "referenced eval_id does not match gate system/candidate_release".into(),
                ));
            }
            if resolved_baseline.is_none() {
                resolved_baseline = eval_rec.baseline_release.clone();
            }
            (existing_eval_id.clone(), eval_rec.program, None)
        } else if let Some(mut eval_req) = request.eval.clone() {
            if eval_req.eval_id.is_none() {
                eval_req.eval_id = Some(derive_inline_eval_id(&gate_id));
            }
            if eval_req.baseline_release.is_none() {
                eval_req.baseline_release = resolved_baseline.clone();
            }
            eval_req.validate()?;
            validate_cases_eager(&eval_req.cases, ctx.state_dir()).await?;
            if !candidate_bundle
                .document
                .programs
                .contains_key(&eval_req.program)
            {
                return Err(EvalError::Invalid(format!(
                    "program `{}` not found in candidate release `{}`",
                    eval_req.program, eval_req.candidate_release
                )));
            }
            if let Some(base) = &eval_req.baseline_release {
                let _ = load_release_for_system(ctx, &eval_req.system, base).await?;
                if resolved_baseline.is_none() {
                    resolved_baseline = Some(base.clone());
                }
            }
            let eval_id = eval_req
                .eval_id
                .clone()
                .unwrap_or_else(|| derive_inline_eval_id(&gate_id));
            let eval_program = eval_req.program.clone();
            let eval_req_digest = content_digest(&eval_req)?;
            let init_diag = EvalDiagnosis::pending(
                eval_id.clone(),
                EvalStage::Queued,
                EvalSubject {
                    system: eval_req.system.clone(),
                    program: eval_req.program.clone(),
                    candidate_release: eval_req.candidate_release.clone(),
                    baseline_release: resolved_baseline.clone(),
                    changed_modules: Vec::new(),
                },
                eval_req.cases.len(),
            );
            (
                eval_id,
                eval_program,
                Some((eval_req_digest, eval_req, init_diag)),
            )
        } else {
            return Err(EvalError::Invalid(
                "gate promotion requires eval_id or inline eval".into(),
            ));
        };

        if !request.guard_cases.is_empty() {
            let effective_guard_program = request
                .guard_program
                .as_deref()
                .unwrap_or(eval_program.as_str());
            if !candidate_bundle
                .document
                .programs
                .contains_key(effective_guard_program)
            {
                return Err(EvalError::Invalid(format!(
                    "guard_program `{effective_guard_program}` not found in candidate release `{}`",
                    request.candidate_release
                )));
            }
        }

        let (record, created) = self
            .store
            .insert_gate_with_inline_eval(
                gate_id,
                req_digest,
                resolved_baseline,
                expected_generation,
                eval_id,
                PromotionGateState::Candidate,
                request,
                inline_eval,
            )
            .await?;

        Ok((GateStatusView::from(&record), created))
    }

    /// Inspect a promotion gate (`GET /api/v1/gates/{gate_id}?wait_ms=...`).
    pub async fn inspect_gate(&self, gate_id: &str, wait_ms: u64) -> Result<GateStatusView> {
        let clamped_wait = wait_ms.min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped_wait);
        let mut rx = self.store.observe();

        loop {
            let observed = *rx.borrow_and_update();
            let record = self
                .store
                .get_gate(gate_id)
                .await?
                .ok_or_else(|| EvalError::NotFound(format!("gate not found: {gate_id}")))?;
            let view = GateStatusView::from(&record);
            if record.state.is_terminal() || clamped_wait == 0 {
                return Ok(view);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(view);
            }
            if *rx.borrow_and_update() != observed {
                continue;
            }
            let wait_res = tokio::select! {
                biased;
                _ = self.engine_stop.cancelled() => return Ok(view),
                _ = tokio::time::sleep(remaining) => return Ok(view),
                changed = rx.changed() => changed,
            };
            if wait_res.is_err() {
                return Ok(view);
            }
        }
    }

    /// Abort an in-progress promotion gate (`POST /api/v1/gates/{gate_id}/abort`).
    pub async fn abort_gate(
        &self,
        gate_id: &str,
        request: GateAbortRequest,
    ) -> Result<(GateStatusView, bool)> {
        request.validate()?;
        let (record, already_terminal) = self
            .store
            .request_gate_abort(gate_id, request.reason)
            .await?;
        Ok((GateStatusView::from(&record), already_terminal))
    }

    /// Independent asynchronous background loop mounted on `HostExtension::lifecycle().background_tasks`.
    /// Recovers unfinished `Evaluating` / `GuardCheck` / `Promoting` / `RollingBack` items on restart
    /// and never occupies a `worker.rs` concurrency slot (zero deadlock at `concurrency == 1`).
    pub async fn run_background_loop(
        &self,
        ctx: KernelContext,
        shutdown: CancellationToken,
    ) -> nofy_agent_host::Result<()> {
        let wake = self.store.wake_handle();
        let host_stop = ctx.stop_token().clone();
        let mut tick = tokio::time::interval(FALLBACK_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            if shutdown.is_cancelled()
                || host_stop.is_cancelled()
                || self.engine_stop.is_cancelled()
            {
                return Ok(());
            }

            let made_progress = match self.drive_once(&ctx, &shutdown).await {
                Ok(progress) => progress,
                Err(EvalError::Cancelled) => return Ok(()),
                Err(err) => {
                    tracing::warn!(error = %err, "eval gate background loop step failed");
                    false
                }
            };

            if made_progress {
                continue;
            }

            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                _ = host_stop.cancelled() => return Ok(()),
                _ = self.engine_stop.cancelled() => return Ok(()),
                _ = wake.notified() => {}
                _ = tick.tick() => {}
            }
        }
    }

    async fn drive_once(&self, ctx: &KernelContext, shutdown: &CancellationToken) -> Result<bool> {
        let Some(_history_guard) = ctx.try_execution_guard()? else {
            return Ok(false);
        };
        let _active = self.enter_active_step();
        let mut progress = false;

        // 1. Advance active gates first so abort/rollback transitions happen promptly.
        // Errors are isolated per gate so a malformed/poisoned record can never stall the queue.
        let gates = self.store.list_active_gates().await?;
        for gate in gates {
            if shutdown.is_cancelled()
                || ctx.stop_token().is_cancelled()
                || self.engine_stop.is_cancelled()
            {
                return Err(EvalError::Cancelled);
            }
            let gate_id = gate.gate_id.clone();
            let gate_state = gate.state;
            let promoted_gen = gate.promoted_generation;
            match self.advance_gate(ctx, gate, shutdown).await {
                Ok(advanced) => {
                    if advanced {
                        progress = true;
                    }
                }
                Err(EvalError::Cancelled) => return Err(EvalError::Cancelled),
                Err(err) if is_permanent_task_error(&err) => {
                    tracing::warn!(
                        gate_id = %gate_id,
                        error = %err,
                        "isolating permanently failed promotion gate"
                    );
                    let next_state =
                        if gate_state == PromotionGateState::GuardCheck && promoted_gen.is_some() {
                            PromotionGateState::RollingBack
                        } else {
                            PromotionGateState::Rejected
                        };
                    let _ = self
                        .store
                        .update_gate_state(&gate_id, next_state, Some(err.to_string()))
                        .await;
                    progress = true;
                }
                Err(err) => {
                    tracing::warn!(
                        gate_id = %gate_id,
                        error = %err,
                        "transient gate error; continuing with remaining items"
                    );
                }
            }
        }

        // 2. Execute standalone pending evaluations with per-item error isolation.
        let pending_evals = self.store.list_pending_evals().await?;
        for eval_rec in pending_evals {
            if shutdown.is_cancelled()
                || ctx.stop_token().is_cancelled()
                || self.engine_stop.is_cancelled()
            {
                return Err(EvalError::Cancelled);
            }
            let eval_id = eval_rec.eval_id.clone();
            match self.execute_eval(ctx, eval_rec, None, shutdown).await {
                Ok(()) => {
                    progress = true;
                }
                Err(EvalError::Cancelled) => return Err(EvalError::Cancelled),
                Err(err) if is_permanent_task_error(&err) => {
                    tracing::warn!(
                        eval_id = %eval_id,
                        error = %err,
                        "isolating permanently failed evaluation run"
                    );
                    let _ = self.mark_eval_error(&eval_id, &err.to_string()).await;
                    progress = true;
                }
                Err(err) => {
                    tracing::warn!(
                        eval_id = %eval_id,
                        error = %err,
                        "transient evaluation error; continuing with remaining items"
                    );
                }
            }
        }

        Ok(progress)
    }

    async fn advance_gate(
        &self,
        ctx: &KernelContext,
        gate: PromotionGateRecord,
        shutdown: &CancellationToken,
    ) -> Result<bool> {
        match gate.state {
            PromotionGateState::Candidate => {
                if gate.abort_requested {
                    if gate.owns_eval
                        && let Some(eval_id) = &gate.eval_id
                    {
                        let _ = self.mark_eval_aborted(eval_id).await;
                    }
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            gate.abort_reason
                                .or_else(|| Some("aborted before evaluation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                self.store
                    .update_gate_state(&gate.gate_id, PromotionGateState::Evaluating, None)
                    .await?;
                Ok(true)
            }
            PromotionGateState::Evaluating => {
                if gate.abort_requested {
                    if gate.owns_eval
                        && let Some(eval_id) = &gate.eval_id
                    {
                        let _ = self.mark_eval_aborted(eval_id).await;
                    }
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            gate.abort_reason
                                .or_else(|| Some("aborted during evaluation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                let Some(eval_id) = gate.eval_id.as_deref() else {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Rejected,
                            Some("gate missing eval_id".into()),
                        )
                        .await?;
                    return Ok(true);
                };
                let Some(eval_rec) = self.store.get_eval_run(eval_id).await? else {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Rejected,
                            Some(format!("linked eval `{eval_id}` not found")),
                        )
                        .await?;
                    return Ok(true);
                };
                if eval_rec.status == "queued" || eval_rec.status == "evaluating" {
                    if gate.owns_eval {
                        match self
                            .execute_eval(ctx, eval_rec, Some(&gate.gate_id), shutdown)
                            .await
                        {
                            Ok(()) => {}
                            Err(EvalError::Cancelled) => return Err(EvalError::Cancelled),
                            Err(err) if is_permanent_task_error(&err) => {
                                let msg = err.to_string();
                                let _ = self.mark_eval_error(eval_id, &msg).await;
                                self.store
                                    .update_gate_state(
                                        &gate.gate_id,
                                        PromotionGateState::Rejected,
                                        Some(format!("inline evaluation failed: {msg}")),
                                    )
                                    .await?;
                                return Ok(true);
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        // Shared external eval: let the standalone queue (or its owning
                        // gate) finish it so aborting this gate never cancels shared evals.
                        return Ok(false);
                    }
                }
                // Re-read gate and eval after execution (abort may have arrived mid-eval).
                let latest_gate = self.store.get_gate(&gate.gate_id).await?;
                if latest_gate.as_ref().is_some_and(|g| g.abort_requested) {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            latest_gate
                                .and_then(|g| g.abort_reason)
                                .or_else(|| Some("aborted during evaluation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                let finished = self
                    .store
                    .get_eval_run(eval_id)
                    .await?
                    .ok_or_else(|| EvalError::NotFound(format!("eval not found: {eval_id}")))?;
                match finished.verdict.as_deref() {
                    Some("passed") => {
                        self.store
                            .update_gate_state(&gate.gate_id, PromotionGateState::Promoting, None)
                            .await?;
                    }
                    Some("aborted") => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Aborted,
                                Some("linked evaluation aborted".into()),
                            )
                            .await?;
                    }
                    _ => {
                        let reason = finished
                            .primary_failure_class
                            .map(|c| format!("evaluation rejected: {c}"))
                            .or(finished.error_message)
                            .unwrap_or_else(|| "evaluation rejected".into());
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(reason),
                            )
                            .await?;
                    }
                }
                Ok(true)
            }
            PromotionGateState::Promoting => {
                let promote_cmd_id = format!("eval-gate-promote-{}", gate.gate_id);
                // Crash-recovery check BEFORE honoring abort: if the promotion apply
                // command already committed to ControlPlane prior to a crash, we MUST
                // record `promoted_generation` and roll back when `abort_requested == 1`
                // instead of marking `Aborted` and leaving the candidate active!
                if let Some(existing_receipt) = ctx
                    .control()
                    .inspect()
                    .await?
                    .and_then(|view| view.data.commands.get(&promote_cmd_id).cloned())
                {
                    self.store
                        .record_gate_promoted(&gate.gate_id, &existing_receipt)
                        .await?;
                    return Ok(true);
                }
                if gate.abort_requested {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            gate.abort_reason
                                .or_else(|| Some("aborted prior to activation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                let cmd = ApplyCommand {
                    command_id: promote_cmd_id,
                    system: gate.system.clone(),
                    release: gate.candidate_release.clone(),
                    expected_generation: gate.expected_generation,
                };
                match ctx.control().apply(cmd).await {
                    Ok(receipt) => {
                        self.store
                            .record_gate_promoted(&gate.gate_id, &receipt)
                            .await?;
                    }
                    Err(ControlError::Conflict { expected, actual }) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Superseded,
                                Some(format!(
                                    "promotion generation conflict: expected {expected:?}, actual {actual:?}"
                                )),
                            )
                            .await?;
                    }
                    Err(err) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(format!("promotion apply failed: {err}")),
                            )
                            .await?;
                    }
                }
                Ok(true)
            }
            PromotionGateState::GuardCheck => {
                self.run_guard_check(ctx, gate, shutdown).await?;
                Ok(true)
            }
            PromotionGateState::RollingBack => {
                let Some(baseline_release) = gate.baseline_release.clone() else {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Rejected,
                            Some("cannot roll back: no baseline_release recorded".into()),
                        )
                        .await?;
                    return Ok(true);
                };
                let cmd = ApplyCommand {
                    command_id: format!("eval-gate-rollback-{}", gate.gate_id),
                    system: gate.system.clone(),
                    release: baseline_release,
                    expected_generation: gate.promoted_generation,
                };
                match ctx.control().apply(cmd).await {
                    Ok(receipt) => {
                        self.store
                            .record_gate_rolled_back(&gate.gate_id, &receipt)
                            .await?;
                    }
                    Err(ControlError::Conflict { expected, actual }) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Superseded,
                                Some(format!(
                                    "rollback generation conflict: expected {expected:?}, actual {actual:?}"
                                )),
                            )
                            .await?;
                    }
                    Err(err) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(format!("rollback apply failed: {err}")),
                            )
                            .await?;
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn run_guard_check(
        &self,
        ctx: &KernelContext,
        gate: PromotionGateRecord,
        shutdown: &CancellationToken,
    ) -> Result<()> {
        if gate.abort_requested {
            self.store
                .update_gate_state(
                    &gate.gate_id,
                    PromotionGateState::RollingBack,
                    gate.abort_reason
                        .or_else(|| Some("aborted during guard_check".into())),
                )
                .await?;
            return Ok(());
        }

        if gate.request.guard_cases.is_empty() {
            if !self
                .store
                .try_mark_gate_accepted(&gate.gate_id, None)
                .await?
            {
                let reason = self
                    .store
                    .get_gate(&gate.gate_id)
                    .await?
                    .and_then(|g| g.abort_reason)
                    .unwrap_or_else(|| "aborted during guard_check".into());
                self.store
                    .update_gate_state(&gate.gate_id, PromotionGateState::RollingBack, Some(reason))
                    .await?;
            }
            return Ok(());
        }

        let program = if let Some(p) = &gate.request.guard_program {
            p.clone()
        } else if let Some(eval_id) = &gate.eval_id {
            self.store
                .get_eval_run(eval_id)
                .await?
                .map(|r| r.program)
                .unwrap_or_else(|| "main".into())
        } else {
            "main".into()
        };

        let bundle = load_release_for_system(ctx, &gate.system, &gate.candidate_release).await?;
        let compiled = compile_bundle(ctx, bundle).await?;
        let guard_eval_key = format!("guard-{}", gate.gate_id);
        let mut results = self
            .store
            .load_case_results(&guard_eval_key, "guard")
            .await?;

        for case in &gate.request.guard_cases {
            if self.is_gate_aborted(&gate.gate_id).await? {
                self.store
                    .update_gate_state(
                        &gate.gate_id,
                        PromotionGateState::RollingBack,
                        Some("aborted during guard_check".into()),
                    )
                    .await?;
                return Ok(());
            }
            if results.contains_key(&case.id) {
                continue;
            }
            match self
                .execute_single_case(
                    ctx,
                    &guard_eval_key,
                    "guard",
                    &compiled,
                    &program,
                    case,
                    DEFAULT_CASE_TIMEOUT_MS,
                    Some(&gate.gate_id),
                    shutdown,
                )
                .await
            {
                Ok(case_result) => {
                    self.store
                        .save_case_result(&guard_eval_key, "guard", None, &case_result)
                        .await?;
                    results.insert(case.id.clone(), case_result);
                }
                Err(EvalError::Cancelled) => {
                    if self.is_gate_aborted(&gate.gate_id).await? {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::RollingBack,
                                Some("aborted during guard_check".into()),
                            )
                            .await?;
                        return Ok(());
                    }
                    return Err(EvalError::Cancelled);
                }
                Err(err) => return Err(err),
            }
        }

        if self.is_gate_aborted(&gate.gate_id).await? {
            self.store
                .update_gate_state(
                    &gate.gate_id,
                    PromotionGateState::RollingBack,
                    Some("aborted during guard_check".into()),
                )
                .await?;
            return Ok(());
        }

        let thresholds = gate
            .request
            .guard_thresholds
            .clone()
            .unwrap_or_else(EvalThresholds::guard_default);
        let subject = EvalSubject {
            system: gate.system.clone(),
            program,
            candidate_release: gate.candidate_release.clone(),
            baseline_release: gate.baseline_release.clone(),
            changed_modules: Vec::new(),
        };
        let (mut diag, _) = evaluate_ab_gate(
            guard_eval_key,
            EvalStage::GuardCheck,
            subject,
            &gate.request.guard_cases,
            &results,
            None,
            false,
            &thresholds,
        )?;
        if diag.verdict != EvalVerdict::Passed {
            diag.primary_failure_class = Some(
                diag.primary_failure_class
                    .unwrap_or(FailureClass::GuardCheckFailed),
            );
            let diag = diag.compact_to_budget()?;
            self.store
                .record_gate_guard_diagnosis(
                    &gate.gate_id,
                    PromotionGateState::RollingBack,
                    &diag,
                    Some("post-promotion guard_check failed; initiating rollback".into()),
                )
                .await?;
        } else if !self
            .store
            .try_mark_gate_accepted(&gate.gate_id, Some(&diag))
            .await?
        {
            let reason = self
                .store
                .get_gate(&gate.gate_id)
                .await?
                .and_then(|g| g.abort_reason)
                .unwrap_or_else(|| "aborted during guard_check".into());
            self.store
                .record_gate_guard_diagnosis(
                    &gate.gate_id,
                    PromotionGateState::RollingBack,
                    &diag,
                    Some(reason),
                )
                .await?;
        }
        Ok(())
    }

    async fn execute_eval(
        &self,
        ctx: &KernelContext,
        record: EvalRunRecord,
        gate_id: Option<&str>,
        shutdown: &CancellationToken,
    ) -> Result<()> {
        let eval_id = record.eval_id.clone();
        let req = record.request.clone();
        let candidate_bundle =
            load_release_for_system(ctx, &req.system, &req.candidate_release).await?;
        let baseline_release = match &record.baseline_release {
            Some(base) => Some(base.clone()),
            None => current_active_release(ctx, &req.system)
                .await?
                .map(|a| a.release),
        };
        let baseline_bundle = match &baseline_release {
            Some(base) => Some(load_release_for_system(ctx, &req.system, base).await?),
            None => None,
        };

        // Stage 1: Static ChangePolicy preflight BEFORE any case executes.
        let policy_report = check_change_policy(
            &req.change_policy,
            &candidate_bundle,
            baseline_bundle.as_ref(),
            ctx.registry(),
        )?;
        let subject = EvalSubject {
            system: req.system.clone(),
            program: req.program.clone(),
            candidate_release: req.candidate_release.clone(),
            baseline_release: baseline_release.clone(),
            changed_modules: policy_report.changed_modules.clone(),
        };

        if !policy_report.passed() {
            let diag = EvalDiagnosis {
                protocol: EVAL_REPORT_PROTOCOL.to_owned(),
                eval_id: eval_id.clone(),
                verdict: EvalVerdict::Rejected,
                stage: EvalStage::PolicyCheck,
                primary_failure_class: Some(FailureClass::ChangePolicyViolation),
                subject,
                ab_summary: AbSummary {
                    total_cases: req.cases.len(),
                    threshold_breaches: policy_report.violations.clone(),
                    ..AbSummary::default()
                },
                policy_violations: policy_report.violations,
                failed_cases: Vec::new(),
                truncated: false,
                omitted_failed_cases: 0,
            }
            .compact_to_budget()?;
            self.store
                .complete_eval_run(
                    &eval_id,
                    &diag,
                    Some("change_policy preflight rejected candidate".into()),
                )
                .await?;
            return Ok(());
        }

        let evaluating_diag = EvalDiagnosis::pending(
            eval_id.clone(),
            EvalStage::Evaluating,
            subject.clone(),
            req.cases.len(),
        );
        self.store
            .update_eval_stage(
                &eval_id,
                "evaluating",
                EvalStage::Evaluating,
                baseline_release.clone(),
                Some(&evaluating_diag),
            )
            .await?;

        let default_timeout = req.case_timeout_ms.unwrap_or(DEFAULT_CASE_TIMEOUT_MS);

        // Stage 2: Baseline arm (cached in `eval_baseline_cache` when enabled).
        let (baseline_results, baseline_cache_hit) = if let (Some(base_rel), Some(base_bundle)) =
            (baseline_release.as_deref(), baseline_bundle.as_ref())
        {
            let suite_digest = compute_suite_digest(&req.cases, default_timeout)?;
            let fixture_digest = compute_fixture_digest(&req.cases)?;
            let model_identity = compute_model_identity(base_bundle, &req.program)?;
            let cache_key = compute_baseline_cache_key(
                base_rel,
                &req.program,
                &suite_digest,
                &fixture_digest,
                &model_identity,
            );

            if req.use_baseline_cache
                && let Some(cached) = self.store.get_baseline_cache(&cache_key).await?
                && req.cases.iter().all(|c| cached.contains_key(&c.id))
                && baseline_results_cacheable(&cached)
            {
                (Some(cached), true)
            } else {
                let compiled_base = compile_bundle(ctx, base_bundle.clone()).await?;
                let mut results = self.store.load_case_results(&eval_id, "baseline").await?;
                for case in &req.cases {
                    if let Some(gid) = gate_id
                        && self.is_gate_aborted(gid).await?
                    {
                        self.mark_eval_aborted(&eval_id).await?;
                        return Ok(());
                    }
                    if results.contains_key(&case.id) {
                        continue;
                    }
                    match self
                        .execute_single_case(
                            ctx,
                            &eval_id,
                            "baseline",
                            &compiled_base,
                            &req.program,
                            case,
                            default_timeout,
                            gate_id,
                            shutdown,
                        )
                        .await
                    {
                        Ok(res) => {
                            self.store
                                .save_case_result(&eval_id, "baseline", None, &res)
                                .await?;
                            results.insert(case.id.clone(), res);
                        }
                        Err(EvalError::Cancelled) => {
                            if let Some(gid) = gate_id
                                && self.is_gate_aborted(gid).await?
                            {
                                self.mark_eval_aborted(&eval_id).await?;
                                return Ok(());
                            }
                            return Err(EvalError::Cancelled);
                        }
                        Err(err) => return Err(err),
                    }
                }
                if req.use_baseline_cache && baseline_results_cacheable(&results) {
                    let _ = self
                        .store
                        .put_baseline_cache(
                            cache_key,
                            base_rel.to_owned(),
                            req.program.clone(),
                            suite_digest,
                            fixture_digest,
                            model_identity,
                            &results,
                        )
                        .await;
                }
                (Some(results), false)
            }
        } else {
            (None, false)
        };

        // Stage 3: Candidate arm.
        let compiled_cand = compile_bundle(ctx, candidate_bundle).await?;
        let mut candidate_results = self.store.load_case_results(&eval_id, "candidate").await?;
        for case in &req.cases {
            if let Some(gid) = gate_id
                && self.is_gate_aborted(gid).await?
            {
                self.mark_eval_aborted(&eval_id).await?;
                return Ok(());
            }
            if candidate_results.contains_key(&case.id) {
                continue;
            }
            match self
                .execute_single_case(
                    ctx,
                    &eval_id,
                    "candidate",
                    &compiled_cand,
                    &req.program,
                    case,
                    default_timeout,
                    gate_id,
                    shutdown,
                )
                .await
            {
                Ok(res) => {
                    let base_pass = baseline_results
                        .as_ref()
                        .and_then(|map| map.get(&case.id))
                        .map(|r| r.passed);
                    let class = CaseClassification::from_pair(base_pass, res.passed);
                    self.store
                        .save_case_result(&eval_id, "candidate", Some(class), &res)
                        .await?;
                    candidate_results.insert(case.id.clone(), res);
                }
                Err(EvalError::Cancelled) => {
                    if let Some(gid) = gate_id
                        && self.is_gate_aborted(gid).await?
                    {
                        self.mark_eval_aborted(&eval_id).await?;
                        return Ok(());
                    }
                    return Err(EvalError::Cancelled);
                }
                Err(err) => return Err(err),
            }
        }

        // Stage 4: Paired A/B scoring & compact <= 8 KiB diagnosis persistence.
        let (diagnosis, _) = evaluate_ab_gate(
            eval_id.clone(),
            EvalStage::Completed,
            subject,
            &req.cases,
            &candidate_results,
            baseline_results.as_ref(),
            baseline_cache_hit,
            &req.thresholds,
        )?;
        let error_msg = if diagnosis.verdict == EvalVerdict::Passed {
            None
        } else {
            diagnosis
                .primary_failure_class
                .map(|c| c.as_str().to_owned())
        };
        self.store
            .complete_eval_run(&eval_id, &diagnosis, error_msg)
            .await?;
        Ok(())
    }

    async fn execute_single_case(
        &self,
        ctx: &KernelContext,
        eval_id: &str,
        arm: &str,
        compiled: &CompiledSystem,
        program: &str,
        case: &EvalCaseSpec,
        default_timeout_ms: u64,
        gate_id: Option<&str>,
        shutdown: &CancellationToken,
    ) -> Result<CaseExecutionResult> {
        let workspace = match &case.workspace {
            Some(fixture) => {
                let fixture_owned = fixture.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    PreparedWorkspace::materialize(&fixture_owned)
                })
                .await
                .map_err(|e| {
                    EvalError::Unavailable(format!("workspace materialize task failed: {e}"))
                })??;
                Some(prepared)
            }
            None => None,
        };
        let ws_path_str = workspace
            .as_ref()
            .and_then(|w| w.root().to_str())
            .map(str::to_owned);

        let substituted_input = case
            .input
            .as_ref()
            .map(|v| substitute_workspace_value(v, ws_path_str.as_deref()));
        let substituted_params = case
            .parameters
            .as_ref()
            .map(|v| substitute_workspace_value(v, ws_path_str.as_deref()));

        let (run_id, thread_id) = if workspace.is_some() {
            // Workspace cases are tied to this freshly materialized TempDir; if a
            // prior host crashed mid-case before persisting `eval_case_results`,
            // allocate a fresh attempt run_id instead of reusing a stale run that
            // operated on a deleted TempDir.
            let mut attempt: u32 = 0;
            loop {
                let cand_run = deterministic_case_run_id_attempt(eval_id, arm, &case.id, attempt);
                if ctx.store().managed_run(&cand_run).await?.is_none() {
                    let cand_thread =
                        deterministic_case_thread_id_attempt(eval_id, arm, &case.id, attempt);
                    break (cand_run, cand_thread);
                }
                attempt = attempt.saturating_add(1);
                if attempt > 64 {
                    return Err(EvalError::Unavailable(format!(
                        "exceeded workspace recovery attempts for case `{}`",
                        case.id
                    )));
                }
            }
        } else {
            (
                deterministic_case_run_id_attempt(eval_id, arm, &case.id, 0),
                deterministic_case_thread_id_attempt(eval_id, arm, &case.id, 0),
            )
        };

        // Idempotent submit: if already submitted prior to host restart, wait for completion.
        if ctx.store().managed_run(&run_id).await?.is_none() {
            let compiled_program = compiled.program(program)?;
            let _admitted = ctx.admit_program(compiled_program).await?;
            let request = ManagedRunRequest {
                approval_mode: None,
                run_id: run_id.clone(),
                thread_id,
                system: compiled.bundle.document.name.clone(),
                release: compiled.bundle.digest.clone(),
                program: program.to_owned(),
                input: parse_case_input(substituted_input.as_ref())?,
                parameters: substituted_params,
            };
            ctx.supervisor().submit_managed(request, compiled).await?;
            ctx.wake().notify_one();
        } else {
            ctx.wake().notify_one();
        }

        let timeout = Duration::from_millis(case.timeout_ms.unwrap_or(default_timeout_ms));
        let started = Instant::now();
        let (execution, timed_out) = self
            .wait_for_managed_run(ctx, eval_id, &run_id, timeout, gate_id, shutdown)
            .await?;
        let measured_wall_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        let trace =
            extract_run_trace(ctx.store(), &run_id, execution.as_ref(), measured_wall_ms).await?;

        let verifier_outcome = if timed_out {
            None
        } else if let Some(verifier_spec) = &case.verifier {
            let agent_ctx = VerifierAgentContext {
                case_id: case.id.clone(),
                run_id: run_id.clone(),
                status: trace.status.clone(),
                output: trace.output.clone(),
                structured_output: trace.structured_output.clone(),
            };
            let verifier_cancel = shutdown.child_token();
            match run_sandbox_verifier(
                ctx,
                self.store.scratch_dir(),
                verifier_spec,
                workspace.as_ref(),
                &agent_ctx,
                verifier_cancel,
            )
            .await
            {
                Ok(outcome) => Some(outcome),
                Err(EvalError::IsolationUnavailable(msg)) => Some(VerifierOutcome {
                    passed: false,
                    isolation_unavailable: true,
                    stderr_tail: truncate_utf8_tail(&msg, STDERR_TAIL_MAX_BYTES),
                    ..VerifierOutcome::default()
                }),
                Err(EvalError::VerifierTamper(msg)) => Some(VerifierOutcome {
                    passed: false,
                    tampered_paths: vec!["readonly_paths".into()],
                    stderr_tail: truncate_utf8_tail(&msg, STDERR_TAIL_MAX_BYTES),
                    ..VerifierOutcome::default()
                }),
                Err(err) => Some(VerifierOutcome {
                    passed: false,
                    stderr_tail: truncate_utf8_tail(&err.to_string(), STDERR_TAIL_MAX_BYTES),
                    ..VerifierOutcome::default()
                }),
            }
        } else if let Some(ws) = &workspace {
            let tampered = ws.verify_readonly_integrity_async().await?;
            if !tampered.is_empty() {
                Some(VerifierOutcome {
                    passed: false,
                    tampered_paths: tampered.clone(),
                    stderr_tail: truncate_utf8_tail(
                        &format!(
                            "verifier_tamper_rejected: readonly_paths modified: {}",
                            tampered.join(", ")
                        ),
                        STDERR_TAIL_MAX_BYTES,
                    ),
                    ..VerifierOutcome::default()
                })
            } else {
                None
            }
        } else {
            None
        };

        Ok(score_case_execution(
            case,
            run_id,
            trace,
            verifier_outcome,
            timed_out,
        ))
    }

    async fn wait_for_managed_run(
        &self,
        ctx: &KernelContext,
        eval_id: &str,
        run_id: &str,
        timeout: Duration,
        gate_id: Option<&str>,
        shutdown: &CancellationToken,
    ) -> Result<(Option<ExecutionRecord>, bool)> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut run_watch = ctx.store().watch_run(run_id)?;
        let mut ws_watch = ctx.store().observe_workspace();
        let mut eval_watch = self.store.observe();
        let host_stop = ctx.stop_token().clone();

        loop {
            let seen_run = *run_watch.borrow_and_update();
            let seen_ws = *ws_watch.borrow_and_update();
            let seen_eval = *eval_watch.borrow_and_update();

            let aborted = if let Some(gid) = gate_id {
                self.is_gate_aborted(gid).await?
            } else {
                self.store.has_aborted_gate_for_eval(eval_id).await?
            };
            if aborted {
                let _ = cancel_managed_run(ctx, run_id, &format!("eval-abort-{run_id}")).await;
                return Err(EvalError::Cancelled);
            }

            let managed = ctx.store().managed_run(run_id).await?;
            let execution = ctx.store().execution_record(run_id).await?;
            let is_settled = managed.as_ref().is_some_and(|m| {
                matches!(
                    m.status,
                    JobStatus::Closed
                        | JobStatus::Failed
                        | JobStatus::Cancelled
                        | JobStatus::Abandoned
                )
            }) || execution
                .as_ref()
                .is_some_and(|e| e.status != "running" && e.status != "queued");
            if is_settled {
                return Ok((execution, false));
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let _ = cancel_managed_run(ctx, run_id, &format!("eval-timeout-{run_id}")).await;
                let exec_after = ctx.store().execution_record(run_id).await?;
                return Ok((exec_after, true));
            }

            if *run_watch.borrow_and_update() != seen_run
                || *ws_watch.borrow_and_update() != seen_ws
                || *eval_watch.borrow_and_update() != seen_eval
            {
                continue;
            }

            let step_wait = remaining.min(Duration::from_millis(250));
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Err(EvalError::Cancelled),
                _ = host_stop.cancelled() => return Err(EvalError::Cancelled),
                _ = self.engine_stop.cancelled() => return Err(EvalError::Cancelled),
                _ = eval_watch.changed() => {}
                _ = run_watch.changed() => {}
                _ = ws_watch.changed() => {}
                _ = tokio::time::sleep(step_wait) => {}
            }
        }
    }

    async fn is_gate_aborted(&self, gate_id: &str) -> Result<bool> {
        Ok(self
            .store
            .get_gate(gate_id)
            .await?
            .is_some_and(|g| g.abort_requested))
    }

    async fn mark_eval_aborted(&self, eval_id: &str) -> Result<()> {
        let Some(rec) = self.store.get_eval_run(eval_id).await? else {
            return Ok(());
        };
        let mut diag = diagnosis_for_record(&rec)?;
        if diag.verdict.is_terminal() {
            return Ok(());
        }
        diag.verdict = EvalVerdict::Aborted;
        diag.stage = EvalStage::Completed;
        self.store
            .complete_eval_run(eval_id, &diag, Some("aborted".into()))
            .await
    }

    async fn mark_eval_error(&self, eval_id: &str, message: &str) -> Result<()> {
        let Some(rec) = self.store.get_eval_run(eval_id).await? else {
            return Ok(());
        };
        let mut diag = diagnosis_for_record(&rec)?;
        if diag.verdict.is_terminal() {
            return Ok(());
        }
        diag.verdict = EvalVerdict::Error;
        diag.stage = EvalStage::Completed;
        diag.primary_failure_class = Some(FailureClass::RunFailed);
        diag.ab_summary
            .threshold_breaches
            .push(truncate_utf8_prefix(message, 256));
        let diag = diag.compact_to_budget()?;
        self.store
            .complete_eval_run(eval_id, &diag, Some(truncate_utf8_prefix(message, 512)))
            .await
    }
}

pub fn document_uses_resources(
    ctx: &KernelContext,
    document: &nofy_agent_runtime::system::SystemDocument,
) -> bool {
    document_has_resources(document, ctx.registry())
}

fn is_permanent_task_error(err: &EvalError) -> bool {
    match err {
        EvalError::Invalid(_)
        | EvalError::NotFound(_)
        | EvalError::Conflict(_)
        | EvalError::VerifierTamper(_)
        | EvalError::IsolationUnavailable(_)
        | EvalError::Runtime(_) => true,
        EvalError::Control(ctrl) => !matches!(
            ctrl,
            ControlError::Busy | ControlError::Storage(_) | ControlError::CommitUncertain(_)
        ),
        EvalError::Storage(_)
        | EvalError::Unavailable(_)
        | EvalError::Host(_)
        | EvalError::Cancelled => false,
    }
}

async fn validate_cases_eager(cases: &[EvalCaseSpec], state_dir: &Path) -> Result<()> {
    let fixtures: Vec<crate::spec::WorkspaceFixture> =
        cases.iter().filter_map(|c| c.workspace.clone()).collect();
    let verifiers: Vec<crate::spec::SandboxVerifierSpec> =
        cases.iter().filter_map(|c| c.verifier.clone()).collect();
    if fixtures.is_empty() && verifiers.is_empty() {
        return Ok(());
    }
    let private_root = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        for fixture in &fixtures {
            validate_workspace_fixture_eager(fixture)?;
        }
        for verifier in &verifiers {
            validate_verifier_paths_eager(verifier, &private_root)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| EvalError::Unavailable(format!("case validation task failed: {e}")))?
}

fn derive_inline_eval_id(gate_id: &str) -> String {
    let candidate = format!("eval-for-{gate_id}");
    if candidate.len() <= 128 {
        candidate
    } else {
        format!("eval-g-{}", short_sha256(&[gate_id]))
    }
}

fn baseline_results_cacheable(results: &BTreeMap<String, CaseExecutionResult>) -> bool {
    !results.is_empty()
        && results.values().all(|r| {
            !matches!(
                r.failure_class,
                Some(FailureClass::RunTimeout | FailureClass::IsolationUnavailable)
            ) && r.status != "timeout"
                && r.status != "cancelled"
        })
}

async fn cancel_managed_run(ctx: &KernelContext, run_id: &str, command_id: &str) -> Result<()> {
    let Some(record) = ctx.store().execution_record(run_id).await? else {
        let _ = ctx.supervisor().cancel_submitted(run_id).await;
        ctx.wake().notify_one();
        return Ok(());
    };
    let address = InputAddress {
        root_run_id: run_id.to_owned(),
        run_id: run_id.to_owned(),
        thread_id: record.thread_id,
        agent: record.snapshot.name().into(),
    };
    let _ = ctx.store().cancel(&address, command_id).await;
    ctx.wake().notify_one();
    Ok(())
}

async fn load_release_for_system(
    ctx: &KernelContext,
    system: &str,
    release: &str,
) -> Result<SystemBundle> {
    let bundle = ctx.control().export(release).await?;
    if bundle.document.name != system {
        return Err(EvalError::Invalid(format!(
            "release `{release}` belongs to system `{}`, not `{system}`",
            bundle.document.name
        )));
    }
    Ok(bundle)
}

async fn current_active_release(
    ctx: &KernelContext,
    system: &str,
) -> Result<Option<nofy_agent_runtime::control::Activation>> {
    Ok(ctx
        .control()
        .inspect()
        .await?
        .and_then(|v| v.data.active.get(system).cloned()))
}

async fn compile_bundle(ctx: &KernelContext, bundle: SystemBundle) -> Result<CompiledSystem> {
    let registry = ctx.registry().clone();
    tokio::task::spawn_blocking(move || bundle.restore(&registry))
        .await
        .map_err(|e| EvalError::Unavailable(format!("compile release task failed: {e}")))?
        .map_err(EvalError::Runtime)
}

fn diagnosis_for_record(record: &EvalRunRecord) -> Result<EvalDiagnosis> {
    if let Some(diag) = &record.diagnosis {
        return diag.clone().compact_to_budget();
    }
    let stage = match record.stage.as_str() {
        "policy_check" => EvalStage::PolicyCheck,
        "evaluating" => EvalStage::Evaluating,
        "guard_check" => EvalStage::GuardCheck,
        "completed" => EvalStage::Completed,
        _ => EvalStage::Queued,
    };
    EvalDiagnosis::pending(
        record.eval_id.clone(),
        stage,
        EvalSubject {
            system: record.system.clone(),
            program: record.program.clone(),
            candidate_release: record.candidate_release.clone(),
            baseline_release: record.baseline_release.clone(),
            changed_modules: Vec::new(),
        },
        record.request.cases.len(),
    )
    .compact_to_budget()
}

fn substitute_workspace_value(value: &Value, workspace_path: Option<&str>) -> Value {
    let Some(ws) = workspace_path else {
        return value.clone();
    };
    match value {
        Value::String(s) => Value::String(s.replace("{{workspace}}", ws)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_workspace_value(item, Some(ws)))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute_workspace_value(v, Some(ws))))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn deterministic_case_run_id_attempt(
    eval_id: &str,
    arm: &str,
    case_id: &str,
    attempt: u32,
) -> String {
    let hash = if attempt == 0 {
        short_sha256(&[eval_id, arm, case_id])
    } else {
        let attempt_str = attempt.to_string();
        short_sha256(&[eval_id, arm, case_id, &attempt_str])
    };
    format!("eval-{arm}-{hash}")
}

fn deterministic_case_thread_id_attempt(
    eval_id: &str,
    arm: &str,
    case_id: &str,
    attempt: u32,
) -> String {
    let hash = if attempt == 0 {
        short_sha256(&[eval_id, arm, case_id, "thread"])
    } else {
        let attempt_str = attempt.to_string();
        short_sha256(&[eval_id, arm, case_id, "thread", &attempt_str])
    };
    format!("eval-t-{arm}-{hash}")
}

fn short_sha256(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let hex = format!("{:x}", hasher.finalize());
    hex.get(..24).unwrap_or(&hex).to_owned()
}

pub fn compute_suite_digest(cases: &[EvalCaseSpec], default_timeout_ms: u64) -> Result<String> {
    let projected: Vec<Value> = cases
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "tags": c.tags,
                "input": c.input,
                "parameters": c.parameters,
                "assertions": c.assertions,
                "verifier": c.verifier,
                "effective_timeout_ms": c.timeout_ms.unwrap_or(default_timeout_ms),
            })
        })
        .collect();
    Ok(content_digest(&projected)?)
}

pub fn compute_fixture_digest(cases: &[EvalCaseSpec]) -> Result<String> {
    let projected: BTreeMap<&str, &Option<crate::spec::WorkspaceFixture>> = cases
        .iter()
        .map(|c| (c.id.as_str(), &c.workspace))
        .collect();
    Ok(content_digest(&projected)?)
}

pub fn compute_model_identity(bundle: &SystemBundle, program: &str) -> Result<String> {
    let prog_digest = bundle
        .lock
        .programs
        .get(program)
        .map(|p| p.composition_digest.clone())
        .unwrap_or_default();
    let model_modules: Vec<Value> = bundle
        .lock
        .modules
        .iter()
        .filter(|m| {
            m.factory.kind == ModuleKind::Model || m.definition.factory.starts_with("model.")
        })
        .map(|m| {
            json!({
                "reference": m.definition.reference,
                "factory": m.definition.factory,
                "revision": m.factory.revision,
                "config": m.definition.config,
            })
        })
        .collect();
    Ok(content_digest(&json!({
        "program_composition": prog_digest,
        "models": model_modules,
    }))?)
}

pub fn compute_baseline_cache_key(
    baseline_release: &str,
    program: &str,
    suite_digest: &str,
    fixture_digest: &str,
    model_identity: &str,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        "nofy.eval.baseline_cache/v1",
        baseline_release,
        program,
        suite_digest,
        fixture_digest,
        model_identity,
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}
