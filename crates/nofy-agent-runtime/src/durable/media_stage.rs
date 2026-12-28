//! SQLite pre-publication media rows use the original Runtime authority.
//! There is no separate side database or Agent-facing lookup by digest.
use super::*;
use crate::media::{
    MediaInventoryEntry, MediaInventoryPage, MediaInventoryRequest, MediaStage, MediaStageCatalog,
    MediaStageCommand, MediaStageTicket,
};
use async_trait::async_trait;

pub(super) fn install(db: &Connection) -> Result<(), Error> {
    db.execute_batch(
        "CREATE TABLE agent_runtime_media_objects(
            incarnation TEXT PRIMARY KEY NOT NULL,
            reference_id TEXT NOT NULL UNIQUE,
            digest TEXT NOT NULL,
            payload TEXT NOT NULL
        );",
    )
    .map_err(db_error)?;
    probe(db)
}

pub(super) fn probe(db: &Connection) -> Result<(), Error> {
    db.prepare(
        "SELECT incarnation,reference_id,digest,payload FROM agent_runtime_media_objects LIMIT 0",
    )
    .map_err(db_error)?;
    Ok(())
}

fn existing(tx: &Transaction<'_>, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error> {
    let record: Option<(String, String, String)> = tx
        .query_row(
            "SELECT reference_id,digest,payload FROM agent_runtime_media_objects WHERE incarnation=?1",
            [ticket.incarnation().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_error)?;
    record
        .map(|(reference_id, digest, payload)| {
            let stage: MediaStage = serde_json::from_str(&payload).map_err(db_error)?;
            if crate::system::content_digest(&stage)? != digest
                || reference_id != ticket.reference_id()
            {
                return Err(db_error("media stage record digest changed"));
            }
            stage.validate_for(ticket)?;
            Ok(stage)
        })
        .transpose()
}

/// Called only by the original job admission transaction (including replay).
/// No reference is reachable if the job insert or any later admission step
/// rolls back. No scan/table access when the job contains no media.
pub(crate) fn publish_job_media(
    tx: &Transaction<'_>,
    submission: &crate::runtime_contract::ProgramSubmission,
    allow_publish: bool,
) -> Result<(), Error> {
    publish_media_sources(
        tx,
        crate::media::job_media_references(submission)?,
        allow_publish,
    )
}

pub(crate) fn publish_media_sources(
    tx: &Transaction<'_>,
    references: Vec<(
        crate::media::MediaSourceOrigin,
        &crate::media::MediaReference,
    )>,
    allow_publish: bool,
) -> Result<(), Error> {
    if references.is_empty() {
        return Ok(());
    }
    let authority: String = tx
        .query_row("SELECT nofy_lease_authority()", [], |row| row.get(0))
        .map_err(db_error)?;
    for (origin, reference) in references {
        let original = crate::durable::media_read::source_stage(tx, reference.id())?;
        let published =
            original
                .clone()
                .publish_source(&authority, &origin, reference, allow_publish)?;
        update_stage(tx, &original, &published)?;
    }
    Ok(())
}

fn update_stage(tx: &Transaction<'_>, prior: &MediaStage, next: &MediaStage) -> Result<(), Error> {
    if prior == next {
        return Ok(());
    }
    const UPDATE: &str = "UPDATE agent_runtime_media_objects SET digest=?2,payload=?3 \
        WHERE incarnation=?1 AND digest=?4";
    let incarnation = prior.ticket().incarnation().as_str();
    let digest = crate::system::content_digest(next)?;
    let payload = serde_json::to_string(next).map_err(db_error)?;
    let previous = crate::system::content_digest(prior)?;
    let changed = tx
        .execute(UPDATE, params![incarnation, digest, payload, previous])
        .map_err(db_error)?;
    if changed != 1 {
        return Err(db_error("media stage changed concurrently"));
    }
    Ok(())
}

pub(crate) fn recipient_composition(
    tx: &Transaction<'_>,
    address: &crate::mailbox::InputAddress,
    key: &str,
) -> Result<String, Error> {
    let composition = if address.run_id == address.root_run_id {
        let payload: String = tx
            .query_row(
                "SELECT payload FROM agent_runtime_runs WHERE id=?1",
                [&address.root_run_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        let root: crate::history::ExecutionRecord =
            serde_json::from_str(&payload).map_err(db_error)?;
        if root.run_id != address.run_id
            || root.thread_id != address.thread_id
            || root.snapshot.name() != address.agent
        {
            return Err(db_error("media recipient root identity changed"));
        }
        root.composition
    } else {
        let child_key =
            serde_json::to_string(&(&address.root_run_id, &address.run_id)).map_err(db_error)?;
        let payload: String = tx
            .query_row(
                "SELECT payload FROM agent_runtime_children WHERE key=?1 AND mode='attached'",
                [&child_key],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        let child: crate::history::ChildRunRecord =
            serde_json::from_str(&payload).map_err(db_error)?;
        if child.root_run_id != address.root_run_id
            || child.run_id != address.run_id
            || child.thread_id != address.thread_id
            || child.agent_name != address.agent
            || child.checkpoint_key.as_deref() != Some(key)
            || child.status != "running"
        {
            return Err(db_error("media recipient child identity changed"));
        }
        child.composition
    };
    Ok(composition)
}

pub(crate) fn publish_tool_media(
    tx: &Transaction<'_>,
    lease: &crate::lease::Lease,
    key: &str,
    expected: Option<i64>,
    checkpoint: &crate::Checkpoint,
    commit: &crate::media::ToolMediaCommit,
) -> Result<(), Error> {
    crate::mailbox::verify_active_media_recipient(tx, lease, commit.address())?;
    let composition = recipient_composition(tx, commit.address(), key)?;
    let (revision, payload): (i64, String) = tx
        .query_row(
            "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| db_error("tool media previous checkpoint missing"))?;
    let previous = crate::durable::decode_checkpoint_payload(tx, key, &payload)?;
    if Some(revision) != expected
        || i64::try_from(previous.revision).ok() != Some(revision)
        || previous.composition != composition
    {
        return Err(db_error("tool media previous checkpoint identity changed"));
    }
    let (references, proof) = commit.verify(key, &previous, checkpoint)?;
    for admission in references {
        let origin = admission.origin;
        let reference = admission.reference;
        let previously_retained = admission.previously_retained;
        let stage = crate::durable::media_read::source_stage(tx, reference.id())?;
        let confirmed = stage.clone().confirm_tool(
            lease.authority(),
            &origin,
            &reference,
            &proof,
            previously_retained,
        )?;
        update_stage(tx, &stage, &confirmed)?;
    }
    Ok(())
}

/// Commit the immutable acceptance proof in the very same transaction as
/// the native Delivered acknowledgement; replay never creates a new proof.
pub(crate) fn confirm_mailbox_media(
    tx: &Transaction<'_>,
    delivery: &crate::mailbox::MailDelivery,
    replay: bool,
) -> Result<(), Error> {
    if matches!(
        &delivery.envelope.input,
        crate::mailbox::MailInput::PeerMedia { .. }
    ) {
        return crate::durable::media_handoff::confirm(tx, delivery, replay);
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
        let composition = recipient_composition(tx, address, &key)?;
        let (revision, payload): (u64, String) = tx
            .query_row(
                "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| db_error("mailbox media checkpoint missing"))?;
        let cp = crate::durable::decode_checkpoint_payload(tx, &key, &payload)?;
        if cp.revision != revision || cp.version != 1 || cp.composition != composition {
            return Err(db_error("mailbox media checkpoint identity changed"));
        }
        Some(crate::media::MailboxMediaAcceptance::from_checkpoint(
            delivery, &cp,
        )?)
    };
    for (origin, reference) in references {
        let stage = crate::durable::media_read::source_stage(tx, reference.id())?;
        let confirmed =
            stage
                .clone()
                .confirm_mailbox(&origin, reference, delivery, proof.as_ref())?;
        update_stage(tx, &stage, &confirmed)?;
    }
    Ok(())
}

impl SqliteStore {
    fn verify_media_ticket(&self, ticket: &MediaStageTicket) -> Result<(), Error> {
        ticket.validate()?;
        if ticket.authority() != self.logical_identity() {
            return Err(db_error("media stage belongs to another authority"));
        }
        Ok(())
    }
}

#[async_trait]
impl MediaStageCatalog for SqliteStore {
    async fn offer_peer_media(
        &self,
        lease: &crate::lease::Lease,
        intent: &crate::media::PeerMediaIntent,
    ) -> Result<crate::mailbox::MailDelivery, Error> {
        let lease = lease.clone();
        let intent = intent.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            let delivery = crate::durable::media_handoff::issue(tx, &lease, &intent)?;
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(delivery)
        })
        .await
    }

    async fn mutate_media_stage(
        &self,
        ticket: &MediaStageTicket,
        command: MediaStageCommand,
    ) -> Result<MediaStage, Error> {
        self.verify_media_ticket(ticket)?;
        let ticket = ticket.clone();
        self.transaction(move |tx| {
            let prior = existing(tx, &ticket)?;
            let stage = command.apply(&ticket, prior.clone())?;
            if prior.as_ref() != Some(&stage) {
                let digest = crate::system::content_digest(&stage)?;
                let payload = serde_json::to_string(&stage).map_err(db_error)?;
                let changed = if let Some(prior) = prior {
                    tx.execute(
                        "UPDATE agent_runtime_media_objects SET digest=?2,payload=?3 WHERE incarnation=?1 AND digest=?4",
                        params![ticket.incarnation().as_str(), digest, payload, crate::system::content_digest(&prior)?],
                    )
                } else {
                    tx.execute(
                        "INSERT INTO agent_runtime_media_objects(incarnation,reference_id,digest,payload) VALUES(?1,?2,?3,?4)",
                        params![ticket.incarnation().as_str(), ticket.reference_id(), digest, payload],
                    )
                }.map_err(db_error)?;
                if changed != 1 {
                    return Err(db_error("media stage changed concurrently"));
                }
            }
            Ok(stage)
        }).await
    }

    async fn checkpoint_media_evidence(
        &self,
        key: &str,
    ) -> Result<Option<crate::media::CheckpointMediaEvidence>, Error> {
        let key = key.to_owned();
        self.read_transaction(move |tx| {
            let row: Option<(u64, String)> = tx
                .query_row(
                    "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                    [&key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            row.map(|(revision, payload)| {
                let cp = crate::durable::decode_checkpoint_payload(tx, &key, &payload)?;
                if cp.revision != revision {
                    return Err(db_error("checkpoint media evidence revision changed"));
                }
                crate::media::CheckpointMediaEvidence::observe(&cp)
            })
            .transpose()
        })
        .await
    }

    async fn audit_media_history(
        &self,
        reference_id: &str,
    ) -> Result<crate::media::MediaHistoryAudit, Error> {
        let mut audit = crate::media::MediaHistoryAudit::new(reference_id)?;
        self.read_transaction(move |tx| {
            let mut stmt = tx
                .prepare("SELECT key,revision,payload FROM agent_runtime_checkpoints ORDER BY key")
                .map_err(db_error)?;
            let mut rows = stmt.query([]).map_err(db_error)?;
            while let Some(row) = rows.next().map_err(db_error)? {
                let key: String = row.get(0).map_err(db_error)?;
                let revision: u64 = row.get(1).map_err(db_error)?;
                let payload: String = row.get(2).map_err(db_error)?;
                let cp = crate::durable::decode_checkpoint_payload(tx, &key, &payload)?;
                if cp.revision != revision {
                    return Err(db_error("history audit checkpoint revision changed"));
                }
                audit.checkpoint(&key, &cp)?;
            }
            // One chunk at a time; even detached retained bytes are evidence.
            let mut stmt = tx
                .prepare("SELECT digest FROM agent_runtime_history_blobs_v1 ORDER BY digest")
                .map_err(db_error)?;
            let mut rows = stmt.query([]).map_err(db_error)?;
            while let Some(row) = rows.next().map_err(db_error)? {
                let digest: String = row.get(0).map_err(db_error)?;
                let blob = super::history_catalog::blob(tx, &digest)?;
                audit.chunk(&digest, &blob.decode()?)?;
            }
            Ok(audit)
        })
        .await
    }

    async fn media_inventory(
        &self,
        request: MediaInventoryRequest,
    ) -> Result<MediaInventoryPage, Error> {
        request.validate()?;
        let authority = self.logical_identity().to_owned();
        self.read_transaction(move |tx| {
            let mut stmt = tx.prepare("SELECT m.incarnation,m.reference_id,m.digest,m.payload,
                EXISTS(SELECT 1 FROM agent_runtime_media_reads r WHERE r.incarnation=m.incarnation AND r.released=0),
                EXISTS(SELECT 1 FROM agent_runtime_media_handoffs h WHERE h.reference_id=m.reference_id)
                FROM agent_runtime_media_objects m WHERE m.incarnation>?1
                ORDER BY m.incarnation LIMIT ?2").map_err(db_error)?;
            let cursor = request.after.as_ref().map_or("", |id| id.as_str());
            let mut rows = stmt.query(params![cursor, i64::from(request.limit)+1]).map_err(db_error)?;
            let mut entries = Vec::new();
            while let Some(row) = rows.next().map_err(db_error)? {
                let incarnation: String = row.get(0).map_err(db_error)?;
                let reference_id: String = row.get(1).map_err(db_error)?;
                let digest: String = row.get(2).map_err(db_error)?;
                let payload: String = row.get(3).map_err(db_error)?;
                entries.push(MediaInventoryEntry::from_catalog_row(&authority,
                    serde_json::from_str(&payload).map_err(db_error)?, &incarnation,
                    &reference_id, &digest, row.get::<_, bool>(4).map_err(db_error)?,
                    row.get::<_, bool>(5).map_err(db_error)?)?);
            }
            Ok(MediaInventoryPage::bounded(entries, request.limit))
        }).await
    }

    async fn media_stage(&self, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error> {
        self.verify_media_ticket(ticket)?;
        let ticket = ticket.clone();
        self.read_transaction(move |tx| existing(tx, &ticket)).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaStageState, MediaStageTicket, catalog_contract};

    #[tokio::test]
    async fn checkpoint_media_evidence_reads_native_cold_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let key =
            crate::media::checkpoint_evidence_contract(&store, store.logical_identity()).await;
        // Physical v3 root, rather than a v1 full-vector stand-in.
        let db = Connection::open(&path).unwrap();
        let version: u64 = db.query_row(
            "SELECT json_extract(payload,'$.version') FROM agent_runtime_checkpoints WHERE key=?1",
            [&key], |row| row.get(0),
        ).unwrap();
        assert_eq!(version, 3);
        drop(store);
        let reopened = SqliteStore::open(&path).unwrap();
        let recovered = reopened
            .checkpoint_media_evidence(&key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.revision, 4);
        assert_eq!(recovered.references.len(), 1);
    }

    #[tokio::test]
    async fn durable_media_staging_reopens_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let ticket = catalog_contract(&store, store.logical_identity()).await;
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        assert!(matches!(
            store.media_stage(&ticket).await.unwrap().unwrap().state(),
            MediaStageState::Abandoned { verified: Some(_) }
        ));
        let id = ticket.incarnation().as_str().to_owned();
        store
            .transaction(move |tx| {
                tx.execute(
                    "UPDATE agent_runtime_media_objects SET digest='tampered' WHERE incarnation=?1",
                    [id],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(store.media_stage(&ticket).await.is_err());
        assert!(
            store
                .media_inventory(MediaInventoryRequest {
                    after: None,
                    limit: 128
                })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn media_reference_is_atomic_with_original_job_admission() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let ticket = crate::media::publication_contract(&store, store.logical_identity()).await;
        drop(store);
        let reopened = SqliteStore::open(&path).unwrap();
        use crate::runtime_contract::{RuntimeAuthorityPort, RuntimeHandle};
        let handle = RuntimeHandle::erase(reopened.clone());
        let media = handle
            .media_catalog()
            .expect("native same-authority media capability");
        assert_eq!(
            media.media_stage(&ticket).await.unwrap(),
            reopened.media_stage(&ticket).await.unwrap()
        );
        assert!(matches!(
            reopened
                .media_stage(&ticket)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MediaStageState::Reachable { .. }
        ));
    }

    #[tokio::test]
    async fn migrates_legacy_schema_but_never_recreates_missing_v2_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        store.transaction(|tx| {
            tx.execute_batch("DROP TABLE agent_runtime_media_handoffs; DROP TABLE agent_runtime_media_reads; DROP TABLE agent_runtime_media_objects; DROP TABLE agent_runtime_history_roots_v1; DROP TABLE agent_runtime_history_nodes_v1; DROP TABLE agent_runtime_history_blobs_v1; UPDATE agent_runtime_schema SET version=1;").map_err(db_error)?;
            Ok(())
        }).await.unwrap();
        drop(store);
        let upgraded = SqliteStore::open(&path).unwrap();
        let ticket = MediaStageTicket::fresh(
            upgraded.logical_identity().to_owned(),
            "store".into(),
            crate::media::JobMediaOrigin {
                run_id: "migration".into(),
                thread_id: "migration".into(),
                attachment_index: 0,
            },
            "image/png".into(),
        )
        .unwrap();
        assert_eq!(
            upgraded
                .mutate_media_stage(&ticket, MediaStageCommand::Reserve)
                .await
                .unwrap()
                .state(),
            &MediaStageState::Reserved
        );
        upgraded
            .transaction(|tx| {
                tx.execute_batch("DROP TABLE agent_runtime_media_objects;")
                    .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(upgraded);
        assert!(SqliteStore::open(&path).is_err());
    }
    #[tokio::test]
    async fn media_reader_schema_v2_upgrade_preserves_original_catalog_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let ticket = catalog_contract(&store, store.logical_identity()).await;
        let original = store.media_stage(&ticket).await.unwrap().unwrap();
        store.transaction(|tx| {
            tx.execute_batch("DROP TABLE agent_runtime_media_handoffs; DROP TABLE agent_runtime_media_reads; DROP TABLE agent_runtime_history_roots_v1; DROP TABLE agent_runtime_history_nodes_v1; DROP TABLE agent_runtime_history_blobs_v1; UPDATE agent_runtime_schema SET version=2;")
                .map_err(db_error)?;
            Ok(())
        }).await.unwrap();
        drop(store);
        let upgraded = SqliteStore::open(&path).unwrap();
        assert_eq!(
            upgraded.media_stage(&ticket).await.unwrap().unwrap(),
            original
        );
        upgraded
            .transaction(|tx| {
                let version: i64 = tx
                    .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
                    .map_err(db_error)?;
                assert_eq!(version, 5);
                super::super::media_read::probe(tx)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(upgraded);
        let reopened = SqliteStore::open(&path).unwrap();
        assert_eq!(
            reopened.media_stage(&ticket).await.unwrap().unwrap(),
            original
        );
        reopened
            .transaction(|tx| {
                tx.execute_batch("DROP TABLE agent_runtime_media_reads")
                    .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(reopened);
        assert!(
            SqliteStore::open(&path).is_err(),
            "marked reader catalog must never be recreated"
        );
    }
}
