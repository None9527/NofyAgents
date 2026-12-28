//! Native original-tool reconciliation. Accepting operator evidence binds the
//! immutable original root, child, checkpoint, epoch and call; it never
//! dispatches an effect or substitutes a fabricated result.
use super::*;
use crate::{
    history::ChildRunRecord,
    mailbox::InputAddress,
    program::ProgramSnapshot,
    runtime_contract::{
        ChildReconciliation, ChildRecoveryPage, ChildRecoveryTarget, JobStatus,
        RecoveryRootIdentity, RootRecoveryTarget, SavedToolEvidence, ToolEvidence,
        tool_evidence_key, validate_job_run,
    },
    system::content_digest,
};
struct EvidenceRow {
    saved: SavedToolEvidence,
    rejected: Option<String>,
}
impl NetworkRuntimeCore {
    async fn tool_evidence_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        key: &str,
    ) -> Result<Option<EvidenceRow>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT original_key,root_hash,root_id,child_hash,child_i",
                "d,call_id,digest,payload,rejection FROM ",
                "nofy_runtime_reconciliations_v1 WHERE key_hash=$1",
            ),
            concat!(
                "SELECT original_key,root_hash,root_id,child_hash,child_i",
                "d,call_id,digest,payload,rejection FROM ",
                "nofy_runtime_reconciliations_v1 WHERE key_hash=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| {
            let saved: SavedToolEvidence =
                decode(&r.try_get::<String, _>("payload").map_err(db_error)?)?;
            let c = &saved.receipt;
            if r.try_get::<String, _>("original_key").map_err(db_error)? != key
                || r.try_get::<String, _>("root_id").map_err(db_error)? != root
                || r.try_get::<String, _>("root_hash").map_err(db_error)? != digest_key(root)
                || r.try_get::<String, _>("child_id").map_err(db_error)? != c.child_run_id
                || r.try_get::<String, _>("child_hash").map_err(db_error)?
                    != digest_key(&c.child_run_id)
                || r.try_get::<String, _>("call_id").map_err(db_error)? != c.call.id
                || saved.model_sequence != c.model_sequence
                || key != tool_evidence_key(root, &c.child_run_id, c.model_sequence, &c.call.id)
                || r.try_get::<String, _>("digest").map_err(db_error)? != content_digest(&saved)?
            {
                return Err(invalid("tool evidence identity changed"));
            }
            Ok(EvidenceRow {
                saved,
                rejected: r.try_get("rejection").map_err(db_error)?,
            })
        })
        .transpose()
    }
    pub async fn settle_cancelled_child_model(
        &self,
        proof: &Lease,
        cancellation: crate::runtime_contract::CancelledChildModel,
    ) -> Result<(), Error> {
        let crate::runtime_contract::CancelledChildModel {
            root,
            child,
            ledger_root,
            checkpoint,
            receipt,
            group_epoch,
        } = cancellation;
        receipt.validate()?;
        let mut tx = self.begin().await?;
        let registered = self.check_root(&mut tx, proof, &root.run_id).await?.record;
        if content_digest(&registered)? != content_digest(&root)?
            || self.budget_root_in_tx(&mut tx, proof, &root.run_id).await? != ledger_root
            || child.root_run_id != root.run_id
            || child.kind.as_deref() != Some("agent")
            || receipt.ticket.request.run_id != child.run_id
            || receipt.ticket.request.thread_id != child.thread_id
        {
            return Err(invalid("cancelled model root or evidence changed"));
        }
        let mut actual = self
            .read_child(&mut tx, &root.run_id, &child.run_id)
            .await?
            .ok_or_else(|| invalid("cancelled model child missing"))?;
        if !matches!(actual.status.as_str(), "running" | "paused" | "cancelled") {
            return Err(invalid("cancelled model child already terminal"));
        }
        let mut expected = child.clone();
        expected.status = actual.status.clone();
        expected.error = actual.error.clone();
        if content_digest(&actual)? != content_digest(&expected)? {
            return Err(invalid("cancelled model child identity changed"));
        }
        let key = child
            .checkpoint_key
            .clone()
            .unwrap_or_else(|| crate::state::checkpoint_key(&child.agent_name, &child.thread_id));
        let cp = self
            .load_checkpoint(&mut tx, &key, true)
            .await?
            .ok_or_else(|| invalid("cancelled model checkpoint missing"))?;
        if cp.version != 1
            || content_digest(&cp)? != content_digest(&checkpoint)?
            || cp.composition != child.composition
            || cp
                .state
                .pending_model
                .as_ref()
                .is_none_or(|p| p.operation_id != receipt.ticket.request.operation_id)
            || cp.state.execution_run_id.as_deref() != Some(&child.run_id)
        {
            return Err(invalid("cancelled model checkpoint changed"));
        }
        let recovery_key = crate::identity::key_hash(
            "model-recovery-v1",
            &[&child.composition, &child.thread_id, &child.run_id],
        );
        let evidence_key = crate::identity::key_hash("model-evidence-v1", &[&recovery_key]);
        let evidence = self
            .load_checkpoint(&mut tx, &evidence_key, true)
            .await?
            .ok_or_else(|| invalid("accepted model evidence missing"))?;
        let ticket_key = encode(&receipt.ticket)?;
        if evidence.version != 1
            || evidence.composition != child.composition
            || evidence
                .state
                .data
                .get("receipts")
                .and_then(|v| v.get(&ticket_key))
                != Some(
                    &serde_json::to_value(&receipt)
                        .map_err(|_| invalid("encode model evidence"))?,
                )
            || evidence
                .state
                .data
                .get("pending")
                .and_then(|v| v.get(&ticket_key))
                .is_none()
        {
            return Err(invalid("accepted model evidence changed"));
        }
        let controller_key = crate::identity::key_hash(
            "child-controls-v1",
            &[&root.composition, &root.thread_id, &root.run_id],
        );
        let epoch =
            if let Some(controller) = self.load_checkpoint(&mut tx, &controller_key, true).await? {
                if controller.version != 1 || controller.composition != root.composition {
                    return Err(invalid("cancelled model controller composition changed"));
                }
                let data = controller.state.data;
                data.get("group_epochs")
                    .filter(|v| !v.is_null())
                    .or_else(|| data.get("epochs"))
                    .and_then(|v| v.get(&child.run_id))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            } else {
                0
            };
        if epoch != group_epoch {
            return Err(invalid("cancelled model group epoch changed"));
        }
        let group =
            crate::identity::key_hash("child-control", &[&child.run_id, &epoch.to_string()]);
        let group_receipt = crate::composition::ChildGroupReceipt::from_result(&Ok(
            crate::RunOutcome::Cancelled { state: cp.state },
        ))?;
        let now = u64::try_from(self.now(&mut tx).await?)
            .map_err(|_| invalid("negative database time"))?;
        crate::governance::network::settle_cancelled_task_in_tx(
            self,
            &mut tx,
            &ledger_root,
            &receipt,
            &group,
            &group_receipt,
            now,
        )
        .await?;
        actual.status = "cancelled".into();
        actual.error = None;
        self.write_child(&mut tx, &actual, false).await?;
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
    pub async fn recovery_root_key(&self, root: &str) -> Result<String, Error> {
        let mut tx = self.begin().await?;
        let key = self
            .read_run(&mut tx, root, false)
            .await?
            .ok_or_else(|| invalid("recovery root missing"))?
            .thread;
        tx.commit().await?;
        Ok(key)
    }
    pub async fn attached_recovery_child(
        &self,
        root: &str,
        child: &str,
    ) -> Result<ChildRunRecord, Error> {
        let mut tx = self.begin().await?;
        let record = self
            .read_child(&mut tx, root, child)
            .await?
            .ok_or_else(|| invalid("recovery target not a recorded descendant"))?;
        tx.commit().await?;
        Ok(record)
    }
    pub async fn validate_recovery_root(
        &self,
        proof: &Lease,
        root: &str,
        active: bool,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, proof).await?;
        if active {
            self.check_root(&mut tx, proof, root).await?;
        } else {
            let thread = self
                .lock_thread(&mut tx, proof.key(), false)
                .await?
                .ok_or_else(|| invalid("recovery thread missing"))?;
            let run = self
                .read_run(&mut tx, root, false)
                .await?
                .ok_or_else(|| invalid("recovery root missing"))?;
            if thread.abandoned.is_some() || run.thread != proof.key() {
                return Err(invalid(
                    "recovery lease belongs to another open root thread",
                ));
            }
        }
        tx.commit().await
    }
    pub async fn accept_tool_evidence(
        &self,
        proof: &Lease,
        identity: RecoveryRootIdentity,
        evidence: ToolEvidence,
    ) -> Result<(), Error> {
        if identity.thread_key != proof.key() {
            return Err(invalid("reconciliation root lease mismatch"));
        }
        let (receipt, is_root) = match evidence {
            ToolEvidence::Root(r) => {
                if !matches!(
                    &identity.snapshot.program,
                    ProgramSnapshot::Agent { .. } | ProgramSnapshot::Tool { .. }
                ) {
                    return Err(invalid("reconcile primitive inside root controller"));
                }
                if encode(&r)?.len() > 1024 * 1024 {
                    return Err(Error::Composition(
                        "root reconciliation exceeds 1 MiB".into(),
                    ));
                }
                crate::tool_program::validate_call(&r.call)?;
                (
                    ChildReconciliation {
                        child_run_id: identity.root_run_id.clone(),
                        model_sequence: r.model_sequence,
                        call: r.call,
                        result: r.result,
                        is_error: r.is_error,
                    },
                    true,
                )
            }
            ToolEvidence::Attached(r) => {
                if r.child_run_id == identity.root_run_id || encode(&r)?.len() > 1024 * 1024 {
                    return Err(Error::Composition(
                        "invalid child reconciliation target or size".into(),
                    ));
                }
                crate::tool_program::validate_call(&r.call)?;
                (r, false)
            }
        };
        let mut tx = self.begin().await?;
        let root = self
            .check_root(&mut tx, proof, &identity.root_run_id)
            .await?
            .record;
        if root.run_id != identity.root_run_id
            || root.thread_id != identity.thread_id
            || root.composition != identity.composition
            || content_digest(&root.snapshot)? != content_digest(&identity.snapshot)?
        {
            return Err(invalid("reconciliation root identity/composition changed"));
        }
        let (thread, composition, key) = if is_root {
            (
                root.thread_id.clone(),
                root.composition.clone(),
                proof.key().to_owned(),
            )
        } else {
            let child = self
                .read_child(&mut tx, &root.run_id, &receipt.child_run_id)
                .await?
                .ok_or_else(|| invalid("reconciliation child missing"))?;
            if child
                .kind
                .as_deref()
                .is_some_and(|k| k != "agent" && k != "tool_program")
            {
                return Err(invalid(
                    "reconcile admitted primitive inside workflow control node",
                ));
            }
            let key = child.checkpoint_key.clone().unwrap_or_else(|| {
                crate::state::checkpoint_key(&child.agent_name, &child.thread_id)
            });
            (child.thread_id, child.composition, key)
        };
        let cp = self
            .load_checkpoint(&mut tx, &key, true)
            .await?
            .ok_or_else(|| invalid("reconciliation checkpoint missing"))?;
        if cp.version != 1
            || cp.composition != composition
            || is_root && cp.state.execution_run_id.as_deref() != Some(&root.run_id)
            || !is_root
                && cp
                    .state
                    .execution_run_id
                    .as_ref()
                    .is_some_and(|id| id != &receipt.child_run_id)
        {
            return Err(invalid("reconciliation checkpoint identity changed"));
        }
        let pending = cp.state.model_sequence == receipt.model_sequence
            && cp.state.in_flight.as_ref() == Some(&receipt.call)
            && cp.state.pending_tools.front() == Some(&receipt.call);
        let key = tool_evidence_key(
            &root.run_id,
            &receipt.child_run_id,
            receipt.model_sequence,
            &receipt.call.id,
        );
        let existing = self
            .tool_evidence_in_tx(&mut tx, &root.run_id, &key)
            .await?;
        if let Some(old) = &existing {
            if !old.saved.matches(&receipt, &thread, &composition) {
                return Err(invalid("reconciliation receipt cannot be changed"));
            }
        } else if !pending {
            return Err(invalid("reconciliation does not match persisted operation"));
        }
        if !is_root {
            if let Some(job) = self.read_job(&mut tx, &root.run_id, true).await? {
                validate_job_run(&root, &job.submission, &job.digest)?;
                if job.status.is_terminal() {
                    return Err(invalid("reconciliation root job terminal"));
                }
                if matches!(job.status, JobStatus::Waiting | JobStatus::Failed) {
                    self.update_job_status(&mut tx, &job, JobStatus::Running)
                        .await?;
                }
                let now = u64::try_from(self.now(&mut tx).await?)
                    .map_err(|_| invalid("negative database time"))?;
                self.bind_session_execution(&mut tx, proof.key(), &root, Some(&job), true, now)
                    .await?;
            } else if root.submission.is_some() {
                return Err(invalid("reconciliation root job missing"));
            }
        }
        if existing.is_none() {
            let stmt = self.query(
                "SELECT COUNT(*) FROM nofy_runtime_reconciliations_v1 WHERE root_hash=$1",
                "SELECT COUNT(*) FROM nofy_runtime_reconciliations_v1 WHERE root_hash=?",
            );
            let count: i64 = sqlx::query_scalar(stmt)
                .bind(digest_key(&root.run_id))
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?;
            if !(0..8192).contains(&count) {
                return Err(invalid("root reconciliation receipt capacity exceeded"));
            }
            let saved = SavedToolEvidence {
                model_sequence: receipt.model_sequence,
                receipt,
                thread_id: thread,
                composition,
            };
            self.guard_reclaimed_reconciliation(&mut tx, &saved).await?;
            let stmt = self.query(
                concat!(
                    "INSERT INTO nofy_runtime_reconciliations_v1(key_hash,ori",
                    "ginal_key,root_hash,root_id,child_hash,child_id,call_id,",
                    "digest,payload) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_reconciliations_v1(key_hash,ori",
                    "ginal_key,root_hash,root_id,child_hash,child_id,call_id,",
                    "digest,payload) VALUES(?,?,?,?,?,?,?,?,?)",
                ),
            );
            sqlx::query(stmt)
                .bind(digest_key(&key))
                .bind(&key)
                .bind(digest_key(&root.run_id))
                .bind(&root.run_id)
                .bind(digest_key(&saved.receipt.child_run_id))
                .bind(&saved.receipt.child_run_id)
                .bind(&saved.receipt.call.id)
                .bind(content_digest(&saved)?)
                .bind(encode(&saved)?)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        }
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
    pub async fn read_tool_evidence(
        &self,
        proof: &Lease,
        root: &str,
        key: &str,
    ) -> Result<Option<SavedToolEvidence>, Error> {
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, proof, root).await?;
        let result = self
            .tool_evidence_in_tx(&mut tx, root, key)
            .await?
            .filter(|r| r.rejected.is_none())
            .map(|r| r.saved);
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn reject_tool_evidence(
        &self,
        proof: &Lease,
        root: &str,
        key: &str,
        reason: &str,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, proof, root).await?;
        self.tool_evidence_in_tx(&mut tx, root, key)
            .await?
            .ok_or_else(|| invalid("reconciliation receipt missing"))?;
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_reconciliations_v1 SET rejection=$1 ",
                "WHERE key_hash=$2 AND root_hash=$3",
            ),
            concat!(
                "UPDATE nofy_runtime_reconciliations_v1 SET rejection=? ",
                "WHERE key_hash=? AND root_hash=?",
            ),
        );
        sqlx::query(stmt)
            .bind(reason.chars().take(1024).collect::<String>())
            .bind(digest_key(key))
            .bind(digest_key(root))
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
    pub async fn validate_pending_cancel(
        &self,
        proof: &Lease,
        address: &InputAddress,
        through: u64,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, proof, &address.root_run_id)
            .await?;
        let key = address.key()?;
        let stmt = self.query(
            concat!(
                "SELECT address_key,root_id FROM ",
                "nofy_runtime_commands_v1 WHERE kind='cancel' AND ",
                "address_hash=$1 AND command_seq=$2 AND acknowledged=0",
            ),
            concat!(
                "SELECT address_key,root_id FROM ",
                "nofy_runtime_commands_v1 WHERE kind='cancel' AND ",
                "address_hash=? AND command_seq=? AND acknowledged=0",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(&key))
            .bind(i64::try_from(through).map_err(|_| invalid("invalid cancel cursor"))?)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("cancel resume cursor unknown or acknowledged"))?;
        if row
            .try_get::<Option<String>, _>("address_key")
            .map_err(db_error)?
            .as_deref()
            != Some(key.as_str())
            || row.try_get::<String, _>("root_id").map_err(db_error)? != address.root_run_id
        {
            return Err(invalid("cancel resume cursor identity changed"));
        }
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
    pub async fn root_recovery_target(
        &self,
        root: &str,
    ) -> Result<Option<RootRecoveryTarget>, Error> {
        crate::system::bounded_name(root)?;
        let mut tx = self.begin().await?;
        let Some((thread, r)) = self
            .read_run(&mut tx, root, false)
            .await?
            .map(|r| (r.thread, r.record))
        else {
            return Ok(None);
        };
        let owner = self
            .lock_thread(&mut tx, &thread, false)
            .await?
            .ok_or_else(|| invalid("recovery thread missing"))?;
        if owner.active != root {
            tx.commit().await?;
            return Ok(None);
        }
        let record = self
            .read_run(&mut tx, root, false)
            .await?
            .ok_or_else(|| invalid("recovery root disappeared"))?
            .record;
        if content_digest(&record.snapshot)? != content_digest(&r.snapshot)? {
            return Err(invalid("recovery root identity changed"));
        }
        let result = if let Some(cp) = self.load_checkpoint(&mut tx, &thread, false).await? {
            if cp.version != 1
                || cp.composition != record.composition
                || cp.state.execution_run_id.as_deref() != Some(root)
            {
                return Err(invalid("root recovery checkpoint identity changed"));
            }
            if let Some(call) = cp.state.in_flight {
                if cp.state.pending_tools.front() != Some(&call) {
                    return Err(invalid("root recovery intent is not pending operation"));
                }
                Some(RootRecoveryTarget {
                    run_id: root.into(),
                    thread_id: record.thread_id,
                    checkpoint_revision: cp.revision,
                    model_sequence: cp.state.model_sequence,
                    call,
                })
            } else {
                None
            }
        } else {
            None
        };
        if encode(&result)?.len() > 8 * 1024 * 1024 {
            return Err(invalid("root recovery target exceeds response limit"));
        }
        tx.commit().await?;
        Ok(result)
    }
    pub async fn child_recovery_targets(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ChildRecoveryPage, Error> {
        if root.trim().is_empty()
            || root.len() > 4096
            || after.is_some_and(|s| s.len() > 4096)
            || !(1..=256).contains(&limit)
        {
            return Err(Error::Composition(
                "invalid child recovery page identity or limit".into(),
            ));
        }
        let mut tx = self.begin().await?;
        if let Some(row) = self.read_run(&mut tx, root, false).await? {
            self.lock_thread(&mut tx, &row.thread, false)
                .await?
                .ok_or_else(|| invalid("recovery root thread missing"))?;
        }
        let stmt = self.query(
            concat!(
                "SELECT child_id FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=$1 AND mode='attached' AND ",
                "COALESCE(kind,'agent') IN('agent','tool_program') AND ",
                "child_id COLLATE \"C\">$2 ORDER BY child_id COLLATE ",
                "\"C\" LIMIT $3",
            ),
            concat!(
                "SELECT child_id FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=? AND mode='attached' AND ",
                "COALESCE(kind,'agent') IN('agent','tool_program') AND ",
                "BINARY child_id>BINARY ? ORDER BY BINARY child_id LIMIT ",
                "?",
            ),
        );
        let ids = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(root))
            .bind(after.unwrap_or_default())
            .bind((limit + 1) as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut bytes = 32 * 1024;
        let mut last = None;
        let mut targets = vec![];
        for (idx, id) in ids.into_iter().enumerate() {
            if idx == limit {
                tx.commit().await?;
                return Ok(ChildRecoveryPage {
                    schema_version: 1,
                    targets,
                    next: last,
                });
            }
            let child = self
                .read_child(&mut tx, root, &id)
                .await?
                .ok_or_else(|| invalid("recovery child disappeared"))?;
            let kind = child.kind.clone().unwrap_or_else(|| "agent".into());
            let key = child.checkpoint_key.unwrap_or_else(|| {
                crate::state::checkpoint_key(&child.agent_name, &child.thread_id)
            });
            if let Some(cp) = self.load_checkpoint(&mut tx, &key, false).await? {
                if cp.version != 1
                    || cp.composition != child.composition
                    || cp
                        .state
                        .execution_run_id
                        .as_ref()
                        .is_some_and(|id| id != &child.run_id)
                {
                    return Err(invalid("child recovery checkpoint identity changed"));
                }
                if let Some(call) = cp.state.in_flight {
                    if cp.state.pending_tools.front() != Some(&call) {
                        return Err(invalid("child recovery intent is not pending operation"));
                    }
                    let target = ChildRecoveryTarget {
                        root_run_id: root.into(),
                        run_id: id.clone(),
                        thread_id: child.thread_id,
                        kind,
                        checkpoint_revision: cp.revision,
                        model_sequence: cp.state.model_sequence,
                        call,
                    };
                    let size = encode(&target)?.len();
                    if size > 8 * 1024 * 1024 - 32 * 1024 {
                        return Err(invalid("child recovery target exceeds response limit"));
                    }
                    if bytes + size > 8 * 1024 * 1024 {
                        tx.commit().await?;
                        return Ok(ChildRecoveryPage {
                            schema_version: 1,
                            targets,
                            next: last,
                        });
                    }
                    bytes += size;
                    targets.push(target);
                }
            }
            last = Some(id);
        }
        tx.commit().await?;
        Ok(ChildRecoveryPage {
            schema_version: 1,
            targets,
            next: None,
        })
    }
}

