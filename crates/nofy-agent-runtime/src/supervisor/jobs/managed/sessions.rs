//! Consolidated 3-table Session authority with Turn-Boundary Immutable Pinning
//! and Next-Turn Adoption (`follow_active` / `pinned(release)`).
use super::*;
use crate::runtime_contract::{PreparedSessionEnrollment, PreparedSessionTurn, SessionTurnBasis};
#[cfg(feature = "sqlite")]
use crate::runtime_contract::{SessionLifecycle, SessionOperation};
pub(super) mod branches;
pub(in crate::supervisor) mod profiles;
mod titles;
pub use branches::{ForkSource, SessionBranch, SessionFork};
#[cfg(feature = "sqlite")]
pub(crate) use branches::{inherited_media_candidate, verify_inherited_media};
pub use profiles::admission::SessionPolicyEpoch;
pub use profiles::{
    SessionChange, SessionCommand, SessionCommandError, SessionPlan, SessionPlanView,
    SessionPolicySelection, SessionReceipt, SessionRoute, SessionRouteView, SessionStart,
    SessionState,
};

/// Controls whether a Session's next Turn automatically adopts the active
/// system generation (`FollowActive`) or stays isolated on an explicit release
/// (`Pinned`). In-flight Turns always pin their launch release until terminal.
pub use crate::runtime_contract::SessionPinMode;

pub use crate::runtime_contract::{
    SessionRecord, SessionRequest, SessionTurn, SessionTurnInput, SessionTurnRequest, SessionView,
};

#[cfg(feature = "sqlite")]
use crate::runtime_contract::SessionBinding as Binding;

/// Pure turn-boundary compatibility check run before adopting a target release.
/// Rejects retained image history when the target model does not support
/// `image_input`, prompting the caller to `fork` or trim history.
pub fn check_history_compatibility(
    messages: &[crate::Message],
    target_capabilities: &crate::ModelCapabilities,
) -> Result<(), Error> {
    let has_image = messages.iter().any(|message| match message {
        crate::Message::UserParts { content } => content
            .iter()
            .any(|part| matches!(part, crate::InputPart::Image { .. })),
        _ => false,
    });
    if has_image && !target_capabilities.image_input {
        return Err(Error::Composition(
            "history contains image input unsupported by target release (image_input=false); fork or trim history before adopting this release".into(),
        ));
    }
    Ok(())
}

pub(in crate::supervisor) async fn check_agent_history_compatibility(
    messages: &[crate::Message],
    target: &crate::Agent,
) -> Result<(), Error> {
    check_history_compatibility(messages, &target.model_capabilities())?;
    target.validate_live_history(messages).await
}

pub async fn check_program_history_compatibility(
    messages: &[crate::Message],
    target: &crate::program::CompiledProgram,
) -> Result<(), Error> {
    if !target.snapshot.is_agent() {
        return Err(Error::Composition(
            "session turn adoption requires an Agent program".into(),
        ));
    }
    check_agent_history_compatibility(messages, &target.agent).await
}

#[cfg(feature = "sqlite")]
fn page(limit: usize) -> Result<(), Error> {
    if !(1..=256).contains(&limit) {
        return Err(Error::Composition(
            "session page limit must be 1..=256".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
fn policy_json_column(profile: &profiles::Profile) -> Result<Option<String>, Error> {
    profile
        .policy
        .as_ref()
        .map(|policy| serde_json::to_string(policy).map_err(db_error))
        .transpose()
}

#[cfg(feature = "sqlite")]
fn read(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<Option<Binding>, Error> {
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        u64,
        String,
        bool,
        Option<String>,
        String,
        Option<String>,
        String,
        String,
    );
    let row: Option<Row> = tx
        .query_row(
            "SELECT
                thread_key, active_release, pin_mode, parent_session_id,
                fork_turn_id, fork_msg_idx, revision, lifecycle, archived,
                display_name, labels, policy_json, digest, payload
             FROM agent_runtime_sessions
             WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                ))
            },
        )
        .optional()
        .map_err(db_error)?;
    row.map(
        |(
            key,
            active_release,
            pin_mode,
            parent_session_id,
            fork_turn_id,
            fork_msg_idx,
            revision,
            lifecycle,
            archived,
            display_name,
            labels_json,
            policy_json,
            hash,
            payload,
        )| {
            let binding: Binding = serde_json::from_str(&payload).map_err(db_error)?;
            let s = &binding.session;
            let p = &binding.profile;
            let expected_labels = serde_json::to_string(&p.labels).map_err(db_error)?;
            let expected_policy = policy_json_column(p)?;
            let expected_fork_idx = binding
                .branch
                .as_ref()
                .map(|b| i64::try_from(b.through_message).map_err(db_error))
                .transpose()?;
            if s.protocol != "nofy.session/v1"
                || s.id != id
                || key != binding.thread_key
                || key != crate::state::checkpoint_key(&s.agent_name, &s.thread_id)
                || s.budget_root_run_id != s.root_run_id
                || active_release != s.release
                || pin_mode != s.pin_mode.column_value()
                || parent_session_id.as_deref()
                    != binding
                        .branch
                        .as_ref()
                        .map(|b| b.parent_session_id.as_str())
                || fork_turn_id.as_deref()
                    != binding.branch.as_ref().map(|b| b.source_run_id.as_str())
                || fork_msg_idx != expected_fork_idx
                || revision != p.revision
                || lifecycle != p.lifecycle
                || archived != p.archived
                || display_name != p.display_name
                || labels_json != expected_labels
                || policy_json != expected_policy
                || content_digest(&binding)? != hash
            {
                return Err(Error::Checkpoint("session identity changed".into()));
            }
            let (_, original, saved, _) = load(tx, &s.root_run_id)?
                .ok_or_else(|| Error::Checkpoint("session origin job missing".into()))?;
            if original != binding.submission_digest
                || saved.submission.thread_key() != key
                || saved.submission.composition_digest != binding.composition_digest
                || content_digest(&saved.submission.snapshot)? != binding.snapshot_digest
            {
                return Err(Error::Checkpoint("session origin proof changed".into()));
            }
            profiles::verify_profile(tx, &binding)?;
            Ok(binding)
        },
    )
    .transpose()
}

#[cfg(feature = "sqlite")]
fn insert_binding(tx: &rusqlite::Transaction<'_>, binding: &Binding) -> Result<(), Error> {
    let hash = content_digest(binding)?;
    let payload = serde_json::to_string(binding).map_err(db_error)?;
    let labels_json = serde_json::to_string(&binding.profile.labels).map_err(db_error)?;
    let policy_json = policy_json_column(&binding.profile)?;
    let fork_idx = binding
        .branch
        .as_ref()
        .map(|b| i64::try_from(b.through_message).map_err(db_error))
        .transpose()?;
    tx.execute(
        "INSERT INTO agent_runtime_sessions(
            id, thread_key, active_release, pin_mode,
            parent_session_id, fork_turn_id, fork_msg_idx,
            revision, lifecycle, archived, display_name,
            labels, policy_json, digest, payload
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            binding.session.id,
            binding.thread_key,
            binding.session.release,
            binding.session.pin_mode.column_value(),
            binding.branch.as_ref().map(|b| &b.parent_session_id),
            binding.branch.as_ref().map(|b| &b.source_run_id),
            fork_idx,
            binding.profile.revision,
            binding.profile.lifecycle,
            binding.profile.archived,
            binding.profile.display_name,
            labels_json,
            policy_json,
            hash,
            payload,
        ],
    )
    .map_err(db_error)?;
    Ok(())
}

