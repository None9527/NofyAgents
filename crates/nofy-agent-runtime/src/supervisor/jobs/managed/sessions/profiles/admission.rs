//! Every queue ingress freezes one policy input directly on `agent_runtime_jobs`
//! before the job can dispatch.
use super::*;

#[cfg(feature = "sqlite")]
pub(super) use crate::runtime_contract::SessionAdmissionIntent as Intent;

pub use crate::runtime_contract::SessionPolicyEpoch;

#[cfg(feature = "sqlite")]
pub(super) fn read_intent(
    tx: &rusqlite::Transaction<'_>,
    run: &str,
) -> Result<Option<Intent>, Error> {
    let row: Option<(Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT admission_digest, admission_payload
             FROM agent_runtime_jobs
             WHERE run_id = ?1",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((hash, payload)) = row else {
        return Ok(None);
    };
    let (hash, payload) = match (hash, payload) {
        (None, None) => return Ok(None),
        (Some(hash), Some(payload)) => (hash, payload),
        _ => {
            return Err(Error::Checkpoint(
                "session admission metadata incomplete".into(),
            ));
        }
    };
    let intent: Intent = serde_json::from_str(&payload).map_err(db_error)?;
    if intent.run_id != run || content_digest(&intent)? != hash {
        return Err(Error::Checkpoint(
            "session admission identity changed".into(),
        ));
    }
    intent.validate_evaluation()?;
    if let Some(proposal) = &intent.proposal {
        proposal.validate(&intent.input)?;
    }
    Ok(Some(intent))
}

