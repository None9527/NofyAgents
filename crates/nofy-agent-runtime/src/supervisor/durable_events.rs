use super::*;
#[cfg(test)]
use crate::runtime_contract::RunLifecycle;
use sha2::{Digest, Sha256};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc, oneshot};

const DELTA_CHANNEL_CAPACITY: usize = 256;
const DELTA_BATCH_SIZE: usize = 32;
const DELTA_MAX_DRAIN_BATCH: usize = 64;
const DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(25);

struct BufferedDelta {
    scope: crate::events::EventScope,
    event: crate::agent::RunEvent,
    timestamp_ms: u64,
}

enum SinkCommand {
    Delta(BufferedDelta),
    DeltaSync {
        delta: BufferedDelta,
        ack: oneshot::Sender<Result<(), Error>>,
    },
    Event {
        scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
        timestamp_ms: u64,
        ack: oneshot::Sender<Result<(), Error>>,
    },
    Unique {
        scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
        key: String,
        timestamp_ms: u64,
        ack: oneshot::Sender<Result<(), Error>>,
    },
    Flush {
        ack: oneshot::Sender<Result<(), Error>>,
    },
}

pub(super) struct DurableEventSink {
    clock: Arc<dyn crate::lease::Clock>,
    tx: mpsc::Sender<SinkCommand>,
    delta_primed: AtomicBool,
    async_error: Arc<Mutex<Option<String>>>,
}

impl DurableEventSink {
    pub(super) fn new<A: RuntimeAuthority>(store: A, identity: SupervisedIdentity) -> Self {
        let clock = store.event_clock();
        let (tx, rx) = mpsc::channel(DELTA_CHANNEL_CAPACITY);
        let async_error = Arc::new(Mutex::new(None));
        tokio::spawn(run_writer(store, identity, rx, async_error.clone()));
        Self {
            clock,
            tx,
            delta_primed: AtomicBool::new(false),
            async_error,
        }
    }

    fn check_async_error(&self) -> Result<(), Error> {
        let guard = self
            .async_error
            .lock()
            .map_err(|_| Error::Checkpoint("durable event sink state poisoned".into()))?;
        if let Some(message) = guard.as_ref() {
            return Err(Error::Checkpoint(message.clone()));
        }
        Ok(())
    }

    fn writer_stopped_error(&self) -> Error {
        if let Err(error) = self.check_async_error() {
            return error;
        }
        Error::Checkpoint("durable event sink writer stopped".into())
    }

    async fn send_barrier(
        &self,
        command: SinkCommand,
        ack: oneshot::Receiver<Result<(), Error>>,
    ) -> Result<(), Error> {
        self.tx
            .send(command)
            .await
            .map_err(|_| self.writer_stopped_error())?;
        ack.await.map_err(|_| self.writer_stopped_error())?
    }

    pub(super) async fn record_unique(
        &self,
        scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
        key: &str,
    ) -> Result<(), Error> {
        self.check_async_error()?;
        if key.is_empty() || key.len() > 16384 {
            return Err(Error::Checkpoint("stable event key must fit 16 KiB".into()));
        }
        self.delta_primed.store(false, Ordering::Release);
        let timestamp_ms = self.clock.now_ms();
        let (ack_tx, ack_rx) = oneshot::channel();
        self.send_barrier(
            SinkCommand::Unique {
                scope,
                event,
                key: key.to_string(),
                timestamp_ms,
                ack: ack_tx,
            },
            ack_rx,
        )
        .await
    }
}

#[async_trait::async_trait]
impl crate::events::EventSink for DurableEventSink {
    async fn record_once(
        &self,
        scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
        key: &str,
    ) -> Result<(), Error> {
        self.record_unique(scope, event, key).await
    }

