//! Erase precisely one authority at Host assembly. The adapter retains the
//! same lease, state, native transactions and committed observation ports.
//! No dispatch by database type, generic SQL, or independent domain routing.
use super::*;
use crate::{
    Checkpoint, Checkpointer, Error, RunOutcome,
    agent::RunEvent,
    events::{EventEnvelope, EventHistoryReader, EventScope},
    governance::*,
    history::{ChildRunRecord, ExecutionHistoryReader, ExecutionRecord},
    hooks::HookEvent,
    lease::{Clock, Lease, LeaseAuthority},
    mailbox::{InputAddress, InputInbox, InputKind, MailDelivery, MailEnvelope, MailboxSender},
    session_policy as policy,
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

trait FencedStatePort: Checkpointer + InputInbox + BudgetStore + FencedHookEffects {}
impl<T: Checkpointer + InputInbox + BudgetStore + FencedHookEffects> FencedStatePort for T {}

/// A lease-bound object. Wrapping it never exposes an unguarded store.
#[derive(Clone)]
pub struct FencedRuntimeState(Arc<dyn FencedStatePort>);
impl FencedRuntimeState {
    fn new<T: FencedStatePort + 'static>(state: T) -> Self {
        Self(Arc::new(state))
    }
}

/// The public Handle always delegates to exactly one adapter. The inner
/// wrapper erases its state type at the same boundary, not inside the agent.
struct AuthorityHandle<A: RuntimeAuthorityPort + ?Sized>(Arc<A>);
impl<A: RuntimeAuthorityPort + ?Sized> Clone for AuthorityHandle<A> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
#[derive(Clone)]
pub struct RuntimeHandle(Arc<dyn RuntimeAuthorityPort<State = FencedRuntimeState> + 'static>);
impl RuntimeHandle {
    pub fn erase<A: RuntimeAuthority>(authority: A) -> Self {
        Self(Arc::new(AuthorityHandle(Arc::new(authority))))
    }
}

#[async_trait::async_trait]
impl<A: RuntimeAuthorityPort + ?Sized + 'static> LeaseAuthority for AuthorityHandle<A> {
    type Proof = Lease;
    type State = FencedRuntimeState;
    fn authority_identity(&self) -> &str {
        self.0.authority_identity()
    }
    async fn acquire_lease(
        &self,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Lease, Error> {
        self.0.acquire_lease(key, owner, ttl).await
    }
    async fn renew_lease(&self, proof: &Lease, ttl: Duration) -> Result<(), Error> {
        self.0.renew_lease(proof, ttl).await
    }
    async fn release_lease(&self, proof: &Lease) -> Result<(), Error> {
        self.0.release_lease(proof).await
    }
    fn fenced_state(&self, proof: &Lease) -> Result<FencedRuntimeState, Error> {
        self.0.fenced_state(proof).map(FencedRuntimeState::new)
    }
}
impl<A: RuntimeAuthorityPort + ?Sized + 'static> RuntimeNotifications for AuthorityHandle<A> {
    fn observe_workspace(&self) -> tokio::sync::watch::Receiver<crate::events::WorkspaceChanges> {
        self.0.observe_workspace()
    }
    fn watch_run(&self, run: &str) -> Result<tokio::sync::watch::Receiver<u64>, Error> {
        self.0.watch_run(run)
    }
}
impl<A: RuntimeAuthorityPort + ?Sized + 'static> RuntimeAuthorityPort for AuthorityHandle<A> {
    fn media_catalog(&self) -> Option<&dyn crate::media::MediaCatalog> {
        self.0.media_catalog()
    }
    fn event_clock(&self) -> Arc<dyn Clock> {
        self.0.event_clock()
    }
    fn retryable_renew_error(&self, error: &Error) -> bool {
        self.0.retryable_renew_error(error)
    }
}

