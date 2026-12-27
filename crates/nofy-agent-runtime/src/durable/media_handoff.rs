//! Native durable media handoff relation. The mailbox delivery and this
//! record are committed by the same authoritative transaction.
use super::*;

pub(super) fn install(db: &Connection) -> Result<(), Error> {
    db.execute_batch(
        "CREATE TABLE agent_runtime_media_handoffs(
            offer_id TEXT PRIMARY KEY NOT NULL,
            mail_seq INTEGER NOT NULL UNIQUE,
            recipient_hash TEXT NOT NULL,
            reference_id TEXT NOT NULL,
            digest TEXT NOT NULL,
            payload TEXT NOT NULL
        );
        CREATE INDEX agent_runtime_media_handoff_recipient
            ON agent_runtime_media_handoffs(recipient_hash,reference_id);",
    )
    .map_err(db_error)?;
    probe(db)
}

pub(super) fn probe(db: &Connection) -> Result<(), Error> {
    db.prepare("SELECT offer_id,mail_seq,recipient_hash,reference_id,digest,payload FROM agent_runtime_media_handoffs LIMIT 0")
        .map_err(db_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn upgrades_v3_and_never_recreates_a_missing_v4_handoff_relation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        store.transaction(|tx| {
            tx.execute_batch("DROP TABLE agent_runtime_media_handoffs; UPDATE agent_runtime_schema SET version=3;").map_err(db_error)?;
            Ok(())
        }).await.unwrap();
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        store
            .transaction(|tx| {
                let version: i64 = tx
                    .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
                    .map_err(db_error)?;
                assert_eq!(version, 4);
                super::probe(tx)?;
                tx.execute_batch("DROP TABLE agent_runtime_media_handoffs")
                    .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(store);
        assert!(SqliteStore::open(&path).is_err());
    }
}
