use super::*;
use crate::{Checkpoint, Checkpointer, lease::LeaseAuthority, runtime_contract::RuntimeHandle};
use std::time::Duration;

fn closed_state(bytes: usize) -> RunState {
    RunState {
        complete: true,
        messages: vec![
            Message::User {
                content: "original input".into(),
            },
            Message::Assistant {
                content: "h".repeat(bytes),
                tool_calls: vec![],
            },
        ],
        ..Default::default()
    }
}
async fn save(
    state: &mut LiveState,
    store: &dyn Checkpointer,
    key: &str,
    previous: Option<u64>,
    incremental: bool,
) {
    let revision = previous.unwrap_or(0) + 1;
    let write = state
        .prepare_write(
            key,
            previous,
            revision,
            "native-history-test",
            store.fencing_epoch(),
        )
        .unwrap();
    assert_eq!(write.is_incremental(), incremental);
    let receipt = store.save_native(key, previous, write).await.unwrap();
    state.install_seal(receipt);
}
async fn assert_logical(s: &LiveState, store: &dyn Checkpointer, key: &str, revision: u64) {
    let saved = store.load(key).await.unwrap().unwrap();
    assert_logical_checkpoint(s, &saved, revision);
}
fn assert_logical_checkpoint(s: &LiveState, saved: &Checkpoint, revision: u64) {
    assert_eq!(saved.revision, revision);
    assert_eq!(saved.version, 1);
    assert_eq!(
        serde_json::to_value(&saved.state).unwrap(),
        serde_json::to_value(&**s).unwrap()
    );
}
async fn measured_full_load(
    state: &LiveState,
    store: &dyn Checkpointer,
    key: &str,
    revision: u64,
) -> serde_json::Value {
    let start = std::time::Instant::now();
    let saved = store.load(key).await.unwrap().unwrap();
    let load_us = start.elapsed().as_micros() as u64;
    let start = std::time::Instant::now();
    assert_logical_checkpoint(state, &saved, revision);
    serde_json::json!({
        "load_us": load_us,
        "independent_verify_us": start.elapsed().as_micros() as u64
    })
}
pub(crate) async fn assert_retired_media_delta(
    handle: &RuntimeHandle,
    reference: crate::media::MediaReference,
) {
    let key = format!("retired-native-delta-{}", reference.id());
    let lease = handle
        .acquire_lease(
            key.clone(),
            "reclamation-delta-fixture".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let store = handle.fenced_state(&lease).unwrap();
    let mut state = LiveState::from(closed_state(100_000));
    save(&mut state, &store, &key, None, false).await;
    assert_eq!(state.seal.as_ref().unwrap().end(), 2);
    let previous = store.load(&key).await.unwrap().unwrap();
    state.append(Message::UserParts {
        content: vec![crate::InputPart::Media { reference }],
    });
    *state.complete_mut() = false;
    let write = state
        .prepare_write(
            &key,
            Some(1),
            2,
            "native-history-test",
            store.fencing_epoch(),
        )
        .unwrap();
    assert!(write.is_incremental());
    assert!(store.save_native(&key, Some(1), write).await.is_err());
    let observed = store.load(&key).await.unwrap().unwrap();
    assert_eq!(observed.revision, previous.revision);
    assert_eq!(
        serde_json::to_value(observed.state).unwrap(),
        serde_json::to_value(previous.state).unwrap()
    );
    drop(store);
    handle.release_lease(&lease).await.unwrap();
}

async fn exercise(handle: &RuntimeHandle, key: &str) {
    let lease = handle
        .acquire_lease(key.into(), "history-test".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let store = handle.fenced_state(&lease).unwrap();
    let mut state = LiveState::from(closed_state(100_000));
    save(&mut state, &store, key, None, false).await;
    assert_eq!(state.seal.as_ref().unwrap().end(), 2);
    let segment = format!(
        "history-segment-v1:{}",
        state
            .seal
            .as_ref()
            .unwrap()
            .catalog_head()
            .prefix
            .as_ref()
            .unwrap()
            .node
    );
    // Public full writes cannot target an immutable physical record.
    assert!(
        store
            .save(
                &segment,
                Some(1),
                Checkpoint {
                    version: 1,
                    revision: 2,
                    composition: "malicious replacement".into(),
                    state: RunState::default()
                }
            )
            .await
            .is_err()
    );
    state.append(Message::User {
        content: "new input".into(),
    });
    *state.complete_mut() = false;
    *state.steps_mut() = 1;
    save(&mut state, &store, key, Some(1), true).await;
    assert_logical(&state, &store, key, 2).await;
    state.append(Message::Assistant {
        content: "b".repeat(100_000),
        tool_calls: vec![],
    });
    *state.complete_mut() = true;
    save(&mut state, &store, key, Some(2), true).await;
    assert_eq!(state.seal.as_ref().unwrap().end(), 4);
    assert_logical(&state, &store, key, 3).await;
    // Content equality cannot transfer authorization to another root or
    // composition, including through the erased authority used by Host.
    let wrong_owner = state
        .prepare_write(
            key,
            Some(3),
            4,
            "native-history-test",
            store.fencing_epoch(),
        )
        .unwrap();
    let foreign = format!("{key}-foreign");
    assert!(
        store
            .save_native(&foreign, Some(3), wrong_owner)
            .await
            .is_err()
    );
    assert_logical(&state, &store, key, 3).await;
    save(&mut state, &store, key, Some(3), false).await;
    assert!(
        state
            .prepare_write(
                key,
                Some(4),
                5,
                "different-composition",
                store.fencing_epoch()
            )
            .is_err()
    );
    assert!(state.seal.is_none());
    assert_logical(&state, &store, key, 4).await;
    save(&mut state, &store, key, Some(4), false).await;
    // Any otherwise unrestricted &mut RunState destroys the receipt, so
    // even a public Vec mutation can never masquerade as a tail append.
    state.messages[0] = Message::User {
        content: "rewritten input".into(),
    };
    *state.complete_mut() = false;
    assert!(state.seal.is_none());
    save(&mut state, &store, key, Some(5), false).await;
    assert_logical(&state, &store, key, 6).await;
    assert!(state.seal.is_none());
    *state.complete_mut() = true;
    save(&mut state, &store, key, Some(6), false).await;
    assert!(state.seal.is_some());
    let stale = state
        .prepare_write(
            key,
            Some(7),
            8,
            "native-history-test",
            store.fencing_epoch(),
        )
        .unwrap();
    assert!(stale.is_incremental());
    handle.release_lease(&lease).await.unwrap();
    let replacement = handle
        .acquire_lease(
            key.into(),
            "different-owner".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let new_store = handle.fenced_state(&replacement).unwrap();
    assert!(new_store.save_native(key, Some(7), stale).await.is_err());
    assert_logical(&state, &new_store, key, 7).await;
    handle.release_lease(&replacement).await.unwrap();
}
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_native_tail_is_fenced_and_arbitrary_rewrite_invalidates() {
    let dir = tempfile::tempdir().unwrap();
    let native = crate::durable::SqliteStore::open(&dir.path().join("native.sqlite")).unwrap();
    let handle = RuntimeHandle::erase(native);
    exercise(&handle, "native-test").await;
}
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_native_tail_refuses_missing_segment_and_stale_revision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.sqlite");
    let native = crate::durable::SqliteStore::open(&path).unwrap();
    let handle = RuntimeHandle::erase(native);
    let key = "native-missing";
    let lease = handle
        .acquire_lease(key.into(), "history-test".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let store = handle.fenced_state(&lease).unwrap();
    let mut state = LiveState::from(closed_state(100_000));
    save(&mut state, &store, key, None, false).await;
    let segment = state
        .seal
        .as_ref()
        .unwrap()
        .catalog_head()
        .prefix
        .as_ref()
        .unwrap()
        .node
        .clone();
    let delayed = state
        .prepare_write(
            key,
            Some(1),
            2,
            "native-history-test",
            store.fencing_epoch(),
        )
        .unwrap();
    // A legitimate competing CAS supersedes the earlier seal.
    save(&mut state, &store, key, Some(1), false).await;
    assert!(store.save_native(key, Some(1), delayed).await.is_err());
    let write = state
        .prepare_write(
            key,
            Some(2),
            3,
            "native-history-test",
            store.fencing_epoch(),
        )
        .unwrap();
    // Fault-injection in an isolated database: positive membership is
    // checked in the native transaction, not inferred from cached bytes.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    assert!(
        db.execute(
            "DELETE FROM agent_runtime_history_nodes_v1 WHERE node_id=?1",
            [&segment]
        )
        .is_err()
    );
    // Simulate corruption by a raw database administrator outside Runtime.
    db.pragma_update(None, "foreign_keys", false).unwrap();
    db.execute(
        "DELETE FROM agent_runtime_history_nodes_v1 WHERE node_id=?1",
        [&segment],
    )
    .unwrap();
    assert!(store.save_native(key, Some(2), write).await.is_err());
    let rev: u64 = db
        .query_row(
            "SELECT revision FROM agent_runtime_checkpoints WHERE key=?1",
            [key],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rev, 2);
    assert!(store.load(key).await.is_err());
}
#[cfg(feature = "sqlite")]
#[tokio::test]
#[ignore = "explicit native incremental history scaling profile"]
async fn sqlite_native_history_catalog_profile() {
    let mib: usize = std::env::var("NOFY_HISTORY_P1_MIB")
        .unwrap()
        .parse()
        .unwrap();
    assert!(matches!(mib, 1 | 10 | 100));
    let segments: u64 = std::env::var("NOFY_HISTORY_P1_SEGMENTS")
        .map(|v| v.parse().unwrap())
        .unwrap_or(10);
    assert!(matches!(segments, 1 | 10 | 100 | 1000));
    let segment_bytes = mib * 1024 * 1024 / segments as usize;
    assert!(segment_bytes >= 64 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile.sqlite");
    let backend = crate::durable::SqliteStore::open(&path).unwrap();
    let reclamation_guard = std::env::var("NOFY_HISTORY_P1_RECLAMATION").as_deref() == Ok("1");
    if reclamation_guard {
        use crate::media::{
            JobMediaOrigin, LocalMediaBlobStore, MediaStageCatalog, MediaStageCommand,
            MediaStageTicket, stage_original_bytes,
        };
        let media = LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
        let ticket = MediaStageTicket::fresh(
            backend.logical_identity().into(),
            "history-profile-fixture".into(),
            JobMediaOrigin {
                run_id: "history-profile".into(),
                thread_id: "history-profile".into(),
                attachment_index: 0,
            },
            "image/png".into(),
        )
        .unwrap();
        stage_original_bytes(
            &backend,
            &media,
            &ticket,
            Box::pin(futures::stream::iter([Ok(vec![4, 5, 6])])),
            None,
        )
        .await
        .unwrap();
        backend
            .mutate_media_stage(&ticket, MediaStageCommand::Abandon)
            .await
            .unwrap();
        let record = backend.prepare_media_reclamation(&ticket).await.unwrap();
        assert!(!record.confirmed());
    }
    let handle = RuntimeHandle::erase(backend);
    let key = "history-p1";
    let lease = handle
        .acquire_lease(key.into(), "profile".into(), Duration::from_secs(600))
        .await
        .unwrap();
    let store = handle.fenced_state(&lease).unwrap();
    let mut state = LiveState::from(RunState::default());
    for segment in 0..segments {
        let call_id = format!("fixture-call-{segment}");
        state.extend([
            Message::User {
                content: format!("Fixture {segment}: read evidence"),
            },
            Message::Assistant {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: call_id.clone(),
                    name: "read_fixture".into(),
                    arguments: serde_json::json!({"segment":segment}),
                }],
            },
            Message::Tool {
                call_id,
                content: serde_json::json!({"segment":segment,"payload":"x".repeat(segment_bytes)}),
                is_error: false,
            },
            Message::Assistant {
                content: format!("Closed fixture {segment}"),
                tool_calls: vec![],
            },
        ]);
        *state.complete_mut() = true;
        save(
            &mut state,
            &store,
            key,
            (segment != 0).then_some(segment),
            segment != 0,
        )
        .await;
    }
    assert_eq!(state.seal.as_ref().unwrap().end(), 4 * segments as usize);

    state.append(Message::User {
        content: "t".repeat(1024),
    });
    *state.complete_mut() = false;
    save(&mut state, &store, key, Some(segments), true).await;
    let mut samples = Vec::new();
    for i in 0..9 {
        *state.steps_mut() = i + 1;
        let start = std::time::Instant::now();
        save(&mut state, &store, key, Some(segments + 1 + i as u64), true).await;
        samples.push(start.elapsed().as_micros() as u64);
    }
    // Full evidence materialization and independent verification are
    // deliberately outside the native hot-commit timer. Reopening the
    // SQLite handle is not an OS page-cache eviction.
    let warm_full = measured_full_load(&state, &store, key, segments + 10).await;
    drop(store);
    handle.release_lease(&lease).await.unwrap();
    drop(handle);
    let start = std::time::Instant::now();
    let reopened = crate::durable::SqliteStore::open(&path).unwrap();
    let reopen_us = start.elapsed().as_micros() as u64;
    let reopened_full = measured_full_load(&state, &reopened, key, segments + 10).await;
    let db = rusqlite::Connection::open(&path).unwrap();
    let (size, count, archived): (u64,u64,u64) = db.query_row(
        "SELECT (SELECT length(CAST(payload AS BLOB)) FROM agent_runtime_checkpoints WHERE key=?1), (SELECT count(*) FROM agent_runtime_history_nodes_v1), (SELECT sum(byte_len) FROM agent_runtime_history_blobs_v1)",
        [key], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert!(count >= segments);
    let authority_version: u32 = db
        .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
        .unwrap();
    assert_eq!(authority_version, if reclamation_guard { 6 } else { 5 });
    samples.sort_unstable();
    println!(
        "history_catalog {}",
        serde_json::json!({"mib":mib,"segments":count,"root_bytes":size,"archived_bytes":archived,
        "p50_us":samples[4],"p95_us":samples[8],"samples_us":samples,"fixed_tail_bytes":1024,
        "native_delta_commits":segments+9,"total_commits":segments+10,"full_reopen_verified":true,"authority_version":authority_version,
        "warm_full":warm_full,"reopen_us":reopen_us,"reopened_full":reopened_full,
        "note":"hot commit includes live tail snapshot, metadata identity checks and native CAS; full evidence read and independent logical check outside timer; reopen is not OS cache eviction"})
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn agent_host_reuses_native_seal_across_tool_turn() {
    use crate::runtime_contract::FencedRuntimeState;
    use crate::{
        AgentBuilder, Components, Error, Model, ModelRequest, ModelResponse, PromptTemplate,
        RunContext, RunInput, RunOutcome, ToolCatalog, ToolEntry,
    };
    use nofy_tool::runtime::{Tool, ToolCallContext};
    use nofy_tool::types::ToolDescription;
    use serde_json::{Value, json};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    struct Observe {
        inner: FencedRuntimeState,
        commits: Mutex<Vec<bool>>,
    }
    #[async_trait::async_trait]
    impl Checkpointer for Observe {
        fn fencing_epoch(&self) -> Option<crate::state::CheckpointEpoch> {
            self.inner.fencing_epoch()
        }
        fn is_durable(&self) -> bool {
            Checkpointer::is_durable(&self.inner)
        }
        async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
            self.inner.load(key).await
        }
        async fn save(
            &self,
            key: &str,
            expected: Option<u64>,
            cp: Checkpoint,
        ) -> Result<(), Error> {
            self.inner.save(key, expected, cp).await
        }
        async fn save_native(
            &self,
            key: &str,
            expected: Option<u64>,
            write: NativeHistoryWrite,
        ) -> Result<Option<NativeHistorySeal>, Error> {
            let incremental = write.is_incremental();
            let result = self.inner.save_native(key, expected, write).await?;
            self.commits.lock().unwrap().push(incremental);
            Ok(result)
        }
    }
    struct Script;
    #[async_trait::async_trait]
    impl Model for Script {
        async fn complete(
            &self,
            request: ModelRequest,
            _: &RunContext,
        ) -> Result<ModelResponse, Error> {
            match request.messages.last() {
                Some(Message::User { content }) if content == "seed" => Ok(ModelResponse {
                    output: "h".repeat(100_000),
                    ..Default::default()
                }),
                Some(Message::User { content }) if content == "tool turn" => Ok(ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "second-tool".into(),
                        name: "read_fixture".into(),
                        arguments: json!({}),
                    }],
                    ..Default::default()
                }),
                Some(Message::Tool { .. }) => Ok(ModelResponse {
                    output: "verified result".into(),
                    ..Default::default()
                }),
                other => panic!("unexpected model request: {other:?}"),
            }
        }
    }
    struct FixtureTool(Arc<AtomicUsize>);
    impl Tool for FixtureTool {
        type Args = Value;
        type Output = Value;
        fn id(&self) -> nofy_tool::protocol::ToolId {
            nofy_tool::protocol::ToolId::new("read_fixture").unwrap()
        }
        fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
            ToolDescription::new("read_fixture", "Return a deterministic fixture")
        }
        async fn run(
            &self,
            _: ToolCallContext,
            _: Value,
        ) -> Result<Value, nofy_tool::runtime::ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"fixture":"observed"}))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent-native-history.sqlite");
    let handle = RuntimeHandle::erase(crate::durable::SqliteStore::open(&path).unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let mut components = Components::default();
    components.models.insert("model".into(), Arc::new(Script));
    components.prompts.insert(
        "prompt".into(),
        Arc::new(PromptTemplate::new("Test agent.")),
    );
    let mut tools = ToolCatalog::new();
    tools
        .insert(ToolEntry::typed(FixtureTool(count.clone())))
        .unwrap();
    components.tool_packs.insert("fixture".into(), tools);
    let agent = AgentBuilder::new("native-history-agent")
        .model("model")
        .prompt("prompt")
        .tools("fixture")
        .compile(&components)
        .unwrap();
    let thread = "native-history-thread";
    let key = agent.checkpoint_key(thread);
    let lease = handle
        .acquire_lease(key.clone(), "owner".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let observed = Arc::new(Observe {
        inner: handle.fenced_state(&lease).unwrap(),
        commits: Mutex::new(Vec::new()),
    });
    let agent = agent.with_checkpointer(observed.clone());
    let first = agent
        .invoke(RunInput::new("seed"), RunContext::new(thread, "first"))
        .await
        .unwrap();
    let first = match first {
        RunOutcome::Completed { state, .. } => state,
        other => panic!("unexpected {other:?}"),
    };
    assert!(first.complete && first.output.len() == 100_000);
    let prior = observed.commits.lock().unwrap().len();
    let second = agent
        .invoke(
            RunInput::new("tool turn"),
            RunContext::new(thread, "second"),
        )
        .await
        .unwrap();
    let second = match second {
        RunOutcome::Completed { state, .. } => state,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(second.output, "verified result");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(second.messages[..first.messages.len()], first.messages);
    let commits = observed.commits.lock().unwrap()[prior..].to_vec();
    assert!(
        !commits[0],
        "entry must verify full logical state: {commits:?}"
    );
    assert!(
        commits[1..].iter().all(|v| *v) && commits.len() >= 3,
        "hot tool/model commits must retain seal: {commits:?}"
    );
    let stored = observed.load(&key).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&second).unwrap(),
        serde_json::to_value(&stored.state).unwrap()
    );
    println!(
        "native_agent_host_commit_modes full={} incremental={}",
        commits.iter().filter(|v| !**v).count(),
        commits.iter().filter(|v| **v).count()
    );
    handle.release_lease(&lease).await.unwrap();
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database"]
async fn postgres_native_tail_contract() {
    let native = crate::network_storage::NetworkRuntimeCore::connect(
        &std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap(),
    )
    .await
    .unwrap();
    exercise(
        &RuntimeHandle::erase(native),
        &format!("history-native-{}", uuid::Uuid::new_v4()),
    )
    .await;
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated MySQL database"]
async fn mysql_native_tail_contract() {
    let native = crate::network_storage::NetworkRuntimeCore::connect(
        &std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap(),
    )
    .await
    .unwrap();
    exercise(
        &RuntimeHandle::erase(native),
        &format!("history-native-{}", uuid::Uuid::new_v4()),
    )
    .await;
}

// A tool which consumes but does not retain its view must not cause even a
// single clone of an existing large message. A retaining tool must see the
// exact admitted state after the parent diverges, including metadata.
#[test]
fn tool_state_freeze_is_shared_until_a_retained_view_requires_divergence() {
    fn data(state: &RunState) -> *const u8 {
        let Some(Message::Assistant { content, .. }) = state.messages.get(1) else {
            panic!("expected original response");
        };
        content.as_ptr()
    }
    let mut live = LiveState::from(closed_state(1024 * 1024));
    let original_data = data(&live);
    {
        let left = live.freeze_tool_state();
        let right = live.freeze_tool_state();
        assert!(Arc::ptr_eq(&left, &right));
        assert_eq!(data(&left), original_data);
    }
    *live.steps_mut() = 9;
    live.append(Message::User {
        content: "next turn".into(),
    });
    assert_eq!(data(&live), original_data);
    let retained = live.freeze_tool_state();
    *live.steps_mut() = 10;
    live.replace_history(vec![Message::User {
        content: "replacement".into(),
    }]);
    assert_eq!(retained.steps, 9);
    assert_eq!(retained.messages.len(), 3);
    assert_eq!(data(&retained), original_data);
    assert_eq!(live.steps, 10);
    assert_eq!(live.messages.len(), 1);
    assert!(!Arc::ptr_eq(&retained, &live.freeze_tool_state()));
}

#[test]
#[ignore = "explicit 1/10/100 MiB tool snapshot copy profile"]
fn tool_state_freeze_profile() {
    use std::{hint::black_box, time::Instant};
    for mib in [1, 10, 100] {
        let live = LiveState::from(closed_state(mib * 1024 * 1024));
        let mut baseline_ns = Vec::new();
        let mut shared_ns = Vec::new();
        for _ in 0..12 {
            let start = Instant::now();
            let old = Arc::new(black_box((*live).clone()));
            baseline_ns.push(start.elapsed().as_nanos());
            black_box(old);
            let start = Instant::now();
            let new = black_box(live.freeze_tool_state());
            shared_ns.push(start.elapsed().as_nanos());
            assert_eq!(new.messages.len(), live.messages.len());
            assert!(Arc::ptr_eq(&new, &live.state));
        }
        baseline_ns.sort_unstable();
        shared_ns.sort_unstable();
        eprintln!(
            "tool_snapshot_profile mib={mib} old_median_ns={} old_p95_ns={} shared_median_ns={} shared_p95_ns={}",
            baseline_ns[baseline_ns.len() / 2],
            baseline_ns[baseline_ns.len() - 1],
            shared_ns[shared_ns.len() / 2],
            shared_ns[shared_ns.len() - 1],
        );
    }
}

#[cfg(feature = "sqlite")]
async fn exercise_sealed_projection_view(mib: usize) {
    use crate::context_policy::{ActiveContextProjection, ContextUpdate, projected_messages};
    let dir = tempfile::tempdir().unwrap();
    let handle = RuntimeHandle::erase(
        crate::durable::SqliteStore::open(&dir.path().join("projection.sqlite")).unwrap(),
    );
    let key = "sealed-projection-view";
    let lease = handle
        .acquire_lease(key.into(), "fixture".into(), Duration::from_secs(120))
        .await
        .unwrap();
    let store = handle.fenced_state(&lease).unwrap();
    let mut state = closed_state(mib * 1024 * 1024);
    state.hook_progress.input_start_index = Some(0);
    let projection = ActiveContextProjection::from_update(
        &state,
        &ContextUpdate {
            messages: vec![
                state.messages.first().unwrap().clone(),
                Message::Assistant {
                    content: "working summary".into(),
                    tool_calls: vec![],
                },
            ],
            retained_from: 2,
            retained_at: 2,
            input_tokens: 0,
            output_tokens: 0,
            metadata: serde_json::json!({}),
        },
    )
    .unwrap();
    projection.install(&mut state);
    let mut live = LiveState::from(state);
    save(&mut live, &store, key, None, false).await;
    assert!(
        live.seal
            .as_ref()
            .unwrap()
            .certifies_projection(live.context_progress.active_projections.first().unwrap())
    );
    live.append(Message::User {
        content: "new task".into(),
    });
    *live.complete_mut() = false;
    live.hook_progress_mut().input_start_index = Some(2);
    let mut fresh = Vec::new();
    let mut sealed = Vec::new();
    for _ in 0..6 {
        let start = std::time::Instant::now();
        let strict = projected_messages(&live).unwrap();
        fresh.push(start.elapsed().as_micros());
        let start = std::time::Instant::now();
        let verified = live.projected_messages().unwrap();
        sealed.push(start.elapsed().as_micros());
        assert_eq!(strict, verified);
    }
    assert_eq!(live.messages.len(), 3);
    // Still validate the live input boundary, not merely the prior digest.
    live.hook_progress_mut().input_start_index = Some(1);
    assert!(live.seal.is_some());
    assert!(live.projected_messages().is_err());
    live.hook_progress_mut().input_start_index = Some(2);
    // Even an arbitrary same-position rewrite invalidates the prior proof.
    let Some(message) = live.messages.get_mut(1) else {
        panic!("original evidence missing")
    };
    *message = Message::Assistant {
        content: "tampered".into(),
        tool_calls: vec![],
    };
    assert!(live.seal.is_none());
    assert!(live.projected_messages().is_err());
    fresh.sort_unstable();
    sealed.sort_unstable();
    eprintln!("sealed_projection_view mib={mib} strict_us={fresh:?} sealed_us={sealed:?}");
    handle.release_lease(&lease).await.unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sealed_projection_view_remains_exact_and_fails_on_changed_shape_or_raw_source() {
    exercise_sealed_projection_view(1).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
#[ignore = "explicit large sealed projection materialization profile"]
async fn sealed_projection_view_profile() {
    for mib in [1, 10, 100] {
        exercise_sealed_projection_view(mib).await;
    }
}
