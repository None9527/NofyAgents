//! Native session contract delegates to the owning transactional implementation.
use super::*;
use crate::runtime_contract::{SessionLifecycle, SessionQueries};
use serde_json::Value;

#[async_trait::async_trait]
impl SessionLifecycle for NetworkRuntimeCore {
    async fn prepare_session_admission(
        &self,
        run_id: &str,
    ) -> Result<Option<SessionAdmissionIntent>, Error> {
        NetworkRuntimeCore::prepare_session_admission(self, run_id).await
    }
    async fn persist_session_admission_proposal(
        &self,
        original: SessionAdmissionIntent,
        proposal: policy::Proposal,
    ) -> Result<(), Error> {
        NetworkRuntimeCore::persist_session_admission_proposal(self, original, proposal).await
    }
    async fn persist_session_admission_fault(
        &self,
        original: SessionAdmissionIntent,
        fault: SessionError,
    ) -> Result<(), Error> {
        NetworkRuntimeCore::persist_session_admission_fault(self, original, fault).await
    }
    async fn finalize_session_admission(&self, run_id: &str) -> Result<Option<String>, Error> {
        NetworkRuntimeCore::finalize_session_admission(self, run_id).await
    }
    async fn backfill_titles(&self, after: String) -> Result<Option<String>, Error> {
        NetworkRuntimeCore::backfill_titles(self, after).await
    }
    async fn claim_title(&self) -> Result<(Option<(String, String)>, bool), Error> {
        NetworkRuntimeCore::claim_title(self).await
    }
    async fn finish_title(&self, session: String, run: String, title: String) -> Result<(), Error> {
        NetworkRuntimeCore::finish_title(self, session, run, title).await
    }
    async fn session_now_ms(&self) -> Result<u64, Error> {
        NetworkRuntimeCore::session_now_ms(self).await
    }
    async fn replay_session_operation(
        &self,
        command_id: &str,
        digest: &str,
        terminal_only: bool,
    ) -> Result<Option<SessionReceipt>, Error> {
        NetworkRuntimeCore::replay_session_operation(self, command_id, digest, terminal_only).await
    }
    async fn prepare_session_start(
        &self,
        candidate: SessionOperation,
    ) -> Result<SessionOperation, Error> {
        NetworkRuntimeCore::prepare_session_start(self, candidate).await
    }
    async fn save_session_start_proposal(
        &self,
        command_id: &str,
        digest: &str,
        proposal: policy::Proposal,
    ) -> Result<SessionOperation, Error> {
        NetworkRuntimeCore::save_session_start_proposal(self, command_id, digest, proposal).await
    }
    async fn apply_session_start(
        &self,
        proof: &Self::Proof,
        command_id: &str,
        digest: &str,
    ) -> Result<SessionReceipt, Error> {
        NetworkRuntimeCore::apply_session_start(self, proof, command_id, digest).await
    }
    async fn reject_session_start(
        &self,
        command_id: &str,
        digest: &str,
        code: &str,
        message: &str,
    ) -> Result<SessionReceipt, Error> {
        NetworkRuntimeCore::reject_session_start(self, command_id, digest, code, message).await
    }
    async fn session_turn_basis(
        &self,
        session_id: &str,
        source_run_id: Option<&str>,
        expected_session_revision: Option<u64>,
    ) -> Result<SessionTurnBasis, Error> {
        NetworkRuntimeCore::session_turn_basis(
            self,
            session_id,
            source_run_id,
            expected_session_revision,
        )
        .await
    }
    async fn commit_session_turn(
        &self,
        proof: &Self::Proof,
        turn: PreparedSessionTurn,
    ) -> Result<SessionReceipt, Error> {
        NetworkRuntimeCore::commit_session_turn(self, proof, turn).await
    }
    async fn enroll_existing_session(
        &self,
        proof: &Self::Proof,
        enrollment: PreparedSessionEnrollment,
    ) -> Result<SessionView, Error> {
        NetworkRuntimeCore::enroll_existing_session(self, proof, enrollment).await
    }
    async fn session_plan_basis(
        &self,
        request: &SessionPlan,
        target: Option<policy::Frozen>,
    ) -> Result<SessionPlanBasis, Error> {
        NetworkRuntimeCore::session_plan_basis(self, request, target).await
    }
    async fn prepare_session_branch(
        &self,
        source: ForkSource,
        target: &ExecutionSubmission,
        composition: String,
        request: &ManagedRunRequest,
    ) -> Result<SessionBranchSeed, Error> {
        NetworkRuntimeCore::prepare_session_branch(self, source, target, composition, request).await
    }
    async fn apply_session_change(
        &self,
        request: SessionCommand,
        frozen: Option<policy::Frozen>,
    ) -> Result<SessionReceipt, Error> {
        NetworkRuntimeCore::apply_session_change(self, request, frozen).await
    }
}

#[async_trait::async_trait]
impl SessionQueries for NetworkRuntimeCore {
    async fn session(&self, id: &str) -> Result<Option<SessionView>, Error> {
        NetworkRuntimeCore::session(self, id).await
    }
    async fn sessions(&self, after: &str, limit: usize) -> Result<Vec<SessionView>, Error> {
        NetworkRuntimeCore::sessions(self, after, limit).await
    }
    async fn session_state(&self, id: &str) -> Result<Option<SessionState>, Error> {
        NetworkRuntimeCore::session_state(self, id).await
    }
    async fn session_states(
        &self,
        after: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<SessionState>, Error> {
        NetworkRuntimeCore::session_states(self, after, limit, include_archived).await
    }
    async fn session_turns(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, Error> {
        NetworkRuntimeCore::session_turns(self, id, after, limit).await
    }
    async fn session_latest_release(&self, id: &str) -> Result<Option<String>, Error> {
        NetworkRuntimeCore::session_latest_release(self, id).await
    }
    async fn session_turn_receipt(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        NetworkRuntimeCore::session_turn_receipt(self, session, run).await
    }
    async fn session_command_receipt(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        NetworkRuntimeCore::session_command_receipt(self, session, id).await
    }
    async fn session_command_request(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<Value>, Error> {
        NetworkRuntimeCore::session_command_request(self, session, id).await
    }
    async fn session_tree(&self, session: &str) -> Result<Value, Error> {
        NetworkRuntimeCore::session_tree(self, session).await
    }
    async fn session_policy_view(&self, id: &str) -> Result<Option<Value>, Error> {
        NetworkRuntimeCore::session_policy_view(self, id).await
    }
    async fn session_policy_admission(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<Value>, Error> {
        NetworkRuntimeCore::session_policy_admission(self, session, run).await
    }
    async fn project_session_titles(
        &self,
        rows: Vec<SessionState>,
    ) -> Result<Vec<SessionState>, Error> {
        NetworkRuntimeCore::project_session_titles(self, rows).await
    }
    async fn session_title_is_current(&self, session: &str) -> Result<bool, Error> {
        NetworkRuntimeCore::session_title_is_current(self, session).await
    }
}
