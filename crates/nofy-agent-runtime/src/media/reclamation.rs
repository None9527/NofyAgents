//! Native maintenance proof helpers. No caller-supplied diagnostic becomes a
//! permit; both adapters evaluate a fresh cut inside their write authority.
use super::{CheckpointMediaEvidence, MediaHistoryAudit, MediaReference, MediaStage};
use crate::{
    Error, InputPart, Message,
    context_policy::history_segments::CatalogPlan,
    mailbox::{MailEnvelope, MailInput},
    runtime_contract::{
        ManagedRunRequest, ProgramSubmission, SavedJobSubmission, SessionCommand, SessionFork,
        SessionOperation, SessionStart, SessionTurnInput, SessionTurnRequest,
    },
};
use std::collections::BTreeSet;

fn denied(reason: &str) -> Error {
    Error::Checkpoint(format!("media reclamation: {reason}"))
}

/// Inspect only references in material newly submitted to storage: the
/// active tail/root metadata and new chunks, not the old immutable prefix.
pub(crate) fn write_plan_references(plan: &CatalogPlan) -> Result<BTreeSet<String>, Error> {
    let observed = CheckpointMediaEvidence::observe_state(
        plan.root.checkpoint.revision,
        &plan.root.checkpoint.state,
    )?;
    let mut ids = observed.derived_parent_ids;
    ids.extend(
        observed
            .references
            .into_iter()
            .map(|r| r.reference.id().to_owned()),
    );
    for chunk in &plan.chunks {
        for message in chunk {
            for reference in super::message_media_references(message)? {
                ids.insert(reference.id().to_owned());
                if let Some(view) = reference.view() {
                    ids.insert(view.parent_id.clone());
                }
            }
        }
    }
    Ok(ids)
}

pub(crate) struct Candidate<'a> {
    id: &'a str,
    authority: &'a str,
}

impl<'a> Candidate<'a> {
    pub(crate) fn new(id: &'a str, authority: &'a str) -> Self {
        Self { id, authority }
    }

    pub(crate) fn hold(
        &self,
        hold: &super::MediaReadRecord,
        incarnation: &super::MediaIncarnation,
    ) -> Result<(), Error> {
        if hold.authority() != self.authority
            || (!hold.released()
                && (hold.incarnation() == incarnation.as_str()
                    || hold.retained_reference().id() == self.id))
        {
            return Err(denied("live read hold or unknown authority"));
        }
        Ok(())
    }

    pub(crate) fn offer(
        &self,
        offer: &super::PeerMediaRecord,
        incarnation: &super::MediaIncarnation,
    ) -> Result<(), Error> {
        if offer.reference_id == self.id || &offer.source_incarnation == incarnation {
            return Err(denied("retained peer offer"));
        }
        Ok(())
    }

    pub(crate) fn history(&self, audit: &MediaHistoryAudit) -> Result<(), Error> {
        if audit.reference_id != self.id
            || !audit.matching_checkpoints.is_empty()
            || !audit.matching_legacy_companions.is_empty()
            || !audit.matching_chunks.is_empty()
        {
            return Err(denied("retained history or derived-parent reference"));
        }
        // First collection scope deliberately conservative about unknown
        // provider/application values. Do not reinterpret them as absence.
        if audit.opaque_checkpoints != 0 || audit.opaque_chunks != 0 {
            return Err(denied("unresolved opaque history coverage"));
        }
        Ok(())
    }

    fn reference(&self, reference: &MediaReference) -> Result<(), Error> {
        reference.validate()?;
        if reference.id() == self.id
            || reference
                .view()
                .is_some_and(|view| view.parent_id == self.id)
        {
            return Err(denied("retained native source or derived parent"));
        }
        Ok(())
    }

    fn parts(&self, parts: &[InputPart]) -> Result<(), Error> {
        for part in parts {
            if let InputPart::Media { reference } = part {
                self.reference(reference)?;
            }
        }
        Ok(())
    }

