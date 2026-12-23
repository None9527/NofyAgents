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
