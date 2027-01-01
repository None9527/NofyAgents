//! The prepare record survives a lost connection; dispatch waits for one commit.
use super::commands::Operation;
#[cfg(feature = "sqlite")]
use super::commands::{SessionError, operation, previous, save_operation};
use super::*;

pub use crate::runtime_contract::SessionStart;

pub(in crate::supervisor::jobs::managed::sessions) use crate::runtime_contract::SessionStartPreparation as Prepared;

fn start_hash(command: &SessionStart) -> Result<(serde_json::Value, String), Error> {
    bounded_name(&command.session_id)?;
    bounded_name(&command.command_id)?;
    labels(&command.labels)?;
    let value = serde_json::to_value(command).map_err(receipt_error)?;
    let hash = content_digest(&("session.start", &value))?;
    Ok((value, hash))
}

fn branch_identity(
    command: &SessionStart,
    branch: Option<&super::super::branches::ForkSource>,
) -> Result<(serde_json::Value, String), Error> {
    let (body, hash) = start_hash(command)?;
    if let Some(branch) = branch {
        let operation = if branch.through_message.is_some() {
            "session.rewind"
        } else {
            "session.fork"
        };
        let body = serde_json::json!({"start": body, "source": branch});
        let hash = content_digest(&(operation, &body))?;
        Ok((body, hash))
    } else {
        Ok((body, hash))
    }
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub async fn replay_session_fork(
        &self,
        command: &super::super::branches::SessionFork,
    ) -> Result<Option<SessionReceipt>, Error> {
        let (_, hash) = branch_identity(&command.start, Some(&command.source))?;
        self.store
            .replay_session_operation(&command.start.command_id, &hash, true)
            .await
    }

    pub async fn replay_session_start(
        &self,
        command: &SessionStart,
    ) -> Result<Option<SessionReceipt>, Error> {
        let (_, hash) = start_hash(command)?;
        self.store
            .replay_session_operation(&command.command_id, &hash, true)
            .await
    }

    pub async fn start_session(
        &self,
        command: SessionStart,
        system: &CompiledSystem,
    ) -> Result<SessionReceipt, Error> {
        self.start_session_branch(command, system, None).await
    }

    pub(in crate::supervisor::jobs::managed::sessions) async fn start_session_branch(
        &self,
        command: SessionStart,
        system: &CompiledSystem,
        branch: Option<super::super::branches::ForkSource>,
    ) -> Result<SessionReceipt, Error> {
        let (body, hash) = branch_identity(&command, branch.as_ref())?;
        let old = self
            .store
            .replay_session_operation(&command.command_id, &hash, true)
            .await?;
        if let Some(old) = old {
            return Ok(old);
        }
        let request: ManagedRunRequest = serde_json::from_str(&command.request_json)
            .map_err(|e| Error::Composition(e.to_string()))?;
        request_digest(&request)?;
        if request.system != system.bundle.document.name || request.release != system.bundle.digest
        {
            return Err(Error::Composition(
                "session start release/system mismatch".into(),
            ));
        }
        let source = system.clone();
        let name = request.program.clone();
        let parameters = request.parameters.clone();
        let program =
            tokio::task::spawn_blocking(move || source.program_with_parameters(&name, parameters))
                .await
                .map_err(|e| Error::Checkpoint(e.to_string()))??;
        let submission = ProgramSubmission::for_program(
            &program,
            &request.thread_id,
            &request.run_id,
            request.input.clone(),
        )?;
        let snapshot = policy::agent_snapshot(&submission.snapshot)
            .ok_or_else(|| Error::Composition("session start requires an Agent program".into()))?;
        let branch = if let Some(branch) = branch {
            Some(
                self.store
                    .prepare_session_branch(
                        branch,
                        &submission,
                        program.composition_identity().to_owned(),
                        &request,
                    )
                    .await?,
            )
        } else {
            None
        };
        if let Some(seed) = &branch {
            // Pure capability & provider-native history check runs outside SQLite.
            check_agent_history_compatibility(&seed.messages, &program.agent).await?;
        }
        let frozen = if let Some(branch) = &branch {
            branch.policy.clone()
        } else {
            policy::Frozen::from_snapshot(snapshot, &request.release)?
        };
        let input = make_input(
            policy::Phase::Create,
            None,
            None,
            Some(command.session_id.clone()),
            hash.clone(),
            command.labels.clone(),
            self.store.session_now_ms().await?,
        );
        let candidate = Operation {
            receipt: SessionReceipt {
                session_id: command.session_id.clone(),
                command_id: command.command_id.clone(),
                operation: if branch
                    .as_ref()
                    .is_some_and(|b| b.source.through_message.is_some())
                {
                    "session.rewind"
                } else if branch.is_some() {
                    "session.fork"
                } else {
                    "session.start"
                }
                .into(),
                request_digest: hash.clone(),
                phase: "prepared".into(),
                session_revision: None,
                policy_revision: None,
                session: None,
                run_id: Some(request.run_id.clone()),
                error: None,
            },
            request: body,
            prepared: Some(Prepared {
                request,
                submission,
                policy: frozen,
                input,
                proposal: None,
                branch,
            }),
            turn_submission_digest: None,
        };
        let mut op = self.store.prepare_session_start(candidate).await?;
        if op.receipt.phase != "prepared" {
            return Ok(op.receipt);
        }
        let prepared = op
            .prepared
            .as_mut()
            .ok_or_else(|| Error::Checkpoint("start preparation missing".into()))?;
        if prepared.proposal.is_none() {
            match self
                .evaluate_policy(prepared.policy.as_ref(), prepared.input.clone(), None)
                .await
            {
                Ok(p) => prepared.proposal = Some(p),
                Err(Error::Composition(ref message)) if message.starts_with("policy_invalid:") => {
                    // Invalid output is a terminal validation failure, not a
                    // policy Decision::Deny. Keep the precise command receipt.
                    return self
                        .store
                        .reject_session_start(
                            &command.command_id,
                            &hash,
                            "policy_invalid",
                            &policy::diagnostic(message),
                        )
                        .await;
                }
                Err(Error::PolicyEvaluation {
                    safe_to_retry: false,
                    ..
                }) => {
                    // Do not repeat an evaluator whose effect cannot be
                    // established. Admission was not granted; the outcome
                    // of the attempted external evaluation is unconfirmed.
                    return self
                        .store
                        .reject_session_start(
                            &command.command_id,
                            &hash,
                            "policy_evaluation_unconfirmed",
                            "policy evaluator outcome is unconfirmed; inspect original command",
                        )
                        .await;
                }
                // Pure transient/restore errors preserve the prepared intent.
                Err(error) => return Err(error),
            }
            let proposal = prepared
                .proposal
                .clone()
                .ok_or_else(|| policy::invalid("missing create proposal"))?;
            op = self
                .store
                .save_session_start_proposal(&command.command_id, &hash, proposal)
                .await?;
        }
        if op.receipt.phase != "prepared" {
            return Ok(op.receipt);
        }
        let p = op
            .prepared
            .as_ref()
            .ok_or_else(|| Error::Checkpoint("start preparation missing".into()))?;
        if p.proposal
            .as_ref()
            .is_none_or(|p| p.decision != policy::Decision::Allow)
        {
            return self
                .store
                .reject_session_start(
                    &command.command_id,
                    &hash,
                    "policy_rejected",
                    p.proposal
                        .as_ref()
                        .map_or("missing decision", |p| p.reason.as_str()),
                )
                .await;
        }
        let lease = self
            .store
            .acquire_lease(
                p.submission.thread_key(),
                nofy_tool::protocol::ToolCallId::new_v7().to_string(),
                self.ttl,
            )
            .await?;
        let result = self
            .store
            .apply_session_start(&lease, &command.command_id, &hash)
            .await;
        if let Err(error) = self.store.release_lease(&lease).await {
            // A lease cleanup failure cannot reverse an already committed
            // session receipt. Expiration/fencing remains authoritative.
            eprintln!("session start lease cleanup failed: {error}");
        }
        match result {
            Ok(receipt) => Ok(receipt),
            Err(error) => {
                // An acknowledgement may have been lost after apply. Always
                // check the original command rather than fabricating a reject.
                if let Ok(Some(receipt)) = self
                    .store
                    .replay_session_operation(&command.command_id, &hash, true)
                    .await
                {
                    return Ok(receipt);
                }
                if matches!(&error, Error::Storage(failure)
                    if failure.kind == crate::StorageFailureKind::Conflict)
                {
                    return self
                        .store
                        .reject_session_start(
                            &command.command_id,
                            &hash,
                            "conflict",
                            &error.to_string(),
                        )
                        .await;
                }
                // Leave prepared for reconciliation/safe exact retry.
                Err(error)
            }
        }
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub(in crate::supervisor::jobs::managed::sessions) async fn prepare_session_start_native(
        &self,
        candidate: Operation,
    ) -> Result<Operation, Error> {
        let p = candidate
            .prepared
            .as_ref()
            .ok_or_else(|| Error::Checkpoint("missing session start preparation".into()))?;
        let hash = content_digest(&(&candidate.receipt.operation, &candidate.request))?;
        if candidate.receipt.phase != "prepared"
            || p.proposal.is_some()
            || hash != candidate.receipt.request_digest
            || p.input.request.request_digest != hash
            || p.input.request.session_id.as_deref() != Some(&candidate.receipt.session_id)
            || candidate.receipt.run_id.as_deref() != Some(&p.request.run_id)
            || p.submission.run_id != p.request.run_id
        {
            return Err(Error::Checkpoint(
                "invalid session start preparation identity".into(),
            ));
        }
        let id = candidate.receipt.command_id.clone();
        let proposed = candidate;
        let op = self
            .transaction(move |tx| {
                if let Some(old) = previous(tx, &id, &proposed.receipt.request_digest)? {
                    let stored = operation(tx, &id)?
                        .ok_or_else(|| Error::Checkpoint("start intent missing".into()))?;
                    if old.phase == "prepared" && stored.prepared.is_none() {
                        return Err(Error::Checkpoint("start preparation missing".into()));
                    }
                    return Ok(stored);
                }
                save_operation(tx, &proposed)?;
                Ok(proposed)
            })
            .await?;
        Ok(op)
    }

    pub(in crate::supervisor::jobs::managed::sessions) async fn save_session_start_proposal_native(
        &self,
        command_id: &str,
        digest: &str,
        proposal: policy::Proposal,
    ) -> Result<Operation, Error> {
        let id = command_id.to_owned();
        let digest = digest.to_owned();
        self.transaction(move |tx| {
            let mut op = operation(tx, &id)?
                .ok_or_else(|| Error::Checkpoint("start intent missing".into()))?;
            if op.receipt.request_digest != digest {
                return Err(Error::Checkpoint("session command identity changed".into()));
            }
            if op.receipt.phase == "prepared" {
                let prepared = op
                    .prepared
                    .as_mut()
                    .ok_or_else(|| Error::Checkpoint("start preparation missing".into()))?;
                if prepared.proposal.is_none() {
                    proposal.validate(&prepared.input)?;
                    prepared.proposal = Some(proposal);
                    save_operation(tx, &op)?;
                }
            }
            Ok(op)
        })
        .await
    }

    pub(in crate::supervisor::jobs::managed::sessions) async fn apply_session_start_native(
        &self,
        proof: &Lease,
        command_id: &str,
        digest: &str,
    ) -> Result<SessionReceipt, Error> {
        let check = proof.clone();
        let id = command_id.to_owned();
        let digest = digest.to_owned();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            let mut op = operation(tx, &id)?
                .ok_or_else(|| Error::Checkpoint("start intent missing".into()))?;
            if op.receipt.request_digest != digest {
                return Err(Error::Checkpoint("session command identity changed".into()));
            }
            if op.receipt.phase != "prepared" {
                return Ok(op.receipt);
            }
            let p = op
                .prepared
                .clone()
                .ok_or_else(|| Error::Checkpoint("start preparation missing".into()))?;
            let now = clock.now_ms();
            check_lease(tx, &check, now)?;
            if p.submission.thread_key() != check.key
                || p.proposal
                    .as_ref()
                    .is_none_or(|proposal| proposal.decision != policy::Decision::Allow)
            {
                return Err(Error::Checkpoint(
                    "session start intent lease or decision changed".into(),
                ));
            }
            if read(tx, &op.receipt.session_id)?.is_some() || load(tx, &p.request.run_id)?.is_some()
            {
                return Err(crate::StorageFailure::new(
                    crate::StorageFailureKind::Conflict,
                    crate::StoragePhase::Operation,
                    "sqlite",
                    "session or first root already exists; use explicit enrollment",
                )
                .into());
            }
            p.submission.require_unbound_resource_root()?;
            super::super::super::ensure_managed_run_capacity(tx, now, None)?;
            let branch_record = if let Some(branch) = &p.branch {
                if serde_json::to_value(&p.policy).map_err(db_error)?
                    != serde_json::to_value(&branch.policy).map_err(db_error)?
                    || p.submission.composition_digest
                        != crate::supervisor::jobs::digest(branch.composition.as_bytes())
                {
                    return Err(Error::Checkpoint("fork target preparation changed".into()));
                }
                Some(super::super::branches::install(
                    tx,
                    branch,
                    &op.receipt.session_id,
                    &id,
                    &p.request,
                    check.authority(),
                    now,
                )?)
            } else {
                None
            };
            insert(
                tx,
                Saved {
                    submission: p.submission,
                },
                now,
                false,
            )?;
            let req_hash = request_digest(&p.request)?;
            attach_managed_request(tx, &p.request, &req_hash)?;
            let proposal = p
                .proposal
                .ok_or_else(|| policy::invalid("missing create decision"))?;
            let display_name = proposal.display_name.clone();
            let binding = enroll(
                tx,
                SessionRequest {
                    id: op.receipt.session_id.clone(),
                    root_run_id: p.request.run_id,
                },
                p.policy,
                p.input.request.labels.clone(),
                display_name,
                branch_record,
                &check,
                now,
            )?;
            admission::enroll_intents(tx, &binding, p.input, proposal, now)?;
            admission::finish(tx, &binding.thread_key, now)?;
            let current = read(tx, &binding.session.id)?
                .ok_or_else(|| Error::Checkpoint("session disappeared".into()))?;
            op.receipt.phase = "applied".into();
            op.receipt.session_revision = Some(current.profile.revision.to_string());
            op.receipt.policy_revision = Some(current.profile.policy_revision.to_string());
            op.receipt.session = Some(state(tx, &current)?);
            save_operation(tx, &op)?;
            check_lease(tx, &check, clock.now_ms())?;
            Ok(op.receipt)
        })
        .await
    }

    pub(in crate::supervisor::jobs::managed::sessions) async fn reject_session_start_native(
        &self,
        command_id: &str,
        digest: &str,
        code: &str,
        message: &str,
    ) -> Result<SessionReceipt, Error> {
        let id = command_id.to_owned();
        let digest = digest.to_owned();
        let code = code.to_owned();
        let message = message.to_owned();
        self.transaction(move |tx| {
            let mut op = operation(tx, &id)?
                .ok_or_else(|| Error::Checkpoint("start intent missing".into()))?;
            if op.receipt.request_digest != digest {
                return Err(Error::Checkpoint("session command identity changed".into()));
            }
            if op.receipt.phase == "prepared" {
                op.receipt.phase = "rejected".into();
                op.receipt.error = Some(SessionError { code, message });
                save_operation(tx, &op)?;
            }
            Ok(op.receipt)
        })
        .await
    }
}
