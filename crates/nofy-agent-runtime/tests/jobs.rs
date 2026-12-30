#![cfg(feature = "sqlite")]
use nofy_agent_runtime::{
    compile::*,
    durable::*,
    governance::{
        BudgetLimits,
        declarative::{BudgetResourceFactory, ConnectedBudgetFactory},
    },
    mailbox::*,
    program::CompiledProgram,
    registry::*,
    supervisor::{RunSupervisor, jobs::*},
    *,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

struct Echo {
    seen: Arc<Mutex<Vec<(String, ModelRequest)>>>,
    gate: Option<Arc<Notify>>,
    started: Arc<Notify>,
    gated: AtomicBool,
}
#[async_trait::async_trait]
impl Model for Echo {
    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.seen
            .lock()
            .unwrap()
            .push((context.run_id.clone(), request.clone()));
        if let Some(gate) = &self.gate
            && context.run_id == "original"
            && !self.gated.swap(true, Ordering::SeqCst)
        {
            self.started.notify_one();
            gate.notified().await;
        }
        let output = request
            .messages
            .iter()
            .rev()
            .find_map(|m| {
                if let Message::User { content } = m {
                    Some(content.clone())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        Ok(ModelResponse {
            output,
            ..Default::default()
        })
    }
}
fn message(text: &str) -> PendingInterjection<InputPart> {
    PendingInterjection {
        text: text.into(),
        attachments: vec![],
    }
}
fn registry(
    store: &SqliteStore,
    model: Arc<dyn Model>,
    revision: &str,
    prompt: Option<Arc<dyn Prompt>>,
) -> ModuleRegistry {
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "host.model",
            revision,
            ModuleInstance::Model(model),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "host.prompt",
            "1",
            ModuleInstance::Prompt(
                prompt.unwrap_or_else(|| Arc::new(StaticPrompt("system".into()))),
            ),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(
            BudgetResourceFactory::new(
                Arc::new(store.clone()),
                "host@1",
                BudgetLimits {
                    max_model_calls: Some(100),
                    ..Default::default()
                },
                1,
            )
            .unwrap(),
        ))
        .unwrap();
    registry
        .register_factory(Arc::new(ConnectedBudgetFactory))
        .unwrap();
    for (id, factory, config, dependencies) in [
        ("model", "host.model", json!({}), BTreeMap::new()),
        ("prompt", "host.prompt", json!({}), BTreeMap::new()),
        ("ledger", "resource.budget", json!({}), BTreeMap::new()),
        (
            "budget",
            "governance.budget",
            json!({}),
            BTreeMap::from([("budget".into(), ModuleRef::new("ledger", "1"))]),
        ),
    ] {
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new(id, "1"),
                factory: factory.into(),
                config,
                dependencies,
            })
            .unwrap();
    }
    registry.require_governance(ModuleRef::new("budget", "1"));
    registry
}
fn compiled(registry: &ModuleRegistry) -> CompiledProgram {
    CompiledProgram::for_agent(
        &compile_agent(serde_json::from_value(json!({"name":"queued","model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"}})).unwrap(), registry).unwrap(),
    )
    .unwrap()
}
type EchoParts = (
    Arc<Echo>,
    Arc<Mutex<Vec<(String, ModelRequest)>>>,
    Arc<Notify>,
);
fn echo(gate: Option<Arc<Notify>>) -> EchoParts {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new(Notify::new());
    (
        Arc::new(Echo {
            seen: seen.clone(),
            gate,
            started: started.clone(),
            gated: AtomicBool::new(false),
        }),
        seen,
        started,
    )
}
fn job_submission(
    compiled: &CompiledProgram,
    thread: &str,
    run: &str,
    text: &str,
) -> ProgramSubmission {
    ProgramSubmission::for_program(compiled, thread, run, Some(message(text))).unwrap()
}

