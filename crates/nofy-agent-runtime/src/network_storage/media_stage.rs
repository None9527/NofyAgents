//! Media stage metadata lives in the same native SQL authority and is
//! updated under its transaction and original identity check.
use super::*;
use crate::media::{
    MediaInventoryEntry, MediaInventoryPage, MediaInventoryRequest, MediaStage, MediaStageCatalog,
    MediaStageCommand, MediaStageTicket,
};
use async_trait::async_trait;

impl NetworkRuntimeCore {
    pub(super) async fn ensure_media_schema(&self) -> Result<(), Error> {
        // Serialize migration using the original authority marker. MySQL
        // DDL commits its own connection so execute it on another pooled
        // connection while the metadata transaction retains its row lock.
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let marker = sqlx::query(
            "SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        if self.decode_identity(&marker)? != self.identity {
            return Err(invalid("selected media schema authority changed"));
        }
        self.check_binding(&mut tx).await?;
        let version: i64 = marker.try_get("version").map_err(db_error)?;
        if version == 1 {
            let ddl = self.query(
                concat!(
                    "CREATE TABLE IF NOT EXISTS nofy_runtime_media_objects_v1 (",
                    "incarnation VARCHAR(36) PRIMARY KEY, reference_id VARCHAR(36) NOT NULL UNIQUE, ",
                    "digest VARCHAR(64) NOT NULL, payload TEXT NOT NULL)"
                ),
                concat!(
                    "CREATE TABLE IF NOT EXISTS nofy_runtime_media_objects_v1 (",
                    "incarnation VARCHAR(36) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, ",
                    "reference_id VARCHAR(36) CHARACTER SET ascii COLLATE ascii_bin NOT NULL UNIQUE, ",
                    "digest VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, ",
                    "payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL) ENGINE=InnoDB"
                ),
            );
            sqlx::query(ddl)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
            if sqlx::query("SELECT incarnation FROM nofy_runtime_media_objects_v1 LIMIT 1")
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .is_some()
            {
                return Err(invalid("unmarked media catalog is populated"));
            }
            let changed = sqlx::query(
                "UPDATE nofy_runtime_authority_v1 SET version=2 WHERE slot=1 AND version=1",
            )
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
            if changed != 1 {
                return Err(invalid("media schema version changed concurrently"));
            }
        }
        // Once marked, never silently recreate a missing catalog.
        sqlx::query("SELECT incarnation,reference_id,digest,payload FROM nofy_runtime_media_objects_v1 LIMIT 0")
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        if version <= 2 {
            let ddl = self.query(
                "CREATE TABLE IF NOT EXISTS nofy_runtime_media_reads_v1 (hold_id VARCHAR(36) PRIMARY KEY, incarnation VARCHAR(36) NOT NULL, released BIGINT NOT NULL CHECK(released IN(0,1)), digest VARCHAR(64) NOT NULL, payload TEXT NOT NULL)",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_media_reads_v1 (hold_id VARCHAR(36) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, incarnation VARCHAR(36) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, released BIGINT NOT NULL CHECK(released IN(0,1)), digest VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, INDEX nofy_media_read_incarnation (incarnation,released)) ENGINE=InnoDB",
            );
            sqlx::query(ddl)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
            if matches!(self.dialect, NetworkDialect::Postgres) {
                sqlx::query("CREATE INDEX IF NOT EXISTS nofy_media_read_incarnation ON nofy_runtime_media_reads_v1(incarnation,released)").execute(&self.pool).await.map_err(db_error)?;
            }
            if sqlx::query("SELECT hold_id FROM nofy_runtime_media_reads_v1 LIMIT 1")
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .is_some()
            {
                return Err(invalid("unmarked media reader catalog is populated"));
            }
            let changed = sqlx::query(
                "UPDATE nofy_runtime_authority_v1 SET version=3 WHERE slot=1 AND version=2",
            )
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
            if changed != 1 {
                return Err(invalid("media reader schema version changed concurrently"));
            }
        }
        sqlx::query("SELECT hold_id,incarnation,released,digest,payload FROM nofy_runtime_media_reads_v1 LIMIT 0")
            .fetch_optional(&mut *tx).await.map_err(db_error)?;
        if version <= 3 {
            let ddl = self.query(
                "CREATE TABLE IF NOT EXISTS nofy_runtime_media_handoffs_v1 (offer_id VARCHAR(80) PRIMARY KEY, mail_seq BIGINT NOT NULL UNIQUE, recipient_hash VARCHAR(64) NOT NULL, reference_id VARCHAR(36) NOT NULL, digest VARCHAR(64) NOT NULL, payload TEXT NOT NULL)",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_media_handoffs_v1 (offer_id VARCHAR(80) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, mail_seq BIGINT NOT NULL UNIQUE, recipient_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, reference_id VARCHAR(36) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, digest VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, INDEX nofy_media_handoff_recipient(recipient_hash,reference_id), INDEX nofy_media_handoff_reference(reference_id,mail_seq)) ENGINE=InnoDB",
            );
            sqlx::query(ddl)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
            if matches!(self.dialect, NetworkDialect::Postgres) {
                sqlx::query("CREATE INDEX IF NOT EXISTS nofy_media_handoff_recipient ON nofy_runtime_media_handoffs_v1(recipient_hash,reference_id)").execute(&self.pool).await.map_err(db_error)?;
                sqlx::query("CREATE INDEX IF NOT EXISTS nofy_media_handoff_reference ON nofy_runtime_media_handoffs_v1(reference_id,mail_seq)").execute(&self.pool).await.map_err(db_error)?;
            }
            if sqlx::query("SELECT offer_id FROM nofy_runtime_media_handoffs_v1 LIMIT 1")
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .is_some()
            {
                return Err(invalid("unmarked media handoff catalog is populated"));
            }
            let changed = sqlx::query(
                "UPDATE nofy_runtime_authority_v1 SET version=4 WHERE slot=1 AND version=3",
            )
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
            if changed != 1 {
                return Err(invalid("media handoff schema version changed concurrently"));
            }
        }
        sqlx::query("SELECT offer_id,mail_seq,recipient_hash,reference_id,digest,payload FROM nofy_runtime_media_handoffs_v1 LIMIT 0")
            .fetch_optional(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)
    }

