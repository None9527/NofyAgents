//! Native attached-task rows. Descriptor, invocation and result have distinct
//! lifetimes; no observation reserializes the frozen parent or other results.
use super::journal::{NativeJournal, codec, decode, decode_immutable, page_bounds, required};
use super::*;
use crate::state::CheckpointWrite;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Running,
    Completed,
    Failed,
    Paused,
    Cancelled,
    BudgetExceeded,
    Checkpoint,
}
impl Status {
    fn of(outcome: Option<&TaskOutcome>) -> Self {
        match outcome {
            None => Self::Running,
            Some(TaskOutcome::Completed(_)) => Self::Completed,
            Some(TaskOutcome::Failed(_)) => Self::Failed,
            Some(TaskOutcome::Paused(_)) => Self::Paused,
            Some(TaskOutcome::Cancelled) => Self::Cancelled,
            Some(TaskOutcome::BudgetExceeded) => Self::BudgetExceeded,
            Some(TaskOutcome::Checkpoint(_)) => Self::Checkpoint,
        }
    }
    fn active(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Paused | Self::Checkpoint | Self::BudgetExceeded
        )
    }
    fn recoverable(self) -> bool {
        matches!(self, Self::Running | Self::Paused | Self::Checkpoint)
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    count: u64,
    active: BTreeMap<String, u64>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    id: String,
    ordinal: u64,
    tool: String,
    call_id: String,
    model_sequence: u64,
    status: Status,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvocationRecord {
    id: String,
    ordinal: u64,
    arguments: Value,
    identity: String,
    snapshot: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    id: String,
    ordinal: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildLookup {
    child_id: String,
    ordinals: Vec<u64>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultRecord {
    id: String,
    ordinal: u64,
    outcome: TaskOutcome,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotProof {
    digest: String,
}
pub(super) struct NativeTasks {
    journal: NativeJournal,
    header: Header,
    parent_thread: String,
    parent_run: String,
    // Cache only a weak identity of the last already-persisted state.
    // Unacknowledged admission may never publish a cache entry.
    snapshot_cache: Option<(Weak<RunState>, String)>,
}
struct DigestWriter(Sha256);
impl std::io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn digest(state: &RunState) -> Result<String, Error> {
    let mut writer = DigestWriter(Sha256::new());
    serde_json::to_writer(&mut writer, state).map_err(codec)?;
    Ok(format!("{:x}", writer.0.finalize()))
}
fn status_view(desc: &Descriptor, outcome: Option<&TaskOutcome>) -> Result<Value, Error> {
    let mut value = match outcome {
        Some(outcome) => serde_json::to_value(outcome).map_err(codec)?,
        None => json!({"status":"running"}),
    };
    let obj = value
        .as_object_mut()
        .ok_or_else(|| codec("task outcome must serialize as object"))?;
    obj.insert("task_id".into(), json!(desc.id));
    obj.insert("tool".into(), json!(desc.tool));
    Ok(value)
}
impl NativeTasks {
    pub async fn open(
        store: Arc<dyn Checkpointer>,
        key: String,
        composition: String,
    ) -> Result<Self, Error> {
        let (tag, parent_thread, parent_run): (String, String, String) =
            serde_json::from_str(&key).map_err(codec)?;
        if tag != "agent-tasks/v1" {
            return Err(codec("attached task scope identity changed"));
        }
        let (journal, header, legacy) =
            NativeJournal::open::<Header, Ledger>(store, key, composition, "tasks-v2").await?;
        let mut tasks = Self {
            journal,
            header,
            parent_thread,
            parent_run,
            snapshot_cache: None,
        };
        if let Some(legacy) = legacy {
            let mut header = Header::default();
            let mut snapshots = std::collections::BTreeSet::new();
            let mut children = BTreeMap::<String, Vec<u64>>::new();
            let mut writes = Vec::new();
            for (id, task) in legacy.tasks {
                let ordinal = header
                    .count
                    .checked_add(1)
                    .ok_or_else(|| codec("task ordinal exhausted"))?;
                header.count = ordinal;
                let snapshot = digest(&task.state)?;
                let model_sequence = task.state.model_sequence;
                if snapshots.insert(snapshot.clone()) {
                    writes.extend(tasks.new_snapshot_writes(&snapshot, task.state)?);
                }
                let status = Status::of(task.outcome.as_ref());
                let desc = Descriptor {
                    id: id.clone(),
                    ordinal,
                    tool: task.tool,
                    call_id: task.call_id,
                    model_sequence,
                    status,
                };
                let inv = InvocationRecord {
                    id: id.clone(),
                    ordinal,
                    arguments: task.arguments,
                    identity: task.identity,
                    snapshot,
                };
                writes.extend(tasks.new_task_writes(&desc, &inv)?);
                children
                    .entry(tasks.child_id(&desc))
                    .or_default()
                    .push(ordinal);
                if let Some(outcome) = task.outcome {
                    writes.push(tasks.journal.write(
                        tasks.result_key(ordinal),
                        None,
                        &ResultRecord {
                            id: id.clone(),
                            ordinal,
                            outcome,
                        },
                    )?);
                }
                if status.active() {
                    header.active.insert(id, ordinal);
                }
            }
            for (child_id, ordinals) in children {
                writes.push(tasks.journal.write(
                    tasks.child_key(&child_id),
                    None,
                    &ChildLookup { child_id, ordinals },
                )?);
            }
            tasks
                .journal
                .commit(&header, writes, &Notify::new())
                .await?;
            tasks.header = header;
        }
        if tasks
            .header
            .active
            .values()
            .any(|seq| *seq == 0 || *seq > tasks.header.count)
        {
            return Err(codec("active task marker changed"));
        }
        Ok(tasks)
    }
    pub fn check(&self) -> Result<(), Error> {
        self.journal.check()
    }
    pub fn poison(&mut self, error: String) {
        self.journal.poison(error);
    }
    fn key(&self, kind: &str, ordinal: u64) -> String {
        self.journal.key(kind, &ordinal.to_string())
    }
    fn desc_key(&self, ordinal: u64) -> String {
        self.key("task", ordinal)
    }
    fn invocation_key(&self, ordinal: u64) -> String {
        self.key("invocation", ordinal)
    }
    fn result_key(&self, ordinal: u64) -> String {
        self.key("result", ordinal)
    }
    fn id_key(&self, id: &str) -> String {
        self.journal.key("task-id", id)
    }
    fn child_id(&self, desc: &Descriptor) -> String {
        crate::identity::child_id(
            &RunContext::new(&self.parent_thread, &self.parent_run),
            &self.parent_thread,
            &self.parent_run,
            Some(desc.model_sequence),
            &desc.call_id,
        )
    }
    fn child_key(&self, id: &str) -> String {
        self.journal.key("task-child", id)
    }
    async fn child_lookup(&self, id: &str) -> Result<Option<(ChildLookup, u64)>, Error> {
        let Some(cp) = self.journal.load(&self.child_key(id)).await? else {
            return Ok(None);
        };
        let rev = cp.revision;
        let lookup: ChildLookup = decode(cp)?;
        if lookup.child_id != id
            || lookup.ordinals.is_empty()
            || lookup
                .ordinals
                .windows(2)
                .any(|pair| matches!(pair,[a,b] if a>=b))
            || lookup
                .ordinals
                .iter()
                .any(|ordinal| *ordinal == 0 || *ordinal > self.header.count)
        {
            return Err(codec("attached child lookup changed"));
        }
        Ok(Some((lookup, rev)))
    }
    async fn child_write(&self, desc: &Descriptor) -> Result<CheckpointWrite, Error> {
        let child_id = self.child_id(desc);
        let (mut lookup, revision) = match self.child_lookup(&child_id).await? {
            Some((lookup, rev)) => (lookup, Some(rev)),
            None => (
                ChildLookup {
                    child_id: child_id.clone(),
                    ordinals: Vec::new(),
                },
                None,
            ),
        };
        lookup.ordinals.push(desc.ordinal);
        self.journal
            .write(self.child_key(&child_id), revision, &lookup)
    }
    fn snapshot_key(&self, digest: &str) -> String {
        self.journal.key("snapshot", digest)
    }
    fn snapshot_proof_key(&self, digest: &str) -> String {
        self.journal.key("snapshot-proof", digest)
    }
    fn new_snapshot_writes(
        &self,
        key: &str,
        state: RunState,
    ) -> Result<Vec<CheckpointWrite>, Error> {
        Ok(vec![
            self.journal
                .write_state(self.snapshot_key(key), None, state)?,
            self.journal.write(
                self.snapshot_proof_key(key),
                None,
                &SnapshotProof { digest: key.into() },
            )?,
        ])
    }
    fn new_task_writes(
        &self,
        desc: &Descriptor,
        inv: &InvocationRecord,
    ) -> Result<Vec<CheckpointWrite>, Error> {
        Ok(vec![
            self.journal
                .write(self.desc_key(desc.ordinal), None, desc)?,
            self.journal
                .write(self.invocation_key(desc.ordinal), None, inv)?,
            self.journal.write(
                self.id_key(&desc.id),
                None,
                &Lookup {
                    id: desc.id.clone(),
                    ordinal: desc.ordinal,
                },
            )?,
        ])
    }
    fn read_desc(&self, cp: crate::Checkpoint, ordinal: u64) -> Result<(Descriptor, u64), Error> {
        let rev = cp.revision;
        let desc: Descriptor = decode(cp)?;
        if desc.ordinal != ordinal || ordinal == 0 || ordinal > self.header.count {
            return Err(codec("task ordinal identity changed"));
        }
        Ok((desc, rev))
    }
    async fn desc(&self, ordinal: u64) -> Result<(Descriptor, u64), Error> {
        self.read_desc(
            required(self.journal.load(&self.desc_key(ordinal)).await?)?,
            ordinal,
        )
    }
    async fn lookup(&self, id: &str) -> Result<Option<(Descriptor, u64)>, Error> {
        let Some(cp) = self.journal.load(&self.id_key(id)).await? else {
            return Ok(None);
        };
        let lookup: Lookup = decode_immutable(cp)?;
        if lookup.id != id {
            return Err(codec("task lookup identity changed"));
        }
        let (desc, rev) = self.desc(lookup.ordinal).await?;
        if desc.id != id {
            return Err(codec("task lookup target changed"));
        }
        Ok(Some((desc, rev)))
    }
    async fn invocation(&self, desc: &Descriptor) -> Result<InvocationRecord, Error> {
        let inv: InvocationRecord = decode_immutable(required(
            self.journal
                .load(&self.invocation_key(desc.ordinal))
                .await?,
        )?)?;
        if inv.id != desc.id || inv.ordinal != desc.ordinal {
            return Err(codec("task invocation identity changed"));
        }
        Ok(inv)
    }
    async fn result(&self, desc: &Descriptor) -> Result<Option<TaskOutcome>, Error> {
        if desc.status == Status::Running {
            return Ok(None);
        }
        let row: ResultRecord = decode(required(
            self.journal.load(&self.result_key(desc.ordinal)).await?,
        )?)?;
        if row.id != desc.id
            || row.ordinal != desc.ordinal
            || Status::of(Some(&row.outcome)) != desc.status
        {
            return Err(codec("task result identity changed"));
        }
        Ok(Some(row.outcome))
    }
    pub async fn contains(&self, id: &str) -> Result<bool, Error> {
        Ok(self.lookup(id).await?.is_some())
    }
    pub async fn existing(
        &self,
        id: &str,
        tool: &str,
        args: &Value,
        identity: &str,
    ) -> Result<Option<Value>, Error> {
        let Some((desc, _)) = self.lookup(id).await? else {
            return Ok(None);
        };
        let inv = self.invocation(&desc).await?;
        if desc.tool != tool || &inv.arguments != args || inv.identity != identity {
            return Err(Error::Tool("task_id already names different input".into()));
        }
        let outcome = self.result(&desc).await?;
        Ok(Some(status_view(&desc, outcome.as_ref())?))
    }
    pub async fn admit(
        &mut self,
        id: &str,
        task: &LaunchTask,
        notify: &Notify,
        _ctx: Option<&ToolCallContext>,
    ) -> Result<Value, Error> {
        let ordinal = self
            .header
            .count
            .checked_add(1)
            .ok_or_else(|| codec("task ordinal exhausted"))?;
        let cached = self
            .snapshot_cache
            .as_ref()
            .filter(|(state, _)| {
                state
                    .upgrade()
                    .is_some_and(|old| Arc::ptr_eq(&old, &task.state))
            })
            .map(|(_, key)| key.clone());
        let mut writes = Vec::new();
        #[cfg(any(feature = "sqlite", feature = "network-storage"))]
        let mut frozen = None;
        let snapshot = if let Some(snapshot) = cached {
            snapshot
        } else {
            let snapshot = digest(&task.state)?;
            if let Some(cp) = self
                .journal
                .load(&self.snapshot_proof_key(&snapshot))
                .await?
            {
                let proof: SnapshotProof = decode_immutable(cp)?;
                if proof.digest != snapshot {
                    return Err(codec("snapshot proof changed"));
                }
                // A proof without the original is not successful admission.
                let original = required(self.journal.load(&self.snapshot_key(&snapshot)).await?)?;
                if original.revision != 1
                    || digest(&original.state)? != snapshot
                    || original.state.model_sequence != task.state.model_sequence
                {
                    return Err(codec("snapshot identity changed"));
                }
            } else {
                #[cfg(any(feature = "sqlite", feature = "network-storage"))]
                let source = _ctx
                    .and_then(|ctx| ctx.get::<crate::context::FrozenToolHistorySource>())
                    .filter(|source| {
                        source.matches(&task.state) && self.journal.supports_frozen_snapshot()
                    });
                #[cfg(any(feature = "sqlite", feature = "network-storage"))]
                if let Some(source) = source {
                    frozen = Some(
                        self.journal
                            .frozen_write(self.snapshot_key(&snapshot), &source),
                    );
                    writes.push(self.journal.write(
                        self.snapshot_proof_key(&snapshot),
                        None,
                        &SnapshotProof {
                            digest: snapshot.clone(),
                        },
                    )?);
                } else {
                    writes
                        .extend(self.new_snapshot_writes(&snapshot, task.state.as_ref().clone())?);
                }
                #[cfg(not(any(feature = "sqlite", feature = "network-storage")))]
                writes.extend(self.new_snapshot_writes(&snapshot, task.state.as_ref().clone())?);
            }
            snapshot
        };
        let desc = Descriptor {
            id: id.into(),
            ordinal,
            tool: task.tool.clone(),
            call_id: task.call_id.clone(),
            model_sequence: task.state.model_sequence,
            status: Status::Running,
        };
        let inv = InvocationRecord {
            id: id.into(),
            ordinal,
            arguments: task.arguments.clone(),
            identity: task.identity.clone(),
            snapshot: snapshot.clone(),
        };
        writes.extend(self.new_task_writes(&desc, &inv)?);
        writes.push(self.child_write(&desc).await?);
        let mut header = self.header.clone();
        header.count = ordinal;
        header.active.insert(id.into(), ordinal);
        #[cfg(any(feature = "sqlite", feature = "network-storage"))]
        if let Some(frozen) = frozen {
            self.journal
                .commit_frozen(&header, writes, notify, frozen)
                .await?;
        } else {
            self.journal.commit(&header, writes, notify).await?;
        }
        #[cfg(not(any(feature = "sqlite", feature = "network-storage")))]
        self.journal.commit(&header, writes, notify).await?;
        self.header = header;
        self.snapshot_cache = Some((Arc::downgrade(&task.state), snapshot));
        status_view(&desc, None)
    }
    async fn launch(
        &self,
        desc: &Descriptor,
        snapshots: &mut BTreeMap<String, Arc<RunState>>,
    ) -> Result<LaunchTask, Error> {
        let inv = self.invocation(desc).await?;
        let state = if let Some(state) = snapshots.get(&inv.snapshot) {
            state.clone()
        } else {
            let cp = required(self.journal.load(&self.snapshot_key(&inv.snapshot)).await?)?;
            if cp.revision != 1 || digest(&cp.state)? != inv.snapshot {
                return Err(codec("frozen task snapshot identity changed"));
            }
            let state = Arc::new(cp.state);
            snapshots.insert(inv.snapshot.clone(), state.clone());
            state
        };
        if state.model_sequence != desc.model_sequence {
            return Err(codec("frozen task sequence changed"));
        }
        Ok(LaunchTask {
            tool: desc.tool.clone(),
            arguments: inv.arguments,
            call_id: desc.call_id.clone(),
            state,
            identity: inv.identity,
        })
    }
    async fn active_descriptors(&self) -> Result<Vec<(Descriptor, u64)>, Error> {
        self.check()?;
        let mut result = Vec::with_capacity(self.header.active.len());
        let active = self.header.active.iter().collect::<Vec<_>>();
        for page in active.chunks(256) {
            let rows = self
                .journal
                .load_batch(
                    &page
                        .iter()
                        .map(|(_, ordinal)| self.desc_key(**ordinal))
                        .collect::<Vec<_>>(),
                )
                .await?;
            for ((id, ordinal), cp) in page.iter().zip(rows) {
                let (desc, rev) = self.read_desc(required(cp)?, **ordinal)?;
                if &desc.id != *id || !desc.status.active() {
                    return Err(codec("active task identity changed"));
                }
                result.push((desc, rev));
            }
        }
        Ok(result)
    }
    pub async fn recoverable(&self) -> Result<Vec<(String, LaunchTask)>, Error> {
        let mut result = Vec::new();
        let mut snapshots = BTreeMap::new();
        for (desc, _) in self.active_descriptors().await? {
            if desc.status.recoverable() {
                result.push((desc.id.clone(), self.launch(&desc, &mut snapshots).await?));
            }
        }
        Ok(result)
    }
    pub async fn reset(&mut self, ids: &[String], notify: &Notify) -> Result<(), Error> {
        let mut writes = Vec::new();
        for id in ids {
            let (mut desc, rev) = self
                .lookup(id)
                .await?
                .ok_or_else(|| codec("task reset missing"))?;
            if !desc.status.recoverable() {
                return Err(codec("task reset state changed"));
            }
            if desc.status != Status::Running {
                desc.status = Status::Running;
                writes.push(
                    self.journal
                        .write(self.desc_key(desc.ordinal), Some(rev), &desc)?,
                );
            }
        }
        // Even an all-Running recovery proves the authority CAS before launch.
        self.journal.commit(&self.header, writes, notify).await
    }
    pub async fn settle(
        &mut self,
        id: &str,
        outcome: TaskOutcome,
        notify: &Notify,
    ) -> Result<(), Error> {
        self.settle_inner(id, outcome, notify, false).await
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub async fn settle_dormant_cancel(&mut self, id: &str, notify: &Notify) -> Result<(), Error> {
        self.settle_inner(id, TaskOutcome::Cancelled, notify, true)
            .await
    }
    async fn settle_inner(
        &mut self,
        id: &str,
        outcome: TaskOutcome,
        notify: &Notify,
        dormant_cancel: bool,
    ) -> Result<(), Error> {
        let (mut desc, rev) = self
            .lookup(id)
            .await?
            .ok_or_else(|| codec("task settlement missing"))?;
        if desc.status != Status::Running {
            let prior = self.result(&desc).await?;
            if prior.as_ref() == Some(&outcome) {
                return Ok(());
            }
            if !dormant_cancel
                || !matches!(desc.status, Status::Paused | Status::Checkpoint)
                || outcome != TaskOutcome::Cancelled
            {
                return Err(codec(
                    "settled task outcome cannot change without explicit recovery",
                ));
            }
        }
        let status = Status::of(Some(&outcome));
        let expected = self
            .journal
            .load(&self.result_key(desc.ordinal))
            .await?
            .map(|cp| cp.revision);
        let result = ResultRecord {
            id: id.into(),
            ordinal: desc.ordinal,
            outcome,
        };
        desc.status = status;
        let writes = vec![
            self.journal
                .write(self.desc_key(desc.ordinal), Some(rev), &desc)?,
            self.journal
                .write(self.result_key(desc.ordinal), expected, &result)?,
        ];
        let mut header = self.header.clone();
        if status.active() {
            header.active.insert(id.into(), desc.ordinal);
        } else {
            header.active.remove(id);
        }
        self.journal.commit(&header, writes, notify).await?;
        self.header = header;
        Ok(())
    }
    pub async fn view(&self, id: &str) -> Result<Value, Error> {
        let (desc, _) = self
            .lookup(id)
            .await?
            .ok_or_else(|| Error::Tool("task not found in this parent invocation".into()))?;
        let outcome = self.result(&desc).await?;
        status_view(&desc, outcome.as_ref())
    }
    async fn descriptors(&self, after: u64, limit: usize) -> Result<Vec<Descriptor>, Error> {
        let ordinals = page_bounds(after, self.header.count, limit)?.collect::<Vec<_>>();
        if ordinals.is_empty() {
            self.check()?;
            return Ok(Vec::new());
        }
        self.journal
            .load_batch(
                &ordinals
                    .iter()
                    .map(|seq| self.desc_key(*seq))
                    .collect::<Vec<_>>(),
            )
            .await?
            .into_iter()
            .zip(ordinals)
            .map(|(cp, seq)| Ok(self.read_desc(required(cp)?, seq)?.0))
            .collect()
    }
    pub async fn list(&self, after: u64, limit: usize) -> Result<Value, Error> {
        let desc = self.descriptors(after, limit).await?;
        let next = desc
            .last()
            .map_or(after.min(self.header.count), |d| d.ordinal);
        let tasks = desc
            .into_iter()
            .map(|d| json!({"task_id":d.id,"tool":d.tool,"status":d.status}))
            .collect::<Vec<_>>();
        Ok(
            json!({"tasks":tasks,"next_cursor":(next<self.header.count).then_some(next),"has_more":next<self.header.count}),
        )
    }
    pub async fn all_views(&self) -> Result<Value, Error> {
        let mut after = 0;
        let mut values = Vec::new();
        while after < self.header.count {
            for desc in self.descriptors(after, 256).await? {
                after = desc.ordinal;
                let result = self.result(&desc).await?;
                values.push(status_view(&desc, result.as_ref())?);
            }
        }
        self.check()?;
        Ok(json!({"tasks":values}))
    }
    pub async fn running(&self) -> Result<bool, Error> {
        let mut running = false;
        for (desc, _) in self.active_descriptors().await? {
            match desc.status {
                Status::Running => running = true,
                Status::Paused | Status::Checkpoint | Status::BudgetExceeded => {
                    match self.result(&desc).await? {
                        Some(TaskOutcome::Paused(reason)) => {
                            return Err(Error::GovernancePaused(reason));
                        }
                        Some(TaskOutcome::Checkpoint(error)) => {
                            return Err(Error::Checkpoint(error));
                        }
                        Some(TaskOutcome::BudgetExceeded) => return Err(Error::BudgetExceeded),
                        _ => return Err(codec("active task outcome changed")),
                    }
                }
                _ => return Err(codec("terminal task marked active")),
            }
        }
        Ok(running)
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub async fn find_cancelled(
        &self,
        parent: &RunContext,
        child: &crate::history::ChildRunRecord,
    ) -> Result<Option<(String, bool)>, Error> {
        if parent.thread_id != self.parent_thread || parent.run_id != self.parent_run {
            return Err(codec("attached child parent identity changed"));
        }
        let Some((lookup, _)) = self.child_lookup(&child.run_id).await? else {
            return Ok(None);
        };
        let mut matched = None;
        for ordinal in lookup.ordinals {
            let (desc, _) = self.desc(ordinal).await?;
            if self.child_id(&desc) != child.run_id || Some(&desc.call_id) != child.node_id.as_ref()
            {
                return Err(codec("attached child lookup target changed"));
            }
            if matches!(
                desc.status,
                Status::Running | Status::Paused | Status::Checkpoint | Status::Cancelled
            ) {
                if matched.is_some() {
                    return Err(codec("attached child identity is ambiguous"));
                }
                matched = Some((desc.id, desc.status == Status::Cancelled));
            }
        }
        Ok(matched)
    }
}