    fn submission(&self, submission: &ProgramSubmission) -> Result<(), Error> {
        submission.validate()?;
        if let Some(input) = &submission.input {
            self.parts(&input.attachments)?;
        }
        Ok(())
    }

    pub(crate) fn job(&self, run: &str, digest: &str, payload: &str) -> Result<(), Error> {
        let saved: SavedJobSubmission =
            serde_json::from_str(payload).map_err(|_| denied("job source decoding failed"))?;
        if saved.submission.run_id != run || saved.digest()? != digest {
            return Err(denied("job source identity changed"));
        }
        self.submission(&saved.submission)
    }

    pub(crate) fn mailbox(&self, digest: &str, payload: &str) -> Result<(), Error> {
        let envelope: MailEnvelope =
            serde_json::from_str(payload).map_err(|_| denied("mailbox source decoding failed"))?;
        if envelope.fingerprint()? != digest {
            return Err(denied("mailbox source identity changed"));
        }
        match &envelope.input {
            MailInput::PeerMedia { offer } => self.reference(offer.reference()),
            MailInput::Interject { message } | MailInput::FollowUp { message } => {
                self.parts(&message.attachments)
            }
            MailInput::Tool { .. } => Ok(()), // native tool args are not original source receipts
        }
    }

    pub(crate) fn session(&self, id: &str, digest: &str, payload: &str) -> Result<(), Error> {
        let op: SessionOperation = serde_json::from_str(payload)
            .map_err(|_| denied("session operation decoding failed"))?;
        let request_digest = if op.receipt.operation == "session.turn" {
            crate::system::content_digest(&("session.turn", &op.receipt.session_id, &op.request))?
        } else {
            crate::system::content_digest(&(&op.receipt.operation, &op.request))?
        };
        if op.receipt.command_id != id
            || crate::system::content_digest(&op)? != digest
            || op.receipt.request_digest != request_digest
        {
            return Err(denied("session operation identity changed"));
        }
        if op
            .prepared
            .as_ref()
            .and_then(|p| p.branch.as_ref())
            .is_some_and(|branch| {
                branch
                    .messages
                    .iter()
                    .any(|m| matches!(m, Message::Opaque { .. }))
            })
        {
            return Err(denied("unresolved opaque branch source"));
        }
        if session_references(&op)?.contains(self.id) {
            return Err(denied("retained session or branch source"));
        }
        Ok(())
    }

    pub(crate) fn stage(
        &self,
        incarnation: &str,
        id: &str,
        digest: &str,
        payload: &str,
    ) -> Result<(), Error> {
        let stage: MediaStage = serde_json::from_str(payload)
            .map_err(|_| denied("media source catalog decoding failed"))?;
        stage.validate_for(stage.ticket())?;
        if stage.ticket().authority() != self.authority
            || stage.ticket().incarnation().as_str() != incarnation
            || stage.ticket().reference_id() != id
            || crate::system::content_digest(&stage)? != digest
        {
            return Err(denied("media source catalog identity changed"));
        }
        if stage
            .ticket()
            .view()
            .is_some_and(|view| view.parent_id == self.id)
        {
            return Err(denied("retained derived-media producer"));
        }
        Ok(())
    }
}