    fn verify_media_ticket(&self, ticket: &MediaStageTicket) -> Result<(), Error> {
        ticket.validate()?;
        if ticket.authority() != self.authority_identity() {
            return Err(invalid("media stage belongs to another authority"));
        }
        Ok(())
    }

    async fn media_stage_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        ticket: &MediaStageTicket,
        lock: bool,
    ) -> Result<Option<MediaStage>, Error> {
        let stmt = if lock {
            self.query(
                "SELECT reference_id,digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=$1 FOR UPDATE",
                "SELECT reference_id,digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=? FOR UPDATE",
            )
        } else {
            self.query(
                "SELECT reference_id,digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=$1",
                "SELECT reference_id,digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=?",
            )
        };
        let row = sqlx::query(stmt)
            .bind(ticket.incarnation().as_str())
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| {
            let stage: MediaStage =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if crate::system::content_digest(&stage)?
                != row.try_get::<String, _>("digest").map_err(db_error)?
                || row.try_get::<String, _>("reference_id").map_err(db_error)?
                    != ticket.reference_id()
            {
                return Err(invalid("media stage record digest changed"));
            }
            stage.validate_for(ticket)?;
            Ok(stage)
        })
        .transpose()
    }
    async fn update_media_stage(
        &self,
        tx: &mut NativeTransaction<'_>,
        prior: &MediaStage,
        stage: &MediaStage,
    ) -> Result<(), Error> {
        let stmt = self.query(
                "UPDATE nofy_runtime_media_objects_v1 SET digest=$2,payload=$3 WHERE incarnation=$1 AND digest=$4",
                "UPDATE nofy_runtime_media_objects_v1 SET digest=?,payload=? WHERE incarnation=? AND digest=?",
            );
        let previous = crate::system::content_digest(prior)?;
        let digest = crate::system::content_digest(stage)?;
        let payload = encode(stage)?;
        let changed = match self.dialect {
            NetworkDialect::Postgres => sqlx::query(stmt)
                .bind(prior.ticket().incarnation().as_str())
                .bind(digest)
                .bind(payload)
                .bind(previous),
            NetworkDialect::MySql => sqlx::query(stmt)
                .bind(digest)
                .bind(payload)
                .bind(prior.ticket().incarnation().as_str())
                .bind(previous),
        }
        .execute(&mut **tx)
        .await
        .map_err(db_error)?
        .rows_affected();
        if changed != 1 {
            return Err(invalid("media stage changed concurrently"));
        }
        Ok(())
    }

    pub(super) async fn recipient_composition(
        &self,
        tx: &mut NativeTransaction<'_>,
        address: &crate::mailbox::InputAddress,
        key: &str,
    ) -> Result<String, Error> {
        let composition = if address.run_id == address.root_run_id {
            let (_, run) = self.lock_run_thread(tx, &address.root_run_id).await?;
            if run.record.run_id != address.run_id
                || run.record.thread_id != address.thread_id
                || run.record.snapshot.name() != address.agent
            {
                return Err(invalid("media recipient root identity changed"));
            }
            run.record.composition
        } else {
            let child = self
                .read_child(tx, &address.root_run_id, &address.run_id)
                .await?
                .ok_or_else(|| invalid("mailbox media child missing"))?;
            if child.root_run_id != address.root_run_id
                || child.run_id != address.run_id
                || child.thread_id != address.thread_id
                || child.agent_name != address.agent
                || child.checkpoint_key.as_deref() != Some(key)
                || child.status != "running"
            {
                return Err(invalid("media recipient child identity changed"));
            }
            child.composition
        };
        Ok(composition)
    }

    pub(super) async fn publish_tool_media(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &crate::lease::Lease,
        key: &str,
        expected: Option<u64>,
        checkpoint: &crate::Checkpoint,
        commit: &crate::media::ToolMediaCommit,
    ) -> Result<(), Error> {
        super::mailbox::verify_active_media_recipient(self, tx, lease, commit.address()).await?;
        let composition = self
            .recipient_composition(tx, commit.address(), key)
            .await?;
        let previous = self
            .load_checkpoint(tx, key, true)
            .await?
            .ok_or_else(|| invalid("tool media previous checkpoint missing"))?;
        if Some(previous.revision) != expected || previous.composition != composition {
            return Err(invalid("tool media previous checkpoint identity changed"));
        }
        let (references, proof) = commit.verify(key, &previous, checkpoint)?;
        for admission in references {
            let origin = admission.origin;
            let reference = admission.reference;
            let previously_retained = admission.previously_retained;
            let stage = self.read_media_source(tx, reference.id()).await?;
            let confirmed = stage.clone().confirm_tool(
                lease.authority(),
                &origin,
                &reference,
                &proof,
                previously_retained,
            )?;
            if confirmed != stage {
                self.update_media_stage(tx, &stage, &confirmed).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn confirm_mailbox_media(
        &self,
        tx: &mut NativeTransaction<'_>,
        delivery: &crate::mailbox::MailDelivery,
        replay: bool,
    ) -> Result<(), Error> {
        if matches!(
            &delivery.envelope.input,
            crate::mailbox::MailInput::PeerMedia { .. }
        ) {
            return self.confirm_peer_media(tx, delivery, replay).await;
        }
        let references = crate::media::mailbox_media_references(&delivery.envelope)?;
        if references.is_empty() {
            return Ok(());
        }
        let proof = if replay {
            None
        } else {
            let address = &delivery.envelope.address;
            let key = crate::state::checkpoint_key(&address.agent, &address.thread_id);
            let composition = self.recipient_composition(tx, address, &key).await?;
            let cp = self
                .load_checkpoint(tx, &key, true)
                .await?
                .ok_or_else(|| invalid("mailbox media checkpoint missing"))?;
            if cp.version != 1 || cp.composition != composition {
                return Err(invalid("mailbox media checkpoint identity changed"));
            }
            Some(crate::media::MailboxMediaAcceptance::from_checkpoint(
                delivery, &cp,
            )?)
        };
        for (origin, reference) in references {
            let stage = self.read_media_source(tx, reference.id()).await?;
            let confirmed =
                stage
                    .clone()
                    .confirm_mailbox(&origin, reference, delivery, proof.as_ref())?;
            if confirmed != stage {
                self.update_media_stage(tx, &stage, &confirmed).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn publish_job_media(
        &self,
        tx: &mut NativeTransaction<'_>,
        submission: &crate::runtime_contract::ProgramSubmission,
        allow_publish: bool,
    ) -> Result<(), Error> {
        self.publish_media_sources(
            tx,
            crate::media::job_media_references(submission)?,
            allow_publish,
        )
        .await
    }

    pub(super) async fn publish_media_sources(
        &self,
        tx: &mut NativeTransaction<'_>,
        references: Vec<(
            crate::media::MediaSourceOrigin,
            &crate::media::MediaReference,
        )>,
        allow_publish: bool,
    ) -> Result<(), Error> {
        for (origin, reference) in references {
            let stmt = self.query(
                "SELECT incarnation,digest,payload FROM nofy_runtime_media_objects_v1 WHERE reference_id=$1 FOR UPDATE",
                "SELECT incarnation,digest,payload FROM nofy_runtime_media_objects_v1 WHERE reference_id=? FOR UPDATE",
            );
            let row = sqlx::query(stmt)
                .bind(reference.id())
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?
                .ok_or_else(|| invalid("media source reservation missing"))?;
            let stage: MediaStage =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if stage.ticket().incarnation().as_str()
                != row.try_get::<String, _>("incarnation").map_err(db_error)?
                || crate::system::content_digest(&stage)?
                    != row.try_get::<String, _>("digest").map_err(db_error)?
            {
                return Err(invalid("media stage record identity changed"));
            }
            let published = stage.clone().publish_source(
                self.authority_identity(),
                &origin,
                reference,
                allow_publish,
            )?;
            if published != stage {
                self.update_media_stage(tx, &stage, &published).await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl MediaStageCatalog for NetworkRuntimeCore {
    async fn offer_peer_media(
        &self,
        lease: &Lease,
        intent: &crate::media::PeerMediaIntent,
    ) -> Result<crate::mailbox::MailDelivery, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let delivery = self.issue_peer_media(&mut tx, lease, intent).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(delivery)
    }

    async fn mutate_media_stage(
        &self,
        ticket: &MediaStageTicket,
        command: MediaStageCommand,
    ) -> Result<MediaStage, Error> {
        self.verify_media_ticket(ticket)?;
        let mut tx = self.begin().await?;
        let prior = self.media_stage_in_tx(&mut tx, ticket, true).await?;
        let fresh = matches!(&command, MediaStageCommand::ReserveFresh);
        let stage = command.apply(ticket, prior.clone())?;
        let committed = if prior.as_ref() == Some(&stage) {
            stage
        } else if let Some(prior) = prior {
            self.update_media_stage(&mut tx, &prior, &stage).await?;
            stage
        } else {
            // Fresh admission is a real unique insert, not the idempotent
            // conflict path. A concurrent first insert must fail here rather
            // than observing the winner and admitting a second byte stream.
            let stmt = if fresh {
                self.query(
                    "INSERT INTO nofy_runtime_media_objects_v1(incarnation,reference_id,digest,payload) VALUES($1,$2,$3,$4)",
                    "INSERT INTO nofy_runtime_media_objects_v1(incarnation,reference_id,digest,payload) VALUES(?,?,?,?)",
                )
            } else {
                self.query(
                    concat!(
                        "INSERT INTO nofy_runtime_media_objects_v1(incarnation,reference_id,digest,payload) ",
                        "VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING"
                    ),
                    concat!(
                        "INSERT INTO nofy_runtime_media_objects_v1(incarnation,reference_id,digest,payload) ",
                        "VALUES(?,?,?,?) ON DUPLICATE KEY UPDATE incarnation=incarnation"
                    ),
                )
            };
            sqlx::query(stmt)
                .bind(ticket.incarnation().as_str())
                .bind(ticket.reference_id())
                .bind(crate::system::content_digest(&stage)?)
                .bind(encode(&stage)?)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            // PostgreSQL may detect a concurrent identical reservation on
            // either unique index. Read back by incarnation and validate the
            // complete identity; a different incarnation sharing the reference
            // cannot replay. Fresh admission above remains a strict insert.
            self.media_stage_in_tx(&mut tx, ticket, true)
                .await?
                .ok_or_else(|| invalid("reserved media stage missing"))?
        };
        tx.commit().await?;
        Ok(committed)
    }

    async fn checkpoint_media_evidence(
        &self,
        key: &str,
    ) -> Result<Option<crate::media::CheckpointMediaEvidence>, Error> {
        let mut tx = self.begin().await?;
        // Cold diagnostic: lock the particular logical root on this native
        // transaction; no claim about unrelated roots or global snapshots.
        let cp = self.load_checkpoint(&mut tx, key, true).await?;
        let result = cp
            .as_ref()
            .map(crate::media::CheckpointMediaEvidence::observe)
            .transpose()?;
        tx.commit().await?;
        Ok(result)
    }

    async fn audit_media_history(
        &self,
        reference_id: &str,
    ) -> Result<crate::media::MediaHistoryAudit, Error> {
        let mut audit = crate::media::MediaHistoryAudit::new(reference_id)?;
        let mut tx = self.begin().await?;
        // Only identity columns are collected. Payloads are materialized
        // one at a time, and a concurrent disappearance is an error.
        let keys: Vec<String> = sqlx::query_scalar(
            "SELECT original_key FROM nofy_runtime_checkpoints_v1 ORDER BY key_hash",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        for key in keys {
            let cp = self
                .load_checkpoint(&mut tx, &key, false)
                .await?
                .ok_or_else(|| invalid("history audit checkpoint disappeared"))?;
            audit.checkpoint(&key, &cp)?;
        }
        let digests: Vec<String> =
            sqlx::query_scalar("SELECT digest FROM nofy_runtime_history_blobs_v1 ORDER BY digest")
                .fetch_all(&mut *tx)
                .await
                .map_err(db_error)?;
        for digest in digests {
            let blob = self.history_blob(&mut tx, &digest).await?;
            audit.chunk(&digest, &blob.decode()?)?;
        }
        tx.commit().await?;
        Ok(audit)
    }

    async fn media_inventory(
        &self,
        request: MediaInventoryRequest,
    ) -> Result<MediaInventoryPage, Error> {
        request.validate()?;
        let mut tx = self.begin().await?;
        let stmt = self.query(
            "SELECT m.incarnation,m.reference_id,m.digest,m.payload,
              CASE WHEN EXISTS(SELECT 1 FROM nofy_runtime_media_reads_v1 r WHERE r.incarnation=m.incarnation AND r.released=0) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END AS read_hint,
              CASE WHEN EXISTS(SELECT 1 FROM nofy_runtime_media_handoffs_v1 h WHERE h.reference_id=m.reference_id) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END AS peer_hint
              FROM nofy_runtime_media_objects_v1 m WHERE m.incarnation>$1 ORDER BY m.incarnation LIMIT $2",
            "SELECT m.incarnation,m.reference_id,m.digest,m.payload,
              CASE WHEN EXISTS(SELECT 1 FROM nofy_runtime_media_reads_v1 r WHERE r.incarnation=m.incarnation AND r.released=0) THEN CAST(1 AS SIGNED) ELSE CAST(0 AS SIGNED) END AS read_hint,
              CASE WHEN EXISTS(SELECT 1 FROM nofy_runtime_media_handoffs_v1 h WHERE h.reference_id=m.reference_id) THEN CAST(1 AS SIGNED) ELSE CAST(0 AS SIGNED) END AS peer_hint
              FROM nofy_runtime_media_objects_v1 m WHERE m.incarnation>? ORDER BY m.incarnation LIMIT ?",
        );
        let rows = sqlx::query(stmt)
            .bind(request.after.as_ref().map_or("", |id| id.as_str()))
            .bind(i64::from(request.limit) + 1)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            entries.push(MediaInventoryEntry::from_catalog_row(
                self.authority_identity(),
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?,
                &row.try_get::<String, _>("incarnation").map_err(db_error)?,
                &row.try_get::<String, _>("reference_id").map_err(db_error)?,
                &row.try_get::<String, _>("digest").map_err(db_error)?,
                row.try_get::<i64, _>("read_hint").map_err(db_error)? != 0,
                row.try_get::<i64, _>("peer_hint").map_err(db_error)? != 0,
            )?);
        }
        tx.commit().await?;
        Ok(MediaInventoryPage::bounded(entries, request.limit))
    }

    async fn media_stage(&self, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error> {
        self.verify_media_ticket(ticket)?;
        let mut tx = self.begin().await?;
        let stage = self.media_stage_in_tx(&mut tx, ticket, false).await?;
        tx.commit().await?;
        Ok(stage)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaStageState, catalog_contract};

    async fn contract(url: &str) {
        let store = NetworkRuntimeCore::connect(url).await.unwrap();
        let ticket = catalog_contract(&store, store.authority_identity()).await;
        let published =
            crate::media::publication_contract(&store, store.authority_identity()).await;
        drop(store);
        let reopened = NetworkRuntimeCore::connect(url).await.unwrap();
        assert!(matches!(
            reopened
                .media_stage(&published)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MediaStageState::Reachable { .. }
        ));
        assert!(matches!(
            reopened
                .media_stage(&ticket)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MediaStageState::Abandoned { verified: Some(_) }
        ));
    }

    async fn cold_history_contract(url: &str) {
        let store = NetworkRuntimeCore::connect(url).await.unwrap();
        let cold_key =
            crate::media::checkpoint_evidence_contract(&store, store.authority_identity()).await;
        let mut tx = store.begin().await.unwrap();
        let (_, payload) = store
            .load_checkpoint_payload(&mut tx, &cold_key, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&payload).unwrap()["version"],
            3
        );
        tx.commit().await.unwrap();

        drop(store);
        let reopened = NetworkRuntimeCore::connect(url).await.unwrap();
        let observed = reopened
            .checkpoint_media_evidence(&cold_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.revision, 4);
        assert_eq!(observed.references.len(), 1);
        let audit = reopened
            .audit_media_history(observed.references[0].reference.id())
            .await
            .unwrap();
        assert!(audit.matching_checkpoints.contains(&cold_key));
        assert!(!audit.matching_chunks.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires dedicated disposable PostgreSQL reclamation database"]
    async fn postgres_media_retention_cold_history_contract() {
        cold_history_contract(
            &std::env::var("NOFY_TEST_RUNTIME_MEDIA_RECLAMATION_POSTGRES_URL").unwrap(),
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires dedicated disposable MySQL reclamation database"]
    async fn mysql_media_retention_cold_history_contract() {
        cold_history_contract(
            &std::env::var("NOFY_TEST_RUNTIME_MEDIA_RECLAMATION_MYSQL_URL").unwrap(),
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires dedicated disposable PostgreSQL runtime database"]
    async fn postgres_media_stage_contract() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }

    #[tokio::test]
    #[ignore = "requires dedicated disposable MySQL runtime database"]
    async fn mysql_media_stage_contract() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }
}
