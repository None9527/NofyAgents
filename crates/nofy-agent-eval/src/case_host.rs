//! Trusted per-case Host boundary. The Eval engine owns scoring, not the
//! implementation or configuration of the isolated execution authority.
use crate::{
    EvalError, EvalStore, Result,
    spec::{CaseGateAssertion, PromotionGateState, SandboxVerifierSpec, WorkspaceFixture},
    verifier::{PreparedWorkspace, VerifierAgentContext, retained_verifier},
};
use nofy_agent_host::{KernelHost, extension::KernelContext};
use nofy_agent_runtime::system::{SystemBundle, content_digest};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
pub mod admission_intent;
pub mod finalization;
mod runtime_observation;
pub use runtime_observation::{
    CaseJobObservationState, CaseRuntimeObservation, NativeBudgetObservation,
    NativeBudgetReservation, RecoveryObservation,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseEvidenceLocation {
    pub profile: String,
    pub authority: String,
    pub release: String,
}

impl CaseEvidenceLocation {
    pub fn run_id(&self) -> String {
        format!("case-run-{}", self.authority)
    }
    pub fn thread_id(&self) -> String {
        format!("case-thread-{}", self.authority)
    }
}

/// Identity of one durable trial on an independent authority. No parent Host
/// handle or withheld assertion content is passed to the provider.
#[derive(Clone)]
pub struct CaseHostRequest {
    evidence: CaseEvidenceLocation,
    bundle: SystemBundle,
    timeout_ms: u64,
    workspace: Option<WorkspaceFixture>,
    protected_parent_root: Option<std::path::PathBuf>,
    expected_admission: Option<admission_intent::CaseAdmissionIntent>,
}
impl CaseHostRequest {
    pub fn evidence(&self) -> &CaseEvidenceLocation {
        &self.evidence
    }
    pub fn bundle(&self) -> &SystemBundle {
        &self.bundle
    }
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }
    pub fn workspace(&self) -> Option<&WorkspaceFixture> {
        self.workspace.as_ref()
    }

    /// Bind the fixture to the authority identity, independently of the
    /// caller-supplied case digest. Non-workspace authority identities remain
    /// stable for existing runs.
    pub fn with_workspace(mut self, fixture: Option<&WorkspaceFixture>) -> Result<Self> {
        if self.workspace.is_some() {
            return Err(EvalError::Invalid("case workspace already bound".into()));
        }
        if let Some(fixture) = fixture {
            fixture.validate()?;
            self.evidence.authority = content_digest(&(
                "nofy-case-host-workspace/v1",
                &self.evidence.authority,
                content_digest(fixture)?,
            ))?;
            self.workspace = Some(fixture.clone());
        }
        Ok(self)
    }

    /// Execution providers may protect the live Host path against explicit
    /// local runtime mount grants; this is never an inherited mount.
    pub fn with_protected_parent_root(mut self, root: &std::path::Path) -> Self {
        self.protected_parent_root = Some(root.to_owned());
        self
    }
    pub fn protected_parent_root(&self) -> Option<&std::path::Path> {
        self.protected_parent_root.as_deref()
    }

    pub fn with_expected_admission(
        mut self,
        expected: Option<admission_intent::CaseAdmissionIntent>,
    ) -> Result<Self> {
        if expected
            .as_ref()
            .is_some_and(|intent| intent.evidence != self.evidence)
        {
            return Err(EvalError::Conflict(
                "case admission identity mismatch".into(),
            ));
        }
        self.expected_admission = expected;
        Ok(self)
    }
    pub fn expected_admission(&self) -> Option<&admission_intent::CaseAdmissionIntent> {
        self.expected_admission.as_ref()
    }

    pub fn into_bundle(self) -> SystemBundle {
        self.bundle
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        profile: &str,
        eval: &str,
        arm: &str,
        case: &str,
        program: &str,
        case_digest: &str,
        bundle: &SystemBundle,
        timeout_ms: u64,
    ) -> Result<Self> {
        let authority = content_digest(&(
            "nofy-case-host/v1",
            profile,
            eval,
            arm,
            case,
            program,
            case_digest,
            &bundle.digest,
            timeout_ms,
        ))?;
        Ok(Self {
            evidence: CaseEvidenceLocation {
                profile: profile.into(),
                authority,
                release: bundle.digest.clone(),
            },
            bundle: bundle.clone(),
            timeout_ms,
            workspace: None,
            protected_parent_root: None,
            expected_admission: None,
        })
    }
}

