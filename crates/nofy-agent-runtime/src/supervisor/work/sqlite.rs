//! SQLite adapter for the shared Work queries and control contracts.
use super::ownership::{logical_id, resolve_run};
use super::*;
use crate::runtime_contract::WorkLifecycle;
use crate::{
    mailbox::{InputAddress, cancel_in_transaction},
    system::{bounded_name, content_digest},
};
use serde_json::json;

pub(super) fn check_work_caller(
    tx: &rusqlite::Transaction<'_>,
    caller: &WorkCallerProof<Lease>,
    now: u64,
) -> Result<(), Error> {
    crate::supervisor::storage::check_supervised_root(tx, &caller.lease, &caller.root_run_id, now)
}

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

pub(super) fn root_node(
    tx: &rusqlite::Transaction<'_>,
    root: &str,
) -> Result<Option<WorkNode>, Error> {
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

pub(super) fn finish_node(
    tx: &rusqlite::Transaction<'_>,
    node: &mut WorkNode,
) -> Result<(), Error> {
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
    node.project_status();
    let active = node.is_active_projection();
    let cancellation_pending = active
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
    let change: Option<i64> = tx
        .query_row(
            "SELECT max(cursor) FROM agent_runtime_work_changes WHERE root_id = ?1 AND run_id = ?2",
            params![node.root_run_id, node.run_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    node.finish_projection(cancellation_pending, change)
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
    let Some((reason, candidate)) = crate::runtime_contract::reconciliation_reason(&pause, root)
    else {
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
            let (mut receipt, dispatch) = WorkControlReceipt::plan(
                &node, &root, &scope_key, &command.command_id, command.action,
            )?;
            match dispatch {
                crate::runtime_contract::WorkDispatch::Cancel { native_id, resume } => {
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
                        if let Some(action) = resume {
                            jobs::enqueue_work_action(tx, &action)?;
                            receipt.action_id = Some(action.command_id);
                        }
                    }
                }
                crate::runtime_contract::WorkDispatch::Enqueue(action) => {
                    jobs::enqueue_work_action(tx, &action)?;
                    receipt.action_id = Some(action.command_id);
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
