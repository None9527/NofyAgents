use super::*;
use crate::{Checkpoint, RunState, system};

fn fixture() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    db.execute_batch("CREATE TABLE agent_runtime_checkpoints(key TEXT PRIMARY KEY, revision INTEGER NOT NULL, payload TEXT NOT NULL); CREATE TABLE agent_runtime_schema(version INTEGER NOT NULL); INSERT INTO agent_runtime_schema(version) VALUES(5)").unwrap();
    let tx = db.transaction().unwrap();
    install(&tx).unwrap();
    tx.commit().unwrap();
    db
}
fn messages(tag: &str, count: usize) -> Vec<Message> {
    (0..count)
        .map(|i| Message::User {
            content: format!("{tag}-{i}"),
        })
        .collect()
}
fn seed_checkpoint(tx: &Transaction<'_>, key: &str, revision: u64, composition: &str) {
    // This fixture exercises the private relational catalog. Production
    // root-v3 decoding and fencing will bind these two relations atomically.
    let cp = Checkpoint {
        version: 1,
        revision,
        composition: composition.into(),
        state: RunState::default(),
    };
    tx.execute(
        "INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES(?1,?2,?3)",
        params![
            key,
            signed(revision).unwrap(),
            serde_json::to_string(&cp).unwrap()
        ],
    )
    .unwrap();
}
fn empty(key: &str) -> Head {
    Head::empty(catalog::lineage_id(key, 1, "initial")).unwrap()
}
fn counts(db: &Connection) -> (u64, u64, u64) {
    db.query_row("SELECT (SELECT count(*) FROM agent_runtime_history_blobs_v1),(SELECT count(*) FROM agent_runtime_history_nodes_v1),(SELECT count(*) FROM agent_runtime_history_roots_v1)",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap()
}

#[test]
fn indexed_range_and_partial_fork_never_expose_future_or_sibling() {
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    let mut parent = empty("parent");
    let original = messages("parent", 12);
    for chunk in original.chunks(4) {
        parent = append(&tx, &parent, chunk, vec![]).unwrap();
    }
    seed_checkpoint(&tx, "parent", 1, "old-release");
    publish_root(&tx, "parent", None, 1, "old-release", &parent).unwrap();

    let (actual, stats) = verify_root(&tx, "parent", 1, "old-release", &parent)
        .unwrap()
        .range(5, 7)
        .unwrap();
    assert_eq!(actual, original[5..7]);
    assert_eq!(stats.chunks, 1);
    assert_eq!(stats.nodes, 1);
    assert!(stats.payload_bytes < serde_json::to_vec(&original).unwrap().len() as u64);

    let child_suffix = messages("child", 3);
    let clipped = fork(&tx, &parent, catalog::lineage_id("child", 1, "fork-5"), 5).unwrap();
    let child = append(&tx, &clipped, &child_suffix, vec![]).unwrap();
    seed_checkpoint(&tx, "child", 1, "new-release");
    publish_root(&tx, "child", None, 1, "new-release", &child).unwrap();
    let read = verify_root(&tx, "child", 1, "new-release", &child).unwrap();
    let (actual, stats) = read.range(3, 8).unwrap();
    let expected = original[3..5]
        .iter()
        .chain(&child_suffix)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
    assert_eq!(stats.chunks, 3);
    assert!(read.range(3, 9).is_err());
    assert!(verify_root(&tx, "child", 1, "old-release", &parent).is_err());

    // The child can be forked before its local lineage begins.
    let grand = fork(&tx, &child, catalog::lineage_id("grand", 1, "fork-2"), 2).unwrap();
    seed_checkpoint(&tx, "grand", 1, "release");
    publish_root(&tx, "grand", None, 1, "release", &grand).unwrap();
    assert_eq!(
        verify_root(&tx, "grand", 1, "release", &grand)
            .unwrap()
            .range(0, 2)
            .unwrap()
            .0,
        original[..2]
    );

    // Identical content is deduplicated, but its root authority is distinct.
    let unrelated = append(&tx, &empty("other"), &original[..4], vec![]).unwrap();
    seed_checkpoint(&tx, "other", 1, "new-release");
    publish_root(&tx, "other", None, 1, "new-release", &unrelated).unwrap();
    assert_eq!(counts(&tx), (4, 5, 4));
    assert!(verify_root(&tx, "other", 1, "new-release", &parent).is_err());
    assert!(verify_root(&tx, "other", 2, "new-release", &unrelated).is_err());
    tx.commit().unwrap();
}

#[test]
fn catalog_positive_references_and_immutable_updates_fail_closed() {
    let mut db = fixture();
    let mut head = empty("owner");
    let first;
    {
        let tx = db.transaction().unwrap();
        head = append(&tx, &head, &messages("a", 4), vec![]).unwrap();
        first = head.prefix.clone().unwrap().node;
        head = append(&tx, &head, &messages("b", 4), vec![]).unwrap();
        seed_checkpoint(&tx, "owner", 1, "release");
        publish_root(&tx, "owner", None, 1, "release", &head).unwrap();
        tx.commit().unwrap();
    }
    let referenced_blob: String = db
        .query_row(
            "SELECT blob_digest FROM agent_runtime_history_nodes_v1 WHERE node_id=?1",
            [&first],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        db.execute(
            "DELETE FROM agent_runtime_history_blobs_v1 WHERE digest=?1",
            [&referenced_blob]
        )
        .is_err()
    );
    assert!(
        db.execute(
            "DELETE FROM agent_runtime_history_nodes_v1 WHERE node_id=?1",
            [&first]
        )
        .is_err()
    );
    assert!(
        db.execute(
            "DELETE FROM agent_runtime_history_nodes_v1 WHERE node_id=?1",
            [&head.prefix.as_ref().unwrap().node]
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE agent_runtime_history_blobs_v1 SET payload=payload || ' ' WHERE digest=?1",
            [&referenced_blob]
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE agent_runtime_history_nodes_v1 SET payload=payload || ' ' WHERE node_id=?1",
            [&first]
        )
        .is_err()
    );
    assert!(
        db.execute(
            "DELETE FROM agent_runtime_checkpoints WHERE key='owner'",
            []
        )
        .is_err()
    );
    let before = counts(&db);
    {
        let tx = db.transaction().unwrap();
        let new = append(&tx, &head, &messages("would-rollback", 1), vec![]).unwrap();
        tx.execute(
            "UPDATE agent_runtime_checkpoints SET revision=2 WHERE key='owner'",
            [],
        )
        .unwrap();
        assert!(publish_root(&tx, "owner", Some(0), 2, "release", &new).is_err());
        tx.rollback().unwrap();
    }
    assert_eq!(counts(&db), before);
    let tx = db.transaction().unwrap();
    assert_eq!(
        verify_root(&tx, "owner", 1, "release", &head)
            .unwrap()
            .range(0, 8)
            .unwrap()
            .0,
        messages("a", 4)
            .into_iter()
            .chain(messages("b", 4))
            .collect::<Vec<_>>()
    );
    tx.commit().unwrap();
}

#[test]
fn only_materialized_chunks_are_verified_and_raw_corruption_is_refused() {
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    let mut head = empty("owner");
    for i in 0..64 {
        let data = messages(&format!("chunk{i}"), 4);
        head = append(&tx, &head, &data, vec![]).unwrap();
    }
    seed_checkpoint(&tx, "owner", 1, "release");
    publish_root(&tx, "owner", None, 1, "release", &head).unwrap();
    let read = verify_root(&tx, "owner", 1, "release", &head).unwrap();
    let (actual, stats) = read.range(249, 250).unwrap();
    assert_eq!(actual, messages("chunk62", 4)[1..2]);
    assert_eq!(stats.chunks, 1);
    assert_eq!(stats.nodes, 1);
    assert!(stats.metadata_queries <= 5);
    tx.commit().unwrap();
    // Simulate a privileged out-of-band storage mutation, not native API.
    db.execute_batch("DROP TRIGGER agent_runtime_history_blob_immutable_v1")
        .unwrap();
    let target: String = db
        .query_row(
            "SELECT blob_digest FROM agent_runtime_history_nodes_v1 WHERE logical_start=248",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db.execute("UPDATE agent_runtime_history_blobs_v1 SET payload=payload || ' ', byte_len=byte_len+1 WHERE digest=?1",[&target]).unwrap();
    assert!(probe(&db).is_err());
    let tx = db.transaction().unwrap();
    let read = verify_root(&tx, "owner", 1, "release", &head).unwrap();
    assert!(read.range(249, 250).is_err());
    assert_eq!(read.range(0, 1).unwrap().0, messages("chunk0", 4)[..1]);
    tx.commit().unwrap();
}

#[test]
fn source_certificate_and_continuation_verified_before_admission() {
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    let head = empty("proof");
    let data = messages("proof", 4);
    let mut proof = StoredContextSource {
        start: 1,
        end: 3,
        source_digest: "0".repeat(64),
    };
    assert!(append(&tx, &head, &data, vec![proof.clone()]).is_err());
    assert_eq!(counts(&tx), (0, 0, 0));
    proof.source_digest = system::content_digest(&&data[1..3]).unwrap();
    let next = append(&tx, &head, &data, vec![proof]).unwrap();
    let mut bad = next.clone();
    bad.prefix.as_mut().unwrap().visible_end = 2;
    assert!(append(&tx, &bad, &data, vec![]).is_err());
    assert!(fork(&tx, &next, next.lineage.clone(), 2).is_err());
    tx.commit().unwrap();
}

#[test]
fn version_three_root_restores_logical_checkpoint_only_under_matching_authority() {
    use crate::context_policy::history_segments::Root;
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    let original = messages("sealed", 9);
    let tail = messages("live", 2);
    let mut head = empty("owner");
    for chunk in original.chunks(3) {
        head = append(&tx, &head, chunk, vec![]).unwrap();
    }
    let logical = Checkpoint {
        version: 1,
        revision: 1,
        composition: "release".into(),
        state: RunState {
            messages: original.iter().chain(&tail).cloned().collect(),
            complete: true,
            ..Default::default()
        },
    };
    let root = Root {
        checkpoint: Checkpoint {
            version: 3,
            revision: 1,
            composition: logical.composition.clone(),
            state: RunState {
                messages: tail,
                complete: true,
                ..Default::default()
            },
        },
        history_head: None,
        history_catalog_head: Some(head.clone()),
    };
    let payload = serde_json::to_string(&root).unwrap();
    seed_checkpoint(&tx, "owner", 1, "release");
    tx.execute(
        "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key='owner'",
        [&payload],
    )
    .unwrap();
    // A syntactically valid physical envelope cannot invent relational authority.
    assert!(crate::durable::decode_checkpoint_payload(&tx, "owner", &payload).is_err());
    publish_root(&tx, "owner", None, 1, "release", &head).unwrap();
    let restored = crate::durable::decode_checkpoint_payload(&tx, "owner", &payload).unwrap();
    assert_eq!(
        serde_json::to_value(&restored).unwrap(),
        serde_json::to_value(&logical).unwrap()
    );
    assert!(crate::durable::decode_checkpoint_payload(&tx, "missing", &payload).is_err());
    let mut tampered: serde_json::Value = serde_json::from_str(&payload).unwrap();
    tampered["composition"] = serde_json::json!("different");
    assert!(
        crate::durable::decode_checkpoint_payload(&tx, "owner", &tampered.to_string()).is_err()
    );
    tampered["composition"] = serde_json::json!("release");
    tampered["revision"] = serde_json::json!(2);
    assert!(
        crate::durable::decode_checkpoint_payload(&tx, "owner", &tampered.to_string()).is_err()
    );
    tampered["revision"] = serde_json::json!(1);
    tampered["version"] = serde_json::json!(1);
    assert!(Root::parse(&tampered.to_string()).is_err());
    tampered["version"] = serde_json::json!(3);
    tampered["history_head"] = serde_json::json!({"end":9,"digest":"a".repeat(64)});
    assert!(Root::parse(&tampered.to_string()).is_err());
    tx.commit().unwrap();
    let tx = db.transaction().unwrap();
    let restored = crate::durable::decode_checkpoint_payload(&tx, "owner", &payload).unwrap();
    assert_eq!(restored.state.messages, logical.state.messages);
}

#[tokio::test]
async fn sqlite_schema_four_migration_and_marked_catalog_probe() {
    use crate::{Checkpointer, durable::SqliteStore};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: "schema-migration".into(),
        state: RunState {
            messages: messages("unchanged", 3),
            ..Default::default()
        },
    };
    store.save("old", None, cp.clone()).await.unwrap();
    // Simulate the actual previous durable schema, not a downgraded marker
    // alongside new tables. Keep existing application rows untouched.
    store.transaction(|tx| {
        tx.execute_batch("DROP TABLE agent_runtime_history_roots_v1; DROP TABLE agent_runtime_history_nodes_v1; DROP TABLE agent_runtime_history_blobs_v1; UPDATE agent_runtime_schema SET version=4").map_err(db_error)?;
        Ok(())
    }).await.unwrap();
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    let restored = store.load("old").await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&restored).unwrap(),
        serde_json::to_value(&cp).unwrap()
    );
    store
        .transaction(|tx| {
            require_marked(tx)?;
            probe(tx)?;
            Ok(())
        })
        .await
        .unwrap();
    crate::durable::transport::inspect_snapshot(&path).unwrap();
    // Marked state must not be reconstructed after a missing immutable trigger.
    store
        .transaction(|tx| {
            tx.execute_batch("DROP TRIGGER agent_runtime_history_blob_immutable_v1")
                .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    assert!(SqliteStore::open(&path).is_err());
    assert!(crate::durable::transport::inspect_snapshot(&path).is_err());
}

#[tokio::test]
async fn sqlite_schema_four_refuses_unmarked_catalog_bytes() {
    use crate::durable::SqliteStore;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    store
        .transaction(|tx| {
            append(tx, &empty("orphan"), &messages("unexpected", 1), vec![])?;
            tx.execute("UPDATE agent_runtime_schema SET version=4", [])
                .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    assert!(SqliteStore::open(&path).is_err());
    let db = Connection::open(&path).unwrap();
    let version: u64 = db
        .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 4);
    assert_eq!(counts(&db), (1, 1, 0));
}
