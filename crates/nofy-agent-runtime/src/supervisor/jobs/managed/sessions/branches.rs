//! Copy validated history into a new root; never rewind effects or their ledger.
//! Supports forking/rewinding onto the same release or a newer compatible release.
use super::*;

pub use crate::runtime_contract::{ForkSource, SessionBranch, SessionFork};

pub(in crate::supervisor::jobs::managed::sessions) use crate::runtime_contract::SessionBranchSeed as BranchSeed;

fn source_record(
    tx: &rusqlite::Transaction<'_>,
    source: &ForkSource,
) -> Result<(ExecutionRecord, Binding), Error> {
    bounded_name(&source.source_session_id)?;
    bounded_name(&source.source_run_id)?;
    let binding = read(tx, &source.source_session_id)?
        .ok_or_else(|| Error::Checkpoint("fork source session missing".into()))?;
    if binding.profile.revision.to_string() != source.expected_source_session_revision {
        return Err(Error::Checkpoint(
            "fork source session revision changed".into(),
        ));
    }
    source_record_for_binding(tx, source, binding)
}

fn source_record_for_binding(
    tx: &rusqlite::Transaction<'_>,
    source: &ForkSource,
    binding: Binding,
) -> Result<(ExecutionRecord, Binding), Error> {
    let (sequence, hash, saved, status) = load(tx, &source.source_run_id)?
        .ok_or_else(|| Error::Checkpoint("fork source turn missing".into()))?;
    let payload: String = tx
        .query_row(
            "SELECT payload FROM agent_runtime_runs WHERE id = ?1 AND thread_key = ?2",
            params![source.source_run_id, binding.thread_key],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    let record: ExecutionRecord = serde_json::from_str(&payload).map_err(db_error)?;
    if record.outcome.as_ref().is_some_and(|outcome| {
        let state = match outcome {
            crate::RunOutcome::Completed { state, .. }
            | crate::RunOutcome::Paused { state, .. }
            | crate::RunOutcome::Cancelled { state }
            | crate::RunOutcome::BudgetExceeded { state } => state,
        };
        saved.proof().map_or(true, |proof| {
            state.input_progress.initial.as_ref() != Some(&proof)
        })
    }) {
        return Err(Error::Checkpoint(
            "fork source initial input proof changed".into(),
        ));
    }
    verify_media_session_member(tx, &binding, &source.source_run_id, sequence, &hash)?;
    if status != "closed"
        || record.error.is_some()
        || !record.snapshot.is_agent()
        || record.run_id != source.source_run_id
        || record.thread_id != binding.session.thread_id
        || record.submission.as_deref() != Some(&hash)
        || source.expected_source_revision != 0
        || record.outcome.as_ref().is_none_or(|o| {
            !crate::runtime_contract::stored_run_outcome_status_matches(o, &record.status)
        })
        || saved.submission.thread_key() != binding.thread_key
    {
        return Err(Error::Checkpoint(
            "fork requires a closed Agent turn belonging to the source session".into(),
        ));
    }
    Ok((record, binding))
}

fn verify_media_session_member(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
    run_id: &str,
    sequence: u64,
    digest: &str,
) -> Result<(), Error> {
    let row: (String, u64, String) = tx.query_row(
        "SELECT session_id, sequence, submission_digest FROM agent_runtime_session_turns WHERE run_id=?1",
        [run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).map_err(db_error)?;
    if row.0 != binding.session.id || row.1 != sequence || row.2 != digest {
        return Err(Error::Checkpoint(
            "media branch session membership changed".into(),
        ));
    }
    Ok(())
}

/// Only the catalog's already-fenced native reader transaction may use this.
/// Follow every immutable branch command to the exact original source, never
/// treating an arbitrary identical reference or a descendant as a grant.
pub(crate) fn verify_inherited_media(
    tx: &rusqlite::Transaction<'_>,
    reader: &ProgramJobRecord,
    origin: &ProgramJobRecord,
    reference: &crate::media::MediaReference,
) -> Result<(), Error> {
    if inherited_media_candidate(tx, reader, origin, reference, None)? {
        Ok(())
    } else {
        Err(Error::Checkpoint(
            "media source is outside the reader's branch lineage".into(),
        ))
    }
}

pub(crate) fn inherited_media_candidate(
    tx: &rusqlite::Transaction<'_>,
    reader: &ProgramJobRecord,
    origin: &ProgramJobRecord,
    reference: &crate::media::MediaReference,
    required_view: Option<(usize, &str)>,
) -> Result<bool, Error> {
    let invalid =
        || Error::Checkpoint("media source is outside the reader's branch lineage".into());
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM agent_runtime_sessions WHERE thread_key=?1",
            [reader.submission.thread_key()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(id) = id else {
        return Ok(false);
    };
    let mut target = read(tx, &id)?.ok_or_else(invalid)?;
    verify_media_session_member(
        tx,
        &target,
        &reader.submission.run_id,
        reader.sequence,
        &reader.digest,
    )?;
    let mut visited = std::collections::BTreeSet::new();
    for _ in 0..128 {
        if !visited.insert(target.session.id.clone()) {
            return Err(invalid());
        }
        let Some(branch) = target.branch.as_ref() else {
            return Ok(false);
        };
        let parent = read(tx, &branch.parent_session_id)?.ok_or_else(invalid)?;
        let command = profiles::commands::operation(tx, &branch.command_id)?.ok_or_else(invalid)?;
        let fork = ForkSource {
            source_session_id: parent.session.id.clone(),
            source_run_id: branch.source_run_id.clone(),
            expected_source_session_revision: parent.profile.revision.to_string(),
            expected_source_revision: branch.source_revision,
            through_message: Some(branch.through_message),
        };
        let (record, parent) = source_record_for_binding(tx, &fork, parent)?;
        let prep = command
            .prepared
            .as_ref()
            .and_then(|p| p.branch.as_ref())
            .ok_or_else(invalid)?;
        if required_view.is_some()
            && !crate::runtime_contract::branch_media_references(&prep.messages)?
                .iter()
                .any(|r| r == reference)
        {
            return Ok(false);
        }
        crate::runtime_contract::verify_branch_media_prefix(&target, &command, &record, reference)?;
        if parent.thread_key == origin.submission.thread_key() {
            let (fork_sequence, _, _, _) = load(tx, &branch.source_run_id)?.ok_or_else(invalid)?;
            verify_media_session_member(
                tx,
                &parent,
                &origin.submission.run_id,
                origin.sequence,
                &origin.digest,
            )?;
            if origin.sequence == fork_sequence
                && let Some((index, digest)) = required_view
            {
                let Some(view) = prep.messages.get(index) else {
                    return Ok(false);
                };
                if crate::system::content_digest(view)? != digest {
                    return Ok(false);
                }
            }
            return Ok(origin.sequence <= fork_sequence);
        }
        target = parent;
    }
    Err(invalid())
}

pub(super) async fn prepare(
    store: &SqliteStore,
    source: ForkSource,
    target: &ExecutionSubmission,
    target_composition: String,
    request: &ManagedRunRequest,
) -> Result<BranchSeed, Error> {
    let target = target.clone();
    let request = request.clone();
    store
        .transaction(move |tx| {
            let (record, binding) = source_record(tx, &source)?;
            if request.thread_id == binding.session.thread_id
                || request.system != binding.session.system
                || !target.snapshot.is_agent()
                || target.snapshot.name() != record.snapshot.name()
            {
                return Err(Error::Composition(
                    "fork target must use a new thread and an Agent program in the source session's system".into(),
                ));
            }
            let messages = crate::runtime_contract::branch_history(&record, source.through_message)?;
            Ok(BranchSeed {
                source,
                execution_digest: content_digest(&record)?,
                composition: target_composition,
                messages,
                policy: binding.profile.policy,
            })
        })
        .await
}

pub(super) fn install(
    tx: &rusqlite::Transaction<'_>,
    seed: &BranchSeed,
    session: &str,
    command: &str,
    target: &ManagedRunRequest,
    authority: &str,
    now: u64,
) -> Result<SessionBranch, Error> {
    let (_, depth) = lineage_root(tx, &seed.source.source_session_id)?;
    if depth >= 128 {
        return Err(Error::Composition(
            "session branch depth limit (128) reached".into(),
        ));
    }
    let (source, binding) = source_record(tx, &seed.source)?;
    if content_digest(&source)? != seed.execution_digest
        || crate::runtime_contract::branch_history(&source, seed.source.through_message)?
            != seed.messages
        || serde_json::to_value(&binding.profile.policy).map_err(db_error)?
            != serde_json::to_value(&seed.policy).map_err(db_error)?
    {
        return Err(Error::Checkpoint(
            "fork source execution changed during preparation".into(),
        ));
    }
    // Reject a corrupt or unsupported media source at fork admission, not
    // after the new session is running. No bytes are read and no hold issued.
    let refs = crate::runtime_contract::branch_media_references(&seed.messages)?;
    if !refs.is_empty() {
        use crate::durable::media_read::{source_job, source_stage};
        let fork = source_job(tx, &seed.source.source_run_id)?;
        for reference in &refs {
            let stage = source_stage(tx, reference.id())?;
            let original = source_job(tx, stage.ticket().origin().root_run_id())?;
            if original.status != JobStatus::Closed {
                return Err(Error::Checkpoint(
                    "branch media source job is not closed".into(),
                ));
            }
            if let Some(peer) = crate::durable::media_handoff::historical_root_for(
                tx,
                &fork,
                reference,
                Some(&seed.messages),
            )? {
                peer.record.verify_source(&stage, &peer.delivery)?;
                let original_delivery = match stage.ticket().origin() {
                    crate::media::MediaSourceOrigin::Mailbox(origin) => {
                        Some(crate::mailbox::media_delivery(tx, origin)?)
                    }
                    _ => None,
                };
                crate::media::verify_peer_original_source(
                    authority,
                    &original,
                    &stage,
                    reference,
                    original_delivery.as_ref(),
                )?;
                if !peer.inherited {
                    verify_media_session_member(
                        tx,
                        &binding,
                        &peer.recipient_job.submission.run_id,
                        peer.recipient_job.sequence,
                        &peer.recipient_job.digest,
                    )?;
                }
                continue;
            }
            match stage.ticket().origin() {
                crate::media::MediaSourceOrigin::Job(_) => {
                    crate::media::verify_published_job_source(
                        authority, &original, &stage, reference,
                    )?;
                }
                crate::media::MediaSourceOrigin::Mailbox(origin) => {
                    let delivery = crate::mailbox::media_delivery(tx, origin)?;
                    crate::media::verify_published_mailbox_source(
                        authority, &original, &stage, &delivery, reference,
                    )?;
                }
                crate::media::MediaSourceOrigin::Tool(_) => {
                    crate::media::verify_published_tool_source(
                        authority, &original, &stage, reference,
                    )?;
                }
            }
            if original.submission.thread_key() == binding.thread_key {
                verify_media_session_member(
                    tx,
                    &binding,
                    &original.submission.run_id,
                    original.sequence,
                    &original.digest,
                )?;
                if original.sequence > fork.sequence {
                    return Err(Error::Checkpoint(
                        "branch media source is newer than the fork".into(),
                    ));
                }
            } else {
                verify_inherited_media(tx, &fork, &original, reference)?;
            }
        }
    }
    let key = crate::state::checkpoint_key(source.snapshot.name(), &target.thread_id);
    let used: bool = tx
        .query_row(
            "SELECT
                EXISTS(SELECT 1 FROM agent_runtime_checkpoints WHERE key = ?1)
                OR EXISTS(SELECT 1 FROM agent_runtime_runs WHERE thread_key = ?1)
                OR EXISTS(SELECT 1 FROM agent_runtime_sessions WHERE thread_key = ?1)
                OR EXISTS(SELECT 1 FROM agent_runtime_jobs WHERE thread_key = ?1)",
            [&key],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if used {
        return Err(Error::Checkpoint(
            "fork target thread has already been used".into(),
        ));
    }
    let checkpoint = crate::Checkpoint {
        version: 1,
        revision: 0,
        composition: seed.composition.clone(),
        state: crate::RunState {
            messages: seed.messages.clone(),
            ..Default::default()
        },
    };
    tx.execute(
        "INSERT INTO agent_runtime_checkpoints(key, revision, payload) VALUES(?1, 0, ?2)",
        params![key, serde_json::to_string(&checkpoint).map_err(db_error)?],
    )
    .map_err(db_error)?;
    Ok(SessionBranch {
        protocol: "nofy.session-branch/v1".into(),
        session_id: session.into(),
        parent_session_id: seed.source.source_session_id.clone(),
        source_run_id: seed.source.source_run_id.clone(),
        source_revision: seed.source.expected_source_revision,
        through_message: seed.messages.len(),
        source_execution_digest: seed.execution_digest.clone(),
        seed_digest: content_digest(&checkpoint)?,
        command_id: command.into(),
        root_run_id: target.run_id.clone(),
        created_at_ms: now,
    })
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub async fn fork_session(
        &self,
        command: SessionFork,
        system: &CompiledSystem,
    ) -> Result<SessionReceipt, Error> {
        self.start_session_branch(command.start, system, Some(command.source))
            .await
    }
}

impl SqliteStore {
    pub async fn session_tree(&self, session: &str) -> Result<serde_json::Value, Error> {
        bounded_name(session)?;
        let session = session.to_owned();
        self.transaction(move |tx| {
            if read(tx, &session)?.is_none() {
                return Err(Error::Checkpoint("session not found".into()));
            }
            let (root, _) = lineage_root(tx, &session)?;
            let mut query = tx
                .prepare(
                    "WITH RECURSIVE tree(id, depth) AS (
                        SELECT ?1, 0
                        UNION ALL
                        SELECT s.id, t.depth + 1
                        FROM agent_runtime_sessions s
                        JOIN tree t ON s.parent_session_id = t.id
                        WHERE t.depth < 128
                     )
                     SELECT s.id
                     FROM tree t
                     JOIN agent_runtime_sessions s ON s.id = t.id
                     WHERE s.parent_session_id IS NOT NULL
                     ORDER BY t.depth, s.id
                     LIMIT 10001",
                )
                .map_err(db_error)?;
            let ids = query
                .query_map([&root], |r| r.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            if ids.len() > 10000 {
                return Err(Error::Checkpoint(
                    "session tree exceeds query capacity".into(),
                ));
            }
            let mut branches = Vec::new();
            for id in ids {
                let binding = read(tx, &id)?
                    .ok_or_else(|| Error::Checkpoint("session disappeared".into()))?;
                let branch = binding.branch.ok_or_else(|| {
                    Error::Checkpoint("session lineage identity changed".into())
                })?;
                if branch.protocol != "nofy.session-branch/v1" || branch.session_id != id {
                    return Err(Error::Checkpoint(
                        "session lineage identity changed".into(),
                    ));
                }
                branches.push(branch);
            }
            Ok(serde_json::json!({
                "protocol": "nofy.session-tree/v1",
                "root_session_id": root,
                "selected_session_id": session,
                "branches": branches,
                "rewind_effects": "preserved",
                "budget": "each operator-created branch has an independent root; original ledger is unchanged"
            }))
        })
        .await
    }
}

fn lineage_root(tx: &rusqlite::Transaction<'_>, session: &str) -> Result<(String, usize), Error> {
    let mut current = session.to_owned();
    let mut visited = std::collections::BTreeSet::new();
    for depth in 0..=128 {
        if !visited.insert(current.clone()) {
            return Err(Error::Checkpoint("session lineage contains a cycle".into()));
        }
        let parent: Option<String> = tx
            .query_row(
                "SELECT parent_session_id FROM agent_runtime_sessions WHERE id = ?1",
                [&current],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)?
            .flatten();
        match parent {
            Some(parent) => current = parent,
            None => return Ok((current, depth)),
        }
    }
    Err(Error::Checkpoint(
        "session lineage exceeds supported depth (128)".into(),
    ))
}