#[tokio::test]
async fn submitted_input_is_durable_pure_immutable_and_replays_completed_outcome() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    let compiled = compiled(&registry);
    let submission = job_submission(&compiled, "thread", "job", "accepted text");
    let supervisor = RunSupervisor::new(store.clone());
    let first = supervisor.submit_program(submission.clone()).await.unwrap();
    assert!(matches!(first.status, JobStatus::Queued));
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(
        supervisor
            .submit_program(submission.clone())
            .await
            .unwrap()
            .digest,
        first.digest
    );
    let mut changed = submission;
    changed.input = Some(message("different"));
    assert!(supervisor.submit_program(changed).await.is_err());
    assert!(store.execution_record("job").await.unwrap().is_none());
    assert!(
        supervisor
            .execute_program(
                &compiled,
                RunInput::new("bypass"),
                RunContext::new("thread", "job")
            )
            .await
            .is_err()
    );
    let reopened = SqliteStore::open(&path).unwrap();
    let worker = RunSupervisor::new(reopened.clone());
    let Some(RunOutcome::Completed { output, state }) =
        worker.execute_submitted(&registry, "job").await.unwrap()
    else {
        panic!("not completed")
    };
    assert_eq!(output, "accepted text");
    assert_eq!(
        state
            .messages
            .iter()
            .filter(|m| matches!(m,Message::User {content} if content=="accepted text"))
            .count(),
        1
    );
    assert!(state.input_progress.initial.is_some());
    assert!(matches!(
        reopened.execution_job("job").await.unwrap().unwrap().status,
        JobStatus::Closed
    ));
    assert!(matches!(
        worker.execute_submitted(&registry, "job").await.unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn queued_turns_keep_fifo_and_survive_active_root_switch_without_rerouting_old_interjections()
{
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let gate = Arc::new(Notify::new());
    let (model, seen, started) = echo(Some(gate.clone()));
    let registry = registry(&store, model, "1", None);
    let compiled = Arc::new(compiled(&registry));
    let original = {
        let compiled = compiled.clone();
        let store = store.clone();
        tokio::spawn(async move {
            RunSupervisor::new(store)
                .execute_program(
                    &compiled,
                    RunInput::new("original text"),
                    RunContext::new("thread", "original"),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_program(job_submission(&compiled, "thread", "one", "first queued"))
        .await
        .unwrap();
    let address = InputAddress::for_run("queued", &RunContext::new("thread", "original"));
    let steer = MailEnvelope {
        address: address.clone(),
        input_id: "held".into(),
        input: MailInput::Interject {
            message: message("old recipient only"),
        },
    };
    store.submit(steer).await.unwrap();
    supervisor
        .submit_program(job_submission(&compiled, "thread", "two", "second queued"))
        .await
        .unwrap();
    gate.notify_one();
    assert!(matches!(
        original.await.unwrap().unwrap(),
        RunOutcome::Completed { .. }
    ));
    let mut wrong_submission = job_submission(&compiled, "thread", "wrong-run", "different");
    wrong_submission.composition_digest = "0".repeat(64);
    assert!(supervisor.submit_program(wrong_submission).await.is_err());
    assert!(store.execution_job("wrong-run").await.unwrap().is_none());
    assert!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap()
            .is_none()
    );
    for (run, text) in [("one", "first queued"), ("two", "second queued")] {
        let Some(RunOutcome::Completed { output, .. }) = supervisor
            .run_next(&registry, "queued", "thread")
            .await
            .unwrap()
        else {
            panic!("not completed")
        };
        assert_eq!(output, text);
        assert!(matches!(
            store.execution_job(run).await.unwrap().unwrap().status,
            JobStatus::Closed
        ));
    }
    assert_eq!(
        store
            .input_status(&address, "held")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Delivered
    );
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.iter().map(|(run, _)| run.as_str()).collect::<Vec<_>>(),
        vec!["original", "original", "one", "two"]
    );
}

#[tokio::test]
async fn cancelling_queued_turn_keeps_current_run_interjection_working() {
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let gate = Arc::new(Notify::new());
    let (model, seen, started) = echo(Some(gate.clone()));
    let registry = registry(&store, model, "1", None);
    let compiled = Arc::new(compiled(&registry));
    let original = {
        let compiled = compiled.clone();
        let store = store.clone();
        tokio::spawn(async move {
            RunSupervisor::new(store)
                .execute_program(
                    &compiled,
                    RunInput::new("original text"),
                    RunContext::new("thread", "original"),
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_program(job_submission(&compiled, "thread", "cancel-me", "unused"))
        .await
        .unwrap();
    let address = InputAddress::for_run("queued", &RunContext::new("thread", "original"));
    store
        .submit(MailEnvelope {
            address: address.clone(),
            input_id: "steer".into(),
            input: MailInput::Interject {
                message: message("keep this interjection"),
            },
        })
        .await
        .unwrap();
    supervisor.cancel_submitted("cancel-me").await.unwrap();
    supervisor.cancel_submitted("cancel-me").await.unwrap();
    assert_eq!(
        store
            .input_status(&address, "steer")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Pending
    );
    gate.notify_one();
    assert!(matches!(
        original.await.unwrap().unwrap(),
        RunOutcome::Completed { .. }
    ));
    assert_eq!(
        store
            .input_status(&address, "steer")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Delivered
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert!(
        supervisor
            .run_next(&registry, "queued", "thread")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn failed_factory_restore_never_creates_a_run_or_sends_model_io() {
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let original = registry(&store, model.clone(), "1", None);
    let compiled = compiled(&original);
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_program(job_submission(&compiled, "thread", "run", "query"))
        .await
        .unwrap();
    let drifted = registry(&store, model, "2", None);
    assert!(supervisor.execute_submitted(&drifted, "run").await.is_err());
    assert!(seen.lock().unwrap().is_empty());
    assert!(store.execution_record("run").await.unwrap().is_none());
    assert!(matches!(
        store.execution_job("run").await.unwrap().unwrap().status,
        JobStatus::Queued
    ));
}

#[tokio::test]
async fn losing_initial_job_ack_preserves_failed_job_and_input_once() {
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    let compiled = compiled(&registry);
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .execute_program(
            &compiled,
            RunInput::new("old"),
            RunContext::new("thread", "original"),
        )
        .await
        .unwrap();
    supervisor
        .submit_program(job_submission(
            &compiled,
            "thread",
            "queued",
            "new input once",
        ))
        .await
        .unwrap();
    let fault = rusqlite::Connection::open(store.path().unwrap()).unwrap();
    fault.execute_batch("CREATE TRIGGER fail_job_ack BEFORE UPDATE OF status ON agent_runtime_jobs WHEN NEW.status='running' BEGIN SELECT RAISE(ABORT,'lost initial ack'); END;").unwrap();
    assert!(
        supervisor
            .execute_submitted(&registry, "queued")
            .await
            .is_err()
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(matches!(
        store.execution_job("queued").await.unwrap().unwrap().status,
        JobStatus::Queued | JobStatus::Failed
    ));
    fault.execute_batch("DROP TRIGGER fail_job_ack;").unwrap();
    let Some(RunOutcome::Completed { state, .. }) = supervisor
        .execute_submitted(&registry, "queued")
        .await
        .unwrap()
    else {
        panic!("not completed")
    };
    assert_eq!(
        state
            .messages
            .iter()
            .filter(|m| matches!(m,Message::User {content} if content=="new input once"))
            .count(),
        1
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn unfinished_model_cannot_lose_thread_ownership_to_a_new_run() {
    struct Failure(AtomicUsize);
    #[async_trait::async_trait]
    impl Model for Failure {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(model::ModelFailure {
                    category: "auth".into(),
                    message: "401".into(),
                    status: Some(401),
                    retryable: false,
                    retry_after_ms: None,
                    code: None,
                    details: Value::Null,
                }
                .into());
            }
            Ok(ModelResponse {
                output: "recovered".into(),
                ..Default::default()
            })
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let registry = registry(&store, Arc::new(Failure(AtomicUsize::new(0))), "1", None);
    let compiled = compiled(&registry);
    let supervisor = RunSupervisor::new(store.clone());
    assert!(
        supervisor
            .execute_program(
                &compiled,
                RunInput::new("query"),
                RunContext::new("thread", "failed")
            )
            .await
            .is_err()
    );
    assert!(
        supervisor
            .execute_program(
                &compiled,
                RunInput::new("must not steal"),
                RunContext::new("thread", "new")
            )
            .await
            .is_err()
    );
    assert!(store.execution_record("new").await.unwrap().is_none());
    let ticket = compiled
        .agent
        .clone()
        .with_checkpointer(Arc::new(store))
        .model_retry_ticket("thread", "failed")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        supervisor
            .execute_program(
                &compiled,
                RunInput::retry_model(nofy_agent_runtime::governance::ModelRetryCommand {
                    command_id: "retry".into(),
                    ticket
                }),
                RunContext::new("thread", "failed")
            )
            .await
            .unwrap(),
        RunOutcome::Completed { .. }
    ));
}

#[tokio::test]
async fn cancel_interrupts_pre_input_catalog_loading_and_closes_only_that_job() {
    struct WaitingCatalog {
        started: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl ToolSource for WaitingCatalog {
        async fn snapshot(&self, context: &RunContext) -> Result<ToolSnapshot, Error> {
            if context.run_id == "blocked" {
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(ToolSnapshot {
                revision: "catalog@1".into(),
                catalog: ToolCatalog::new(),
            })
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let mut registry = registry(&store, model, "1", None);
    let started = Arc::new(Notify::new());
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "host.catalog",
            "1",
            ModuleInstance::ToolSource(Arc::new(WaitingCatalog {
                started: started.clone(),
            })),
        )))
        .unwrap();
    registry
        .define(ModuleDefinition {
            reference: ModuleRef::new("catalog", "1"),
            factory: "host.catalog".into(),
            config: json!({}),
            dependencies: BTreeMap::new(),
        })
        .unwrap();
    let compiled = CompiledProgram::for_agent(
        &compile_agent(serde_json::from_value(json!({"name":"queued","model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"},"tool_sources":[{"id":"catalog","version":"1"}]})).unwrap(), &registry).unwrap(),
    )
    .unwrap();
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_program(job_submission(
            &compiled,
            "thread",
            "blocked",
            "cancel before initial input",
        ))
        .await
        .unwrap();
    supervisor
        .submit_program(job_submission(&compiled, "thread", "following", "next job"))
        .await
        .unwrap();
    let registry = Arc::new(registry);
    let worker = {
        let registry = registry.clone();
        let store = store.clone();
        tokio::spawn(async move {
            RunSupervisor::new(store)
                .execute_submitted(&registry, "blocked")
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    store
        .cancel(
            &InputAddress::for_run("queued", &RunContext::new("thread", "blocked")),
            "cancel-initializing",
        )
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(RunOutcome::Cancelled { .. })
    ));
    assert!(seen.lock().unwrap().is_empty());
    assert!(matches!(
        store
            .execution_job("blocked")
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Cancelled
    ));
    assert!(matches!(
        supervisor
            .run_next(&registry, "queued", "thread")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn failed_initial_input_can_be_cancelled_without_running_the_model() {
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    let compiled = compiled(&registry);
    let supervisor = RunSupervisor::new(store.clone());
    let mut input = message("unsupported image");
    input.attachments.push(InputPart::Image {
        url: "https://example.invalid/image.png".into(),
    });
    supervisor
        .submit_program(
            ProgramSubmission::for_program(&compiled, "thread", "bad-input", Some(input)).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        supervisor
            .execute_submitted(&registry, "bad-input")
            .await
            .is_err()
    );
    assert!(seen.lock().unwrap().is_empty());
    store
        .cancel(
            &InputAddress::for_run("queued", &RunContext::new("thread", "bad-input")),
            "cancel-failed-initialization",
        )
        .await
        .unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "bad-input")
            .await
            .unwrap(),
        Some(RunOutcome::Cancelled { .. })
    ));
    assert!(matches!(
        store
            .execution_job("bad-input")
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Cancelled
    ));
    supervisor
        .submit_program(job_submission(&compiled, "thread", "next", "valid"))
        .await
        .unwrap();
    assert!(matches!(
        supervisor
            .run_next(&registry, "queued", "thread")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancellation_of_unapplied_job_is_not_blocked_by_its_expired_budget() {
    struct WaitingPrompt;
    #[async_trait::async_trait]
    impl Prompt for WaitingPrompt {
        async fn render(&self, _: &RunContext, _: &[String]) -> Result<String, Error> {
            std::future::pending().await
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let mut registry = registry(&store, model, "1", Some(Arc::new(WaitingPrompt)));
    registry
        .define(ModuleDefinition {
            reference: ModuleRef::new("deadline", "1"),
            factory: "governance.budget".into(),
            config: json!({"limits":{"max_duration_ms":1}}),
            dependencies: BTreeMap::from([("budget".into(), ModuleRef::new("ledger", "1"))]),
        })
        .unwrap();
    registry.require_governance(ModuleRef::new("deadline", "1"));
    let compiled = compiled(&registry);
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_program(job_submission(
            &compiled,
            "thread",
            "expired",
            "not applied",
        ))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            supervisor.execute_submitted(&registry, "expired")
        )
        .await
        .unwrap()
        .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    store
        .cancel(
            &InputAddress::for_run("queued", &RunContext::new("thread", "expired")),
            "cancel-expired-initialization",
        )
        .await
        .unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "expired")
            .await
            .unwrap(),
        Some(RunOutcome::Cancelled { .. })
    ));
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn paused_preceding_run_cannot_be_skipped_even_without_an_unpaired_tool() {
    use nofy_agent_runtime::hooks::*;
    struct StopGate;
    #[async_trait::async_trait]
    impl HookHandler for StopGate {
        async fn handle(&self, _: &HookEvent, _: &RunContext) -> Result<HookDecision, Error> {
            Ok(HookDecision::Pause {
                reason: json!({"human":true}),
            })
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let mut registry = registry(&store, model, "1", None);
    let hook = Arc::new(
        HookRegistration::new(
            "human@1".into(),
            EventCatalog::runtime().get("before_stop").unwrap().clone(),
            HookRule {
                event: "before_stop".into(),
                priority: 0,
                timeout_ms: 1000,
                failure: FailurePolicy::Closed,
                matches: None,
            },
            Arc::new(StopGate),
        )
        .unwrap(),
    );
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "host.hook",
            "1",
            ModuleInstance::Hook(hook),
        )))
        .unwrap();
    registry
        .define(ModuleDefinition {
            reference: ModuleRef::new("hook", "1"),
            factory: "host.hook".into(),
            config: json!({}),
            dependencies: BTreeMap::new(),
        })
        .unwrap();
    let compiled = CompiledProgram::for_agent(
        &compile_agent(serde_json::from_value(json!({"name":"queued","model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"},"hooks":[{"id":"hook","version":"1"}]})).unwrap(), &registry).unwrap(),
    )
    .unwrap();
    let supervisor = RunSupervisor::new(store.clone());
    let RunOutcome::Paused { state, .. } = supervisor
        .execute_program(
            &compiled,
            RunInput::new("original"),
            RunContext::new("thread", "original"),
        )
        .await
        .unwrap()
    else {
        panic!("not paused")
    };
    assert!(state.pending_tools.is_empty() && state.in_flight.is_none());
    assert!(state.complete && !state.hook_progress.stop_done);
    assert!(state.has_pending_work());
    supervisor
        .submit_program(job_submission(
            &compiled,
            "thread",
            "next",
            "cannot skip human gate",
        ))
        .await
        .unwrap();
    assert!(
        supervisor
            .execute_submitted(&registry, "next")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(store.execution_record("next").await.unwrap().is_none());
    assert!(matches!(
        store.execution_job("next").await.unwrap().unwrap().status,
        JobStatus::Queued
    ));
}

struct ManualClock(AtomicU64);
impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}
#[tokio::test]
async fn job_process_worker() {
    let Ok(directory) = std::env::var("NOFY_JOB_WORKER") else {
        return;
    };
    let phase = std::env::var("NOFY_JOB_PHASE").unwrap();
    let directory = Path::new(&directory);
    struct DiskModel(std::path::PathBuf);
    #[async_trait::async_trait]
    impl Model for DiskModel {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            use std::io::Write;
            writeln!(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.0)
                    .unwrap(),
                "call"
            )
            .unwrap();
            Ok(ModelResponse {
                output: "done".into(),
                ..Default::default()
            })
        }
    }
    struct ExitPrompt(bool);
    #[async_trait::async_trait]
    impl Prompt for ExitPrompt {
        async fn render(&self, _: &RunContext, _: &[String]) -> Result<String, Error> {
            if self.0 {
                std::process::exit(93)
            }
            Ok("system".into())
        }
    }
    let store = SqliteStore::open_with_clock(
        &directory.join("runtime.db"),
        Arc::new(ManualClock(AtomicU64::new(if phase == "crash" {
            1000
        } else {
            2000
        }))),
    )
    .unwrap();
    let registry = registry(
        &store,
        Arc::new(DiskModel(directory.join("models.log"))),
        "1",
        Some(Arc::new(ExitPrompt(phase == "crash"))),
    );
    let compiled = compiled(&registry);
    let supervisor = RunSupervisor::new(store.clone())
        .with_lease_ttl(Duration::from_millis(100))
        .unwrap();
    if phase == "crash" {
        supervisor
            .submit_program(job_submission(
                &compiled,
                "thread",
                "job",
                "one initial input",
            ))
            .await
            .unwrap();
    }
    let Some(RunOutcome::Completed { state, .. }) = supervisor
        .execute_submitted(&registry, "job")
        .await
        .unwrap()
    else {
        panic!("not completed")
    };
    assert_eq!(
        state
            .messages
            .iter()
            .filter(|m| matches!(m,Message::User {content} if content=="one initial input"))
            .count(),
        1
    );
}
#[test]
fn restart_between_run_record_and_initial_checkpoint_never_duplicates_user_input() {
    let temp = tempfile::tempdir().unwrap();
    for (phase, code) in [("crash", 93), ("recover", 0)] {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "job_process_worker", "--nocapture"])
            .env("NOFY_JOB_WORKER", temp.path())
            .env("NOFY_JOB_PHASE", phase)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(code),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert_eq!(
        std::fs::read_to_string(temp.path().join("models.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_loss_cancels_and_waits_for_bounded_async_cleanup_before_returning_error() {
    use nofy_tool::protocol::ToolId;
    use nofy_tool::runtime::{ToolCallContext, ToolDispatch, ToolStream, TypedToolOutput};
    use nofy_tool::types::ToolDefinition;

    struct ParentSpawner {
        parent_waiting: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl Model for ParentSpawner {
        async fn complete(
            &self,
            request: ModelRequest,
            _: &RunContext,
        ) -> Result<ModelResponse, Error> {
            if !request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool { .. }))
            {
                return Ok(ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "spawn-bg".into(),
                        name: "agent_tasks".into(),
                        arguments: json!({
                            "action": "spawn",
                            "task_id": "bg-worker",
                            "tool": "bg_driver",
                            "arguments": {}
                        }),
                    }],
                    ..Default::default()
                });
            }
            self.parent_waiting.notify_one();
            std::future::pending().await
        }
    }
    struct BgCleanupDispatch {
        child_started: Arc<Notify>,
        cleanup_finished: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl ToolDispatch for BgCleanupDispatch {
        fn is_resumable(&self) -> bool {
            true
        }
        fn recovery_identity(&self) -> Option<String> {
            Some("test.bg_cleanup/v1".into())
        }
        async fn call(
            &self,
            id: ToolId,
            _: Value,
            _: ToolCallContext,
        ) -> ToolStream<TypedToolOutput> {
            struct BlockingCleanupGuard(Arc<AtomicBool>);
            impl Drop for BlockingCleanupGuard {
                fn drop(&mut self) {
                    // Simulate cleanup work awaited by tasks::Owner::shutdown().
                    std::thread::sleep(Duration::from_millis(80));
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _guard = BlockingCleanupGuard(self.cleanup_finished.clone());
            self.child_started.notify_one();
            std::future::pending::<()>().await;
            nofy_tool::runtime::terminal_only(Ok(TypedToolOutput::from_value(id, json!({}))))
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock(AtomicU64::new(1000)));
    let store =
        SqliteStore::open_with_clock(&temp.path().join("runtime.db"), clock.clone()).unwrap();
    let parent_waiting = Arc::new(Notify::new());
    let child_started = Arc::new(Notify::new());
    let cleanup_finished = Arc::new(AtomicBool::new(false));

    let mut reg = ModuleRegistry::default();
    reg.register_factory(Arc::new(InstanceFactory::new(
        "host.parent_model",
        "1",
        ModuleInstance::Model(Arc::new(ParentSpawner {
            parent_waiting: parent_waiting.clone(),
        })),
    )))
    .unwrap();
    reg.register_factory(Arc::new(InstanceFactory::new(
        "host.prompt",
        "1",
        ModuleInstance::Prompt(Arc::new(StaticPrompt("system".into()))),
    )))
    .unwrap();
    for (id, factory, config) in [
        ("parent_model", "host.parent_model", json!({})),
        ("prompt", "host.prompt", json!({})),
    ] {
        reg.define(ModuleDefinition {
            reference: ModuleRef::new(id, "1"),
            factory: factory.into(),
            config,
            dependencies: BTreeMap::new(),
        })
        .unwrap();
    }
    let mut drivers = ToolCatalog::new();
    drivers
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "bg_driver",
                Some("Background cleanup test driver"),
                json!({"type": "object"}),
            ),
            dispatch: Arc::new(BgCleanupDispatch {
                child_started: child_started.clone(),
                cleanup_finished: cleanup_finished.clone(),
            }),
        })
        .unwrap();
    struct TestDriverBinding(nofy_agent_runtime::tasks::Drivers);
    impl nofy_agent_runtime::context::ContextBinding for TestDriverBinding {
        fn bind(&self, context: &mut RunContext) -> Result<(), Error> {
            context.capabilities.insert(self.0.clone());
            Ok(())
        }
    }
    struct TestScopeTool;
    #[async_trait::async_trait]
    impl nofy_tool::runtime::ToolDispatch for TestScopeTool {
        fn is_resumable(&self) -> bool {
            true
        }
        fn recovery_identity(&self) -> Option<String> {
            Some("test-scope-tool/v1".into())
        }
        async fn call(
            &self,
            id: nofy_tool::protocol::ToolId,
            args: Value,
            ctx: nofy_tool::runtime::ToolCallContext,
        ) -> nofy_tool::runtime::ToolStream<nofy_tool::runtime::TypedToolOutput> {
            let res = async {
                let scope = ctx
                    .get::<nofy_agent_runtime::tasks::Scope>()
                    .ok_or_else(|| Error::Composition("task scope unavailable".into()))?;
                match args.get("action").and_then(Value::as_str).unwrap_or("") {
                    "spawn" => {
                        scope
                            .spawn(
                                args["task_id"].as_str().unwrap(),
                                args["tool"].as_str().unwrap(),
                                args["arguments"].clone(),
                                &ctx,
                            )
                            .await
                    }
                    "cancel" => scope.cancel(args["task_id"].as_str().unwrap()).await,
                    _ => scope.read(None, 0).await,
                }
            }
            .await;
            nofy_tool::runtime::terminal_only(
                res.map(|v| nofy_tool::runtime::TypedToolOutput::from_value(id, v))
                    .map_err(|e| {
                        nofy_tool::runtime::ToolError::custom("test_tasks", e.to_string())
                    }),
            )
        }
    }
    let mut tasks_pack = ToolCatalog::new();
    tasks_pack
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "agent_tasks",
                Some("test scope tool"),
                json!({"type": "object"}),
            ),
            dispatch: Arc::new(TestScopeTool),
        })
        .unwrap();
    for (id, instance) in [
        ("tasks", ModuleInstance::ToolPack(tasks_pack)),
        (
            "binding",
            ModuleInstance::Binding(Arc::new(TestDriverBinding(
                nofy_agent_runtime::tasks::Drivers(drivers),
            ))),
        ),
    ] {
        reg.register_factory(Arc::new(InstanceFactory::new(id, "1", instance)))
            .unwrap();
        reg.define(ModuleDefinition {
            reference: ModuleRef::new(id, "1"),
            factory: id.into(),
            config: json!({}),
            dependencies: BTreeMap::new(),
        })
        .unwrap();
    }
    let compiled = CompiledProgram::for_agent(
        &compile_agent(
            serde_json::from_value(json!({
                "name": "parent",
                "model": {"id": "parent_model", "version": "1"},
                "prompt": {"id": "prompt", "version": "1"},
                "tool_packs": [{"id": "tasks", "version": "1"}],
                "bindings": [{"id": "binding", "version": "1"}]
            }))
            .unwrap(),
            &reg,
        )
        .unwrap(),
    )
    .unwrap();

    let supervisor = RunSupervisor::new(store.clone())
        .with_lease_ttl(Duration::from_millis(90))
        .unwrap();
    let worker = tokio::spawn(async move {
        supervisor
            .execute_program(
                &compiled,
                RunInput::new("hold-until-lease-lost"),
                RunContext::new("thread", "lease-drain"),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(child_started.notified(), parent_waiting.notified());
    })
    .await
    .unwrap();

    // Advance the manual clock past the lease TTL so the next renewal sees true lease loss.
    clock.0.store(5000, Ordering::SeqCst);

    let outcome = tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, Err(Error::Checkpoint(ref msg)) if msg.contains("lease fence lost or expired")),
        "expected lease loss error, got {outcome:?}"
    );
    assert!(
        cleanup_finished.load(Ordering::SeqCst),
        "supervisor must wait for tasks::Owner::shutdown() cleanup before returning lease loss error"
    );
    // Run receipt must remain unfinalized ('running'), never misclassified as user-cancelled.
    assert_eq!(
        store
            .execution_record("lease-drain")
            .await
            .unwrap()
            .unwrap()
            .status,
        "running"
    );
}

#[tokio::test]
async fn managed_action_renews_lease_continuously_without_expiring_across_ttl() {
    struct SlowResumeModel {
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        release: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl Model for SlowResumeModel {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Err(model::ModelFailure {
                    category: "transient".into(),
                    message: "fail-once".into(),
                    status: Some(503),
                    retryable: false,
                    retry_after_ms: None,
                    code: None,
                    details: Value::Null,
                }
                .into());
            }
            self.started.notify_one();
            self.release.notified().await;
            Ok(ModelResponse {
                output: "renewed-ok".into(),
                ..Default::default()
            })
        }
    }

    use nofy_agent_runtime::system::*;
    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock(AtomicU64::new(1000)));
    let store =
        SqliteStore::open_with_clock(&temp.path().join("runtime.db"), clock.clone()).unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let mut reg = ModuleRegistry::default();
    reg.register_factory(Arc::new(InstanceFactory::new(
        "host.model",
        "1",
        ModuleInstance::Model(Arc::new(SlowResumeModel {
            calls,
            started: started.clone(),
            release: release.clone(),
        })),
    )))
    .unwrap();
    reg.register_factory(Arc::new(InstanceFactory::new(
        "host.prompt",
        "1",
        ModuleInstance::Prompt(Arc::new(StaticPrompt("system".into()))),
    )))
    .unwrap();
    reg.register_factory(Arc::new(
        BudgetResourceFactory::new(
            Arc::new(store.clone()),
            "host@1",
            BudgetLimits {
                max_model_calls: Some(10),
                ..Default::default()
            },
            1,
        )
        .unwrap(),
    ))
    .unwrap();
    reg.register_factory(Arc::new(ConnectedBudgetFactory))
        .unwrap();
    let doc: SystemDocument = serde_json::from_value(json!({
        "schema_version": 1,
        "name": "renew-sys",
        "modules": [
            {"reference": {"id": "model", "version": "1"}, "factory": "host.model", "config": {}},
            {"reference": {"id": "prompt", "version": "1"}, "factory": "host.prompt", "config": {}},
            {"reference": {"id": "ledger", "version": "1"}, "factory": "resource.budget", "config": {}},
            {"reference": {"id": "budget", "version": "1"}, "factory": "governance.budget", "config": {}, "dependencies": {"budget": {"id": "ledger", "version": "1"}}}
        ],
        "programs": {
            "chat": {
                "kind": "agent",
                "definition": {
                    "name": "renew-agent",
                    "model": {"id": "model", "version": "1"},
                    "prompt": {"id": "prompt", "version": "1"},
                    "governance": [{"id": "budget", "version": "1"}]
                }
            }
        }
    }))
    .unwrap();
    let system = compile_system(doc, &reg).unwrap();
    let supervisor = RunSupervisor::new(store.clone())
        .with_lease_ttl(Duration::from_millis(120))
        .unwrap();
    supervisor
        .submit_managed(
            ManagedRunRequest {
                approval_mode: None,
                run_id: "renew-run".into(),
                thread_id: "thread".into(),
                system: "renew-sys".into(),
                release: system.bundle.digest.clone(),
                program: "chat".into(),
                input: Some(message("hello")),
                parameters: None,
            },
            &system,
        )
        .await
        .unwrap();
    assert!(
        supervisor
            .execute_submitted(&reg, "renew-run")
            .await
            .is_err()
    );

    let ticket = supervisor
        .root_model_retry_ticket("renew-run")
        .await
        .unwrap()
        .unwrap();
    store
        .enqueue_managed_action(ManagedAction {
            command_id: "retry-renew".into(),
            run_id: "renew-run".into(),
            command: ManagedCommand::Control {
                control: nofy_agent_runtime::supervisor::RunControlCommand::RetryModel(
                    nofy_agent_runtime::governance::ModelRetryCommand {
                        command_id: "retry-renew".into(),
                        ticket,
                    },
                ),
            },
        })
        .await
        .unwrap();

    let worker = {
        let store = store.clone();
        let reg = reg.clone();
        tokio::spawn(async move {
            RunSupervisor::new(store)
                .with_lease_ttl(Duration::from_millis(120))
                .unwrap()
                .execute_managed_action(&reg, "retry-renew")
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    // Advance clock well past the original 120ms TTL in small increments; continuous
    // renewal keeps the lease alive across the entire managed action lifecycle.
    for _ in 0..8 {
        clock.0.fetch_add(30, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(45)).await;
    }
    release.notify_one();

    let receipt = tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(receipt.finished && receipt.error.is_none(), "{receipt:?}");
    assert!(matches!(
        receipt.outcome,
        Some(RunOutcome::Completed { ref output, .. }) if output == "renewed-ok"
    ));
}

#[tokio::test]
async fn work_command_and_work_owner_capacities_prune_terminal_history_without_touching_active() {
    use nofy_agent_runtime::supervisor::{WorkAction, WorkCommand};

    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("work-gc.sqlite")).unwrap();
    let physical = store.path().unwrap();
    let (model, _, _) = echo(None);
    let reg = registry(&store, model, "1", None);
    let document: nofy_agent_runtime::system::SystemDocument = serde_json::from_value(json!({
        "schema_version": 1,
        "name": "work-gc-sys",
        "modules": [
            {"reference": {"id": "model", "version": "1"}, "factory": "host.model", "config": {}},
            {"reference": {"id": "prompt", "version": "1"}, "factory": "host.prompt", "config": {}},
            {"reference": {"id": "ledger", "version": "1"}, "factory": "resource.budget", "config": {}},
            {"reference": {"id": "budget", "version": "1"}, "factory": "governance.budget", "config": {}, "dependencies": {"budget": {"id": "ledger", "version": "1"}}}
        ],
        "programs": {
            "worker": {
                "kind": "agent",
                "definition": {
                    "name": "worker-agent",
                    "model": {"id": "model", "version": "1"},
                    "prompt": {"id": "prompt", "version": "1"}
                }
            }
        }
    }))
    .unwrap();
    let system = nofy_agent_runtime::system::compile_system(document, &reg).unwrap();
    let supervisor = RunSupervisor::new(store.clone());

    // Submit a queued managed run for work_commands testing.
    supervisor
        .submit_managed(
            ManagedRunRequest {
                approval_mode: None,
                run_id: "cmd-target".into(),
                thread_id: "cmd-thread".into(),
                system: "work-gc-sys".into(),
                release: system.bundle.digest.clone(),
                program: "worker".into(),
                input: Some(message("hello")),
                parameters: None,
            },
            &system,
        )
        .await
        .unwrap();

    // Seed 1,024 pending work commands (backed by unsettled managed actions) -> must reject.
    {
        let raw = rusqlite::Connection::open(&physical).unwrap();
        raw.busy_timeout(Duration::from_secs(5)).unwrap();
        let tx = raw.unchecked_transaction().unwrap();
        {
            let mut act_stmt = tx
                .prepare(
                    "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, digest, payload, result)
                     VALUES('', ?1, 'cmd-target', 'resume', 'd', '{}', NULL)",
                )
                .unwrap();
            let mut cmd_stmt = tx
                .prepare(
                    "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, digest, payload, result)
                     VALUES('work:scope-a', ?1, 'cmd-target', 'work_receipt', 'd', '{}', ?2)",
                )
                .unwrap();
            for i in 0..1_024u64 {
                let act_id = format!("work-act-{i:04}");
                let cmd_id = format!("work-cmd-{i:04}");
                let receipt = json!({
                    "work_id": "cmd-target",
                    "run_id": "cmd-target",
                    "command_id": &cmd_id,
                    "phase": "accepted",
                    "cancellation_cursor": null,
                    "action_id": &act_id
                })
                .to_string();
                act_stmt.execute([&act_id]).unwrap();
                cmd_stmt
                    .execute(rusqlite::params![&cmd_id, &receipt])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    let revision = store
        .work_list("cmd-target", None, 16)
        .await
        .unwrap()
        .unwrap()
        .root
        .revision;
    let err = store
        .control_work(
            "scope-a",
            "cmd-target",
            WorkCommand {
                work_id: "cmd-target".into(),
                command_id: "blocked-cmd".into(),
                expected_revision: revision,
                action: WorkAction::Cancel,
            },
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("work command capacity exceeded"),
        "expected capacity error when all work commands are pending, got: {err}"
    );

    // Keep oldest 5 actions pending and settle actions 5..205 -> control_work must prune completed batch and succeed.
    {
        let raw = rusqlite::Connection::open(&physical).unwrap();
        raw.busy_timeout(Duration::from_secs(5)).unwrap();
        raw.execute(
            "UPDATE agent_runtime_commands
             SET result = '{\"outcome\":null,\"error\":null}'
             WHERE scope = '' AND command_id >= 'work-act-0005' AND command_id < 'work-act-0205'",
            [],
        )
        .unwrap();
    }

    let revision = store
        .work_list("cmd-target", None, 16)
        .await
        .unwrap()
        .unwrap()
        .root
        .revision;
    let receipt = store
        .control_work(
            "scope-a",
            "cmd-target",
            WorkCommand {
                work_id: "cmd-target".into(),
                command_id: "admitted-cmd".into(),
                expected_revision: revision,
                action: WorkAction::Cancel,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(receipt["phase"], "settled");

    {
        let raw = rusqlite::Connection::open(&physical).unwrap();
        raw.busy_timeout(Duration::from_secs(5)).unwrap();
        let pending_zero_kept: bool = raw
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runtime_commands WHERE scope='work:scope-a' AND kind='work_receipt' AND command_id='work-cmd-0000')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            pending_zero_kept,
            "oldest pending work command must be preserved"
        );
        let completed_five_pruned: bool = raw
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runtime_commands WHERE scope='work:scope-a' AND kind='work_receipt' AND command_id='work-cmd-0005')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !completed_five_pruned,
            "oldest completed work command must be pruned"
        );
    }

    // Now test background ChildWork per-session pruning (capacity 64) + active limit 4.
    supervisor
        .submit_managed(
            ManagedRunRequest {
                approval_mode: None,
                run_id: "origin-run".into(),
                thread_id: "origin-thread".into(),
                system: "work-gc-sys".into(),
                release: system.bundle.digest.clone(),
                program: "worker".into(),
                input: Some(message("origin")),
                parameters: None,
            },
            &system,
        )
        .await
        .unwrap();
    supervisor
        .execute_submitted(&reg, "origin-run")
        .await
        .unwrap();
    supervisor
        .create_session(SessionRequest {
            id: "sess-gc".into(),
            root_run_id: "origin-run".into(),
        })
        .await
        .unwrap();

    // Seed 64 settled (closed) background work owners for sess-gc.
    {
        let raw = rusqlite::Connection::open(&physical).unwrap();
        raw.busy_timeout(Duration::from_secs(5)).unwrap();
        let tx = raw.unchecked_transaction().unwrap();
        {
            let mut job_stmt = tx
                .prepare(
                    "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status)
                     VALUES(?1, ?2, 'd', '{}', 'closed')",
                )
                .unwrap();
            let mut owner_stmt = tx
                .prepare(
                    "INSERT INTO agent_runtime_children(key, root_id, mode, work_id, run_id, session_id, origin_run_id, command_id, request_digest, kind, payload)
                     VALUES(?1, ?2, 'background', ?3, ?2, 'sess-gc', 'origin-run', ?4, 'd', 'agent', '{}')",
                )
                .unwrap();
            for i in 0..64u64 {
                let work_id = format!("work-old-{i:03}");
                let bg_key = format!("bg:{work_id}");
                let run_id = format!("work-run-old-{i:03}");
                let cmd_id = format!("bg-cmd-{i:03}");
                job_stmt
                    .execute(rusqlite::params![&run_id, &run_id])
                    .unwrap();
                owner_stmt
                    .execute(rusqlite::params![&bg_key, &run_id, &work_id, &cmd_id])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    // Starting background work #65 must prune oldest 16 terminal work owners and succeed.
    let admitted = supervisor
        .start_work(
            "sess-gc",
            "origin-run",
            "bg-fresh-1",
            ManagedRunRequest {
                approval_mode: None,
                run_id: "ignored".into(),
                thread_id: "ignored".into(),
                system: "work-gc-sys".into(),
                release: system.bundle.digest.clone(),
                program: "worker".into(),
                input: Some(message("bg-1")),
                parameters: None,
            },
            &system,
            None,
        )
        .await
        .unwrap();
    assert_eq!(admitted.session_id, "sess-gc");

    {
        let raw = rusqlite::Connection::open(&physical).unwrap();
        raw.busy_timeout(Duration::from_secs(5)).unwrap();
        let count: u64 = raw
            .query_row(
                "SELECT COUNT(*) FROM agent_runtime_children WHERE mode='background' AND session_id='sess-gc'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 64 - 16 + 1);
        let oldest_exists: bool = raw
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runtime_children WHERE mode='background' AND work_id='work-old-000')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!oldest_exists, "oldest terminal work owner must be pruned");
    }

    // More than four unsettled background runs are allowed into the queue;
    // the worker scheduler, not a fixed business quota, limits execution.
    for i in 2..=4u64 {
        supervisor
            .start_work(
                "sess-gc",
                "origin-run",
                &format!("bg-fresh-{i}"),
                ManagedRunRequest {
                    approval_mode: None,
                    run_id: "ignored".into(),
                    thread_id: "ignored".into(),
                    system: "work-gc-sys".into(),
                    release: system.bundle.digest.clone(),
                    program: "worker".into(),
                    input: Some(message("bg")),
                    parameters: None,
                },
                &system,
                None,
            )
            .await
            .unwrap();
    }
    let fifth = supervisor
        .start_work(
            "sess-gc",
            "origin-run",
            "bg-fresh-5",
            ManagedRunRequest {
                approval_mode: None,
                run_id: "ignored".into(),
                thread_id: "ignored".into(),
                system: "work-gc-sys".into(),
                release: system.bundle.digest.clone(),
                program: "worker".into(),
                input: Some(message("bg-5")),
                parameters: None,
            },
            &system,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .execution_job(&fifth.run_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Queued
    );

    // The history-retention target must not purge any live owner or reject
    // a new independently queued descendant merely because 64 are retained.
    supervisor
        .submit_managed(
            ManagedRunRequest {
                approval_mode: None,
                run_id: "origin-full".into(),
                thread_id: "origin-full-thread".into(),
                system: "work-gc-sys".into(),
                release: system.bundle.digest.clone(),
                program: "worker".into(),
                input: Some(message("origin-full")),
                parameters: None,
            },
            &system,
        )
        .await
        .unwrap();
    supervisor
        .execute_submitted(&reg, "origin-full")
        .await
        .unwrap();
    supervisor
        .create_session(SessionRequest {
            id: "sess-all-active".into(),
            root_run_id: "origin-full".into(),
        })
        .await
        .unwrap();
    {
        let raw = rusqlite::Connection::open(&physical).unwrap();
        raw.busy_timeout(Duration::from_secs(5)).unwrap();
        let tx = raw.unchecked_transaction().unwrap();
        {
            let mut job_stmt = tx
                .prepare(
                    "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status)
                     VALUES(?1, ?2, 'd', '{}', 'queued')",
                )
                .unwrap();
            let mut owner_stmt = tx
                .prepare(
                    "INSERT INTO agent_runtime_children(key, root_id, mode, work_id, run_id, session_id, origin_run_id, command_id, request_digest, kind, payload)
                     VALUES(?1, ?2, 'background', ?3, ?2, 'sess-all-active', 'origin-full', ?4, 'd', 'agent', '{}')",
                )
                .unwrap();
            for i in 0..64u64 {
                let work_id = format!("work-active-{i:03}");
                let bg_key = format!("bg:{work_id}");
                let run_id = format!("work-run-active-{i:03}");
                let cmd_id = format!("bg-active-{i:03}");
                job_stmt
                    .execute(rusqlite::params![&run_id, &run_id])
                    .unwrap();
                owner_stmt
                    .execute(rusqlite::params![&bg_key, &run_id, &work_id, &cmd_id])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let sixty_fifth = supervisor
        .start_work(
            "sess-all-active",
            "origin-full",
            "bg-active-65",
            ManagedRunRequest {
                approval_mode: None,
                run_id: "ignored".into(),
                thread_id: "ignored".into(),
                system: "work-gc-sys".into(),
                release: system.bundle.digest.clone(),
                program: "worker".into(),
                input: Some(message("bg-65")),
                parameters: None,
            },
            &system,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .execution_job(&sixty_fifth.run_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Queued
    );
    let raw = rusqlite::Connection::open(&physical).unwrap();
    let count:u64=raw.query_row("SELECT COUNT(*) FROM agent_runtime_children WHERE mode='background' AND session_id='sess-all-active'",[],|r|r.get(0)).unwrap();
    assert_eq!(
        count, 65,
        "no unsettled owner is pruned to meet a history target"
    );
}

#[tokio::test]
async fn typed_job_claim_rejects_wrong_thread_and_digest_before_dispatch() {
    use nofy_agent_runtime::runtime_contract::{JobLifecycle, SavedJobSubmission};
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    let compiled = compiled(&registry);
    let submission = job_submission(&compiled, "thread", "job", "original input");
    let saved = SavedJobSubmission {
        submission: submission.clone(),
    };
    let supervisor = RunSupervisor::new(store.clone());
    let record = supervisor.submit_program(submission.clone()).await.unwrap();
    assert_eq!(record.digest, saved.digest().unwrap());
    let wrong = store
        .acquire("other-thread", "wrong", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(
        store
            .claim_queued_job(&wrong, "job", &record.digest, true)
            .await
            .is_err()
    );
    assert!(store.load_fenced_job(&wrong, "job").await.is_err());
    assert!(
        store
            .acknowledge_initial_job_input(&wrong, &saved)
            .await
            .is_err()
    );
    store.release(&wrong).await.unwrap();
    let lease = store
        .acquire(submission.thread_key(), "worker", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(
        store
            .claim_queued_job(&lease, "job", "wrong-digest", true)
            .await
            .is_err()
    );
    assert!(
        store
            .acknowledge_initial_job_input(&lease, &saved)
            .await
            .is_err()
    );
    let claim = store
        .claim_queued_job(&lease, "job", &record.digest, true)
        .await
        .unwrap()
        .unwrap();
    assert!(!claim.initialized);
    assert_eq!(claim.saved.proof().unwrap(), saved.proof().unwrap());
    assert_eq!(
        store.execution_job("job").await.unwrap().unwrap().status,
        JobStatus::Queued
    );
    assert!(store.execution_record("job").await.unwrap().is_none());
    assert!(seen.lock().unwrap().is_empty());
    store.release(&lease).await.unwrap();
    supervisor
        .execute_submitted(&registry, "job")
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(
        store.execution_job("job").await.unwrap().unwrap().status,
        JobStatus::Closed
    );
}

#[tokio::test]
async fn audit_authority_closed_finish_replay_preserves_receipt() {
    use nofy_agent_runtime::runtime_contract::RunLifecycle;
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    let submission = job_submission(&compiled(&registry), "thread", "job", "accepted");
    let key = submission.thread_key();
    let supervisor = RunSupervisor::new(store.clone());
    supervisor.submit_program(submission).await.unwrap();
    supervisor
        .execute_submitted(&registry, "job")
        .await
        .unwrap();
    let original = store.execution_record("job").await.unwrap().unwrap();
    let lease = store
        .acquire(&key, "replay", Duration::from_secs(10))
        .await
        .unwrap();
    RunLifecycle::finish_execution(&store, &lease, original.clone())
        .await
        .unwrap();
    assert_eq!(
        store.execution_job("job").await.unwrap().unwrap().status,
        JobStatus::Closed
    );
    assert_eq!(
        json!(store.execution_record("job").await.unwrap().unwrap()),
        json!(original)
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn audit_authority_forged_finish_and_superseded_root_are_rejected() {
    use nofy_agent_runtime::runtime_contract::RunLifecycle;
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    let compiled = compiled(&registry);
    let submission = job_submission(&compiled, "thread", "job", "accepted");
    let key = submission.thread_key();
    let supervisor = RunSupervisor::new(store.clone());
    supervisor.submit_program(submission).await.unwrap();
    supervisor
        .execute_submitted(&registry, "job")
        .await
        .unwrap();
    let original = store.execution_record("job").await.unwrap().unwrap();
    let lease = store
        .acquire(&key, "replay", Duration::from_secs(10))
        .await
        .unwrap();
    let mut forged = original.clone();
    if let Some(RunOutcome::Completed { output, .. }) = &mut forged.outcome {
        *output = "forged".into();
    } else {
        panic!("expected completed outcome");
    }
    assert!(
        RunLifecycle::finish_execution(&store, &lease, forged)
            .await
            .is_err()
    );
    let mut changed = original.clone();
    changed.composition.push_str("-forged");
    assert!(
        RunLifecycle::finish_execution(&store, &lease, changed)
            .await
            .is_err()
    );
    let mut changed = original.clone();
    changed.thread_id.push_str("-forged");
    assert!(
        RunLifecycle::finish_execution(&store, &lease, changed)
            .await
            .is_err()
    );
    let mut changed = original.clone();
    changed.submission = None;
    assert!(
        RunLifecycle::finish_execution(&store, &lease, changed)
            .await
            .is_err()
    );
    let mut changed = original.clone();
    changed.snapshot.version = 1;
    assert!(
        RunLifecycle::finish_execution(&store, &lease, changed)
            .await
            .is_err()
    );
    assert_eq!(
        json!(store.execution_record("job").await.unwrap().unwrap()),
        json!(original)
    );
    assert_eq!(
        store.execution_job("job").await.unwrap().unwrap().status,
        JobStatus::Closed
    );
    store.release(&lease).await.unwrap();
    supervisor
        .submit_program(job_submission(&compiled, "thread", "next", "next"))
        .await
        .unwrap();
    supervisor
        .execute_submitted(&registry, "next")
        .await
        .unwrap();
    let lease = store
        .acquire(&key, "new-root", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(
        RunLifecycle::finish_execution(&store, &lease, original.clone())
            .await
            .is_err()
    );
    assert_eq!(
        json!(store.execution_record("job").await.unwrap().unwrap()),
        json!(original)
    );
    assert_eq!(
        store.execution_job("job").await.unwrap().unwrap().status,
        JobStatus::Closed
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn audit_authority_begin_rejects_wrong_identity_and_non_fifo_job() {
    use nofy_agent_runtime::{history::ExecutionRecord, runtime_contract::RunLifecycle};
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    let compiled = compiled(&registry);
    let supervisor = RunSupervisor::new(store.clone());
    let first = supervisor
        .submit_program(job_submission(&compiled, "thread", "first", "first"))
        .await
        .unwrap();
    let second = supervisor
        .submit_program(job_submission(&compiled, "thread", "second", "second"))
        .await
        .unwrap();
    let key = first.submission.thread_key();
    let lease = store
        .acquire(&key, "worker", Duration::from_secs(10))
        .await
        .unwrap();
    let record = ExecutionRecord {
        submission: Some(first.digest.clone()),
        run_id: "first".into(),
        thread_id: "thread".into(),
        snapshot: first.submission.snapshot.clone(),
        composition: compiled.composition_identity().to_owned(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    let mut malformed = record.clone();
    malformed.thread_id = "wrong".into();
    assert!(
        RunLifecycle::begin_execution(&store, &lease, malformed, false)
            .await
            .is_err()
    );
    let mut malformed = record.clone();
    malformed.composition.push_str("-forged");
    assert!(
        RunLifecycle::begin_execution(&store, &lease, malformed, false)
            .await
            .is_err()
    );
    let mut malformed = record.clone();
    malformed.status = "completed".into();
    assert!(
        RunLifecycle::begin_execution(&store, &lease, malformed, false)
            .await
            .is_err()
    );
    let non_fifo = ExecutionRecord {
        run_id: "second".into(),
        submission: Some(second.digest.clone()),
        snapshot: second.submission.snapshot.clone(),
        ..record.clone()
    };
    assert!(
        RunLifecycle::begin_execution(&store, &lease, non_fifo, false)
            .await
            .is_err()
    );
    assert!(store.execution_record("first").await.unwrap().is_none());
    assert!(store.execution_record("second").await.unwrap().is_none());
    assert_eq!(
        store.execution_job("first").await.unwrap().unwrap().status,
        JobStatus::Queued
    );
    assert_eq!(
        store.execution_job("second").await.unwrap().unwrap().status,
        JobStatus::Queued
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[path = "support/authority_receipts.rs"]
mod authority_receipts;

#[tokio::test]
async fn audit_authority_sqlite_shared_contract() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("runtime.db")).unwrap();
    let (model, seen, _) = echo(None);
    let registry = registry(&store, model, "1", None);
    authority_receipts::contract(&store, &compiled(&registry), "sqlite-audit").await;
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn audit_authority_exact_legacy_length_alias_replay_is_read_only() {
    use nofy_agent_runtime::runtime_contract::RunLifecycle;
    for reason in ["max_tokens", "max_output_tokens"] {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("runtime.db")).unwrap();
        let (model, seen, _) = echo(None);
        let registry = registry(&store, model, "1", None);
        let submission = job_submission(&compiled(&registry), "thread", "job", "accepted");
        let key = submission.thread_key();
        let supervisor = RunSupervisor::new(store.clone());
        supervisor.submit_program(submission).await.unwrap();
        supervisor
            .execute_submitted(&registry, "job")
            .await
            .unwrap();
        let mut legacy = store.execution_record("job").await.unwrap().unwrap();
        if let Some(RunOutcome::Completed { state, .. }) = &mut legacy.outcome {
            state.completion_info.stop_reason = Some(reason.into());
        } else {
            panic!("setup expected a completed run");
        }
        assert_eq!(legacy.status, "completed");
        // Inject the frozen pre-C12 representation, not a new write by Runtime.
        let raw = rusqlite::Connection::open(store.path().unwrap()).unwrap();
        assert_eq!(
            raw.execute(
                "UPDATE agent_runtime_runs SET payload=?1 WHERE id='job'",
                [serde_json::to_string(&legacy).unwrap()]
            )
            .unwrap(),
            1
        );
        drop(raw);
        let lease = store
            .acquire(&key, "legacy-replay", Duration::from_secs(10))
            .await
            .unwrap();
        RunLifecycle::finish_execution(&store, &lease, legacy.clone())
            .await
            .unwrap();
        let mut rewritten = legacy.clone();
        rewritten.status = "truncated".into();
        assert!(
            RunLifecycle::finish_execution(&store, &lease, rewritten)
                .await
                .is_err()
        );
        assert_eq!(
            json!(store.execution_record("job").await.unwrap().unwrap()),
            json!(legacy)
        );
        assert_eq!(
            store.execution_job("job").await.unwrap().unwrap().status,
            JobStatus::Closed
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}
