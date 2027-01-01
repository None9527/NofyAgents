//! Native durable deployment binding and declaration commit admission.
use super::*;
use crate::{
    admission::{CommitAdmission, CommitPermit},
    retention_contract::{
        RetentionLimits, RetentionOrigin, Scan, account, decode as retention_decode,
    },
};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone)]
pub(super) struct Managed {
    deployment: String,
    admission_id: String,
    policy: Arc<dyn CommitAdmission>,
}
impl Managed {
    pub(super) fn new(deployment: String, policy: Arc<dyn CommitAdmission>) -> Result<Self, Error> {
        fn valid(s: &str) -> bool {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|x| x.is_ascii_alphanumeric() || b"._:/@-".contains(&x))
        }
        let admission_id = policy.identity().to_owned();
        if !valid(&deployment) || !valid(&admission_id) {
            return Err(invalid("invalid deployment or admission identity"));
        }
        Ok(Self {
            deployment,
            admission_id,
            policy,
        })
    }
}
pub(super) struct Declaration {
    pub(super) kind: &'static str,
    pub(super) key: String,
    pub(super) payload: String,
}
pub(super) struct Identity {
    pub(super) kind: &'static str,
    pub(super) key: String,
    pub(super) digest: String,
    pub(super) root: Option<String>,
}

