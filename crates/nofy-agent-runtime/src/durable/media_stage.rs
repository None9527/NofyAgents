//! SQLite pre-publication media rows use the original Runtime authority.
//! There is no separate side database or Agent-facing lookup by digest.
use super::*;
use crate::media::{MediaStage, MediaStageCatalog, MediaStageCommand, MediaStageTicket};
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
        let row: Option<(String, String, String)> = tx.query_row(
            "SELECT incarnation,digest,payload FROM agent_runtime_media_objects WHERE reference_id=?1",
            [reference.id()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(db_error)?;
        let (incarnation, digest, payload) =
            row.ok_or_else(|| db_error("media source reservation missing"))?;
        let original: MediaStage = serde_json::from_str(&payload).map_err(db_error)?;
        if original.ticket().incarnation().as_str() != incarnation
            || crate::system::content_digest(&original)? != digest
        {
            return Err(db_error("media stage record identity changed"));
        }
        let published =
            original
                .clone()
                .publish_source(&authority, &origin, reference, allow_publish)?;
        if published != original {
            let changed = tx.execute(
                "UPDATE agent_runtime_media_objects SET digest=?2,payload=?3 WHERE incarnation=?1 AND digest=?4",
                params![incarnation, crate::system::content_digest(&published)?, serde_json::to_string(&published).map_err(db_error)?, digest],
            ).map_err(db_error)?;
            if changed != 1 {
                return Err(db_error("media reference publication changed concurrently"));
            }
        }
    }
    Ok(())
}

fn recipient_composition(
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
    for (origin, reference) in references {
        let stage = crate::durable::media_read::source_stage(tx, reference.id())?;
        let confirmed =
            stage
                .clone()
                .confirm_tool(lease.authority(), &origin, &reference, &proof)?;
        if confirmed != stage {
            let changed=tx.execute(
                "UPDATE agent_runtime_media_objects SET digest=?2,payload=?3 WHERE incarnation=?1 AND digest=?4",
                params![stage.ticket().incarnation().as_str(),crate::system::content_digest(&confirmed)?,
                    serde_json::to_string(&confirmed).map_err(db_error)?,crate::system::content_digest(&stage)?],
            ).map_err(db_error)?;
            if changed != 1 {
                return Err(db_error("tool media publication changed concurrently"));
            }
        }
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
        if confirmed != stage {
            let changed = tx.execute(
                "UPDATE agent_runtime_media_objects SET digest=?2,payload=?3 WHERE incarnation=?1 AND digest=?4",
                params![stage.ticket().incarnation().as_str(), crate::system::content_digest(&confirmed)?,
                    serde_json::to_string(&confirmed).map_err(db_error)?, crate::system::content_digest(&stage)?],
            ).map_err(db_error)?;
            if changed != 1 {
                return Err(db_error("mailbox media acceptance changed concurrently"));
            }
        }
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
            tx.execute_batch("DROP TABLE agent_runtime_media_reads; DROP TABLE agent_runtime_media_objects; UPDATE agent_runtime_schema SET version=1;").map_err(db_error)?;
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
            tx.execute_batch("DROP TABLE agent_runtime_media_reads; UPDATE agent_runtime_schema SET version=2;")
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
                assert_eq!(version, 3);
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
