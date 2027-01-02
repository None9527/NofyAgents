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
mod case_exec;
mod gate;
mod guard;
mod helpers;
mod runner;
mod submit;
#[cfg(test)]
mod tests;

use case_exec::{CaseRunOptions, PausedRunDecision};
#[cfg(test)]
use helpers::approval_requests_match;
use helpers::{
    baseline_results_cacheable, cancel_managed_run, compile_bundle, current_active_release,
    derive_inline_eval_id, deterministic_case_run_id_attempt, deterministic_case_thread_id_attempt,
    diagnosis_for_record, is_permanent_task_error, load_release_for_system, lookup_locked_score,
    rebind_compiled_workspace, substitute_workspace_value, try_auto_approve_paused_run,
    validate_cases_eager,
};
pub use helpers::{
    compute_baseline_cache_key, compute_fixture_digest, compute_model_identity,
    compute_suite_digest, document_uses_resources, rebind_document_workspace,
};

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
}
