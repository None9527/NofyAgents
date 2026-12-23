//! Read-only tree projection view over unified runs, `ChildWork` (`agent_runtime_children`),
//! and unified `RunCommand` (`agent_runtime_commands`).
use super::*;
use crate::runtime_contract::{WorkCallerProof, WorkLifecycle};
use crate::{
    mailbox::{InputAddress, cancel_in_transaction},
    system::{bounded_name, content_digest},
};
use serde_json::json;
mod changes;
mod ownership;
pub use changes::{SessionWorkPage, WorkChange, WorkChanges};
pub use ownership::WorkAdmission;

/// Proof that an embedded tool is acting from the currently fenced root.
#[derive(Clone)]
pub struct WorkCaller(SupervisedIdentity);

impl WorkCaller {
    pub fn from_context(context: &RunContext) -> Option<Self> {
        let identity = context.capabilities.get::<SupervisedIdentity>()?;
        (identity.run_id == context.run_id).then(|| Self((*identity).clone()))
    }

    pub fn run_id(&self) -> &str {
        &self.0.run_id
    }

    fn into_proof(self) -> WorkCallerProof<Lease> {
        WorkCallerProof {
            root_run_id: self.0.run_id,
            lease: self.0.lease,
        }
    }
}

fn check_work_caller(
    tx: &rusqlite::Transaction<'_>,
    caller: &WorkCallerProof<Lease>,
    now: u64,
) -> Result<(), Error> {
    check_lease(tx, &caller.lease, now)?;
    let owns: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runtime_runs r JOIN agent_runtime_threads t
                       ON t.key = r.thread_key AND t.active_run = r.id
                       WHERE r.id = ?1 AND r.thread_key = ?2)",
            params![caller.root_run_id, caller.lease.key],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !owns {
        return Err(Error::Checkpoint(
            "work caller lease does not own its original root".into(),
        ));
    }
    Ok(())
}

use ownership::*;
pub(in crate::supervisor) use ownership::{WorkOwnership, persisted_work_parent};

pub use crate::runtime_contract::{
    WorkAction, WorkBlocker, WorkCommand, WorkControlReceipt, WorkNode, WorkPage,
};

const WORK_COMMAND_CAPACITY: u64 = 1_024;
const WORK_COMMAND_PRUNE_BATCH: i64 = 128;

const PRUNE_COMPLETED_WORK_COMMANDS_SQL: &str = "DELETE FROM agent_runtime_commands
WHERE sequence IN (
    SELECT c.sequence
    FROM agent_runtime_commands c
    WHERE c.scope = ?1
      AND c.kind = 'work_receipt'
      AND json_valid(c.result)
      AND (
          json_extract(c.result, '$.phase') = 'settled'
          OR json_extract(c.result, '$.action_id') IS NOT NULL
          OR json_extract(c.result, '$.cancellation_cursor') IS NOT NULL
      )
      AND (
          json_extract(c.result, '$.action_id') IS NULL
          OR NOT EXISTS (
              SELECT 1 FROM agent_runtime_commands a
              WHERE a.scope = '' AND a.kind != 'cancel'
                AND a.command_id = json_extract(c.result, '$.action_id')
                AND a.result IS NULL
          )
      )
      AND (
          json_extract(c.result, '$.cancellation_cursor') IS NULL
          OR NOT EXISTS (
              SELECT 1 FROM agent_runtime_commands k
              WHERE k.kind = 'cancel'
                AND k.sequence = CAST(json_extract(c.result, '$.cancellation_cursor') AS INTEGER)
                AND k.acknowledged = 0
          )
      )
    ORDER BY c.sequence ASC
    LIMIT ?2
)";

