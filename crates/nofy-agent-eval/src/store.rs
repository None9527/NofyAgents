//! Evaluation storage contract and host-local notification/scratch coordinator.
//! Drivers own SQL and transaction boundaries, never the evaluation engine.

use crate::{
    diagnosis::{CaseClassification, CaseExecutionResult, EvalDiagnosis, EvalStage},
    error::{EvalError, Result},
    spec::{EvalRunRequest, GatePromoteRequest, PromotionGateState},
};
use nofy_agent_runtime::control::ApplyReceipt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, watch};

mod codec;
mod sqlite;
pub use sqlite::SqliteEvalBackend;
#[cfg(feature = "network-storage")]
mod network;
#[cfg(feature = "network-storage")]
pub use network::{NetworkDialect, NetworkEvalBackend};

pub const MAX_PENDING_EVALS: usize = 128;
pub const MAX_ACTIVE_GATES: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalRunRecord {
    pub eval_id: String,
    pub request_digest: String,
    pub system: String,
    pub program: String,
    pub candidate_release: String,
    pub baseline_release: Option<String>,
    pub status: String,
    pub verdict: Option<String>,
    pub stage: String,
    pub primary_failure_class: Option<String>,
    pub request: EvalRunRequest,
    pub diagnosis: Option<EvalDiagnosis>,
    pub error_message: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromotionGateRecord {
    pub gate_id: String,
    pub request_digest: String,
    pub system: String,
    pub candidate_release: String,
    pub baseline_release: Option<String>,
    pub expected_generation: Option<u64>,
    pub promoted_generation: Option<u64>,
    pub rolled_back_generation: Option<u64>,
    pub eval_id: Option<String>,
    pub owns_eval: bool,
    pub state: PromotionGateState,
    pub abort_requested: bool,
    pub abort_reason: Option<String>,
    pub request: GatePromoteRequest,
    pub apply_receipt: Option<ApplyReceipt>,
    pub rollback_receipt: Option<ApplyReceipt>,
    pub guard_diagnosis: Option<EvalDiagnosis>,
    pub error_message: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Public HTTP/API status projection for `GET /api/v1/gates/{gate_id}` and `POST /api/v1/gates`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateStatusView {
    pub gate_id: String,
    pub system: String,
    pub candidate_release: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_release: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promoted_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_before_activation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rolled_back_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval_id: Option<String>,
    pub state: PromotionGateState,
    pub abort_requested: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apply_receipt: Option<ApplyReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_receipt: Option<ApplyReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard_diagnosis: Option<EvalDiagnosis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl From<&PromotionGateRecord> for GateStatusView {
    fn from(rec: &PromotionGateRecord) -> Self {
        Self {
            gate_id: rec.gate_id.clone(),
            system: rec.system.clone(),
            candidate_release: rec.candidate_release.clone(),
            baseline_release: rec.baseline_release.clone(),
            expected_generation: rec.expected_generation,
            promoted_generation: rec.promoted_generation,
            guard_before_activation: rec.request.guard_before_activation,
            rolled_back_generation: rec.rolled_back_generation,
            eval_id: rec.eval_id.clone(),
            state: rec.state,
            abort_requested: rec.abort_requested,
            abort_reason: rec.abort_reason.clone(),
            apply_receipt: rec.apply_receipt.clone(),
            rollback_receipt: rec.rollback_receipt.clone(),
            guard_diagnosis: rec.guard_diagnosis.clone(),
            error: rec.error_message.clone(),
            created_at_ms: rec.created_at_ms,
            updated_at_ms: rec.updated_at_ms,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalSubmitReceipt {
    pub eval_id: String,
    pub status: String,
    pub stage: String,
    pub system: String,
    pub program: String,
    pub candidate_release: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_release: Option<String>,
}

/// A stored independent result is an immutable projection of retained
/// evidence, not a mutable latest run. Old shared-evaluation rows preserve
/// their legacy replacement semantics. True means exact idempotent replay.
pub(crate) fn immutable_case_projection(
    old: &CaseExecutionResult,
    old_classification: Option<&str>,
    new: &CaseExecutionResult,
    new_classification: Option<&str>,
) -> Result<bool> {
    if old.case_evidence.is_none() && new.case_evidence.is_none() {
        return Ok(false);
    }
    if old == new && old_classification == new_classification {
        Ok(true)
    } else {
        Err(EvalError::Conflict(
            "independent eval case score projection is immutable".into(),
        ))
    }
}

/// A trusted, durable evaluation backend. Operations denote business-level
/// transactions, not arbitrary SQL or independent CRUD repositories.
///
/// All backends must preserve immutable request-digest identity, bounded queue
/// admission, atomic gate+inline-eval creation, conditional acceptance vs abort,
/// and persisted recovery state. A successful result certifies commit; a failed
/// or unknown commit must be reconciled before replaying an effect. A backend
/// does not grant permission to run multiple independent schedulers against the
/// same namespace: distributed worker ownership is a separate contract.
#[async_trait::async_trait]
pub trait EvalPersistence: Send + Sync {
    /// A real local database file requiring the host's managed-file protection.
    /// Network database backends return None; never synthesize a fake path.
    fn managed_sqlite_path(&self) -> Option<&Path> {
        None
    }
    /// Non-file backends return a stable durable identity, not a URI/secret.
    fn storage_identity(&self) -> Option<&str> {
        None
    }

    /// Atomic idempotent admission: same ID/digest replays; differing digest conflicts. Capacity check and insertion share one transaction.
    async fn insert_eval_run(
        &self,
        eval_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        request: EvalRunRequest,
        initial_diagnosis: EvalDiagnosis,
    ) -> Result<(EvalRunRecord, bool)>;
    async fn get_eval_run(&self, eval_id: &str) -> Result<Option<EvalRunRecord>>;
    /// Ordered, bounded recovery list excluding inline evaluations owned by active gates.
    async fn list_pending_evals(&self) -> Result<Vec<EvalRunRecord>>;
    async fn update_eval_stage(
        &self,
        eval_id: &str,
        status: &str,
        stage: EvalStage,
        baseline_release: Option<String>,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<()>;
    async fn complete_eval_run(
        &self,
        eval_id: &str,
        diagnosis: &EvalDiagnosis,
        error_message: Option<String>,
    ) -> Result<()>;
    async fn save_case_result(
        &self,
        eval_id: &str,
        arm: &str,
        classification: Option<CaseClassification>,
        result: &CaseExecutionResult,
    ) -> Result<()>;
    /// Return all archived versions; the facade filters current scoring versions.
    async fn archived_case_results(
        &self,
        eval_id: &str,
        arm: &str,
    ) -> Result<BTreeMap<String, CaseExecutionResult>>;
    async fn get_baseline_cache(
        &self,
        cache_key: &str,
    ) -> Result<Option<BTreeMap<String, CaseExecutionResult>>>;
    async fn put_baseline_cache(
        &self,
        cache_key: String,
        baseline_release: String,
        program: String,
        suite_digest: String,
        fixture_digest: String,
        model_identity: String,
        results: &BTreeMap<String, CaseExecutionResult>,
    ) -> Result<()>;
    /// Atomic idempotent gate admission, including capacity enforcement.
    async fn insert_gate(
        &self,
        gate_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        expected_generation: Option<u64>,
        eval_id: Option<String>,
        initial_state: PromotionGateState,
        request: GatePromoteRequest,
    ) -> Result<(PromotionGateRecord, bool)>;
    /// Persist inline evaluation and its owning gate atomically, or neither.
    async fn insert_gate_with_inline_eval(
        &self,
        gate_id: String,
        gate_request_digest: String,
        baseline_release: Option<String>,
        expected_generation: Option<u64>,
        eval_id: String,
        initial_state: PromotionGateState,
        gate_request: GatePromoteRequest,
        inline_eval: Option<(String, EvalRunRequest, EvalDiagnosis)>,
    ) -> Result<(PromotionGateRecord, bool)>;
    async fn get_gate(&self, gate_id: &str) -> Result<Option<PromotionGateRecord>>;
    async fn has_aborted_gate_for_eval(&self, eval_id: &str) -> Result<bool>;
    async fn list_active_gates(&self) -> Result<Vec<PromotionGateRecord>>;
    async fn update_gate_state(
        &self,
        gate_id: &str,
        state: PromotionGateState,
        error_message: Option<String>,
    ) -> Result<()>;
    async fn record_gate_promoted(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()>;
    /// Atomic conditional guard_check -> accepted; false if the state or abort flag prevents acceptance.
    async fn try_mark_gate_accepted(
        &self,
        gate_id: &str,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<bool>;
    async fn record_gate_guard_diagnosis(
        &self,
        gate_id: &str,
        next_state: PromotionGateState,
        diagnosis: &EvalDiagnosis,
        error_message: Option<String>,
    ) -> Result<()>;
    async fn record_gate_rolled_back(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()>;
    /// Serialize with acceptance and return the persisted result, not an optimistic flag.
    async fn request_gate_abort(
        &self,
        gate_id: &str,
        reason: Option<String>,
    ) -> Result<(PromotionGateRecord, bool)>;
}

/// Host-facing facade: local scratch, notifications and scoring-version filtering
/// are independent of the persistence implementation.
#[derive(Clone)]
pub struct EvalStore {
    backend: Arc<dyn EvalPersistence>,
    eval_dir: PathBuf,
    scratch_dir: PathBuf,
    changes: watch::Sender<u64>,
    wake: Arc<Notify>,
}

fn directories(state_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    if !state_dir.is_absolute() {
        return Err(EvalError::Invalid(
            "eval store state_dir must be absolute".into(),
        ));
    }
    let canonical_state = std::fs::canonicalize(state_dir)
        .map_err(|e| EvalError::Storage(format!("canonicalize state_dir: {e}")))?;
    let eval_dir = canonical_state.join("eval");
    let _dir_guard = nofy_fs::private::ensure_private_dir(&eval_dir)
        .map_err(|e| EvalError::Storage(format!("ensure eval directory: {e}")))?;
    let scratch_dir = eval_dir.join("scratch");
    let _scratch_guard = nofy_fs::private::ensure_private_dir(&scratch_dir)
        .map_err(|e| EvalError::Storage(format!("ensure eval scratch directory: {e}")))?;

    Ok((eval_dir, scratch_dir))
}

// A mode selection is also a storage authority decision. Persist it without
// secrets and fail closed on a changed binding; do not silently fork history.
fn bind_storage(eval_dir: &Path, expected: &str) -> Result<()> {
    let marker = eval_dir.join("storage.binding");
    let existing = || -> Result<Option<String>> {
        let metadata = match std::fs::symlink_metadata(&marker) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(EvalError::Storage(
                    "cannot inspect Eval storage binding".into(),
                ));
            }
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 256 {
            return Err(EvalError::Storage("invalid Eval storage binding".into()));
        }
        let file = nofy_fs::path::open_no_follow(std::fs::OpenOptions::new().read(true), &marker)
            .map_err(|_| EvalError::Storage("cannot open Eval storage binding".into()))?;
        let mut value = String::new();
        file.take(257)
            .read_to_string(&mut value)
            .map_err(|_| EvalError::Storage("cannot read Eval storage binding".into()))?;
        Ok(Some(value))
    };
    if existing()?.is_none() {
        if expected != "sqlite-v1" && eval_dir.join("eval.sqlite").symlink_metadata().is_ok() {
            return Err(EvalError::Conflict(
                "existing local Eval history requires explicit migration".into(),
            ));
        }
        let mut temp = tempfile::NamedTempFile::new_in(eval_dir)
            .map_err(|_| EvalError::Storage("create Eval storage binding".into()))?;
        temp.write_all(expected.as_bytes())
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|_| EvalError::Storage("write Eval storage binding".into()))?;
        // No replacement: a racing initializer may have claimed another backend.
        if nofy_fs::durable::persist_new_file(temp, &marker).is_err() && existing()?.is_none() {
            return Err(EvalError::Storage("persist Eval storage binding".into()));
        }
        nofy_fs::durable::sync_directory(eval_dir)
            .map_err(|_| EvalError::Storage("sync Eval storage binding".into()))?;
    }
    if existing()?.as_deref() != Some(expected) {
        return Err(EvalError::Conflict(
            "Eval storage backend changed; explicit migration required".into(),
        ));
    }
    Ok(())
}

impl EvalStore {
    /// Existing desktop default: an authoritative SQLite file.
    pub fn open(state_dir: &Path) -> Result<Self> {
        let (eval_dir, scratch_dir) = directories(state_dir)?;
        bind_storage(&eval_dir, "sqlite-v1")?;
        let backend = Arc::new(SqliteEvalBackend::open(&eval_dir.join("eval.sqlite"))?);
        Ok(Self::from_parts(eval_dir, scratch_dir, backend))
    }

    /// Inject an initialized durable backend; filesystem access remains local
    /// to the host and is used only for verifier workspaces.
    pub fn with_backend(state_dir: &Path, backend: Arc<dyn EvalPersistence>) -> Result<Self> {
        let (eval_dir, scratch_dir) = directories(state_dir)?;
        match backend.managed_sqlite_path() {
            Some(path) => {
                if path != eval_dir.join("eval.sqlite") {
                    return Err(EvalError::Invalid(
                        "injected local Eval database must match the authoritative path".into(),
                    ));
                }
                bind_storage(&eval_dir, "sqlite-v1")?;
            }
            None => {
                let id = backend
                    .storage_identity()
                    .filter(|id| {
                        !id.is_empty()
                            && id.len() <= 128
                            && id.bytes().all(|b| {
                                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
                            })
                    })
                    .ok_or_else(|| {
                        EvalError::Invalid(
                            "network Eval backend requires a stable durable identity".into(),
                        )
                    })?;
                bind_storage(&eval_dir, &format!("network-v1:{id}"))?;
            }
        }
        Ok(Self::from_parts(eval_dir, scratch_dir, backend))
    }

    fn from_parts(
        eval_dir: PathBuf,
        scratch_dir: PathBuf,
        backend: Arc<dyn EvalPersistence>,
    ) -> Self {
        let (changes, _) = watch::channel(0u64);
        Self {
            backend,
            eval_dir,
            scratch_dir,
            changes,
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.backend.managed_sqlite_path()
    }

    pub fn eval_dir(&self) -> &Path {
        &self.eval_dir
    }
    pub fn scratch_dir(&self) -> &Path {
        &self.scratch_dir
    }
    pub fn observe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    pub fn wake_handle(&self) -> Arc<Notify> {
        self.wake.clone()
    }
    pub fn notify_change(&self) {
        self.changes.send_modify(|seq| *seq = seq.saturating_add(1));
        self.wake.notify_waiters();
    }
    pub async fn insert_eval_run(
        &self,
        eval_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        request: EvalRunRequest,
        initial_diagnosis: EvalDiagnosis,
    ) -> Result<(EvalRunRecord, bool)> {
        let result = self
            .backend
            .insert_eval_run(
                eval_id,
                request_digest,
                baseline_release,
                request,
                initial_diagnosis,
            )
            .await?;
        if result.1 {
            self.notify_change();
        }
        Ok(result)
    }

    pub async fn get_eval_run(&self, eval_id: &str) -> Result<Option<EvalRunRecord>> {
        self.backend.get_eval_run(eval_id).await
    }

    pub async fn list_pending_evals(&self) -> Result<Vec<EvalRunRecord>> {
        self.backend.list_pending_evals().await
    }

    pub async fn update_eval_stage(
        &self,
        eval_id: &str,
        status: &str,
        stage: EvalStage,
        baseline_release: Option<String>,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<()> {
        self.backend
            .update_eval_stage(eval_id, status, stage, baseline_release, diagnosis)
            .await?;
        self.notify_change();
        Ok(())
    }

    pub async fn complete_eval_run(
        &self,
        eval_id: &str,
        diagnosis: &EvalDiagnosis,
        error_message: Option<String>,
    ) -> Result<()> {
        self.backend
            .complete_eval_run(eval_id, diagnosis, error_message)
            .await?;
        self.notify_change();
        Ok(())
    }

    pub async fn save_case_result(
        &self,
        eval_id: &str,
        arm: &str,
        classification: Option<CaseClassification>,
        result: &CaseExecutionResult,
    ) -> Result<()> {
        self.backend
            .save_case_result(eval_id, arm, classification, result)
            .await
    }

    pub async fn load_case_results(
        &self,
        eval_id: &str,
        arm: &str,
    ) -> Result<BTreeMap<String, CaseExecutionResult>> {
        let mut results = self.archived_case_results(eval_id, arm).await?;
        results.retain(|_, row| row.scoring_version == crate::diagnosis::SCORING_VERSION);
        Ok(results)
    }

    pub(crate) async fn archived_case_results(
        &self,
        eval_id: &str,
        arm: &str,
    ) -> Result<BTreeMap<String, CaseExecutionResult>> {
        self.backend.archived_case_results(eval_id, arm).await
    }

    pub async fn get_baseline_cache(
        &self,
        cache_key: &str,
    ) -> Result<Option<BTreeMap<String, CaseExecutionResult>>> {
        self.backend.get_baseline_cache(cache_key).await
    }

    pub async fn put_baseline_cache(
        &self,
        cache_key: String,
        baseline_release: String,
        program: String,
        suite_digest: String,
        fixture_digest: String,
        model_identity: String,
        results: &BTreeMap<String, CaseExecutionResult>,
    ) -> Result<()> {
        self.backend
            .put_baseline_cache(
                cache_key,
                baseline_release,
                program,
                suite_digest,
                fixture_digest,
                model_identity,
                results,
            )
            .await
    }

    pub async fn insert_gate(
        &self,
        gate_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        expected_generation: Option<u64>,
        eval_id: Option<String>,
        initial_state: PromotionGateState,
        request: GatePromoteRequest,
    ) -> Result<(PromotionGateRecord, bool)> {
        let result = self
            .backend
            .insert_gate(
                gate_id,
                request_digest,
                baseline_release,
                expected_generation,
                eval_id,
                initial_state,
                request,
            )
            .await?;
        if result.1 {
            self.notify_change();
        }
        Ok(result)
    }

    pub async fn insert_gate_with_inline_eval(
        &self,
        gate_id: String,
        gate_request_digest: String,
        baseline_release: Option<String>,
        expected_generation: Option<u64>,
        eval_id: String,
        initial_state: PromotionGateState,
        gate_request: GatePromoteRequest,
        inline_eval: Option<(String, EvalRunRequest, EvalDiagnosis)>,
    ) -> Result<(PromotionGateRecord, bool)> {
        let result = self
            .backend
            .insert_gate_with_inline_eval(
                gate_id,
                gate_request_digest,
                baseline_release,
                expected_generation,
                eval_id,
                initial_state,
                gate_request,
                inline_eval,
            )
            .await?;
        if result.1 {
            self.notify_change();
        }
        Ok(result)
    }

    pub async fn get_gate(&self, gate_id: &str) -> Result<Option<PromotionGateRecord>> {
        self.backend.get_gate(gate_id).await
    }

    pub async fn has_aborted_gate_for_eval(&self, eval_id: &str) -> Result<bool> {
        self.backend.has_aborted_gate_for_eval(eval_id).await
    }

    pub async fn list_active_gates(&self) -> Result<Vec<PromotionGateRecord>> {
        self.backend.list_active_gates().await
    }

    pub async fn update_gate_state(
        &self,
        gate_id: &str,
        state: PromotionGateState,
        error_message: Option<String>,
    ) -> Result<()> {
        self.backend
            .update_gate_state(gate_id, state, error_message)
            .await?;
        self.notify_change();
        Ok(())
    }

    pub async fn record_gate_promoted(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()> {
        self.backend.record_gate_promoted(gate_id, receipt).await?;
        self.notify_change();
        Ok(())
    }

    pub async fn try_mark_gate_accepted(
        &self,
        gate_id: &str,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<bool> {
        let result = self
            .backend
            .try_mark_gate_accepted(gate_id, diagnosis)
            .await?;
        if result {
            self.notify_change();
        }
        Ok(result)
    }

    pub async fn record_gate_guard_diagnosis(
        &self,
        gate_id: &str,
        next_state: PromotionGateState,
        diagnosis: &EvalDiagnosis,
        error_message: Option<String>,
    ) -> Result<()> {
        self.backend
            .record_gate_guard_diagnosis(gate_id, next_state, diagnosis, error_message)
            .await?;
        self.notify_change();
        Ok(())
    }

    pub async fn record_gate_rolled_back(
        &self,
        gate_id: &str,
        receipt: &ApplyReceipt,
    ) -> Result<()> {
        self.backend
            .record_gate_rolled_back(gate_id, receipt)
            .await?;
        self.notify_change();
        Ok(())
    }

    pub async fn request_gate_abort(
        &self,
        gate_id: &str,
        reason: Option<String>,
    ) -> Result<(PromotionGateRecord, bool)> {
        let result = self.backend.request_gate_abort(gate_id, reason).await?;
        self.notify_change();
        Ok(result)
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(i64::MAX as u64)) as u64
}
