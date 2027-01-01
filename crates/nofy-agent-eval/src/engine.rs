//! Evaluation runner, Baseline A/B cache, promotion/auto-rollback state machine,
//! and crash-recovery background worker.

use crate::{
    case_host::{CaseHostLease, CaseHostProvider, CaseHostRequest},
    continuation::CaseContinuationBlock,
    diagnosis::{
        AbSummary, CaseClassification, CaseExecutionResult, EvalDiagnosis, EvalStage, EvalSubject,
        EvalVerdict, FailureClass, VerifierOutcome, truncate_utf8_prefix, truncate_utf8_tail,
    },
    error::{EvalError, Result},
    policy::{check_change_policy, document_has_resources},
    spec::{
        DEFAULT_CASE_TIMEOUT_MS, EVAL_REPORT_PROTOCOL, EvalApprovalPolicy, EvalCaseSpec,
        EvalRunRequest, EvalThresholds, GateAbortRequest, GatePromoteRequest,
        MAX_AUTO_APPROVAL_STEPS, MAX_WAIT_MS, PromotionGateState, STDERR_TAIL_MAX_BYTES,
        parse_case_input,
    },
    store::{EvalRunRecord, EvalStore, EvalSubmitReceipt, GateStatusView, PromotionGateRecord},
    trace::{
        ExtractedTrace, evaluate_ab_gate, extract_run_trace_with_evidence, score_case_execution,
    },
    verifier::{
        PreparedWorkspace, VerifierAgentContext, build_tamper_verifier_outcome,
        run_sandbox_verifier, validate_verifier_paths_eager, validate_workspace_fixture_eager,
    },
};
mod approval_recovery;

use nofy_agent_host::extension::KernelContext;
use nofy_agent_runtime::{
    RunOutcome,
    control::{ApplyCommand, ControlError},
    history::ExecutionRecord,
    mailbox::{InputAddress, MailboxSender},
    registry::{ModuleDefinition, ModuleKind},
    runtime_contract::RuntimeNotifications,
    supervisor::{
        ApprovalRequest,
        jobs::{JobStatus, ManagedRunRequest},
    },
    system::{CompiledSystem, ProgramDefinition, SystemBundle, SystemDocument, content_digest},
};
use nofy_protocol::{ApprovalScopeDto, RunControlAction, RunControlInput, RunInspectView};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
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

/// A replay is historical evidence, not a current lifecycle observation.
#[derive(Debug)]
pub struct LockedCaseEvaluation {
    pub result: CaseExecutionResult,
    pub replayed: bool,
}

