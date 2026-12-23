//! Work control is a compound command: scope and exact projection CAS,
//! cancellation/action receipt and idempotent response commit together.
use super::*;
use crate::runtime_contract::{
    ManagedAction, RunCommand, RunControlCommand, WorkAction, WorkCallerProof, WorkCommand,
    WorkControlReceipt,
};
use serde_json::Value;

const WORK_CAPACITY: i64 = 1024;
impl NetworkRuntimeCore {
    async fn work_receipt(
        &self,
        tx: &mut NativeTransaction<'_>,
        scope: &str,
        root: &str,
        id: &str,
        hash: &str,
    ) -> Result<Option<Value>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT scope_key,root_id,command_id,kind,digest,result ",
                "FROM nofy_runtime_commands_v1 WHERE scope_hash=$1 AND ",
                "command_hash=$2",
            ),
            concat!(
                "SELECT scope_key,root_id,command_id,kind,digest,result ",
                "FROM nofy_runtime_commands_v1 WHERE scope_hash=? AND ",
                "command_hash=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(scope))
            .bind(digest_key(id))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| {
            if r.try_get::<String, _>("scope_key").map_err(db_error)? != scope
                || r.try_get::<String, _>("root_id").map_err(db_error)? != root
                || r.try_get::<String, _>("command_id").map_err(db_error)? != id
                || r.try_get::<String, _>("kind").map_err(db_error)? != "work_receipt"
                || r.try_get::<String, _>("digest").map_err(db_error)? != hash
            {
                return Err(invalid("work command ID reused with different input"));
            }
            let value: Value = decode(
                &r.try_get::<Option<String>, _>("result")
                    .map_err(db_error)?
                    .ok_or_else(|| invalid("work command receipt missing"))?,
            )?;
            if value.get("command_id").and_then(Value::as_str) != Some(id)
                || !matches!(
                    value.get("phase").and_then(Value::as_str),
                    Some("accepted" | "settled")
                )
            {
                return Err(invalid("work control receipt changed"));
            }
            Ok(value)
        })
        .transpose()
    }
    async fn ensure_work_receipt_capacity(
        &self,
        tx: &mut NativeTransaction<'_>,
        scope: &str,
    ) -> Result<(), Error> {
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=$1 AND kind='work_receipt'",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=? AND kind='work_receipt'",
            ),
        );
        let hash = digest_key(scope);
        let count: i64 = sqlx::query_scalar(stmt)
            .bind(&hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if count < WORK_CAPACITY {
            return Ok(());
        }
        let stmt = self.query(
            concat!(
                "SELECT scope_key,command_hash,result FROM ",
                "nofy_runtime_commands_v1 WHERE scope_hash=$1 AND ",
                "kind='work_receipt' AND result IS NOT NULL ORDER BY ",
                "command_seq LIMIT 2048",
            ),
            concat!(
                "SELECT scope_key,command_hash,result FROM ",
                "nofy_runtime_commands_v1 WHERE scope_hash=? AND ",
                "kind='work_receipt' AND result IS NOT NULL ORDER BY ",
                "command_seq LIMIT 2048",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(&hash)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        let needed = count
            .saturating_sub(WORK_CAPACITY)
            .saturating_add(1)
            .max(128);
        let mut pruned = 0i64;
        for row in rows {
            if row.try_get::<String, _>("scope_key").map_err(db_error)? != scope {
                return Err(invalid("work receipt scope changed"));
            }
            let result: Value = decode(&row.try_get::<String, _>("result").map_err(db_error)?)?;
            let action = result.get("action_id").and_then(Value::as_str);
            let cancel = result.get("cancellation_cursor").and_then(Value::as_str);
            if result.get("phase").and_then(Value::as_str) != Some("settled")
                && action.is_none()
                && cancel.is_none()
            {
                continue;
            }
            if let Some(id) = action
                && self
                    .read_action(tx, id, false)
                    .await?
                    .is_some_and(|a| !a.finished)
            {
                continue;
            }
            if let Some(cursor) = cancel {
                let seq = cursor
                    .parse::<i64>()
                    .map_err(|_| invalid("bad cancellation receipt cursor"))?;
                let pending: i64 = sqlx::query_scalar(self.query(
                    concat!(
                        "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                        "command_seq=$1 AND kind='cancel' AND acknowledged=0",
                    ),
                    concat!(
                        "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                        "command_seq=? AND kind='cancel' AND acknowledged=0",
                    ),
                ))
                .bind(seq)
                .fetch_one(&mut **tx)
                .await
                .map_err(db_error)?;
                if pending != 0 {
                    continue;
                }
            }
            let stmt = self.query(
                concat!(
                    "DELETE FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=$1 AND command_hash=$2 AND ",
                    "kind='work_receipt'",
                ),
                concat!(
                    "DELETE FROM nofy_runtime_commands_v1 WHERE scope_hash=? ",
                    "AND command_hash=? AND kind='work_receipt'",
                ),
            );
            pruned = pruned.saturating_add(
                sqlx::query(stmt)
                    .bind(&hash)
                    .bind(row.try_get::<String, _>("command_hash").map_err(db_error)?)
                    .execute(&mut **tx)
                    .await
                    .map_err(db_error)?
                    .rows_affected() as i64,
            );
            if pruned >= needed {
                break;
            }
        }
        if count.saturating_sub(pruned) >= WORK_CAPACITY {
            return Err(invalid("work command capacity exceeded"));
        }
        Ok(())
    }
    pub async fn apply_work_control(
        &self,
        scope: &str,
        root: &str,
        command: WorkCommand,
        caller: Option<WorkCallerProof<Lease>>,
    ) -> Result<Value, Error> {
        bounded_name(scope)?;
        bounded_name(root)?;
        bounded_name(&command.command_id)?;
        let scope_key = format!("work:{scope}");
        let hash = content_digest(&(root, &command))?;
        let mut tx = self.begin().await?;
        if caller.is_none()
            && let Some(old) = self
                .work_receipt(&mut tx, &scope_key, root, &command.command_id, &hash)
                .await?
        {
            tx.commit().await?;
            return Ok(old);
        }
        let target = self
            .read_job(&mut tx, root, false)
            .await?
            .ok_or_else(|| invalid("work root missing"))?;
        // Acquire the embedded caller's lease before any threads. Lock all
        // participating threads in exact stable order before inspecting a
        // projection, so mutual controls cannot invert the lock order.
        let mut keys = vec![target.submission.thread_key()];
        if let Some(c) = &caller {
            self.check_lease(&mut tx, &c.lease).await?;
            keys.push(c.lease.key().to_owned());
        }
        keys.sort();
        keys.dedup();
        for key in keys {
            self.lock_thread(&mut tx, &key, false)
                .await?
                .ok_or_else(|| invalid("work control thread missing"))?;
        }
        let current = self
            .read_job(&mut tx, root, true)
            .await?
            .ok_or_else(|| invalid("work root disappeared"))?;
        if current.digest != target.digest
            || self
                .managed_request_in_tx(&mut tx, root, false)
                .await?
                .is_none()
        {
            return Err(invalid("work root changed"));
        }
        if let Some(c) = &caller {
            self.check_root(&mut tx, &c.lease, &c.root_run_id).await?;
            if c.root_run_id == root {
                let child = self.read_child(&mut tx, root, &command.work_id).await?;
                if child.is_none() || matches!(command.action, WorkAction::RetryModel { .. }) {
                    return Err(Error::Composition(
                        "work control cannot target its own root".into(),
                    ));
                }
            } else if !self
                .can_control_work_in_tx(&mut tx, &c.root_run_id, root)
                .await?
            {
                return Err(Error::Composition(
                    "work control target is outside caller ownership".into(),
                ));
            }
        }
        // Serialize unique command identities across different target roots.
        // Domain locks and authorization are already established.
        let sequence = self.checked_sequence(&mut tx, "command").await?;
        if let Some(old) = self
            .work_receipt(&mut tx, &scope_key, root, &command.command_id, &hash)
            .await?
        {
            if let Some(c) = &caller {
                self.check_lease(&mut tx, &c.lease).await?;
            }
            tx.commit().await?;
            return Ok(old);
        }
        let node = self
            .inspect_work_in_tx(&mut tx, root, &command.work_id)
            .await?
            .ok_or_else(|| {
                Error::Composition("work identity was not found in selected root".into())
            })?;
        if node.revision != command.expected_revision {
            return Err(invalid(&format!(
                "stale work revision; current revision is {}",
                node.revision
            )));
        }
        self.ensure_work_receipt_capacity(&mut tx, &scope_key)
            .await?;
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
        let request_payload = encode(&command)?;
        match command.action {
            WorkAction::Cancel if node.actions.contains(&"cancel") => {
                if let Some(address) = self.work_address(&mut tx, root, &node.run_id).await? {
                    let seq = self.cancel_in_tx(&mut tx, &address, &native_id).await?;
                    receipt.cancellation_cursor = Some(seq.to_string());
                    if node.run_id == root
                        && node.native_status == "paused"
                        && node.kind == "workflow"
                    {
                        self.enqueue_action_in_tx(
                            &mut tx,
                            ManagedAction {
                                command_id: native_id.clone(),
                                run_id: root.into(),
                                command: RunCommand::Resume,
                            },
                        )
                        .await?;
                        receipt.action_id = Some(native_id);
                    }
                } else if node.run_id == root {
                    self.cancel_queued_job_in_tx(&mut tx, root).await?;
                    receipt.phase = "settled";
                } else {
                    return Err(invalid("work cancellation address missing"));
                }
            }
            WorkAction::Resume if node.actions.contains(&"resume") => {
                self.enqueue_action_in_tx(
                    &mut tx,
                    ManagedAction {
                        command_id: native_id.clone(),
                        run_id: root.into(),
                        command: RunCommand::Resume,
                    },
                )
                .await?;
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
                self.enqueue_action_in_tx(
                    &mut tx,
                    ManagedAction {
                        command_id: id.clone(),
                        run_id: root.into(),
                        command: RunCommand::Control {
                            control: RunControlCommand::RetryModel(ticket),
                        },
                    },
                )
                .await?;
                receipt.action_id = Some(id);
            }
            #[cfg(feature = "workflow")]
            WorkAction::Human {
                workflow_path,
                expected_request,
                value,
            } if node.actions.contains(&"human") => {
                self.enqueue_action_in_tx(
                    &mut tx,
                    ManagedAction {
                        command_id: native_id.clone(),
                        run_id: root.into(),
                        command: RunCommand::Human {
                            target_run_id: node.run_id,
                            workflow_path,
                            expected_request,
                            value,
                        },
                    },
                )
                .await?;
                receipt.action_id = Some(native_id);
            }
            _ => {
                return Err(Error::Composition(format!(
                    "control unavailable for work in state {}",
                    node.status
                )));
            }
        }
        let value =
            serde_json::to_value(&receipt).map_err(|_| invalid("encode work control receipt"))?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_commands_v1(scope_hash,scope_ke",
                "y,command_hash,command_id,root_hash,root_id,command_seq,",
                "kind,acknowledged,digest,payload,result) ",
                "VALUES($1,$2,$3,$4,$5,$6,$7,'work_receipt',0,$8,$9,$10)",
            ),
            concat!(
                "INSERT INTO nofy_runtime_commands_v1(scope_hash,scope_ke",
                "y,command_hash,command_id,root_hash,root_id,command_seq,",
                "kind,acknowledged,digest,payload,result) ",
                "VALUES(?,?,?,?,?,?,?,'work_receipt',0,?,?,?)",
            ),
        );
        sqlx::query(stmt)
            .bind(digest_key(&scope_key))
            .bind(&scope_key)
            .bind(digest_key(&command.command_id))
            .bind(&command.command_id)
            .bind(digest_key(root))
            .bind(root)
            .bind(sequence)
            .bind(hash)
            .bind(request_payload)
            .bind(encode(&value)?)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        if let Some(c) = &caller {
            self.check_lease(&mut tx, &c.lease).await?;
        }
        tx.commit().await?;
        Ok(value)
    }
}