#[cfg(feature = "sqlite")]
pub(super) fn save_intent(tx: &rusqlite::Transaction<'_>, intent: &Intent) -> Result<(), Error> {
    let hash = content_digest(intent)?;
    let payload = serde_json::to_string(intent).map_err(db_error)?;
    let changed = tx
        .execute(
            "UPDATE agent_runtime_jobs
             SET admission_digest = ?2, admission_payload = ?3
             WHERE run_id = ?1",
            params![intent.run_id, hash, payload],
        )
        .map_err(db_error)?;
    if changed != 1 {
        return Err(Error::Checkpoint(
            "session admission target job missing".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor) fn enqueue(
    tx: &rusqlite::Transaction<'_>,
    saved: &Saved,
    sequence: u64,
    now: u64,
) -> Result<(), Error> {
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM agent_runtime_sessions WHERE thread_key = ?1",
            [saved.submission.thread_key()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(id) = id else {
        return Ok(());
    };
    let mut binding =
        read(tx, &id)?.ok_or_else(|| Error::Checkpoint("session disappeared".into()))?;
    open(&binding.profile)?;
    if let Some(old) = read_intent(tx, &saved.submission.run_id)? {
        if old.job_digest != saved.digest()? {
            return Err(Error::Checkpoint("session queued intent changed".into()));
        }
        return Ok(());
    }
    let earlier_pending: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM agent_runtime_jobs
                WHERE thread_key = ?1
                  AND sequence < ?2
                  AND status NOT IN ('closed', 'cancelled', 'abandoned')
             )",
            params![binding.thread_key, sequence],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    let mut summary = state(tx, &binding)?.summary();
    summary.has_queued_input = earlier_pending;
    summary.busy |= earlier_pending;
    let input = make_input(
        policy::Phase::AdmitTurn,
        Some(&binding.profile),
        Some(summary),
        Some(id.clone()),
        saved.digest()?,
        binding.profile.labels.clone(),
        now,
    );
    save_intent(
        tx,
        &Intent {
            session_id: id,
            run_id: saved.submission.run_id.clone(),
            job_digest: saved.digest()?,
            policy_revision: binding.profile.policy_revision,
            policy: binding.profile.policy.clone(),
            input,
            proposal: None,
            evaluation_error: None,
        },
    )?;
    if binding.profile.idle_since_ms.is_some() {
        binding.profile.idle_since_ms = None;
        update_binding(tx, &binding)?;
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor::jobs::managed::sessions) fn enroll_intents(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
    input: policy::Input,
    proposal: policy::Proposal,
    now: u64,
) -> Result<(), Error> {
    let (_, hash, _, _) = load(tx, &binding.session.root_run_id)?
        .ok_or_else(|| Error::Checkpoint("session origin missing".into()))?;
    save_intent(
        tx,
        &Intent {
            session_id: binding.profile.session_id.clone(),
            run_id: binding.session.root_run_id.clone(),
            job_digest: hash,
            policy_revision: binding.profile.policy_revision,
            policy: binding.profile.policy.clone(),
            input,
            proposal: Some(proposal),
            evaluation_error: None,
        },
    )?;
    let mut q = tx
        .prepare(
            "SELECT sequence, payload FROM agent_runtime_jobs
             WHERE thread_key = ?1
               AND run_id != ?2
               AND status NOT IN ('closed', 'cancelled', 'abandoned')
             ORDER BY sequence",
        )
        .map_err(db_error)?;
    let pending = q
        .query_map(
            params![binding.thread_key, binding.session.root_run_id],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)),
        )
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    for (sequence, payload) in pending {
        let saved: Saved = serde_json::from_str(&payload).map_err(db_error)?;
        enqueue(tx, &saved, sequence, now)?;
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor::jobs::managed::sessions) fn guard(
    tx: &rusqlite::Transaction<'_>,
    binding: &Binding,
    run: &str,
    hash: &str,
) -> Result<(), Error> {
    let p = &binding.profile;
    let started: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id = ?1)",
            [run],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !started {
        open(p)?;
    }
    let Some(intent) = read_intent(tx, run)? else {
        if p.policy.is_none() {
            return Ok(());
        }
        return Err(policy::invalid("missing frozen session admission"));
    };
    if intent.session_id != binding.session.id
        || intent.job_digest != hash
        || (!started && intent.policy_revision != p.policy_revision)
    {
        return Err(Error::Checkpoint(
            "session admission version changed".into(),
        ));
    }
    let proposal = intent
        .proposal
        .ok_or_else(|| policy::invalid("session policy evaluation required"))?;
    if proposal.decision != policy::Decision::Allow {
        return Err(Error::Composition(format!(
            "policy_rejected: {}",
            proposal.reason
        )));
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor) fn finish(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    now: u64,
) -> Result<(), Error> {
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM agent_runtime_sessions WHERE thread_key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if let Some(id) = id {
        let mut binding =
            read(tx, &id)?.ok_or_else(|| Error::Checkpoint("session missing".into()))?;
        let s = state(tx, &binding)?;
        if !s.busy && !s.has_queued_input && binding.profile.idle_since_ms.is_none() {
            binding.profile.idle_since_ms = Some(now);
            update_binding(tx, &binding)?;
        }
    }
    Ok(())
}

fn evaluation_error(fault: &crate::runtime_contract::SessionError) -> Error {
    if fault.code == "policy_invalid" {
        Error::Composition(fault.message.clone())
    } else {
        Error::PolicyEvaluation {
            message: fault.message.clone(),
            safe_to_retry: false,
        }
    }
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub(in crate::supervisor) async fn prepare_session_policy(
        &self,
        run: &str,
        registry: Option<&crate::registry::ModuleRegistry>,
    ) -> Result<(), Error> {
        let Some(intent) = self.store.prepare_session_admission(run).await? else {
            return Ok(());
        };
        if let Some(fault) = &intent.evaluation_error {
            return Err(evaluation_error(fault));
        }
        if intent.proposal.is_none() {
            match self
                .evaluate_policy(intent.policy.as_ref(), intent.input.clone(), registry)
                .await
            {
                Ok(proposal) => {
                    self.store
                        .persist_session_admission_proposal(intent, proposal)
                        .await?
                }
                Err(Error::Composition(ref message)) if message.starts_with("policy_invalid:") => {
                    let fault = crate::runtime_contract::SessionError {
                        code: "policy_invalid".into(),
                        message: policy::diagnostic(message),
                    };
                    self.store
                        .persist_session_admission_fault(intent, fault.clone())
                        .await?;
                    return Err(evaluation_error(&fault));
                }
                Err(Error::PolicyEvaluation {
                    safe_to_retry: false,
                    ..
                }) => {
                    let fault = crate::runtime_contract::SessionError {
                        code: "policy_evaluation_unconfirmed".into(),
                        message:
                            "policy evaluator outcome is unconfirmed; inspect original admission"
                                .into(),
                    };
                    // Never retry a known uncertain evaluator just because its
                    // diagnostic write failed: report the uncertain state.
                    if let Err(error) = self
                        .store
                        .persist_session_admission_fault(intent, fault.clone())
                        .await
                    {
                        eprintln!("could not persist uncertain policy evaluation: {error}");
                    }
                    return Err(evaluation_error(&fault));
                }
                Err(error) => return Err(error),
            }
        }
        self.store
            .finalize_session_admission(run)
            .await?
            .map_or(Ok(()), |reason| {
                Err(Error::Composition(format!("policy_rejected: {reason}")))
            })
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub async fn session_policy_admission(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<serde_json::Value>, Error> {
        let session = session.to_owned();
        let run = run.to_owned();
        self.read_transaction(move |tx| {
            let intent = read_intent(tx, &run)?;
            Ok(intent.filter(|i| i.session_id == session).map(|i| {
                serde_json::json!({
                    "protocol": "nofy.session.admission/v1",
                    "session_id": i.session_id,
                    "run_id": i.run_id,
                    "job_digest": i.job_digest,
                    "session_revision": i
                        .input
                        .session
                        .as_ref()
                        .map(|s| s.session_revision.clone())
                        .unwrap_or_else(|| "0".into()),
                    "policy_revision": i.policy_revision.to_string(),
                    "policy": i.policy.as_ref().map(|p| p.identity.clone()),
                    "phase": match (&i.evaluation_error, &i.proposal) {
                        (Some(_), _) => "evaluation_failed",
                        (_, None) => "prepared",
                        (_, Some(p)) if p.decision == policy::Decision::Allow => "allowed",
                        _ => "rejected",
                    },
                    "proposal": i.proposal,
                    "error": i.evaluation_error,
                })
            }))
        })
        .await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub(in crate::supervisor::jobs::managed::sessions) async fn prepare_session_admission_native(
        &self,
        run: &str,
    ) -> Result<Option<Intent>, Error> {
        let id = run.to_owned();
        let now = self.clock.now_ms();
        self.transaction(move |tx| {
            if let Some(intent) = read_intent(tx, &id)? {
                return Ok(Some(intent));
            }
            let Some((sequence, _, saved, _)) = load(tx, &id)? else {
                return Ok(None);
            };
            enqueue(tx, &saved, sequence, now)?;
            read_intent(tx, &id)
        })
        .await
    }

    pub(in crate::supervisor::jobs::managed::sessions) async fn persist_session_admission_proposal_native(
        &self,
        original: Intent,
        proposal: policy::Proposal,
    ) -> Result<(), Error> {
        self.transaction(move |tx| {
            let mut old = read_intent(tx, &original.run_id)?
                .ok_or_else(|| Error::Checkpoint("session intent disappeared".into()))?;
            if old.preparation_digest()? != original.preparation_digest()? {
                return Err(Error::Checkpoint("session intent changed".into()));
            }
            if old.evaluation_error.is_some() {
                return Err(Error::Checkpoint(
                    "session admission evaluation already failed".into(),
                ));
            }
            if old.proposal.is_none() {
                proposal.validate(&old.input)?;
                old.proposal = Some(proposal);
                save_intent(tx, &old)?;
            }
            Ok(())
        })
        .await
    }

    pub(in crate::supervisor::jobs::managed::sessions) async fn persist_session_admission_fault_native(
        &self,
        original: Intent,
        fault: crate::runtime_contract::SessionError,
    ) -> Result<(), Error> {
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            let mut old = read_intent(tx, &original.run_id)?
                .ok_or_else(|| Error::Checkpoint("session intent disappeared".into()))?;
            if old.preparation_digest()? != original.preparation_digest()? || old.proposal.is_some() {
                return Err(Error::Checkpoint("session intent changed".into()));
            }
            if old.evaluation_error.is_some() {
                return Ok(());
            }
            let (_, hash, saved, _) = load(tx, &original.run_id)?
                .ok_or_else(|| Error::Checkpoint("session job missing".into()))?;
            if old.job_digest != hash {
                return Err(Error::Checkpoint("session admission job changed".into()));
            }
            old.evaluation_error = Some(fault);
            old.validate_evaluation()?;
            save_intent(tx, &old)?;
            // No Agent body may run. Cancel only the still-unstarted job and
            // keep a separate typed explanation in the admission evidence.
            let changed = tx.execute(
                "UPDATE agent_runtime_jobs SET status='cancelled' WHERE run_id=?1 AND status='queued'
                  AND NOT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id=?1)",
                [&old.run_id],
            ).map_err(db_error)?;
            if changed != 1 {
                return Err(Error::Checkpoint("policy evaluation fault cannot cancel started job".into()));
            }
            finish(tx, &saved.submission.thread_key(), clock.now_ms())?;
            Ok(())
        }).await
    }

    pub(in crate::supervisor::jobs::managed::sessions) async fn finalize_session_admission_native(
        &self,
        run: &str,
    ) -> Result<Option<String>, Error> {
        let id = run.to_owned();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            let intent = read_intent(tx, &id)?
                .ok_or_else(|| Error::Checkpoint("session admission missing".into()))?;
            let proposal = intent
                .proposal
                .ok_or_else(|| policy::invalid("policy decision missing"))?;
            if proposal.decision == policy::Decision::Allow {
                return Ok(None);
            }
            let (_, hash, saved, _) = load(tx, &id)?
                .ok_or_else(|| Error::Checkpoint("rejected session job missing".into()))?;
            if intent.job_digest != hash {
                return Err(Error::Checkpoint(
                    "rejected session job identity changed".into(),
                ));
            }
            let changed = tx
                .execute(
                    "UPDATE agent_runtime_jobs
                         SET status = 'cancelled'
                         WHERE run_id = ?1
                           AND status = 'queued'
                           AND NOT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id = ?1)",
                    [&id],
                )
                .map_err(db_error)?;
            if changed != 0 {
                finish(tx, &saved.submission.thread_key(), clock.now_ms())?;
            }
            Ok(Some(proposal.reason))
        })
        .await
    }
}
