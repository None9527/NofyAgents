//! The network databases implement the identical native hold contract.
use super::*;
use crate::media::{
    HistoricalMediaReadRequest, JobMediaReadCatalog, MediaReadAdmission, MediaReadGrant,
    MediaReadRecord, MediaReadRequest, MediaStage,
};
use async_trait::async_trait;

impl NetworkRuntimeCore {
    pub(super) async fn read_media_hold(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
    ) -> Result<Option<MediaReadRecord>, Error> {
        let stmt = self.query(
            "SELECT incarnation,released,digest,payload
                FROM nofy_runtime_media_reads_v1 WHERE hold_id=$1 FOR UPDATE",
            "SELECT incarnation,released,digest,payload
                FROM nofy_runtime_media_reads_v1 WHERE hold_id=? FOR UPDATE",
        );
        let row = sqlx::query(stmt)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| {
            let record: MediaReadRecord =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            record.validate()?;
            if record.id() != id
                || record.incarnation()
                    != row.try_get::<String, _>("incarnation").map_err(db_error)?
                || i64::from(record.released())
                    != row.try_get::<i64, _>("released").map_err(db_error)?
                || crate::system::content_digest(&record)?
                    != row.try_get::<String, _>("digest").map_err(db_error)?
            {
                return Err(invalid("media read hold identity changed"));
            }
            Ok(record)
        })
        .transpose()
    }

    pub(super) async fn read_media_source(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
    ) -> Result<MediaStage, Error> {
        let stmt = self.query(
            "SELECT incarnation,digest,payload
                FROM nofy_runtime_media_objects_v1 WHERE reference_id=$1 FOR UPDATE",
            "SELECT incarnation,digest,payload
                FROM nofy_runtime_media_objects_v1 WHERE reference_id=? FOR UPDATE",
        );
        let row = sqlx::query(stmt)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("media reference missing"))?;
        let stage: MediaStage = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
        if stage.ticket().incarnation().as_str()
            != row.try_get::<String, _>("incarnation").map_err(db_error)?
            || stage.ticket().reference_id() != id
            || crate::system::content_digest(&stage)?
                != row.try_get::<String, _>("digest").map_err(db_error)?
        {
            return Err(invalid("media reference identity changed"));
        }
        Ok(stage)
    }
    async fn admit_media_read(
        &self,
        tx: &mut NativeTransaction<'_>,
        grant: MediaReadGrant,
    ) -> Result<MediaReadAdmission, Error> {
        let record = grant.record();
        Ok(
            if let Some(prior) = self.read_media_hold(tx, record.id()).await? {
                grant.verify_replay(&prior)?;
                MediaReadAdmission::AlreadyHeld
            } else {
                let stmt = self.query(
                    "INSERT INTO nofy_runtime_media_reads_v1
                    (hold_id,incarnation,released,digest,payload)
                    VALUES($1,$2,0,$3,$4)",
                    "INSERT INTO nofy_runtime_media_reads_v1
                    (hold_id,incarnation,released,digest,payload)
                    VALUES(?,?,0,?,?)",
                );
                sqlx::query(stmt)
                    .bind(record.id())
                    .bind(record.incarnation())
                    .bind(crate::system::content_digest(record)?)
                    .bind(encode(record)?)
                    .execute(&mut **tx)
                    .await
                    .map_err(db_error)?;
                MediaReadAdmission::Granted(Box::new(grant))
            },
        )
    }
    /// Verify source and reader lineage in the caller's fenced native
    /// transaction; do not create a hold or access physical bytes.
    pub(super) async fn verify_context_media_access(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        request: &HistoricalMediaReadRequest,
    ) -> Result<MediaReadGrant, Error> {
        request.validate()?;
        let thread = self
            .lock_thread(tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("media reader thread missing"))?;
        if thread.active != request.reader_run_id() {
            return Err(invalid(
                "historical reader no longer owns this active thread",
            ));
        }
        let reader = self
            .read_job(tx, request.reader_run_id(), true)
            .await?
            .ok_or_else(|| invalid("historical reader job missing"))?;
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
        if let Some((record, delivery)) = self
            .accepted_peer_media_for(tx, &current, request.reference().id())
            .await?
        {
            super::mailbox::verify_active_media_recipient(self, tx, lease, &current).await?;
            let stage = self.read_media_source(tx, request.reference().id()).await?;
            let same_root = stage.ticket().origin().root_run_id() == reader.submission.run_id;
            let source = self
                .read_job(tx, stage.ticket().origin().root_run_id(), same_root)
                .await?
                .ok_or_else(|| invalid("peer media original source job missing"))?;
            let original = match stage.ticket().origin() {
                crate::media::MediaSourceOrigin::Mailbox(origin) => {
                    Some(super::mailbox::media_delivery(self, tx, origin).await?)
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
            super::mailbox::verify_active_media_recipient(self, tx, lease, address).await?;
            let stage = self.read_media_source(tx, request.reference().id()).await?;
            let grant = match stage.ticket().origin() {
                crate::media::MediaSourceOrigin::Mailbox(origin) => {
                    let delivery = super::mailbox::media_delivery(self, tx, origin).await?;
                    MediaReadGrant::authorize_child_mailbox(
                        lease, &reader, &stage, &delivery, request,
                    )?
                }
                crate::media::MediaSourceOrigin::Tool(_) => {
                    MediaReadGrant::authorize_tool(lease, &reader, &reader, &stage, request, false)?
                }
                _ => return Err(invalid("attached recipient cannot read another producer")),
            };
            return Ok(grant);
        }
        let stage = self.read_media_source(tx, request.reference().id()).await?;
        // A closed source is immutable. Read a foreign job without taking its
        // thread writer lock and prove the exact branch lineage before issuing
        // a hold; unrelated source IDs never become capabilities.
        let same_thread = stage.ticket().origin().thread_id() == reader.submission.thread_id;
        let source = self
            .read_job(tx, stage.ticket().origin().root_run_id(), same_thread)
            .await?
            .ok_or_else(|| invalid("historical source job missing"))?;
        if let Some(peer) = self
            .historical_root_peer_media_for(tx, &reader, request.reference(), None)
            .await?
        {
            let original = match stage.ticket().origin() {
                crate::media::MediaSourceOrigin::Mailbox(origin) => {
                    Some(super::mailbox::media_delivery(self, tx, origin).await?)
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
            self.verify_inherited_media(tx, &reader, &source, request.reference())
                .await?;
        }
        let grant = match stage.ticket().origin() {
            crate::media::MediaSourceOrigin::Job(_) if inherited => {
                MediaReadGrant::authorize_inherited(lease, &reader, &source, &stage, request)?
            }
            crate::media::MediaSourceOrigin::Job(_) => {
                MediaReadGrant::authorize_historical(lease, &reader, &source, &stage, request)?
            }
            crate::media::MediaSourceOrigin::Mailbox(origin) => {
                let delivery = super::mailbox::media_delivery(self, tx, origin).await?;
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
}
#[async_trait]
impl JobMediaReadCatalog for NetworkRuntimeCore {
    async fn hold_job_media(
        &self,
        lease: &Lease,
        request: &MediaReadRequest,
    ) -> Result<MediaReadAdmission, Error> {
        request.validate()?;
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let thread = self
            .lock_thread(&mut tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("media reader thread missing"))?;
        if thread.active != request.job_origin()?.run_id {
            return Err(invalid("media source no longer owns this active thread"));
        }
        let job = self
            .read_job(&mut tx, &request.job_origin()?.run_id, true)
            .await?
            .ok_or_else(|| invalid("media source job missing"))?;
        let stage = self
            .read_media_source(&mut tx, request.reference().id())
            .await?;
        let grant = MediaReadGrant::authorize(lease, &job, &stage, request)?;
        let admission = self.admit_media_read(&mut tx, grant).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(admission)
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
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let grant = self
            .verify_context_media_access(&mut tx, lease, request)
            .await?;
        let admission = self.admit_media_read(&mut tx, grant).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(admission)
    }

    async fn finish_media_read(&self, grant: &MediaReadGrant) -> Result<(), Error> {
        let original = grant.record();
        if original.authority() != self.authority_identity() {
            return Err(invalid("media hold belongs to another authority"));
        }
        let mut tx = self.begin().await?;
        let prior = self
            .read_media_hold(&mut tx, original.id())
            .await?
            .ok_or_else(|| invalid("media reader hold missing"))?;
        let finished = prior.finish(original)?;
        if prior != finished {
            let stmt = self.query(
                "UPDATE nofy_runtime_media_reads_v1 SET released=1,
                        digest=$2,payload=$3 WHERE hold_id=$1 AND digest=$4",
                "UPDATE nofy_runtime_media_reads_v1 SET released=1,
                        digest=?,payload=? WHERE hold_id=? AND digest=?",
            );
            let digest = crate::system::content_digest(&finished)?;
            let previous = crate::system::content_digest(&prior)?;
            let payload = encode(&finished)?;
            let query = match self.dialect {
                NetworkDialect::Postgres => sqlx::query(stmt)
                    .bind(prior.id())
                    .bind(digest)
                    .bind(payload)
                    .bind(previous),
                NetworkDialect::MySql => sqlx::query(stmt)
                    .bind(digest)
                    .bind(payload)
                    .bind(prior.id())
                    .bind(previous),
            };
            if query
                .execute(&mut *tx)
                .await
                .map_err(db_error)?
                .rows_affected()
                != 1
            {
                return Err(invalid("media read release changed concurrently"));
            }
        }
        tx.commit().await
    }
}
