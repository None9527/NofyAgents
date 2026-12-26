//! SQLite pre-publication media rows use the original Runtime authority.
//! There is no separate side database or Agent-facing lookup by digest.
use super::*;
use crate::media::{MediaStage, MediaStageCatalog, MediaStageCommand, MediaStageTicket};
use async_trait::async_trait;

pub(super) fn install(db: &Connection) -> Result<(), Error> {
    db.execute_batch(
        "CREATE TABLE agent_runtime_media_objects(
            incarnation TEXT PRIMARY KEY NOT NULL,
            digest TEXT NOT NULL,
            payload TEXT NOT NULL
        );",
    )
    .map_err(db_error)?;
    probe(db)
}

pub(super) fn probe(db: &Connection) -> Result<(), Error> {
    db.prepare("SELECT incarnation,digest,payload FROM agent_runtime_media_objects LIMIT 0")
        .map_err(db_error)?;
    Ok(())
}

fn existing(tx: &Transaction<'_>, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error> {
    let record: Option<(String, String)> = tx
        .query_row(
            "SELECT digest,payload FROM agent_runtime_media_objects WHERE incarnation=?1",
            [ticket.incarnation().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    record
        .map(|(digest, payload)| {
            let stage: MediaStage = serde_json::from_str(&payload).map_err(db_error)?;
            if crate::system::content_digest(&stage)? != digest {
                return Err(db_error("media stage record digest changed"));
            }
            stage.validate_for(ticket)?;
            Ok(stage)
        })
        .transpose()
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
                        "INSERT INTO agent_runtime_media_objects(incarnation,digest,payload) VALUES(?1,?2,?3)",
                        params![ticket.incarnation().as_str(), digest, payload],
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
    async fn migrates_legacy_schema_but_never_recreates_missing_v2_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        store.transaction(|tx| {
            tx.execute_batch("DROP TABLE agent_runtime_media_objects; UPDATE agent_runtime_schema SET version=1;").map_err(db_error)?;
            Ok(())
        }).await.unwrap();
        drop(store);
        let upgraded = SqliteStore::open(&path).unwrap();
        let ticket =
            MediaStageTicket::fresh(upgraded.logical_identity().to_owned(), "store".into())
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
}