/// A trusted independent provider's upper bound on native model requests and
/// native admitted token reservations per case authority. This is not an
/// external provider invoice or a sum of independently scoped ledgers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCaseBudgetCeiling {
    pub max_model_calls: u64,
    pub max_total_tokens: u64,
}
impl NativeCaseBudgetCeiling {
    pub fn validate(self) -> Result<()> {
        if self.max_model_calls == 0 || self.max_total_tokens == 0 {
            return Err(EvalError::Invalid(
                "native case budget ceiling requires positive limits".into(),
            ));
        }
        Ok(())
    }

    pub fn covers(self, other: Self) -> bool {
        self.max_model_calls >= other.max_model_calls
            && self.max_total_tokens >= other.max_total_tokens
    }
}

#[async_trait::async_trait]
pub trait CaseHostProvider: Send + Sync {
    /// Validate the immutable operator-selected environment identity. Missing
    /// configuration must never fall back to the live Host.
    fn validate_profile(&self, profile: &str) -> Result<()>;
    async fn open(&self, request: CaseHostRequest) -> Result<CaseHostLease>;
    /// Trusted capability claim, bound to the provider's immutable profile.
    /// A bounded campaign must not silently fall back to an unbounded Host.
    fn native_budget_ceiling(&self) -> Option<NativeCaseBudgetCeiling> {
        None
    }
    /// Read-only preflight of a locked release; open must revalidate it.
    fn validate_budgeted_bundle(&self, _bundle: &SystemBundle) -> Result<()> {
        Err(EvalError::Invalid(
            "independent case provider does not support native budget bounds".into(),
        ))
    }
    /// Optional trusted-only retained administration. Never substitute open(),
    /// a full child worker, or a model-driven control action.
    async fn abandon_retained(
        &self,
        _request: finalization::RetainedCaseAbandonment,
    ) -> Result<nofy_agent_runtime::runtime_contract::Abandonment> {
        Err(EvalError::Unavailable(
            "retained administration is not supported by this case provider".into(),
        ))
    }
}

/// Read-only projection of the independent authority, not model-provided prose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseGateObservation {
    pub gate_id: String,
    pub system: String,
    pub passed: bool,
    pub state: Option<PromotionGateState>,
    pub candidate_release: Option<String>,
    pub active_release: Option<String>,
    pub eval_verdict: Option<String>,
    pub gate_record_digest: Option<String>,
}

