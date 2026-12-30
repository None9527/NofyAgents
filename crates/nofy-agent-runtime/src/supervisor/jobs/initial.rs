use super::*;

#[cfg(feature = "sqlite")]
fn input_event(
    tx: &rusqlite::Transaction<'_>,
    address: &InputAddress,
    input_id: &str,
    sequence: u64,
    kind: crate::mailbox::InputKind,
    state: crate::mailbox::InputStatus,
    reason: Option<String>,
    now: u64,
) -> Result<(), Error> {
    let event = crate::events::EventEnvelope {
        version: 1,
        cursor: 0,
        timestamp_ms: now,
        scope: crate::events::EventScope {
            root_run_id: address.root_run_id.clone(),
            run_id: address.run_id.clone(),
            thread_id: address.thread_id.clone(),
            parent_run_id: None,
            node_id: None,
            agent: address.agent.clone(),
        },
        event: crate::events::RunEvent::Input {
            input_id: input_id.to_owned(),
            sequence,
            kind,
            status: state,
            reason,
        },
    };
    storage::append_event(tx, &address.root_run_id, event)?;
    Ok(())
}

/// Administrative closure rejects pending input without deleting its original
/// payload, digest or delivery history. Reuse native Input rejection events.
#[cfg(feature = "sqlite")]
pub(super) fn reject_for_root(
    tx: &rusqlite::Transaction<'_>,
    root: &str,
    reason: &str,
    now: u64,
) -> Result<u64, Error> {
    let mut query = tx
        .prepare(
            "SELECT sequence, address, input_id, digest, payload
             FROM agent_runtime_mailbox
             WHERE status IN ('pending', 'claimed')
               AND json_extract(payload, '$.address.root_run_id') = ?1
             ORDER BY sequence",
        )
        .map_err(db_error)?;
    let rows = query
        .query_map([root], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    let count = rows.len() as u64;
    for (sequence, address, input_id, hash, payload) in rows {
        let envelope: MailEnvelope = serde_json::from_str(&payload).map_err(db_error)?;
        if envelope.address.root_run_id != root
            || envelope.address.key()? != address
            || envelope.input_id != input_id
            || envelope.fingerprint()? != hash
        {
            return Err(Error::Checkpoint("abandoned input identity changed".into()));
        }
        let kind = envelope.input.kind();
        tx.execute(
            "UPDATE agent_runtime_mailbox SET status = 'rejected', reason = ?1 WHERE sequence = ?2",
            params![reason, sequence],
        )
        .map_err(db_error)?;
        input_event(
            tx,
            &envelope.address,
            &input_id,
            sequence,
            kind,
            crate::mailbox::InputStatus::Rejected,
            Some(reason.into()),
            now,
        )?;
    }
    Ok(count)
}

#[async_trait::async_trait]
impl<A: RuntimeAuthority> InitialInputReceipt for InitialReceipt<A> {
    fn proof(&self) -> InitialInputProof {
        self.proof.clone()
    }
    async fn acknowledge(&self) -> Result<(), Error> {
        self.store
            .acknowledge_initial_job_input(&self.lease, &self.saved)
            .await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub(super) async fn acknowledge_initial_job_input_native(
        &self,
        proof: &Lease,
        saved: &Saved,
    ) -> Result<(), Error> {
        let lease = proof.clone();
        let clock = self.clock.clone();
        let saved = saved.clone();
        if saved.submission.thread_key() != lease.key {
            return Err(Error::Checkpoint(
                "initial input lease belongs to another thread".into(),
            ));
        }
        self.transaction(move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            let proof = saved.proof()?;
            let hash: Option<String> = tx
                .query_row(
                    "SELECT digest FROM agent_runtime_jobs WHERE run_id = ?1",
                    [&proof.run_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            let active: Option<String> = tx
                .query_row(
                    "SELECT active_run FROM agent_runtime_threads
                         WHERE key = ?1 AND active_run != ''",
                    [&lease.key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if hash.as_deref() != Some(&proof.digest) || active.as_deref() != Some(&proof.run_id) {
                return Err(Error::Checkpoint(
                    "job acknowledgment no longer owns the thread".into(),
                ));
            }
            let payload: String = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_checkpoints WHERE key = ?1",
                    [&lease.key],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            let checkpoint = crate::durable::decode_checkpoint_payload(tx, &lease.key, &payload)?;
            if checkpoint.state.input_progress.initial.as_ref() != Some(&proof)
                || checkpoint.state.execution_run_id.as_ref() != Some(&proof.run_id)
                || digest(checkpoint.composition.as_bytes()) != saved.submission.composition_digest
            {
                return Err(Error::Checkpoint(
                    "job input checkpoint proof is missing or changed".into(),
                ));
            }
            tx.execute(
                "UPDATE agent_runtime_jobs SET status = 'running'
                     WHERE run_id = ?1 AND status NOT IN ('closed', 'cancelled', 'abandoned')",
                [proof.run_id],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
    }
}
