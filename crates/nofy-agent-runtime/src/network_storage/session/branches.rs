use super::*;
use std::collections::BTreeSet;
impl NetworkRuntimeCore {
    async fn branch_source(
        &self,
        tx: &mut NativeTransaction<'_>,
        source: &ForkSource,
    ) -> Result<(crate::history::ExecutionRecord, SessionBinding), Error> {
        bounded_name(&source.source_session_id)?;
        bounded_name(&source.source_run_id)?;
        let b = self
            .lock_session(tx, &source.source_session_id)
            .await?
            .ok_or_else(|| invalid("fork source session missing"))?;
        if b.profile.revision != exact_session_revision(&source.expected_source_session_revision)? {
            return Err(invalid("fork source session revision changed"));
        }
        self.branch_source_for_binding(tx, source, b).await
    }

    async fn branch_source_for_binding(
        &self,
        tx: &mut NativeTransaction<'_>,
        source: &ForkSource,
        b: SessionBinding,
    ) -> Result<(crate::history::ExecutionRecord, SessionBinding), Error> {
        let job = self
            .read_job(tx, &source.source_run_id, false)
            .await?
            .ok_or_else(|| invalid("fork source turn missing"))?;
        self.verify_session_member(tx, &b, &job).await?;
        let row = self
            .read_run(tx, &source.source_run_id, false)
            .await?
            .ok_or_else(|| invalid("fork source run missing"))?;
        let record = row.record;
        let proof = SavedJobSubmission {
            submission: job.submission.clone(),
        }
        .proof()?;
        if record.outcome.as_ref().is_some_and(|outcome| {
            let state = match outcome {
                crate::RunOutcome::Completed { state, .. }
                | crate::RunOutcome::Paused { state, .. }
                | crate::RunOutcome::Cancelled { state }
                | crate::RunOutcome::BudgetExceeded { state } => state,
            };
            state.input_progress.initial.as_ref() != Some(&proof)
        }) || job.status != JobStatus::Closed
            || record.error.is_some()
            || !record.snapshot.is_agent()
            || record.run_id != source.source_run_id
            || record.thread_id != b.session.thread_id
            || record.submission.as_ref() != Some(&job.digest)
            || source.expected_source_revision != 0
            || record
                .outcome
                .as_ref()
                .is_none_or(|o| !stored_run_outcome_status_matches(o, &record.status))
            || row.thread != b.thread_key
            || job.submission.thread_key() != b.thread_key
        {
            return Err(invalid(
                "fork requires a closed Agent turn belonging to source session",
            ));
        }
        Ok((record, b))
    }

    pub(in crate::network_storage) async fn verify_inherited_media(
        &self,
        tx: &mut NativeTransaction<'_>,
        reader: &ProgramJobRecord,
        origin: &ProgramJobRecord,
        reference: &crate::media::MediaReference,
    ) -> Result<(), Error> {
        if self
            .inherited_media_candidate(tx, reader, origin, reference, None)
            .await?
        {
            Ok(())
        } else {
            Err(invalid(
                "media source is outside the reader's branch lineage",
            ))
        }
    }

