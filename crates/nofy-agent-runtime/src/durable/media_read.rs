//! Source-bound read holds under the same SQLite job/lease transaction.
use super::*;
use crate::{
    media::{
        HistoricalMediaReadRequest, JobMediaReadCatalog, MediaReadAdmission, MediaReadGrant,
        MediaReadRecord, MediaReadRequest, MediaStage,
    },
    runtime_contract::{JobStatus, ProgramJobRecord, SavedJobSubmission},
};
use async_trait::async_trait;

pub(super) fn install(db: &Connection) -> Result<(), Error> {
    db.execute_batch(
        "CREATE TABLE agent_runtime_media_reads(
            hold_id TEXT PRIMARY KEY NOT NULL,
            incarnation TEXT NOT NULL,
            released INTEGER NOT NULL CHECK(released IN (0,1)),
            digest TEXT NOT NULL,
            payload TEXT NOT NULL
        );
        CREATE INDEX agent_runtime_media_reads_incarnation
            ON agent_runtime_media_reads(incarnation,released);",
    )
    .map_err(db_error)?;
    probe(db)
}
pub(super) fn probe(db: &Connection) -> Result<(), Error> {
    db.prepare(
        "SELECT hold_id,incarnation,released,digest,payload FROM agent_runtime_media_reads LIMIT 0",
    )
    .map_err(db_error)?;
    Ok(())
}
pub(super) fn load(tx: &Transaction<'_>, id: &str) -> Result<Option<MediaReadRecord>, Error> {
    let row: Option<(String, i64, String, String)> = tx
        .query_row(
            "SELECT incarnation,released,digest,payload
            FROM agent_runtime_media_reads WHERE hold_id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(db_error)?;
    row.map(|(incarnation, released, digest, payload)| {
        let record: MediaReadRecord = serde_json::from_str(&payload).map_err(db_error)?;
        record.validate()?;
        if record.id() != id
            || record.incarnation() != incarnation
            || i64::from(record.released()) != released
            || crate::system::content_digest(&record)? != digest
        {
            return Err(db_error("media read hold identity changed"));
        }
        Ok(record)
    })
    .transpose()
}
pub(crate) fn source_job(tx: &Transaction<'_>, run: &str) -> Result<ProgramJobRecord, Error> {
    let (sequence,thread_key,digest,payload,status):(u64,String,String,String,String)=tx.query_row(
        "SELECT sequence,thread_key,digest,payload,status FROM agent_runtime_jobs WHERE run_id=?1",
        [run], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
    ).optional().map_err(db_error)?.ok_or_else(||db_error("media source job missing"))?;
    let saved: SavedJobSubmission = serde_json::from_str(&payload).map_err(db_error)?;
    saved.submission.validate()?;
    if saved.digest()? != digest
        || saved.submission.thread_key() != thread_key
        || saved.submission.run_id != run
        || sequence == 0
    {
        return Err(db_error("media source job identity changed"));
    }
    Ok(ProgramJobRecord {
        sequence,
        digest,
        submission: saved.submission,
        status: JobStatus::from_storage(&status)?,
    })
}
pub(crate) fn source_stage(tx: &Transaction<'_>, id: &str) -> Result<MediaStage, Error> {
    let (incarnation,digest,payload):(String,String,String)=tx.query_row(
        "SELECT incarnation,digest,payload FROM agent_runtime_media_objects WHERE reference_id=?1",
        [id], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional().map_err(db_error)?.ok_or_else(||db_error("media reference missing"))?;
    let stage: MediaStage = serde_json::from_str(&payload).map_err(db_error)?;
    if stage.ticket().incarnation().as_str() != incarnation
        || stage.ticket().reference_id() != id
        || crate::system::content_digest(&stage)? != digest
    {
        return Err(db_error("media reference identity changed"));
    }
    Ok(stage)
}
fn admit(tx: &Transaction<'_>, grant: MediaReadGrant) -> Result<MediaReadAdmission, Error> {
    let record = grant.record();
    Ok(if let Some(prior) = load(tx, record.id())? {
        grant.verify_replay(&prior)?;
        MediaReadAdmission::AlreadyHeld
    } else {
        tx.execute(
            "INSERT INTO agent_runtime_media_reads
                    (hold_id,incarnation,released,digest,payload)
                    VALUES(?1,?2,0,?3,?4)",
            params![
                record.id(),
                record.incarnation(),
                crate::system::content_digest(record)?,
                serde_json::to_string(record).map_err(db_error)?
            ],
        )
        .map_err(db_error)?;
        MediaReadAdmission::Granted(Box::new(grant))
    })
}
fn active_reader(tx: &Transaction<'_>, lease: &Lease, run_id: &str) -> Result<(), Error> {
    let active: Option<String> = tx
        .query_row(
            "SELECT active_run FROM agent_runtime_threads WHERE key=?1 AND active_run != ''",
            [lease.key()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if active.as_deref() != Some(run_id) {
        return Err(db_error("media reader no longer owns this active thread"));
    }
    Ok(())
}

/// Verify the original source and current reader lineage within the caller's
/// already-fenced native transaction. This constructs a candidate grant but
/// creates no durable hold and performs no physical read. Only admit() may
/// publish an actual read hold.
pub(crate) fn verify_context_media_access(
    tx: &Transaction<'_>,
    lease: &Lease,
    request: &HistoricalMediaReadRequest,
) -> Result<MediaReadGrant, Error> {
    request.validate()?;
    active_reader(tx, lease, request.reader_run_id())?;
    let reader = source_job(tx, request.reader_run_id())?;
    let current =
        request
            .child_address()
            .cloned()
            .unwrap_or_else(|| crate::mailbox::InputAddress {
                root_run_id: reader.submission.run_id.clone(),
                run_id: reader.submission.run_id.clone(),
                thread_id: reader.submission.thread_id.clone(),
                agent: reader.submission.snapshot.name().to_string(),
            });
    if let Some((record, delivery)) =
        super::media_handoff::accepted_for(tx, &current, request.reference().id())?
    {
        crate::mailbox::verify_active_media_recipient(tx, lease, &current)?;
        let stage = source_stage(tx, request.reference().id())?;
        let source = source_job(tx, stage.ticket().origin().root_run_id())?;
        let original = match stage.ticket().origin() {
            crate::media::MediaSourceOrigin::Mailbox(origin) => {
                Some(crate::mailbox::media_delivery(tx, origin)?)
            }
            _ => None,
        };
        return MediaReadGrant::authorize_peer(
            lease,
            &reader,
            &source,
            &stage,
            request,
            crate::media::PeerReadProof {
                record: &record,
                delivery: &delivery,
                original_delivery: original.as_ref(),
                recipient_job: &reader,
                inherited: false,
            },
        );
    }
    if let Some(address) = request.child_address() {
        crate::mailbox::verify_active_media_recipient(tx, lease, address)?;
        let stage = source_stage(tx, request.reference().id())?;
        let grant = match stage.ticket().origin() {
            crate::media::MediaSourceOrigin::Mailbox(origin) => {
                let delivery = crate::mailbox::media_delivery(tx, origin)?;
                MediaReadGrant::authorize_child_mailbox(lease, &reader, &stage, &delivery, request)?
            }
            crate::media::MediaSourceOrigin::Tool(_) => {
                MediaReadGrant::authorize_tool(lease, &reader, &reader, &stage, request, false)?
            }
            _ => return Err(db_error("attached recipient cannot read another producer")),
        };
        return Ok(grant);
    }
    let stage = source_stage(tx, request.reference().id())?;
    let source = source_job(tx, stage.ticket().origin().root_run_id())?;
    if let Some(peer) =
        super::media_handoff::historical_root_for(tx, &reader, request.reference(), None)?
    {
        let original = match stage.ticket().origin() {
            crate::media::MediaSourceOrigin::Mailbox(origin) => {
                Some(crate::mailbox::media_delivery(tx, origin)?)
            }
            _ => None,
        };
        return MediaReadGrant::authorize_peer(
            lease,
            &reader,
            &source,
            &stage,
            request,
            crate::media::PeerReadProof {
                record: &peer.record,
                delivery: &peer.delivery,
                original_delivery: original.as_ref(),
                recipient_job: &peer.recipient_job,
                inherited: peer.inherited,
            },
        );
    }
    let inherited = source.submission.thread_key() != reader.submission.thread_key();
    if inherited {
        crate::supervisor::jobs::verify_inherited_media(tx, &reader, &source, request.reference())?;
    }
    let grant = match stage.ticket().origin() {
        crate::media::MediaSourceOrigin::Job(_) if inherited => {
            MediaReadGrant::authorize_inherited(lease, &reader, &source, &stage, request)?
        }
        crate::media::MediaSourceOrigin::Job(_) => {
            MediaReadGrant::authorize_historical(lease, &reader, &source, &stage, request)?
        }
        crate::media::MediaSourceOrigin::Mailbox(origin) => {
            let delivery = crate::mailbox::media_delivery(tx, origin)?;
            MediaReadGrant::authorize_mailbox(
                lease, &reader, &source, &stage, &delivery, request, inherited,
            )?
        }
        crate::media::MediaSourceOrigin::Tool(_) => {
            MediaReadGrant::authorize_tool(lease, &reader, &source, &stage, request, inherited)?
        }
    };
    Ok(grant)
}

#[async_trait]
impl JobMediaReadCatalog for SqliteStore {
    async fn hold_job_media(
        &self,
        lease: &Lease,
        request: &MediaReadRequest,
    ) -> Result<MediaReadAdmission, Error> {
        request.validate()?;
        let lease = lease.clone();
        let request = request.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            let job = source_job(tx, &request.job_origin()?.run_id)?;
            active_reader(tx, &lease, &job.submission.run_id)?;
            let stage = source_stage(tx, request.reference().id())?;
            let grant = MediaReadGrant::authorize(&lease, &job, &stage, &request)?;
            let admission = admit(tx, grant)?;
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(admission)
        })
        .await
    }
    async fn hold_historical_job_media(
        &self,
        lease: &Lease,
        request: &HistoricalMediaReadRequest,
    ) -> Result<MediaReadAdmission, Error> {
        self.hold_context_media(lease, request).await
    }
    async fn hold_context_media(
        &self,
        lease: &Lease,
        request: &HistoricalMediaReadRequest,
    ) -> Result<MediaReadAdmission, Error> {
        request.validate()?;
        let lease = lease.clone();
        let request = request.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            let grant = verify_context_media_access(tx, &lease, &request)?;
            let admission = admit(tx, grant)?;
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(admission)
        })
        .await
    }
    async fn finish_media_read(&self, grant: &MediaReadGrant) -> Result<(), Error> {
        let original = grant.record().clone();
        if original.authority() != self.logical_identity() {
            return Err(db_error("media hold belongs to another authority"));
        }
        self.transaction(move |tx| {
            let prior =
                load(tx, original.id())?.ok_or_else(|| db_error("media reader hold missing"))?;
            let finished = prior.finish(&original)?;
            if prior != finished {
                let changed = tx
                    .execute(
                        "UPDATE agent_runtime_media_reads SET released=1,
                        digest=?2,payload=?3 WHERE hold_id=?1 AND digest=?4",
                        params![
                            prior.id(),
                            crate::system::content_digest(&finished)?,
                            serde_json::to_string(&finished).map_err(db_error)?,
                            crate::system::content_digest(&prior)?
                        ],
                    )
                    .map_err(db_error)?;
                if changed != 1 {
                    return Err(db_error("media read release changed concurrently"));
                }
            }
            Ok(())
        })
        .await
    }
}