fn add_reference(ids: &mut BTreeSet<String>, reference: &MediaReference) -> Result<(), Error> {
    reference.validate()?;
    ids.insert(reference.id().to_owned());
    if let Some(view) = reference.view() {
        ids.insert(view.parent_id.clone());
    }
    Ok(())
}
fn add_parts(ids: &mut BTreeSet<String>, parts: &[InputPart]) -> Result<(), Error> {
    for part in parts {
        if let InputPart::Media { reference } = part {
            add_reference(ids, reference)?;
        }
    }
    Ok(())
}
fn add_managed(ids: &mut BTreeSet<String>, request: &ManagedRunRequest) -> Result<(), Error> {
    if let Some(input) = &request.input {
        add_parts(ids, &input.attachments)?;
    }
    Ok(())
}
pub(crate) fn session_references(op: &SessionOperation) -> Result<BTreeSet<String>, Error> {
    let mut ids = BTreeSet::new();
    if let Some(prepared) = &op.prepared {
        add_managed(&mut ids, &prepared.request)?;
        prepared.submission.validate()?;
        if let Some(input) = &prepared.submission.input {
            add_parts(&mut ids, &input.attachments)?;
        }
        if let Some(branch) = &prepared.branch {
            for message in &branch.messages {
                for reference in super::message_media_references(message)? {
                    add_reference(&mut ids, &reference)?;
                }
            }
        }
    }
    let decode = |_: serde_json::Error| denied("session operation request is not covered");
    let start = match op.receipt.operation.as_str() {
        "session.start" => {
            Some(serde_json::from_value::<SessionStart>(op.request.clone()).map_err(decode)?)
        }
        "session.fork" | "session.rewind" => Some(
            serde_json::from_value::<SessionFork>(op.request.clone())
                .map_err(decode)?
                .start,
        ),
        "session.turn" => {
            let request: SessionTurnRequest =
                serde_json::from_value(op.request.clone()).map_err(decode)?;
            let SessionTurnInput::New { input, .. } = request.turn;
            add_parts(&mut ids, &input.attachments)?;
            None
        }
        _ => {
            // Known non-input session mutations carry no native attachments.
            let _: SessionCommand = serde_json::from_value(op.request.clone()).map_err(decode)?;
            None
        }
    };
    if let Some(start) = start {
        let request: ManagedRunRequest =
            serde_json::from_str(&start.request_json).map_err(decode)?;
        add_managed(&mut ids, &request)?;
    }
    Ok(ids)
}

