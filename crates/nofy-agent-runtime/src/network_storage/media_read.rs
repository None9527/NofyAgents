//! The network databases implement the identical native hold contract.
use super::*;
use crate::media::{
    JobMediaReadCatalog, MediaReadAdmission, MediaReadGrant, MediaReadRecord, MediaReadRequest,
    MediaStage,
};
use async_trait::async_trait;

impl NetworkRuntimeCore {
    async fn read_media_hold(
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

    async fn read_media_source(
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
        if thread.active != request.origin().run_id {
            return Err(invalid("media source no longer owns this active thread"));
        }
        let job = self
            .read_job(&mut tx, &request.origin().run_id, true)
            .await?
            .ok_or_else(|| invalid("media source job missing"))?;
        let stage = self
            .read_media_source(&mut tx, request.reference().id())
            .await?;
        let grant = MediaReadGrant::authorize(lease, &job, &stage, request)?;
        let record = grant.record();
        let admission = if let Some(prior) = self.read_media_hold(&mut tx, record.id()).await? {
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
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            MediaReadAdmission::Granted(Box::new(grant))
        };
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
