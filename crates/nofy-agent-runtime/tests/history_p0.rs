//! C9 P0 diagnostic: actual public Checkpointer behavior vs immutable
//! archived history size. This is not a model window or an inference cap.
//! Run explicitly in a fresh process for each size; no timing assertions in CI.
#![cfg(feature = "sqlite")]

use nofy_agent_runtime::{
    Checkpoint, Checkpointer, Message, RunState, ToolCall, durable::SqliteStore,
};
use serde_json::{Value, json};
use std::{path::Path, time::Instant};

fn micros(value: Instant) -> u64 {
    u64::try_from(value.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn physical(db: &Path, owner: &str) -> Value {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let root: u64 = conn
        .query_row(
            "SELECT length(CAST(payload AS BLOB)) FROM agent_runtime_checkpoints WHERE key=?1",
            [owner],
            |r| r.get(0),
        )
        .unwrap();
    let (count,bytes):(u64,u64)=conn.query_row("SELECT count(*),coalesce(sum(length(CAST(payload AS BLOB))),0) FROM agent_runtime_checkpoints WHERE key<>?1",[owner],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    let page_size: u64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    let page_count: u64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    json!({"root_bytes":root,"immutable_rows":count,"immutable_payload_bytes":bytes,
        "page_size":page_size,"page_count":page_count,"journal_mode":journal})
}

/// Independent component replay over the same immutable rows. This is
/// attribution of equivalent byte work, not a partition of one live CAS
/// transaction (one SQL query vs per-segment queries in the real path).
fn component_replay(path: &Path, owner: &str) -> Value {
    use sha2::{Digest, Sha256};
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = conn
        .prepare("SELECT payload FROM agent_runtime_checkpoints WHERE key<>?1 ORDER BY key")
        .unwrap();
    let start = Instant::now();
    let payloads = statement
        .query_map([owner], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let fetch_us = micros(start);
    let payload_bytes = payloads.iter().map(String::len).sum::<usize>();
    let start = Instant::now();
    let checksums: Vec<_> = payloads
        .iter()
        .map(|p| Sha256::digest(p.as_bytes()))
        .collect();
    std::hint::black_box(&checksums);
    let hash_us = micros(start);
    let start = Instant::now();
    let decoded: Vec<Checkpoint> = payloads
        .iter()
        .map(|p| serde_json::from_str(p).unwrap())
        .collect();
    let decode_us = micros(start);
    let count: usize = decoded.iter().map(|c| c.state.messages.len()).sum();
    json!({"payload_bytes":payload_bytes,"rows":payloads.len(),"messages":count,"fetch_us":fetch_us,"raw_sha256_us":hash_us,"json_decode_us":decode_us,
        "note":"independent component replay; not an exclusive partition of live transaction"})
}

fn wal_len(path: &Path) -> u64 {
    let wal = path.with_extension("sqlite-wal");
    std::fs::metadata(wal).map(|m| m.len()).unwrap_or(0)
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

// Fixture transcript models complete user/model/tool/result turns with
// distinct stable indices but no external effects. A single segment may
// contain a large raw tool result; that is archived evidence only.
fn append_closed_turn(cp: &mut Checkpoint, segment: usize, bytes: usize) {
    let call_id = format!("fixture-call-{segment}");
    cp.state.messages.extend([
        Message::User {
            content: format!("Fixture {segment}: read evidence"),
        },
        Message::Assistant {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: call_id.clone(),
                name: "read_fixture".into(),
                arguments: json!({"segment":segment}),
            }],
        },
        Message::Tool {
            call_id,
            content: json!({"segment":segment,"payload":"x".repeat(bytes)}),
            is_error: false,
        },
        Message::Assistant {
            content: format!("Closed fixture {segment}"),
            tool_calls: vec![],
        },
    ]);
    cp.state.complete = true;
}

fn verify(expected: &Checkpoint, actual: &Checkpoint) {
    assert_eq!(actual.version, expected.version);
    assert_eq!(actual.revision, expected.revision);
    assert_eq!(actual.composition, expected.composition);
    assert_eq!(
        actual.state.control_sequence,
        expected.state.control_sequence
    );
    assert_eq!(actual.state.complete, expected.state.complete);
    assert_eq!(actual.state.messages, expected.state.messages);
}

#[tokio::test]
#[ignore = "manual native history scaling profile, run one fixture per process"]
async fn history_p0() {
    let size_mib: usize = std::env::var("NOFY_HISTORY_P0_MIB")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .unwrap();
    let segments: usize = std::env::var("NOFY_HISTORY_P0_SEGMENTS")
        .unwrap_or_else(|_| "10".into())
        .parse()
        .unwrap();
    let repeats: usize = std::env::var("NOFY_HISTORY_P0_REPEATS")
        .unwrap_or_else(|_| "9".into())
        .parse()
        .unwrap();
    // These are benchmark fixture dimensions only, never production limits.
    assert!(matches!(size_mib, 1 | 10 | 100));
    assert!((1..=10).contains(&segments) && (3..=30).contains(&repeats));
    let total = size_mib * 1024 * 1024;
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("profile.sqlite");
    let owner = "history-p0";
    let started = Instant::now();
    let store = SqliteStore::open(&path).unwrap();
    let open_us = micros(started);
    let mut cp = Checkpoint {
        version: 1,
        revision: 0,
        composition: "stable-profile-composition".into(),
        state: RunState::default(),
    };
    let mut seed_times = Vec::new();
    for i in 0..segments {
        append_closed_turn(&mut cp, i, total / segments);
        let old = cp.revision;
        cp.revision += 1;
        let candidate = cp.clone();
        let start = Instant::now();
        store
            .save(owner, (old != 0).then_some(old), candidate)
            .await
            .unwrap();
        seed_times.push(micros(start));
    }
    let seeded = physical(&path, owner);
    assert_eq!(seeded["immutable_rows"], json!(segments));
    // Fixed 1 KiB active request tail; later operations change only control
    // metadata, not archived history, active input, or composition.
    cp.state.messages.push(Message::User {
        content: "t".repeat(1024),
    });
    cp.state.complete = false;
    let old = cp.revision;
    cp.revision += 1;
    store.save(owner, Some(old), cp.clone()).await.unwrap();
    let warmed = physical(&path, owner);

    let mut samples = Vec::new();
    for _ in 0..repeats {
        let old = cp.revision;
        cp.revision += 1;
        cp.state.control_sequence = cp.revision;
        let clone_start = Instant::now();
        let candidate = cp.clone();
        let clone_us = micros(clone_start);
        let wal_before = wal_len(&path);
        let db_before = file_len(&path);
        let save_start = Instant::now();
        store.save(owner, Some(old), candidate).await.unwrap();
        let save_us = micros(save_start);
        let wal_after = wal_len(&path);
        let db_after = file_len(&path);
        let load_start = Instant::now();
        let restored = store.load(owner).await.unwrap().unwrap();
        let load_us = micros(load_start);
        let verify_start = Instant::now();
        verify(&cp, &restored);
        let verify_us = micros(verify_start);
        samples.push(
            json!({"revision":cp.revision,"clone_us":clone_us,"save_us":save_us,"load_us":load_us,
            "postload_verify_us":verify_us,"wal_file_before":wal_before,"wal_file_after":wal_after,
            "db_file_before":db_before,"db_file_after":db_after}),
        );
    }
    let final_physical = physical(&path, owner);
    assert_eq!(final_physical["immutable_rows"], seeded["immutable_rows"]);
    assert_eq!(
        final_physical["immutable_payload_bytes"],
        seeded["immutable_payload_bytes"]
    );

    // Re-open a store instance. This is not an OS page-cache eviction;
    // report cold handle separately from cold disk or process RSS.
    drop(store);
    let reopen_start = Instant::now();
    let reopened = SqliteStore::open(&path).unwrap();
    let reopen_us = micros(reopen_start);
    let load_start = Instant::now();
    let restored = reopened.load(owner).await.unwrap().unwrap();
    let reopened_load_us = micros(load_start);
    verify(&cp, &restored);
    let components = if std::env::var("NOFY_HISTORY_P0_COMPONENTS").as_deref() == Ok("1") {
        Some(component_replay(&path, owner))
    } else {
        None
    };
    // Fail closed on an actual missing segment. Do not benchmark a
    // cached happy path that silently ignores corrupted durable history.
    drop(reopened);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let removed=conn.execute("DELETE FROM agent_runtime_checkpoints WHERE key IN (SELECT key FROM agent_runtime_checkpoints WHERE key<>?1 LIMIT 1)",[owner]).unwrap();
    assert_eq!(removed, 1);
    drop(conn);
    let tampered = SqliteStore::open(&path).unwrap();
    assert!(tampered.load(owner).await.is_err());
    println!(
        "history_p0 {}",
        json!({"protocol":"nofy.c9.history-p0/v1","profile":"sqlite-public-checkpointer-segmented",
        "archived_fixture_mib":size_mib,"fixture_payload_bytes":total/segments*segments,"segments":segments,"repeats":repeats,
        "fixed_tail_bytes":1024,"logical_messages":cp.state.messages.len(),"open_us":open_us,"seed_save_us":seed_times,
        "seeded":seeded,"warm_root":warmed,"samples":samples,"final":final_physical,
        "reopen_us":reopen_us,"reopened_load_us":reopened_load_us,"missing_segment_refused":true,"component_replay":components,
        "wal_file_size_not_exact_disk_write":true,"reopen_not_os_cache_eviction":true})
    );
}