    async fn record(
        &self,
        scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
    ) -> Result<(), Error> {
        self.check_async_error()?;
        let timestamp_ms = self.clock.now_ms();
        if matches!(event, crate::agent::RunEvent::ModelDelta { .. }) {
            let delta = BufferedDelta {
                scope,
                event,
                timestamp_ms,
            };
            let sync_first = !self.delta_primed.swap(true, Ordering::AcqRel);
            if sync_first {
                let (ack_tx, ack_rx) = oneshot::channel();
                let result = self
                    .send_barrier(SinkCommand::DeltaSync { delta, ack: ack_tx }, ack_rx)
                    .await;
                if result.is_err() {
                    self.delta_primed.store(false, Ordering::Release);
                }
                return result;
            }
            self.tx
                .send(SinkCommand::Delta(delta))
                .await
                .map_err(|_| self.writer_stopped_error())?;
            return self.check_async_error();
        }
        self.delta_primed.store(false, Ordering::Release);
        let (ack_tx, ack_rx) = oneshot::channel();
        self.send_barrier(
            SinkCommand::Event {
                scope,
                event,
                timestamp_ms,
                ack: ack_tx,
            },
            ack_rx,
        )
        .await
    }

    async fn flush(&self) -> Result<(), Error> {
        self.check_async_error()?;
        self.delta_primed.store(false, Ordering::Release);
        let (ack_tx, ack_rx) = oneshot::channel();
        self.send_barrier(SinkCommand::Flush { ack: ack_tx }, ack_rx)
            .await
    }
}

fn record_async_error(
    shared: &Arc<Mutex<Option<String>>>,
    local: &mut Option<String>,
    error: Error,
) -> String {
    let message = match error {
        Error::Checkpoint(message) => message,
        other => other.to_string(),
    };
    *local = Some(message.clone());
    if let Ok(mut guard) = shared.lock()
        && guard.is_none()
    {
        *guard = Some(message.clone());
    }
    message
}

fn reply_barrier_err(command: SinkCommand, error: Error) {
    match command {
        SinkCommand::Delta(_) => {}
        SinkCommand::DeltaSync { ack, .. }
        | SinkCommand::Event { ack, .. }
        | SinkCommand::Unique { ack, .. }
        | SinkCommand::Flush { ack } => {
            let _ = ack.send(Err(error));
        }
    }
}

async fn flush_pending<A: RuntimeAuthority>(
    store: &A,
    identity: &SupervisedIdentity,
    pending: &mut Vec<BufferedDelta>,
) -> Result<(), Error> {
    if pending.is_empty() {
        return Ok(());
    }
    let batch = std::mem::take(pending);
    let events = batch
        .into_iter()
        .map(|item| (item.scope, item.event, item.timestamp_ms))
        .collect();
    store
        .append_event_batch(&identity.lease, &identity.run_id, events)
        .await?;
    Ok(())
}

async fn commit_unique_event<A: RuntimeAuthority>(
    store: &A,
    identity: &SupervisedIdentity,
    scope: crate::events::EventScope,
    event: crate::agent::RunEvent,
    key: String,
    timestamp_ms: u64,
) -> Result<(), Error> {
    store
        .append_stable_event(
            &identity.lease,
            &identity.run_id,
            scope,
            event,
            key,
            timestamp_ms,
        )
        .await
}

async fn handle_barrier<A: RuntimeAuthority>(
    store: &A,
    identity: &SupervisedIdentity,
    pending: &mut Vec<BufferedDelta>,
    command: SinkCommand,
    async_error: &Arc<Mutex<Option<String>>>,
    poisoned: &mut Option<String>,
) {
    if !pending.is_empty()
        && let Err(error) = flush_pending(store, identity, pending).await
    {
        let message = record_async_error(async_error, poisoned, error);
        reply_barrier_err(command, Error::Checkpoint(message));
        return;
    }
    match command {
        SinkCommand::Delta(_) => {}
        SinkCommand::Flush { ack } => {
            let _ = ack.send(Ok(()));
        }
        SinkCommand::DeltaSync { delta, ack } => {
            let result = store
                .append_event_batch(
                    &identity.lease,
                    &identity.run_id,
                    vec![(delta.scope, delta.event, delta.timestamp_ms)],
                )
                .await
                .map(|_| ());
            let _ = ack.send(result);
        }
        SinkCommand::Event {
            scope,
            event,
            timestamp_ms,
            ack,
        } => {
            let result = store
                .append_event_batch(
                    &identity.lease,
                    &identity.run_id,
                    vec![(scope, event, timestamp_ms)],
                )
                .await
                .map(|_| ());
            let _ = ack.send(result);
        }
        SinkCommand::Unique {
            scope,
            event,
            key,
            timestamp_ms,
            ack,
        } => {
            let result =
                commit_unique_event(store, identity, scope, event, key, timestamp_ms).await;
            let _ = ack.send(result);
        }
    }
}