/// Owns a separately built Host, its worker, and the retained evidence source.
/// The provider persists its state before starting the worker.
pub struct CaseHostLease {
    ctx: KernelContext,
    evidence: CaseEvidenceLocation,
    deadline_unix_ms: u64,
    eval_store: EvalStore,
    workspace: Option<PreparedWorkspace>,
    effective_bundle: Option<SystemBundle>,
    stop: CancellationToken,
    worker: Option<JoinHandle<nofy_agent_host::Result<()>>>,
    _authority_guard: Arc<dyn Send + Sync>,
}
impl CaseHostLease {
    pub fn start(
        host: KernelHost,
        evidence: CaseEvidenceLocation,
        deadline_unix_ms: u64,
        eval_store: EvalStore,
        authority_guard: Box<dyn Send + Sync + 'static>,
        workspace: Option<PreparedWorkspace>,
    ) -> Result<Self> {
        Self::start_bound(
            host,
            evidence,
            deadline_unix_ms,
            eval_store,
            authority_guard,
            workspace,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_bound(
        host: KernelHost,
        evidence: CaseEvidenceLocation,
        deadline_unix_ms: u64,
        eval_store: EvalStore,
        authority_guard: Box<dyn Send + Sync + 'static>,
        workspace: Option<PreparedWorkspace>,
        effective_bundle: Option<SystemBundle>,
    ) -> Result<Self> {
        if let Some(bundle) = &effective_bundle {
            bundle.validate()?;
            if workspace.is_none() {
                return Err(EvalError::Invalid(
                    "bound case requires retained workspace".into(),
                ));
            }
        }
        let ctx = host.context();
        if eval_store.db_path() != Some(ctx.state_dir().join("eval").join("eval.sqlite").as_path())
        {
            return Err(EvalError::Invalid(
                "case Host Eval store does not belong to the independent authority".into(),
            ));
        }
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        let authority_guard: Arc<dyn Send + Sync> = Arc::from(authority_guard);
        let worker_guard = authority_guard.clone();
        let worker = tokio::spawn(async move {
            let _authority_guard = worker_guard;
            host.run_worker(worker_stop, 2).await
        });
        Ok(Self {
            ctx,
            evidence,
            deadline_unix_ms,
            eval_store,
            workspace,
            effective_bundle,
            stop,
            worker: Some(worker),
            _authority_guard: authority_guard,
        })
    }
    pub fn effective_bundle(&self) -> Option<&SystemBundle> {
        self.effective_bundle.as_ref()
    }

    /// Independent verifier runs under the parent's trusted sandbox service,
    /// never under the candidate's SDK/credential authority. The case guard
    /// stays held across both dispatch and publication of its receipt.
    pub async fn verify_case(
        &self,
        verifier_ctx: &KernelContext,
        scratch: &std::path::Path,
        spec: &SandboxVerifierSpec,
        agent: &VerifierAgentContext,
        root_evidence: &str,
        cancel: CancellationToken,
    ) -> Result<(crate::VerifierOutcome, String)> {
        if self.worker.is_some()
            || verifier_ctx.state_dir() == self.ctx.state_dir()
            || agent.run_id != self.evidence.run_id()
        {
            return Err(EvalError::Invalid(
                "retained verifier authority is not quiesced or does not match".into(),
            ));
        }
        let receipt_dir = self.ctx.state_dir().join("eval").join("retained-verifier");
        retained_verifier::execute(
            verifier_ctx,
            scratch,
            &receipt_dir,
            spec,
            self.workspace(),
            agent,
            root_evidence,
            cancel,
        )
        .await
    }

    /// The score and this post-worker native observation are separate facts.
    pub(crate) async fn observe_runtime(
        &self,
        root_evidence: String,
        execution_record: Option<String>,
    ) -> Result<CaseRuntimeObservation> {
        if self.worker.is_some() {
            return Err(EvalError::Invalid(
                "case runtime observation requires a joined worker".into(),
            ));
        }
        Ok(runtime_observation::observe(
            self.ctx.runtime_queries(),
            &self.evidence,
            root_evidence,
            execution_record,
        )
        .await)
    }

    pub async fn observe_gate(&self, assertion: &CaseGateAssertion) -> Result<CaseGateObservation> {
        if self.worker.is_some() {
            return Err(EvalError::Invalid(
                "case gate observation requires a quiesced authority".into(),
            ));
        }
        let gate = self.eval_store.get_gate(&assertion.gate_id).await?;
        let active = self
            .ctx
            .control()
            .inspect()
            .await?
            .and_then(|catalog| catalog.data.active.get(&assertion.system).cloned());
        let mut observation = CaseGateObservation {
            gate_id: assertion.gate_id.clone(),
            system: assertion.system.clone(),
            passed: false,
            state: gate.as_ref().map(|g| g.state),
            candidate_release: gate.as_ref().map(|g| g.candidate_release.clone()),
            active_release: active.map(|a| a.release),
            eval_verdict: None,
            gate_record_digest: gate.as_ref().map(content_digest).transpose()?,
        };
        if let Some(gate) = gate {
            if let Some(eval_id) = &gate.eval_id {
                observation.eval_verdict =
                    self.eval_store.get_eval_run(eval_id).await?.and_then(|r| {
                        if r.system == gate.system && r.candidate_release == gate.candidate_release
                        {
                            r.verdict
                        } else {
                            None
                        }
                    });
            }
            observation.passed = gate.system == assertion.system
                && gate.state == PromotionGateState::Accepted
                && observation.eval_verdict.as_deref() == Some("passed")
                && gate
                    .apply_receipt
                    .as_ref()
                    .is_some_and(|r| r.active.release == gate.candidate_release)
                && observation.active_release.as_deref() == Some(gate.candidate_release.as_str());
        }
        Ok(observation)
    }
    pub fn context(&self) -> &KernelContext {
        &self.ctx
    }
    pub fn evidence(&self) -> &CaseEvidenceLocation {
        &self.evidence
    }
    pub fn workspace(&self) -> Option<&PreparedWorkspace> {
        self.workspace.as_ref()
    }
    pub fn deadline_unix_ms(&self) -> u64 {
        self.deadline_unix_ms
    }
    pub fn remaining_ms(&self) -> u64 {
        self.deadline_unix_ms.saturating_sub(now_ms())
    }
    pub async fn close(mut self) -> Result<()> {
        self.quiesce().await
    }
    pub async fn quiesce(&mut self) -> Result<()> {
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            worker
                .await
                .map_err(|e| EvalError::Unavailable(format!("case Host worker join: {e}")))??;
        }
        Ok(())
    }
}
impl Drop for CaseHostLease {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}