    pub(in crate::network_storage) async fn inherited_media_candidate(
        &self,
        tx: &mut NativeTransaction<'_>,
        reader: &ProgramJobRecord,
        origin: &ProgramJobRecord,
        reference: &crate::media::MediaReference,
        required_view: Option<(usize, &str)>,
    ) -> Result<bool, Error> {
        let outside = || invalid("media source is outside the reader's branch lineage");
        let Some(mut target) = self
            .session_on_thread(tx, &reader.submission.thread_key())
            .await?
        else {
            return Ok(false);
        };
        self.verify_session_member(tx, &target, reader).await?;
        let mut visited = BTreeSet::new();
        for _ in 0..128 {
            if !visited.insert(target.session.id.clone()) {
                return Err(outside());
            }
            let Some(branch) = target.branch.as_ref() else {
                return Ok(false);
            };
            // Ancestor execution and branch receipts are immutable. Do not
            // accumulate foreign thread writer locks while holding reader lease.
            let parent = self
                .session_by_id(tx, &branch.parent_session_id)
                .await?
                .ok_or_else(outside)?;
            let command = self
                .read_session_operation(tx, &branch.command_id, false)
                .await?
                .ok_or_else(outside)?;
            let fork = ForkSource {
                source_session_id: parent.session.id.clone(),
                source_run_id: branch.source_run_id.clone(),
                expected_source_session_revision: parent.profile.revision.to_string(),
                expected_source_revision: branch.source_revision,
                through_message: Some(branch.through_message),
            };
            let (record, parent) = self.branch_source_for_binding(tx, &fork, parent).await?;
            let prep = command
                .prepared
                .as_ref()
                .and_then(|p| p.branch.as_ref())
                .ok_or_else(outside)?;
            if required_view.is_some()
                && !branch_media_references(&prep.messages)?
                    .iter()
                    .any(|r| r == reference)
            {
                return Ok(false);
            }
            verify_branch_media_prefix(&target, &command, &record, reference)?;
            if parent.thread_key == origin.submission.thread_key() {
                let fork_job = self
                    .read_job(tx, &branch.source_run_id, false)
                    .await?
                    .ok_or_else(outside)?;
                self.verify_session_member(tx, &parent, origin).await?;
                if origin.sequence == fork_job.sequence
                    && let Some((index, digest)) = required_view
                {
                    let Some(view) = prep.messages.get(index) else {
                        return Ok(false);
                    };
                    if crate::system::content_digest(view)? != digest {
                        return Ok(false);
                    }
                }
                return Ok(origin.sequence <= fork_job.sequence);
            }
            target = parent;
        }
        Err(outside())
    }

