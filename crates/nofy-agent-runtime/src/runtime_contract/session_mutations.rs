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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation_error: Option<SessionError>,
}
impl SessionAdmissionIntent {
    pub fn validate_evaluation(&self) -> Result<(), Error> {
        if let Some(error) = &self.evaluation_error
            && (self.proposal.is_some()
                || !matches!(
                    error.code.as_str(),
                    "policy_invalid" | "policy_evaluation_unconfirmed"
                )
                || error.message.is_empty()
                || error.message.len() > 16384)
        {
            return Err(Error::Checkpoint(
                "invalid session evaluation evidence".into(),
            ));
        }
        Ok(())
    }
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
    /// Persist a failed evaluation and prevent dispatch atomically; never
    /// fabricate a policy decision. Older external stores may opt out.
    async fn persist_session_admission_fault(
        &self,
        _original: SessionAdmissionIntent,
        _fault: SessionError,
    ) -> Result<(), Error> {
        Err(Error::PolicyEvaluation {
            message: "storage cannot persist policy evaluation evidence".into(),
            safe_to_retry: false,
        })
    }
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

/// The same reference may occur repeatedly in an admitted history; validate
/// each exact identity once at fork admission, without inspecting raw bytes.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn branch_media_references(
    messages: &[Message],
) -> Result<Vec<crate::media::MediaReference>, Error> {
    let mut references = std::collections::BTreeMap::new();
    for message in messages {
        for reference in crate::media::message_media_references(message)? {
            if references
                .insert(reference.id().to_owned(), reference.clone())
                .is_some_and(|old| old != reference)
            {
                return Err(Error::Checkpoint(
                    "conflicting media references in fork history".into(),
                ));
            }
        }
    }
    Ok(references.into_values().collect())
}

/// Missing required view is a nonmatch before prefix validation. A malformed
/// authoritative operation is an error; neither result grants access.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn branch_media_seed_for_view<'a>(
    operation: &'a SessionOperation,
    reference: &crate::media::MediaReference,
    required_view: bool,
) -> Result<Option<&'a SessionBranchSeed>, Error> {
    let seed = operation
        .prepared
        .as_ref()
        .and_then(|p| p.branch.as_ref())
        .ok_or_else(|| {
            Error::Checkpoint("media source is outside the reader's branch lineage".into())
        })?;
    if required_view
        && !branch_media_references(&seed.messages)?
            .iter()
            .any(|r| r == reference)
    {
        return Ok(None);
    }
    Ok(Some(seed))
}

/// The exact presented view is required only at the fork turn; prior turns
/// inherit the already-proven prefix, later turns are outside the branch.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn branch_media_origin_matches(
    messages: &[Message],
    origin_sequence: u64,
    fork_sequence: u64,
    required_view: Option<(usize, &str)>,
) -> Result<bool, Error> {
    if origin_sequence == fork_sequence
        && let Some((index, digest)) = required_view
    {
        let Some(view) = messages.get(index) else {
            return Ok(false);
        };
        if crate::system::content_digest(view)? != digest {
            return Ok(false);
        }
    }
    Ok(origin_sequence <= fork_sequence)
}