impl SqliteStore {
    /// Authorize a root Agent to observe its own run or a prior turn in its exact session.
    pub async fn work_scope_allows(&self, caller: &str, root: &str) -> Result<bool, Error> {
        bounded_name(caller)?;
        bounded_name(root)?;
        if caller == root {
            return Ok(true);
        }
        let (caller, root) = (caller.to_owned(), root.to_owned());
        self.read_transaction(move |tx| {
            tx.query_row(
                "WITH here AS (
                    SELECT session_id, sequence FROM agent_runtime_session_turns WHERE run_id = ?1
                    UNION ALL
                    SELECT session_id, NULL FROM agent_runtime_children
                    WHERE mode = 'background' AND run_id = ?1
                )
                SELECT EXISTS(
                    SELECT 1 FROM here
                    JOIN agent_runtime_session_turns earlier ON earlier.session_id = here.session_id
                    WHERE earlier.run_id = ?2
                      AND (here.sequence IS NULL OR earlier.sequence < here.sequence)
                )
                OR EXISTS(
                    SELECT 1 FROM here
                    JOIN agent_runtime_children w
                      ON w.mode = 'background' AND w.session_id = here.session_id
                    WHERE w.run_id = ?2
                )",
                params![caller, root],
                |row| row.get(0),
            )
            .map_err(db_error)
        })
        .await
    }

    /// Authorize a supervised root run to mutate (`run.control` / `run.input`) `target_root`:
    /// - Never allows targeting `caller` itself (attached children must be verified explicitly).
    /// - Background runs may only mutate their own direct or transitive background descendants
    ///   (denying parent turns, historical turns, and sibling background runs).
    /// - Session turns may only mutate background runs owned by that exact session
    ///   (denying historical or active session turns).
    pub async fn work_can_control(&self, caller: &str, target_root: &str) -> Result<bool, Error> {
        bounded_name(caller)?;
        bounded_name(target_root)?;
        if caller == target_root {
            return Ok(false);
        }
        let (caller, target_root) = (caller.to_owned(), target_root.to_owned());
        self.read_transaction(move |tx| work_can_control_in_tx(tx, &caller, &target_root))
            .await
    }

    pub async fn work_list(
        &self,
        root: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<Option<WorkPage>, Error> {
        bounded_name(root)?;
        if !(1..=64).contains(&limit) {
            return Err(Error::Composition("work page limit must be 1..=64".into()));
        }
        let after = match after {
            Some(cursor) => {
                let (version, owner, child): (u8, String, String) =
                    serde_json::from_str(&cursor)
                        .map_err(|_| Error::Composition("invalid work cursor".into()))?;
                if version != 1 || owner != root || child.is_empty() || child.len() > 1024 {
                    return Err(Error::Composition("invalid work cursor scope".into()));
                }
                child_key(root, &child)
            }
            None => String::new(),
        };
        let root = root.to_owned();
        self.read_transaction(move |tx| {
            let Some(root_node) = root_node(tx, &root)? else {
                return Ok(None);
            };
            let mut statement = tx
                .prepare(
                    "SELECT payload FROM agent_runtime_children
                     WHERE root_id = ?1 AND mode = 'attached' AND key > ?2
                     ORDER BY key LIMIT ?3",
                )
                .map_err(db_error)?;
            let records = statement
                .query_map(params![root, after, limit + 1], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(db_error)?
                .map(|row| {
                    serde_json::from_str::<ChildRunRecord>(&row.map_err(db_error)?)
                        .map_err(db_error)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let next_cursor = (records.len() > limit)
                .then(|| {
                    records
                        .get(limit.saturating_sub(1))
                        .map(|record| json!([1, root, record.run_id]).to_string())
                })
                .flatten();
            let items = records
                .into_iter()
                .take(limit)
                .map(|record| child_node(tx, &root, record))
                .collect::<Result<_, _>>()?;
            Ok(Some(WorkPage {
                protocol: "nofy.work/v1",
                root: root_node,
                items,
                next_cursor,
                watermark: changes::cursor("root", &root, changes::high_watermark(tx)?),
            }))
        })
        .await
    }

    pub async fn work_inspect(&self, root: &str, work: &str) -> Result<Option<WorkNode>, Error> {
        bounded_name(root)?;
        if work.is_empty() || work.len() > 1024 {
            return Err(Error::Composition("invalid work identity".into()));
        }
        let (root, work) = (root.to_owned(), work.to_owned());
        self.read_transaction(move |tx| inspect_node(tx, &root, &work))
            .await
    }

    /// Dispatches a work control command through the unified `agent_runtime_commands` table,
    /// checking CAS revision against the read-only work projection.
    pub async fn control_work(
        &self,
        scope: &str,
        root: &str,
        command: WorkCommand,
        caller: Option<WorkCaller>,
    ) -> Result<serde_json::Value, Error> {
        self.apply_work_control(scope, root, command, caller.map(WorkCaller::into_proof))
            .await
    }
}

fn work_can_control_in_tx(
    tx: &rusqlite::Transaction<'_>,
    caller: &str,
    target_root: &str,
) -> Result<bool, Error> {
    if caller == target_root {
        return Ok(false);
    }
    let caller_is_bg: bool = tx
        .query_row(
            "SELECT EXISTS(
                        SELECT 1 FROM agent_runtime_children
                        WHERE mode = 'background' AND run_id = ?1
                    )",
            [&caller],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if caller_is_bg {
        tx.query_row(
            "WITH RECURSIVE descendants(run_id, depth) AS (
                        SELECT run_id, 1 FROM agent_runtime_children
                        WHERE mode = 'background' AND origin_run_id = ?1
                        UNION ALL
                        SELECT c.run_id, d.depth + 1
                        FROM agent_runtime_children c
                        JOIN descendants d ON c.origin_run_id = d.run_id
                        WHERE c.mode = 'background' AND d.depth < 32
                    )
                    SELECT EXISTS(SELECT 1 FROM descendants WHERE run_id = ?2)",
            params![caller, target_root],
            |row| row.get(0),
        )
        .map_err(db_error)
    } else {
        tx.query_row(
            "SELECT EXISTS(
                        SELECT 1
                        FROM agent_runtime_session_turns t
                        JOIN agent_runtime_children w
                          ON w.mode = 'background' AND w.session_id = t.session_id
                        WHERE t.run_id = ?1 AND w.run_id = ?2
                    )",
            params![caller, target_root],
            |row| row.get(0),
        )
        .map_err(db_error)
    }
}

fn inspect_node(
    tx: &rusqlite::Transaction<'_>,
    root: &str,
    work: &str,
) -> Result<Option<WorkNode>, Error> {
    if root == work || root == resolve_run(tx, work)? {
        return root_node(tx, root);
    }
    let record: Option<String> = tx
        .query_row(
            "SELECT payload FROM agent_runtime_children
             WHERE key = ?1 AND root_id = ?2 AND mode = 'attached'",
            params![child_key(root, work), root],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    record
        .map(|payload| {
            let record: ChildRunRecord = serde_json::from_str(&payload).map_err(db_error)?;
            if record.run_id != work {
                return Err(Error::Checkpoint("work identity changed".into()));
            }
            child_node(tx, root, record)
        })
        .transpose()
}

fn root_node(tx: &rusqlite::Transaction<'_>, root: &str) -> Result<Option<WorkNode>, Error> {
    let Some((name, status, program, work_id, origin)) = tx
        .query_row(
            "SELECT json_extract(j.managed_payload, '$.program'),
                    coalesce(json_extract(r.payload, '$.status'), j.status, 'queued'),
                    coalesce(json_extract(r.payload, '$.snapshot.program.kind'), w.kind, 'run'),
                    coalesce(w.work_id, j.run_id),
                    w.origin_run_id
             FROM agent_runtime_jobs j
             LEFT JOIN agent_runtime_runs r ON r.id = j.run_id
             LEFT JOIN agent_runtime_children w ON w.mode = 'background' AND w.run_id = j.run_id
             WHERE j.run_id = ?1 AND j.managed_payload IS NOT NULL",
            [root],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(db_error)?
    else {
        return Ok(None);
    };
    let mut node = WorkNode {
        work_id,
        run_id: root.into(),
        root_run_id: root.into(),
        parent_work_id: origin.map(|run| logical_id(tx, &run)).transpose()?,
        kind: program,
        name,
        status: String::new(),
        native_status: status,
        revision: String::new(),
        node_id: None,
        workflow: None,
        blocked_by: None,
        actions: Vec::new(),
        cancellation_pending: false,
    };
    finish_node(tx, &mut node)?;
    Ok(Some(node))
}

fn child_node(
    tx: &rusqlite::Transaction<'_>,
    root: &str,
    record: ChildRunRecord,
) -> Result<WorkNode, Error> {
    if record.root_run_id != root {
        return Err(Error::Checkpoint("work lineage changed".into()));
    }
    let mut node = WorkNode {
        work_id: record.run_id.clone(),
        run_id: record.run_id,
        root_run_id: root.into(),
        parent_work_id: Some(logical_id(tx, &record.parent_run_id)?),
        kind: record.kind.unwrap_or_else(|| "agent".into()),
        name: record.agent_name,
        status: String::new(),
        native_status: record.status,
        revision: String::new(),
        node_id: record.node_id,
        workflow: record.workflow_ref,
        blocked_by: None,
        actions: Vec::new(),
        cancellation_pending: false,
    };
    finish_node(tx, &mut node)?;
    Ok(node)
}

fn finish_node(tx: &rusqlite::Transaction<'_>, node: &mut WorkNode) -> Result<(), Error> {
    if node.native_status == "budget_exceeded" {
        node.blocked_by = Some(WorkBlocker::BudgetExceeded {
            run_id: node.run_id.clone(),
        });
    }
    if matches!(
        node.native_status.as_str(),
        "running" | "paused" | "waiting"
    ) {
        if node.blocked_by.is_none() {
            let approval: Option<String> = tx
                .query_row(
                    "SELECT json_extract(call_json, '$.id') FROM agent_runtime_approvals
                     WHERE run_id = ?1 AND decision IS NULL
                     ORDER BY key LIMIT 1",
                    [&node.run_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(call_id) = approval
                && storage::approval_is_open(tx, &node.run_id)?
            {
                node.blocked_by = Some(WorkBlocker::Approval {
                    run_id: node.run_id.clone(),
                    call_id,
                });
            }
        }
        if node.blocked_by.is_none()
            && node.kind == "workflow_human"
            && node.native_status == "waiting"
        {
            node.blocked_by = Some(WorkBlocker::HumanInput {
                run_id: node.run_id.clone(),
            });
        }
    }
    let is_root = node.run_id == node.root_run_id;
    if is_root && node.native_status == "paused" && node.blocked_by.is_none() {
        node.blocked_by = reconciliation_blocker(tx, &node.run_id)?;
    }
    node.status = if node.blocked_by.is_some() {
        "waiting"
    } else {
        match node.native_status.as_str() {
            "paused" => "waiting",
            "refused" | "truncated" | "abandoned" | "closed" => "failed",
            status => status,
        }
    }
    .into();
    let active = matches!(node.status.as_str(), "queued" | "running" | "waiting");
    node.cancellation_pending = active
        && tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM agent_runtime_commands
                    WHERE kind = 'cancel' AND acknowledged = 0
                      AND json_extract(address, '$.run_id') = ?1
                      AND json_extract(address, '$.root_run_id') = ?2
                )",
                params![node.run_id, node.root_run_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
    if (is_root || node.kind == "agent") && active && !node.cancellation_pending {
        node.actions.push("cancel");
    }
    if is_root
        && node.native_status == "paused"
        && node.blocked_by.is_none()
        && !node.cancellation_pending
    {
        node.actions.push("resume");
    }
    if matches!(node.blocked_by, Some(WorkBlocker::HumanInput { .. })) {
        node.actions.push("human");
    }
    let change: Option<i64> = tx
        .query_row(
            "SELECT max(cursor) FROM agent_runtime_work_changes WHERE root_id = ?1 AND run_id = ?2",
            params![node.root_run_id, node.run_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    node.revision = content_digest(&(&node, change))?;
    Ok(())
}

fn reconciliation_blocker(
    tx: &rusqlite::Transaction<'_>,
    root: &str,
) -> Result<Option<WorkBlocker>, Error> {
    let pause: Option<String> = tx
        .query_row(
            "SELECT payload -> '$.outcome.Paused.reason' FROM agent_runtime_runs WHERE id = ?1",
            [root],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?
        .flatten();
    let Some(pause) = pause else {
        return Ok(None);
    };
    let pause: serde_json::Value = serde_json::from_str(&pause).map_err(db_error)?;
    let Some((reason, candidate)) = reconciliation_reason(&pause, root) else {
        return Ok(None);
    };
    let is_child = candidate != root
        && tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM agent_runtime_children
                    WHERE root_id = ?1 AND key = ?2 AND mode = 'attached'
                )",
                params![root, child_key(root, candidate)],
                |row| row.get::<_, bool>(0),
            )
            .map_err(db_error)?;
    Ok(Some(WorkBlocker::Reconciliation {
        reason,
        run_id: if is_child { candidate } else { root }.into(),
    }))
}

fn reconciliation_reason<'a>(
    mut pause: &'a serde_json::Value,
    mut run: &'a str,
) -> Option<(&'static str, &'a str)> {
    loop {
        match pause.get("kind").and_then(serde_json::Value::as_str)? {
            "budget_uncertain" => return Some(("budget_uncertain", run)),
            "uncertain_tool" => return Some(("uncertain_tool", run)),
            "uncertain_hook" => return Some(("uncertain_hook", run)),
            "child_paused" | "hook_workflow_paused" => {
                run = pause
                    .get("run_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(run);
                pause = pause.get("reason")?;
            }
            _ => return None,
        }
    }
}

#[async_trait::async_trait]
impl WorkLifecycle for SqliteStore {
    async fn apply_work_control(
        &self,
        scope: &str,
        root: &str,
        command: WorkCommand,
        caller: Option<WorkCallerProof<Lease>>,
    ) -> Result<serde_json::Value, Error> {
        bounded_name(scope)?;
        bounded_name(root)?;
        bounded_name(&command.command_id)?;
        let scope_key = format!("work:{scope}");
        let root = root.to_owned();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            let now = clock.now_ms();
            if let Some(caller) = &caller {
                check_work_caller(tx, caller, now)?;
                // Recheck Host's embedded-root authorization in this transaction.
                // Roots may control only actual attached children or permitted background descendants.
                if caller.root_run_id == root {
                    let owned_child = inspect_node(tx, &root, &command.work_id)?
                        .is_some_and(|node| node.run_id != root && node.parent_work_id.is_some());
                    if !owned_child || matches!(command.action, WorkAction::RetryModel {..}) {
                        return Err(Error::Composition("work control cannot target its own root".into()));
                    }
                } else if !work_can_control_in_tx(tx, &caller.root_run_id, &root)? {
                    return Err(Error::Composition("work control target is outside caller ownership".into()));
                }
            }
            let digest = content_digest(&(&root, &command))?;
            let previous: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT digest, result FROM agent_runtime_commands
                     WHERE scope = ?1 AND command_id = ?2 AND kind = 'work_receipt'",
                    params![scope_key, command.command_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            if let Some((hash, receipt)) = previous {
                if hash != digest {
                    return Err(Error::Checkpoint(
                        "work control ID reused with different input".into(),
                    ));
                }
                let receipt = receipt
                    .ok_or_else(|| Error::Checkpoint("work control receipt missing".into()))?;
                return serde_json::from_str(&receipt).map_err(db_error);
            }
            let node = inspect_node(tx, &root, &command.work_id)?.ok_or_else(|| {
                Error::Composition("work identity was not found in the selected root".into())
            })?;
            if node.revision != command.expected_revision {
                return Err(Error::Checkpoint(format!(
                    "stale work revision; current revision is {}",
                    node.revision
                )));
            }
            let count: u64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM agent_runtime_commands
                     WHERE scope = ?1 AND kind = 'work_receipt'",
                    [&scope_key],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if count >= WORK_COMMAND_CAPACITY {
                let needed = i64::try_from(
                    count
                        .saturating_sub(WORK_COMMAND_CAPACITY)
                        .saturating_add(1),
                )
                .unwrap_or(i64::MAX);
                let limit = needed.max(WORK_COMMAND_PRUNE_BATCH);
                let pruned = tx
                    .execute(PRUNE_COMPLETED_WORK_COMMANDS_SQL, params![&scope_key, limit])
                    .map_err(db_error)?;
                if count.saturating_sub(pruned as u64) >= WORK_COMMAND_CAPACITY {
                    return Err(Error::Checkpoint("work command capacity exceeded".into()));
                }
            }
            let mut receipt = WorkControlReceipt {
                work_id: node.work_id.clone(),
                run_id: node.run_id.clone(),
                command_id: command.command_id.clone(),
                phase: "accepted",
                cancellation_cursor: None,
                action_id: None,
            };
            let native_id = format!(
                "work-control:{}",
                content_digest(&(&scope_key, &command.command_id))?
            );
            match command.action {
                WorkAction::Cancel if node.actions.contains(&"cancel") => {
                    let address = if node.run_id == root {
                        let record: Option<String> = tx
                            .query_row(
                                "SELECT payload FROM agent_runtime_runs WHERE id = ?1",
                                [&root],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(db_error)?;
                        if let Some(record) = record {
                            let record: ExecutionRecord =
                                serde_json::from_str(&record).map_err(db_error)?;
                            Some(InputAddress {
                                root_run_id: root.clone(),
                                run_id: root.clone(),
                                thread_id: record.thread_id,
                                agent: record.snapshot.name().into(),
                            })
                        } else {
                            jobs::cancel_queued(tx, &root, now)?;
                            receipt.phase = "settled";
                            None
                        }
                    } else {
                        let record: String = tx
                            .query_row(
                                "SELECT payload FROM agent_runtime_children
                                 WHERE root_id = ?1 AND key = ?2 AND mode = 'attached'",
                                params![root, child_key(&root, &node.run_id)],
                                |row| row.get(0),
                            )
                            .map_err(db_error)?;
                        let record: ChildRunRecord =
                            serde_json::from_str(&record).map_err(db_error)?;
                        Some(InputAddress {
                            root_run_id: root.clone(),
                            run_id: record.run_id,
                            thread_id: record.thread_id,
                            agent: record.agent_name,
                        })
                    };
                    if let Some(address) = address {
                        let seq = cancel_in_transaction(tx, &address, &native_id)?;
                        receipt.cancellation_cursor = Some(seq.to_string());
                        if node.run_id == root
                            && node.native_status == "paused"
                            && node.kind == "workflow"
                        {
                            jobs::enqueue_work_action(
                                tx,
                                &jobs::ManagedAction {
                                    command_id: native_id.clone(),
                                    run_id: root.clone(),
                                    command: jobs::RunCommand::Resume,
                                },
                            )?;
                            receipt.action_id = Some(native_id);
                        }
                    }
                }
                WorkAction::Resume if node.actions.contains(&"resume") => {
                    jobs::enqueue_work_action(
                        tx,
                        &jobs::ManagedAction {
                            command_id: native_id.clone(),
                            run_id: root.clone(),
                            command: jobs::RunCommand::Resume,
                        },
                    )?;
                    receipt.action_id = Some(native_id);
                }
                WorkAction::RetryModel {
                    ticket: RunControlCommand::RetryModel(ticket),
                } if node.run_id == root
                    && matches!(
                        node.native_status.as_str(),
                        "paused" | "failed" | "truncated"
                    ) =>
                {
                    let id = ticket.command_id.clone();
                    jobs::enqueue_work_action(
                        tx,
                        &jobs::ManagedAction {
                            command_id: id.clone(),
                            run_id: root.clone(),
                            command: jobs::RunCommand::Control {
                                control: RunControlCommand::RetryModel(ticket),
                            },
                        },
                    )?;
                    receipt.action_id = Some(id);
                }
                #[cfg(feature = "workflow")]
                WorkAction::Human {
                    workflow_path,
                    expected_request,
                    value,
                } if node.actions.contains(&"human") => {
                    jobs::enqueue_work_action(
                        tx,
                        &jobs::ManagedAction {
                            command_id: native_id.clone(),
                            run_id: root.clone(),
                            command: jobs::RunCommand::Human {
                                target_run_id: node.run_id,
                                workflow_path,
                                expected_request,
                                value,
                            },
                        },
                    )?;
                    receipt.action_id = Some(native_id);
                }
                _ => {
                    return Err(Error::Composition(format!(
                        "control unavailable for work in state {}",
                        node.status
                    )));
                }
            }
            let value = serde_json::to_value(&receipt).map_err(db_error)?;
            tx.execute(
                "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, digest, payload, result)
                 VALUES(?1, ?2, ?3, 'work_receipt', ?4, '{}', ?5)",
                params![scope_key, command.command_id, root, digest, value.to_string()],
            )
            .map_err(db_error)?;
            Ok(value)
        })
        .await
    }
    async fn enqueue_work_action(
        &self,
        action: jobs::ManagedAction,
    ) -> Result<jobs::ManagedActionRecord, Error> {
        self.enqueue_managed_action(action).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn terminal_work_does_not_report_a_pending_cancellation() {
        let state = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&state.path().join("runtime.sqlite")).unwrap();
        store
            .transaction(|tx| {
                let address = InputAddress {
                    root_run_id: "workflow".into(),
                    run_id: "workflow".into(),
                    thread_id: "thread".into(),
                    agent: "workflow".into(),
                };
                let key = address.key()?;
                tx.execute(
                    "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, address, acknowledged, digest, payload)
                     VALUES(?1, 'cancel', 'workflow', 'cancel', ?1, 0, '', '{}')",
                    [key],
                )
                .map_err(db_error)?;
                let mut work = WorkNode {
                    work_id: "work".into(),
                    run_id: address.run_id,
                    root_run_id: address.root_run_id,
                    parent_work_id: None,
                    kind: "workflow".into(),
                    name: "workflow".into(),
                    status: String::new(),
                    native_status: "running".into(),
                    revision: String::new(),
                    node_id: None,
                    workflow: None,
                    blocked_by: None,
                    actions: Vec::new(),
                    cancellation_pending: false,
                };
                finish_node(tx, &mut work)?;
                assert!(work.cancellation_pending);

                work.native_status = "cancelled".into();
                finish_node(tx, &mut work)?;
                assert_eq!(work.status, "cancelled");
                assert!(!work.cancellation_pending);
                assert!(work.actions.is_empty());
                Ok(())
            })
            .await
            .unwrap();
    }

    #[test]
    fn nested_reconciliation_reports_the_owning_run() {
        let pause = json!({
            "kind": "hook_workflow_paused",
            "run_id": "workflow",
            "reason": {
                "kind": "child_paused",
                "run_id": "child",
                "reason": { "kind": "budget_uncertain", "operation_id": "original-call" }
            }
        });
        assert_eq!(
            reconciliation_reason(&pause, "root"),
            Some(("budget_uncertain", "child"))
        );
        assert_eq!(
            reconciliation_reason(&json!({"kind": "approval"}), "root"),
            None
        );
    }

    #[tokio::test]
    async fn reconciliation_blocked_paused_root_hides_and_rejects_resume() {
        let state = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&state.path().join("runtime.sqlite")).unwrap();

        let release = content_digest(&"rel").unwrap();
        let managed_row = |run_id: &str| {
            let req = jobs::ManagedRunRequest {
                approval_mode: None,
                run_id: run_id.into(),
                thread_id: run_id.into(),
                system: "sys".into(),
                release: release.clone(),
                program: "agent-program".into(),
                input: None,
                parameters: None,
            };
            (
                content_digest(&req).unwrap(),
                serde_json::to_string(&req).unwrap(),
            )
        };

        for reason in ["budget_uncertain", "uncertain_tool", "uncertain_hook"] {
            let run_id = format!("root-{reason}");
            let (managed_digest, managed) = managed_row(&run_id);
            let run_payload = json!({
                "status": "paused",
                "snapshot": { "program": { "kind": "agent" } },
                "outcome": {
                    "Paused": {
                        "reason": { "kind": reason, "operation_id": "op-1" }
                    }
                }
            })
            .to_string();
            let run_id_tx = run_id.clone();
            store
                .transaction(move |tx| {
                    tx.execute(
                        "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status, managed_digest, managed_payload)
                         VALUES(?1, ?1, ?2, '{}', 'waiting', ?2, ?3)",
                        params![run_id_tx, managed_digest, managed],
                    )
                    .map_err(db_error)?;
                    tx.execute(
                        "INSERT INTO agent_runtime_runs(id, thread_key, payload) VALUES(?1, ?1, ?2)",
                        params![run_id_tx, run_payload],
                    )
                    .map_err(db_error)?;
                    Ok(())
                })
                .await
                .unwrap();

            let node = store
                .work_inspect(&run_id, &run_id)
                .await
                .unwrap()
                .expect("managed paused root must be inspectable");
            assert_eq!(node.status, "waiting");
            assert!(
                matches!(
                    node.blocked_by,
                    Some(WorkBlocker::Reconciliation {
                        run_id: ref blocker_run,
                        reason: actual_reason,
                    }) if blocker_run == &run_id && actual_reason == reason
                ),
                "expected reconciliation blocker for {reason}"
            );
            assert!(
                !node.actions.contains(&"resume"),
                "reconciliation-blocked root must not advertise resume for {reason}"
            );
            assert!(node.actions.contains(&"cancel"));

            let control = store
                .control_work(
                    "scope",
                    &run_id,
                    WorkCommand {
                        work_id: run_id.clone(),
                        command_id: format!("resume-{reason}"),
                        expected_revision: node.revision.clone(),
                        action: WorkAction::Resume,
                    },
                    None,
                )
                .await;
            assert!(
                matches!(control, Err(Error::Composition(ref msg)) if msg.contains("control unavailable")),
                "control_work(Resume) must fail for reconciliation-blocked root ({reason}): {control:?}"
            );
        }

        // Non-reconciliation paused roots continue to expose and accept resume.
        let resumable_id = "root-resumable".to_string();
        let (managed_digest, managed) = managed_row(&resumable_id);
        let run_payload = json!({
            "status": "paused",
            "snapshot": { "program": { "kind": "agent" } },
            "outcome": {
                "Paused": {
                    "reason": { "kind": "manual" }
                }
            }
        })
        .to_string();
        let resumable_tx = resumable_id.clone();
        store
            .transaction(move |tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status, managed_digest, managed_payload)
                     VALUES(?1, ?1, ?2, '{}', 'waiting', ?2, ?3)",
                    params![resumable_tx, managed_digest, managed],
                )
                .map_err(db_error)?;
                tx.execute(
                    "INSERT INTO agent_runtime_runs(id, thread_key, payload) VALUES(?1, ?1, ?2)",
                    params![resumable_tx, run_payload],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();

        let node = store
            .work_inspect(&resumable_id, &resumable_id)
            .await
            .unwrap()
            .unwrap();
        assert!(node.blocked_by.is_none());
        assert!(node.actions.contains(&"resume"));
        store
            .control_work(
                "scope",
                &resumable_id,
                WorkCommand {
                    work_id: resumable_id.clone(),
                    command_id: "resume-ok".into(),
                    expected_revision: node.revision,
                    action: WorkAction::Resume,
                },
                None,
            )
            .await
            .unwrap();
    }
}
