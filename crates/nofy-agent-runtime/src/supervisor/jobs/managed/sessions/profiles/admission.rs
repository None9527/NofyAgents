//! Every queue ingress freezes one policy input directly on `agent_runtime_jobs`
//! before the job can dispatch.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    pub session_id: String,
    pub run_id: String,
    pub job_digest: String,
    pub policy_revision: u64,
    pub policy: Option<policy::Frozen>,
    pub input: policy::Input,
    pub proposal: Option<policy::Proposal>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPolicyEpoch {
    pub policy_revision: u64,
    pub binding_digest: String,
}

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
    let (Some(hash), Some(payload)) = (hash, payload) else {
        return Ok(None);
    };
    let intent: Intent = serde_json::from_str(&payload).map_err(db_error)?;
    if intent.run_id != run || content_digest(&intent)? != hash {
        return Err(Error::Checkpoint(
            "session admission identity changed".into(),
        ));
    }
    if let Some(proposal) = &intent.proposal {
        proposal.validate(&intent.input)?;
    }
    Ok(Some(intent))
}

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
        },
    )?;
    if binding.profile.idle_since_ms.is_some() {
        binding.profile.idle_since_ms = None;
        update_binding(tx, &binding)?;
    }
    Ok(())
}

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

impl RunSupervisor {
    pub(in crate::supervisor) async fn prepare_session_policy(
        &self,
        run: &str,
        registry: Option<&crate::registry::ModuleRegistry>,
    ) -> Result<(), Error> {
        let id = run.to_owned();
        let now = self.store.clock.now_ms();
        let intent = self
            .store
            .transaction(move |tx| {
                if let Some(intent) = read_intent(tx, &id)? {
                    return Ok(Some(intent));
                }
                let Some((sequence, _, saved, _)) = load(tx, &id)? else {
                    return Ok(None);
                };
                enqueue(tx, &saved, sequence, now)?;
                read_intent(tx, &id)
            })
            .await?;
        let Some(mut intent) = intent else {
            return Ok(());
        };
        if intent.proposal.is_none() {
            let result = self
                .evaluate_policy(intent.policy.as_ref(), intent.input.clone(), registry)
                .await;
            intent.proposal = Some(match result {
                Ok(p) => p,
                Err(e) => policy::Proposal {
                    decision: policy::Decision::Deny,
                    reason: policy::diagnostic(e),
                    session_id: intent.input.request.session_id.clone(),
                    display_name: None,
                    archive: false,
                },
            });
            let value = intent.clone();
            self.store
                .transaction(move |tx| {
                    let old = read_intent(tx, &value.run_id)?
                        .ok_or_else(|| Error::Checkpoint("session intent disappeared".into()))?;
                    if content_digest(&(&old.input, &old.policy))?
                        != content_digest(&(&value.input, &value.policy))?
                    {
                        return Err(Error::Checkpoint("session intent changed".into()));
                    }
                    if old.proposal.is_none() {
                        save_intent(tx, &value)?;
                    }
                    Ok(())
                })
                .await?;
        }
        let id = run.to_owned();
        let clock = self.store.clock.clone();
        self.store
            .transaction(move |tx| {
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
            .await?
            .map_or(Ok(()), |reason| {
                Err(Error::Composition(format!("policy_rejected: {reason}")))
            })
    }
}

impl SqliteStore {
    pub async fn session_policy_admission(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<serde_json::Value>, Error> {
        let session = session.to_owned();
        let run = run.to_owned();
        self.transaction(move |tx| {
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
                    "phase": match &i.proposal {
                        None => "prepared",
                        Some(p) if p.decision == policy::Decision::Allow => "allowed",
                        _ => "rejected",
                    },
                    "proposal": i.proposal,
                })
            }))
        })
        .await
    }
}
