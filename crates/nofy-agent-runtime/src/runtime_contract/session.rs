//! Session lifecycle, branch, revision, policy and idempotent command contracts.
use super::JobStatus;
use crate::{
    Error,
    interjection::PendingInterjection,
    session_policy::{self as policy, Labels},
    system::bounded_name,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionPinMode {
    #[default]
    FollowActive,
    Pinned {
        release: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRequest {
    pub id: String,
    pub root_run_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRecord {
    pub protocol: String,
    pub id: String,
    pub root_run_id: String,
    pub budget_root_run_id: String,
    pub agent_name: String,
    pub thread_id: String,
    pub system: String,
    pub program: String,
    pub release: String,
    #[serde(default)]
    pub pin_mode: SessionPinMode,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionView {
    pub session: SessionRecord,
    pub active_run_id: Option<String>,
}

/// A durable admitted member of a session (root enrollment or fenced
/// execution begin), not a list entry for every attempted submission.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionTurn {
    pub sequence: u64,
    pub run_id: String,
    pub submission_digest: String,
    pub admitted_at_ms: u64,
    pub status: JobStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionTurnInput {
    New {
        run_id: String,
        input: PendingInterjection<crate::InputPart>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionTurnRequest {
    pub command_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<String>,
    #[serde(default)]
    pub expected_source_revision: u64,
    pub turn: SessionTurnInput,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkSource {
    pub source_session_id: String,
    pub expected_source_session_revision: String,
    pub source_run_id: String,
    #[serde(default)]
    pub expected_source_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_message: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionFork {
    pub start: SessionStart,
    pub source: ForkSource,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionBranch {
    pub protocol: String,
    pub session_id: String,
    pub parent_session_id: String,
    pub source_run_id: String,
    pub source_revision: u64,
    pub through_message: usize,
    pub source_execution_digest: String,
    pub seed_digest: String,
    pub command_id: String,
    pub root_run_id: String,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionState {
    pub session_id: String,
    pub session_revision: String,
    pub policy_revision: String,
    pub display_name: Option<String>,
    pub labels: Labels,
    pub lifecycle: String,
    pub archived: bool,
    pub busy: bool,
    pub has_queued_input: bool,
    pub root_run_id: String,
    pub budget_root_run_id: String,
    pub thread_id: String,
    pub system: String,
    pub program: String,
    pub release: String,
    pub active_run_id: Option<String>,
    pub policy: Option<policy::Identity>,
    pub native_view_json: String,
}

impl SessionState {
    pub fn summary(&self) -> policy::Summary {
        policy::Summary {
            session_id: self.session_id.clone(),
            session_revision: self.session_revision.clone(),
            policy_revision: self.policy_revision.clone(),
            display_name: self.display_name.clone(),
            labels: self.labels.clone(),
            lifecycle: self.lifecycle.clone(),
            archived: self.archived,
            busy: self.busy,
            has_queued_input: self.has_queued_input,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySelection {
    pub release: String,
    pub module: crate::registry::ModuleRef,
}

fn present_name<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionChange {
    Metadata {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_name"
        )]
        display_name: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        labels: Option<Labels>,
    },
    Close,
    Reopen,
    Archive,
    Unarchive,
    Reconfigure {
        source_run_id: String,
        #[serde(default = "zero_revision")]
        expected_source_revision: String,
        policy: PolicySelection,
    },
    SetPinMode {
        pin_mode: SessionPinMode,
    },
}

fn zero_revision() -> String {
    "0".into()
}

impl SessionChange {
    pub fn operation(&self) -> &'static str {
        match self {
            Self::Metadata { .. } => "session.metadata",
            Self::Close => "session.close",
            Self::Reopen => "session.reopen",
            Self::Archive => "session.archive",
            Self::Unarchive => "session.unarchive",
            Self::Reconfigure { .. } => "session.reconfigure",
            Self::SetPinMode { .. } => "session.pin_mode",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCommand {
    pub session_id: String,
    pub command_id: String,
    pub expected_session_revision: String,
    pub change: SessionChange,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPlan {
    pub session_id: String,
    pub expected_session_revision: String,
    pub change: SessionChange,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPlanView {
    pub session_id: String,
    pub expected_session_revision: String,
    pub change: SessionChange,
    pub applicable: bool,
    pub blocking_reasons: Vec<String>,
    pub proposal: Option<policy::Proposal>,
    pub policy: Option<policy::Identity>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionReceipt {
    pub session_id: String,
    pub command_id: String,
    pub operation: String,
    pub request_digest: String,
    pub phase: String,
    pub session_revision: Option<String>,
    pub policy_revision: Option<String>,
    pub session: Option<SessionState>,
    pub run_id: Option<String>,
    pub error: Option<SessionError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRoute {
    pub system: String,
    pub release: String,
    pub program: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub labels: Labels,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRouteView {
    pub status: String,
    pub selected_session_id: Option<String>,
    pub candidates: Vec<policy::Summary>,
    pub policy: Option<policy::Identity>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStart {
    pub session_id: String,
    pub command_id: String,
    pub expected_session_revision: (),
    pub request_json: String,
    #[serde(default)]
    pub labels: Labels,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPolicyEpoch {
    pub policy_revision: u64,
    pub binding_digest: String,
}

// Immutable serialized session binding and profile; native backends validate
// their indexed projections and origin receipt in the owning transaction.
impl SessionPinMode {
    pub fn column_value(&self) -> String {
        match self {
            Self::FollowActive => "follow_active".into(),
            Self::Pinned { release } => format!("pinned:{release}"),
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::FollowActive => Ok(()),
            Self::Pinned { release } => bounded_name(release),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionProfile {
    pub protocol: String,
    pub session_id: String,
    pub revision: u64,
    pub policy_revision: u64,
    pub display_name: Option<String>,
    pub labels: Labels,
    pub lifecycle: String,
    pub archived: bool,
    pub policy: Option<policy::Frozen>,
    #[serde(default)]
    pub last_policy_command: Option<String>,
    pub idle_since_ms: Option<u64>,
}

impl SessionProfile {
    pub fn new(session_id: &str, policy: Option<policy::Frozen>, labels: Labels) -> Self {
        Self {
            protocol: "nofy.session-profile/v1".into(),
            session_id: session_id.to_owned(),
            revision: 0,
            policy_revision: 0,
            display_name: None,
            labels,
            lifecycle: "open".into(),
            archived: false,
            policy,
            last_policy_command: None,
            idle_since_ms: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionBinding {
    pub session: SessionRecord,
    pub thread_key: String,
    pub submission_digest: String,
    pub composition_digest: String,
    pub snapshot_digest: String,
    pub profile: SessionProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<SessionBranch>,
}

pub fn validate_session_labels(value: &Labels) -> Result<(), Error> {
    if value.len() > 256
        || value.iter().any(|(k, v)| {
            k.is_empty() || k.len() > 1024 || v.len() > 4096 || k.chars().any(char::is_control)
        })
    {
        return Err(Error::Composition("invalid session labels".into()));
    }
    Ok(())
}

impl SessionProfile {
    pub fn ensure_open(&self) -> Result<(), Error> {
        if self.lifecycle != "open" {
            return Err(Error::Composition("session_closed".into()));
        }
        if self.archived {
            return Err(Error::Composition("session_archived".into()));
        }
        Ok(())
    }
}
impl SessionBinding {
    pub fn view(&self, active_run_id: Option<String>) -> SessionView {
        SessionView {
            session: self.session.clone(),
            active_run_id,
        }
    }
    pub fn state(
        &self,
        active_run_id: Option<String>,
        busy: bool,
        pending: bool,
    ) -> Result<SessionState, Error> {
        let p = &self.profile;
        let native = self.view(active_run_id.clone());
        Ok(SessionState {
            session_id: p.session_id.clone(),
            session_revision: p.revision.to_string(),
            policy_revision: p.policy_revision.to_string(),
            display_name: p.display_name.clone(),
            labels: p.labels.clone(),
            lifecycle: p.lifecycle.clone(),
            archived: p.archived,
            busy,
            has_queued_input: pending,
            root_run_id: self.session.root_run_id.clone(),
            budget_root_run_id: self.session.budget_root_run_id.clone(),
            thread_id: self.session.thread_id.clone(),
            system: self.session.system.clone(),
            program: self.session.program.clone(),
            release: self.session.release.clone(),
            active_run_id,
            policy: p.policy.as_ref().map(|f| f.identity.clone()),
            native_view_json: serde_json::to_string(&native)
                .map_err(|e| Error::Checkpoint(format!("session view encoding: {e}")))?,
        })
    }
}
pub fn exact_session_revision(value: &str) -> Result<u64, Error> {
    let n = value
        .parse::<u64>()
        .map_err(|_| Error::Composition("invalid exact session revision".into()))?;
    if n.to_string() != value {
        return Err(Error::Composition("noncanonical session revision".into()));
    }
    Ok(n)
}
pub fn session_policy_input(
    phase: policy::Phase,
    p: Option<&SessionProfile>,
    summary: Option<policy::Summary>,
    session_id: Option<String>,
    request_digest: String,
    labels: Labels,
    now: u64,
) -> policy::Input {
    policy::Input {
        protocol: "nofy.session-policy/v1".into(),
        phase,
        now_ms: now.to_string(),
        idle_since_ms: p.and_then(|p| p.idle_since_ms.map(|n| n.to_string())),
        session: summary,
        request: policy::Request {
            session_id,
            request_digest,
            labels,
        },
        candidates: vec![],
        parameters_json: "null".into(),
    }
}