#[derive(Clone)]
pub struct EvalEngine {
    store: EvalStore,
    active_steps: Arc<AtomicUsize>,
    step_done: Arc<Notify>,
    engine_stop: CancellationToken,
    case_hosts: Option<Arc<dyn CaseHostProvider>>,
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
        Ok(Self::with_store(EvalStore::open(state_dir)?))
    }

    pub fn with_store(store: EvalStore) -> Self {
        Self {
            store,
            active_steps: Arc::new(AtomicUsize::new(0)),
            step_done: Arc::new(Notify::new()),
            engine_stop: CancellationToken::new(),
            case_hosts: None,
        }
    }

    pub fn with_case_host_provider(mut self, provider: Arc<dyn CaseHostProvider>) -> Self {
        self.case_hosts = Some(provider);
        self
    }

    /// Return the frozen score for a named independent trial, without
    /// re-dispatching an already scored case.
    pub async fn evaluate_locked_case(
        &self,
        parent: &KernelContext,
        profile: &str,
        trial: &str,
        bundle: &SystemBundle,
        program: &str,
        case: &EvalCaseSpec,
        shutdown: &CancellationToken,
    ) -> Result<CaseExecutionResult> {
        Ok(self
            .evaluate_locked_case_with_receipt(
                parent, profile, trial, bundle, program, case, shutdown,
            )
            .await?
            .result)
    }

    /// Run one externally supplied locked release using the exact same
    /// independent case machinery as a paired Eval. The source need never
    /// be installed into the scoring Host catalog or have its original
    /// workspace path available. Durable case admission/recovery receipts are
    /// retained; this standalone trial is not a promotion or a paired Eval.
    pub async fn evaluate_locked_case_with_receipt(
        &self,
        parent: &KernelContext,
        profile: &str,
        trial: &str,
        bundle: &SystemBundle,
        program: &str,
        case: &EvalCaseSpec,
        shutdown: &CancellationToken,
    ) -> Result<LockedCaseEvaluation> {
        crate::spec::bounded_identifier(trial, "standalone case trial")?;
        crate::spec::bounded_identifier(program, "standalone case program")?;
        case.validate()?;
        bundle.validate()?;
        if !bundle.lock.programs.contains_key(program) {
            return Err(EvalError::Invalid(
                "standalone case program missing from locked release".into(),
            ));
        }
        self.validate_case_host(Some(profile), std::slice::from_ref(case))?;
        validate_cases_eager(std::slice::from_ref(case), parent.state_dir()).await?;
        self.execute_single_case(
            parent,
            trial,
            "standalone",
            bundle,
            None,
            program,
            case,
            CaseRunOptions {
                default_timeout_ms: DEFAULT_CASE_TIMEOUT_MS,
                approval_policy: case.approval_policy.unwrap_or_default(),
                gate_id: None,
                case_host: Some(profile),
            },
            shutdown,
        )
        .await
    }

    fn case_host_provider(&self, profile: &str) -> Result<&dyn CaseHostProvider> {
        let provider = self.case_hosts.as_deref().ok_or_else(|| {
            EvalError::Invalid(
                "independent case Host requested but there is no trusted provider".into(),
            )
        })?;
        provider.validate_profile(profile)?;
        Ok(provider)
    }

    pub fn validate_case_host(&self, profile: Option<&str>, cases: &[EvalCaseSpec]) -> Result<()> {
        if profile.is_none() && cases.iter().any(|c| c.assertions.case_gate.is_some()) {
            return Err(EvalError::Invalid(
                "case_gate assertions require an independent case Host".into(),
            ));
        }
        if let Some(profile) = profile {
            self.case_host_provider(profile)?;
        }
        Ok(())
    }

    pub fn native_case_budget(&self, profile: &str) -> Result<crate::NativeCaseBudgetCeiling> {
        let ceiling = self
            .case_host_provider(profile)?
            .native_budget_ceiling()
            .ok_or_else(|| {
                EvalError::Invalid("independent case provider has no native budget ceiling".into())
            })?;
        ceiling.validate()?;
        Ok(ceiling)
    }

    pub fn preflight_budgeted_case_bundle(
        &self,
        profile: &str,
        bundle: &SystemBundle,
    ) -> Result<()> {
        self.native_case_budget(profile)?;
        self.case_host_provider(profile)?
            .validate_budgeted_bundle(bundle)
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
        self.submit_eval_with_baseline_resolution(ctx, request, false)
            .await
    }

    /// Scoped campaigns bind the baseline before admission. In formation
    /// None means no comparison arm, never a raced active release.
    pub async fn submit_eval_exact_baseline(
        &self,
        ctx: &KernelContext,
        request: EvalRunRequest,
    ) -> Result<(EvalSubmitReceipt, bool)> {
        self.submit_eval_with_baseline_resolution(ctx, request, true)
            .await
    }

    async fn submit_eval_with_baseline_resolution(
        &self,
        ctx: &KernelContext,
        request: EvalRunRequest,
        exact: bool,
    ) -> Result<(EvalSubmitReceipt, bool)> {
        request.validate()?;
        self.validate_case_host(request.case_host.as_deref(), &request.cases)?;
        validate_cases_eager(&request.cases, ctx.state_dir()).await?;
        let candidate_bundle =
            load_release_for_system(ctx, &request.system, &request.candidate_release).await?;
        if let Some(requirement) = &request.thresholds.candidate_direct_result {
            requirement.validate_bundle(&candidate_bundle, &request.program, false)?;
        }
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
            None if exact => None,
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
                resolved_baseline.clone(),
                request,
                initial_diag,
            )
            .await?;

        if exact && record.baseline_release != resolved_baseline {
            return Err(EvalError::Conflict(
                "existing evaluation baseline does not match exact admission".into(),
            ));
        }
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

        if let Some(existing) = self.store.get_gate(&gate_id).await? {
            if existing.request_digest != req_digest {
                return Err(EvalError::Conflict(
                    "gate_id already exists with a different request".into(),
                ));
            }
            return Ok((GateStatusView::from(&existing), false));
        }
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
            if resolved_baseline.is_some() && resolved_baseline != eval_rec.baseline_release {
                return Err(EvalError::Invalid(
                    "referenced eval baseline_release does not match gate baseline_release".into(),
                ));
            }
            if request.guard_before_activation == Some(true) && eval_rec.request.case_host.is_none()
            {
                return Err(EvalError::Invalid(
                    "pre-activation guards require an independent case Host".into(),
                ));
            }
            self.validate_case_host(eval_rec.request.case_host.as_deref(), &request.guard_cases)?;
            if let Some(requirement) = &eval_rec.request.thresholds.candidate_direct_result {
                requirement.validate_gate(&candidate_bundle, &eval_rec.request, &request)?;
            }
            resolved_baseline = eval_rec.baseline_release.clone();
            (existing_eval_id.clone(), eval_rec.program, None)
        } else if let Some(mut eval_req) = request.eval.clone() {
            if eval_req.eval_id.is_none() {
                eval_req.eval_id = Some(derive_inline_eval_id(&gate_id));
            }
            if eval_req.baseline_release.is_none() {
                eval_req.baseline_release = resolved_baseline.clone();
            }
            eval_req.validate()?;
            self.validate_case_host(eval_req.case_host.as_deref(), &eval_req.cases)?;
            if request.guard_before_activation == Some(true) && eval_req.case_host.is_none() {
                return Err(EvalError::Invalid(
                    "pre-activation guards require an independent case Host".into(),
                ));
            }
            self.validate_case_host(eval_req.case_host.as_deref(), &request.guard_cases)?;
            validate_cases_eager(&eval_req.cases, ctx.state_dir()).await?;
            if let Some(requirement) = &eval_req.thresholds.candidate_direct_result {
                requirement.validate_gate(&candidate_bundle, &eval_req, &request)?;
            }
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
                if resolved_baseline
                    .as_ref()
                    .is_some_and(|gate_base| gate_base != base)
                {
                    return Err(EvalError::Invalid(
                        "inline eval baseline_release does not match gate baseline_release".into(),
                    ));
                }
                resolved_baseline = Some(base.clone());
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

        if active
            .as_ref()
            .is_some_and(|current| resolved_baseline.as_ref() != Some(&current.release))
        {
            return Err(EvalError::Invalid(
                "promotion baseline does not match the active release".into(),
            ));
        }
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
                    if existing_receipt.command.system != gate.system
                        || existing_receipt.command.release != gate.candidate_release
                        || existing_receipt.command.expected_generation != gate.expected_generation
                    {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some("promotion command identity conflict".into()),
                            )
                            .await?;
                        return Ok(true);
                    }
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
                let eval_id = gate
                    .eval_id
                    .as_deref()
                    .ok_or_else(|| EvalError::Invalid("gate missing eval_id".into()))?;
                let evidence =
                    self.store.get_eval_run(eval_id).await?.ok_or_else(|| {
                        EvalError::NotFound(format!("linked eval {eval_id} missing"))
                    })?;
                let diag = diagnosis_for_record(&evidence)?;
                let cases = self
                    .load_promotion_arm(ctx, &evidence, "candidate", &evidence.candidate_release)
                    .await?;
                let passed = cases.values().filter(|result| result.passed).count();
                let count = evidence.request.cases.len();
                let minimum = evidence.request.thresholds.min_pass_rate.unwrap_or(1.0);
                // Uncached paired evals retain both arms. Recheck the
                // actual receipts against the original thresholds before
                // activation, not just the cached compact diagnosis.
                let paired_evidence_matches = if evidence.baseline_release.is_some()
                    && !diag.ab_summary.baseline_cache_hit
                {
                    let baseline = self
                        .load_promotion_arm(
                            ctx,
                            &evidence,
                            "baseline",
                            evidence.baseline_release.as_deref().ok_or_else(|| {
                                EvalError::Conflict("paired promotion baseline missing".into())
                            })?,
                        )
                        .await?;
                    let (checked, _) = evaluate_ab_gate(
                        eval_id.to_owned(),
                        EvalStage::Completed,
                        diag.subject.clone(),
                        &evidence.request.cases,
                        &cases,
                        Some(&baseline),
                        false,
                        &evidence.request.thresholds,
                    )?;
                    checked.verdict == EvalVerdict::Passed
                        && checked.ab_summary.candidate_passed == diag.ab_summary.candidate_passed
                        && checked.ab_summary.baseline_passed == diag.ab_summary.baseline_passed
                        && checked.ab_summary.regressed == diag.ab_summary.regressed
                        && checked.ab_summary.candidate_metrics == diag.ab_summary.candidate_metrics
                        && checked.ab_summary.baseline_metrics == diag.ab_summary.baseline_metrics
                } else {
                    true
                };
                if diag.verdict != EvalVerdict::Passed
                    || !paired_evidence_matches
                    || evidence.system != gate.system
                    || evidence.candidate_release != gate.candidate_release
                    || evidence.baseline_release != gate.baseline_release
                    || diag.subject.baseline_release != gate.baseline_release
                    || cases.len() != count
                    || count == 0
                    || !evidence
                        .request
                        .cases
                        .iter()
                        .all(|case| cases.contains_key(&case.id))
                    || passed != diag.ab_summary.candidate_passed
                    || diag.ab_summary.total_cases != count
                    || (passed as f64) / (count as f64) + f64::EPSILON < minimum
                {
                    self.store.update_gate_state(&gate.gate_id, PromotionGateState::Rejected,
                        Some("promotion requires matching current evaluation evidence (including retained paired arms) and the absolute candidate pass-rate floor".into())).await?;
                    return Ok(true);
                }
                if let Some(requirement) = &evidence.request.thresholds.candidate_direct_result {
                    let bundle =
                        load_release_for_system(ctx, &gate.system, &gate.candidate_release).await?;
                    if let Err(err) =
                        requirement.validate_gate(&bundle, &evidence.request, &gate.request)
                    {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(format!(
                                    "independent direct verifier qualification failed: {err}"
                                )),
                            )
                            .await?;
                        return Ok(true);
                    }
                }
                let active = current_active_release(ctx, &gate.system).await?;
                if active.as_ref().map(|a| a.generation) != gate.expected_generation
                    || active
                        .as_ref()
                        .is_some_and(|a| gate.baseline_release.as_ref() != Some(&a.release))
                {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Superseded,
                            Some("active release or generation changed before promotion".into()),
                        )
                        .await?;
                    return Ok(true);
                }
                let explicit_pre_guard = gate.request.guard_before_activation == Some(true);
                if (active.is_none() || explicit_pre_guard) && !gate.request.guard_cases.is_empty()
                {
                    if gate.guard_diagnosis.is_none() {
                        self.store
                            .update_gate_state(&gate.gate_id, PromotionGateState::GuardCheck, None)
                            .await?;
                        return Ok(true);
                    }
                    if !gate
                        .guard_diagnosis
                        .as_ref()
                        .is_some_and(|d| d.verdict == EvalVerdict::Passed)
                        || ((explicit_pre_guard || evidence.request.case_continuation.is_some())
                            && !self
                                .pre_activation_guard_matches(ctx, &gate, &evidence)
                                .await?)
                    {
                        self.store.update_gate_state(
                            &gate.gate_id, PromotionGateState::Rejected,
                            Some("promotion requires matching committed pre-activation guard evidence".into()),
                        ).await?;
                        return Ok(true);
                    }
                }
                // The independent guard can take time; honor a subsequently
                // committed abort before attempting CAS. A still later abort
                // races the control receipt and is settled by the store.
                if self.is_gate_aborted(&gate.gate_id).await? {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            Some("aborted prior to activation".into()),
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
                let Some(baseline_release) = gate
                    .apply_receipt
                    .as_ref()
                    .and_then(|r| r.previous.as_ref())
                    .map(|a| a.release.clone())
                else {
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

    async fn load_promotion_arm(
        &self,
        ctx: &KernelContext,
        evidence: &EvalRunRecord,
        arm: &str,
        release: &str,
    ) -> Result<BTreeMap<String, CaseExecutionResult>> {
        if evidence.request.case_continuation.is_none() {
            return self.store.load_case_results(&evidence.eval_id, arm).await;
        }
        let profile =
            evidence.request.case_host.as_deref().ok_or_else(|| {
                EvalError::Conflict("strict promotion case provider missing".into())
            })?;
        let bundle = load_release_for_system(ctx, &evidence.system, release).await?;
        let rows = self
            .load_projected_scores(
                ctx,
                &evidence.eval_id,
                arm,
                &bundle,
                &evidence.program,
                &evidence.request.cases,
                Some(profile),
                evidence
                    .request
                    .case_timeout_ms
                    .unwrap_or(DEFAULT_CASE_TIMEOUT_MS),
                true,
            )
            .await?;
        if CaseContinuationBlock::archived(evidence.request.case_continuation, arm, &rows).is_some()
        {
            return Err(EvalError::Conflict(
                "strict promotion case continuation evidence blocked".into(),
            ));
        }
        Ok(rows)
    }

    async fn pre_activation_guard_matches(
        &self,
        ctx: &KernelContext,
        gate: &PromotionGateRecord,
        evidence: &EvalRunRecord,
    ) -> Result<bool> {
        let (Some(profile), Some(diag)) = (
            evidence.request.case_host.as_deref(),
            gate.guard_diagnosis.as_ref(),
        ) else {
            return Ok(false);
        };
        if gate.request.guard_cases.is_empty() {
            return Ok(false);
        }
        self.validate_case_host(Some(profile), &gate.request.guard_cases)?;
        let ceiling = self.case_host_provider(profile)?.native_budget_ceiling();
        let key = format!("guard-{}", gate.gate_id);
        let program = gate
            .request
            .guard_program
            .as_deref()
            .unwrap_or(&evidence.program);
        let subject = EvalSubject {
            system: gate.system.clone(),
            program: program.into(),
            candidate_release: gate.candidate_release.clone(),
            baseline_release: gate.baseline_release.clone(),
            changed_modules: Vec::new(),
        };
        if diag.eval_id != key
            || diag.stage != EvalStage::GuardCheck
            || diag.subject != subject
            || diag.verdict != EvalVerdict::Passed
        {
            return Ok(false);
        }
        let bundle = load_release_for_system(ctx, &gate.system, &gate.candidate_release).await?;
        let rows = self.store.load_case_results(&key, "guard").await?;
        if rows.len() != gate.request.guard_cases.len() {
            return Ok(false);
        }
        for case in &gate.request.guard_cases {
            let Some(row) = rows.get(&case.id) else {
                return Ok(false);
            };
            let request = CaseHostRequest::new(
                profile,
                &key,
                "guard",
                &case.id,
                program,
                &content_digest(case)?,
                &bundle,
                case.timeout_ms.unwrap_or(DEFAULT_CASE_TIMEOUT_MS),
            )?
            .with_workspace(case.workspace.as_ref())?;
            if row.case_id != case.id
                || row.case_evidence.as_ref() != Some(request.evidence())
                || row.run_id != request.evidence().run_id()
                || row.case_effective_release.is_none()
                || row.case_evidence_digest.is_none()
                || row.native_case_budget_ceiling != ceiling
                || row.scoring_version != crate::diagnosis::SCORING_VERSION
            {
                return Ok(false);
            }
            if evidence.request.case_continuation.is_some() {
                let frozen =
                    lookup_locked_score(ctx.state_dir(), request.evidence(), &case.id).await?;
                if frozen.as_ref() != Some(row)
                    || CaseContinuationBlock::assess(
                        evidence.request.case_continuation,
                        "guard",
                        row,
                    )
                    .is_some()
                {
                    return Ok(false);
                }
            }
        }
        let thresholds = gate
            .request
            .guard_thresholds
            .clone()
            .unwrap_or_else(EvalThresholds::guard_default);
        let (checked, _) = evaluate_ab_gate(
            key,
            EvalStage::GuardCheck,
            subject,
            &gate.request.guard_cases,
            &rows,
            None,
            false,
            &thresholds,
        )?;
        Ok(checked.verdict == EvalVerdict::Passed && checked.ab_summary == diag.ab_summary)
    }

    async fn run_guard_check(
        &self,
        ctx: &KernelContext,
        gate: PromotionGateRecord,
        shutdown: &CancellationToken,
    ) -> Result<()> {
        // First activation, or an explicit independent pre-activation guard, runs before apply.
        let pre_activation = gate.promoted_generation.is_none();
        let aborted = if pre_activation {
            PromotionGateState::Aborted
        } else {
            PromotionGateState::RollingBack
        };
        if gate.abort_requested {
            self.store
                .update_gate_state(
                    &gate.gate_id,
                    aborted,
                    gate.abort_reason
                        .or_else(|| Some("aborted during guard_check".into())),
                )
                .await?;
            return Ok(());
        }

        if gate.request.guard_cases.is_empty() {
            if gate.request.guard_before_activation == Some(true) {
                self.store
                    .update_gate_state(
                        &gate.gate_id,
                        if pre_activation {
                            PromotionGateState::Rejected
                        } else {
                            PromotionGateState::RollingBack
                        },
                        Some("pre-activation guard suite missing".into()),
                    )
                    .await?;
                return Ok(());
            }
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
                    .update_gate_state(&gate.gate_id, aborted, Some(reason))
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
        let guard_eval_request = if let Some(eval_id) = &gate.eval_id {
            self.store
                .get_eval_run(eval_id)
                .await?
                .ok_or_else(|| EvalError::Invalid("guard evaluation record missing".into()))?
                .request
        } else {
            return Err(EvalError::Invalid(
                "guard evaluation identity missing".into(),
            ));
        };
        let guard_profile = guard_eval_request.case_host;
        let guard_policy = guard_eval_request.case_continuation;
        if gate.request.guard_before_activation == Some(true) && guard_profile.is_none() {
            return Err(EvalError::Invalid(
                "pre-activation guards require independent case evaluation".into(),
            ));
        }
        self.validate_case_host(guard_profile.as_deref(), &gate.request.guard_cases)?;
        let shared_guard = if guard_profile.is_none() {
            Some(compile_bundle(ctx, bundle.clone()).await?)
        } else {
            None
        };
        let guard_eval_key = format!("guard-{}", gate.gate_id);
        let mut results = self
            .load_projected_scores(
                ctx,
                &guard_eval_key,
                "guard",
                &bundle,
                &program,
                &gate.request.guard_cases,
                guard_profile.as_deref(),
                DEFAULT_CASE_TIMEOUT_MS,
                guard_policy.is_some(),
            )
            .await?;

        if let Some(block) = CaseContinuationBlock::archived(guard_policy, "guard", &results) {
            return self
                .block_guard_case(&gate, &program, &guard_eval_key, pre_activation, block)
                .await;
        }
        for case in &gate.request.guard_cases {
            if self.is_gate_aborted(&gate.gate_id).await? {
                self.store
                    .update_gate_state(
                        &gate.gate_id,
                        aborted,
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
                    &bundle,
                    shared_guard.as_ref(),
                    &program,
                    case,
                    CaseRunOptions {
                        default_timeout_ms: DEFAULT_CASE_TIMEOUT_MS,
                        approval_policy: case.approval_policy.unwrap_or_default(),
                        gate_id: Some(&gate.gate_id),
                        case_host: guard_profile.as_deref(),
                    },
                    shutdown,
                )
                .await
            {
                Ok(LockedCaseEvaluation {
                    result: case_result,
                    ..
                }) => {
                    self.store
                        .save_case_result(&guard_eval_key, "guard", None, &case_result)
                        .await?;
                    if let Some(block) =
                        CaseContinuationBlock::assess(guard_policy, "guard", &case_result)
                    {
                        return self
                            .block_guard_case(
                                &gate,
                                &program,
                                &guard_eval_key,
                                pre_activation,
                                block,
                            )
                            .await;
                    }
                    results.insert(case.id.clone(), case_result);
                }
                Err(EvalError::Cancelled) => {
                    if self.is_gate_aborted(&gate.gate_id).await? {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                aborted,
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
                    aborted,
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
                    if pre_activation {
                        PromotionGateState::Rejected
                    } else {
                        PromotionGateState::RollingBack
                    },
                    &diag,
                    Some("guard_check failed".into()),
                )
                .await?;
        } else if pre_activation {
            self.store
                .record_gate_guard_diagnosis(
                    &gate.gate_id,
                    PromotionGateState::Promoting,
                    &diag,
                    None,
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
                .record_gate_guard_diagnosis(&gate.gate_id, aborted, &diag, Some(reason))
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
        self.validate_case_host(req.case_host.as_deref(), &req.cases)?;
        let candidate_bundle =
            load_release_for_system(ctx, &req.system, &req.candidate_release).await?;
        // None is the recorded single-arm comparison, including across restart.
        let baseline_release = record.baseline_release.clone();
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
                case_continuation_block: None,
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
        let default_approval_policy = req.approval_policy.unwrap_or_default();

        // Stage 2: Baseline arm (cached in `eval_baseline_cache` when enabled).
        let (baseline_results, baseline_cache_hit) = if let (Some(base_rel), Some(base_bundle)) =
            (baseline_release.as_deref(), baseline_bundle.as_ref())
        {
            let suite_digest =
                compute_suite_digest(&req.cases, default_timeout, default_approval_policy)?;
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
                let shared_base = if req.case_host.is_none() {
                    Some(compile_bundle(ctx, base_bundle.clone()).await?)
                } else {
                    None
                };
                let mut results = self
                    .load_projected_scores(
                        ctx,
                        &eval_id,
                        "baseline",
                        base_bundle,
                        &req.program,
                        &req.cases,
                        req.case_host.as_deref(),
                        default_timeout,
                        req.case_continuation.is_some(),
                    )
                    .await?;
                if let Some(block) =
                    CaseContinuationBlock::archived(req.case_continuation, "baseline", &results)
                {
                    return self.block_eval_case(&eval_id, block).await;
                }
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
                            base_bundle,
                            shared_base.as_ref(),
                            &req.program,
                            case,
                            CaseRunOptions {
                                default_timeout_ms: default_timeout,
                                approval_policy: req.effective_approval_policy(case),
                                gate_id,
                                case_host: req.case_host.as_deref(),
                            },
                            shutdown,
                        )
                        .await
                    {
                        Ok(LockedCaseEvaluation { result: res, .. }) => {
                            self.store
                                .save_case_result(&eval_id, "baseline", None, &res)
                                .await?;
                            if let Some(block) = CaseContinuationBlock::assess(
                                req.case_continuation,
                                "baseline",
                                &res,
                            ) {
                                return self.block_eval_case(&eval_id, block).await;
                            }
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
        let shared_candidate = if req.case_host.is_none() {
            Some(compile_bundle(ctx, candidate_bundle.clone()).await?)
        } else {
            None
        };
        let mut candidate_results = self
            .load_projected_scores(
                ctx,
                &eval_id,
                "candidate",
                &candidate_bundle,
                &req.program,
                &req.cases,
                req.case_host.as_deref(),
                default_timeout,
                req.case_continuation.is_some(),
            )
            .await?;
        if let Some(block) =
            CaseContinuationBlock::archived(req.case_continuation, "candidate", &candidate_results)
        {
            return self.block_eval_case(&eval_id, block).await;
        }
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
                    &candidate_bundle,
                    shared_candidate.as_ref(),
                    &req.program,
                    case,
                    CaseRunOptions {
                        default_timeout_ms: default_timeout,
                        approval_policy: req.effective_approval_policy(case),
                        gate_id,
                        case_host: req.case_host.as_deref(),
                    },
                    shutdown,
                )
                .await
            {
                Ok(LockedCaseEvaluation { result: res, .. }) => {
                    let baseline = baseline_results.as_ref().and_then(|map| map.get(&case.id));
                    let class = CaseClassification::from_results(baseline, &res);
                    self.store
                        .save_case_result(&eval_id, "candidate", Some(class), &res)
                        .await?;
                    if let Some(block) =
                        CaseContinuationBlock::assess(req.case_continuation, "candidate", &res)
                    {
                        return self.block_eval_case(&eval_id, block).await;
                    }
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

    #[allow(clippy::too_many_arguments)]
    async fn load_projected_scores(
        &self,
        parent: &KernelContext,
        eval_id: &str,
        arm: &str,
        bundle: &SystemBundle,
        program: &str,
        cases: &[EvalCaseSpec],
        profile: Option<&str>,
        default_timeout: u64,
        require_frozen: bool,
    ) -> Result<BTreeMap<String, CaseExecutionResult>> {
        let Some(profile) = profile else {
            return self.store.load_case_results(eval_id, arm).await;
        };
        let ceiling = self.case_host_provider(profile)?.native_budget_ceiling();
        let rows = self.store.archived_case_results(eval_id, arm).await?;
        for (id, row) in &rows {
            let case = cases.iter().find(|case| case.id == *id).ok_or_else(|| {
                EvalError::Conflict("independent eval archive contains an unbound case".into())
            })?;
            let expected = CaseHostRequest::new(
                profile,
                eval_id,
                arm,
                &case.id,
                program,
                &content_digest(case)?,
                bundle,
                case.timeout_ms.unwrap_or(default_timeout),
            )?
            .with_workspace(case.workspace.as_ref())?;
            if row.case_id != *id
                || row.case_evidence.as_ref() != Some(expected.evidence())
                || row.run_id != expected.evidence().run_id()
                || row.native_case_budget_ceiling != ceiling
                || row.scoring_version != crate::diagnosis::SCORING_VERSION
            {
                return Err(EvalError::Conflict(
                    "independent eval archive identity or scoring version changed".into(),
                ));
            }
            match lookup_locked_score(parent.state_dir(), expected.evidence(), id).await? {
                Some(frozen) if frozen != *row => {
                    return Err(EvalError::Conflict(
                        "independent eval projection differs from frozen score".into(),
                    ));
                }
                None if require_frozen => {
                    return Err(EvalError::Conflict(
                        "strict independent eval projection lacks its original frozen score".into(),
                    ));
                }
                _ => {}
            }
        }
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_case(
        &self,
        parent: &KernelContext,
        eval_id: &str,
        arm: &str,
        bundle: &SystemBundle,
        shared: Option<&CompiledSystem>,
        program: &str,
        case: &EvalCaseSpec,
        options: CaseRunOptions<'_>,
        shutdown: &CancellationToken,
    ) -> Result<LockedCaseEvaluation> {
        if let Some(profile) = options.case_host {
            let provider = self.case_host_provider(profile)?;
            let ceiling = provider.native_budget_ceiling();
            let timeout_ms = case.timeout_ms.unwrap_or(options.default_timeout_ms);
            let request = CaseHostRequest::new(
                profile,
                eval_id,
                arm,
                &case.id,
                program,
                &content_digest(case)?,
                bundle,
                timeout_ms,
            )?
            .with_workspace(case.workspace.as_ref())?
            .with_protected_parent_root(parent.state_dir());
            let expected = request.evidence().clone();
            let parent_root = parent.state_dir().to_path_buf();
            let lock_root = parent_root.clone();
            let lock_evidence = expected.clone();
            let _score_guard = tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::lock_independent_score(
                    &lock_root,
                    &lock_evidence,
                )
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("independent scoring lock task: {e}")))??;
            if let Some(result) = lookup_locked_score(&parent_root, &expected, &case.id).await? {
                if result.native_case_budget_ceiling != ceiling {
                    return Err(EvalError::Conflict(
                        "frozen score native case ceiling changed".into(),
                    ));
                }
                // Standalone replay is historical. A campaign cannot use a
                // stale scoring protocol as new promotion evidence.
                if arm != "standalone"
                    && result.scoring_version != crate::diagnosis::SCORING_VERSION
                {
                    return Err(EvalError::Conflict("retained case uses a different scoring version; choose a new evaluation identity".into()));
                }
                return Ok(LockedCaseEvaluation {
                    result,
                    replayed: true,
                });
            }
            let lookup_root = parent_root.clone();
            let lookup_evidence = expected.clone();
            let prior = tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::lookup(&lookup_root, &lookup_evidence)
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("case admission lookup task: {e}")))??;
            let mut lease = provider
                .open(request.with_expected_admission(prior)?)
                .await?;
            let result = async {
                if lease.evidence() != &expected
                    || lease.context().state_dir() == parent.state_dir()
                    || case.workspace.is_some() != lease.workspace().is_some()
                {
                    return Err(EvalError::Invalid(
                        "case Host provider returned the wrong authority".into(),
                    ));
                }
                let effective = lease.effective_bundle().unwrap_or(bundle);
                let intent = crate::case_host::admission_intent::CaseAdmissionIntent::bound(
                    expected.clone(),
                    effective.digest.clone(),
                    lease.deadline_unix_ms(),
                    lease.workspace(),
                )?;
                let persist_root = parent_root.clone();
                tokio::task::spawn_blocking(move || {
                    crate::case_host::admission_intent::persist(&persist_root, &intent)
                })
                .await
                .map_err(|e| {
                    EvalError::Unavailable(format!("case admission persist task: {e}"))
                })??;
                let compiled = compile_bundle(lease.context(), effective.clone()).await?;
                self.execute_case_on_host(
                    lease.context(),
                    eval_id,
                    arm,
                    &compiled,
                    program,
                    case,
                    options,
                    shutdown,
                    Some((
                        &expected,
                        lease.deadline_unix_ms(),
                        lease.workspace(),
                        parent.state_dir(),
                    )),
                )
                .await
            }
            .await;
            // Join the child worker before observing its workspace or verifier.
            // This is not proof of job closure or reservation settlement.
            let closed = lease.quiesce().await;
            let observation = match (result, closed) {
                (Ok(observation), Ok(())) => observation,
                (Err(error), _) | (_, Err(error)) => return Err(error),
            };
            let root_evidence =
                observation
                    .trace
                    .root_evidence_digest
                    .clone()
                    .ok_or_else(|| {
                        EvalError::Invalid("independent case root evidence missing".into())
                    })?;
            let runtime = lease
                .observe_runtime(root_evidence, observation.execution_record_digest.clone())
                .await?;
            let mut result = self
                .score_observation(parent, case, observation, Some(&lease), shutdown)
                .await?;
            result.case_evidence = Some(expected.clone());
            result.case_runtime_observation = Some(runtime);
            result.native_case_budget_ceiling = ceiling;
            result.case_effective_release =
                Some(lease.effective_bundle().unwrap_or(bundle).digest.clone());
            if let Some(ws) = lease.workspace() {
                result.case_workspace_identity = Some(
                    ws.durable_identity()
                        .ok_or_else(|| {
                            EvalError::Invalid("case workspace receipt identity missing".into())
                        })?
                        .to_owned(),
                );
            }
            if let Some(assertion) = &case.assertions.case_gate {
                let observation = lease.observe_gate(assertion).await?;
                result.business_passed =
                    Some(result.business_passed.unwrap_or(true) && observation.passed);
                if !observation.passed {
                    result.passed = false;
                    result.business_passed = Some(false);
                    if result.failure_class.is_none() {
                        result.failure_class = Some(FailureClass::AssertionFailed);
                    }
                    result
                        .assertion_diffs
                        .push(crate::diagnosis::AssertionDiff {
                            kind: "case_gate".into(),
                            expected: format!(
                                "gate {} accepted with its candidate active",
                                assertion.gate_id
                            ),
                            actual: format!(
                                "state={:?}, active={:?}",
                                observation.state, observation.active_release
                            ),
                        });
                    result.actionable_hints.push(
                        "verify the child gate receipt, not the model's completion text".into(),
                    );
                }
                result.case_gate_observation = Some(observation);
            }
            if !result.passed {
                result
                    .actionable_hints
                    .retain(|hint| !hint.starts_with("inspect run "));
                result.actionable_hints.push(format!(
                    "inspect retained case authority {} run {}",
                    expected.authority, result.run_id
                ));
            }
            let archived = result.clone();
            tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::persist_independent_score(
                    &parent_root,
                    &expected,
                    &archived,
                )
            })
            .await
            .map_err(|e| {
                EvalError::Unavailable(format!("independent score persist task: {e}"))
            })??;
            Ok(LockedCaseEvaluation {
                result,
                replayed: false,
            })
        } else {
            let compiled = shared
                .ok_or_else(|| EvalError::Invalid("shared case Host compilation missing".into()))?;
            let observation = self
                .execute_case_on_host(
                    parent, eval_id, arm, compiled, program, case, options, shutdown, None,
                )
                .await?;
            let result = self
                .score_observation(parent, case, observation, None, shutdown)
                .await?;
            Ok(LockedCaseEvaluation {
                result,
                replayed: false,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_case_on_host(
        &self,
        ctx: &KernelContext,
        eval_id: &str,
        arm: &str,
        compiled: &CompiledSystem,
        program: &str,
        case: &EvalCaseSpec,
        options: CaseRunOptions<'_>,
        shutdown: &CancellationToken,
        independent: Option<(
            &crate::CaseEvidenceLocation,
            u64,
            Option<&PreparedWorkspace>,
            &Path,
        )>,
    ) -> Result<CaseRunObservation> {
        let temporary_workspace = match (&case.workspace, independent) {
            (Some(fixture), None) => {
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
            _ => None,
        };
        let workspace = independent
            .and_then(|(_, _, w, _)| w)
            .or(temporary_workspace.as_ref());
        let ws_path_str = workspace.and_then(|w| w.root().to_str()).map(str::to_owned);

        // Independent providers must bind and import the effective release
        // before admission, not compile a new temporary-path release here.
        let rebound_compiled = match (ws_path_str.as_deref(), independent) {
            (Some(ws_root), None) => rebind_compiled_workspace(ctx, compiled, ws_root).await?,
            _ => None,
        };
        if workspace.is_some() && ws_path_str.is_none() {
            return Err(EvalError::Invalid(
                "case workspace path is not valid UTF-8".into(),
            ));
        }
        let effective_compiled = rebound_compiled.as_ref().unwrap_or(compiled);

        let substituted_input = case
            .input
            .as_ref()
            .map(|v| substitute_workspace_value(v, ws_path_str.as_deref()));
        let substituted_params = case
            .parameters
            .as_ref()
            .map(|v| substitute_workspace_value(v, ws_path_str.as_deref()));

        let (run_id, thread_id) = if let Some((identity, _, _, _)) = independent {
            (identity.run_id(), identity.thread_id())
        } else if workspace.is_some() {
            // Workspace cases are tied to this freshly materialized TempDir; if a
            // prior host crashed mid-case before persisting `eval_case_results`,
            // allocate a fresh attempt run_id instead of reusing a stale run that
            // operated on a deleted TempDir.
            let mut attempt: u32 = 0;
            loop {
                let cand_run = deterministic_case_run_id_attempt(eval_id, arm, &case.id, attempt);
                if ctx
                    .runtime_queries()
                    .managed_run(&cand_run)
                    .await?
                    .is_none()
                {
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

        // Idempotent submit: bind replay to the original effective release,
        // parameters and substituted input, not merely the deterministic ID.
        let request = ManagedRunRequest {
            approval_mode: None,
            run_id: run_id.clone(),
            thread_id,
            system: effective_compiled.bundle.document.name.clone(),
            release: effective_compiled.bundle.digest.clone(),
            program: program.to_owned(),
            input: parse_case_input(substituted_input.as_ref())?,
            parameters: substituted_params,
        };
        let existing = ctx.runtime_queries().managed_run(&run_id).await?;
        if let Some(existing) = &existing
            && independent.is_some()
            && content_digest(&existing.request)? != content_digest(&request)?
        {
            return Err(EvalError::Conflict(
                "retained case run request differs from its authority binding".into(),
            ));
        }
        let _admitted = if existing.is_none() {
            if independent.is_some_and(|(_, deadline, _, _)| deadline <= crate::case_host::now_ms())
            {
                return Err(EvalError::Invalid(
                    "case Host deadline expired before admission".into(),
                ));
            }
            Some(
                ctx.admit_program(effective_compiled.program(program)?)
                    .await?,
            )
        } else {
            None
        };
        if let Some((identity, _, _, parent_root)) = independent {
            let identity = identity.clone();
            let parent_root = parent_root.to_path_buf();
            let request_digest = content_digest(&request)?;
            let already_admitted = existing.is_some();
            tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::fence_dispatch(
                    &parent_root,
                    &identity,
                    &request_digest,
                    already_admitted,
                )
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("case dispatch fence task: {e}")))??;
        }
        if existing.is_none() {
            ctx.supervisor()
                .submit_managed(request, effective_compiled)
                .await?;
        }
        ctx.wake().notify_one();
        drop(_admitted);

        let timeout = Duration::from_millis(
            independent
                .map(|(_, deadline, _, _)| deadline.saturating_sub(crate::case_host::now_ms()))
                .unwrap_or_else(|| case.timeout_ms.unwrap_or(options.default_timeout_ms)),
        );
        let started = Instant::now();
        let wait_outcome = self
            .wait_for_managed_run(
                ctx,
                eval_id,
                &run_id,
                timeout,
                options.approval_policy,
                options.gate_id,
                shutdown,
            )
            .await?;
        let measured_wall_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        let mut trace = extract_run_trace_with_evidence(
            ctx.history(),
            &run_id,
            wait_outcome.execution.as_ref(),
            measured_wall_ms,
            independent.is_some(),
        )
        .await?;

        if let (Some(execution), Some(digest)) = (
            wait_outcome.execution.as_ref(),
            trace.root_evidence_digest.as_deref(),
        ) && !trace.workflow_node_facts.is_empty()
            && execution.status == "completed"
        {
            let children = ctx.history().children(&run_id).await?;
            trace.workflow_handoff_evidence = crate::workflow_handoff::recognize(
                execution,
                &children,
                &trace.workflow_node_facts,
                &trace.model_completed_runs,
                digest,
            );
            if let Some(overlap) = &mut trace.model_overlap_evidence {
                overlap.workflow_fan_in = crate::workflow_handoff::recognize_fan_in(
                    execution,
                    &children,
                    &trace.workflow_node_facts,
                    &trace.model_completed_runs,
                    digest,
                    overlap,
                );
            }
        }
        trace.workflow_node_facts.clear();

        if let Some(contract) = &case.assertions.attached_exchange {
            trace.attached_exchange_errors =
                Some(crate::attached::verify(ctx.history(), &run_id, contract).await?);
        }
        if let Some(contract) = &case.assertions.read_fallback {
            trace.read_fallback_passed =
                Some(crate::read_fallback::verify(ctx.history(), &run_id, contract).await?);
        }
        let timed_out = wait_outcome.timed_out
            || independent.is_some_and(|(_, deadline, _, _)| {
                trace.last_event_ms.is_none_or(|last| last > deadline)
            });
        let execution_record_digest = if independent.is_some() {
            wait_outcome
                .execution
                .as_ref()
                .map(content_digest)
                .transpose()?
        } else {
            None
        };
        Ok(CaseRunObservation {
            execution_record_digest,
            run_id,
            trace,
            timed_out,
            pause_hint: wait_outcome.pause_hint,
            temporary_workspace,
        })
    }

    async fn score_observation(
        &self,
        verifier_ctx: &KernelContext,
        case: &EvalCaseSpec,
        observation: CaseRunObservation,
        independent: Option<&CaseHostLease>,
        shutdown: &CancellationToken,
    ) -> Result<CaseExecutionResult> {
        let CaseRunObservation {
            execution_record_digest: _,
            run_id,
            trace,
            timed_out,
            pause_hint,
            temporary_workspace,
        } = observation;
        let workspace = independent
            .and_then(CaseHostLease::workspace)
            .or(temporary_workspace.as_ref());
        let mut verifier_evidence = None;
        let readonly_tamper = if !timed_out && independent.is_some() {
            if let Some(ws) = workspace {
                let report = ws.check_readonly_integrity_async().await?;
                (!report.tampered_paths.is_empty()).then(|| build_tamper_verifier_outcome(report))
            } else {
                None
            }
        } else {
            None
        };
        let verifier_outcome = if timed_out {
            None
        } else if let Some(tamper) = readonly_tamper {
            Some(tamper)
        } else if let Some(verifier_spec) = &case.verifier {
            let agent_ctx = VerifierAgentContext {
                case_id: case.id.clone(),
                run_id: run_id.clone(),
                status: trace.status.clone(),
                output: trace.output.clone(),
                structured_output: trace.structured_output.clone(),
            };
            let verifier_cancel = shutdown.child_token();
            if let Some(lease) = independent {
                let root_evidence = trace.root_evidence_digest.as_deref().ok_or_else(|| {
                    EvalError::Invalid("retained verifier requires root execution evidence".into())
                })?;
                let (outcome, receipt) = lease
                    .verify_case(
                        verifier_ctx,
                        self.store.scratch_dir(),
                        verifier_spec,
                        &agent_ctx,
                        root_evidence,
                        verifier_cancel,
                    )
                    .await?;
                verifier_evidence = Some(receipt);
                Some(outcome)
            } else {
                match run_sandbox_verifier(
                    verifier_ctx,
                    self.store.scratch_dir(),
                    verifier_spec,
                    workspace,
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
            }
        } else if let Some(ws) = workspace.filter(|_| independent.is_none()) {
            let report = ws.check_readonly_integrity_async().await?;
            if !report.tampered_paths.is_empty() {
                Some(build_tamper_verifier_outcome(report))
            } else {
                None
            }
        } else {
            None
        };

        let mut scored = score_case_execution(case, run_id, trace, verifier_outcome, timed_out);
        scored.case_verifier_evidence = verifier_evidence;
        if independent.is_some()
            && scored
                .verifier
                .as_ref()
                .is_some_and(|outcome| !outcome.tampered_paths.is_empty())
        {
            scored.business_passed = Some(false);
        }
        if timed_out && let (Some(ws), Some(fixture)) = (workspace, case.workspace.as_ref()) {
            let root = ws.root().to_owned();
            let paths = fixture.files.keys().cloned().collect::<Vec<_>>();
            scored.timeout_workspace_files = tokio::task::spawn_blocking(move || {
                crate::verifier::timeout_files::observe(&root, paths)
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("observe timed-out workspace: {e}")))?;
        }
        if !scored.passed
            && let Some(hint) = pause_hint
        {
            scored.actionable_hints.push(hint);
        }
        Ok(scored)
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_for_managed_run(
        &self,
        ctx: &KernelContext,
        eval_id: &str,
        run_id: &str,
        timeout: Duration,
        approval_policy: EvalApprovalPolicy,
        gate_id: Option<&str>,
        shutdown: &CancellationToken,
    ) -> Result<WaitRunOutcome> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut run_watch = ctx.runtime().watch_run(run_id)?;
        let mut ws_watch = ctx.runtime().observe_workspace();
        let mut eval_watch = self.store.observe();
        let host_stop = ctx.stop_token().clone();
        let mut approved_ids: BTreeSet<String> = BTreeSet::new();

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

            let managed = ctx.runtime_queries().managed_run(run_id).await?;
            let execution = ctx.history().execution_record(run_id).await?;
            match managed.as_ref().map(|m| m.status) {
                Some(
                    JobStatus::Closed
                    | JobStatus::Failed
                    | JobStatus::Cancelled
                    | JobStatus::Abandoned,
                ) => {
                    return Ok(WaitRunOutcome {
                        execution,
                        timed_out: false,
                        pause_hint: None,
                    });
                }
                Some(JobStatus::Queued | JobStatus::Running) => {}
                Some(JobStatus::Waiting) => {
                    if let Some(exec) = execution.as_ref()
                        && exec.status != "running"
                        && exec.status != "queued"
                    {
                        if exec.status != "paused" {
                            return Ok(WaitRunOutcome {
                                execution,
                                timed_out: false,
                                pause_hint: None,
                            });
                        }
                        match approval_policy {
                            EvalApprovalPolicy::FailOnPause => {
                                return Ok(WaitRunOutcome {
                                    execution,
                                    timed_out: false,
                                    pause_hint: Some(
                                        "run paused under approval_policy=fail_on_pause".into(),
                                    ),
                                });
                            }
                            EvalApprovalPolicy::AutoApproveEffects => {
                                match try_auto_approve_paused_run(
                                    ctx,
                                    eval_id,
                                    run_id,
                                    exec,
                                    &mut approved_ids,
                                )
                                .await?
                                {
                                    PausedRunDecision::Settle(hint) => {
                                        return Ok(WaitRunOutcome {
                                            execution,
                                            timed_out: false,
                                            pause_hint: hint,
                                        });
                                    }
                                    PausedRunDecision::ContinueWaiting => {}
                                }
                            }
                        }
                    }
                }
                None => {
                    if execution
                        .as_ref()
                        .is_some_and(|e| e.status != "running" && e.status != "queued")
                    {
                        return Ok(WaitRunOutcome {
                            execution,
                            timed_out: false,
                            pause_hint: None,
                        });
                    }
                }
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                cancel_managed_run(ctx, run_id, &format!("eval-timeout-{run_id}")).await?;
                // Cancellation is a durable command. Give the worker time to publish its
                // terminal state before snapshotting metrics and releasing the workspace.
                let drain_until = tokio::time::Instant::now() + Duration::from_secs(5);
                let exec_after = loop {
                    run_watch.borrow_and_update();
                    let record = ctx.history().execution_record(run_id).await?;
                    if record.as_ref().is_none_or(|r| {
                        !matches!(r.status.as_str(), "running" | "queued" | "paused")
                    }) {
                        break record;
                    }
                    tokio::select! {
                        _ = host_stop.cancelled() => return Err(EvalError::Cancelled),
                        _ = shutdown.cancelled() => return Err(EvalError::Cancelled),
                        _ = self.engine_stop.cancelled() => return Err(EvalError::Cancelled),
                        _ = tokio::time::sleep_until(drain_until) => break ctx.history().execution_record(run_id).await?,
                        changed = run_watch.changed() => if changed.is_err() { break record; },
                    }
                };
                return Ok(WaitRunOutcome {
                    execution: exec_after,
                    timed_out: true,
                    pause_hint: None,
                });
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

    async fn block_eval_case(&self, eval_id: &str, block: CaseContinuationBlock) -> Result<()> {
        let rec = self
            .store
            .get_eval_run(eval_id)
            .await?
            .ok_or_else(|| EvalError::NotFound("blocked evaluation disappeared".into()))?;
        let mut diag = diagnosis_for_record(&rec)?;
        if diag.verdict.is_terminal() {
            return Ok(());
        }
        diag.verdict = EvalVerdict::Error;
        diag.stage = EvalStage::Completed;
        diag.primary_failure_class = Some(FailureClass::CaseContinuationBlocked);
        diag.case_continuation_block = Some(block);
        let diag = diag.compact_to_budget()?;
        self.store
            .complete_eval_run(eval_id, &diag, Some("case_continuation_blocked".into()))
            .await
    }

    async fn block_guard_case(
        &self,
        gate: &PromotionGateRecord,
        program: &str,
        guard_eval_key: &str,
        pre_activation: bool,
        block: CaseContinuationBlock,
    ) -> Result<()> {
        let subject = EvalSubject {
            system: gate.system.clone(),
            program: program.into(),
            candidate_release: gate.candidate_release.clone(),
            baseline_release: gate.baseline_release.clone(),
            changed_modules: Vec::new(),
        };
        let mut diag = EvalDiagnosis::pending(
            guard_eval_key.into(),
            EvalStage::GuardCheck,
            subject,
            gate.request.guard_cases.len(),
        );
        diag.verdict = EvalVerdict::Error;
        diag.primary_failure_class = Some(FailureClass::CaseContinuationBlocked);
        diag.case_continuation_block = Some(block);
        let diag = diag.compact_to_budget()?;
        self.store
            .record_gate_guard_diagnosis(
                &gate.gate_id,
                if pre_activation {
                    PromotionGateState::Rejected
                } else {
                    PromotionGateState::RollingBack
                },
                &diag,
                Some("case_continuation_blocked".into()),
            )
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
        | EvalError::IsolationUnavailable(_) => true,
        EvalError::Runtime(err) => {
            !err.transient_storage_failure()
                && !matches!(err, nofy_agent_runtime::Error::Storage(failure)
                if failure.kind == nofy_agent_runtime::StorageFailureKind::CommitUnknown)
                && !matches!(
                    err,
                    nofy_agent_runtime::Error::PolicyEvaluation {
                        safe_to_retry: true,
                        ..
                    }
                )
        }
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
            // A completed business-negative result can be a useful baseline.
            // A technical failure, retained run or unobserved usage cannot.
            // Do not cache a temporarily broken provider as model weakness.
            let no_model_activity = r.model_start_count == Some(0)
                && r.model_usage_event_count == Some(0)
                && r.metrics.total_confirmed_tokens == 0;
            r.status == "completed"
                && (r.usage_evidence_complete || no_model_activity)
                && !r.upstream_fault
                && matches!(
                    r.failure_class,
                    None | Some(
                        FailureClass::AssertionFailed
                            | FailureClass::VerifierFailed
                            | FailureClass::VerifierTamperRejected
                    )
                )
                && r.verifier.as_ref().is_none_or(|verifier| {
                    !verifier.isolation_unavailable
                        && (verifier.exit_code.is_some() || !verifier.tampered_paths.is_empty())
                })
        })
}

async fn cancel_managed_run(ctx: &KernelContext, run_id: &str, command_id: &str) -> Result<()> {
    let Some(record) = ctx.history().execution_record(run_id).await? else {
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
    ctx.runtime().cancel(&address, command_id).await?;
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

async fn lookup_locked_score(
    parent_state: &Path,
    evidence: &crate::CaseEvidenceLocation,
    case_id: &str,
) -> Result<Option<CaseExecutionResult>> {
    let root = parent_state.to_owned();
    let evidence = evidence.clone();
    let case_id = case_id.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::case_host::admission_intent::lookup_independent_score(&root, &evidence, &case_id)
    })
    .await
    .map_err(|e| EvalError::Unavailable(format!("independent score lookup task: {e}")))?
}

struct CaseRunOptions<'a> {
    default_timeout_ms: u64,
    approval_policy: EvalApprovalPolicy,
    gate_id: Option<&'a str>,
    case_host: Option<&'a str>,
}

struct CaseRunObservation {
    execution_record_digest: Option<String>,
    run_id: String,
    trace: ExtractedTrace,
    timed_out: bool,
    pause_hint: Option<String>,
    temporary_workspace: Option<PreparedWorkspace>,
}

struct WaitRunOutcome {
    execution: Option<ExecutionRecord>,
    timed_out: bool,
    pause_hint: Option<String>,
}

enum PausedRunDecision {
    Settle(Option<String>),
    ContinueWaiting,
}

fn extract_leaf_approval_request(reason: &Value) -> Option<ApprovalRequest> {
    let mut cursor = reason;
    for _ in 0..32 {
        match cursor.get("kind").and_then(Value::as_str)? {
            "approval" => {
                let req_val = cursor.get("request")?;
                return serde_json::from_value::<ApprovalRequest>(req_val.clone()).ok();
            }
            "child_paused" | "hook_workflow_paused" => {
                cursor = cursor.get("reason")?;
            }
            _ => return None,
        }
    }
    None
}

fn approval_requests_match(a: &ApprovalRequest, b: &ApprovalRequest) -> bool {
    a.run_id == b.run_id
        && a.thread_id == b.thread_id
        && a.step == b.step
        && a.policy_id == b.policy_id
        && a.call == b.call
}

async fn try_auto_approve_paused_run(
    ctx: &KernelContext,
    eval_id: &str,
    run_id: &str,
    execution: &ExecutionRecord,
    approved_ids: &mut BTreeSet<String>,
) -> Result<PausedRunDecision> {
    let Some(RunOutcome::Paused { reason, .. }) = execution.outcome.as_ref() else {
        return Ok(PausedRunDecision::Settle(None));
    };

    // Inspect the canonical recovery view (including `human_gates`) BEFORE taking any action.
    let recovery = ctx.inspect_run(run_id, RunInspectView::Recovery).await?;
    let has_human_gates = recovery
        .get("human_gates")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    if has_human_gates {
        return Ok(PausedRunDecision::Settle(Some(
            "run paused on human input gate (hum_*); human gates are never auto-approved".into(),
        )));
    }

    let Some(leaf_request) = extract_leaf_approval_request(reason) else {
        return Ok(PausedRunDecision::Settle(Some(
            "run paused on non-approval gate; only apr_* effect approvals are auto-approved".into(),
        )));
    };

    let children = ctx.history().children(run_id).await?;
    let Some(recovery_mode) =
        approval_recovery::recognize(&recovery, execution, &children, &leaf_request, reason)
    else {
        return Ok(PausedRunDecision::Settle(Some(
            "run paused awaiting model retry or reconciliation; not auto-approved".into(),
        )));
    };
    let mut owned_run_ids: BTreeSet<String> = BTreeSet::from([run_id.to_owned()]);
    for child in &children {
        if child.root_run_id == run_id {
            owned_run_ids.insert(child.run_id.clone());
        }
    }
    if !owned_run_ids.contains(&leaf_request.run_id) {
        return Ok(PausedRunDecision::Settle(Some(
            "paused approval target is outside this eval-owned run tree".into(),
        )));
    }

    let mut pending_apr_ids = Vec::new();
    if let Some(items) = recovery.get("approvals").and_then(Value::as_array) {
        for item in items {
            let Some(apr_id) = item.get("approval_id").and_then(Value::as_str) else {
                return Ok(PausedRunDecision::Settle(Some(
                    "malformed pending approval entry in recovery view".into(),
                )));
            };
            let Some(target_run) = item.get("run_id").and_then(Value::as_str) else {
                return Ok(PausedRunDecision::Settle(Some(
                    "malformed pending approval run_id in recovery view".into(),
                )));
            };
            if !apr_id.starts_with("apr_") || !owned_run_ids.contains(target_run) {
                return Ok(PausedRunDecision::Settle(Some(
                    "pending approval entry is not an owned apr_* effect approval".into(),
                )));
            }
            if recovery_mode == approval_recovery::ApprovalRecovery::DirectWorkflow
                && !serde_json::from_value::<ApprovalRequest>(item.clone())
                    .is_ok_and(|pending| approval_requests_match(&pending, &leaf_request))
            {
                return Ok(PausedRunDecision::Settle(Some(
                    "workflow approval continuation contains an unrelated approval".into(),
                )));
            }
            pending_apr_ids.push(apr_id.to_owned());
        }
    }

    if !pending_apr_ids.is_empty() {
        // Count persisted decisions across the run tree so restart recovery cannot
        // exceed the per-case `MAX_AUTO_APPROVAL_STEPS` bound.
        let mut recorded_allowed = 0usize;
        for owned in &owned_run_ids {
            for (_, decision, _, _) in ctx.runtime_queries().recorded_approvals(owned).await? {
                if decision == Some(true) {
                    recorded_allowed = recorded_allowed.saturating_add(1);
                }
            }
        }
        let mut total_approved = approved_ids.len().max(recorded_allowed);

        for apr_id in pending_apr_ids {
            if !approved_ids.contains(&apr_id) {
                if total_approved >= MAX_AUTO_APPROVAL_STEPS {
                    return Ok(PausedRunDecision::Settle(Some(format!(
                        "auto-approval limit reached ({MAX_AUTO_APPROVAL_STEPS} steps) for run `{run_id}`"
                    ))));
                }
                let idempotency_key =
                    format!("eval-apr-{}", short_sha256(&[eval_id, run_id, &apr_id]));
                let control_input = RunControlInput {
                    run_id: run_id.to_owned(),
                    action: RunControlAction::Approve,
                    work_id: None,
                    approval_id: Some(apr_id.clone()),
                    allow: Some(true),
                    continue_run: Some(true),
                    scope: Some(ApprovalScopeDto::Once),
                    gate_id: None,
                    ticket_id: None,
                    value: None,
                    reconcile_kind: None,
                    receipt: None,
                    limits: None,
                    profile_identity: None,
                    reason: None,
                    acknowledge_unresolved: None,
                    expected_revision: None,
                    idempotency_key: Some(idempotency_key),
                };
                match ctx.control_run_in_process(control_input, None).await {
                    Ok(_) => {
                        approved_ids.insert(apr_id);
                        total_approved = total_approved.saturating_add(1);
                    }
                    Err(err) => {
                        if ctx
                            .runtime_queries()
                            .managed_run(run_id)
                            .await?
                            .is_some_and(|m| m.status != JobStatus::Waiting)
                        {
                            return Ok(PausedRunDecision::ContinueWaiting);
                        }
                        return Ok(PausedRunDecision::Settle(Some(format!(
                            "auto-approval control action failed: {err}"
                        ))));
                    }
                }
            }
        }
        ctx.wake().notify_one();
        return Ok(PausedRunDecision::ContinueWaiting);
    }

    // No pending approvals remain: check whether the pause's leaf approval was already
    // granted with continuation so we keep waiting while the worker claims and resumes it.
    let recorded = ctx
        .runtime_queries()
        .recorded_approvals(&leaf_request.run_id)
        .await?;
    let continuation_in_flight = recorded.iter().any(|(req, decision, _, continue_root)| {
        *decision == Some(true)
            && continue_root.as_deref() == Some(run_id)
            && approval_requests_match(req, &leaf_request)
    });
    if continuation_in_flight {
        ctx.wake().notify_one();
        return Ok(PausedRunDecision::ContinueWaiting);
    }

    Ok(PausedRunDecision::Settle(None))
}

async fn rebind_compiled_workspace(
    ctx: &KernelContext,
    compiled: &CompiledSystem,
    ws_root: &str,
) -> Result<Option<CompiledSystem>> {
    let mut rebound_doc = compiled.bundle.document.clone();
    if !rebind_document_workspace(&mut rebound_doc, ws_root)? {
        return Ok(None);
    }
    let registry = ctx.registry().clone();
    let rebound = tokio::task::spawn_blocking(move || {
        nofy_agent_runtime::system::compile_system(rebound_doc, &registry)
    })
    .await
    .map_err(|e| EvalError::Unavailable(format!("rebind workspace compile task failed: {e}")))?
    .map_err(EvalError::Runtime)?;
    Ok(Some(rebound))
}

pub fn rebind_document_workspace(document: &mut SystemDocument, ws_root: &str) -> Result<bool> {
    let mut count = 0usize;
    let mut changed = false;
    for module in &mut document.modules {
        if rebind_module_workspace(module, ws_root, 0, &mut count)? {
            changed = true;
        }
    }
    for program in document.programs.values_mut() {
        if let ProgramDefinition::Workflow { document, .. } = program {
            for module in &mut document.modules {
                if rebind_module_workspace(module, ws_root, 0, &mut count)? {
                    changed = true;
                }
            }
        }
    }
    Ok(changed)
}

fn rebind_module_workspace(
    module: &mut ModuleDefinition,
    ws_root: &str,
    depth: usize,
    count: &mut usize,
) -> Result<bool> {
    *count = count.saturating_add(1);
    if *count > 4096 {
        return Err(EvalError::Invalid(
            "system exceeds 4096 modules during workspace rebinding".into(),
        ));
    }
    let mut changed = false;
    match module.factory.as_str() {
        "resource.directory" => {
            if let Some(obj) = module.config.as_object_mut() {
                obj.insert("path".into(), Value::String(ws_root.to_owned()));
                changed = true;
            }
        }
        "binding.cwd" | "resource.scope_program" => {
            if let Some(obj) = module.config.as_object_mut() {
                obj.insert("cwd".into(), Value::String(ws_root.to_owned()));
                changed = true;
            }
        }
        "resource.workflow" => {
            if depth >= 16 {
                return Err(EvalError::Invalid(
                    "nested workflow resources exceed 16 during workspace rebinding".into(),
                ));
            }
            if let Some(modules) = module
                .config
                .get_mut("document")
                .and_then(Value::as_object_mut)
                .and_then(|doc| doc.get_mut("modules"))
                .and_then(Value::as_array_mut)
            {
                for raw in modules {
                    let mut child: ModuleDefinition =
                        serde_json::from_value(raw.clone()).map_err(|e| {
                            EvalError::Invalid(format!("invalid nested workflow module: {e}"))
                        })?;
                    if rebind_module_workspace(&mut child, ws_root, depth.saturating_add(1), count)?
                    {
                        *raw = serde_json::to_value(child).map_err(|e| {
                            EvalError::Unavailable(format!(
                                "serialize rebound nested workflow module: {e}"
                            ))
                        })?;
                        changed = true;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(changed)
}

pub fn compute_suite_digest(
    cases: &[EvalCaseSpec],
    default_timeout_ms: u64,
    default_approval_policy: EvalApprovalPolicy,
) -> Result<String> {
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
                "effective_approval_policy": c.approval_policy.unwrap_or(default_approval_policy),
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
        "nofy.eval.baseline_cache/v3",
        &crate::diagnosis::SCORING_VERSION.to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_cache_rejects_unconfirmed_or_technical_results() {
        let case = EvalCaseSpec {
            id: "case".into(),
            tags: vec![],
            input: None,
            parameters: None,
            workspace: None,
            assertions: Default::default(),
            verifier: None,
            timeout_ms: None,
            approval_policy: None,
        };
        let score = |status: &str, usage: bool| {
            score_case_execution(
                &case,
                "run".into(),
                ExtractedTrace {
                    status: status.into(),
                    usage_evidence_complete: usage,
                    model_start_count: Some(1),
                    model_usage_event_count: Some(1),
                    ..Default::default()
                },
                None,
                false,
            )
        };
        let cacheable = |result: CaseExecutionResult| {
            baseline_results_cacheable(&BTreeMap::from([("case".into(), result)]))
        };
        assert!(!cacheable(score("failed", false)), "technical failure");
        assert!(!cacheable(score("paused", false)), "unsettled run");
        assert!(!cacheable(score("completed", false)), "unqualified usage");
        assert!(cacheable(score("completed", true)), "confirmed completion");
        let mut business = score("completed", true);
        business.passed = false;
        business.business_passed = Some(false);
        business.failure_class = Some(FailureClass::AssertionFailed);
        assert!(
            cacheable(business),
            "verified business failure is useful evidence"
        );
        let mut no_model = score("completed", false);
        no_model.model_start_count = Some(0);
        no_model.model_usage_event_count = Some(0);
        assert!(
            cacheable(no_model),
            "pure tool workflow without model activity"
        );
    }

    #[test]
    fn rebind_document_workspace_updates_directory_cwd_scope_and_nested_workflows() {
        let mut doc: SystemDocument = serde_json::from_value(json!({
            "schema_version": 1,
            "name": "omni-test",
            "modules": [
                {
                    "reference": { "id": "files.project-read", "version": "1" },
                    "factory": "resource.directory",
                    "config": { "path": "/orig/ws", "access": "read_only" }
                },
                {
                    "reference": { "id": "files.project-write", "version": "1" },
                    "factory": "resource.directory",
                    "config": { "path": "/orig/ws", "access": "read_write" }
                },
                {
                    "reference": { "id": "command.project-execute", "version": "1" },
                    "factory": "resource.directory",
                    "config": { "path": "/orig/ws", "access": "read_write_execute" }
                },
                {
                    "reference": { "id": "files.cwd", "version": "1" },
                    "factory": "binding.cwd",
                    "config": { "cwd": "/orig/ws" }
                },
                {
                    "reference": { "id": "scope", "version": "1" },
                    "factory": "resource.scope_program",
                    "config": {
                        "source": { "kind": "artifact", "entries": ["scope.rhai"] },
                        "cwd": "/orig/ws"
                    }
                },
                {
                    "reference": { "id": "nested-wf", "version": "1" },
                    "factory": "resource.workflow",
                    "config": {
                        "document": {
                            "modules": [
                                {
                                    "reference": { "id": "inner-dir", "version": "1" },
                                    "factory": "resource.directory",
                                    "config": { "path": "/orig/inner", "access": "read_only" }
                                }
                            ]
                        }
                    }
                },
                {
                    "reference": { "id": "prompt", "version": "1" },
                    "factory": "prompt.static",
                    "config": { "text": "unchanged" }
                }
            ],
            "programs": {}
        }))
        .unwrap();

        let changed = rebind_document_workspace(&mut doc, "/tmp/case-ws-123").unwrap();
        assert!(changed);
        assert_eq!(doc.modules[0].config["path"], "/tmp/case-ws-123");
        assert_eq!(doc.modules[0].config["access"], "read_only");
        assert_eq!(doc.modules[1].config["path"], "/tmp/case-ws-123");
        assert_eq!(doc.modules[1].config["access"], "read_write");
        assert_eq!(doc.modules[2].config["path"], "/tmp/case-ws-123");
        assert_eq!(doc.modules[2].config["access"], "read_write_execute");
        assert_eq!(doc.modules[3].config["cwd"], "/tmp/case-ws-123");
        assert_eq!(doc.modules[4].config["cwd"], "/tmp/case-ws-123");
        assert_eq!(
            doc.modules[5].config["document"]["modules"][0]["config"]["path"],
            "/tmp/case-ws-123"
        );
        assert_eq!(
            doc.modules[5].config["document"]["modules"][0]["config"]["access"],
            "read_only"
        );
        assert_eq!(doc.modules[6].config["text"], "unchanged");

        // System with no directory/cwd modules returns false (no recompile needed).
        let mut plain: SystemDocument = serde_json::from_value(json!({
            "schema_version": 1,
            "name": "plain",
            "modules": [
                {
                    "reference": { "id": "prompt", "version": "1" },
                    "factory": "prompt.static",
                    "config": { "text": "hi" }
                }
            ],
            "programs": {}
        }))
        .unwrap();
        assert!(!rebind_document_workspace(&mut plain, "/tmp/case-ws-123").unwrap());
    }

    #[test]
    fn compute_suite_digest_distinguishes_approval_policies() {
        let cases = vec![EvalCaseSpec {
            id: "c1".into(),
            tags: vec![],
            input: Some(json!("hi")),
            parameters: None,
            workspace: None,
            assertions: Default::default(),
            verifier: None,
            timeout_ms: None,
            approval_policy: None,
        }];
        let d_auto =
            compute_suite_digest(&cases, 60_000, EvalApprovalPolicy::AutoApproveEffects).unwrap();
        let d_fail = compute_suite_digest(&cases, 60_000, EvalApprovalPolicy::FailOnPause).unwrap();
        assert_ne!(d_auto, d_fail);
    }

    #[test]
    fn extract_leaf_approval_request_unwraps_nested_child_and_rejects_non_approval() {
        let approval_reason = json!({
            "kind": "child_paused",
            "run_id": "child-1",
            "reason": {
                "kind": "approval",
                "request": {
                    "run_id": "child-1",
                    "thread_id": "thread-child-1",
                    "step": 2,
                    "call": { "id": "call-1", "name": "edit_file", "arguments": {} },
                    "policy_id": "effect-approval@1"
                }
            }
        });
        let req = extract_leaf_approval_request(&approval_reason).unwrap();
        assert_eq!(req.run_id, "child-1");
        assert_eq!(req.call.name, "edit_file");

        let human_reason = json!({
            "kind": "child_paused",
            "run_id": "wf-human-1",
            "reason": { "kind": "human", "question": "Proceed?" }
        });
        assert!(extract_leaf_approval_request(&human_reason).is_none());

        let uncertain_reason = json!({ "kind": "uncertain_tool" });
        assert!(extract_leaf_approval_request(&uncertain_reason).is_none());
    }
}
