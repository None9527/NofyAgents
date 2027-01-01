//! Local commit wake-up hints. Database cursors remain authoritative, including
//! for other pools/processes. Token events do not invalidate workspace lists.
use super::*;
use crate::events::WorkspaceChanges;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Mutex,
};
use tokio::sync::watch;

#[derive(Clone, Default)]
pub(super) struct Hints {
    pub(super) sessions: bool,
    pub(super) runs: bool,
    roots: BTreeSet<String>,
    all: bool,
}
impl Hints {
    pub(super) fn event(&mut self, root: &str) {
        if self.all || self.roots.contains(root) {
            return;
        }
        if self.roots.len() >= 64 {
            self.roots.clear();
            self.all = true;
        } else {
            self.roots.insert(root.to_owned());
        }
    }
}

pub(super) struct Observer {
    workspace: watch::Sender<WorkspaceChanges>,
    runs: Mutex<HashMap<String, watch::Sender<u64>>>,
}
impl Observer {
    pub(super) fn new() -> Self {
        Self {
            workspace: watch::channel(WorkspaceChanges::default()).0,
            runs: Mutex::new(HashMap::new()),
        }
    }
    pub(super) fn workspace(&self) -> watch::Receiver<WorkspaceChanges> {
        self.workspace.subscribe()
    }
    pub(super) fn watch_run(&self, root: &str) -> Result<watch::Receiver<u64>, Error> {
        if root.is_empty() || root.len() > 4096 {
            return Err(invalid("invalid run watch identity"));
        }
        let mut runs = self
            .runs
            .lock()
            .map_err(|_| invalid("run notification lock poisoned"))?;
        runs.retain(|_, sender| !sender.is_closed());
        if let Some(sender) = runs.get(root) {
            return Ok(sender.subscribe());
        }
        if runs.len() >= 4096 {
            return Err(invalid("run watch capacity exhausted"));
        }
        let (sender, receiver) = watch::channel(0);
        runs.insert(root.to_owned(), sender);
        Ok(receiver)
    }
    pub(super) fn committed(&self, hints: Hints) -> Result<(), Error> {
        if hints.sessions || hints.runs {
            self.workspace.send_modify(|value| {
                if hints.sessions {
                    value.sessions = value.sessions.wrapping_add(1);
                }
                if hints.runs {
                    value.runs = value.runs.wrapping_add(1);
                }
            });
        }
        if hints.all || !hints.roots.is_empty() {
            let mut runs = self
                .runs
                .lock()
                .map_err(|_| invalid("run notification lock poisoned"))?;
            runs.retain(|root, sender| {
                if sender.is_closed() {
                    return false;
                }
                if hints.all || hints.roots.contains(root) {
                    sender.send_modify(|value| *value = value.wrapping_add(1));
                }
                true
            });
        }
        Ok(())
    }
}
impl crate::runtime_contract::RuntimeNotifications for NetworkRuntimeCore {
    fn observe_workspace(&self) -> watch::Receiver<WorkspaceChanges> {
        self.observer.workspace()
    }
    fn watch_run(&self, root: &str) -> Result<watch::Receiver<u64>, Error> {
        self.observer.watch_run(root)
    }
}
impl crate::runtime_contract::RuntimeAuthorityPort for NetworkRuntimeCore {
    fn media_catalog(&self) -> Option<&dyn crate::media::MediaCatalog> {
        Some(self)
    }
    fn event_clock(&self) -> std::sync::Arc<dyn crate::lease::Clock> {
        std::sync::Arc::new(crate::lease::SystemClock)
    }
    fn retryable_renew_error(&self, error: &Error) -> bool {
        error.transient_storage_failure()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::RunEvent,
        events::EventScope,
        history::ExecutionRecord,
        lease::LeaseAuthority,
        runtime_contract::{RuntimeHandle, RuntimeNotifications},
    };

