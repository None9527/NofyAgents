//! Native work projection uses the same portable status/action/revision
//! calculation as SQLite. The root thread lock makes evidence coherent.
use super::*;
use crate::{
    history::ChildRunRecord,
    mailbox::InputAddress,
    program::ProgramSnapshot,
    runtime_contract::{SessionWorkPage, WorkBlocker, WorkNode, WorkPage, reconciliation_reason},
};

fn limit_work(n: usize) -> Result<i64, Error> {
    if !(1..=64).contains(&n) {
        return Err(Error::Composition("work page limit must be 1..=64".into()));
    }
    Ok(n as i64)
}
fn parse_page(after: Option<String>, scope: &str) -> Result<String, Error> {
    let Some(after) = after else {
        return Ok(String::new());
    };
    let (version, owner, key): (u8, String, String) = decode(&after)?;
    if version != 1 || owner != scope || key.is_empty() || key.len() > 1024 {
        return Err(Error::Composition(
            "work page cursor belongs to another scope or is malformed".into(),
        ));
    }
    Ok(key)
}
impl NetworkRuntimeCore {
    pub(super) async fn work_watermark(
        &self,
        tx: &mut NativeTransaction<'_>,
    ) -> Result<i64, Error> {
        let value: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(change_seq),0) FROM nofy_runtime_work_changes_v1",
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if value < 0 {
            return Err(invalid("work watermark changed"));
        }
        Ok(value)
    }
    async fn logical_work_id(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<String, Error> {
        Ok(self
            .background_by_run(tx, run)
            .await?
            .map_or_else(|| run.to_owned(), |o| o.work))
    }
    pub(super) async fn work_address(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        run: &str,
    ) -> Result<Option<InputAddress>, Error> {
        if root == run {
            Ok(self.read_run(tx, root, false).await?.map(|r| InputAddress {
                root_run_id: root.into(),
                run_id: run.into(),
                thread_id: r.record.thread_id,
                agent: r.record.snapshot.name().into(),
            }))
        } else {
            Ok(self.read_child(tx, root, run).await?.map(|r| InputAddress {
                root_run_id: root.into(),
                run_id: r.run_id,
                thread_id: r.thread_id,
                agent: r.agent_name,
            }))
        }
    }
    async fn pending_work_cancel(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        run: &str,
    ) -> Result<bool, Error> {
        let Some(address) = self.work_address(tx, root, run).await? else {
            return Ok(false);
        };
        let key = address.key()?;
        let stmt = self.query(
            concat!(
                "SELECT address_key FROM nofy_runtime_commands_v1 WHERE ",
                "address_hash=$1 AND kind='cancel' AND acknowledged=0 ",
                "LIMIT 1",
            ),
            concat!(
                "SELECT address_key FROM nofy_runtime_commands_v1 WHERE ",
                "address_hash=? AND kind='cancel' AND acknowledged=0 ",
                "LIMIT 1",
            ),
        );
        if let Some(row) = sqlx::query(stmt)
            .bind(digest_key(&key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
        {
            if row
                .try_get::<Option<String>, _>("address_key")
                .map_err(db_error)?
                .as_deref()
                != Some(key.as_str())
            {
                return Err(invalid("work cancellation identity changed"));
            }
            return Ok(true);
        }
        Ok(false)
    }
    async fn finish_work_node(
        &self,
        tx: &mut NativeTransaction<'_>,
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
            if node.blocked_by.is_none()
                && let Some(call) = self
                    .pending_work_approval(tx, &node.root_run_id, &node.run_id)
                    .await?
            {
                node.blocked_by = Some(WorkBlocker::Approval {
                    run_id: node.run_id.clone(),
                    call_id: call,
                });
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
        if node.run_id == node.root_run_id
            && node.native_status == "paused"
            && node.blocked_by.is_none()
            && let Some(r) = self.read_run(tx, &node.root_run_id, false).await?
            && let Some(crate::RunOutcome::Paused { reason, .. }) = r.record.outcome
            && let Some((reason, candidate)) = reconciliation_reason(&reason, &node.root_run_id)
        {
            let child = candidate != node.root_run_id
                && self
                    .read_child(tx, &node.root_run_id, candidate)
                    .await?
                    .is_some();
            node.blocked_by = Some(WorkBlocker::Reconciliation {
                reason,
                run_id: if child {
                    candidate.into()
                } else {
                    node.root_run_id.clone()
                },
            });
        }
        node.project_status();
        let pending = node.is_active_projection()
            && self
                .pending_work_cancel(tx, &node.root_run_id, &node.run_id)
                .await?;
        let stmt = self.query(
            concat!(
                "SELECT MAX(change_seq) FROM ",
                "nofy_runtime_work_changes_v1 WHERE root_hash=$1 AND ",
                "run_hash=$2",
            ),
            concat!(
                "SELECT MAX(change_seq) FROM ",
                "nofy_runtime_work_changes_v1 WHERE root_hash=? AND ",
                "run_hash=?",
            ),
        );
        let change = sqlx::query_scalar::<_, Option<i64>>(stmt)
            .bind(digest_key(&node.root_run_id))
            .bind(digest_key(&node.run_id))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        node.finish_projection(pending, change)
    }
    pub(super) async fn root_work_node(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
    ) -> Result<Option<WorkNode>, Error> {
        let Some(managed) = self.managed_request_in_tx(tx, root, false).await? else {
            return Ok(None);
        };
        let job = self
            .read_job(tx, root, false)
            .await?
            .ok_or_else(|| invalid("managed work job disappeared"))?;
        let run = self.read_run(tx, root, false).await?;
        let owner = self.background_by_run(tx, root).await?;
        let work_id = owner
            .as_ref()
            .map_or_else(|| root.into(), |o| o.work.clone());
        let parent_work_id = if let Some(o) = owner.as_ref() {
            Some(self.logical_work_id(tx, &o.origin).await?)
        } else {
            None
        };
        let (kind, native) = if let Some(r) = run {
            if r.thread != job.submission.thread_key() {
                return Err(invalid("work root thread changed"));
            }
            let kind = match r.record.snapshot.program {
                ProgramSnapshot::Agent { .. } => "agent",
                ProgramSnapshot::Event { .. } => "event",
                ProgramSnapshot::Tool { .. } => "tool",
                #[cfg(feature = "workflow")]
                ProgramSnapshot::Workflow { .. } => "workflow",
            };
            (kind.into(), r.record.status)
        } else {
            (
                owner.map_or_else(|| "run".into(), |o| o.kind),
                job.status.storage_name().into(),
            )
        };
        let mut node = WorkNode {
            work_id,
            run_id: root.into(),
            root_run_id: root.into(),
            parent_work_id,
            kind,
            name: managed.program,
            status: String::new(),
            native_status: native,
            revision: String::new(),
            node_id: None,
            workflow: None,
            blocked_by: None,
            actions: vec![],
            cancellation_pending: false,
        };
        self.finish_work_node(tx, &mut node).await?;
        Ok(Some(node))
    }
    async fn child_work_node(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        record: ChildRunRecord,
    ) -> Result<WorkNode, Error> {
        if record.root_run_id != root {
            return Err(invalid("work child lineage changed"));
        }
        let mut node = WorkNode {
            work_id: record.run_id.clone(),
            run_id: record.run_id,
            root_run_id: root.into(),
            parent_work_id: Some(self.logical_work_id(tx, &record.parent_run_id).await?),
            kind: record.kind.unwrap_or_else(|| "agent".into()),
            name: record.agent_name,
            status: String::new(),
            native_status: record.status,
            revision: String::new(),
            node_id: record.node_id,
            workflow: record.workflow_ref,
            blocked_by: None,
            actions: vec![],
            cancellation_pending: false,
        };
        self.finish_work_node(tx, &mut node).await?;
        Ok(node)
    }
    pub(super) async fn lock_work_thread(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
    ) -> Result<bool, Error> {
        let Some(before) = self.read_job(tx, root, false).await? else {
            return Ok(false);
        };
        self.lock_thread(tx, &before.submission.thread_key(), false)
            .await?
            .ok_or_else(|| invalid("work root thread missing"))?;
        let current = self
            .read_job(tx, root, true)
            .await?
            .ok_or_else(|| invalid("work root job disappeared"))?;
        if current.digest != before.digest {
            return Err(invalid("work root changed"));
        }
        Ok(self.managed_request_in_tx(tx, root, false).await?.is_some())
    }
    pub(super) async fn inspect_work_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        work: &str,
    ) -> Result<Option<WorkNode>, Error> {
        let logical = self.logical_work_id(tx, root).await?;
        if work == root || work == logical {
            return self.root_work_node(tx, root).await;
        }
        if let Some(r) = self.read_child(tx, root, work).await? {
            Ok(Some(self.child_work_node(tx, root, r).await?))
        } else {
            Ok(None)
        }
    }
    pub async fn work_inspect(&self, root: &str, work: &str) -> Result<Option<WorkNode>, Error> {
        bounded_name(root)?;
        if work.is_empty() || work.len() > 1024 {
            return Err(Error::Composition("invalid work identity".into()));
        }
        let mut tx = self.begin().await?;
        let node = if self.lock_work_thread(&mut tx, root).await? {
            self.inspect_work_in_tx(&mut tx, root, work).await?
        } else {
            None
        };
        tx.commit().await?;
        Ok(node)
    }
    pub async fn locate_work(&self, id: &str) -> Result<Option<String>, Error> {
        if id.is_empty() || id.len() > 1024 {
            return Err(Error::Composition("invalid work identity".into()));
        }
        let root = if id.len() <= 256 {
            self.work_root_run(id).await?
        } else {
            id.into()
        };
        let mut tx = self.begin().await?;
        if self
            .managed_request_in_tx(&mut tx, &root, false)
            .await?
            .is_some()
        {
            tx.commit().await?;
            return Ok(Some(root));
        }
        let stmt = self.query(
            concat!(
                "SELECT root_id,child_id,payload FROM ",
                "nofy_runtime_children_v1 WHERE child_hash=$1 AND ",
                "mode='attached' LIMIT 2",
            ),
            concat!(
                "SELECT root_id,child_id,payload FROM ",
                "nofy_runtime_children_v1 WHERE child_hash=? AND ",
                "mode='attached' LIMIT 2",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(id))
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        if rows.len() > 1 {
            return Err(Error::Composition(
                "work identity is ambiguous; specify its root run".into(),
            ));
        }
        let result = if let Some(row) = rows.first() {
            let root: String = row.try_get("root_id").map_err(db_error)?;
            let c: ChildRunRecord =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if c.root_run_id != root
                || c.run_id != id
                || row.try_get::<String, _>("child_id").map_err(db_error)? != id
            {
                return Err(invalid("work locator child identity changed"));
            }
            Some(root)
        } else {
            None
        };
        tx.commit().await?;
        Ok(result)
    }
    pub async fn work_list(
        &self,
        root: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<Option<WorkPage>, Error> {
        bounded_name(root)?;
        let after = parse_page(after, root)?;
        let n = limit_work(limit)?;
        let mut tx = self.begin().await?;
        if !self.lock_work_thread(&mut tx, root).await? {
            tx.commit().await?;
            return Ok(None);
        }
        let watermark = self.work_watermark(&mut tx).await?;
        let node = self
            .root_work_node(&mut tx, root)
            .await?
            .ok_or_else(|| invalid("work root disappeared"))?;
        let stmt = self.query(
            concat!(
                "SELECT child_id FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=$1 AND mode='attached' AND child_id COLLATE ",
                "\"C\">$2 ORDER BY child_id COLLATE \"C\" LIMIT $3",
            ),
            concat!(
                "SELECT child_id FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=? AND mode='attached' AND BINARY ",
                "child_id>BINARY ? ORDER BY BINARY child_id LIMIT ?",
            ),
        );
        let ids = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(root))
            .bind(after)
            .bind(n + 1)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let next = (ids.len() > limit)
            .then(|| {
                ids.get(limit.saturating_sub(1))
                    .map(|id| serde_json::json!([1, root, id]).to_string())
            })
            .flatten();
        let mut items = Vec::new();
        for id in ids.into_iter().take(limit) {
            let child = self
                .read_child(&mut tx, root, &id)
                .await?
                .ok_or_else(|| invalid("attached work disappeared"))?;
            items.push(self.child_work_node(&mut tx, root, child).await?);
        }
        tx.commit().await?;
        Ok(Some(WorkPage {
            protocol: "nofy.work/v1",
            root: node,
            items,
            next_cursor: next,
            watermark: super::changes::cursor("root", root, watermark),
        }))
    }
    pub async fn session_work_list(
        &self,
        id: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<SessionWorkPage, Error> {
        bounded_name(id)?;
        let after = parse_page(after, id)?;
        let n = limit_work(limit)?;
        let mut tx = self.begin().await?;
        // Read the watermark before selecting a page. Any change after it
        // remains visible to the caller's next wait, even if reflected here.
        let watermark = self.work_watermark(&mut tx).await?;
        let stmt = self.query(
            concat!(
                "SELECT run_id FROM (SELECT run_id FROM ",
                "nofy_runtime_session_turns_v1 WHERE session_hash=$1 AND ",
                "run_id COLLATE \"C\">$2 UNION ALL SELECT child_id AS ",
                "run_id FROM nofy_runtime_children_v1 WHERE ",
                "session_hash=$1 AND mode='background' AND child_id ",
                "COLLATE \"C\">$2) x ORDER BY run_id COLLATE \"C\" LIMIT ",
                "$3",
            ),
            concat!(
                "SELECT run_id FROM (SELECT run_id FROM ",
                "nofy_runtime_session_turns_v1 WHERE session_hash=? AND ",
                "BINARY run_id>BINARY ? UNION ALL SELECT child_id AS ",
                "run_id FROM nofy_runtime_children_v1 WHERE ",
                "session_hash=? AND mode='background' AND BINARY ",
                "child_id>BINARY ?) x ORDER BY BINARY run_id LIMIT ?",
            ),
        );
        let mut q = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(id))
            .bind(&after);
        if self.dialect == NetworkDialect::MySql {
            q = q.bind(digest_key(id)).bind(&after);
        }
        let ids = q.bind(n + 1).fetch_all(&mut *tx).await.map_err(db_error)?;
        tx.commit().await?;
        let next = (ids.len() > limit)
            .then(|| {
                ids.get(limit.saturating_sub(1))
                    .map(|run| serde_json::json!([1, id, run]).to_string())
            })
            .flatten();
        let mut items = vec![];
        for run in ids.into_iter().take(limit) {
            if self.work_session(&run).await?.as_deref() != Some(id) {
                return Err(invalid("session work membership changed"));
            }
            if let Some(node) = self.work_inspect(&run, &run).await? {
                items.push(node);
            }
        }
        Ok(SessionWorkPage {
            session_id: id.into(),
            items,
            next_cursor: next,
            watermark: super::changes::cursor("session", id, watermark),
        })
    }
}
