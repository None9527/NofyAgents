//! Explicit C15 comparison profile: actual Scope/Board, SQLite checkpoint saves.
//! No model. The byte tally is JSON encoded at the Checkpointer boundary,
//! independently of physical process/block/WAL writes.
use super::*;
use crate::{Checkpoint, durable::SqliteStore};
use std::{
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Default)]
struct ByteCounter(u64);
impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Metrics {
    saves: usize,
    logical_json_bytes: u64,
    probe_encoding: Duration,
    storage_await: Duration,
}

struct Probe {
    store: SqliteStore,
    metrics: Mutex<Metrics>,
    native: bool,
}
#[async_trait::async_trait]
impl Checkpointer for Probe {
    fn is_durable(&self) -> bool {
        true
    }
    fn supports_atomic_batch(&self) -> bool {
        self.native
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.store.load_batch(keys).await
    }
    async fn save_batch(&self, writes: Vec<crate::state::CheckpointWrite>) -> Result<(), Error> {
        let probe = Instant::now();
        let mut bytes = ByteCounter::default();
        for write in &writes {
            serde_json::to_writer(&mut bytes, &write.checkpoint).unwrap();
        }
        let encoding = probe.elapsed();
        let start = Instant::now();
        let result = self.store.save_batch(writes).await;
        let mut m = self.metrics.lock().unwrap();
        m.saves += 1;
        m.logical_json_bytes += bytes.0;
        m.probe_encoding += encoding;
        m.storage_await += start.elapsed();
        result
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load(key).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, cp: Checkpoint) -> Result<(), Error> {
        let probe = Instant::now();
        let mut bytes = ByteCounter::default();
        serde_json::to_writer(&mut bytes, &cp).unwrap();
        let encoding = probe.elapsed();
        let start = Instant::now();
        let result = self.store.save(key, expected, cp).await;
        let mut m = self.metrics.lock().unwrap();
        m.saves += 1;
        m.logical_json_bytes += bytes.0;
        m.probe_encoding += encoding;
        m.storage_await += start.elapsed();
        result
    }
}
fn proc_metric(file: &str, key: &str) -> Option<u64> {
    let s = std::fs::read_to_string(file).ok()?;
    s.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name == key)
            .then(|| value.split_whitespace().next()?.parse().ok())
            .flatten()
    })
}
fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}
fn emit(
    probe: &Probe,
    path: &Path,
    name: &str,
    times: &mut [Duration],
    before: Option<u64>,
    count: usize,
) {
    times.sort_unstable();
    let m = probe.metrics.lock().unwrap();
    let process_write_bytes = proc_metric("/proc/self/io", "write_bytes")
        .zip(before)
        .map(|(a, b)| a.saturating_sub(b));
    eprintln!(
        "C17_PROFILE {name} count={count} saves={} logical_json_bytes={} probe_encoding_ms={} storage_await_ms={} p50_ms={} p95_ms={} sqlite_bytes={} wal_bytes={} process_write_bytes={process_write_bytes:?} peak_rss_kib={:?}",
        m.saves,
        m.logical_json_bytes,
        m.probe_encoding.as_millis(),
        m.storage_await.as_millis(),
        times[times.len() / 2].as_secs_f64() * 1000.,
        times[(times.len() - 1) * 95 / 100].as_secs_f64() * 1000.,
        file_len(path),
        file_len(&path.with_extension("sqlite-wal")),
        proc_metric("/proc/self/status", "VmHWM")
    );
}
fn fresh(path: &Path, native: bool) -> Arc<Probe> {
    Arc::new(Probe {
        store: SqliteStore::open(path).unwrap(),
        metrics: Mutex::new(Metrics::default()),
        native,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit C15 baseline workload, reports previous capacity and physical costs"]
async fn previous_board_scale() {
    board_scale(false).await
}
async fn board_scale(native: bool) {
    for n in [128, 256, 1025] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.sqlite");
        let probe = fresh(&path, native);
        let before = proc_metric("/proc/self/io", "write_bytes");
        let root = RunContext::new("parent", "root");
        let sender = RunContext::new("child", "sender");
        let board = Board::open(&root, Some(probe.clone()), "fixture")
            .await
            .unwrap();
        let bytes = if n == 1025 { 1 } else { 16 * 1024 };
        let mut times = Vec::new();
        let mut count = 0;
        for i in 0..n {
            let start = Instant::now();
            let result = board
                .send(
                    &sender,
                    &format!("msg-{i}"),
                    "root",
                    json!({"text":"x".repeat(bytes),"index":i}),
                )
                .await;
            if i == 1024 && !native {
                assert!(result.unwrap_err().to_string().contains("message limit"));
                break;
            }
            assert_eq!(result.unwrap()["cursor"], i + 1);
            count += 1;
            times.push(start.elapsed());
        }
        let latest = board.read(&root, 0, 0).await.unwrap();
        assert_eq!(latest["messages"].as_array().unwrap().len(), count);
        assert_eq!(latest["next_cursor"], count);
        let duplicate = board
            .send(
                &sender,
                "msg-0",
                "root",
                json!({"text":"x".repeat(bytes),"index":0}),
            )
            .await
            .unwrap();
        assert_eq!(duplicate["cursor"], 1);
        assert!(
            board
                .send(&sender, "msg-0", "root", json!({}))
                .await
                .is_err()
        );
        drop(board);
        let reopened = Board::open(&root, Some(probe.clone()), "fixture")
            .await
            .unwrap();
        assert_eq!(
            reopened
                .incoming(&root, count as u64 - 1, 0)
                .await
                .unwrap()
                .unwrap()
                .0,
            count as u64
        );
        assert!(
            reopened
                .incoming(&root, count as u64, 0)
                .await
                .unwrap()
                .is_none()
        );
        emit(
            &probe,
            &path,
            &format!(
                "{}-board-{n}-{bytes}",
                if native { "native" } else { "legacy" }
            ),
            &mut times,
            before,
            count,
        );
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit C15 baseline workload, includes 100MiB parent"]
async fn previous_attached_scale() {
    attached_scale(false).await
}
async fn attached_scale(native: bool) {
    for (n, mib) in [(65, 0), (1, 1), (1, 10), (1, 100)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let probe = fresh(&path, native);
        let before = proc_metric("/proc/self/io", "write_bytes");
        let count = Arc::new(AtomicUsize::new(0));
        let root = admission::context(count.clone());
        let (scope, owner) = Scope::open(&root, Some(probe.clone()), "fixture", None)
            .await
            .unwrap();
        let mut times = Vec::new();
        for i in 0..n {
            let mut call = crate::tools::call_context(&format!("spawn-{i}"), &root).unwrap();
            if mib > 0 {
                let mut state = RunState::default();
                state.messages.push(Message::User {
                    content: "x".repeat(mib * 1024 * 1024),
                });
                call.insert(crate::context::ToolInvocationState(Arc::new(state)));
            }
            let start = Instant::now();
            let id = format!("task-{i}");
            let result = scope.spawn(&id, "child", json!({}), &call).await;
            if i == 64 && !native {
                assert!(result.unwrap_err().to_string().contains("task limit"));
                break;
            }
            assert_eq!(result.unwrap()["status"], "running");
            let settled = scope.read(Some(&id), 60000).await.unwrap();
            assert_eq!(settled["status"], "completed");
            assert_eq!(settled["result"]["count"], i + 1);
            times.push(start.elapsed());
        }
        assert_eq!(
            count.load(Ordering::SeqCst),
            if native { n } else { n.min(64) }
        );
        scope.finish().await.unwrap();
        assert_eq!(
            scope.read(None, 0).await.unwrap()["tasks"]
                .as_array()
                .unwrap()
                .len(),
            if native { n } else { n.min(64) }
        );
        let call = crate::tools::call_context("spawn-0", &root).unwrap();
        let retry = scope
            .spawn("task-0", "child", json!({}), &call)
            .await
            .unwrap();
        assert_eq!(retry["status"], "completed");
        assert!(
            scope
                .spawn("task-0", "child", json!({"change":true}), &call)
                .await
                .is_err()
        );
        owner.shutdown().await;
        drop(scope);
        drop(owner);
        let (reopened, owner) = Scope::open(&root, Some(probe.clone()), "fixture", None)
            .await
            .unwrap();
        assert_eq!(
            reopened.read(Some("task-0"), 0).await.unwrap()["status"],
            "completed"
        );
        reopened.recover().await.unwrap();
        assert_eq!(
            count.load(Ordering::SeqCst),
            if native { n } else { n.min(64) }
        );
        owner.shutdown().await;
        emit(
            &probe,
            &path,
            &format!(
                "{}-tasks-{n}-{mib}MiB",
                if native { "native" } else { "legacy" }
            ),
            &mut times,
            before,
            count.load(Ordering::SeqCst),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit native comparison, includes 100 MiB snapshot"]
async fn native_attached_scale() {
    attached_scale(true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit native comparison, 1025 physical SQLite message transactions"]
async fn native_board_scale() {
    board_scale(true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit native repeated 100MiB snapshot, logical write amplification"]
async fn native_snapshot_dedup_and_paginated_descriptors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.sqlite");
    let probe = fresh(&path, true);
    let count = Arc::new(AtomicUsize::new(0));
    let context = admission::context(count.clone());
    let (scope, owner) = Scope::open(&context, Some(probe.clone()), "fixture", None)
        .await
        .unwrap();
    let mut state = RunState::default();
    state.messages.push(Message::User {
        content: "x".repeat(100 * 1024 * 1024),
    });
    let state = Arc::new(state);
    let before = proc_metric("/proc/self/io", "write_bytes");
    let mut times = Vec::new();
    for i in 0..3 {
        let mut call = crate::tools::call_context(&format!("call-{i}"), &context).unwrap();
        call.insert(crate::context::ToolInvocationState(state.clone()));
        let start = Instant::now();
        let id = format!("task-{i}");
        scope.spawn(&id, "child", json!({}), &call).await.unwrap();
        assert_eq!(
            scope.read(Some(&id), 60000).await.unwrap()["status"],
            "completed"
        );
        times.push(start.elapsed());
    }
    assert_eq!(scope.list_page(0, 2).await.unwrap()["next_cursor"], 2);
    let last = scope.list_page(2, 2).await.unwrap();
    assert_eq!(last["tasks"].as_array().unwrap().len(), 1);
    assert!(last["next_cursor"].is_null());
    assert_eq!(last["tasks"][0]["task_id"], "task-2");
    assert!(last["tasks"][0].get("result").is_none());
    assert_eq!(
        scope.read(Some("task-2"), 0).await.unwrap()["result"]["count"],
        3
    );
    assert_eq!(count.load(Ordering::SeqCst), 3);
    owner.shutdown().await;
    emit(
        &probe,
        &path,
        "native-identical-100MiB-3-tasks",
        &mut times,
        before,
        3,
    );
    assert!(probe.metrics.lock().unwrap().logical_json_bytes < 110 * 1024 * 1024);
}