fn outcome_evidence(outcome: &crate::RunOutcome) -> Result<CheckpointMediaEvidence, Error> {
    let state = match outcome {
        crate::RunOutcome::Completed { state, .. }
        | crate::RunOutcome::Paused { state, .. }
        | crate::RunOutcome::Cancelled { state }
        | crate::RunOutcome::BudgetExceeded { state } => state,
    };
    CheckpointMediaEvidence::observe_state(0, state)
}
fn evidence_ids(evidence: CheckpointMediaEvidence) -> BTreeSet<String> {
    let mut ids = evidence.derived_parent_ids;
    ids.extend(
        evidence
            .references
            .into_iter()
            .map(|p| p.reference.id().to_owned()),
    );
    ids
}
pub(crate) fn outcome_references(outcome: &crate::RunOutcome) -> Result<BTreeSet<String>, Error> {
    outcome_evidence(outcome).map(evidence_ids)
}
fn tool_result_references(
    _call_id: &str,
    result: &serde_json::Value,
    is_error: bool,
) -> Result<BTreeSet<String>, Error> {
    let mut ids = BTreeSet::new();
    if !is_error {
        for block in super::tool_model_blocks(result)
            .into_iter()
            .flatten()
            .filter(|b| super::is_media_block(b))
        {
            add_reference(&mut ids, &super::media_block_reference(block)?)?;
        }
    }
    Ok(ids)
}
pub(crate) fn tool_evidence_references(
    saved: &crate::runtime_contract::SavedToolEvidence,
) -> Result<BTreeSet<String>, Error> {
    tool_result_references(
        &saved.receipt.call.id,
        &saved.receipt.result,
        saved.receipt.is_error,
    )
}
pub(crate) fn event_references(event: &crate::events::RunEvent) -> Result<BTreeSet<String>, Error> {
    match event {
        crate::events::RunEvent::ToolCompleted {
            call_id,
            result,
            is_error,
        } => tool_result_references(call_id, result, *is_error),
        _ => Ok(BTreeSet::new()),
    }
}
pub(crate) fn action_references(
    action: &crate::runtime_contract::ManagedAction,
) -> Result<BTreeSet<String>, Error> {
    use crate::runtime_contract::RunCommand;
    match &action.command {
        RunCommand::ReconcileRootTool { receipt } => {
            tool_result_references(&receipt.call.id, &receipt.result, receipt.is_error)
        }
        RunCommand::ReconcileChild { receipt } => {
            tool_result_references(&receipt.call.id, &receipt.result, receipt.is_error)
        }
        RunCommand::ReconcileModel { receipt } => {
            let mut ids = BTreeSet::new();
            if let crate::governance::ModelReconciliationResult::Completed { response } =
                &receipt.result
            {
                for message in &response.messages {
                    for reference in super::message_media_references(message)? {
                        add_reference(&mut ids, &reference)?;
                    }
                }
            }
            Ok(ids)
        }
        _ => Ok(BTreeSet::new()),
    }
}
impl Candidate<'_> {
    pub(crate) fn reconciliation(
        &self,
        key: &str,
        root: &str,
        child: &str,
        call: &str,
        digest: Option<&str>,
        payload: &str,
    ) -> Result<(), Error> {
        use crate::runtime_contract::{SavedToolEvidence, tool_evidence_key};
        let saved: SavedToolEvidence =
            serde_json::from_str(payload).map_err(|_| denied("tool evidence decoding failed"))?;
        if saved.receipt.child_run_id != child
            || saved.receipt.call.id != call
            || saved.receipt.model_sequence != saved.model_sequence
            || key != tool_evidence_key(root, child, saved.model_sequence, call)
            || digest
                .is_some_and(|d| crate::system::content_digest(&saved).ok().as_deref() != Some(d))
        {
            return Err(denied("tool evidence identity changed"));
        }
        if tool_evidence_references(&saved)?.contains(self.id) {
            return Err(denied("retained tool reconciliation evidence"));
        }
        Ok(())
    }
    pub(crate) fn run(&self, id: &str, payload: &str) -> Result<(), Error> {
        let record: crate::history::ExecutionRecord =
            serde_json::from_str(payload).map_err(|_| denied("run outcome decoding failed"))?;
        if record.run_id != id {
            return Err(denied("run outcome identity changed"));
        }
        if let Some(outcome) = record.outcome.as_ref() {
            self.outcome(outcome)?;
        }
        Ok(())
    }
    fn outcome(&self, outcome: &crate::RunOutcome) -> Result<(), Error> {
        let evidence = outcome_evidence(outcome)?;
        if evidence.opaque_positions || evidence_ids(evidence).contains(self.id) {
            return Err(denied("retained or unresolved run outcome"));
        }
        Ok(())
    }
    pub(crate) fn action(
        &self,
        id: &str,
        digest: &str,
        payload: &str,
        result: Option<&str>,
    ) -> Result<(), Error> {
        let action: crate::runtime_contract::ManagedAction = serde_json::from_str(payload)
            .map_err(|_| denied("management source decoding failed"))?;
        if action.command_id != id
            || crate::runtime_contract::managed_action_digest(&action)? != digest
        {
            return Err(denied("management source identity changed"));
        }
        if action_references(&action)?.contains(self.id) {
            return Err(denied("retained reconciliation input"));
        }
        if let Some(result) = result {
            let result: crate::runtime_contract::SavedActionResult =
                serde_json::from_str(result)
                    .map_err(|_| denied("management outcome decoding failed"))?;
            if let Some(outcome) = result.outcome.as_ref() {
                self.outcome(outcome)?;
            }
        } else {
            return Err(denied("unresolved management command"));
        }
        Ok(())
    }
    pub(crate) fn event(&self, envelope: &crate::events::EventEnvelope) -> Result<(), Error> {
        if envelope.version != 1 || envelope.cursor == 0 {
            return Err(denied("event evidence identity changed"));
        }
        if event_references(&envelope.event)?.contains(self.id) {
            return Err(denied("retained event media evidence"));
        }
        Ok(())
    }
}