    pub async fn prepare_session_branch(
        &self,
        source: ForkSource,
        target: &ExecutionSubmission,
        composition: String,
        request: &ManagedRunRequest,
    ) -> Result<SessionBranchSeed, Error> {
        target.validate()?;
        if target.thread_id != request.thread_id
            || target.run_id != request.run_id
            || target.composition_digest != digest_key(&composition)
        {
            return Err(invalid("fork target preparation changed"));
        }
        let mut tx = self.begin().await?;
        let (record, b) = self.branch_source(&mut tx, &source).await?;
        if request.thread_id == b.session.thread_id
            || request.system != b.session.system
            || !target.snapshot.is_agent()
            || target.snapshot.name() != record.snapshot.name()
        {
            return Err(Error::Composition(
                "fork target must use a new thread and an Agent program in source session system"
                    .into(),
            ));
        }
        let messages = branch_history(&record, source.through_message)?;
        let seed = SessionBranchSeed {
            source,
            execution_digest: content_digest(&record)?,
            composition,
            messages,
            policy: b.profile.policy,
        };
        tx.commit().await?;
        Ok(seed)
    }
    async fn lineage_root(
        &self,
        tx: &mut NativeTransaction<'_>,
        session: &str,
    ) -> Result<(String, usize), Error> {
        let mut current = session.to_owned();
        let mut visited = BTreeSet::new();
        for depth in 0..=128 {
            if !visited.insert(current.clone()) {
                return Err(invalid("session lineage contains a cycle"));
            }
            let b = self
                .session_by_id(tx, &current)
                .await?
                .ok_or_else(|| invalid("session lineage missing"))?;
            if let Some(branch) = b.branch {
                current = branch.parent_session_id;
            } else {
                return Ok((current, depth));
            }
        }
        Err(invalid("session lineage exceeds supported depth (128)"))
    }
    pub(super) async fn install_branch(
        &self,
        tx: &mut NativeTransaction<'_>,
        seed: &SessionBranchSeed,
        prep: &SessionStartPreparation,
        id: &str,
        command: &str,
        now: u64,
    ) -> Result<SessionBranch, Error> {
        let (_, depth) = self
            .lineage_root(tx, &seed.source.source_session_id)
            .await?;
        if depth >= 128 {
            return Err(invalid("session branch depth limit reached"));
        }
        let (source, b) = self.branch_source(tx, &seed.source).await?;
        if content_digest(&source)? != seed.execution_digest
            || encode(&branch_history(&source, seed.source.through_message)?)?
                != encode(&seed.messages)?
            || encode(&b.profile.policy)? != encode(&seed.policy)?
            || encode(&prep.policy)? != encode(&seed.policy)?
            || prep.request.thread_id == b.session.thread_id
            || prep.request.system != b.session.system
            || prep.submission.snapshot.name() != source.snapshot.name()
            || !prep.submission.snapshot.is_agent()
            || prep.submission.composition_digest != digest_key(&seed.composition)
        {
            return Err(invalid("fork source or target changed during preparation"));
        }
        let refs = branch_media_references(&seed.messages)?;
        if !refs.is_empty() {
            let fork = self
                .read_job(tx, &seed.source.source_run_id, false)
                .await?
                .ok_or_else(|| invalid("branch source job missing"))?;
            for reference in &refs {
                let stage = self.read_media_source(tx, reference.id()).await?;
                let original = self
                    .read_job(tx, stage.ticket().origin().root_run_id(), false)
                    .await?
                    .ok_or_else(|| invalid("branch media source missing"))?;
                if original.status != JobStatus::Closed {
                    return Err(invalid("branch media source job is not closed"));
                }
                if let Some(peer) = self
                    .historical_root_peer_media_for(tx, &fork, reference, Some(&seed.messages))
                    .await?
                {
                    peer.record.verify_source(&stage, &peer.delivery)?;
                    let original_delivery = match stage.ticket().origin() {
                        crate::media::MediaSourceOrigin::Mailbox(origin) => Some(
                            crate::network_storage::mailbox::media_delivery(self, tx, origin)
                                .await?,
                        ),
                        _ => None,
                    };
                    crate::media::verify_peer_original_source(
                        self.authority_identity(),
                        &original,
                        &stage,
                        reference,
                        original_delivery.as_ref(),
                    )?;
                    if !peer.inherited {
                        self.verify_session_member(tx, &b, &peer.recipient_job)
                            .await?;
                    }
                    continue;
                }
                match stage.ticket().origin() {
                    crate::media::MediaSourceOrigin::Job(_) => {
                        crate::media::verify_published_job_source(
                            self.authority_identity(),
                            &original,
                            &stage,
                            reference,
                        )?;
                    }
                    crate::media::MediaSourceOrigin::Mailbox(origin) => {
                        let delivery =
                            crate::network_storage::mailbox::media_delivery(self, tx, origin)
                                .await?;
                        crate::media::verify_published_mailbox_source(
                            self.authority_identity(),
                            &original,
                            &stage,
                            &delivery,
                            reference,
                        )?;
                    }
                    crate::media::MediaSourceOrigin::Tool(_) => {
                        crate::media::verify_published_tool_source(
                            self.authority_identity(),
                            &original,
                            &stage,
                            reference,
                        )?;
                    }
                }
                if original.submission.thread_key() == b.thread_key {
                    self.verify_session_member(tx, &b, &original).await?;
                    if original.sequence > fork.sequence {
                        return Err(invalid("branch media source is newer than the fork"));
                    }
                } else {
                    self.verify_inherited_media(tx, &fork, &original, reference)
                        .await?;
                }
            }
        }
        let key = prep.submission.thread_key();
        if self.load_checkpoint(tx, &key, true).await?.is_some()
            || self.job_on_thread(tx, &key, false).await?.is_some()
            || self.session_on_thread(tx, &key).await?.is_some()
        {
            return Err(invalid("fork target thread already used"));
        }
        let stmt = self.query(
            "SELECT COUNT(*) FROM nofy_runtime_runs_v1 WHERE thread_hash=$1",
            "SELECT COUNT(*) FROM nofy_runtime_runs_v1 WHERE thread_hash=?",
        );
        let runs: i64 = sqlx::query_scalar(stmt)
            .bind(digest_key(&key))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let stmt = self.query(
            "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE thread_hash=$1",
            "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE thread_hash=?",
        );
        let jobs: i64 = sqlx::query_scalar(stmt)
            .bind(digest_key(&key))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if runs != 0 || jobs != 0 {
            return Err(invalid("fork target thread already used"));
        }
        let cp = Checkpoint {
            version: 1,
            revision: 0,
            composition: seed.composition.clone(),
            state: crate::RunState {
                messages: seed.messages.clone(),
                ..Default::default()
            },
        };
        tx.stage_identity("checkpoint", &key, &cp.composition, None)?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_checkpoints_v1(key_hash,origina",
                "l_key,revision,payload) VALUES($1,$2,0,$3)",
            ),
            concat!(
                "INSERT INTO nofy_runtime_checkpoints_v1(key_hash,origina",
                "l_key,revision,payload) VALUES(?,?,0,?)",
            ),
        );
        sqlx::query(stmt)
            .bind(digest_key(&key))
            .bind(&key)
            .bind(encode(&cp)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(SessionBranch {
            protocol: "nofy.session-branch/v1".into(),
            session_id: id.into(),
            parent_session_id: seed.source.source_session_id.clone(),
            source_run_id: seed.source.source_run_id.clone(),
            source_revision: seed.source.expected_source_revision,
            through_message: seed.messages.len(),
            source_execution_digest: seed.execution_digest.clone(),
            seed_digest: content_digest(&cp)?,
            command_id: command.into(),
            root_run_id: prep.request.run_id.clone(),
            created_at_ms: now,
        })
    }
    pub async fn session_tree(&self, id: &str) -> Result<serde_json::Value, Error> {
        bounded_name(id)?;
        let mut tx = self.begin().await?;
        let (root, _) = self.lineage_root(&mut tx, id).await?;
        // Only committed immutable ancestry links are followed. No per-root
        // writer locks are accumulated across a lineage query.
        let mut layer = vec![root.clone()];
        let mut seen = BTreeSet::from([root.clone()]);
        let mut result = vec![];
        for _ in 0..128 {
            if layer.is_empty() {
                break;
            }
            let mut children = Vec::new();
            for parent in layer {
                let stmt = self.query(
                    concat!(
                        "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE ",
                        "parent_session_id=$1 ORDER BY session_id COLLATE \"C\" ",
                        "LIMIT 10001",
                    ),
                    concat!(
                        "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE ",
                        "BINARY parent_session_id=BINARY ? ORDER BY session_id ",
                        "LIMIT 10001",
                    ),
                );
                for child in sqlx::query_scalar::<_, String>(stmt)
                    .bind(&parent)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(db_error)?
                {
                    if !seen.insert(child.clone()) || seen.len() > 10001 {
                        return Err(invalid("session tree contains cycle or exceeds capacity"));
                    }
                    let b = self
                        .session_by_id(&mut tx, &child)
                        .await?
                        .ok_or_else(|| invalid("session branch missing"))?;
                    let branch = b.branch.ok_or_else(|| invalid("session lineage changed"))?;
                    if branch.parent_session_id != parent || branch.session_id != child {
                        return Err(invalid("session lineage changed"));
                    }
                    children.push((child, branch));
                }
            }
            children.sort_by(|a, b| a.0.cmp(&b.0));
            layer = children
                .into_iter()
                .map(|(id, branch)| {
                    result.push(branch);
                    id
                })
                .collect();
        }
        tx.commit().await?;
        Ok(
            serde_json::json!({"protocol":"nofy.session-tree/v1","root_session_id":root,"selected_session_id":id,"branches":result,"rewind_effects":"preserved","budget":"each operator-created branch has an independent root; original ledger is unchanged"}),
        )
    }
}