impl NetworkRuntimeCore {
    pub(super) async fn check_binding(&self, conn: &mut sqlx::AnyConnection) -> Result<(), Error> {
        let row =
            sqlx::query("SELECT deployment,admission_id FROM nofy_runtime_binding_v1 WHERE slot=1")
                .fetch_optional(conn)
                .await
                .map_err(db_error)?;
        match (self.managed.as_ref(), row) {
            (None, None) => Ok(()),
            (Some(m), Some(row))
                if row.try_get::<String, _>("deployment").map_err(db_error)? == m.deployment
                    && row.try_get::<String, _>("admission_id").map_err(db_error)?
                        == m.admission_id
                    && m.policy.identity() == m.admission_id =>
            {
                Ok(())
            }
            _ => Err(invalid(
                "native runtime deployment/admission binding mismatch",
            )),
        }
    }
    pub(super) async fn bind_admission(&self) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let row = sqlx::query(
            "SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        if self.decode_identity(&row)? != self.identity {
            return Err(invalid("authority identity changed"));
        }
        let bound = sqlx::query("SELECT slot FROM nofy_runtime_binding_v1 WHERE slot=1")
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .is_some();
        if !bound && let Some(m) = &self.managed {
            if row.try_get::<i64, _>("version").map_err(db_error)? >= 2
                && sqlx::query("SELECT incarnation FROM nofy_runtime_media_objects_v1 LIMIT 1")
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
                    .is_some()
            {
                return Err(invalid(
                    "populated unbound media authority cannot become managed",
                ));
            }
            if row.try_get::<i64, _>("version").map_err(db_error)? >= 3
                && sqlx::query("SELECT hold_id FROM nofy_runtime_media_reads_v1 LIMIT 1")
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
                    .is_some()
            {
                return Err(invalid(
                    "populated unbound media reader authority cannot become managed",
                ));
            }
            if row.try_get::<i64, _>("version").map_err(db_error)? >= 4
                && sqlx::query("SELECT offer_id FROM nofy_runtime_media_handoffs_v1 LIMIT 1")
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
                    .is_some()
            {
                return Err(invalid(
                    "populated unbound media handoff authority cannot become managed",
                ));
            }
            if row.try_get::<i64, _>("version").map_err(db_error)? >= 5 {
                for stmt in [
                    "SELECT digest FROM nofy_runtime_history_blobs_v1 LIMIT 1",
                    "SELECT node_id FROM nofy_runtime_history_nodes_v1 LIMIT 1",
                    "SELECT checkpoint_hash FROM nofy_runtime_history_roots_v1 LIMIT 1",
                ] {
                    if sqlx::query(stmt)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(db_error)?
                        .is_some()
                    {
                        return Err(invalid(
                            "populated unbound history authority cannot become managed",
                        ));
                    }
                }
            }
            // A standalone authority that has accepted any domain state is
            // not silently upgraded into a managed Host deployment.
            for stmt in [
                "SELECT key_hash FROM nofy_runtime_leases_v1 LIMIT 1",
                "SELECT key_hash FROM nofy_runtime_checkpoints_v1 LIMIT 1",
                "SELECT key_hash FROM nofy_runtime_budget_roots_v1 LIMIT 1",
                "SELECT root_hash FROM nofy_runtime_budget_operations_v1 LIMIT 1",
                "SELECT root_hash FROM nofy_runtime_budget_events_v1 LIMIT 1",
            ]
            .into_iter()
            .chain(schema::PROBE_POPULATED.iter().copied())
            {
                if sqlx::query(stmt)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
                    .is_some()
                {
                    return Err(invalid("populated unbound authority cannot become managed"));
                }
            }
            let stmt = self.query(
                concat!(
                    "INSERT INTO nofy_runtime_binding_v1(slot,deployment,admi",
                    "ssion_id) VALUES(1,$1,$2)",
                ),
                "INSERT INTO nofy_runtime_binding_v1(slot,deployment,admission_id) VALUES(1,?,?)",
            );
            sqlx::query(stmt)
                .bind(&m.deployment)
                .bind(&m.admission_id)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        }
        self.check_binding(&mut tx).await?;
        tx.commit().await.map_err(commit_error)
    }
    async fn declaration_rail(&self, tx: &mut NativeTransaction<'_>) -> Result<(), Error> {
        // The persistent token survives a crashed/disconnected maintainer.
        // Never accept a new declaration while physical retirement is pending.
        let token = sqlx::query_scalar::<_, Option<String>>(
            "SELECT retirement_token FROM nofy_runtime_binding_v1 WHERE slot=1 FOR SHARE",
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if token.is_some() {
            return Err(invalid("native declaration maintenance is pending"));
        }
        Ok(())
    }
    async fn has_certification(
        &self,
        tx: &mut NativeTransaction<'_>,
        digest: &str,
    ) -> Result<bool, Error> {
        let stmt = self.query(
            "SELECT digest FROM nofy_runtime_compositions_v1 WHERE digest=$1",
            "SELECT digest FROM nofy_runtime_compositions_v1 WHERE digest=?",
        );
        let found = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(found.as_deref() == Some(digest))
    }
    async fn certify_declaration(
        &self,
        tx: &mut NativeTransaction<'_>,
        digest: &str,
        d: &Declaration,
    ) -> Result<(), Error> {
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_compositions_v1(digest,source_k",
                "ind,source_key) VALUES($1,$2,$3) ON CONFLICT(digest) DO ",
                "NOTHING",
            ),
            concat!(
                "INSERT INTO nofy_runtime_compositions_v1(digest,source_k",
                "ind,source_key) VALUES(?,?,?) ON DUPLICATE KEY UPDATE ",
                "digest=digest",
            ),
        );
        sqlx::query(stmt)
            .bind(digest)
            .bind(d.kind)
            .bind(&d.key)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(())
    }
    async fn retained_owner(
        &self,
        tx: &mut NativeTransaction<'_>,
        identity: &Identity,
        proofs: &[Lease],
    ) -> Result<(String, String), Error> {
        // Proof rows have already been fenced by the owning command. Check
        // the exact active thread/root before certifying opaque auxiliary state.
        let mut owners = vec![];
        for proof in proofs {
            // The lease row is already locked; active-root writes require
            // that same row. Do not take a new thread lock after checkpoint
            // or other dependent row locks have been acquired.
            let stmt = self.query(
                concat!(
                    "SELECT original_key,active_run,abandoned_run FROM ",
                    "nofy_runtime_threads_v1 WHERE key_hash=$1",
                ),
                concat!(
                    "SELECT original_key,active_run,abandoned_run FROM ",
                    "nofy_runtime_threads_v1 WHERE key_hash=?",
                ),
            );
            let Some(thread) = sqlx::query(stmt)
                .bind(digest_key(proof.key()))
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?
            else {
                continue;
            };
            let active: String = thread.try_get("active_run").map_err(db_error)?;
            if thread
                .try_get::<String, _>("original_key")
                .map_err(db_error)?
                != proof.key()
                || active.is_empty()
                || thread
                    .try_get::<Option<String>, _>("abandoned_run")
                    .map_err(db_error)?
                    .is_some()
                || identity.root.as_ref().is_some_and(|r| r != &active)
            {
                continue;
            }
            let Some(run) = self.read_run(tx, &active, false).await? else {
                continue;
            };
            if run.thread != proof.key() {
                continue;
            }
            let digest = digest_key(&run.record.composition);
            if !self.has_certification(tx, &digest).await? {
                continue;
            }
            owners.push((run.record.run_id, digest));
        }
        if owners.len() != 1 {
            return Err(invalid(
                "retained auxiliary identity lacks an exact certified fenced root",
            ));
        }
        owners
            .pop()
            .ok_or_else(|| invalid("retained owner missing"))
    }
    async fn certify_identity(
        &self,
        tx: &mut NativeTransaction<'_>,
        identity: &Identity,
        proofs: &[Lease],
    ) -> Result<(), Error> {
        let hash = digest_key(&identity.key);
        if self.has_certification(tx, &identity.digest).await? {
            let stmt = self.query(
                concat!(
                    "DELETE FROM nofy_runtime_retained_owners_v1 WHERE ",
                    "source_kind=$1 AND source_hash=$2 AND source_key=$3",
                ),
                concat!(
                    "DELETE FROM nofy_runtime_retained_owners_v1 WHERE ",
                    "source_kind=? AND source_hash=? AND BINARY ",
                    "source_key=BINARY ?",
                ),
            );
            sqlx::query(stmt)
                .bind(identity.kind)
                .bind(&hash)
                .bind(&identity.key)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            return Ok(());
        }
        let (root, root_digest) = self.retained_owner(tx, identity, proofs).await?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_retained_owners_v1(source_kind,",
                "source_hash,source_key,composition_digest,root_id,root_d",
                "igest) VALUES($1,$2,$3,$4,$5,$6) ON ",
                "CONFLICT(source_kind,source_hash) DO UPDATE SET ",
                "composition_digest=EXCLUDED.composition_digest,root_id=E",
                "XCLUDED.root_id,root_digest=EXCLUDED.root_digest WHERE ",
                "nofy_runtime_retained_owners_v1.source_key=EXCLUDED.sour",
                "ce_key",
            ),
            concat!(
                "INSERT INTO nofy_runtime_retained_owners_v1(source_kind,",
                "source_hash,source_key,composition_digest,root_id,root_d",
                "igest) VALUES(?,?,?,?,?,?) ON DUPLICATE KEY UPDATE ",
                "composition_digest=VALUES(composition_digest),root_id=VA",
                "LUES(root_id),root_digest=VALUES(root_digest)",
            ),
        );
        sqlx::query(stmt)
            .bind(identity.kind)
            .bind(&hash)
            .bind(&identity.key)
            .bind(&identity.digest)
            .bind(&root)
            .bind(root_digest)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        let stmt = self.query(
            concat!(
                "SELECT source_key,composition_digest,root_id FROM ",
                "nofy_runtime_retained_owners_v1 WHERE source_kind=$1 ",
                "AND source_hash=$2",
            ),
            concat!(
                "SELECT source_key,composition_digest,root_id FROM ",
                "nofy_runtime_retained_owners_v1 WHERE source_kind=? AND ",
                "source_hash=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(identity.kind)
            .bind(hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if row.try_get::<String, _>("source_key").map_err(db_error)? != identity.key
            || row
                .try_get::<String, _>("composition_digest")
                .map_err(db_error)?
                != identity.digest
            || row.try_get::<String, _>("root_id").map_err(db_error)? != root
        {
            return Err(invalid("retained ownership certificate changed"));
        }
        Ok(())
    }
    pub(super) async fn admit_declarations(
        &self,
        tx: &mut NativeTransaction<'_>,
        declarations: Vec<Declaration>,
        identities: Vec<Identity>,
        proofs: &[Lease],
    ) -> Result<Option<Box<dyn CommitPermit>>, Error> {
        let Some(m) = &self.managed else {
            return Ok(None);
        };
        let mut permit = None;
        if !declarations.is_empty() {
            self.declaration_rail(tx).await?;
            let policy = m.policy.clone();
            // The synchronous policy performs only bounded admission validation.
            // Keep its permit alive through SQL commit, not just this callback.
            let (held, certs) = tokio::task::spawn_blocking(move || -> Result<_, Error> {
                let held = policy.enter()?;
                let mut scan = Scan::new(RetentionLimits {
                    timeout_ms: 10_000,
                    ..Default::default()
                });
                let mut certs = vec![];
                for d in declarations {
                    account(&mut scan, d.payload.len() as u64, d.key.len())?;
                    let origin = RetentionOrigin {
                        kind: d.kind.into(),
                        key: String::new(),
                        slot: String::new(),
                    };
                    scan.produced_compositions = BTreeSet::new();
                    retention_decode::record(
                        d.kind,
                        &d.payload,
                        &origin,
                        &mut scan,
                        |origin, defs| held.validate(&origin.kind, defs),
                    )?;
                    if scan.coverage.opaque_compositions != 0 {
                        return Err(invalid("opaque producer declaration"));
                    }
                    for digest in &scan.produced_compositions {
                        certs.push((digest.clone(), d.kind, d.key.clone()));
                    }
                    scan.check()?;
                }
                Ok((held, certs))
            })
            .await
            .map_err(|_| invalid("declaration admission task unavailable"))??;
            for (digest, kind, key) in certs {
                self.certify_declaration(
                    tx,
                    &digest,
                    &Declaration {
                        kind,
                        key,
                        payload: String::new(),
                    },
                )
                .await?;
            }
            permit = Some(held);
        }
        for identity in identities {
            self.certify_identity(tx, &identity, proofs).await?;
        }
        Ok(permit)
    }
}

/// Durable reference-mutation exclusion. Dropping a token never unblocks
/// declarations. The caller must finish its own durable maintenance journal
/// (or prove no external mutation occurred) before explicitly clearing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeRetirementToken {
    authority: String,
    token: String,
}
impl NativeRetirementToken {
    pub fn token(&self) -> &str {
        &self.token
    }
}
impl NetworkRuntimeCore {
    pub async fn begin_retirement(&self) -> Result<NativeRetirementToken, Error> {
        self.begin_retirement_with_token(&uuid::Uuid::new_v4().to_string())
            .await
    }
    /// The caller durably records its unique intent before taking this
    /// exclusion. Replaying the identical token recovers a lost commit ack.
    pub async fn begin_retirement_with_token(
        &self,
        token: &str,
    ) -> Result<NativeRetirementToken, Error> {
        if uuid::Uuid::parse_str(token).is_err() {
            return Err(invalid("invalid retirement token"));
        }
        if self.managed.is_none() {
            return Err(invalid("retirement requires managed authority"));
        }
        let token = token.to_owned();
        let mut tx = self.begin().await?;
        let previous = sqlx::query_scalar::<_, Option<String>>(
            "SELECT retirement_token FROM nofy_runtime_binding_v1 WHERE slot=1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        if previous.is_some() {
            return Err(invalid("native declaration maintenance is already pending"));
        }
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_binding_v1 SET retirement_token=$1 ",
                "WHERE slot=1 AND retirement_token IS NULL",
            ),
            concat!(
                "UPDATE nofy_runtime_binding_v1 SET retirement_token=? ",
                "WHERE slot=1 AND retirement_token IS NULL",
            ),
        );
        if sqlx::query(stmt)
            .bind(&token)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected()
            != 1
        {
            return Err(invalid("retirement marker changed"));
        }
        tx.commit().await?;
        Ok(NativeRetirementToken {
            authority: self.identity.clone(),
            token,
        })
    }
    /// A reconnect may inspect pending maintenance, but must not interpret
    /// a token as evidence that any physical removal completed.
    pub async fn pending_retirement(&self) -> Result<Option<NativeRetirementToken>, Error> {
        if self.managed.is_none() {
            return Err(invalid("retirement requires managed authority"));
        }
        let mut tx = self.begin().await?;
        let token = sqlx::query_scalar::<_, Option<String>>(
            "SELECT retirement_token FROM nofy_runtime_binding_v1 WHERE slot=1",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await?;
        Ok(token.map(|token| NativeRetirementToken {
            authority: self.identity.clone(),
            token,
        }))
    }
    pub async fn finish_retirement(&self, proof: &NativeRetirementToken) -> Result<(), Error> {
        if self.managed.is_none() || proof.authority != self.identity {
            return Err(invalid("foreign retirement authority"));
        }
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_binding_v1 SET ",
                "retirement_token=NULL WHERE slot=1 AND ",
                "retirement_token=$1",
            ),
            concat!(
                "UPDATE nofy_runtime_binding_v1 SET ",
                "retirement_token=NULL WHERE slot=1 AND ",
                "retirement_token=?",
            ),
        );
        if sqlx::query(stmt)
            .bind(&proof.token)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected()
            != 1
        {
            return Err(invalid("retirement token changed"));
        }
        tx.commit().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        RunState, history::ExecutionRecord, interjection::PendingInterjection,
        registry::ModuleDefinition, runtime_contract::ProgramSubmission,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    #[derive(Default)]
    struct Policy {
        deny: Arc<AtomicBool>,
        busy: Arc<AtomicBool>,
        entered: AtomicUsize,
        released: Arc<AtomicUsize>,
    }
    struct Permit(Arc<AtomicBool>, Arc<AtomicUsize>);
    impl Drop for Permit {
        fn drop(&mut self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl CommitPermit for Permit {
        fn validate(&self, _kind: &str, _modules: &[&ModuleDefinition]) -> Result<(), Error> {
            if self.0.load(Ordering::SeqCst) {
                Err(invalid("fixture declaration denied"))
            } else {
                Ok(())
            }
        }
    }
    impl CommitAdmission for Policy {
        fn identity(&self) -> &str {
            "native-test-policy/v1"
        }
        fn enter(&self) -> Result<Box<dyn CommitPermit>, Error> {
            if self.busy.load(Ordering::SeqCst) {
                return Err(invalid("fixture loader unavailable"));
            }
            self.entered.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Permit(self.deny.clone(), self.released.clone())))
        }
    }
    async fn contract(url: &str, raw_url: &str) {
        let policy = Arc::new(Policy::default());
        let raw = NetworkRuntimeCore::connect(raw_url).await.unwrap();
        let raw_key = format!("raw/{}", uuid::Uuid::new_v4());
        let raw_proof = raw
            .acquire_lease(raw_key, "worker".into(), Duration::from_secs(30))
            .await
            .unwrap();
        assert!(
            NetworkRuntimeCore::connect_managed(raw_url, "test-management".into(), policy.clone())
                .await
                .is_err()
        );
        raw.release_lease(&raw_proof).await.unwrap();

        // This fixture requires its own fresh database, never a populated
        // standalone runtime or production Host.
        let stale = NetworkRuntimeCore::connect(url).await.unwrap();
        let a = NetworkRuntimeCore::connect_managed(url, "test-management".into(), policy.clone())
            .await
            .unwrap();
        let b = NetworkRuntimeCore::connect_managed(url, "test-management".into(), policy.clone())
            .await
            .unwrap();
        assert!(
            a.acquire_lease(
                "producer-only".into(),
                "worker".into(),
                Duration::from_secs(30)
            )
            .await
            .is_err()
        );
        let (a, scheduler) = a.activate_scheduler(Duration::from_secs(60)).await.unwrap();
        assert!(b.activate_scheduler(Duration::from_secs(60)).await.is_err());
        assert_eq!(a.authority_identity(), b.authority_identity());
        assert!(NetworkRuntimeCore::connect(url).await.is_err());
        assert!(
            NetworkRuntimeCore::connect_managed(url, "foreign-deployment".into(), policy.clone())
                .await
                .is_err()
        );
        assert!(stale.load("no-such-checkpoint").await.is_err());
        assert!(
            stale
                .inspect_retained_modules(RetentionLimits::default(), (), |_, _, _| Ok(()))
                .await
                .is_err()
        );
        let program = crate::network_storage::test_fixture::compiled_program();
        let prefix = format!("managed-admission/{}", uuid::Uuid::new_v4());
        let job_run = format!("{prefix}/job");
        let user = Some(PendingInterjection {
            text: "admission".into(),
            attachments: vec![],
        });
        let job = ProgramSubmission::for_program(
            &program,
            format!("{prefix}/job-thread"),
            &job_run,
            user.clone(),
        )
        .unwrap();
        policy.deny.store(true, Ordering::SeqCst);
        assert!(a.enqueue_program_job(job.clone()).await.is_err());
        assert!(b.execution_job(&job_run).await.unwrap().is_none());
        let mut check = b.begin().await.unwrap();
        assert!(
            sqlx::query_scalar::<_, i64>(
                "SELECT seq_value FROM nofy_runtime_sequences_v1 WHERE rail='job'"
            )
            .fetch_optional(&mut *check)
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            !b.has_certification(&mut check, &job.composition_digest)
                .await
                .unwrap()
        );
        check.commit().await.unwrap();
        assert_eq!(
            policy.entered.load(Ordering::SeqCst),
            policy.released.load(Ordering::SeqCst)
        );
        policy.deny.store(false, Ordering::SeqCst);
        let queued = a.enqueue_program_job(job.clone()).await.unwrap();
        assert_eq!(queued.sequence, 1);
        let count = policy.entered.load(Ordering::SeqCst);
        b.enqueue_program_job(job.clone()).await.unwrap();
        assert_eq!(policy.entered.load(Ordering::SeqCst), count);

        let root = format!("{prefix}/root");
        let thread = format!("{prefix}/thread");
        let key = program.checkpoint_key(&thread);
        let lease = a
            .acquire_lease(key.clone(), "worker".into(), Duration::from_secs(60))
            .await
            .unwrap();
        let record = ExecutionRecord {
            submission: None,
            run_id: root.clone(),
            thread_id: thread,
            snapshot: program.snapshot.clone(),
            composition: program.composition_identity().into(),
            status: "running".into(),
            outcome: None,
            error: None,
            model_failure: None,
        };
        a.begin_execution(&lease, record.clone(), false)
            .await
            .unwrap();
        let state = a.fenced_state(&lease).unwrap();
        let cp = Checkpoint {
            version: 1,
            revision: 1,
            composition: record.composition.clone(),
            state: RunState::default(),
        };
        state.save(&key, None, cp.clone()).await.unwrap();
        // Rollback to a savepoint must also discard staged declarations.
        let before = policy.entered.load(Ordering::SeqCst);
        let mut tx = a.begin().await.unwrap();
        let marker = tx.administrative_savepoint().await.unwrap();
        tx.stage_declaration("execution", &root, &encode(&record).unwrap())
            .unwrap();
        tx.administrative_finish(marker, false).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(policy.entered.load(Ordering::SeqCst), before);

        let receipt = a.begin_retirement().await.unwrap();
        assert_eq!(
            b.pending_retirement().await.unwrap().as_ref(),
            Some(&receipt)
        );
        let reopened =
            NetworkRuntimeCore::connect_managed(url, "test-management".into(), policy.clone())
                .await
                .unwrap();
        assert_eq!(
            reopened.pending_retirement().await.unwrap().as_ref(),
            Some(&receipt)
        );
        policy.busy.store(true, Ordering::SeqCst);
        let later = ProgramSubmission::for_program(
            &program,
            format!("{prefix}/next-thread"),
            format!("{prefix}/next"),
            user,
        )
        .unwrap();
        assert!(b.enqueue_program_job(later.clone()).await.is_err());
        assert!(b.execution_job(&later.run_id).await.unwrap().is_none());
        // Fenced receipt/state and inherited aux persist while declaration
        // admission is unavailable and retirement remains durable.
        let mut next = cp.clone();
        next.revision = 2;
        state.save(&key, Some(1), next).await.unwrap();
        let unknown = Checkpoint {
            version: 1,
            revision: 1,
            composition: "opaque-original-root-auxiliary".into(),
            state: RunState::default(),
        };
        let aux = format!("{prefix}/aux");
        state.save(&aux, None, unknown.clone()).await.unwrap();
        assert!(
            b.save(&format!("{prefix}/unowned"), None, unknown.clone())
                .await
                .is_err()
        );
        let other = a
            .acquire_lease(
                format!("{prefix}/foreign"),
                "foreign".into(),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert!(
            a.fenced_state(&other)
                .unwrap()
                .save(&format!("{prefix}/foreign-aux"), None, unknown)
                .await
                .is_err()
        );
        a.release_lease(&other).await.unwrap();
        let cut = b
            .inspect_retained_modules(RetentionLimits::default(), (), |_, _, _| Ok(()))
            .await
            .unwrap();
        assert_eq!(cut.coverage.opaque_compositions, 0);
        assert!(cut.coverage.covered_compositions >= 2);
        assert_eq!(policy.entered.load(Ordering::SeqCst), before);
        let mut wrong = receipt.clone();
        wrong.token = uuid::Uuid::new_v4().to_string();
        assert!(b.finish_retirement(&wrong).await.is_err());
        reopened.finish_retirement(&receipt).await.unwrap();
        assert!(b.pending_retirement().await.unwrap().is_none());
        assert!(a.finish_retirement(&receipt).await.is_err());
        // The durable rail is open, but loader refusal is still authoritative.
        assert!(a.enqueue_program_job(later.clone()).await.is_err());
        policy.busy.store(false, Ordering::SeqCst);
        let ok = a.enqueue_program_job(later).await.unwrap();
        assert_eq!(ok.sequence, 2);
        a.release_lease(&lease).await.unwrap();
        scheduler.release().await.unwrap();
        assert!(a.load(&key).await.is_err());
        let (next, new_scheduler) = b.activate_scheduler(Duration::from_secs(60)).await.unwrap();
        assert!(next.load(&key).await.unwrap().is_some());
        assert!(scheduler.renew().await.is_err());
        new_scheduler.release().await.unwrap();
        let (expiring, expiring_scheduler) = b
            .activate_scheduler(Duration::from_millis(250))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(expiring.load(&key).await.is_err());
        assert!(expiring_scheduler.renew().await.is_err());
        let (replacement, replacement_scheduler) =
            b.activate_scheduler(Duration::from_secs(30)).await.unwrap();
        assert!(replacement.load(&key).await.unwrap().is_some());
        assert!(expiring.load(&key).await.is_err());
        assert!(expiring_scheduler.release().await.is_err());
        replacement_scheduler.release().await.unwrap();
    }
    #[tokio::test]
    #[ignore = "requires fresh dedicated native managed PostgreSQL and standalone test databases"]
    async fn postgres_admission_contract() {
        contract(
            &std::env::var("NOFY_TEST_RUNTIME_MANAGED_POSTGRES_URL").unwrap(),
            &std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap(),
        )
        .await;
    }
    #[tokio::test]
    #[ignore = "requires fresh dedicated native managed MySQL and standalone test databases"]
    async fn mysql_admission_contract() {
        contract(
            &std::env::var("NOFY_TEST_RUNTIME_MANAGED_MYSQL_URL").unwrap(),
            &std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap(),
        )
        .await;
    }
}
