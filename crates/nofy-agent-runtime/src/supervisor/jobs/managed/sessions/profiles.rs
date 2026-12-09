//! Mutable session metadata consolidated directly onto `agent_runtime_sessions`.
use super::*;
use crate::session_policy::{self as policy, Labels};
pub(in crate::supervisor) mod admission;
pub(super) mod commands;
mod queries;
mod start;
pub use commands::{
    PolicySelection as SessionPolicySelection, SessionChange, SessionCommand,
    SessionError as SessionCommandError, SessionPlan, SessionPlanView, SessionReceipt,
};
pub use queries::{SessionRoute, SessionRouteView};
pub use start::SessionStart;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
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

impl Profile {
    pub(super) fn new(session_id: &str, policy: Option<policy::Frozen>, labels: Labels) -> Self {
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

pub(super) fn verify_profile(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
) -> Result<(), Error> {
    let value = &binding.profile;
    if value.protocol != "nofy.session-profile/v1"
        || value.session_id != binding.session.id
        || !matches!(value.lifecycle.as_str(), "open" | "closed")
    {
        return Err(Error::Checkpoint("session profile identity changed".into()));
    }
    if value.policy_revision == 0 {
        let expected = if let Some(branch) = &binding.branch {
            if branch.protocol != "nofy.session-branch/v1"
                || branch.session_id != binding.session.id
                || branch.root_run_id != binding.session.root_run_id
            {
                return Err(Error::Checkpoint(
                    "session branch lineage identity changed".into(),
                ));
            }
            let op = commands::operation(tx, &branch.command_id)?
                .ok_or_else(|| Error::Checkpoint("session branch start command missing".into()))?;
            if op.receipt.session_id != value.session_id
                || !matches!(
                    op.receipt.operation.as_str(),
                    "session.fork" | "session.rewind"
                )
                || !matches!(op.receipt.phase.as_str(), "prepared" | "applied")
            {
                return Err(Error::Checkpoint(
                    "session branch start receipt changed".into(),
                ));
            }
            let prepared = op
                .prepared
                .as_ref()
                .ok_or_else(|| Error::Checkpoint("session branch start policy missing".into()))?;
            let seed = prepared
                .branch
                .as_ref()
                .ok_or_else(|| Error::Checkpoint("session branch seed missing".into()))?;
            if serde_json::to_value(&prepared.policy).map_err(db_error)?
                != serde_json::to_value(&seed.policy).map_err(db_error)?
            {
                return Err(Error::Checkpoint(
                    "initial session policy origin changed".into(),
                ));
            }
            seed.policy.clone()
        } else {
            let (_, _, saved, _) = load(tx, &binding.session.root_run_id)?
                .ok_or_else(|| Error::Checkpoint("session origin missing".into()))?;
            let origin_release = read_request(tx, &binding.session.root_run_id)?
                .map(|r| r.release)
                .unwrap_or_else(|| binding.session.release.clone());
            policy::agent_snapshot(&saved.submission.snapshot)
                .map(|s| policy::Frozen::from_snapshot(s, &origin_release))
                .transpose()?
                .flatten()
        };
        if serde_json::to_value(&expected).map_err(db_error)?
            != serde_json::to_value(&value.policy).map_err(db_error)?
            || value.last_policy_command.is_some()
        {
            return Err(Error::Checkpoint(
                "initial session policy origin changed".into(),
            ));
        }
    } else {
        let id = value
            .last_policy_command
            .as_ref()
            .ok_or_else(|| Error::Checkpoint("session policy command missing".into()))?;
        let op = commands::operation(tx, id)?
            .ok_or_else(|| Error::Checkpoint("session policy receipt missing".into()))?;
        let expected = value.policy.as_ref().map(|p| &p.identity);
        if op.receipt.phase != "applied"
            || op.receipt.operation != "session.reconfigure"
            || op.receipt.session_id != value.session_id
            || op.receipt.policy_revision.as_deref()
                != Some(value.policy_revision.to_string().as_str())
            || serde_json::to_value(expected).map_err(db_error)?
                != serde_json::to_value(op.receipt.session.as_ref().and_then(|s| s.policy.as_ref()))
                    .map_err(db_error)?
        {
            return Err(Error::Checkpoint(
                "session policy reconfiguration receipt changed".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn state(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
) -> Result<SessionState, Error> {
    let p = &binding.profile;
    let owner: Option<String> = tx
        .query_row(
            "SELECT active_run FROM agent_runtime_threads WHERE key = ?1 AND active_run != ''",
            [&binding.thread_key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let busy: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM agent_runtime_runs r
                JOIN agent_runtime_threads t ON t.active_run = r.id
                WHERE t.key = ?1
                  AND t.active_run != ''
                  AND json_extract(r.payload, '$.status') IN ('running', 'paused')
             )",
            [&binding.thread_key],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    let pending: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM agent_runtime_jobs
                WHERE thread_key = ?1 AND status NOT IN ('closed', 'cancelled', 'abandoned')
             )",
            [&binding.thread_key],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    let native = SessionView {
        session: binding.session.clone(),
        active_run_id: owner.clone(),
    };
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
        root_run_id: binding.session.root_run_id.clone(),
        budget_root_run_id: binding.session.budget_root_run_id.clone(),
        thread_id: binding.session.thread_id.clone(),
        system: binding.session.system.clone(),
        program: binding.session.program.clone(),
        release: binding.session.release.clone(),
        active_run_id: owner,
        policy: p.policy.as_ref().map(|f| f.identity.clone()),
        native_view_json: serde_json::to_string(&native).map_err(db_error)?,
    })
}

pub(super) fn open(p: &Profile) -> Result<(), Error> {
    if p.lifecycle != "open" {
        return Err(Error::Composition("session_closed".into()));
    }
    if p.archived {
        return Err(Error::Composition("session_archived".into()));
    }
    Ok(())
}

pub(super) fn idle(tx: &rusqlite::Transaction<'_>, binding: &Binding) -> Result<(), Error> {
    let s = state(tx, binding)?;
    if s.busy || s.has_queued_input {
        return Err(Error::Checkpoint(
            "session busy: unfinished or queued work".into(),
        ));
    }
    let cp: Option<String> = tx
        .query_row(
            "SELECT payload FROM agent_runtime_checkpoints WHERE key = ?1",
            [&binding.thread_key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if let Some(cp) = cp {
        let cp: crate::Checkpoint = serde_json::from_str(&cp).map_err(db_error)?;
        if cp.state.has_pending_work() {
            return Err(Error::Checkpoint("session busy: pending effects".into()));
        }
    }
    Ok(())
}

pub(super) fn revision(value: &str) -> Result<u64, Error> {
    let n = value
        .parse::<u64>()
        .map_err(|_| Error::Composition("invalid exact session revision".into()))?;
    if n.to_string() != value {
        return Err(Error::Composition("noncanonical session revision".into()));
    }
    Ok(n)
}

pub(super) fn labels(value: &Labels) -> Result<(), Error> {
    if value.len() > 256
        || value.iter().any(|(k, v)| {
            k.is_empty() || k.len() > 1024 || v.len() > 4096 || k.chars().any(char::is_control)
        })
    {
        return Err(Error::Composition("invalid session labels".into()));
    }
    Ok(())
}

pub(super) fn make_input(
    phase: policy::Phase,
    p: Option<&Profile>,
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

impl RunSupervisor {
    pub(super) async fn evaluate_policy(
        &self,
        frozen: Option<&policy::Frozen>,
        input: policy::Input,
        registry: Option<&crate::registry::ModuleRegistry>,
    ) -> Result<policy::Proposal, Error> {
        let proposal = match frozen {
            None => policy::Proposal::allow(&input),
            Some(frozen) => {
                let registry = registry
                    .or(self.session_registry.as_deref())
                    .ok_or_else(|| policy::invalid("session policy registry required"))?;
                frozen
                    .restore(registry)?
                    .evaluate(input.clone(), tokio_util::sync::CancellationToken::new())
                    .await?
            }
        };
        proposal.validate(&input)?;
        Ok(proposal)
    }
}

impl SqliteStore {
    pub async fn session_state(&self, id: &str) -> Result<Option<SessionState>, Error> {
        bounded_name(id)?;
        let id = id.to_owned();
        self.transaction(move |tx| {
            let Some(binding) = read(tx, &id)? else {
                return Ok(None);
            };
            state(tx, &binding).map(Some)
        })
        .await
    }

    pub async fn session_states(
        &self,
        after: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<SessionState>, Error> {
        page(limit)?;
        let after = after.to_owned();
        self.transaction(move |tx| {
            let mut query = tx
                .prepare(
                    "SELECT id FROM agent_runtime_sessions
                     WHERE id > ?1 AND (?3 OR archived = 0)
                     ORDER BY id LIMIT ?2",
                )
                .map_err(db_error)?;
            let ids = query
                .query_map(params![after, limit, include_archived], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            let mut result = Vec::new();
            for id in ids {
                let binding =
                    read(tx, &id)?.ok_or_else(|| Error::Checkpoint("session missing".into()))?;
                if include_archived || !binding.profile.archived {
                    result.push(state(tx, &binding)?);
                }
            }
            Ok(result)
        })
        .await
    }
}