/// Prove a reference was in the exact committed, copied prefix, not merely
/// present somewhere in a parent session. Existing branch receipts are the
/// authority; this does not create another durable schema or grant type.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn verify_branch_media_prefix(
    target: &SessionBinding,
    operation: &SessionOperation,
    source: &crate::history::ExecutionRecord,
    reference: &crate::media::MediaReference,
) -> Result<(), Error> {
    use crate::{Checkpoint, RunState, system::content_digest};
    let invalid = || Error::Checkpoint("media is not in the exact committed branch prefix".into());
    let branch = target.branch.as_ref().ok_or_else(invalid)?;
    let prep = operation.prepared.as_ref().ok_or_else(invalid)?;
    let seed = prep.branch.as_ref().ok_or_else(invalid)?;
    let requested_source: ForkSource = serde_json::from_value(
        operation
            .request
            .get("source")
            .cloned()
            .ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    if branch.protocol != "nofy.session-branch/v1"
        || branch.session_id != target.session.id
        || branch.root_run_id != target.session.root_run_id
        || branch.command_id != operation.receipt.command_id
        || operation.receipt.session_id != target.session.id
        || operation.receipt.run_id.as_deref() != Some(branch.root_run_id.as_str())
        || operation.receipt.phase != "applied"
        || !matches!(
            operation.receipt.operation.as_str(),
            "session.fork" | "session.rewind"
        )
        || prep.submission.run_id != branch.root_run_id
        || prep.submission.thread_key() != target.thread_key
        || (SavedJobSubmission {
            submission: prep.submission.clone(),
        })
        .digest()?
            != target.submission_digest
        || branch.parent_session_id != seed.source.source_session_id
        || branch.source_run_id != seed.source.source_run_id
        || branch.source_revision != seed.source.expected_source_revision
        || serde_json::to_value(&requested_source).map_err(|_| invalid())?
            != serde_json::to_value(&seed.source).map_err(|_| invalid())?
        || seed.execution_digest != branch.source_execution_digest
        || content_digest(source)? != branch.source_execution_digest
        || branch.through_message != seed.messages.len()
    {
        return Err(invalid());
    }
    let copied = branch_history(source, seed.source.through_message)?;
    if copied != seed.messages
        || !branch_media_references(&copied)?
            .iter()
            .any(|exact| exact == reference)
        || content_digest(&Checkpoint {
            version: 1,
            revision: 0,
            composition: seed.composition.clone(),
            state: RunState {
                messages: copied,
                ..Default::default()
            },
        })? != branch.seed_digest
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn branch_history(
    record: &crate::history::ExecutionRecord,
    through: Option<usize>,
) -> Result<Vec<crate::Message>, Error> {
    let state = match record
        .outcome
        .as_ref()
        .ok_or_else(|| Error::Checkpoint("fork source outcome missing".into()))?
    {
        crate::RunOutcome::Completed { state, .. }
        | crate::RunOutcome::Paused { state, .. }
        | crate::RunOutcome::Cancelled { state }
        | crate::RunOutcome::BudgetExceeded { state } => state,
    };
    if state.has_pending_work() {
        return Err(Error::Checkpoint(
            "fork cannot copy unresolved effects".into(),
        ));
    }
    let end = through.unwrap_or(state.messages.len());
    if end == 0 || end > state.messages.len() {
        return Err(Error::Composition(
            "fork message boundary is outside history".into(),
        ));
    }
    let messages = state
        .messages
        .get(..end)
        .ok_or_else(|| Error::Composition("fork message boundary is outside history".into()))?
        .to_vec();
    if opaque_turn_boundary(&state.messages, end)? {
        // Native calls can live entirely inside Opaque messages. The closed
        // source proves their effects settled; never parse provider internals.
        return Ok(messages);
    }
    let mut pending = std::collections::BTreeSet::new();
    for message in &messages {
        match message {
            crate::Message::Assistant { tool_calls, .. } => {
                if !pending.is_empty() {
                    return Err(Error::Composition(
                        "rewind crosses unresolved tool calls".into(),
                    ));
                }
                for call in tool_calls {
                    if !pending.insert(call.id.clone()) {
                        return Err(Error::Composition(
                            "duplicate tool call in branch history".into(),
                        ));
                    }
                }
            }
            crate::Message::Tool { call_id, .. } => {
                if !pending.remove(call_id) {
                    return Err(Error::Composition(
                        "rewind has a tool result without its call".into(),
                    ));
                }
            }
            crate::Message::Opaque { .. } => {}
            _ if !pending.is_empty() => {
                return Err(Error::Composition(
                    "rewind interrupts a tool call/result group".into(),
                ));
            }
            _ => {}
        }
    }
    if !pending.is_empty() {
        return Err(Error::Composition(
            "rewind boundary leaves tool calls without results".into(),
        ));
    }
    Ok(messages)
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
fn opaque_turn_boundary(messages: &[crate::Message], end: usize) -> Result<bool, Error> {
    let opaque = messages
        .get(..end)
        .unwrap_or(&[])
        .iter()
        .any(|m| matches!(m, crate::Message::Opaque { .. }));
    if opaque
        && let Some(next) = messages.get(end)
        && !matches!(
            next,
            crate::Message::User { .. } | crate::Message::UserParts { .. }
        )
    {
        return Err(Error::Composition(
            "opaque native history can only be rewound at a completed user-turn boundary".into(),
        ));
    }
    Ok(opaque)
}

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
mod native_history_boundaries {
    use super::*;
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    #[test]
    fn media_fork_sequence_only_checks_presented_view_at_the_cut() {
        let messages = vec![Message::User {
            content: "presented".into(),
        }];
        let digest = crate::system::content_digest(&messages[0]).unwrap();
        for (origin, expected) in [(4, true), (5, true), (6, false)] {
            assert_eq!(
                branch_media_origin_matches(&messages, origin, 5, Some((0, &digest))).unwrap(),
                expected
            );
        }
        assert!(branch_media_origin_matches(&messages, 4, 5, Some((7, "wrong"))).unwrap());
        assert!(!branch_media_origin_matches(&messages, 5, 5, Some((7, &digest))).unwrap());
        assert!(!branch_media_origin_matches(&messages, 5, 5, Some((0, "wrong"))).unwrap());
        assert!(branch_media_origin_matches(&messages, 5, 5, None).unwrap());
    }

    #[test]
    fn opaque_turns_are_preserved_whole_without_guessing_their_native_calls() {
        use crate::Message;
        let messages = vec![
            Message::System {
                content: "system".into(),
            },
            Message::User {
                content: "first".into(),
            },
            Message::Opaque {
                provider: "declared.protocol".into(),
                value: serde_json::json!({"sealed": "native tool call"}),
            },
            Message::Tool {
                call_id: "native-call".into(),
                content: "actual result".into(),
                is_error: false,
            },
            Message::Opaque {
                provider: "declared.protocol".into(),
                value: serde_json::json!({"sealed": "native answer"}),
            },
            Message::User {
                content: "second".into(),
            },
            Message::Assistant {
                content: "answer".into(),
                tool_calls: vec![],
            },
        ];
        assert!(!opaque_turn_boundary(&messages, 2).unwrap());
        for end in [3, 4] {
            assert!(opaque_turn_boundary(&messages, end).is_err());
        }
        assert!(opaque_turn_boundary(&messages, 5).unwrap());
        assert!(opaque_turn_boundary(&messages, messages.len()).unwrap());
    }
}
