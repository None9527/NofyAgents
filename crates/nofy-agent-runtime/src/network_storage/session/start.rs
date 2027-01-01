use super::*;

fn operation_identity(op: &SessionOperation) -> Result<String, Error> {
    if op.receipt.operation == "session.turn" {
        content_digest(&("session.turn", &op.receipt.session_id, &op.request))
    } else {
        content_digest(&(&op.receipt.operation, &op.request))
    }
}
fn verify_operation(op: &SessionOperation, id: &str) -> Result<(), Error> {
    let r = &op.receipt;
    bounded_name(id)?;
    bounded_name(&r.session_id)?;
    if r.command_id != id
        || operation_identity(op)? != r.request_digest
        || !matches!(r.phase.as_str(), "prepared" | "applied" | "rejected")
    {
        return Err(invalid("session command identity changed"));
    }
    if let Some(p) = &op.prepared {
        if p.input.request.request_digest != r.request_digest
            || p.input.request.session_id.as_deref() != Some(r.session_id.as_str())
            || r.run_id.as_deref() != Some(p.request.run_id.as_str())
            || p.submission.run_id != p.request.run_id
            || p.submission.thread_id != p.request.thread_id
            || p.submission.input != p.request.input
        {
            return Err(invalid("session start preparation identity changed"));
        }
        if let Some(proposal) = &p.proposal {
            proposal.validate(&p.input)?;
        }
    }
    Ok(())
}
impl NetworkRuntimeCore {
    pub(super) async fn read_session_operation(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
        locked: bool,
    ) -> Result<Option<SessionOperation>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                "SELECT * FROM nofy_runtime_session_ops_v1 WHERE command_hash=$1 FOR UPDATE"
            }
            (NetworkDialect::MySql, true) => {
                "SELECT * FROM nofy_runtime_session_ops_v1 WHERE command_hash=? FOR UPDATE"
            }
            (NetworkDialect::Postgres, false) => {
                "SELECT * FROM nofy_runtime_session_ops_v1 WHERE command_hash=$1"
            }
            (NetworkDialect::MySql, false) => {
                "SELECT * FROM nofy_runtime_session_ops_v1 WHERE command_hash=?"
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(id))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| {
            let op: SessionOperation =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            verify_operation(&op, id)?;
            let r = &op.receipt;
            if row.try_get::<String, _>("command_id").map_err(db_error)? != id
                || row.try_get::<String, _>("session_hash").map_err(db_error)?
                    != digest_key(&r.session_id)
                || row.try_get::<String, _>("session_id").map_err(db_error)? != r.session_id
                || row.try_get::<String, _>("operation").map_err(db_error)? != r.operation
                || row.try_get::<String, _>("phase").map_err(db_error)? != r.phase
                || row
                    .try_get::<Option<String>, _>("run_id")
                    .map_err(db_error)?
                    != r.run_id
                || row
                    .try_get::<Option<String>, _>("run_hash")
                    .map_err(db_error)?
                    != r.run_id.as_deref().map(digest_key)
                || row.try_get::<String, _>("digest").map_err(db_error)? != content_digest(&op)?
            {
                return Err(invalid("stored session operation changed"));
            }
            Ok(op)
        })
        .transpose()
    }
    pub(super) async fn insert_session_operation(
        &self,
        tx: &mut NativeTransaction<'_>,
        op: &SessionOperation,
    ) -> Result<(), Error> {
        let r = &op.receipt;
        verify_operation(op, &r.command_id)?;
        self.guard_reclaimed_session(tx, op).await?;
        if tx.managed() && op.prepared.is_some() {
            tx.stage_declaration("session_operation", &r.command_id, &encode(op)?)?;
        }
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_session_ops_v1(command_hash,com",
                "mand_id,session_hash,session_id,operation,phase,run_hash",
                ",run_id,digest,payload) ",
                "VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON ",
                "CONFLICT(command_hash) DO NOTHING",
            ),
            concat!(
                "INSERT INTO nofy_runtime_session_ops_v1(command_hash,com",
                "mand_id,session_hash,session_id,operation,phase,run_hash",
                ",run_id,digest,payload) VALUES(?,?,?,?,?,?,?,?,?,?) ON ",
                "DUPLICATE KEY UPDATE command_hash=command_hash",
            ),
        );
        sqlx::query(stmt)
            .bind(digest_key(&r.command_id))
            .bind(&r.command_id)
            .bind(digest_key(&r.session_id))
            .bind(&r.session_id)
            .bind(&r.operation)
            .bind(&r.phase)
            .bind(r.run_id.as_deref().map(digest_key))
            .bind(&r.run_id)
            .bind(content_digest(op)?)
            .bind(encode(op)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(())
    }
    async fn update_session_operation(
        &self,
        tx: &mut NativeTransaction<'_>,
        op: &SessionOperation,
    ) -> Result<(), Error> {
        let r = &op.receipt;
        verify_operation(op, &r.command_id)?;
        self.guard_reclaimed_session(tx, op).await?;
        if tx.managed() {
            let old = self
                .read_session_operation(tx, &r.command_id, false)
                .await?
                .ok_or_else(|| invalid("session operation missing"))?;
            let declaration = |o: &SessionOperation| -> Result<Option<String>, Error> {
                o.prepared
                    .as_ref()
                    .map(|p| {
                        encode(&(
                            &p.submission.snapshot,
                            &p.submission.composition_digest,
                            &p.policy,
                        ))
                    })
                    .transpose()
            };
            if declaration(&old)? != declaration(op)? {
                tx.stage_declaration("session_operation", &r.command_id, &encode(op)?)?;
            }
        }
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_session_ops_v1 SET ",
                "phase=$1,digest=$2,payload=$3 WHERE command_hash=$4",
            ),
            concat!(
                "UPDATE nofy_runtime_session_ops_v1 SET ",
                "phase=?,digest=?,payload=? WHERE command_hash=?",
            ),
        );
        sqlx::query(stmt)
            .bind(&r.phase)
            .bind(content_digest(op)?)
            .bind(encode(op)?)
            .bind(digest_key(&r.command_id))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(())
    }
    pub(super) async fn matching_session_operation(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
        digest: &str,
        locked: bool,
    ) -> Result<Option<SessionOperation>, Error> {
        let op = self.read_session_operation(tx, id, locked).await?;
        if op
            .as_ref()
            .is_some_and(|op| op.receipt.request_digest != digest)
        {
            return Err(invalid("session command reused with different request"));
        }
        Ok(op)
    }
    pub async fn replay_session_operation(
        &self,
        id: &str,
        digest: &str,
        terminal_only: bool,
    ) -> Result<Option<SessionReceipt>, Error> {
        let mut tx = self.begin().await?;
        let r = self
            .matching_session_operation(&mut tx, id, digest, false)
            .await?
            .map(|op| op.receipt)
            .filter(|r| !terminal_only || r.phase != "prepared");
        tx.commit().await?;
        Ok(r)
    }
    pub async fn prepare_session_start(
        &self,
        candidate: SessionOperation,
    ) -> Result<SessionOperation, Error> {
        let r = &candidate.receipt;
        verify_operation(&candidate, &r.command_id)?;
        let p = candidate
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("start preparation missing"))?;
        if r.phase != "prepared"
            || !matches!(
                r.operation.as_str(),
                "session.start" | "session.fork" | "session.rewind"
            )
            || p.proposal.is_some()
            || p.input.phase != policy::Phase::Create
            || r.session.is_some()
            || r.error.is_some()
            || r.session_revision.is_some()
            || r.policy_revision.is_some()
            || candidate.turn_submission_digest.is_some()
        {
            return Err(invalid("invalid native session start preparation"));
        }
        let request: SessionStart = if let Some(seed) = &p.branch {
            let branch: SessionFork = serde_json::from_value(candidate.request.clone())
                .map_err(|_| invalid("bad session branch request"))?;
            let expected_op = if seed.source.through_message.is_some() {
                "session.rewind"
            } else {
                "session.fork"
            };
            if r.operation != expected_op
                || content_digest(&branch.source)? != content_digest(&seed.source)?
                || encode(&p.policy)? != encode(&seed.policy)?
                || p.submission.composition_digest != digest_key(&seed.composition)
            {
                return Err(invalid("session branch preparation identity changed"));
            }
            branch.start
        } else {
            if r.operation != "session.start" {
                return Err(invalid("session branch seed missing"));
            }
            serde_json::from_value(candidate.request.clone())
                .map_err(|_| invalid("bad session start request"))?
        };
        let managed: ManagedRunRequest = decode(&request.request_json)?;
        p.submission.validate()?;
        validate_session_labels(&request.labels)?;
        let snapshot = policy::agent_snapshot(&p.submission.snapshot)
            .ok_or_else(|| invalid("session start requires Agent"))?;
        if request.command_id != r.command_id
            || request.session_id != r.session_id
            || managed_request_digest(&managed)? != managed_request_digest(&p.request)?
            || encode(&request.labels)? != encode(&p.input.request.labels)?
            || (p.branch.is_none()
                && encode(&p.policy)?
                    != encode(&policy::Frozen::from_snapshot(snapshot, &managed.release)?)?)
        {
            return Err(invalid("session start source identity changed"));
        }
        let mut tx = self.begin().await?;
        self.insert_session_operation(&mut tx, &candidate).await?;
        let op = self
            .matching_session_operation(&mut tx, &r.command_id, &r.request_digest, true)
            .await?
            .ok_or_else(|| invalid("session start intent missing"))?;
        tx.commit().await?;
        Ok(op)
    }
    pub async fn save_session_start_proposal(
        &self,
        id: &str,
        digest: &str,
        proposal: policy::Proposal,
    ) -> Result<SessionOperation, Error> {
        let mut tx = self.begin().await?;
        let mut op = self
            .matching_session_operation(&mut tx, id, digest, true)
            .await?
            .ok_or_else(|| invalid("session start intent missing"))?;
        if op.receipt.phase == "prepared" {
            let p = op
                .prepared
                .as_mut()
                .ok_or_else(|| invalid("start preparation missing"))?;
            if p.proposal.is_none() {
                proposal.validate(&p.input)?;
                p.proposal = Some(proposal);
                self.update_session_operation(&mut tx, &op).await?;
            }
        }
        tx.commit().await?;
        Ok(op)
    }
    pub async fn reject_session_start(
        &self,
        id: &str,
        digest: &str,
        code: &str,
        message: &str,
    ) -> Result<SessionReceipt, Error> {
        let mut tx = self.begin().await?;
        let mut op = self
            .matching_session_operation(&mut tx, id, digest, true)
            .await?
            .ok_or_else(|| invalid("session start intent missing"))?;
        if op.receipt.phase == "prepared" {
            op.receipt.phase = "rejected".into();
            op.receipt.error = Some(SessionError {
                code: code.into(),
                message: message.into(),
            });
            self.update_session_operation(&mut tx, &op).await?;
        }
        tx.commit().await?;
        Ok(op.receipt)
    }
    pub async fn apply_session_start(
        &self,
        lease: &Lease,
        id: &str,
        digest: &str,
    ) -> Result<SessionReceipt, Error> {
        let mut tx = self.begin().await?;
        let initial = self
            .matching_session_operation(&mut tx, id, digest, false)
            .await?
            .ok_or_else(|| invalid("session start intent missing"))?;
        if initial.receipt.phase != "prepared" {
            tx.commit().await?;
            return Ok(initial.receipt);
        }
        self.check_lease(&mut tx, lease).await?;
        let original = initial
            .prepared
            .as_ref()
            .ok_or_else(|| invalid("start preparation missing"))?;
        if original.submission.thread_key() != lease.key() {
            return Err(invalid("session start lease changed"));
        }
        let thread = self
            .lock_thread(&mut tx, lease.key(), true)
            .await?
            .ok_or_else(|| invalid("session thread missing"))?;
        let mut op = self
            .matching_session_operation(&mut tx, id, digest, true)
            .await?
            .ok_or_else(|| invalid("session intent disappeared"))?;
        if op.receipt.phase != "prepared" {
            tx.commit().await?;
            return Ok(op.receipt);
        }
        let p = op
            .prepared
            .clone()
            .ok_or_else(|| invalid("missing start preparation"))?;
        let proposal = p
            .proposal
            .clone()
            .filter(|p| p.decision == policy::Decision::Allow)
            .ok_or_else(|| invalid("session start requires allow decision"))?;
        if p.submission.thread_key() != lease.key()
            || thread.abandoned.is_some()
            || self
                .session_by_id(&mut tx, &op.receipt.session_id)
                .await?
                .is_some()
            || self
                .session_on_thread(&mut tx, lease.key())
                .await?
                .is_some()
            || self
                .read_job(&mut tx, &p.request.run_id, false)
                .await?
                .is_some()
        {
            return Err(session_conflict(
                "session or first root already exists, or thread not open",
            ));
        }
        let now = u64::try_from(self.now(&mut tx).await?)
            .map_err(|_| invalid("negative database time"))?;
        let branch = if let Some(seed) = &p.branch {
            Some(
                self.install_branch(&mut tx, seed, &p, &op.receipt.session_id, id, now)
                    .await?,
            )
        } else {
            None
        };
        p.submission.require_unbound_resource_root()?;
        let digest = managed_request_digest(&p.request)?;
        let job = self
            .enqueue_job_in_tx(
                &mut tx,
                p.submission.clone(),
                Some((&p.request, &digest)),
                false,
            )
            .await?;
        let binding = self
            .enroll_session_binding(
                &mut tx,
                lease,
                &op.receipt.session_id,
                &job,
                &p.request,
                p.policy.clone(),
                p.input.clone(),
                proposal,
                branch,
                now,
            )
            .await?;
        op.receipt.phase = "applied".into();
        op.receipt.session_revision = Some(binding.profile.revision.to_string());
        op.receipt.policy_revision = Some(binding.profile.policy_revision.to_string());
        op.receipt.session = Some(self.session_state_in_tx(&mut tx, &binding).await?);
        self.update_session_operation(&mut tx, &op).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(op.receipt)
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enroll_session_binding(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        id: &str,
        job: &ProgramJobRecord,
        managed: &ManagedRunRequest,
        policy: Option<policy::Frozen>,
        input: policy::Input,
        proposal: policy::Proposal,
        branch: Option<SessionBranch>,
        now: u64,
    ) -> Result<SessionBinding, Error> {
        bounded_name(id)?;
        let key = job.submission.thread_key();
        let root = &job.submission.run_id;
        if key != lease.key()
            || root != &managed.run_id
            || !job.submission.snapshot.is_agent()
            || matches!(job.status, JobStatus::Cancelled | JobStatus::Abandoned)
        {
            return Err(invalid("invalid session origin"));
        }
        let a = self.query(
            "SELECT COUNT(*) FROM nofy_runtime_runs_v1 WHERE thread_hash=$1 AND run_hash<>$2",
            "SELECT COUNT(*) FROM nofy_runtime_runs_v1 WHERE thread_hash=? AND run_hash<>?",
        );
        let conflicts: i64 = sqlx::query_scalar(a)
            .bind(digest_key(&key))
            .bind(digest_key(root))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let a = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=$1 AND job_seq<$2 AND status<>'cancelled'",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=? AND job_seq<? AND status<>'cancelled'",
            ),
        );
        let earlier: i64 = sqlx::query_scalar(a)
            .bind(digest_key(&key))
            .bind(db_integer(job.sequence)?)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if conflicts != 0 || earlier != 0 {
            return Err(invalid(
                "existing run budgets cannot be merged into a session",
            ));
        }
        proposal.validate(&input)?;
        if proposal.decision != policy::Decision::Allow {
            return Err(invalid("session enrollment denied"));
        }
        let mut profile = SessionProfile::new(id, policy, input.request.labels.clone());
        profile.display_name = proposal.display_name.clone();
        let s = SessionRecord {
            protocol: "nofy.session/v1".into(),
            id: id.into(),
            root_run_id: root.clone(),
            budget_root_run_id: root.clone(),
            agent_name: job.submission.snapshot.name().into(),
            thread_id: job.submission.thread_id.clone(),
            system: managed.system.clone(),
            program: managed.program.clone(),
            release: managed.release.clone(),
            pin_mode: SessionPinMode::FollowActive,
            created_at_ms: now,
        };
        let b = SessionBinding {
            session: s,
            thread_key: key,
            submission_digest: job.digest.clone(),
            composition_digest: job.submission.composition_digest.clone(),
            snapshot_digest: content_digest(&job.submission.snapshot)?,
            profile,
            branch,
        };
        self.insert_session(tx, &b).await?;
        self.record_session_member(tx, &b, job, now).await?;
        self.save_admission_intent(
            tx,
            &SessionAdmissionIntent {
                session_id: id.into(),
                run_id: root.clone(),
                job_digest: job.digest.clone(),
                policy_revision: 0,
                policy: b.profile.policy.clone(),
                input,
                proposal: Some(proposal),
                evaluation_error: None,
            },
        )
        .await?;
        let stmt = self.query(
            concat!(
                "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=$1 AND run_hash<>$2 AND status NOT ",
                "IN('closed','cancelled','abandoned') ORDER BY job_seq",
            ),
            concat!(
                "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=? AND run_hash<>? AND status NOT ",
                "IN('closed','cancelled','abandoned') ORDER BY job_seq",
            ),
        );
        let runs = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(&b.thread_key))
            .bind(digest_key(root))
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        for run in runs {
            let pending = self
                .read_job(tx, &run, false)
                .await?
                .ok_or_else(|| invalid("session queued job missing"))?;
            self.enqueue_session_intent(tx, &pending, now).await?;
        }
        self.finish_session_idle(tx, &b.thread_key, now).await?;
        self.session_by_id(tx, id)
            .await?
            .ok_or_else(|| invalid("session enrollment disappeared"))
    }
}
