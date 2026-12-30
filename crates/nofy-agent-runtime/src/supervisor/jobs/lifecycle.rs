use super::*;

pub(in crate::supervisor) fn validate_begin(
    tx: &rusqlite::Transaction<'_>,
    lease: &Lease,
    record: &ExecutionRecord,
    previous: bool,
    resume: bool,
) -> Result<(bool, Option<InitialInputProof>), Error> {
    let job = load(tx, &record.run_id)?;
    let Some((sequence, hash, saved, state)) = job else {
        if record.submission.is_some() {
            return Err(Error::Checkpoint("missing submitted job".into()));
        }
        return Ok((false, None));
    };
    crate::runtime_contract::validate_job_run(record, &saved.submission, &hash)?;
    if saved.submission.thread_key() != lease.key || JobStatus::from_storage(&state)?.is_terminal()
    {
        return Err(Error::Checkpoint(
            "submitted job start is not authorized".into(),
        ));
    }
    let head: Option<u64> = tx
        .query_row(
            "SELECT sequence FROM agent_runtime_jobs
             WHERE thread_key = ?1 AND status NOT IN ('closed', 'cancelled', 'abandoned')
             ORDER BY sequence LIMIT 1",
            [&lease.key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if head != Some(sequence) {
        return Err(Error::Checkpoint(
            "submitted job is not the original FIFO head".into(),
        ));
    }
    // The caller already needs the verified checkpoint to begin a new run.
    // Return the exact initial proof, avoiding materializing the same history
    // twice in one write transaction.
    if !resume {
        return Ok((previous, Some(saved.proof()?)));
    }
    if state == "waiting" || state == "failed" {
        tx.execute(
            "UPDATE agent_runtime_jobs SET status = 'running' WHERE run_id = ?1",
            [&record.run_id],
        )
        .map_err(db_error)?;
    }
    Ok((false, None))
}

pub(in crate::supervisor) fn finish(
    tx: &rusqlite::Transaction<'_>,
    lease: &Lease,
    old: &ExecutionRecord,
    record: &ExecutionRecord,
    now: u64,
) -> Result<bool, Error> {
    let Some((_, hash, saved, job_state)) = load(tx, &record.run_id)? else {
        if record.submission.is_some() {
            return Err(Error::Checkpoint("job disappeared while finishing".into()));
        }
        return Ok(!crate::runtime_contract::direct_run_replay(old, record)?);
    };
    crate::runtime_contract::validate_job_run(record, &saved.submission, &hash)?;
    if saved.submission.thread_key() != lease.key {
        return Err(Error::Checkpoint("job settlement changed thread".into()));
    }
    let current = JobStatus::from_storage(&job_state)?;
    if crate::runtime_contract::terminal_job_replay(current, old, record)? {
        return Ok(false);
    }
    let checkpoint: Option<String> = tx
        .query_row(
            "SELECT payload FROM agent_runtime_checkpoints WHERE key = ?1",
            [&lease.key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let checkpoint = checkpoint
        .map(|payload| crate::durable::decode_checkpoint_payload(tx, &lease.key, &payload))
        .transpose()?;
    let proof = saved.proof()?;
    let state = crate::runtime_contract::finished_job_status(
        &record.status,
        current,
        checkpoint.as_ref(),
        &proof,
    );
    if state.is_terminal() {
        crate::governance::sqlite::settle_background_job(tx, &saved.submission, state, now)?;
    }
    tx.execute(
        "UPDATE agent_runtime_jobs SET status = ?1 WHERE run_id = ?2",
        params![state.storage_name(), record.run_id],
    )
    .map_err(db_error)?;
    Ok(true)
}

impl SqliteStore {
    pub(in crate::supervisor) fn acknowledge_controlled_job_in_tx(
        tx: &rusqlite::Transaction<'_>,
        lease: &Lease,
        record: &ExecutionRecord,
    ) -> Result<(), Error> {
        let job = load(tx, &record.run_id)?;
        let cp: Option<(u64, String)> = tx
            .query_row(
                "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                [&lease.key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_error)?;
        let cp = cp
            .map(|(revision, p)| {
                let cp = crate::durable::decode_checkpoint_payload(tx, &lease.key, &p)?;
                if cp.revision != revision {
                    return Err(Error::Checkpoint(
                        "controlled checkpoint revision mismatch".into(),
                    ));
                }
                Ok(cp)
            })
            .transpose()?;
        let proof = job
            .as_ref()
            .map(|(_, digest, saved, status)| {
                Ok::<_, Error>((
                    &saved.submission,
                    digest.as_str(),
                    JobStatus::from_storage(status)?,
                ))
            })
            .transpose()?;
        crate::runtime_contract::validate_controlled_checkpoint(record, cp.as_ref(), proof)?;
        if job.is_some() {
            tx.execute("UPDATE agent_runtime_jobs SET status='running' WHERE run_id=?1 AND status!='running'",
                [&record.run_id]).map_err(db_error)?;
        }
        Ok(())
    }
}
