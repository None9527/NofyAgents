//! Atomic collaboration row contract shared by all three persistent stores.
//! Faults are induced after a valid first mutation, not by malformed input.
use nofy_agent_runtime::{
    Checkpoint, Checkpointer, InMemoryCheckpointer, RunState, state::CheckpointWrite,
};
use serde_json::json;

fn write(key: &str, expected: Option<u64>, value: &str) -> CheckpointWrite {
    CheckpointWrite {
        key: key.into(),
        expected,
        checkpoint: Checkpoint {
            version: 1,
            revision: expected.unwrap_or(0) + 1,
            composition: "batch-contract".into(),
            state: RunState {
                data: json!({"value": value}),
                complete: true,
                ..Default::default()
            },
        },
    }
}

async fn contract(store: &dyn Checkpointer, prefix: &str) {
    assert!(store.supports_atomic_batch());
    let a = format!("{prefix}/a-marker");
    let b = format!("{prefix}/b-new-record");
    let z = format!("{prefix}/z-record");
    let missing = format!("{prefix}/missing");
    store
        .save_batch(vec![write(&z, None, "existing"), write(&a, None, "before")])
        .await
        .unwrap();
    // Keys sort a < b < z; both valid preceding writes must roll back when
    // the final row's expected revision is stale.
    assert!(
        store
            .save_batch(vec![
                write(&z, Some(9), "bad"),
                write(&b, None, "new"),
                write(&a, Some(1), "changed")
            ])
            .await
            .is_err()
    );
    let old = store
        .load_batch(&[b.clone(), z.clone(), a.clone(), missing.clone(), z.clone()])
        .await
        .unwrap();
    assert_eq!(old.len(), 5);
    let [None, Some(z_old), Some(a_old), None, Some(z_again)] = old.as_slice() else {
        panic!("ordered original rows changed")
    };
    assert_eq!(a_old.revision, 1);
    assert_eq!(a_old.state.data, json!({"value":"before"}));
    assert_eq!(z_old.state.data, json!({"value":"existing"}));
    assert_eq!(z_again.state.data, z_old.state.data);
    // Duplicate keys cannot simulate intra-transaction chained revisions.
    assert!(
        store
            .save_batch(vec![write(&a, Some(1), "one"), write(&a, Some(2), "two")])
            .await
            .is_err()
    );
    let mut wrong = write(&a, Some(1), "wrong");
    wrong.checkpoint.revision += 5;
    assert!(store.save_batch(vec![wrong]).await.is_err());
    store
        .save_batch(vec![
            write(&z, Some(1), "settled"),
            write(&b, None, "new"),
            write(&a, Some(1), "committed"),
        ])
        .await
        .unwrap();
    let committed = store
        .load_batch(&[b.clone(), a.clone(), z.clone()])
        .await
        .unwrap();
    let [Some(b_new), Some(a_new), Some(z_new)] = committed.as_slice() else {
        panic!("missing committed rows")
    };
    assert_eq!(b_new.revision, 1);
    assert_eq!(a_new.revision, 2);
    assert_eq!(z_new.revision, 2);
    assert_eq!(a_new.state.data, json!({"value":"committed"}));
    assert_eq!(z_new.state.data, json!({"value":"settled"}));
    assert!(
        store
            .save_batch(vec![write(&a, Some(1), "late")])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn memory_atomic_collaboration_checkpoint_contract() {
    contract(&InMemoryCheckpointer::default(), "memory").await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_atomic_collaboration_checkpoint_contract() {
    use nofy_agent_runtime::{
        durable::SqliteStore, lease::LeaseAuthority, runtime_contract::RuntimeHandle,
    };
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("batch.db");
    let store = SqliteStore::open(&path).unwrap();
    contract(&store, "direct").await;
    let authority = RuntimeHandle::erase(store.clone());
    let proof = authority
        .acquire_lease(
            "thread".into(),
            "worker".into(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let fenced = authority.fenced_state(&proof).unwrap();
    contract(&fenced, "fenced").await;
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch("CREATE TRIGGER fail_final_row BEFORE INSERT ON agent_runtime_checkpoints WHEN NEW.key='trigger/z' BEGIN SELECT RAISE(ABORT,'late batch commit fault'); END;").unwrap();
    let result = fenced
        .save_batch(vec![
            write("trigger/a", None, "first"),
            write("trigger/z", None, "second"),
        ])
        .await;
    assert!(result.is_err());
    assert!(store.load("trigger/a").await.unwrap().is_none());
    sql.execute_batch("DROP TRIGGER fail_final_row").unwrap();
    fenced
        .save_batch(vec![
            write("trigger/a", None, "first"),
            write("trigger/z", None, "second"),
        ])
        .await
        .unwrap();
    authority.release_lease(&proof).await.unwrap();
    assert!(
        fenced
            .save_batch(vec![write("stale", None, "never")])
            .await
            .is_err()
    );
    assert!(fenced.load_batch(&["trigger/a".into()]).await.is_err());
    let reopened = SqliteStore::open(&path).unwrap();
    assert_eq!(
        reopened
            .load("trigger/a")
            .await
            .unwrap()
            .unwrap()
            .state
            .data,
        json!({"value":"first"})
    );
    assert!(reopened.load("stale").await.unwrap().is_none());
}

#[cfg(feature = "network-storage")]
async fn network_contract(var: &str) {
    use nofy_agent_runtime::{
        lease::LeaseAuthority, network_storage::NetworkRuntimeCore, runtime_contract::RuntimeHandle,
    };
    let url = std::env::var(var).expect("dedicated native runtime database URL");
    let store = NetworkRuntimeCore::connect(&url).await.unwrap();
    let id = uuid::Uuid::new_v4();
    let prefix = format!("collab-batch/{id}");
    contract(&store, &format!("{prefix}/direct")).await;
    let authority = RuntimeHandle::erase(store.clone());
    let proof = authority
        .acquire_lease(
            format!("{prefix}/thread"),
            "worker".into(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let fenced = authority.fenced_state(&proof).unwrap();
    contract(&fenced, &format!("{prefix}/fenced")).await;
    authority.release_lease(&proof).await.unwrap();
    let key = format!("{prefix}/stale");
    assert!(
        fenced
            .save_batch(vec![write(&key, None, "never")])
            .await
            .is_err()
    );
    assert!(fenced.load_batch(std::slice::from_ref(&key)).await.is_err());
    let reopened = NetworkRuntimeCore::connect(&url).await.unwrap();
    assert!(reopened.load(&key).await.unwrap().is_none());
    assert_eq!(
        reopened
            .load(&format!("{prefix}/fenced/a-marker"))
            .await
            .unwrap()
            .unwrap()
            .state
            .data,
        json!({"value":"committed"})
    );
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL test database"]
async fn postgres_atomic_collaboration_checkpoint_contract() {
    network_contract("NOFY_TEST_RUNTIME_POSTGRES_URL").await;
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated MySQL test database"]
async fn mysql_atomic_collaboration_checkpoint_contract() {
    network_contract("NOFY_TEST_RUNTIME_MYSQL_URL").await;
}
