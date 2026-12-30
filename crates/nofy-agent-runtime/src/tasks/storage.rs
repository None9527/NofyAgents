use super::native::NativeTasks;
use super::*;

/// Generic Checkpointer implementations can still replay frozen v1 journals.
/// Native authorities and ephemeral invocation stores use the scalable path.
pub(super) enum TaskStorage {
    Legacy(Journal<Ledger>),
    Native(NativeTasks),
}
impl TaskStorage {
    pub async fn open(
        store: Option<Arc<dyn Checkpointer>>,
        key: String,
        composition: String,
    ) -> Result<Self, Error> {
        match store {
            Some(store) if store.supports_atomic_batch() => Ok(Self::Native(
                NativeTasks::open(store, key, composition).await?,
            )),
            Some(store) => Ok(Self::Legacy(
                Journal::open(Some(store), key, composition).await?,
            )),
            None => Ok(Self::Native(
                NativeTasks::open(
                    Arc::new(crate::InMemoryCheckpointer::default()),
                    key,
                    composition,
                )
                .await?,
            )),
        }
    }
    pub fn check(&self) -> Result<(), Error> {
        match self {
            Self::Native(tasks) => tasks.check(),
            Self::Legacy(journal) => journal.value.check(),
        }
    }
    pub fn poison(&mut self, error: String) {
        match self {
            Self::Native(tasks) => tasks.poison(error),
            Self::Legacy(journal) => journal.value.failure = Some(error),
        }
    }
    pub async fn existing(
        &self,
        id: &str,
        tool: &str,
        args: &Value,
        identity: &str,
    ) -> Result<Option<Value>, Error> {
        match self {
            Self::Native(tasks) => tasks.existing(id, tool, args, identity).await,
            Self::Legacy(journal) => {
                journal.value.check()?;
                let Some(task) = journal.value.tasks.get(id) else {
                    return Ok(None);
                };
                if task.tool != tool || &task.arguments != args || task.identity != identity {
                    return Err(Error::Tool("task_id already names different input".into()));
                }
                Ok(Some(view(id, task)?))
            }
        }
    }
    pub async fn admit(
        &mut self,
        id: &str,
        task: &LaunchTask,
        notify: &Notify,
        ctx: Option<&ToolCallContext>,
    ) -> Result<Value, Error> {
        match self {
            Self::Native(tasks) => tasks.admit(id, task, notify, ctx).await,
            Self::Legacy(journal) => {
                if journal.value.tasks.len() >= 64 {
                    return Err(Error::Tool(
                        "task limit (64 per parent invocation) reached".into(),
                    ));
                }
                let task = Task {
                    tool: task.tool.clone(),
                    arguments: task.arguments.clone(),
                    call_id: task.call_id.clone(),
                    state: task.state.as_ref().clone(),
                    identity: task.identity.clone(),
                    outcome: None,
                };
                let result = view(id, &task)?;
                journal.value.tasks.insert(id.into(), task);
                journal.commit_live(notify).await?;
                Ok(result)
            }
        }
    }
    pub async fn recoverable(&self) -> Result<Vec<(String, LaunchTask)>, Error> {
        match self {
            Self::Native(tasks) => tasks.recoverable().await,
            Self::Legacy(journal) => {
                journal.value.check()?;
                Ok(journal
                    .value
                    .tasks
                    .iter()
                    .filter(|(_, t)| {
                        matches!(
                            t.outcome,
                            None | Some(TaskOutcome::Paused(_) | TaskOutcome::Checkpoint(_))
                        )
                    })
                    .map(|(id, t)| (id.clone(), LaunchTask::from(t)))
                    .collect())
            }
        }
    }
    pub async fn reset(&mut self, ids: &[String], notify: &Notify) -> Result<(), Error> {
        match self {
            Self::Native(tasks) => tasks.reset(ids, notify).await,
            Self::Legacy(journal) => {
                for id in ids {
                    let task = journal
                        .value
                        .tasks
                        .get_mut(id)
                        .ok_or_else(|| Error::Checkpoint("task reset missing".into()))?;
                    task.outcome = None;
                }
                journal.commit_live(notify).await
            }
        }
    }
    pub async fn settle(
        &mut self,
        id: &str,
        outcome: TaskOutcome,
        notify: &Notify,
    ) -> Result<(), Error> {
        match self {
            Self::Native(tasks) => tasks.settle(id, outcome, notify).await,
            Self::Legacy(journal) => Self::settle_legacy(journal, id, outcome, notify, false).await,
        }
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub async fn settle_dormant_cancel(&mut self, id: &str, notify: &Notify) -> Result<(), Error> {
        match self {
            Self::Native(tasks) => tasks.settle_dormant_cancel(id, notify).await,
            Self::Legacy(journal) => {
                Self::settle_legacy(journal, id, TaskOutcome::Cancelled, notify, true).await
            }
        }
    }
    async fn settle_legacy(
        journal: &mut Journal<Ledger>,
        id: &str,
        outcome: TaskOutcome,
        notify: &Notify,
        dormant_cancel: bool,
    ) -> Result<(), Error> {
        journal.value.check()?;
        let task = journal
            .value
            .tasks
            .get_mut(id)
            .ok_or_else(|| Error::Checkpoint("task settlement missing".into()))?;
        if let Some(prior) = &task.outcome {
            if prior == &outcome {
                return Ok(());
            }
            if !dormant_cancel
                || !matches!(prior, TaskOutcome::Paused(_) | TaskOutcome::Checkpoint(_))
                || outcome != TaskOutcome::Cancelled
            {
                return Err(Error::Checkpoint(
                    "settled task outcome cannot change without explicit recovery".into(),
                ));
            }
        }
        task.outcome = Some(outcome);
        journal.commit_live(notify).await
    }
    pub async fn contains(&self, id: &str) -> Result<bool, Error> {
        match self {
            Self::Native(tasks) => tasks.contains(id).await,
            Self::Legacy(journal) => {
                journal.value.check()?;
                Ok(journal.value.tasks.contains_key(id))
            }
        }
    }
    pub async fn view(&self, id: Option<&str>) -> Result<Value, Error> {
        match self {
            Self::Native(tasks) => match id {
                Some(id) => tasks.view(id).await,
                None => tasks.all_views().await,
            },
            Self::Legacy(journal) => {
                journal.value.check()?;
                if let Some(id) = id {
                    return journal
                        .value
                        .tasks
                        .get(id)
                        .ok_or_else(|| {
                            Error::Tool("task not found in this parent invocation".into())
                        })
                        .and_then(|task| view(id, task));
                }
                Ok(
                    json!({"tasks":journal.value.tasks.iter().map(|(id,task)|view(id,task)).collect::<Result<Vec<_>,_>>()?}),
                )
            }
        }
    }
    pub async fn list_page(&self, after: u64, limit: usize) -> Result<Value, Error> {
        match self {
            Self::Native(tasks) => tasks.list(after, limit).await,
            Self::Legacy(journal) => {
                journal.value.check()?;
                let count = journal.value.tasks.len() as u64;
                let range = super::journal::page_bounds(after, count, limit)?;
                let values = journal
                    .value
                    .tasks
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| range.contains(&(*index as u64 + 1)))
                    .map(|(_, (id, task))| {
                        let status = match &task.outcome {
                            None => "running",
                            Some(TaskOutcome::Completed(_)) => "completed",
                            Some(TaskOutcome::Failed(_)) => "failed",
                            Some(TaskOutcome::Paused(_)) => "paused",
                            Some(TaskOutcome::Cancelled) => "cancelled",
                            Some(TaskOutcome::BudgetExceeded) => "budget_exceeded",
                            Some(TaskOutcome::Checkpoint(_)) => "checkpoint",
                        };
                        json!({"task_id":id,"tool":task.tool,"status":status})
                    })
                    .collect::<Vec<_>>();
                let next = after.min(count).saturating_add(values.len() as u64);
                Ok(
                    json!({"tasks":values,"next_cursor":(next<count).then_some(next),"has_more":next<count}),
                )
            }
        }
    }
    pub async fn running(&self) -> Result<bool, Error> {
        match self {
            Self::Native(tasks) => tasks.running().await,
            Self::Legacy(journal) => {
                journal.value.check()?;
                let mut running = false;
                for task in journal.value.tasks.values() {
                    match &task.outcome {
                        None => running = true,
                        Some(TaskOutcome::Paused(reason)) => {
                            return Err(Error::GovernancePaused(reason.clone()));
                        }
                        Some(TaskOutcome::Checkpoint(error)) => {
                            return Err(Error::Checkpoint(error.clone()));
                        }
                        Some(TaskOutcome::BudgetExceeded) => return Err(Error::BudgetExceeded),
                        _ => {}
                    }
                }
                Ok(running)
            }
        }
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub async fn find_cancelled(
        &self,
        parent: &RunContext,
        child: &crate::history::ChildRunRecord,
    ) -> Result<Option<(String, bool)>, Error> {
        match self {
            Self::Native(tasks) => tasks.find_cancelled(parent, child).await,
            Self::Legacy(journal) => {
                journal.value.check()?;
                Ok(journal
                    .value
                    .tasks
                    .iter()
                    .find(|(_, task)| {
                        Some(&task.call_id) == child.node_id.as_ref()
                            && crate::identity::child_id(
                                parent,
                                &parent.thread_id,
                                &parent.run_id,
                                Some(task.state.model_sequence),
                                &task.call_id,
                            ) == child.run_id
                            && matches!(
                                task.outcome,
                                None | Some(
                                    TaskOutcome::Paused(_)
                                        | TaskOutcome::Checkpoint(_)
                                        | TaskOutcome::Cancelled
                                )
                            )
                    })
                    .map(|(id, task)| {
                        (
                            id.clone(),
                            matches!(task.outcome, Some(TaskOutcome::Cancelled)),
                        )
                    }))
            }
        }
    }
}
