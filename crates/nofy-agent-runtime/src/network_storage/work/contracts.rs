//! Native Work and Job contract entrypoints. All state changes remain in the shared native transaction.
use super::*;
use crate::RunOutcome;
use crate::runtime_contract::*;

#[async_trait::async_trait]
impl WorkQueries for NetworkRuntimeCore {
    async fn work_scope_allows(&self, caller: &str, root: &str) -> Result<bool, Error> {
        NetworkRuntimeCore::work_scope_allows(self, caller, root).await
    }
    async fn work_can_control(&self, caller: &str, target_root: &str) -> Result<bool, Error> {
        NetworkRuntimeCore::work_can_control(self, caller, target_root).await
    }
    async fn work_root_run(&self, id: &str) -> Result<String, Error> {
        NetworkRuntimeCore::work_root_run(self, id).await
    }
    async fn work_session(&self, run: &str) -> Result<Option<String>, Error> {
        NetworkRuntimeCore::work_session(self, run).await
    }
    async fn locate_work(&self, id: &str) -> Result<Option<String>, Error> {
        NetworkRuntimeCore::locate_work(self, id).await
    }
    async fn work_list(
        &self,
        root: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<Option<WorkPage>, Error> {
        NetworkRuntimeCore::work_list(self, root, after, limit).await
    }
    async fn session_work_list(
        &self,
        session: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<SessionWorkPage, Error> {
        NetworkRuntimeCore::session_work_list(self, session, after, limit).await
    }
    async fn work_inspect(&self, root: &str, work: &str) -> Result<Option<WorkNode>, Error> {
        NetworkRuntimeCore::work_inspect(self, root, work).await
    }
    async fn wait_work(
        &self,
        session_scope: bool,
        scope: &str,
        after: Option<String>,
        work_ids: Vec<String>,
        limit: usize,
        timeout: Duration,
    ) -> Result<WorkChanges, Error> {
        NetworkRuntimeCore::wait_work(self, session_scope, scope, after, work_ids, limit, timeout)
            .await
    }
}

#[async_trait::async_trait]
impl WorkLifecycle for NetworkRuntimeCore {
    async fn apply_work_control(
        &self,
        scope: &str,
        root: &str,
        command: WorkCommand,
        caller: Option<WorkCallerProof<Lease>>,
    ) -> Result<serde_json::Value, Error> {
        NetworkRuntimeCore::apply_work_control(self, scope, root, command, caller).await
    }
    async fn enqueue_work_action(
        &self,
        action: ManagedAction,
    ) -> Result<ManagedActionRecord, Error> {
        NetworkRuntimeCore::enqueue_work_action(self, action).await
    }
}

#[async_trait::async_trait]
impl JobLifecycle for NetworkRuntimeCore {
    async fn enqueue_program_job(
        &self,
        submission: ProgramSubmission,
    ) -> Result<ProgramJobRecord, Error> {
        NetworkRuntimeCore::enqueue_program_job(self, submission).await
    }
    async fn enqueue_managed_job(
        &self,
        request: ManagedRunRequest,
        submission: ProgramSubmission,
        ownership: Option<OwnedWorkAdmission<Lease>>,
    ) -> Result<ManagedAdmission, Error> {
        NetworkRuntimeCore::enqueue_owned_managed_job(self, request, submission, ownership).await
    }
    async fn next_queued_job(&self, thread_key: &str) -> Result<Option<String>, Error> {
        NetworkRuntimeCore::next_queued_job(self, thread_key).await
    }
    async fn claim_queued_job(
        &self,
        proof: &Lease,
        run_id: &str,
        expected_digest: &str,
        require_runnable: bool,
    ) -> Result<Option<ClaimedJob>, Error> {
        NetworkRuntimeCore::claim_queued_job(self, proof, run_id, expected_digest, require_runnable)
            .await
    }
    async fn load_fenced_job(
        &self,
        proof: &Lease,
        run_id: &str,
    ) -> Result<Option<ProgramJobRecord>, Error> {
        NetworkRuntimeCore::load_fenced_job(self, proof, run_id).await
    }
    async fn acknowledge_initial_job_input(
        &self,
        proof: &Lease,
        saved: &SavedJobSubmission,
    ) -> Result<(), Error> {
        NetworkRuntimeCore::acknowledge_initial_job_input(self, proof, saved).await
    }
    async fn closed_job_outcome(
        &self,
        proof: &Lease,
        identity: ClosedJobIdentity,
    ) -> Result<Option<RunOutcome>, Error> {
        NetworkRuntimeCore::closed_job_outcome(self, proof, identity).await
    }
    async fn cancel_queued_job(&self, run_id: &str) -> Result<(), Error> {
        NetworkRuntimeCore::cancel_queued_job(self, run_id).await
    }
}