#[async_trait::async_trait]
impl LeaseAuthority for RuntimeHandle {
    type Proof = Lease;
    type State = FencedRuntimeState;
    fn authority_identity(&self) -> &str {
        self.0.authority_identity()
    }
    async fn acquire_lease(
        &self,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Lease, Error> {
        self.0.acquire_lease(key, owner, ttl).await
    }
    async fn renew_lease(&self, proof: &Lease, ttl: Duration) -> Result<(), Error> {
        self.0.renew_lease(proof, ttl).await
    }
    async fn release_lease(&self, proof: &Lease) -> Result<(), Error> {
        self.0.release_lease(proof).await
    }
    fn fenced_state(&self, proof: &Lease) -> Result<FencedRuntimeState, Error> {
        self.0.fenced_state(proof)
    }
}
impl RuntimeNotifications for RuntimeHandle {
    fn observe_workspace(&self) -> tokio::sync::watch::Receiver<crate::events::WorkspaceChanges> {
        self.0.observe_workspace()
    }
    fn watch_run(&self, run: &str) -> Result<tokio::sync::watch::Receiver<u64>, Error> {
        self.0.watch_run(run)
    }
}
impl RuntimeAuthorityPort for RuntimeHandle {
    fn media_catalog(&self) -> Option<&dyn crate::media::MediaCatalog> {
        self.0.media_catalog()
    }
    fn event_clock(&self) -> Arc<dyn Clock> {
        self.0.event_clock()
    }
    fn retryable_renew_error(&self, error: &Error) -> bool {
        self.0.retryable_renew_error(error)
    }
}

#[async_trait::async_trait]
impl Checkpointer for FencedRuntimeState {
    fn fencing_epoch(&self) -> Option<crate::state::CheckpointEpoch> {
        Checkpointer::fencing_epoch(self.0.as_ref())
    }
    fn is_durable(&self) -> bool {
        Checkpointer::is_durable(self.0.as_ref())
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        Checkpointer::load(self.0.as_ref(), key).await
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        Checkpointer::save(self.0.as_ref(), key, expected, checkpoint).await
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    async fn save_native(
        &self,
        key: &str,
        expected: Option<u64>,
        write: crate::context_policy::history_segments::NativeHistoryWrite,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        Checkpointer::save_native(self.0.as_ref(), key, expected, write).await
    }
    async fn save_tool_media(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
        commit: crate::media::ToolMediaCommit,
    ) -> Result<(), Error> {
        Checkpointer::save_tool_media(self.0.as_ref(), key, expected, checkpoint, commit).await
    }
}
#[async_trait::async_trait]
impl BudgetStore for FencedRuntimeState {
    fn tracks_capacity_liveness(&self) -> bool {
        BudgetStore::tracks_capacity_liveness(self.0.as_ref())
    }
    async fn has_live_capacity(&self, scope: &BudgetScope) -> Result<bool, Error> {
        BudgetStore::has_live_capacity(self.0.as_ref(), scope).await
    }
    async fn refresh_capacity_liveness(
        &self,
        reservations: &[BudgetReservation],
    ) -> Result<bool, Error> {
        BudgetStore::refresh_capacity_liveness(self.0.as_ref(), reservations).await
    }
    fn is_durable(&self) -> bool {
        BudgetStore::is_durable(self.0.as_ref())
    }
    fn storage_identity(&self) -> Option<String> {
        BudgetStore::storage_identity(self.0.as_ref())
    }
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error> {
        BudgetStore::enroll(self.0.as_ref(), spec).await
    }
    async fn inspect(&self, scope: &BudgetScope) -> Result<Option<BudgetSummary>, Error> {
        BudgetStore::inspect(self.0.as_ref(), scope).await
    }
    async fn reserve(
        &self,
        spec: &BudgetSpec,
        request: &BudgetRequest,
    ) -> Result<BudgetDecision, Error> {
        BudgetStore::reserve(self.0.as_ref(), spec, request).await
    }
    async fn admit_group(
        &self,
        specs: &[BudgetSpec],
        request: &BudgetRequest,
        controlled_resume: bool,
    ) -> Result<crate::governance::BudgetGroupDecision, Error> {
        BudgetStore::admit_group(self.0.as_ref(), specs, request, controlled_resume).await
    }
    fn supports_model_deferral(&self) -> bool {
        BudgetStore::supports_model_deferral(self.0.as_ref())
    }
    async fn defer_model_group(
        &self,
        reservations: &[BudgetReservation],
        proof: &crate::governance::ModelDeferral,
    ) -> Result<Vec<BudgetSummary>, Error> {
        BudgetStore::defer_model_group(self.0.as_ref(), reservations, proof).await
    }
    async fn settle_group(
        &self,
        reservations: &[BudgetReservation],
        receipt: BudgetReceipt,
    ) -> Result<Vec<BudgetSummary>, Error> {
        BudgetStore::settle_group(self.0.as_ref(), reservations, receipt).await
    }
    async fn claim(&self, reservation: &BudgetReservation) -> Result<BudgetClaim, Error> {
        BudgetStore::claim(self.0.as_ref(), reservation).await
    }
    async fn settle(
        &self,
        reservation: &BudgetReservation,
        receipt: BudgetReceipt,
    ) -> Result<BudgetSummary, Error> {
        BudgetStore::settle(self.0.as_ref(), reservation, receipt).await
    }
    async fn events(
        &self,
        scope: &BudgetScope,
        after: u64,
        limit: usize,
    ) -> Result<Vec<BudgetEvent>, Error> {
        BudgetStore::events(self.0.as_ref(), scope, after, limit).await
    }
}
#[async_trait::async_trait]
impl InputInbox for FencedRuntimeState {
    fn identity(&self) -> String {
        InputInbox::identity(self.0.as_ref())
    }
    fn is_durable(&self) -> bool {
        InputInbox::is_durable(self.0.as_ref())
    }
    async fn claim(
        &self,
        address: &InputAddress,
        kind: InputKind,
    ) -> Result<Option<MailDelivery>, Error> {
        InputInbox::claim(self.0.as_ref(), address, kind).await
    }
    async fn acknowledge(
        &self,
        delivery: &MailDelivery,
        rejection: Option<String>,
    ) -> Result<(), Error> {
        InputInbox::acknowledge(self.0.as_ref(), delivery, rejection).await
    }
    async fn pending_cancel(&self, address: &InputAddress) -> Result<Option<u64>, Error> {
        InputInbox::pending_cancel(self.0.as_ref(), address).await
    }
    async fn acknowledge_cancel(&self, address: &InputAddress, through: u64) -> Result<(), Error> {
        InputInbox::acknowledge_cancel(self.0.as_ref(), address, through).await
    }
}
#[async_trait::async_trait]
impl FencedHookEffects for FencedRuntimeState {
    fn lease(&self) -> &Lease {
        FencedHookEffects::lease(self.0.as_ref())
    }
    async fn resolve_hook_source(
        &self,
        root: String,
        root_composition: String,
        event: HookEvent,
        location: Option<HookEffectLocation>,
    ) -> Result<HookEffectSource, Error> {
        FencedHookEffects::resolve_hook_source(
            self.0.as_ref(),
            root,
            root_composition,
            event,
            location,
        )
        .await
    }
    async fn replay_hook_effect(
        &self,
        intent: HookEffectIntent,
    ) -> Result<HookEffectReplay, Error> {
        FencedHookEffects::replay_hook_effect(self.0.as_ref(), intent).await
    }
    async fn begin_hook_effect(&self, intent: HookEffectIntent) -> Result<(), Error> {
        FencedHookEffects::begin_hook_effect(self.0.as_ref(), intent).await
    }
    async fn complete_hook_effect(
        &self,
        intent: HookEffectIntent,
        result: Value,
    ) -> Result<(), Error> {
        FencedHookEffects::complete_hook_effect(self.0.as_ref(), intent, result).await
    }
    async fn hook_reconciliation_id(&self, effect_id: String) -> Result<Option<String>, Error> {
        FencedHookEffects::hook_reconciliation_id(self.0.as_ref(), effect_id).await
    }
}
macro_rules! delegate_authority {
    ($target:ty, [$($generics:tt)*]) => {
#[async_trait::async_trait]
impl $($generics)* Checkpointer for $target {
    fn is_durable(&self) -> bool {
        Checkpointer::is_durable(self.0.as_ref())
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        Checkpointer::load(self.0.as_ref(), key).await
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        Checkpointer::save(self.0.as_ref(), key, expected, checkpoint).await
    }
    async fn save_tool_media(
        &self,
        key:&str, expected:Option<u64>, checkpoint:Checkpoint,
        commit:crate::media::ToolMediaCommit,
    ) -> Result<(),Error> {
        Checkpointer::save_tool_media(self.0.as_ref(),key,expected,checkpoint,commit).await
    }
}
#[async_trait::async_trait]
impl $($generics)* BudgetStore for $target {
    fn is_durable(&self) -> bool {
        BudgetStore::is_durable(self.0.as_ref())
    }
    fn storage_identity(&self) -> Option<String> {
        BudgetStore::storage_identity(self.0.as_ref())
    }
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error> {
        BudgetStore::enroll(self.0.as_ref(), spec).await
    }
    async fn inspect(&self, scope: &BudgetScope) -> Result<Option<BudgetSummary>, Error> {
        BudgetStore::inspect(self.0.as_ref(), scope).await
    }
    async fn reserve(
        &self,
        spec: &BudgetSpec,
        request: &BudgetRequest,
    ) -> Result<BudgetDecision, Error> {
        BudgetStore::reserve(self.0.as_ref(), spec, request).await
    }
    async fn admit_group(&self,specs:&[BudgetSpec],request:&BudgetRequest,controlled_resume:bool)->Result<crate::governance::BudgetGroupDecision,Error>{
        BudgetStore::admit_group(self.0.as_ref(),specs,request,controlled_resume).await
    }
    fn supports_model_deferral(&self) -> bool { BudgetStore::supports_model_deferral(self.0.as_ref()) }
    async fn defer_model_group(&self,reservations:&[BudgetReservation],proof:&crate::governance::ModelDeferral)->Result<Vec<BudgetSummary>,Error>{
        BudgetStore::defer_model_group(self.0.as_ref(),reservations,proof).await
    }
    async fn settle_group(&self,reservations:&[BudgetReservation],receipt:BudgetReceipt)->Result<Vec<BudgetSummary>,Error>{
        BudgetStore::settle_group(self.0.as_ref(),reservations,receipt).await
    }
    async fn claim(&self, reservation: &BudgetReservation) -> Result<BudgetClaim, Error> {
        BudgetStore::claim(self.0.as_ref(), reservation).await
    }
    async fn settle(
        &self,
        reservation: &BudgetReservation,
        receipt: BudgetReceipt,
    ) -> Result<BudgetSummary, Error> {
        BudgetStore::settle(self.0.as_ref(), reservation, receipt).await
    }
    async fn events(
        &self,
        scope: &BudgetScope,
        after: u64,
        limit: usize,
    ) -> Result<Vec<BudgetEvent>, Error> {
        BudgetStore::events(self.0.as_ref(), scope, after, limit).await
    }
}
#[async_trait::async_trait]
impl $($generics)* MailboxSender for $target {
    async fn submit(&self, envelope: MailEnvelope) -> Result<MailDelivery, Error> {
        MailboxSender::submit(self.0.as_ref(), envelope).await
    }
    async fn input_status(
        &self,
        address: &InputAddress,
        input_id: &str,
    ) -> Result<Option<MailDelivery>, Error> {
        MailboxSender::input_status(self.0.as_ref(), address, input_id).await
    }
    async fn cancel(&self, address: &InputAddress, command_id: &str) -> Result<u64, Error> {
        MailboxSender::cancel(self.0.as_ref(), address, command_id).await
    }
}
#[async_trait::async_trait]
impl $($generics)* EventHistoryReader for $target {
    async fn read_page(
        &self,
        root_run_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<EventEnvelope>, Error> {
        EventHistoryReader::read_page(self.0.as_ref(), root_run_id, after, limit).await
    }
}
#[async_trait::async_trait]
impl $($generics)* ExecutionHistoryReader for $target {
    async fn execution_record(&self, run_id: &str) -> Result<Option<ExecutionRecord>, Error> {
        ExecutionHistoryReader::execution_record(self.0.as_ref(), run_id).await
    }
    async fn children(&self, root_run_id: &str) -> Result<Vec<ChildRunRecord>, Error> {
        ExecutionHistoryReader::children(self.0.as_ref(), root_run_id).await
    }
}
#[async_trait::async_trait]
impl $($generics)* RunLifecycle for $target {
    async fn validate_open_thread(&self, proof: &Self::Proof) -> Result<(), Error> {
        RunLifecycle::validate_open_thread(self.0.as_ref(), proof).await
    }
    async fn apply_administrative_action(
        &self,
        proof: &Self::Proof,
        command_id: &str,
    ) -> Result<ManagedActionRecord, Error> {
        RunLifecycle::apply_administrative_action(self.0.as_ref(), proof, command_id).await
    }
    async fn begin_execution(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
        resume: bool,
    ) -> Result<String, Error> {
        RunLifecycle::begin_execution(self.0.as_ref(), proof, record, resume).await
    }
    async fn finish_execution(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
    ) -> Result<(), Error> {
        RunLifecycle::finish_execution(self.0.as_ref(), proof, record).await
    }
    async fn finish_execution_with_action(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error> {
        RunLifecycle::finish_execution_with_action(self.0.as_ref(), proof, record, action, outcome)
            .await
    }
    async fn claim_managed_action(
        &self,
        proof: &Self::Proof,
        command_id: &str,
    ) -> Result<ActionClaim, Error> {
        RunLifecycle::claim_managed_action(self.0.as_ref(), proof, command_id).await
    }
    async fn settle_managed_action(
        &self,
        proof: &Self::Proof,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error> {
        RunLifecycle::settle_managed_action(self.0.as_ref(), proof, action, outcome).await
    }
    async fn execution_approval_mode(
        &self,
        proof: &Self::Proof,
        root: &str,
    ) -> Result<Option<ApprovalMode>, Error> {
        RunLifecycle::execution_approval_mode(self.0.as_ref(), proof, root).await
    }
    async fn begin_attached_child(
        &self,
        proof: &Self::Proof,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        RunLifecycle::begin_attached_child(self.0.as_ref(), proof, record).await
    }
    async fn end_attached_child(
        &self,
        proof: &Self::Proof,
        root: &str,
        child: &str,
        status: String,
        error: Option<String>,
    ) -> Result<(), Error> {
        RunLifecycle::end_attached_child(self.0.as_ref(), proof, root, child, status, error).await
    }
    async fn record_control_node(
        &self,
        proof: &Self::Proof,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        RunLifecycle::record_control_node(self.0.as_ref(), proof, record).await
    }
    async fn append_stable_event(
        &self,
        proof: &Self::Proof,
        root: &str,
        scope: EventScope,
        event: RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error> {
        RunLifecycle::append_stable_event(
            self.0.as_ref(),
            proof,
            root,
            scope,
            event,
            key,
            timestamp_ms,
        )
        .await
    }
    async fn append_event_batch(
        &self,
        proof: &Self::Proof,
        root: &str,
        events: EventBatch,
    ) -> Result<Vec<u64>, Error> {
        RunLifecycle::append_event_batch(self.0.as_ref(), proof, root, events).await
    }
}
#[async_trait::async_trait]
impl $($generics)* JobLifecycle for $target {
    async fn enqueue_program_job(
        &self,
        submission: ProgramSubmission,
    ) -> Result<ProgramJobRecord, Error> {
        JobLifecycle::enqueue_program_job(self.0.as_ref(), submission).await
    }
    async fn enqueue_managed_job(
        &self,
        request: ManagedRunRequest,
        submission: ProgramSubmission,
        ownership: Option<OwnedWorkAdmission<Self::Proof>>,
    ) -> Result<ManagedAdmission, Error> {
        JobLifecycle::enqueue_managed_job(self.0.as_ref(), request, submission, ownership).await
    }
    async fn next_queued_job(&self, thread_key: &str) -> Result<Option<String>, Error> {
        JobLifecycle::next_queued_job(self.0.as_ref(), thread_key).await
    }
    async fn claim_queued_job(
        &self,
        proof: &Self::Proof,
        run_id: &str,
        expected_digest: &str,
        require_runnable: bool,
    ) -> Result<Option<ClaimedJob>, Error> {
        JobLifecycle::claim_queued_job(
            self.0.as_ref(),
            proof,
            run_id,
            expected_digest,
            require_runnable,
        )
        .await
    }
    async fn load_fenced_job(
        &self,
        proof: &Self::Proof,
        run_id: &str,
    ) -> Result<Option<ProgramJobRecord>, Error> {
        JobLifecycle::load_fenced_job(self.0.as_ref(), proof, run_id).await
    }
    async fn acknowledge_initial_job_input(
        &self,
        proof: &Self::Proof,
        saved: &SavedJobSubmission,
    ) -> Result<(), Error> {
        JobLifecycle::acknowledge_initial_job_input(self.0.as_ref(), proof, saved).await
    }
    async fn closed_job_outcome(
        &self,
        proof: &Self::Proof,
        identity: ClosedJobIdentity,
    ) -> Result<Option<RunOutcome>, Error> {
        JobLifecycle::closed_job_outcome(self.0.as_ref(), proof, identity).await
    }
    async fn cancel_queued_job(&self, run_id: &str) -> Result<(), Error> {
        JobLifecycle::cancel_queued_job(self.0.as_ref(), run_id).await
    }
}
#[async_trait::async_trait]
impl $($generics)* WorkLifecycle for $target {
    async fn apply_work_control(
        &self,
        scope: &str,
        root: &str,
        command: WorkCommand,
        caller: Option<WorkCallerProof<Self::Proof>>,
    ) -> Result<serde_json::Value, Error> {
        WorkLifecycle::apply_work_control(self.0.as_ref(), scope, root, command, caller).await
    }
    async fn enqueue_work_action(
        &self,
        action: ManagedAction,
    ) -> Result<ManagedActionRecord, Error> {
        WorkLifecycle::enqueue_work_action(self.0.as_ref(), action).await
    }
}
#[async_trait::async_trait]
impl $($generics)* SessionLifecycle for $target {
    async fn prepare_session_admission(
        &self,
        run_id: &str,
    ) -> Result<Option<SessionAdmissionIntent>, Error> {
        SessionLifecycle::prepare_session_admission(self.0.as_ref(), run_id).await
    }
    async fn persist_session_admission_proposal(
        &self,
        original: SessionAdmissionIntent,
        proposal: policy::Proposal,
    ) -> Result<(), Error> {
        SessionLifecycle::persist_session_admission_proposal(self.0.as_ref(), original, proposal)
            .await
    }
    async fn finalize_session_admission(&self, run_id: &str) -> Result<Option<String>, Error> {
        SessionLifecycle::finalize_session_admission(self.0.as_ref(), run_id).await
    }
    async fn backfill_titles(&self, after: String) -> Result<Option<String>, Error> {
        SessionLifecycle::backfill_titles(self.0.as_ref(), after).await
    }
    async fn claim_title(&self) -> Result<(Option<(String, String)>, bool), Error> {
        SessionLifecycle::claim_title(self.0.as_ref()).await
    }
    async fn finish_title(&self, session: String, run: String, title: String) -> Result<(), Error> {
        SessionLifecycle::finish_title(self.0.as_ref(), session, run, title).await
    }
    async fn session_now_ms(&self) -> Result<u64, Error> {
        SessionLifecycle::session_now_ms(self.0.as_ref()).await
    }
    async fn replay_session_operation(
        &self,
        command_id: &str,
        digest: &str,
        terminal_only: bool,
    ) -> Result<Option<SessionReceipt>, Error> {
        SessionLifecycle::replay_session_operation(
            self.0.as_ref(),
            command_id,
            digest,
            terminal_only,
        )
        .await
    }
    async fn prepare_session_start(
        &self,
        candidate: SessionOperation,
    ) -> Result<SessionOperation, Error> {
        SessionLifecycle::prepare_session_start(self.0.as_ref(), candidate).await
    }
    async fn save_session_start_proposal(
        &self,
        command_id: &str,
        digest: &str,
        proposal: policy::Proposal,
    ) -> Result<SessionOperation, Error> {
        SessionLifecycle::save_session_start_proposal(self.0.as_ref(), command_id, digest, proposal)
            .await
    }
    async fn apply_session_start(
        &self,
        proof: &Self::Proof,
        command_id: &str,
        digest: &str,
    ) -> Result<SessionReceipt, Error> {
        SessionLifecycle::apply_session_start(self.0.as_ref(), proof, command_id, digest).await
    }
    async fn reject_session_start(
        &self,
        command_id: &str,
        digest: &str,
        code: &str,
        message: &str,
    ) -> Result<SessionReceipt, Error> {
        SessionLifecycle::reject_session_start(self.0.as_ref(), command_id, digest, code, message)
            .await
    }
    async fn session_turn_basis(
        &self,
        session_id: &str,
        source_run_id: Option<&str>,
        expected_session_revision: Option<u64>,
    ) -> Result<SessionTurnBasis, Error> {
        SessionLifecycle::session_turn_basis(
            self.0.as_ref(),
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
        SessionLifecycle::commit_session_turn(self.0.as_ref(), proof, turn).await
    }
    async fn enroll_existing_session(
        &self,
        proof: &Self::Proof,
        enrollment: PreparedSessionEnrollment,
    ) -> Result<SessionView, Error> {
        SessionLifecycle::enroll_existing_session(self.0.as_ref(), proof, enrollment).await
    }
    async fn session_plan_basis(
        &self,
        request: &SessionPlan,
        target: Option<policy::Frozen>,
    ) -> Result<SessionPlanBasis, Error> {
        SessionLifecycle::session_plan_basis(self.0.as_ref(), request, target).await
    }
    async fn prepare_session_branch(
        &self,
        source: ForkSource,
        target: &ExecutionSubmission,
        composition: String,
        request: &ManagedRunRequest,
    ) -> Result<SessionBranchSeed, Error> {
        SessionLifecycle::prepare_session_branch(
            self.0.as_ref(),
            source,
            target,
            composition,
            request,
        )
        .await
    }
    async fn apply_session_change(
        &self,
        request: SessionCommand,
        frozen: Option<policy::Frozen>,
    ) -> Result<SessionReceipt, Error> {
        SessionLifecycle::apply_session_change(self.0.as_ref(), request, frozen).await
    }
}
#[async_trait::async_trait]
impl $($generics)* ApprovalLifecycle for $target {
    async fn request_approval(
        &self,
        proof: &Self::Proof,
        request: ApprovalRequest,
        rule: Option<RuleApprovalEvidence>,
    ) -> Result<(Option<bool>, Value), Error> {
        ApprovalLifecycle::request_approval(self.0.as_ref(), proof, request, rule).await
    }
    async fn decide_approval(
        &self,
        request: &ApprovalRequest,
        allow: bool,
        scope: ApprovalScope,
        continue_root: Option<&str>,
    ) -> Result<(), Error> {
        ApprovalLifecycle::decide_approval(self.0.as_ref(), request, allow, scope, continue_root)
            .await
    }
    async fn decide_fenced_approval(
        &self,
        proof: &Self::Proof,
        root: &str,
        request: &ApprovalRequest,
        allow: bool,
        scope: ApprovalScope,
    ) -> Result<(), Error> {
        ApprovalLifecycle::decide_fenced_approval(
            self.0.as_ref(),
            proof,
            root,
            request,
            allow,
            scope,
        )
        .await
    }
    async fn revoke_approval(
        &self,
        grant_id: &str,
        revision: u64,
        command: &str,
    ) -> Result<ApprovalGrant, Error> {
        ApprovalLifecycle::revoke_approval(self.0.as_ref(), grant_id, revision, command).await
    }
}
#[async_trait::async_trait]
impl $($generics)* BudgetLifecycle for $target {
    async fn amend_managed_budget(
        &self,
        proof: &Self::Proof,
        amendment: BudgetAmendment,
    ) -> Result<(), crate::Error> {
        BudgetLifecycle::amend_managed_budget(self.0.as_ref(), proof, amendment).await
    }
}
#[async_trait::async_trait]
impl $($generics)* RecoveryLifecycle for $target {
    async fn settle_cancelled_child_model(
        &self,
        proof: &Self::Proof,
        cancellation: CancelledChildModel,
    ) -> Result<(), crate::Error> {
        RecoveryLifecycle::settle_cancelled_child_model(self.0.as_ref(), proof, cancellation).await
    }
    async fn recovery_root_key(&self, root: &str) -> Result<String, crate::Error> {
        RecoveryLifecycle::recovery_root_key(self.0.as_ref(), root).await
    }
    async fn attached_recovery_child(
        &self,
        root: &str,
        child: &str,
    ) -> Result<crate::history::ChildRunRecord, crate::Error> {
        RecoveryLifecycle::attached_recovery_child(self.0.as_ref(), root, child).await
    }
    async fn validate_recovery_root(
        &self,
        proof: &Self::Proof,
        root: &str,
        require_active: bool,
    ) -> Result<(), crate::Error> {
        RecoveryLifecycle::validate_recovery_root(self.0.as_ref(), proof, root, require_active)
            .await
    }
    async fn accept_tool_evidence(
        &self,
        proof: &Self::Proof,
        root: RecoveryRootIdentity,
        evidence: ToolEvidence,
    ) -> Result<(), crate::Error> {
        RecoveryLifecycle::accept_tool_evidence(self.0.as_ref(), proof, root, evidence).await
    }
    async fn read_tool_evidence(
        &self,
        proof: &Self::Proof,
        root: &str,
        key: &str,
    ) -> Result<Option<SavedToolEvidence>, crate::Error> {
        RecoveryLifecycle::read_tool_evidence(self.0.as_ref(), proof, root, key).await
    }
    async fn reject_tool_evidence(
        &self,
        proof: &Self::Proof,
        root: &str,
        key: &str,
        reason: &str,
    ) -> Result<(), crate::Error> {
        RecoveryLifecycle::reject_tool_evidence(self.0.as_ref(), proof, root, key, reason).await
    }
    async fn validate_pending_cancel(
        &self,
        proof: &Self::Proof,
        address: &crate::mailbox::InputAddress,
        through: u64,
    ) -> Result<(), crate::Error> {
        RecoveryLifecycle::validate_pending_cancel(self.0.as_ref(), proof, address, through).await
    }
    async fn list_hook_recovery(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<crate::hooks::primitive::HookRecoveryPage, crate::Error> {
        RecoveryLifecycle::list_hook_recovery(self.0.as_ref(), root, after, limit).await
    }
    async fn hook_recovery_target(
        &self,
        root: &str,
        ticket: &crate::hooks::primitive::HookRecoveryTicket,
    ) -> Result<crate::hooks::primitive::HookRecoveryTarget, crate::Error> {
        RecoveryLifecycle::hook_recovery_target(self.0.as_ref(), root, ticket).await
    }
    async fn hook_evidence_accepted(
        &self,
        root: &str,
        command: &str,
        receipt: &crate::hooks::primitive::HookReconciliation,
    ) -> Result<bool, crate::Error> {
        RecoveryLifecycle::hook_evidence_accepted(self.0.as_ref(), root, command, receipt).await
    }
    async fn accept_hook_evidence(
        &self,
        proof: &Self::Proof,
        root: &str,
        composition: &str,
        command: &str,
        receipt: crate::hooks::primitive::HookReconciliation,
    ) -> Result<(), crate::Error> {
        RecoveryLifecycle::accept_hook_evidence(
            self.0.as_ref(),
            proof,
            root,
            composition,
            command,
            receipt,
        )
        .await
    }
}
#[async_trait::async_trait]
impl $($generics)* RunQueries for $target {
    async fn managed_run(&self, run_id: &str) -> Result<Option<ManagedRun>, Error> {
        RunQueries::managed_run(self.0.as_ref(), run_id).await
    }
    async fn managed_runs(&self, after: u64, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        RunQueries::managed_runs(self.0.as_ref(), after, limit).await
    }
    async fn managed_queue_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String)>, Error> {
        RunQueries::managed_queue_heads(self.0.as_ref(), after, limit).await
    }
    async fn runnable_managed(&self, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        RunQueries::runnable_managed(self.0.as_ref(), limit).await
    }
    async fn execution_job(&self, run_id: &str) -> Result<Option<ExecutionJobRecord>, Error> {
        RunQueries::execution_job(self.0.as_ref(), run_id).await
    }
    async fn execution_status(&self, run: &str) -> Result<Value, Error> {
        RunQueries::execution_status(self.0.as_ref(), run).await
    }
    async fn execution_result_snapshot(&self, run: &str) -> Result<Option<RunResultSnapshot>, Error> {
        RunQueries::execution_result_snapshot(self.0.as_ref(), run).await
    }
    async fn managed_action(&self, id: &str) -> Result<Option<ManagedActionRecord>, Error> {
        RunQueries::managed_action(self.0.as_ref(), id).await
    }
    async fn managed_action_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String, String)>, Error> {
        RunQueries::managed_action_heads(self.0.as_ref(), after, limit).await
    }
    async fn pending_managed_actions(
        &self,
        limit: usize,
    ) -> Result<Vec<ManagedActionRecord>, Error> {
        RunQueries::pending_managed_actions(self.0.as_ref(), limit).await
    }
    async fn abandonment(&self, run_id: &str) -> Result<Option<Abandonment>, Error> {
        RunQueries::abandonment(self.0.as_ref(), run_id).await
    }
    async fn root_recovery_target(&self, root: &str) -> Result<Option<RootRecoveryTarget>, Error> {
        RunQueries::root_recovery_target(self.0.as_ref(), root).await
    }
    async fn child_recovery_targets(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ChildRecoveryPage, Error> {
        RunQueries::child_recovery_targets(self.0.as_ref(), root, after, limit).await
    }
    async fn input_status(
        &self,
        address: &InputAddress,
        input_id: &str,
    ) -> Result<Option<MailDelivery>, Error> {
        RunQueries::input_status(self.0.as_ref(), address, input_id).await
    }
}
#[async_trait::async_trait]
impl $($generics)* SessionQueries for $target {
    async fn session(&self, id: &str) -> Result<Option<SessionView>, Error> {
        SessionQueries::session(self.0.as_ref(), id).await
    }
    async fn sessions(&self, after: &str, limit: usize) -> Result<Vec<SessionView>, Error> {
        SessionQueries::sessions(self.0.as_ref(), after, limit).await
    }
    async fn session_state(&self, id: &str) -> Result<Option<SessionState>, Error> {
        SessionQueries::session_state(self.0.as_ref(), id).await
    }
    async fn session_states(
        &self,
        after: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<SessionState>, Error> {
        SessionQueries::session_states(self.0.as_ref(), after, limit, include_archived).await
    }
    async fn session_turns(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, Error> {
        SessionQueries::session_turns(self.0.as_ref(), id, after, limit).await
    }
    async fn session_latest_release(&self, id: &str) -> Result<Option<String>, Error> {
        SessionQueries::session_latest_release(self.0.as_ref(), id).await
    }
    async fn session_turn_receipt(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        SessionQueries::session_turn_receipt(self.0.as_ref(), session, run).await
    }
    async fn session_command_receipt(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        SessionQueries::session_command_receipt(self.0.as_ref(), session, id).await
    }
    async fn session_tree(&self, session: &str) -> Result<Value, Error> {
        SessionQueries::session_tree(self.0.as_ref(), session).await
    }
    async fn session_policy_view(&self, id: &str) -> Result<Option<Value>, Error> {
        SessionQueries::session_policy_view(self.0.as_ref(), id).await
    }
    async fn session_policy_admission(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<Value>, Error> {
        SessionQueries::session_policy_admission(self.0.as_ref(), session, run).await
    }
    async fn project_session_titles(
        &self,
        rows: Vec<SessionState>,
    ) -> Result<Vec<SessionState>, Error> {
        SessionQueries::project_session_titles(self.0.as_ref(), rows).await
    }
    async fn session_title_is_current(&self, session: &str) -> Result<bool, Error> {
        SessionQueries::session_title_is_current(self.0.as_ref(), session).await
    }
}
#[async_trait::async_trait]
impl $($generics)* WorkQueries for $target {
    async fn work_scope_allows(&self, caller: &str, root: &str) -> Result<bool, Error> {
        WorkQueries::work_scope_allows(self.0.as_ref(), caller, root).await
    }
    async fn work_can_control(&self, caller: &str, target_root: &str) -> Result<bool, Error> {
        WorkQueries::work_can_control(self.0.as_ref(), caller, target_root).await
    }
    async fn work_root_run(&self, id: &str) -> Result<String, Error> {
        WorkQueries::work_root_run(self.0.as_ref(), id).await
    }
    async fn work_session(&self, run: &str) -> Result<Option<String>, Error> {
        WorkQueries::work_session(self.0.as_ref(), run).await
    }
    async fn locate_work(&self, id: &str) -> Result<Option<String>, Error> {
        WorkQueries::locate_work(self.0.as_ref(), id).await
    }
    async fn work_list(
        &self,
        root: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<Option<WorkPage>, Error> {
        WorkQueries::work_list(self.0.as_ref(), root, after, limit).await
    }
    async fn session_work_list(
        &self,
        session: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<SessionWorkPage, Error> {
        WorkQueries::session_work_list(self.0.as_ref(), session, after, limit).await
    }
    async fn work_inspect(&self, root: &str, work: &str) -> Result<Option<WorkNode>, Error> {
        WorkQueries::work_inspect(self.0.as_ref(), root, work).await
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
        WorkQueries::wait_work(
            self.0.as_ref(),
            session_scope,
            scope,
            after,
            work_ids,
            limit,
            timeout,
        )
        .await
    }
}
#[async_trait::async_trait]
impl $($generics)* GovernanceQueries for $target {
    async fn pending_approvals(&self, run_id: &str) -> Result<Vec<ApprovalRequest>, Error> {
        GovernanceQueries::pending_approvals(self.0.as_ref(), run_id).await
    }
    async fn pending_approval_options(&self, run_id: &str) -> Result<Vec<PendingApproval>, Error> {
        GovernanceQueries::pending_approval_options(self.0.as_ref(), run_id).await
    }
    async fn recorded_approvals(
        &self,
        run_id: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<bool>, String, Option<String>)>, Error> {
        GovernanceQueries::recorded_approvals(self.0.as_ref(), run_id).await
    }
    async fn approval_grants(
        &self,
        after: &str,
        limit: usize,
        include_revoked: bool,
    ) -> Result<Vec<ApprovalGrant>, Error> {
        GovernanceQueries::approval_grants(self.0.as_ref(), after, limit, include_revoked).await
    }
    async fn budget_page(&self, after: &str, limit: usize) -> Result<BudgetPage, Error> {
        GovernanceQueries::budget_page(self.0.as_ref(), after, limit).await
    }
    async fn budget_operation_page(
        &self,
        scope: BudgetScope,
        after: String,
        limit: usize,
    ) -> Result<Value, Error> {
        GovernanceQueries::budget_operation_page(self.0.as_ref(), scope, after, limit).await
    }
}
    };
}
delegate_authority!(AuthorityHandle<A>, [<A: RuntimeAuthorityPort + ?Sized + 'static>]);
delegate_authority!(RuntimeHandle, []);
