//! Layer 4 declarative evaluation, Baseline A/B comparison, sandbox verification,
//! and promotion/auto-rollback gate engine.
//!
//! Attaches cleanly to `nofy-agent-host` exclusively through [`HostExtension`]
//! (`EvalGateExtension`) with independent SQLite persistence (`<state_dir>/eval/eval.sqlite`)
//! managed via `nofy-sqlite-journal` and `ExtensionLifecycle::managed_sqlite_files`.

mod attached;
pub mod budget_stop_evidence;
pub mod case_host;
pub mod continuation;
pub mod diagnosis;
pub mod direct_result;
pub mod engine;
pub mod error;
pub mod extension;
pub mod model_failure_evidence;
pub mod model_overlap;
pub mod policy;
mod read_fallback;
pub mod spec;
pub mod store;
pub mod trace;
pub mod verifier;
pub mod workflow_handoff;

pub use case_host::{
    CaseEvidenceLocation, CaseGateObservation, CaseHostLease, CaseHostProvider, CaseHostRequest,
    CaseJobObservationState, CaseRuntimeObservation, NativeBudgetObservation,
    NativeBudgetReservation, NativeCaseBudgetCeiling, RecoveryObservation,
};
pub use continuation::{CaseBoundaryReason, CaseContinuationBlock};
pub use diagnosis::{
    AbSummary, AggregateMetrics, AssertionDiff, CaseClassification, CaseExecutionResult,
    CostRatios, CursorRange, EvalDiagnosis, EvalStage, EvalSubject, EvalVerdict,
    FailedCaseDiagnosis, FailureClass, VerifierFailureSummary, VerifierOutcome,
};
pub use engine::{EvalEngine, LockedCaseEvaluation};
pub use error::{EvalError, Result};
pub use extension::EvalGateExtension;
pub use policy::{PolicyPreflightReport, check_change_policy};
pub use spec::{
    CaseAssertions, CaseContinuationPolicy, CaseGateAssertion, ChangePolicy, DIAGNOSIS_MAX_BYTES,
    EVAL_REPORT_PROTOCOL, EVAL_SPEC_PROTOCOL, EvalApprovalPolicy, EvalCaseSpec, EvalRunRequest,
    EvalThresholds, GateAbortRequest, GatePromoteRequest, HardRedlines, MAX_AUTO_APPROVAL_STEPS,
    PromotionGateState, RelativeCostBounds, STDERR_TAIL_MAX_BYTES, SandboxVerifierSpec,
    WorkspaceFixture,
};
pub use store::{
    EvalPersistence, EvalRunRecord, EvalStore, EvalSubmitReceipt, GateStatusView,
    PromotionGateRecord, SqliteEvalBackend,
};

#[cfg(feature = "network-storage")]
pub use store::{NetworkDialect, NetworkEvalBackend};

pub use direct_result::{DirectResultEvidence, DirectResultRequirement};
pub use workflow_handoff::{
    WorkflowAgentEvidence, WorkflowHandoffEvidence, WorkflowHandoffRequirement,
};
