//! Individually addressed invocation receipts for explicitly selected model
//! persistence without quotas. Legacy aggregate journals are read only;
//! every new or reconciled receipt uses the same per-invocation CAS path.
use super::*;
use crate::governance::{ModelReconciliationTarget, model::CachedModel};

pub(in crate::governance) enum Admission {
    Dispatch,
    Replay(Box<CachedModel>),
    Uncertain,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    target: ModelReconciliationTarget,
    result: Option<CachedModel>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacySaved {
    operations: BTreeMap<String, Invocation>,
}
fn error(e: impl std::fmt::Display) -> Error {
    Error::Checkpoint(e.to_string())
}
fn attempt_identity(target: &ModelReconciliationTarget) -> Result<String, Error> {
    let t = &target.ticket;
    serde_json::to_string(&(
        &t.request.thread_id,
        &t.request.run_id,
        &t.request.operation_id,
        &t.request.operation_scope,
        t.request.generation,
        t.attempt,
    ))
    .map_err(error)
}
impl ModelRecovery {
    fn legacy_unmetered_key(&self) -> String {
        crate::identity::key_hash("model-unmetered-v1", &[&self.key])
    }
    fn unmetered_attempt_key(&self, target: &ModelReconciliationTarget) -> Result<String, Error> {
        // No request fingerprint in the physical lookup: reusing the same
        // logical attempt with changed content must fail, not mint an entry.
        Ok(crate::identity::key_hash(
            "model-unmetered-attempt-v2",
            &[&self.key, &attempt_identity(target)?],
        ))
    }
    async fn load_unmetered(
        &self,
        target: &ModelReconciliationTarget,
    ) -> Result<(Option<u64>, Option<Invocation>), Error> {
        let attempt_key = self.unmetered_attempt_key(target)?;
        if let Some(cp) = self.store.load(&attempt_key).await? {
            if cp.version != 1 || cp.composition != self.composition {
                return Err(error("unmetered model journal composition/version changed"));
            }
            let entry: Invocation = serde_json::from_value(cp.state.data).map_err(error)?;
            if entry.target != *target {
                return Err(error("unmetered model attempt changed"));
            }
            return Ok((Some(cp.revision), Some(entry)));
        }
        // Old frozen receipts remain available. If a legacy pending attempt
        // is reconciled, write its exact result to the new key by CAS; never
        // recreate the old aggregate or dispatch again merely because it has
        // no v2 record. The old original rows remain intact.
        let Some(cp) = self.store.load(&self.legacy_unmetered_key()).await? else {
            return Ok((None, None));
        };
        if cp.version != 1 || cp.composition != self.composition {
            return Err(error(
                "legacy unmetered model journal composition/version changed",
            ));
        }
        let saved: LegacySaved = serde_json::from_value(cp.state.data).map_err(error)?;
        let identity = attempt_identity(target)?;
        let mut found = None;
        for (legacy_key, entry) in saved.operations {
            if attempt_identity(&entry.target)? != identity {
                continue;
            }
            if legacy_key != serde_json::to_string(&entry.target.ticket).map_err(error)?
                || entry.target != *target
                || found.is_some()
            {
                return Err(error("legacy unmetered model attempt changed"));
            }
            found = Some(entry);
        }
        Ok((None, found))
    }
    async fn save_unmetered(&self, revision: Option<u64>, entry: Invocation) -> Result<(), Error> {
        let attempt_key = self.unmetered_attempt_key(&entry.target)?;
        let data = serde_json::to_value(entry).map_err(error)?;
        if serde_json::to_vec(&data).map_err(error)?.len() > 16 * 1024 * 1024 {
            return Err(error("unmetered model receipt exceeds 16 MiB"));
        }
        self.store
            .save(
                &attempt_key,
                revision,
                Checkpoint {
                    version: 1,
                    revision: revision
                        .unwrap_or(0)
                        .checked_add(1)
                        .ok_or_else(|| error("unmetered model revision exhausted"))?,
                    composition: self.composition.clone(),
                    state: RunState {
                        data,
                        ..Default::default()
                    },
                },
            )
            .await
    }
    pub(in crate::governance) async fn start_unmetered(
        &self,
        target: ModelReconciliationTarget,
    ) -> Result<Admission, Error> {
        let _guard = self.evidence_lock.lock().await;
        let (revision, existing) = self.load_unmetered(&target).await?;
        if let Some(old) = existing {
            return Ok(match old.result {
                Some(result) => Admission::Replay(Box::new(result)),
                None => Admission::Uncertain,
            });
        }
        self.save_unmetered(
            revision,
            Invocation {
                target,
                result: None,
            },
        )
        .await?;
        Ok(Admission::Dispatch)
    }
    pub(in crate::governance) async fn settle_unmetered(
        &self,
        target: &ModelReconciliationTarget,
        result: CachedModel,
    ) -> Result<CachedModel, Error> {
        let _guard = self.evidence_lock.lock().await;
        let (revision, existing) = self.load_unmetered(target).await?;
        let mut entry = existing.ok_or_else(|| error("unmetered model intent missing"))?;
        if let Some(result) = entry.result {
            return Ok(result);
        }
        entry.result = Some(result.clone());
        self.save_unmetered(revision, entry).await?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InMemoryCheckpointer;
    use crate::governance::BudgetCost;
    use crate::{ModelResponse, RunContext};

    fn fixture() -> (RunContext, Arc<InMemoryCheckpointer>, ModelRecovery) {
        let ctx = RunContext::new("thread", "run");
        let store = Arc::new(InMemoryCheckpointer::default());
        let journal = ModelRecovery::new(store.clone(), "composition", &ctx);
        (ctx, store, journal)
    }
    fn target(
        journal: &ModelRecovery,
        ctx: &RunContext,
        id: &str,
        fp: &str,
    ) -> ModelReconciliationTarget {
        ModelReconciliationTarget {
            ticket: journal.evidence_ticket(ctx, id, fp, 0, 0).unwrap(),
            reserved: BudgetCost::default(),
            unbounded_tokens: true,
            evidence_accepted: false,
            unmetered: true,
            physical_receipts: Vec::new(),
        }
    }
    fn result(output: String) -> CachedModel {
        CachedModel::Completed {
            response: ModelResponse {
                output,
                ..Default::default()
            },
        }
    }
    #[tokio::test]
    async fn individual_receipts_cross_old_count_and_aggregate_byte_limits() {
        let (ctx, store, journal) = fixture();
        let fp = "a".repeat(64);
        for n in 0..8200 {
            let t = target(&journal, &ctx, &format!("op-{n}"), &fp);
            assert!(matches!(
                journal.start_unmetered(t.clone()).await.unwrap(),
                Admission::Dispatch
            ));
            journal
                .settle_unmetered(&t, result(format!("value-{n}")))
                .await
                .unwrap();
        }
        // More aggregate bytes than the former 16 MiB ceiling, while every
        // individual receipt stays below its existing physical size bound.
        for n in 0..20 {
            let t = target(&journal, &ctx, &format!("large-{n}"), &fp);
            assert!(matches!(
                journal.start_unmetered(t.clone()).await.unwrap(),
                Admission::Dispatch
            ));
            journal
                .settle_unmetered(&t, result("x".repeat(1024 * 1024)))
                .await
                .unwrap();
        }
        drop(journal);
        let reopened = ModelRecovery::new(store, "composition", &ctx);
        let oldest = target(&reopened, &ctx, "op-0", &fp);
        let Admission::Replay(value) = reopened.start_unmetered(oldest).await.unwrap() else {
            panic!("oldest exact replay")
        };
        assert!(matches!(*value,CachedModel::Completed{response} if response.output=="value-0"));
        let changed = target(&reopened, &ctx, "op-0", &"b".repeat(64));
        assert!(reopened.start_unmetered(changed).await.is_err());
    }
    #[tokio::test]
    async fn legacy_pending_and_completed_are_never_dispatched_or_overwritten() {
        let (ctx, store, journal) = fixture();
        let fp = "a".repeat(64);
        let done = target(&journal, &ctx, "old-done", &fp);
        let pending = target(&journal, &ctx, "old-pending", &fp);
        let legacy = LegacySaved {
            operations: [
                (
                    serde_json::to_string(&done.ticket).unwrap(),
                    Invocation {
                        target: done.clone(),
                        result: Some(result("old receipt".into())),
                    },
                ),
                (
                    serde_json::to_string(&pending.ticket).unwrap(),
                    Invocation {
                        target: pending.clone(),
                        result: None,
                    },
                ),
            ]
            .into(),
        };
        let original = serde_json::to_value(legacy).unwrap();
        store
            .save(
                &journal.legacy_unmetered_key(),
                None,
                Checkpoint {
                    version: 1,
                    revision: 1,
                    composition: "composition".into(),
                    state: RunState {
                        data: original.clone(),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            journal.start_unmetered(done.clone()).await.unwrap(),
            Admission::Replay(_)
        ));
        assert!(matches!(
            journal.start_unmetered(pending.clone()).await.unwrap(),
            Admission::Uncertain
        ));
        assert!(
            journal
                .start_unmetered(target(&journal, &ctx, "old-pending", &"b".repeat(64)))
                .await
                .is_err()
        );
        journal
            .settle_unmetered(&pending, result("observed receipt".into()))
            .await
            .unwrap();
        // No rewrite of old aggregate, exact reconciled result survives reopen.
        assert_eq!(
            store
                .load(&journal.legacy_unmetered_key())
                .await
                .unwrap()
                .unwrap()
                .state
                .data,
            original
        );
        let reopened = ModelRecovery::new(store, "composition", &ctx);
        let Admission::Replay(value) = reopened.start_unmetered(pending).await.unwrap() else {
            panic!("observed replay")
        };
        assert!(
            matches!(*value,CachedModel::Completed{response} if response.output=="observed receipt")
        );
    }
}
