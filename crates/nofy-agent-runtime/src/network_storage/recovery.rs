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
        let stmt=self.query("SELECT original_key,root_hash,root_id,child_hash,child_id,call_id,digest,payload,rejection FROM nofy_runtime_reconciliations_v1 WHERE key_hash=$1","SELECT original_key,root_hash,root_id,child_hash,child_id,call_id,digest,payload,rejection FROM nofy_runtime_reconciliations_v1 WHERE key_hash=?");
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
            let stmt=self.query("INSERT INTO nofy_runtime_reconciliations_v1(key_hash,original_key,root_hash,root_id,child_hash,child_id,call_id,digest,payload) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)","INSERT INTO nofy_runtime_reconciliations_v1(key_hash,original_key,root_hash,root_id,child_hash,child_id,call_id,digest,payload) VALUES(?,?,?,?,?,?,?,?,?)");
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
        let stmt=self.query("UPDATE nofy_runtime_reconciliations_v1 SET rejection=$1 WHERE key_hash=$2 AND root_hash=$3","UPDATE nofy_runtime_reconciliations_v1 SET rejection=? WHERE key_hash=? AND root_hash=?");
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
        let stmt=self.query("SELECT address_key,root_id FROM nofy_runtime_commands_v1 WHERE kind='cancel' AND address_hash=$1 AND command_seq=$2 AND acknowledged=0","SELECT address_key,root_id FROM nofy_runtime_commands_v1 WHERE kind='cancel' AND address_hash=? AND command_seq=? AND acknowledged=0");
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
        let stmt=self.query("SELECT child_id FROM nofy_runtime_children_v1 WHERE root_hash=$1 AND mode='attached' AND COALESCE(kind,'agent') IN('agent','tool_program') AND child_id COLLATE \"C\">$2 ORDER BY child_id COLLATE \"C\" LIMIT $3","SELECT child_id FROM nofy_runtime_children_v1 WHERE root_hash=? AND mode='attached' AND COALESCE(kind,'agent') IN('agent','tool_program') AND BINARY child_id>BINARY ? ORDER BY BINARY child_id LIMIT ?");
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