    async fn contract(url: &str) {
        let core = NetworkRuntimeCore::connect(url).await.unwrap();
        let other = NetworkRuntimeCore::connect(url).await.unwrap();
        // Both the typed and erased paths refer to the identical native authority.
        let handle = RuntimeHandle::erase(core.clone());
        assert_eq!(handle.authority_identity(), other.authority_identity());
        let prefix = format!("observer-{}", uuid::Uuid::new_v4());
        let run = format!("{prefix}-run");
        let thread = format!("{prefix}-thread");
        let program = crate::network_storage::test_fixture::compiled_program();
        let lease = handle
            .acquire_lease(
                program.checkpoint_key(&thread),
                "worker".into(),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let mut workspace = handle.observe_workspace();
        let mut watcher = handle.watch_run(&run).unwrap();
        let unrelated = handle.watch_run("unrelated").unwrap();
        let other_workspace = other.observe_workspace();
        let other_watcher = other.watch_run(&run).unwrap();
        let record = ExecutionRecord {
            submission: None,
            run_id: run.clone(),
            thread_id: thread.clone(),
            snapshot: program.snapshot.clone(),
            composition: program.composition_identity().into(),
            status: "running".into(),
            outcome: None,
            error: None,
            model_failure: None,
        };
        core.begin_execution(&lease, record, false).await.unwrap();
        assert!(workspace.has_changed().unwrap());
        workspace.borrow_and_update();
        // Test the committed event rail and stable replay, not incidental events
        // produced when starting the run.
        watcher.borrow_and_update();
        let scope = EventScope {
            root_run_id: run.clone(),
            run_id: run.clone(),
            thread_id: thread,
            parent_run_id: None,
            node_id: None,
            agent: program.snapshot.name().into(),
        };
        let event = RunEvent::ModelStarted { step: 0 };
        core.append_stable_event(
            &lease,
            &run,
            scope.clone(),
            event.clone(),
            "stable".into(),
            0,
        )
        .await
        .unwrap();
        assert!(watcher.has_changed().unwrap());
        watcher.borrow_and_update();
        assert!(!workspace.has_changed().unwrap());
        assert!(!unrelated.has_changed().unwrap());
        assert!(!other_workspace.has_changed().unwrap());
        assert!(!other_watcher.has_changed().unwrap());
        core.append_stable_event(&lease, &run, scope, event, "stable".into(), 1)
            .await
            .unwrap();
        assert!(!watcher.has_changed().unwrap());
        // A rollback cannot emit even an explicitly queued hint.
        let mut tx = core.begin().await.unwrap();
        tx.note_event(&run);
        tx.note_session();
        drop(tx);
        assert!(!workspace.has_changed().unwrap());
        assert!(!watcher.has_changed().unwrap());
        handle.release_lease(&lease).await.unwrap();
        assert!(other.watch_run(&run).is_ok());
    }
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL native database"]
    async fn postgres_notifications() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }
    #[tokio::test]
    #[ignore = "requires disposable MySQL native database"]
    async fn mysql_notifications() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }

    async fn shared_supervisor_contract(url: &str) {
        use crate::{
            Model, ModelRequest, ModelResponse, RunContext, RunInput,
            history::ExecutionHistoryReader, supervisor::RunSupervisor,
        };
        struct Respond;
        #[async_trait::async_trait]
        impl Model for Respond {
            async fn complete(
                &self,
                _: ModelRequest,
                _: &RunContext,
            ) -> Result<ModelResponse, Error> {
                Ok(ModelResponse {
                    output: "native-supervisor-result".into(),
                    input_tokens: 3,
                    output_tokens: 2,
                    ..Default::default()
                })
            }
        }
        let core = NetworkRuntimeCore::connect(url).await.unwrap();
        let other = NetworkRuntimeCore::connect(url).await.unwrap();
        let handle = RuntimeHandle::erase(core.clone());
        let supervisor = RunSupervisor::new(handle);
        let prefix = format!("native-supervisor-{}", uuid::Uuid::new_v4());
        let run = format!("{prefix}-run");
        let thread = format!("{prefix}-thread");
        let program =
            crate::network_storage::test_fixture::program_with_model(std::sync::Arc::new(Respond));
        let _out = supervisor
            .execute_program(
                &program,
                RunInput::new("execute"),
                RunContext::new(thread, run.clone()),
            )
            .await
            .unwrap();
        let historical = other.execution_record(&run).await.unwrap().unwrap();
        assert_eq!(historical.status, "completed");
        assert!(
            serde_json::to_string(&historical)
                .unwrap()
                .contains("native-supervisor-result")
        );
    }
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL native database"]
    async fn postgres_shared_supervisor() {
        shared_supervisor_contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }
    #[tokio::test]
    #[ignore = "requires disposable MySQL native database"]
    async fn mysql_shared_supervisor() {
        shared_supervisor_contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }
}
