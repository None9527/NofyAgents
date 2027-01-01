use super::*;

pub use crate::runtime_contract::{
    PolicySelection, SessionChange, SessionCommand, SessionError, SessionPlan, SessionPlanView,
    SessionReceipt,
};

pub(in crate::supervisor::jobs::managed::sessions) use crate::runtime_contract::SessionOperation as Operation;

#[cfg(feature = "sqlite")]
pub(in crate::supervisor::jobs::managed::sessions) fn operation(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> Result<Option<Operation>, Error> {
    let row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT session_id, digest, payload
             FROM agent_runtime_session_ops
             WHERE command_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db_error)?;
    row.map(|(session, hash, payload)| {
        let o: Operation = serde_json::from_str(&payload).map_err(db_error)?;
        let expected_request_digest = if o.receipt.operation == "session.turn" {
            content_digest(&("session.turn", &o.receipt.session_id, &o.request))?
        } else {
            content_digest(&(&o.receipt.operation, &o.request))?
        };
        if o.receipt.command_id != id
            || o.receipt.session_id != session
            || content_digest(&o)? != hash
            || expected_request_digest != o.receipt.request_digest
        {
            return Err(Error::Checkpoint("session command identity changed".into()));
        }
        Ok(o)
    })
    .transpose()
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor::jobs::managed::sessions) fn save_operation(
    tx: &rusqlite::Transaction<'_>,
    o: &Operation,
) -> Result<(), Error> {
    crate::durable::media_stage::guard_reclaimed_session(tx, o)?;
    tx.execute(
        "INSERT INTO agent_runtime_session_ops(command_id, session_id, digest, payload)
         VALUES(?1, ?2, ?3, ?4)
         ON CONFLICT(command_id) DO UPDATE SET
            digest = excluded.digest,
            payload = excluded.payload",
        params![
            o.receipt.command_id,
            o.receipt.session_id,
            content_digest(o)?,
            serde_json::to_string(o).map_err(db_error)?,
        ],
    )
    .map_err(db_error)?;
    Ok(())
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor::jobs::managed::sessions) fn previous(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    hash: &str,
) -> Result<Option<SessionReceipt>, Error> {
    if let Some(o) = operation(tx, id)? {
        if o.receipt.request_digest != hash {
            return Err(Error::Checkpoint(
                "session command ID reused with different request".into(),
            ));
        }
        return Ok(Some(o.receipt));
    }
    Ok(None)
}

