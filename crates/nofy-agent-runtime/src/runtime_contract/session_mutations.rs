//! Session preparation and commit commands. The policy provider runs outside
//! the transaction; its immutable input, decision and receipt are durable.
use super::*;
use crate::{Error, Message, lease::LeaseAuthority, session_policy as policy};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionBranchSeed {
    pub source: ForkSource,
    pub execution_digest: String,
    pub composition: String,
    pub messages: Vec<Message>,
    pub policy: Option<policy::Frozen>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStartPreparation {
    pub request: ManagedRunRequest,
    pub submission: ExecutionSubmission,
    pub policy: Option<policy::Frozen>,
    pub input: policy::Input,
    pub proposal: Option<policy::Proposal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<SessionBranchSeed>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionOperation {
    pub receipt: SessionReceipt,
    pub request: Value,
    pub prepared: Option<SessionStartPreparation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_submission_digest: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SessionTurnBasis {
    pub session: SessionRecord,
    pub thread_key: String,
    pub messages: Vec<Message>,
    pub origin: ManagedRunRequest,
    pub latest_submission: ProgramSubmission,
    pub latest_release: String,
}

#[derive(Clone, Debug)]
pub struct SessionPlanBasis {
    pub state: SessionState,
    pub active_policy: Option<policy::Frozen>,
    pub idle_since_ms: Option<u64>,
    pub blocking_reasons: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PreparedSessionTurn {
    pub session_id: String,
    pub request: SessionTurnRequest,
    pub expected_session_revision: Option<u64>,
    pub explicit_target: bool,
    pub submission: ProgramSubmission,
    pub managed_request: ManagedRunRequest,
}

#[derive(Clone, Debug)]
pub struct PreparedSessionEnrollment {
    pub request: SessionRequest,
    pub job_digest: String,
    pub frozen: Option<policy::Frozen>,
    pub input: policy::Input,
    pub proposal: policy::Proposal,
    pub observed_ms: u64,
}

/// Exact legacy session admission payload stored beside the original job.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionAdmissionIntent {
    pub session_id: String,
    pub run_id: String,
    pub job_digest: String,
    pub policy_revision: u64,
    pub policy: Option<policy::Frozen>,
    pub input: policy::Input,
    pub proposal: Option<policy::Proposal>,
}
impl SessionAdmissionIntent {
    pub fn preparation_digest(&self) -> Result<String, Error> {
        crate::system::content_digest(&(
            &self.session_id,
            &self.run_id,
            &self.job_digest,
            self.policy_revision,
            &self.policy,
            &self.input,
        ))
    }
}

/// All commands target the same storage authority as run/job claims. Replay
/// checks the original request identity; approval/compilation never holds a
/// database transaction open across an external computation.
#[async_trait::async_trait]
pub trait SessionLifecycle: LeaseAuthority {
    async fn prepare_session_admission(
        &self,
        run_id: &str,
    ) -> Result<Option<SessionAdmissionIntent>, Error>;
    async fn persist_session_admission_proposal(
        &self,
        original: SessionAdmissionIntent,
        proposal: policy::Proposal,
    ) -> Result<(), Error>;
    async fn finalize_session_admission(&self, run_id: &str) -> Result<Option<String>, Error>;
    async fn backfill_titles(&self, after: String) -> Result<Option<String>, Error>;
    async fn claim_title(&self) -> Result<(Option<(String, String)>, bool), Error>;
    async fn finish_title(&self, session: String, run: String, title: String) -> Result<(), Error>;
    async fn session_now_ms(&self) -> Result<u64, Error>;
    async fn replay_session_operation(
        &self,
        command_id: &str,
        digest: &str,
        terminal_only: bool,
    ) -> Result<Option<SessionReceipt>, Error>;
    async fn prepare_session_start(
        &self,
        candidate: SessionOperation,
    ) -> Result<SessionOperation, Error>;
    async fn save_session_start_proposal(
        &self,
        command_id: &str,
        digest: &str,
        proposal: policy::Proposal,
    ) -> Result<SessionOperation, Error>;
    async fn apply_session_start(
        &self,
        proof: &Self::Proof,
        command_id: &str,
        digest: &str,
    ) -> Result<SessionReceipt, Error>;
    async fn reject_session_start(
        &self,
        command_id: &str,
        digest: &str,
        code: &str,
        message: &str,
    ) -> Result<SessionReceipt, Error>;
    async fn session_turn_basis(
        &self,
        session_id: &str,
        source_run_id: Option<&str>,
        expected_session_revision: Option<u64>,
    ) -> Result<SessionTurnBasis, Error>;
    async fn commit_session_turn(
        &self,
        proof: &Self::Proof,
        turn: PreparedSessionTurn,
    ) -> Result<SessionReceipt, Error>;
    async fn enroll_existing_session(
        &self,
        proof: &Self::Proof,
        enrollment: PreparedSessionEnrollment,
    ) -> Result<SessionView, Error>;
    async fn session_plan_basis(
        &self,
        request: &SessionPlan,
        target: Option<policy::Frozen>,
    ) -> Result<SessionPlanBasis, Error>;
    async fn prepare_session_branch(
        &self,
        source: ForkSource,
        target: &ExecutionSubmission,
        composition: String,
        request: &ManagedRunRequest,
    ) -> Result<SessionBranchSeed, Error>;
    async fn apply_session_change(
        &self,
        request: SessionCommand,
        frozen: Option<policy::Frozen>,
    ) -> Result<SessionReceipt, Error>;
}