#[cfg(feature = "sqlite")]
fn update_binding(tx: &rusqlite::Transaction<'_>, binding: &Binding) -> Result<(), Error> {
    let hash = content_digest(binding)?;
    let payload = serde_json::to_string(binding).map_err(db_error)?;
    let labels_json = serde_json::to_string(&binding.profile.labels).map_err(db_error)?;
    let policy_json = policy_json_column(&binding.profile)?;
    let changed = tx
        .execute(
            "UPDATE agent_runtime_sessions
             SET active_release = ?2,
                 pin_mode = ?3,
                 revision = ?4,
                 lifecycle = ?5,
                 archived = ?6,
                 display_name = ?7,
                 labels = ?8,
                 policy_json = ?9,
                 digest = ?10,
                 payload = ?11
             WHERE id = ?1",
            params![
                binding.session.id,
                binding.session.release,
                binding.session.pin_mode.column_value(),
                binding.profile.revision,
                binding.profile.lifecycle,
                binding.profile.archived,
                binding.profile.display_name,
                labels_json,
                policy_json,
                hash,
                payload,
            ],
        )
        .map_err(db_error)?;
    if changed != 1 {
        return Err(Error::Checkpoint("session row disappeared".into()));
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
fn view(tx: &rusqlite::Transaction<'_>, binding: Binding) -> Result<SessionView, Error> {
    let active_run_id: Option<String> = tx
        .query_row(
            "SELECT active_run FROM agent_runtime_threads WHERE key = ?1 AND active_run != ''",
            [&binding.thread_key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    Ok(SessionView {
        session: binding.session,
        active_run_id,
    })
}

#[cfg(feature = "sqlite")]
fn turn_authorized(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
    run_id: &str,
    submission_hash: &str,
    saved: &Saved,
) -> Result<(), Error> {
    if !saved.submission.snapshot.is_agent() || saved.submission.thread_key() != binding.thread_key
    {
        return Err(Error::Composition(
            "session turn requires an Agent job on the session thread".into(),
        ));
    }
    if saved.submission.composition_digest == binding.composition_digest
        && content_digest(&saved.submission.snapshot)? == binding.snapshot_digest
    {
        return Ok(());
    }
    let command_id: Option<String> = tx
        .query_row(
            "SELECT command_id FROM agent_runtime_session_ops
             WHERE session_id = ?1
               AND json_extract(payload, '$.receipt.operation') = 'session.turn'
               AND json_extract(payload, '$.receipt.phase') = 'applied'
               AND json_extract(payload, '$.receipt.run_id') = ?2
             LIMIT 1",
            params![binding.session.id, run_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if let Some(command_id) = command_id
        && let Some(op) = profiles::commands::operation(tx, &command_id)?
        && op.receipt.session_id == binding.session.id
        && op.receipt.run_id.as_deref() == Some(run_id)
        && op.turn_submission_digest.as_deref() == Some(submission_hash)
    {
        return Ok(());
    }
    Err(Error::Composition(
        "session configuration changed; submit a session turn to adopt the new release".into(),
    ))
}

#[cfg(feature = "sqlite")]
fn member(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
    run: &str,
    now: u64,
) -> Result<(), Error> {
    let (sequence, hash, saved, _) = load(tx, run)?
        .ok_or_else(|| Error::Checkpoint("session requires a frozen submitted job".into()))?;
    turn_authorized(tx, binding, run, &hash, &saved)?;
    tx.execute(
        "INSERT INTO agent_runtime_session_turns(
            run_id, session_id, sequence, submission_digest, admitted_at_ms
         ) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(run_id) DO NOTHING",
        params![run, binding.session.id, sequence, hash, now],
    )
    .map_err(db_error)?;
    let (id, old_sequence, old_hash): (String, u64, String) = tx
        .query_row(
            "SELECT session_id, sequence, submission_digest
             FROM agent_runtime_session_turns
             WHERE run_id = ?1",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(db_error)?;
    if id != binding.session.id || old_sequence != sequence || old_hash != hash {
        return Err(Error::Checkpoint("session turn admission changed".into()));
    }
    titles::register(tx, &id, &saved, true)?;
    Ok(())
}

/// Returns `true` when `begin_run` may advance the thread checkpoint's
/// composition at a clean turn boundary for an authorized Session Turn.
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) fn can_adopt_turn_composition(
    tx: &rusqlite::Transaction<'_>,
    thread_key: &str,
    record: &ExecutionRecord,
    checkpoint: &crate::Checkpoint,
) -> Result<bool, Error> {
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM agent_runtime_sessions WHERE thread_key = ?1",
            [thread_key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(id) = id else {
        return Ok(false);
    };
    let binding = read(tx, &id)?.ok_or_else(|| Error::Checkpoint("session disappeared".into()))?;
    let Some((_, hash, saved, _)) = load(tx, &record.run_id)? else {
        return Ok(false);
    };
    if record.submission.as_deref() != Some(&hash)
        || digest(record.composition.as_bytes()) != saved.submission.composition_digest
        || content_digest(&record.snapshot)? != content_digest(&saved.submission.snapshot)?
    {
        return Ok(false);
    }
    if turn_authorized(tx, &binding, &record.run_id, &hash, &saved).is_err() {
        return Ok(false);
    }
    // begin_run supplies the fully verified checkpoint under this same
    // transaction and lease. Do not reload an identical persistent transcript.
    Ok(!checkpoint.state.has_pending_work()
        && checkpoint.state.execution_run_id.as_deref() != Some(&record.run_id))
}

#[cfg(feature = "sqlite")]
fn latest_session_job(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
) -> Result<(String, Saved, String), Error> {
    let latest_run: String = tx
        .query_row(
            "SELECT run_id FROM agent_runtime_jobs
             WHERE thread_key = ?1
               AND managed_payload IS NOT NULL
               AND status NOT IN ('cancelled', 'abandoned')
             ORDER BY sequence DESC LIMIT 1",
            [&binding.thread_key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?
        .unwrap_or_else(|| binding.session.root_run_id.clone());
    let (_, _, latest_saved, _) = load(tx, &latest_run)?
        .ok_or_else(|| Error::Checkpoint("session latest turn job missing".into()))?;
    let latest_managed = read_request(tx, &latest_run)?
        .ok_or_else(|| Error::Checkpoint("session latest turn request missing".into()))?;
    Ok((latest_run, latest_saved, latest_managed.release))
}

/// Use the original accepted job anchor, falling back only for historical
/// session admissions; callers verify exact job identity and membership.
#[cfg(feature = "sqlite")]
fn admitted_resource_root(binding: &Binding, saved: &Saved) -> String {
    saved
        .submission
        .resource_root_run_id()
        .unwrap_or(&binding.session.budget_root_run_id)
        .to_owned()
}

/// Read-only lookup of the immutable task anchor for an exact run. Historical
/// non-session roots retain their own ledger; callers check execution identity.
#[cfg(feature = "sqlite")]
pub(crate) fn resource_root_for_run(
    tx: &rusqlite::Transaction<'_>,
    run: &str,
) -> Result<String, Error> {
    let Some((_, _, saved, _)) = load(tx, run)? else {
        return Ok(run.into());
    };
    if let Some(root) = saved.submission.resource_root_run_id() {
        return Ok(root.into());
    }
    let session: Option<String> = tx
        .query_row(
            "SELECT id FROM agent_runtime_sessions WHERE thread_key=?1",
            [&saved.submission.thread_key()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if let Some(id) = session {
        let binding = read(tx, &id)?
            .ok_or_else(|| Error::Checkpoint("task resource session missing".into()))?;
        return Ok(admitted_resource_root(&binding, &saved));
    }
    Ok(run.into())
}

/// Called in begin_run's root-lease transaction, before any runtime dispatch.
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) fn bind_session(
    tx: &rusqlite::Transaction<'_>,
    lease: &Lease,
    record: &ExecutionRecord,
    now: u64,
) -> Result<String, Error> {
    check_lease(tx, lease, now)?;
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM agent_runtime_sessions WHERE thread_key = ?1",
            [&lease.key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(id) = id else {
        return resource_root_for_run(tx, &record.run_id);
    };
    let mut binding =
        read(tx, &id)?.ok_or_else(|| Error::Checkpoint("session disappeared".into()))?;
    let (_, hash, saved, _) = load(tx, &record.run_id)?
        .ok_or_else(|| Error::Checkpoint("session run requires a submitted job".into()))?;
    if record.submission.as_ref() != Some(&hash)
        || record.thread_id != saved.submission.thread_id
        || digest(record.composition.as_bytes()) != saved.submission.composition_digest
        || content_digest(&record.snapshot)? != content_digest(&saved.submission.snapshot)?
    {
        return Err(Error::Checkpoint("session run identity changed".into()));
    }
    turn_authorized(tx, &binding, &record.run_id, &hash, &saved)?;
    profiles::admission::guard(tx, &binding, &record.run_id, &hash)?;
    member(tx, &binding, &record.run_id, now)?;
    if let Some(managed) = read_request(tx, &record.run_id)?
        && managed.release != binding.session.release
    {
        binding.session.release = managed.release;
        update_binding(tx, &binding)?;
    }
    Ok(admitted_resource_root(&binding, &saved))
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor) fn budget_root(
    tx: &rusqlite::Transaction<'_>,
    run: &str,
    thread_key: &str,
) -> Result<String, Error> {
    let session: Option<String> = tx
        .query_row(
            "SELECT id FROM agent_runtime_sessions WHERE thread_key = ?1",
            [thread_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(session) = session else {
        return resource_root_for_run(tx, run);
    };
    let binding =
        read(tx, &session)?.ok_or_else(|| Error::Checkpoint("budget session missing".into()))?;
    let (sequence, hash, saved, _) =
        load(tx, run)?.ok_or_else(|| Error::Checkpoint("budget root submission missing".into()))?;
    turn_authorized(tx, &binding, run, &hash, &saved)?;
    let turn_row: (String, u64, String) = tx
        .query_row(
            "SELECT session_id, sequence, submission_digest
             FROM agent_runtime_session_turns
             WHERE run_id = ?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(db_error)?;
    if turn_row.0 != session || turn_row.1 != sequence || turn_row.2 != hash {
        return Err(Error::Checkpoint(
            "budget session membership changed".into(),
        ));
    }
    Ok(admitted_resource_root(&binding, &saved))
}

#[allow(clippy::too_many_arguments)]
#[cfg(feature = "sqlite")]
fn enroll(
    tx: &rusqlite::Transaction<'_>,
    request: SessionRequest,
    policy: Option<crate::session_policy::Frozen>,
    labels: crate::session_policy::Labels,
    display_name: Option<String>,
    branch: Option<branches::SessionBranch>,
    check: &Lease,
    now: u64,
) -> Result<Binding, Error> {
    check_lease(tx, check, now)?;
    if let Some(old) = read(tx, &request.id)? {
        if old.session.root_run_id != request.root_run_id {
            return Err(Error::Checkpoint(
                "session ID reused with a different root".into(),
            ));
        }
        return Ok(old);
    }
    ensure_thread_open(tx, &check.key)?;
    let (_, hash, saved, state) = load(tx, &request.root_run_id)?
        .ok_or_else(|| Error::Checkpoint("session origin job missing".into()))?;
    let managed = read_request(tx, &request.root_run_id)?
        .ok_or_else(|| Error::Composition("session origin must be a managed Agent".into()))?;
    if saved.submission.thread_key() != check.key
        || !saved.submission.snapshot.is_agent()
        || state == "cancelled"
        || state == "abandoned"
    {
        return Err(Error::Composition("invalid session origin".into()));
    }
    let conflict: bool = tx
        .query_row(
            "SELECT
                EXISTS(SELECT 1 FROM agent_runtime_sessions WHERE thread_key = ?1)
                OR EXISTS(SELECT 1 FROM agent_runtime_runs WHERE thread_key = ?1 AND id != ?2)
                OR EXISTS(
                    SELECT 1 FROM agent_runtime_jobs
                    WHERE thread_key = ?1
                      AND run_id != ?2
                      AND status != 'cancelled'
                      AND sequence < (SELECT sequence FROM agent_runtime_jobs WHERE run_id = ?2)
                )",
            params![check.key, request.root_run_id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if conflict {
        return Err(Error::Checkpoint(
            "session requires an unclaimed thread and its first root; existing budgets cannot be merged".into(),
        ));
    }
    let session = SessionRecord {
        protocol: "nofy.session/v1".into(),
        id: request.id,
        root_run_id: request.root_run_id.clone(),
        budget_root_run_id: request.root_run_id,
        agent_name: saved.submission.snapshot.name().into(),
        thread_id: saved.submission.thread_id,
        system: managed.system,
        program: managed.program,
        release: managed.release,
        pin_mode: SessionPinMode::FollowActive,
        created_at_ms: now,
    };
    let mut profile = profiles::Profile::new(&session.id, policy, labels);
    profile.display_name = display_name;
    let binding = Binding {
        session,
        thread_key: check.key.clone(),
        submission_digest: hash,
        composition_digest: saved.submission.composition_digest,
        snapshot_digest: content_digest(&saved.submission.snapshot)?,
        profile,
        branch,
    };
    insert_binding(tx, &binding)?;
    member(tx, &binding, &binding.session.root_run_id, now)?;
    check_lease(tx, check, now)?;
    Ok(binding)
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    /// Enroll the exact original first root, preserving its ledger and input.
    pub async fn create_session(&self, request: SessionRequest) -> Result<SessionView, Error> {
        bounded_name(&request.id)?;
        bounded_name(&request.root_run_id)?;
        if let Some(old) = self.store.session(&request.id).await? {
            if old.session.root_run_id != request.root_run_id {
                return Err(Error::Checkpoint(
                    "session ID reused with a different root".into(),
                ));
            }
            return Ok(old);
        }
        let job = self
            .store
            .execution_job(&request.root_run_id)
            .await?
            .ok_or_else(|| Error::Checkpoint("session origin job missing".into()))?;
        let managed = self
            .store
            .managed_run(&request.root_run_id)
            .await?
            .ok_or_else(|| Error::Composition("session origin must be a managed Agent".into()))?;
        let snapshot = crate::session_policy::agent_snapshot(&job.submission.snapshot)
            .ok_or_else(|| Error::Composition("session origin must be an Agent".into()))?;
        let frozen =
            crate::session_policy::Frozen::from_snapshot(snapshot, &managed.request.release)?;
        let now = self.store.session_now_ms().await?;
        let input = profiles::make_input(
            crate::session_policy::Phase::Create,
            None,
            None,
            Some(request.id.clone()),
            content_digest(&request)?,
            Default::default(),
            now,
        );
        let proposal = self
            .evaluate_policy(frozen.as_ref(), input.clone(), None)
            .await?;
        if proposal.decision != crate::session_policy::Decision::Allow {
            return Err(Error::Composition(format!(
                "policy_rejected: {}",
                proposal.reason
            )));
        }
        let lease = self
            .store
            .acquire_lease(
                job.submission.thread_key(),
                nofy_tool::protocol::ToolCallId::new_v7().to_string(),
                self.ttl,
            )
            .await?;
        let enrollment = PreparedSessionEnrollment {
            request,
            job_digest: job.digest,
            frozen,
            input,
            proposal,
            observed_ms: now,
        };
        let result = self.store.enroll_existing_session(&lease, enrollment).await;
        let released = self.store.release_lease(&lease).await;
        match result {
            Ok(v) => {
                released?;
                Ok(v)
            }
            Err(e) => Err(e),
        }
    }

    /// Submit a new Session Turn with unified `session_revision` CAS and
    /// Turn-Boundary Next-Turn Adoption (`follow_active` adopts `target_system`;
    /// `pinned(release)` stays isolated on its pinned release).
    pub async fn submit_session_turn(
        &self,
        session_id: &str,
        request: SessionTurnRequest,
        expected_session_revision: Option<u64>,
        target_system: Option<&CompiledSystem>,
    ) -> Result<SessionReceipt, Error> {
        bounded_name(session_id)?;
        bounded_name(&request.command_id)?;
        if let Some(source_run) = &request.source_run_id {
            bounded_name(source_run)?;
        }
        let SessionTurnInput::New { run_id, input } = &request.turn;
        bounded_name(run_id)?;
        crate::mailbox::validate_message(input)?;

        let body = serde_json::to_value(&request).map_err(receipt_error)?;
        let hash = content_digest(&("session.turn", session_id, &body))?;
        if let Some(existing) = self
            .store
            .replay_session_operation(&request.command_id, &hash, false)
            .await?
        {
            return Ok(existing);
        }
        let SessionTurnBasis {
            session,
            thread_key,
            messages,
            origin: origin_managed,
            latest_submission,
            latest_release,
        } = self
            .store
            .session_turn_basis(
                session_id,
                request.source_run_id.as_deref(),
                expected_session_revision,
            )
            .await?;
        let explicit_target = target_system.is_some();
        let (submission, managed_req) = if let Some(sys) = target_system {
            if sys.bundle.document.name != session.system {
                return Err(Error::Composition(
                    "target system name does not match session system".into(),
                ));
            }
            if let SessionPinMode::Pinned { release } = &session.pin_mode
                && &sys.bundle.digest != release
            {
                return Err(Error::Composition(format!(
                    "session is pinned to release {release}; switch pin_mode before adopting {}",
                    sys.bundle.digest
                )));
            }
            let source = sys.clone();
            let program_name = session.program.clone();
            let parameters = origin_managed.parameters.clone();
            let compiled = tokio::task::spawn_blocking(move || {
                source.program_with_parameters(&program_name, parameters)
            })
            .await
            .map_err(|e| Error::Checkpoint(e.to_string()))??;
            if !compiled.snapshot.is_agent() || compiled.snapshot.name() != session.agent_name {
                return Err(Error::Composition(
                    "target program must be the same Agent name as the session".into(),
                ));
            }
            check_program_history_compatibility(&messages, &compiled).await?;
            let submission = ProgramSubmission::for_program(
                &compiled,
                &session.thread_id,
                run_id,
                Some(input.clone()),
            )?;
            let managed = ManagedRunRequest {
                approval_mode: origin_managed.approval_mode,
                run_id: run_id.clone(),
                thread_id: session.thread_id.clone(),
                system: session.system.clone(),
                release: sys.bundle.digest.clone(),
                program: session.program.clone(),
                input: Some(input.clone()),
                parameters: origin_managed.parameters.clone(),
            };
            (submission, managed)
        } else {
            if let SessionPinMode::Pinned { release } = &session.pin_mode
                && release != &latest_release
            {
                return Err(Error::Composition(format!(
                    "session is pinned to release {release} which differs from latest turn release {latest_release}; compile target release before submitting turn"
                )));
            }
            let mut submission = latest_submission.without_resource_root();
            submission.run_id = run_id.clone();
            submission.input = Some(input.clone());
            submission.validate()?;
            let managed = ManagedRunRequest {
                approval_mode: origin_managed.approval_mode,
                run_id: run_id.clone(),
                thread_id: session.thread_id.clone(),
                system: session.system.clone(),
                release: latest_release,
                program: session.program.clone(),
                input: Some(input.clone()),
                parameters: origin_managed.parameters.clone(),
            };
            (submission, managed)
        };

        let lease = self
            .store
            .acquire_lease(
                thread_key.clone(),
                nofy_tool::protocol::ToolCallId::new_v7().to_string(),
                self.ttl,
            )
            .await?;
        let prepared = PreparedSessionTurn {
            session_id: session_id.to_owned(),
            request,
            expected_session_revision,
            explicit_target,
            submission,
            managed_request: managed_req,
        };
        let result = self.store.commit_session_turn(&lease, prepared).await;
        let released = self.store.release_lease(&lease).await;
        match result {
            Ok(receipt) => {
                released?;
                Ok(receipt)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub async fn session(&self, id: &str) -> Result<Option<SessionView>, Error> {
        bounded_name(id)?;
        let id = id.to_owned();
        self.read_transaction(move |tx| read(tx, &id)?.map(|s| view(tx, s)).transpose())
            .await
    }

    pub async fn session_latest_release(&self, id: &str) -> Result<Option<String>, Error> {
        bounded_name(id)?;
        let id = id.to_owned();
        self.read_transaction(move |tx| {
            let Some(binding) = read(tx, &id)? else {
                return Ok(None);
            };
            let (_, _, release) = latest_session_job(tx, &binding)?;
            Ok(Some(release))
        })
        .await
    }

    pub async fn sessions(&self, after: &str, limit: usize) -> Result<Vec<SessionView>, Error> {
        if !after.is_empty() {
            bounded_name(after)?;
        }
        page(limit)?;
        let after = after.to_owned();
        self.read_transaction(move |tx| {
            let mut q = tx
                .prepare(
                    "SELECT id FROM agent_runtime_sessions
                     WHERE id > ?1
                     ORDER BY id LIMIT ?2",
                )
                .map_err(db_error)?;
            let ids = q
                .query_map(params![after, limit], |r| r.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            ids.into_iter()
                .map(|id| {
                    read(tx, &id)?
                        .ok_or_else(|| Error::Checkpoint("session disappeared".into()))
                        .and_then(|b| view(tx, b))
                })
                .collect()
        })
        .await
    }

    pub async fn session_turns(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, Error> {
        bounded_name(id)?;
        page(limit)?;
        let after = i64::try_from(after).map_err(db_error)?;
        let id = id.to_owned();
        self.read_transaction(move |tx| {
            let binding =
                read(tx, &id)?.ok_or_else(|| Error::Checkpoint("session not found".into()))?;
            let mut q = tx
                .prepare(
                    "SELECT
                        t.sequence, t.run_id, t.submission_digest, t.admitted_at_ms,
                        j.status, j.digest, j.sequence, j.thread_key
                     FROM agent_runtime_session_turns t
                     LEFT JOIN agent_runtime_jobs j ON j.run_id = t.run_id
                     WHERE t.session_id = ?1 AND t.sequence > ?2
                     ORDER BY t.sequence LIMIT ?3",
                )
                .map_err(db_error)?;
            q.query_map(params![id, after, limit], |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, u64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, u64>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(db_error)?
            .map(|row| {
                let (
                    sequence,
                    run_id,
                    submission_digest,
                    admitted_at_ms,
                    state,
                    hash,
                    job_sequence,
                    thread,
                ) = row.map_err(db_error)?;
                if submission_digest != hash
                    || sequence != job_sequence
                    || thread != binding.thread_key
                {
                    return Err(Error::Checkpoint("session turn proof changed".into()));
                }
                Ok(SessionTurn {
                    sequence,
                    run_id,
                    submission_digest,
                    admitted_at_ms,
                    status: status(&state)?,
                })
            })
            .collect()
        })
        .await
    }

    pub async fn session_turn_receipt(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        bounded_name(session)?;
        bounded_name(run)?;
        let session = session.to_owned();
        let run = run.to_owned();
        self.read_transaction(move |tx| {
            let command_id: Option<String> = tx
                .query_row(
                    "SELECT command_id FROM agent_runtime_session_ops
                     WHERE session_id = ?1
                       AND json_extract(payload, '$.receipt.run_id') = ?2
                     LIMIT 1",
                    params![session, run],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            match command_id {
                Some(command_id) => Ok(profiles::commands::operation(tx, &command_id)?
                    .filter(|op| op.receipt.session_id == session)
                    .map(|op| op.receipt)),
                None => Ok(None),
            }
        })
        .await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    async fn enroll_existing_session_native(
        &self,
        proof: &Lease,
        enrollment: PreparedSessionEnrollment,
    ) -> Result<SessionView, Error> {
        let check = proof.clone();
        let PreparedSessionEnrollment {
            request,
            job_digest: expected,
            frozen,
            input,
            proposal,
            observed_ms: now,
        } = enrollment;
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            if let Some(old) = read(tx, &request.id)? {
                if old.session.root_run_id != request.root_run_id {
                    return Err(Error::Checkpoint(
                        "session ID reused with a different root".into(),
                    ));
                }
                return view(tx, old);
            }
            check_lease(tx, &check, clock.now_ms())?;
            if load(tx, &request.root_run_id)?.is_none_or(|(_, hash, saved, _)| {
                hash != expected || saved.submission.thread_key() != check.key
            }) {
                return Err(Error::Checkpoint("session origin changed".into()));
            }
            let display_name = proposal.display_name.clone();
            let binding = enroll(
                tx,
                request,
                frozen,
                Default::default(),
                display_name,
                None,
                &check,
                clock.now_ms(),
            )?;
            profiles::admission::enroll_intents(tx, &binding, input, proposal, now)?;
            profiles::admission::finish(tx, &binding.thread_key, now)?;
            check_lease(tx, &check, clock.now_ms())?;
            view(tx, binding)
        })
        .await
    }

    async fn session_turn_basis_native(
        &self,
        session_id: &str,
        source_run_id: Option<&str>,
        expected_session_revision: Option<u64>,
    ) -> Result<SessionTurnBasis, Error> {
        bounded_name(session_id)?;
        if let Some(source) = source_run_id {
            bounded_name(source)?;
        }
        let lookup_id = session_id.to_owned();
        let lookup_source = source_run_id.map(str::to_owned);
        self.transaction(move |tx| {
            let binding = read(tx, &lookup_id)?
                .ok_or_else(|| Error::Composition("session not found".into()))?;
            profiles::open(&binding.profile)?;
            if let Some(expected) = expected_session_revision
                && binding.profile.revision != expected
            {
                return Err(Error::Checkpoint("session revision changed".into()));
            }
            if let Some(source_run) = &lookup_source {
                let belongs: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                                SELECT 1 FROM agent_runtime_session_turns
                                WHERE session_id = ?1 AND run_id = ?2
                             )",
                        params![lookup_id, source_run],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                if !belongs {
                    return Err(Error::Checkpoint(
                        "session turn source_run_id does not belong to session".into(),
                    ));
                }
            }
            let messages = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_checkpoints WHERE key = ?1",
                    [&binding.thread_key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)?
                .map(|payload| {
                    crate::durable::decode_checkpoint_payload(tx, &binding.thread_key, &payload)
                        .map(|cp| cp.state.messages)
                })
                .transpose()?
                .unwrap_or_default();
            let origin_managed = read_request(tx, &binding.session.root_run_id)?
                .ok_or_else(|| Error::Checkpoint("session origin request missing".into()))?;
            let (_, latest_saved, latest_release) = latest_session_job(tx, &binding)?;
            Ok(SessionTurnBasis {
                session: binding.session,
                thread_key: binding.thread_key,
                messages,
                origin: origin_managed,
                latest_submission: latest_saved.submission,
                latest_release,
            })
        })
        .await
    }

    async fn commit_session_turn_native(
        &self,
        proof: &Lease,
        turn: PreparedSessionTurn,
    ) -> Result<SessionReceipt, Error> {
        let check = proof.clone();
        let PreparedSessionTurn {
            session_id: session_key,
            request,
            expected_session_revision,
            explicit_target,
            submission,
            managed_request: managed_req,
        } = turn;
        let SessionTurnInput::New { run_id, input } = &request.turn;
        bounded_name(&session_key)?;
        bounded_name(&request.command_id)?;
        bounded_name(run_id)?;
        crate::mailbox::validate_message(input)?;
        if submission.run_id != *run_id
            || managed_req.run_id != *run_id
            || submission.thread_key() != proof.key
            || submission.input.as_ref() != Some(input)
            || managed_req.input.as_ref() != Some(input)
        {
            return Err(Error::Checkpoint(
                "prepared session turn identity changed".into(),
            ));
        }
        let body = serde_json::to_value(&request).map_err(receipt_error)?;
        let hash = content_digest(&("session.turn", &session_key, &body))?;
        let clock = self.clock.clone();
        let command_id = request.command_id.clone();
        let run_id_owned = run_id.clone();
        self.transaction(move |tx| {
            let now = clock.now_ms();
            check_lease(tx, &check, now)?;
            if let Some(old) = profiles::commands::previous(tx, &command_id, &hash)? {
                return Ok(old);
            }
            let mut current = read(tx, &session_key)?
                .ok_or_else(|| Error::Composition("session not found".into()))?;
            profiles::open(&current.profile)?;
            if current.thread_key != check.key
                || current.session.thread_id != managed_req.thread_id
                || current.session.system != managed_req.system
                || current.session.program != managed_req.program
            {
                return Err(Error::Checkpoint(
                    "session turn authority or managed identity changed".into(),
                ));
            }
            if submission.snapshot.name() != current.session.agent_name
                || submission.thread_id != current.session.thread_id
            {
                return Err(Error::Checkpoint(
                    "prepared session program identity changed".into(),
                ));
            }
            if let Some(expected) = expected_session_revision
                && current.profile.revision != expected
            {
                return Err(Error::Checkpoint("session revision changed".into()));
            }
            if let SessionPinMode::Pinned { release } = &current.session.pin_mode
                && &managed_req.release != release
            {
                return Err(Error::Composition(format!(
                    "session is pinned to release {release}; switch pin_mode before adopting {}",
                    managed_req.release
                )));
            }
            if !explicit_target {
                let (_, _, current_latest_release) = latest_session_job(tx, &current)?;
                if current_latest_release != managed_req.release {
                    return Err(Error::Checkpoint(
                        "session latest turn release changed; retry".into(),
                    ));
                }
            }
            // Command receipt replay above is authoritative; a new command
            // cannot claim an already used run ID or rebind its resources.
            if load(tx, &run_id_owned)?.is_some() {
                return Err(Error::Checkpoint(
                    "new session command reused an existing run ID".into(),
                ));
            }
            let prior_pending: Option<String> = tx
                .query_row(
                    "SELECT run_id FROM agent_runtime_jobs WHERE thread_key=?1
                 AND status NOT IN ('closed','cancelled','abandoned')
                 ORDER BY sequence DESC LIMIT 1",
                    [&current.thread_key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            let resource_root = if let Some(source) =
                request.source_run_id.as_ref().or(prior_pending.as_ref())
            {
                let (_, hash, saved, _) = load(tx, source)?
                    .ok_or_else(|| Error::Checkpoint("task continuation source missing".into()))?;
                turn_authorized(tx, &current, source, &hash, &saved)?;
                submission
                    .snapshot
                    .verify_continuation_governance(&saved.submission.snapshot)?;
                let root = admitted_resource_root(&current, &saved);
                // If retained, also verify the original task, not only an
                // intermediate turn. Historical pruned roots do not mint a
                // new authority; the admitted continuation retains its floor.
                if root != *source
                    && let Some((_, root_hash, origin, _)) = load(tx, &root)?
                {
                    turn_authorized(tx, &current, &root, &root_hash, &origin)?;
                    submission
                        .snapshot
                        .verify_continuation_governance(&origin.submission.snapshot)?;
                }
                root
            } else {
                run_id_owned.clone()
            };
            ensure_managed_run_capacity(tx, now, None)?;
            let mut submission = submission.clone();
            submission.require_unbound_resource_root()?;
            submission.bind_resource_root(resource_root, 0)?;
            let job = insert(tx, Saved { submission }, now, true)?;
            let req_hash = request_digest(&managed_req)?;
            attach_managed_request(tx, &managed_req, &req_hash)?;
            current.profile.idle_since_ms = None;
            update_binding(tx, &current)?;
            let receipt = SessionReceipt {
                session_id: session_key,
                command_id,
                operation: "session.turn".into(),
                request_digest: hash,
                phase: "applied".into(),
                session_revision: Some(current.profile.revision.to_string()),
                policy_revision: Some(current.profile.policy_revision.to_string()),
                session: Some(profiles::state(tx, &current)?),
                run_id: Some(run_id_owned),
                error: None,
            };
            profiles::commands::save_operation(
                tx,
                &profiles::commands::Operation {
                    receipt: receipt.clone(),
                    request: body,
                    prepared: None,
                    turn_submission_digest: Some(job.digest),
                },
            )?;
            check_lease(tx, &check, clock.now_ms())?;
            Ok(receipt)
        })
        .await
    }
}

#[async_trait::async_trait]
#[cfg(feature = "sqlite")]
impl SessionLifecycle for SqliteStore {
    async fn prepare_session_admission(
        &self,
        run_id: &str,
    ) -> Result<Option<crate::runtime_contract::SessionAdmissionIntent>, Error> {
        self.prepare_session_admission_native(run_id).await
    }
    async fn persist_session_admission_proposal(
        &self,
        original: crate::runtime_contract::SessionAdmissionIntent,
        proposal: crate::session_policy::Proposal,
    ) -> Result<(), Error> {
        self.persist_session_admission_proposal_native(original, proposal)
            .await
    }
    async fn persist_session_admission_fault(
        &self,
        original: crate::runtime_contract::SessionAdmissionIntent,
        fault: crate::runtime_contract::SessionError,
    ) -> Result<(), Error> {
        self.persist_session_admission_fault_native(original, fault)
            .await
    }
    async fn finalize_session_admission(&self, run_id: &str) -> Result<Option<String>, Error> {
        self.finalize_session_admission_native(run_id).await
    }
    async fn backfill_titles(&self, after: String) -> Result<Option<String>, Error> {
        self.backfill_session_title_page(after).await
    }
    async fn claim_title(&self) -> Result<(Option<(String, String)>, bool), Error> {
        self.claim_session_title().await
    }
    async fn finish_title(&self, session: String, run: String, title: String) -> Result<(), Error> {
        self.finish_session_title(session, run, title).await
    }
    async fn session_now_ms(&self) -> Result<u64, Error> {
        Ok(self.now_ms())
    }
    async fn replay_session_operation(
        &self,
        command_id: &str,
        digest: &str,
        terminal_only: bool,
    ) -> Result<Option<SessionReceipt>, Error> {
        let id = command_id.to_owned();
        let digest = digest.to_owned();
        self.read_transaction(move |tx| {
            Ok(profiles::commands::previous(tx, &id, &digest)?
                .filter(|r| !terminal_only || r.phase != "prepared"))
        })
        .await
    }
    async fn prepare_session_start(
        &self,
        candidate: SessionOperation,
    ) -> Result<SessionOperation, Error> {
        self.prepare_session_start_native(candidate).await
    }
    async fn save_session_start_proposal(
        &self,
        command_id: &str,
        digest: &str,
        proposal: crate::session_policy::Proposal,
    ) -> Result<SessionOperation, Error> {
        self.save_session_start_proposal_native(command_id, digest, proposal)
            .await
    }
    async fn apply_session_start(
        &self,
        proof: &Lease,
        command_id: &str,
        digest: &str,
    ) -> Result<SessionReceipt, Error> {
        self.apply_session_start_native(proof, command_id, digest)
            .await
    }
    async fn reject_session_start(
        &self,
        command_id: &str,
        digest: &str,
        code: &str,
        message: &str,
    ) -> Result<SessionReceipt, Error> {
        self.reject_session_start_native(command_id, digest, code, message)
            .await
    }
    async fn session_turn_basis(
        &self,
        session_id: &str,
        source_run_id: Option<&str>,
        expected_session_revision: Option<u64>,
    ) -> Result<SessionTurnBasis, Error> {
        self.session_turn_basis_native(session_id, source_run_id, expected_session_revision)
            .await
    }
    async fn commit_session_turn(
        &self,
        proof: &Lease,
        turn: PreparedSessionTurn,
    ) -> Result<SessionReceipt, Error> {
        self.commit_session_turn_native(proof, turn).await
    }
    async fn enroll_existing_session(
        &self,
        proof: &Lease,
        enrollment: PreparedSessionEnrollment,
    ) -> Result<SessionView, Error> {
        self.enroll_existing_session_native(proof, enrollment).await
    }
    async fn session_plan_basis(
        &self,
        request: &SessionPlan,
        target: Option<crate::session_policy::Frozen>,
    ) -> Result<crate::runtime_contract::SessionPlanBasis, Error> {
        self.session_plan_basis_native(request, target).await
    }
    async fn prepare_session_branch(
        &self,
        source: ForkSource,
        target: &ExecutionSubmission,
        composition: String,
        request: &ManagedRunRequest,
    ) -> Result<crate::runtime_contract::SessionBranchSeed, Error> {
        branches::prepare(self, source, target, composition, request).await
    }
    async fn apply_session_change(
        &self,
        request: SessionCommand,
        frozen: Option<crate::session_policy::Frozen>,
    ) -> Result<SessionReceipt, Error> {
        self.apply_session_change_native(request, frozen).await
    }
}