use crate::runtime_contract::{CancelledChildModel, RecoveryLifecycle};
#[async_trait::async_trait]
impl RecoveryLifecycle for NetworkRuntimeCore {
    async fn settle_cancelled_child_model(
        &self,
        proof: &Lease,
        cancellation: CancelledChildModel,
    ) -> Result<(), crate::Error> {
        NetworkRuntimeCore::settle_cancelled_child_model(self, proof, cancellation).await
    }
    async fn recovery_root_key(&self, root: &str) -> Result<String, crate::Error> {
        NetworkRuntimeCore::recovery_root_key(self, root).await
    }
    async fn attached_recovery_child(
        &self,
        root: &str,
        child: &str,
    ) -> Result<crate::history::ChildRunRecord, crate::Error> {
        NetworkRuntimeCore::attached_recovery_child(self, root, child).await
    }
    async fn validate_recovery_root(
        &self,
        proof: &Lease,
        root: &str,
        require_active: bool,
    ) -> Result<(), crate::Error> {
        NetworkRuntimeCore::validate_recovery_root(self, proof, root, require_active).await
    }
    async fn accept_tool_evidence(
        &self,
        proof: &Lease,
        root: RecoveryRootIdentity,
        evidence: ToolEvidence,
    ) -> Result<(), crate::Error> {
        NetworkRuntimeCore::accept_tool_evidence(self, proof, root, evidence).await
    }
    async fn read_tool_evidence(
        &self,
        proof: &Lease,
        root: &str,
        key: &str,
    ) -> Result<Option<SavedToolEvidence>, crate::Error> {
        NetworkRuntimeCore::read_tool_evidence(self, proof, root, key).await
    }
    async fn reject_tool_evidence(
        &self,
        proof: &Lease,
        root: &str,
        key: &str,
        reason: &str,
    ) -> Result<(), crate::Error> {
        NetworkRuntimeCore::reject_tool_evidence(self, proof, root, key, reason).await
    }
    async fn validate_pending_cancel(
        &self,
        proof: &Lease,
        address: &crate::mailbox::InputAddress,
        through: u64,
    ) -> Result<(), crate::Error> {
        NetworkRuntimeCore::validate_pending_cancel(self, proof, address, through).await
    }
    async fn list_hook_recovery(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<crate::hooks::primitive::HookRecoveryPage, crate::Error> {
        NetworkRuntimeCore::list_hook_recovery(self, root, after, limit).await
    }
    async fn hook_recovery_target(
        &self,
        root: &str,
        ticket: &crate::hooks::primitive::HookRecoveryTicket,
    ) -> Result<crate::hooks::primitive::HookRecoveryTarget, crate::Error> {
        NetworkRuntimeCore::hook_recovery_target(self, root, ticket).await
    }
    async fn hook_evidence_accepted(
        &self,
        root: &str,
        command: &str,
        receipt: &crate::hooks::primitive::HookReconciliation,
    ) -> Result<bool, crate::Error> {
        NetworkRuntimeCore::hook_evidence_accepted(self, root, command, receipt).await
    }
    async fn accept_hook_evidence(
        &self,
        proof: &Lease,
        root: &str,
        composition: &str,
        command: &str,
        receipt: crate::hooks::primitive::HookReconciliation,
    ) -> Result<(), crate::Error> {
        NetworkRuntimeCore::accept_hook_evidence(self, proof, root, composition, command, receipt)
            .await
    }
}

#[cfg(test)]
mod model_tests {
    use super::*;
    use crate::{
        ModelRequest, ModelResponse, RunContext, RunState,
        governance::{
            BudgetActivity, BudgetClaim, BudgetCost, BudgetDecision, BudgetLimits, BudgetRequest,
            BudgetScope, BudgetSpec, BudgetStore, ModelReconciliation, ModelReconciliationResult,
            ModelReconciliationTarget, ModelRecovery,
        },
        history::ExecutionRecord,
        runtime_contract::CancelledChildModel,
    };
    use serde_json::json;
    use std::sync::Arc;
    async fn model_contract(url: &str) {
        let a = NetworkRuntimeCore::connect(url).await.unwrap();
        let b = NetworkRuntimeCore::connect(url).await.unwrap();
        let compiled = crate::network_storage::test_fixture::compiled_program();
        let prefix = format!("cancel-model-native-{}", uuid::Uuid::new_v4());
        let root_id = format!("{prefix}-root");
        let thread = format!("{prefix}-thread");
        let lease = a
            .acquire_lease(
                compiled.checkpoint_key(&thread),
                "worker".into(),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        let root = ExecutionRecord {
            submission: None,
            run_id: root_id.clone(),
            thread_id: thread,
            snapshot: compiled.snapshot.clone(),
            composition: compiled.composition_identity().into(),
            status: "running".into(),
            outcome: None,
            error: None,
            model_failure: None,
        };
        assert_eq!(
            a.begin_execution(&lease, root.clone(), false)
                .await
                .unwrap(),
            root_id
        );
        let ctx = RunContext::new(format!("{prefix}-child-thread"), format!("{prefix}-child"));
        let child = ChildRunRecord {
            root_run_id: root_id.clone(),
            parent_run_id: root_id.clone(),
            run_id: ctx.run_id.clone(),
            thread_id: ctx.thread_id.clone(),
            agent_name: compiled.snapshot.name().into(),
            composition: root.composition.clone(),
            status: "paused".into(),
            error: None,
            kind: Some("agent".into()),
            checkpoint_key: Some(compiled.checkpoint_key(&ctx.thread_id)),
            workflow_ref: None,
            node_id: Some("task-call".into()),
        };
        a.begin_attached_child(&lease, child.clone()).await.unwrap();
        let state = a.fenced_state(&lease).unwrap();
        let logical =
            serde_json::to_string(&("model-v1", &ctx.thread_id, &ctx.run_id, "call")).unwrap();
        let cp = Checkpoint {
            version: 1,
            revision: 1,
            composition: child.composition.clone(),
            state: RunState {
                execution_run_id: Some(child.run_id.clone()),
                pending_model: Some(crate::model::PendingModel {
                    operation_id: logical.clone(),
                    request: ModelRequest {
                        messages: vec![],
                        tools: vec![],
                        settings: json!({}),
                    },
                    context_revisions: vec![],
                }),
                ..Default::default()
            },
        };
        state
            .save(child.checkpoint_key.as_deref().unwrap(), None, cp.clone())
            .await
            .unwrap();
        let recovery = ModelRecovery::new(Arc::new(state.clone()), &child.composition, &ctx);
        let fingerprint = "a".repeat(64);
        let ticket = recovery
            .evidence_ticket(&ctx, &logical, &fingerprint, 0, 0)
            .unwrap();
        let receipt = ModelReconciliation {
            ticket: ticket.clone(),
            result: ModelReconciliationResult::Completed {
                response: ModelResponse {
                    output: "observed".into(),
                    input_tokens: 3,
                    output_tokens: 2,
                    ..Default::default()
                },
            },
        };
        let reserved = BudgetCost {
            model_calls: 1,
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        };
        let group = crate::identity::key_hash("child-control", &[&child.run_id, "0"]);
        let model = serde_json::to_string(&(&logical, 0)).unwrap();
        let mut scopes = vec![];
        let mut delayed = None;
        for id in ["a-floor", "z-floor"] {
            let scope = BudgetScope {
                root_run_id: root_id.clone(),
                identity: id.into(),
            };
            let spec = BudgetSpec {
                scope: scope.clone(),
                limits: BudgetLimits::default(),
            };
            state.enroll(&spec).await.unwrap();
            for (operation, activity, cost, fingerprint) in [
                (
                    model.clone(),
                    BudgetActivity::Operation,
                    reserved,
                    fingerprint.clone(),
                ),
                (
                    group.clone(),
                    BudgetActivity::Child,
                    BudgetCost {
                        child_calls: 1,
                        ..Default::default()
                    },
                    "b".repeat(64),
                ),
            ] {
                let req = BudgetRequest {
                    operation_id: operation,
                    fingerprint,
                    reserve: cost,
                    depth: 1,
                    activity,
                    unbounded_tokens: false,
                };
                let BudgetDecision::Granted(held) = state.reserve(&spec, &req).await.unwrap()
                else {
                    panic!("new claim")
                };
                if id == "z-floor" && activity == BudgetActivity::Child {
                    delayed = Some(held);
                } else {
                    assert!(matches!(
                        state.claim(&held).await.unwrap(),
                        BudgetClaim::Dispatch
                    ))
                }
            }
            scopes.push(scope);
        }
        recovery
            .note_model_attempt(ModelReconciliationTarget {
                ticket,
                reserved,
                unbounded_tokens: false,
                evidence_accepted: false,
                unmetered: false,
                physical_receipts: Vec::new(),
            })
            .await
            .unwrap();
        let cancellation = CancelledChildModel {
            root,
            child,
            ledger_root: root_id.clone(),
            checkpoint: cp,
            receipt: receipt.clone(),
            group_epoch: 0,
        };
        assert!(
            a.settle_cancelled_child_model(&lease, cancellation.clone())
                .await
                .is_err()
        );
        recovery
            .accept_model_command(receipt, true, Some("provider-evidence"))
            .await
            .unwrap();
        let mut forged = cancellation.clone();
        forged.group_epoch = 1;
        assert!(
            b.settle_cancelled_child_model(&lease, forged)
                .await
                .is_err()
        );
        // The second floor's group has not been dispatched. All changes,
        // including the first floor and child status, must roll back.
        let mut before = vec![];
        for scope in &scopes {
            before.push(b.inspect(scope).await.unwrap().unwrap());
        }
        assert!(
            a.settle_cancelled_child_model(&lease, cancellation.clone())
                .await
                .is_err()
        );
        for (scope, before) in scopes.iter().zip(&before) {
            assert_eq!(&b.inspect(scope).await.unwrap().unwrap(), before);
        }
        assert_eq!(
            b.attached_recovery_child(&root_id, &ctx.run_id)
                .await
                .unwrap()
                .status,
            "paused"
        );
        assert!(matches!(
            state.claim(&delayed.unwrap()).await.unwrap(),
            BudgetClaim::Dispatch
        ));
        let foreign = b
            .acquire_lease(
                format!("{prefix}-foreign"),
                "other".into(),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert!(
            b.settle_cancelled_child_model(&foreign, cancellation.clone())
                .await
                .is_err()
        );
        let mut wrong = cancellation.clone();
        if let ModelReconciliationResult::Completed { response } = &mut wrong.receipt.result {
            response.input_tokens = 4;
        }
        assert!(b.settle_cancelled_child_model(&lease, wrong).await.is_err());
        a.settle_cancelled_child_model(&lease, cancellation.clone())
            .await
            .unwrap();
        let mut settled = vec![];
        for scope in &scopes {
            let s = b.inspect(scope).await.unwrap().unwrap();
            assert_eq!(s.used.model_calls, 1);
            assert_eq!(s.used.child_calls, 1);
            assert_eq!(s.used.input_tokens, 3);
            assert_eq!(s.used.output_tokens, 2);
            assert_eq!(s.reserved, BudgetCost::default());
            let page = b
                .budget_operation_page(scope.clone(), String::new(), 64)
                .await
                .unwrap();
            let ops = page["operations"].as_array().unwrap();
            let value = ops.iter().find(|v| v["id"] == model).unwrap();
            assert_eq!(value["recovery_usage"], json!([3, 2]));
            assert!(value.get("fingerprint").is_none());
            assert!(!page.to_string().contains("observed"));
            let one = b
                .budget_operation_page(scope.clone(), String::new(), 1)
                .await
                .unwrap();
            assert_eq!(one["operations"].as_array().unwrap().len(), 1);
            assert!(one["next"].is_string());
            settled.push(s);
        }
        assert_eq!(
            b.attached_recovery_child(&root_id, &ctx.run_id)
                .await
                .unwrap()
                .status,
            "cancelled"
        );
        b.settle_cancelled_child_model(&lease, cancellation.clone())
            .await
            .unwrap();
        for (scope, expected) in scopes.iter().zip(&settled) {
            assert_eq!(&a.inspect(scope).await.unwrap().unwrap(), expected);
        }
        let page = b.budget_page("", 1).await.unwrap();
        assert_eq!(page.ledgers.len(), 1);
        assert!(page.next.is_some());
        a.release_lease(&lease).await.unwrap();
        assert!(
            b.settle_cancelled_child_model(&lease, cancellation)
                .await
                .is_err()
        );
        b.release_lease(&foreign).await.unwrap();
    }
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL native database"]
    async fn postgres_cancelled_model() {
        model_contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }
    #[tokio::test]
    #[ignore = "requires disposable MySQL native database"]
    async fn mysql_cancelled_model() {
        model_contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }
}
