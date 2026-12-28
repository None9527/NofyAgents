//! Cross-backend SHA-256 compatibility for the physical checkpoint formats.
//! The explicit ignored fixture is run by both RustCrypto configurations.
#![cfg(feature = "sqlite")]

use nofy_agent_runtime::{Checkpoint, Checkpointer, Message, RunState, durable::SqliteStore};
use sha2::{Digest, Sha256};

#[test]
fn sha256_standard_vectors() {
    for (input, expected) in [
        (
            &b""[..],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            &b"abc"[..],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            &b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"[..],
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
    ] {
        assert_eq!(format!("{:x}", Sha256::digest(input)), expected);
    }
}

fn checkpoint(segmented: bool, revision: u64) -> Checkpoint {
    let mut messages = vec![
        Message::User {
            content: "pinned original".into(),
        },
        Message::Assistant {
            content: if segmented {
                "verified historical result".repeat(4000)
            } else {
                "result".into()
            },
            tool_calls: vec![],
        },
    ];
    for n in 2..=revision {
        messages.push(Message::User {
            content: format!("appended input {n}"),
        });
    }
    Checkpoint {
        version: 1,
        revision,
        composition: "sha-compat-composition".into(),
        state: RunState {
            messages,
            complete: revision == 1,
            control_sequence: revision,
            ..Default::default()
        },
    }
}

#[tokio::test]
#[ignore = "explicit cross-compiled native fixture; run only in an isolated fresh directory"]
async fn cross_backend_checkpoint() {
    let path = std::path::PathBuf::from(std::env::var("NOFY_SHA_COMPAT_FIXTURE").unwrap());
    let next: u64 = std::env::var("NOFY_SHA_COMPAT_REVISION")
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=3).contains(&next));
    assert_eq!(path.file_name().unwrap(), "sha-compat.sqlite");
    if next == 1 {
        assert!(!path.exists());
    } else {
        assert!(path.is_file());
    }
    let store = SqliteStore::open(&path).unwrap();
    for (key, segmented) in [("legacy-v1", false), ("physical-v3", true)] {
        if next > 1 {
            let old = store.load(key).await.unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(old).unwrap(),
                serde_json::to_value(checkpoint(segmented, next - 1)).unwrap()
            );
        }
        store
            .save(
                key,
                (next > 1).then_some(next - 1),
                checkpoint(segmented, next),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(store.load(key).await.unwrap().unwrap()).unwrap(),
            serde_json::to_value(checkpoint(segmented, next)).unwrap()
        );
    }
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    for (key, version) in [("legacy-v1", 1_u64), ("physical-v3", 3)] {
        let (rev, physical): (u64, String) = db
            .query_row(
                "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(rev, next);
        let value: serde_json::Value = serde_json::from_str(&physical).unwrap();
        assert_eq!(value["version"], version);
    }
    let (key, payload): (String, String) = db
        .query_row(
            "SELECT digest,payload FROM agent_runtime_history_blobs_v1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let count: u64 = db
        .query_row(
            "SELECT COUNT(*) FROM agent_runtime_history_nodes_v1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    println!(
        "immutable-catalog-blob {key} {:x}",
        Sha256::digest(payload.as_bytes())
    );
    if next == 3 {
        // Raw administrative corruption deliberately bypasses immutable
        // guard, then restores the exact schema before recovery.
        db.execute_batch("DROP TRIGGER agent_runtime_history_blob_immutable_v1")
            .unwrap();
        db.execute(
            "UPDATE agent_runtime_history_blobs_v1 SET payload=?1 WHERE digest=?2",
            rusqlite::params![format!("{payload} "), key],
        )
        .unwrap();
        db.execute_batch("CREATE TRIGGER agent_runtime_history_blob_immutable_v1\nBEFORE UPDATE ON agent_runtime_history_blobs_v1\nBEGIN SELECT RAISE(ABORT,'immutable history blob'); END;").unwrap();
        drop(db);
        let store = SqliteStore::open(&path).unwrap();
        assert!(store.load("physical-v3").await.is_err());
        assert!(store.load("legacy-v1").await.unwrap().is_some());
    }
}