async fn run_writer<A: RuntimeAuthority>(
    store: A,
    identity: SupervisedIdentity,
    mut rx: mpsc::Receiver<SinkCommand>,
    async_error: Arc<Mutex<Option<String>>>,
) {
    let mut pending: Vec<BufferedDelta> = Vec::with_capacity(DELTA_BATCH_SIZE);
    let mut flush_deadline: Option<tokio::time::Instant> = None;
    let mut poisoned: Option<String> = None;

    loop {
        let next = if let Some(deadline) = flush_deadline {
            tokio::select! {
                biased;
                cmd = rx.recv() => Some(cmd),
                _ = tokio::time::sleep_until(deadline) => None,
            }
        } else {
            Some(rx.recv().await)
        };

        match next {
            None => {
                flush_deadline = None;
                if poisoned.is_none()
                    && let Err(error) = flush_pending(&store, &identity, &mut pending).await
                {
                    record_async_error(&async_error, &mut poisoned, error);
                }
            }
            Some(None) => {
                if poisoned.is_none()
                    && !pending.is_empty()
                    && let Err(error) = flush_pending(&store, &identity, &mut pending).await
                {
                    record_async_error(&async_error, &mut poisoned, error);
                }
                break;
            }
            Some(Some(command)) => {
                if let Some(reason) = &poisoned {
                    reply_barrier_err(command, Error::Checkpoint(reason.clone()));
                    continue;
                }
                match command {
                    SinkCommand::Delta(delta) => {
                        if pending.is_empty() {
                            flush_deadline =
                                Some(tokio::time::Instant::now() + DELTA_FLUSH_INTERVAL);
                        }
                        pending.push(delta);
                        let mut deferred_barrier = None;
                        let mut channel_closed = false;
                        while pending.len() < DELTA_MAX_DRAIN_BATCH {
                            match rx.try_recv() {
                                Ok(SinkCommand::Delta(more)) => pending.push(more),
                                Ok(other) => {
                                    deferred_barrier = Some(other);
                                    break;
                                }
                                Err(mpsc::error::TryRecvError::Empty) => break,
                                Err(mpsc::error::TryRecvError::Disconnected) => {
                                    channel_closed = true;
                                    break;
                                }
                            }
                        }
                        if let Some(barrier) = deferred_barrier {
                            flush_deadline = None;
                            handle_barrier(
                                &store,
                                &identity,
                                &mut pending,
                                barrier,
                                &async_error,
                                &mut poisoned,
                            )
                            .await;
                        } else if channel_closed
                            || pending.len() >= DELTA_BATCH_SIZE
                            || flush_deadline
                                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                        {
                            flush_deadline = None;
                            if let Err(error) = flush_pending(&store, &identity, &mut pending).await
                            {
                                record_async_error(&async_error, &mut poisoned, error);
                            }
                            if channel_closed {
                                break;
                            }
                        }
                    }
                    barrier => {
                        flush_deadline = None;
                        handle_barrier(
                            &store,
                            &identity,
                            &mut pending,
                            barrier,
                            &async_error,
                            &mut poisoned,
                        )
                        .await;
                    }
                }
            }
        }
    }
}

