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

pub(super) use crate::runtime_contract::SessionProfile as Profile;

pub use crate::runtime_contract::SessionState;

#[cfg(feature = "sqlite")]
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

#[cfg(feature = "sqlite")]
pub(super) fn state(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
) -> Result<SessionState, Error> {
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
    binding.state(owner, busy, pending)
}

#[cfg(feature = "sqlite")]
pub(super) fn open(p: &Profile) -> Result<(), Error> {
    p.ensure_open()
}

#[cfg(feature = "sqlite")]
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
        let cp = crate::durable::decode_checkpoint_payload(tx, &binding.thread_key, &cp)?;
        if cp.state.has_pending_work() {
            return Err(Error::Checkpoint("session busy: pending effects".into()));
        }
    }
    Ok(())
}

pub(super) fn revision(value: &str) -> Result<u64, Error> {
    crate::runtime_contract::exact_session_revision(value)
}

pub(super) fn labels(value: &Labels) -> Result<(), Error> {
    crate::runtime_contract::validate_session_labels(value)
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
    crate::runtime_contract::session_policy_input(
        phase,
        p,
        summary,
        session_id,
        request_digest,
        labels,
        now,
    )
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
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
                    .ok_or_else(|| Error::PolicyEvaluation {
                        message: "session policy registry unavailable".into(),
                        safe_to_retry: true,
                    })?;
                let policy = frozen
                    .restore(registry)
                    .map_err(|_| Error::PolicyEvaluation {
                        message: "frozen session policy could not be restored".into(),
                        safe_to_retry: true,
                    })?;
                policy
                    .evaluate(input.clone(), tokio_util::sync::CancellationToken::new())
                    .await
                    .map_err(|e| match e {
                        Error::PolicyEvaluation { .. } | Error::Cancelled => e,
                        Error::Composition(ref text) if text.starts_with("policy_invalid:") => e,
                        // A third-party evaluator may have external effects.
                        // An unclassified error is not evidence it did nothing.
                        _ => Error::PolicyEvaluation {
                            message: "policy evaluator outcome is unconfirmed".into(),
                            safe_to_retry: false,
                        },
                    })?
            }
        };
        proposal.validate(&input)?;
        Ok(proposal)
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub async fn session_state(&self, id: &str) -> Result<Option<SessionState>, Error> {
        bounded_name(id)?;
        let id = id.to_owned();
        self.read_transaction(move |tx| {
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
        self.read_transaction(move |tx| {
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