#[cfg(feature = "sqlite")]
fn source_proof(
    tx: &rusqlite::Transaction<'_>,
    b: &Binding,
    run: &str,
    expected: u64,
) -> Result<(), Error> {
    let (_, hash, saved, status) =
        load(tx, run)?.ok_or_else(|| Error::Checkpoint("session source missing".into()))?;
    if status != "closed" {
        return Err(Error::Checkpoint("session source must be closed".into()));
    }
    let owner: String = tx
        .query_row(
            "SELECT active_run FROM agent_runtime_threads WHERE key = ?1 AND active_run != ''",
            [&b.thread_key],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if owner != run {
        return Err(Error::Checkpoint(
            "session source no longer owns the thread".into(),
        ));
    }
    let (revision, payload): (u64, String) = tx
        .query_row(
            "SELECT revision, payload FROM agent_runtime_checkpoints WHERE key = ?1",
            [&b.thread_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db_error)?;
    let cp = crate::durable::decode_checkpoint_payload(tx, &b.thread_key, &payload)?;
    let payload: String = tx
        .query_row(
            "SELECT payload FROM agent_runtime_runs WHERE id = ?1 AND thread_key = ?2",
            params![run, b.thread_key],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    let root: ExecutionRecord = serde_json::from_str(&payload).map_err(db_error)?;
    if cp.version != 1
        || cp.revision != revision
        || cp.state.has_pending_work()
        || cp.state.execution_run_id.as_deref() != Some(run)
        || cp.state.input_progress.initial.as_ref() != Some(&saved.proof()?)
        || digest(cp.composition.as_bytes()) != saved.submission.composition_digest
        || root.run_id != run
        || root.thread_id != b.session.thread_id
        || root.submission.as_ref() != Some(&hash)
        || content_digest(&root.snapshot)? != content_digest(&saved.submission.snapshot)?
        || root.composition != cp.composition
        || root.error.is_some()
        || root.outcome.as_ref().is_none_or(|o| {
            !crate::runtime_contract::stored_run_outcome_status_matches(o, &root.status)
        })
        || expected != 0
    {
        return Err(Error::Checkpoint(
            "session source checkpoint/version proof changed".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
fn check_change(
    tx: &rusqlite::Transaction<'_>,
    b: &Binding,
    change: &SessionChange,
    frozen: Option<&policy::Frozen>,
) -> Result<(), Error> {
    match change {
        SessionChange::Metadata {
            display_name,
            labels: values,
        } => {
            if display_name.is_none() && values.is_none() {
                return Err(Error::Composition("metadata change is empty".into()));
            }
            if display_name
                .as_ref()
                .and_then(|n| n.as_ref())
                .is_some_and(|s| s.len() > 4096 || s.chars().any(char::is_control))
            {
                return Err(Error::Composition("invalid session display name".into()));
            }
            if let Some(v) = values {
                labels(v)?;
            }
        }
        SessionChange::SetPinMode { pin_mode } => {
            pin_mode.validate()?;
        }
        SessionChange::Reconfigure {
            source_run_id,
            expected_source_revision,
            policy: selected,
        } => {
            idle(tx, b)?;
            source_proof(tx, b, source_run_id, revision(expected_source_revision)?)?;
            let f = frozen.ok_or_else(|| policy::invalid("selected policy closure required"))?;
            if f.identity.release != selected.release || f.identity.module != selected.module {
                return Err(policy::invalid("selected policy identity mismatch"));
            }
        }
        _ => idle(tx, b)?,
    }
    Ok(())
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub async fn replay_session_command(
        &self,
        request: &SessionCommand,
    ) -> Result<Option<SessionReceipt>, Error> {
        let op = request.change.operation();
        let body = serde_json::to_value(request).map_err(receipt_error)?;
        let hash = content_digest(&(op, &body))?;
        self.store
            .replay_session_operation(&request.command_id, &hash, false)
            .await
    }

    pub async fn plan_session(
        &self,
        request: SessionPlan,
        frozen: Option<policy::Frozen>,
    ) -> Result<SessionPlanView, Error> {
        bounded_name(&request.session_id)?;
        revision(&request.expected_session_revision)?;
        if let Some(f) = &frozen {
            f.restore(
                self.session_registry
                    .as_deref()
                    .ok_or_else(|| policy::invalid("session registry required"))?,
            )?;
        }
        let crate::runtime_contract::SessionPlanBasis {
            state: s,
            active_policy,
            idle_since_ms,
            blocking_reasons: blocking,
        } = self
            .store
            .session_plan_basis(&request, frozen.clone())
            .await?;
        let proposal = if matches!(request.change, SessionChange::Archive) {
            let mut i = make_input(
                policy::Phase::Retention,
                None,
                Some(s.summary()),
                Some(request.session_id.clone()),
                content_digest(&request)?,
                s.labels.clone(),
                self.store.session_now_ms().await?,
            );
            i.idle_since_ms = idle_since_ms.map(|n| n.to_string());
            Some(
                self.evaluate_policy(active_policy.as_ref(), i, None)
                    .await?,
            )
        } else {
            None
        };
        Ok(SessionPlanView {
            session_id: request.session_id,
            expected_session_revision: request.expected_session_revision,
            change: request.change,
            applicable: blocking.is_empty(),
            blocking_reasons: blocking,
            proposal,
            policy: frozen
                .as_ref()
                .or(active_policy.as_ref())
                .map(|f| f.identity.clone()),
        })
    }

    pub async fn session_command(
        &self,
        request: SessionCommand,
        frozen: Option<policy::Frozen>,
    ) -> Result<SessionReceipt, Error> {
        bounded_name(&request.session_id)?;
        bounded_name(&request.command_id)?;
        if let Some(old) = self.replay_session_command(&request).await? {
            return Ok(old);
        }
        if let Some(f) = &frozen {
            f.restore(
                self.session_registry
                    .as_deref()
                    .ok_or_else(|| policy::invalid("session registry required"))?,
            )?;
        }
        self.store.apply_session_change(request, frozen).await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub async fn session_command_request(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<serde_json::Value>, Error> {
        bounded_name(session)?;
        bounded_name(id)?;
        let session = session.to_owned();
        let id = id.to_owned();
        self.read_transaction(move |tx| {
            Ok(operation(tx, &id)?
                .filter(|o| o.receipt.session_id == session)
                .map(|o| o.request))
        })
        .await
    }

    pub async fn session_command_receipt(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        bounded_name(session)?;
        bounded_name(id)?;
        let session = session.to_owned();
        let id = id.to_owned();
        self.read_transaction(move |tx| {
            Ok(operation(tx, &id)?
                .filter(|o| o.receipt.session_id == session)
                .map(|o| o.receipt))
        })
        .await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub(in crate::supervisor::jobs::managed::sessions) async fn apply_session_change_native(
        &self,
        request: SessionCommand,
        frozen: Option<policy::Frozen>,
    ) -> Result<SessionReceipt, Error> {
        bounded_name(&request.session_id)?;
        bounded_name(&request.command_id)?;
        let expected = revision(&request.expected_session_revision)?;
        let op = request.change.operation().to_owned();
        let body = serde_json::to_value(&request).map_err(db_error)?;
        let hash = content_digest(&(&op, &body))?;
        self.transaction(move |tx| {
            if let Some(old) = previous(tx, &request.command_id, &hash)? {
                return Ok(old);
            }
            let mut b = read(tx, &request.session_id)?
                .ok_or_else(|| Error::Composition("session not found".into()))?;
            if b.profile.revision != expected {
                return Err(Error::Checkpoint("session revision changed".into()));
            }
            check_change(tx, &b, &request.change, frozen.as_ref())?;
            match request.change {
                SessionChange::Metadata {
                    display_name,
                    labels,
                } => {
                    if let Some(n) = display_name {
                        b.profile.display_name = n;
                    }
                    if let Some(v) = labels {
                        b.profile.labels = v;
                    }
                }
                SessionChange::Close => b.profile.lifecycle = "closed".into(),
                SessionChange::Reopen => b.profile.lifecycle = "open".into(),
                SessionChange::Archive => b.profile.archived = true,
                SessionChange::Unarchive => b.profile.archived = false,
                SessionChange::SetPinMode { pin_mode } => {
                    b.session.pin_mode = pin_mode;
                }
                SessionChange::Reconfigure { .. } => {
                    b.profile.policy = frozen;
                    b.profile.last_policy_command = Some(request.command_id.clone());
                    b.profile.policy_revision = b
                        .profile
                        .policy_revision
                        .checked_add(1)
                        .ok_or_else(|| Error::Checkpoint("policy revision exhausted".into()))?;
                }
            }
            b.profile.revision = b
                .profile
                .revision
                .checked_add(1)
                .ok_or_else(|| Error::Checkpoint("session revision exhausted".into()))?;
            update_binding(tx, &b)?;
            let receipt = SessionReceipt {
                session_id: request.session_id,
                command_id: request.command_id,
                operation: op,
                request_digest: hash,
                phase: "applied".into(),
                session_revision: Some(b.profile.revision.to_string()),
                policy_revision: Some(b.profile.policy_revision.to_string()),
                session: Some(state(tx, &b)?),
                run_id: None,
                error: None,
            };
            save_operation(
                tx,
                &Operation {
                    receipt: receipt.clone(),
                    request: body,
                    prepared: None,
                    turn_submission_digest: None,
                },
            )?;
            Ok(receipt)
        })
        .await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub(in crate::supervisor::jobs::managed::sessions) async fn session_plan_basis_native(
        &self,
        request: &SessionPlan,
        target: Option<policy::Frozen>,
    ) -> Result<crate::runtime_contract::SessionPlanBasis, Error> {
        bounded_name(&request.session_id)?;
        let expected = revision(&request.expected_session_revision)?;
        let lookup = request.session_id.clone();
        let change = request.change.clone();
        self.transaction(move |tx| {
            let b =
                read(tx, &lookup)?.ok_or_else(|| Error::Composition("session not found".into()))?;
            let result = if b.profile.revision != expected {
                Err(Error::Checkpoint("session revision changed".into()))
            } else {
                check_change(tx, &b, &change, target.as_ref())
            };
            let s = state(tx, &b)?;
            Ok(crate::runtime_contract::SessionPlanBasis {
                state: s,
                active_policy: b.profile.policy,
                idle_since_ms: b.profile.idle_since_ms,
                blocking_reasons: result.err().map(|e| e.to_string()).into_iter().collect(),
            })
        })
        .await
    }
}