impl SqliteStore {
    pub(super) async fn append_stable_event_native(
        &self,
        proof: &Lease,
        root: &str,
        mut scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error> {
        let lease = proof.clone();
        let root = root.to_owned();
        if key.is_empty() || key.len() > 16384 {
            return Err(Error::Checkpoint("stable event key must fit 16 KiB".into()));
        }
        let clock = self.clock.clone();
        scope.root_run_id = root.clone();
        let bytes = serde_json::to_vec(&(&scope, &event)).map_err(db_error)?;
        let digest = format!("{:x}", Sha256::digest(bytes));
        self.transaction(move |tx| {
            storage::check_supervised_root(tx, &lease, &root, clock.now_ms())?;
            let previous: Option<String> = tx
                .query_row(
                    "SELECT digest FROM agent_runtime_events WHERE root_id = ?1 AND event_key = ?2",
                    params![root, key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(previous) = previous {
                return if previous == digest {
                    Ok(())
                } else {
                    Err(Error::Checkpoint(
                        "stable event key reused with changed scope/payload".into(),
                    ))
                };
            }
            let envelope = crate::events::EventEnvelope {
                version: 1,
                cursor: 0,
                timestamp_ms,
                scope,
                event,
            };
            storage::append_unique_event(tx, &root, &key, &digest, envelope)?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{EventScope, EventSink, RunEvent};

    struct EventFixtureModel;
    #[async_trait::async_trait]
    impl crate::Model for EventFixtureModel {
        async fn complete(
            &self,
            _: crate::ModelRequest,
            _: &RunContext,
        ) -> Result<crate::ModelResponse, Error> {
            Err(Error::Model(
                "event fixture never dispatches a model".into(),
            ))
        }
    }

    fn fixture_key(thread: &str) -> String {
        crate::state::checkpoint_key("event-fixture", thread)
    }

    async fn register_root(store: &SqliteStore, thread: &str, root: &str) -> Lease {
        use crate::registry::{
            InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry,
        };
        let mut registry = ModuleRegistry::default();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "event.model",
                "1",
                ModuleInstance::Model(Arc::new(EventFixtureModel)),
            )))
            .unwrap();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "event.prompt",
                "1",
                ModuleInstance::Prompt(Arc::new(crate::StaticPrompt("fixture".into()))),
            )))
            .unwrap();
        for (id, factory) in [("model", "event.model"), ("prompt", "event.prompt")] {
            registry
                .define(ModuleDefinition {
                    reference: ModuleRef::new(id, "1"),
                    factory: factory.into(),
                    config: serde_json::json!({}),
                    dependencies: Default::default(),
                })
                .unwrap();
        }
        let definition=serde_json::from_value(serde_json::json!({"name":"event-fixture","model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"}})).unwrap();
        let compiled = CompiledProgram::for_agent(
            &crate::compile::compile_agent(definition, &registry).unwrap(),
        )
        .unwrap();
        let lease = store
            .acquire(fixture_key(thread), "worker", Duration::from_secs(20))
            .await
            .unwrap();
        store
            .begin_execution(
                &lease,
                ExecutionRecord {
                    submission: None,
                    run_id: root.into(),
                    thread_id: thread.into(),
                    snapshot: compiled.snapshot.clone(),
                    composition: compiled.agent.composition_identity().into(),
                    status: "running".into(),
                    outcome: None,
                    error: None,
                    model_failure: None,
                },
                false,
            )
            .await
            .unwrap();
        lease
    }

    #[tokio::test]
    async fn event_mutations_refuse_another_live_root_lease() {
        let temp = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&temp.path().join("roots.db")).unwrap();
        let first = register_root(&store, "thread-a", "root-a").await;
        let second = register_root(&store, "thread-b", "root-b").await;
        let scope = EventScope::new("event-fixture", &RunContext::new("thread-b", "root-b"));
        assert!(
            store
                .append_event_batch(
                    &first,
                    "root-b",
                    vec![(scope.clone(), RunEvent::Finished, 1)]
                )
                .await
                .is_err()
        );
        assert!(
            store
                .append_stable_event(
                    &first,
                    "root-b",
                    scope.clone(),
                    RunEvent::Finished,
                    "receipt".into(),
                    2
                )
                .await
                .is_err()
        );
        assert!(store.events("root-b", 0, 10).await.unwrap().is_empty());
        store
            .append_stable_event(
                &second,
                "root-b",
                scope,
                RunEvent::Finished,
                "receipt".into(),
                3,
            )
            .await
            .unwrap();
        assert_eq!(store.events("root-b", 0, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stable_events_are_atomic_immutable_replayable_and_fenced_after_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let lease = register_root(&store, "thread", "root").await;
        let sink = DurableEventSink::new(
            store.clone(),
            SupervisedIdentity {
                run_id: "root".into(),
                lease: lease.clone(),
            },
        );
        let scope = EventScope::new("workflow", &RunContext::new("thread", "run"));
        let sql = rusqlite::Connection::open(&path).unwrap();
        sql.execute_batch(
            "CREATE TRIGGER reject_event_receipt BEFORE INSERT ON agent_runtime_events
             WHEN NEW.event_key IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'receipt failed'); END;",
        )
        .unwrap();
        assert!(
            sink.record_once(scope.clone(), RunEvent::Finished, "lost-receipt")
                .await
                .is_err()
        );
        assert!(store.events("root", 0, 100).await.unwrap().is_empty());
        sql.execute_batch("DROP TRIGGER reject_event_receipt")
            .unwrap();
        drop(sql);
        sink.record_once(
            scope.clone(),
            RunEvent::RunStarted { resume: false },
            "start",
        )
        .await
        .unwrap();
        sink.record_once(
            scope.clone(),
            RunEvent::RunStarted { resume: false },
            "start",
        )
        .await
        .unwrap();
        assert!(
            sink.record_once(
                scope.clone(),
                RunEvent::RunStarted { resume: true },
                "start"
            )
            .await
            .is_err()
        );
        let events = store.events("root", 0, 100).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].scope.root_run_id, "root");
        let cursor = events[0].cursor;
        store.release(&lease).await.unwrap();
        assert!(
            sink.record_once(scope.clone(), RunEvent::Finished, "finish")
                .await
                .is_err()
        );
        let reopened = SqliteStore::open(&path).unwrap();
        let lease = reopened
            .acquire(
                fixture_key("thread"),
                "next-worker",
                Duration::from_secs(20),
            )
            .await
            .unwrap();
        let sink = DurableEventSink::new(
            reopened.clone(),
            SupervisedIdentity {
                run_id: "root".into(),
                lease: lease.clone(),
            },
        );
        sink.record_once(
            scope.clone(),
            RunEvent::RunStarted { resume: false },
            "start",
        )
        .await
        .unwrap();
        sink.record_once(scope.clone(), RunEvent::Finished, "finish")
            .await
            .unwrap();
        let events = reopened.events("root", 0, 100).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].cursor, cursor);
        assert!(events[1].cursor > cursor);
    }

    #[tokio::test]
    async fn burst_model_deltas_interleaved_with_non_delta_events_preserve_order_and_reduce_transactions()
     {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("burst.db");
        let store = SqliteStore::open(&path).unwrap();
        let lease = register_root(&store, "thread-burst", "burst-root").await;
        let mut run_watch = store.watch_run("burst-root").unwrap();
        let other_watch = store.watch_run("other-root").unwrap();
        let workspace_watch = store.observe_workspace();
        let sink = DurableEventSink::new(
            store.clone(),
            SupervisedIdentity {
                run_id: "burst-root".into(),
                lease: lease.clone(),
            },
        );
        let scope = EventScope::new("agent", &RunContext::new("thread-burst", "burst-root"));
        let writes_before = store.committed_write_transactions();

        sink.record(scope.clone(), RunEvent::RunStarted { resume: false })
            .await
            .unwrap();
        sink.record(scope.clone(), RunEvent::ModelStarted { step: 1 })
            .await
            .unwrap();
        for idx in 0..250usize {
            sink.record(
                scope.clone(),
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text {
                        text: format!("d1-{idx}"),
                    },
                },
            )
            .await
            .unwrap();
        }
        sink.record(
            scope.clone(),
            RunEvent::ToolStarted {
                call: ToolCall {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                },
            },
        )
        .await
        .unwrap();
        sink.record_once(
            scope.clone(),
            RunEvent::Hook {
                event_id: "ev-1".into(),
                event_name: "after_tool".into(),
                hook: "audit".into(),
                status: "ok".into(),
                detail: None,
            },
            "hook-ev-1",
        )
        .await
        .unwrap();
        sink.record(
            scope.clone(),
            RunEvent::ToolCompleted {
                call_id: "call-1".into(),
                result: serde_json::json!({"ok": true}),
                is_error: false,
            },
        )
        .await
        .unwrap();
        for idx in 0..250usize {
            sink.record(
                scope.clone(),
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text {
                        text: format!("d2-{idx}"),
                    },
                },
            )
            .await
            .unwrap();
        }
        sink.record(
            scope.clone(),
            RunEvent::ModelCompleted {
                output: "done".into(),
            },
        )
        .await
        .unwrap();
        sink.record(
            scope.clone(),
            RunEvent::Terminated {
                status: crate::events::RunStatus::Completed,
                reason: None,
            },
        )
        .await
        .unwrap();
        sink.record(scope.clone(), RunEvent::Finished)
            .await
            .unwrap();

        let writes_used = store.committed_write_transactions() - writes_before;
        let events = store.events("burst-root", 0, 1000).await.unwrap();
        assert_eq!(events.len(), 508);
        for (idx, envelope) in events.iter().enumerate() {
            assert_eq!(envelope.cursor, (idx + 1) as u64);
            assert_eq!(envelope.scope.root_run_id, "burst-root");
        }
        assert!(matches!(
            events[0].event,
            RunEvent::RunStarted { resume: false }
        ));
        assert!(matches!(
            events[1].event,
            RunEvent::ModelStarted { step: 1 }
        ));
        for idx in 0..250usize {
            assert!(matches!(
                &events[2 + idx].event,
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text { text }
                } if text == &format!("d1-{idx}")
            ));
        }
        assert!(matches!(events[252].event, RunEvent::ToolStarted { .. }));
        assert!(matches!(events[253].event, RunEvent::Hook { .. }));
        assert!(matches!(events[254].event, RunEvent::ToolCompleted { .. }));
        for idx in 0..250usize {
            assert!(matches!(
                &events[255 + idx].event,
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text { text }
                } if text == &format!("d2-{idx}")
            ));
        }
        assert!(matches!(
            &events[505].event,
            RunEvent::ModelCompleted { output } if output == "done"
        ));
        assert!(matches!(
            events[506].event,
            RunEvent::Terminated {
                status: crate::events::RunStatus::Completed,
                ..
            }
        ));
        assert!(matches!(events[507].event, RunEvent::Finished));

        // 508 events must commit in dramatically fewer SQLite transactions than 508
        // (at least 10x reduction even in the worst batch alignment).
        assert!(
            writes_used <= 35,
            "expected batched SQLite write transactions <= 35 for 508 events, got {writes_used}"
        );
        assert_eq!(*run_watch.borrow_and_update(), writes_used);
        assert!(!other_watch.has_changed().unwrap());
        assert!(!workspace_watch.has_changed().unwrap());
        store.release(&lease).await.unwrap();
    }

    #[tokio::test]
    async fn sub_batch_deltas_flush_within_short_timeout_and_on_explicit_flush_barrier() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("timeout.db");
        let store = SqliteStore::open(&path).unwrap();
        let lease = register_root(&store, "thread-timeout", "timeout-root").await;
        let mut run_watch = store.watch_run("timeout-root").unwrap();
        let sink = DurableEventSink::new(
            store.clone(),
            SupervisedIdentity {
                run_id: "timeout-root".into(),
                lease: lease.clone(),
            },
        );
        let scope = EventScope::new("agent", &RunContext::new("thread-timeout", "timeout-root"));

        // Leading-edge first delta is durable immediately before record() returns.
        sink.record(
            scope.clone(),
            RunEvent::ModelDelta {
                delta: crate::ModelDelta::Text { text: "t0".into() },
            },
        )
        .await
        .unwrap();
        let immediate = store.events("timeout-root", 0, 100).await.unwrap();
        assert_eq!(immediate.len(), 1);
        let _ = run_watch.borrow_and_update();

        // Five more deltas (< DELTA_BATCH_SIZE) must auto-flush on the 25ms timer.
        let started = std::time::Instant::now();
        for idx in 1..=5usize {
            sink.record(
                scope.clone(),
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text {
                        text: format!("t{idx}"),
                    },
                },
            )
            .await
            .unwrap();
        }
        tokio::time::timeout(Duration::from_millis(250), run_watch.changed())
            .await
            .expect("buffered deltas must flush within short timeout")
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "timer flush took too long: {:?}",
            started.elapsed()
        );
        let after_timer = store.events("timeout-root", 0, 100).await.unwrap();
        assert_eq!(after_timer.len(), 6);

        // Explicit flush barrier commits buffered deltas synchronously.
        for idx in 6..=9usize {
            sink.record(
                scope.clone(),
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text {
                        text: format!("t{idx}"),
                    },
                },
            )
            .await
            .unwrap();
        }
        sink.flush().await.unwrap();
        let all = store.events("timeout-root", 0, 100).await.unwrap();
        assert_eq!(all.len(), 10);
        for (idx, envelope) in all.iter().enumerate() {
            assert_eq!(envelope.cursor, (idx + 1) as u64);
            assert!(matches!(
                &envelope.event,
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text { text }
                } if text == &format!("t{idx}")
            ));
        }
        store.release(&lease).await.unwrap();
    }

    #[tokio::test]
    async fn drop_barrier_flushes_buffered_deltas_without_loss() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("drop.db");
        let store = SqliteStore::open(&path).unwrap();
        let lease = register_root(&store, "thread-drop", "drop-root").await;
        let mut run_watch = store.watch_run("drop-root").unwrap();
        let sink = DurableEventSink::new(
            store.clone(),
            SupervisedIdentity {
                run_id: "drop-root".into(),
                lease: lease.clone(),
            },
        );
        let scope = EventScope::new("agent", &RunContext::new("thread-drop", "drop-root"));

        for idx in 0..18usize {
            sink.record(
                scope.clone(),
                RunEvent::ModelDelta {
                    delta: crate::ModelDelta::Text {
                        text: format!("drop-{idx}"),
                    },
                },
            )
            .await
            .unwrap();
        }
        let _ = run_watch.borrow_and_update();
        drop(sink);

        // Wait until writer flushes the remaining buffered deltas on channel close.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let events = store.events("drop-root", 0, 100).await.unwrap();
            if events.len() == 18 {
                for (idx, envelope) in events.iter().enumerate() {
                    assert_eq!(envelope.cursor, (idx + 1) as u64);
                    assert!(matches!(
                        &envelope.event,
                        RunEvent::ModelDelta {
                            delta: crate::ModelDelta::Text { text }
                        } if text == &format!("drop-{idx}")
                    ));
                }
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected 18 deltas flushed on drop, got {}",
                events.len()
            );
            let _ = tokio::time::timeout(Duration::from_millis(50), run_watch.changed()).await;
            let _ = run_watch.borrow_and_update();
        }
        store.release(&lease).await.unwrap();
    }

    #[tokio::test]
    async fn async_delta_flush_error_on_lease_loss_surfaces_without_silent_loss() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lease_loss.db");
        let store = SqliteStore::open(&path).unwrap();
        let lease = register_root(&store, "thread-lease", "lease-root").await;
        let sink = DurableEventSink::new(
            store.clone(),
            SupervisedIdentity {
                run_id: "lease-root".into(),
                lease: lease.clone(),
            },
        );
        let scope = EventScope::new("agent", &RunContext::new("thread-lease", "lease-root"));

        // First delta commits synchronously under valid lease.
        sink.record(
            scope.clone(),
            RunEvent::ModelDelta {
                delta: crate::ModelDelta::Text { text: "ok".into() },
            },
        )
        .await
        .unwrap();

        // Release lease, then enqueue async deltas and hit a non-delta barrier.
        store.release(&lease).await.unwrap();
        for idx in 0..4usize {
            let _ = sink
                .record(
                    scope.clone(),
                    RunEvent::ModelDelta {
                        delta: crate::ModelDelta::Text {
                            text: format!("after-release-{idx}"),
                        },
                    },
                )
                .await;
        }
        let err = sink
            .record(scope.clone(), RunEvent::Finished)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("lease fence lost or expired"),
            "expected lease fence error, got {err}"
        );
        let flush_err = sink.flush().await.unwrap_err();
        assert!(
            flush_err
                .to_string()
                .contains("lease fence lost or expired"),
            "sticky async error must persist on flush: {flush_err}"
        );
        // Only the initial delta committed before lease release; no out-of-order Finished event.
        let persisted = store.events("lease-root", 0, 100).await.unwrap();
        assert_eq!(persisted.len(), 1);
    }
}
