//! Authoritative SQLite store (`<state_dir>/eval/eval.sqlite`) opened strictly
//! through `nofy-sqlite-journal` and registered in `managed_sqlite_files`.

use crate::{
    diagnosis::{CaseClassification, CaseExecutionResult, EvalDiagnosis, EvalStage, EvalVerdict},
    error::{EvalError, Result},
    spec::{EvalRunRequest, GatePromoteRequest, PromotionGateState},
};
use nofy_agent_runtime::control::ApplyReceipt;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, watch};

pub const MAX_PENDING_EVALS: usize = 128;
pub const MAX_ACTIVE_GATES: usize = 64;

const SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS eval_runs (
    eval_id TEXT PRIMARY KEY,
    request_digest TEXT NOT NULL,
    system TEXT NOT NULL,
    program TEXT NOT NULL,
    candidate_release TEXT NOT NULL,
    baseline_release TEXT,
    status TEXT NOT NULL,
    verdict TEXT,
    stage TEXT NOT NULL,
    primary_failure_class TEXT,
    request_json TEXT NOT NULL,
    diagnosis_json TEXT,
    error_message TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS eval_runs_status_idx
    ON eval_runs(status, created_at_ms);

CREATE TABLE IF NOT EXISTS eval_case_results (
    eval_id TEXT NOT NULL,
    case_id TEXT NOT NULL,
    arm TEXT NOT NULL,
    run_id TEXT NOT NULL,
    passed INTEGER NOT NULL,
    classification TEXT,
    status TEXT NOT NULL,
    result_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (eval_id, case_id, arm)
);

CREATE TABLE IF NOT EXISTS eval_baseline_cache (
    cache_key TEXT PRIMARY KEY,
    baseline_release TEXT NOT NULL,
    program TEXT NOT NULL,
    suite_digest TEXT NOT NULL,
    fixture_digest TEXT NOT NULL,
    model_identity TEXT NOT NULL,
    results_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS promotion_gates (
    gate_id TEXT PRIMARY KEY,
    request_digest TEXT NOT NULL,
    system TEXT NOT NULL,
    candidate_release TEXT NOT NULL,
    baseline_release TEXT,
    expected_generation INTEGER,
    promoted_generation INTEGER,
    rolled_back_generation INTEGER,
    eval_id TEXT,
    owns_eval INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL,
    abort_requested INTEGER NOT NULL DEFAULT 0,
    abort_reason TEXT,
    request_json TEXT NOT NULL,
    apply_receipt_json TEXT,
    rollback_receipt_json TEXT,
    guard_diagnosis_json TEXT,
    error_message TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS promotion_gates_state_idx
    ON promotion_gates(state, created_at_ms);
";

const INSERT_EVAL_SQL: &str = "\
INSERT INTO eval_runs (
    eval_id, request_digest, system, program, candidate_release, baseline_release,
    status, verdict, stage, primary_failure_class, request_json, diagnosis_json,
    error_message, created_at_ms, updated_at_ms
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, ?11, NULL, ?12, ?12)";

const SELECT_EVAL_SQL: &str = "\
SELECT eval_id, request_digest, system, program, candidate_release, baseline_release,
       status, verdict, stage, primary_failure_class, request_json, diagnosis_json,
       error_message, created_at_ms, updated_at_ms
FROM eval_runs WHERE eval_id = ?1";

const LIST_PENDING_EVALS_SQL: &str = "\
SELECT eval_id, request_digest, system, program, candidate_release, baseline_release,
       status, verdict, stage, primary_failure_class, request_json, diagnosis_json,
       error_message, created_at_ms, updated_at_ms
FROM eval_runs
WHERE status IN ('queued', 'evaluating')
  AND NOT EXISTS (
      SELECT 1 FROM promotion_gates g
      WHERE g.eval_id = eval_runs.eval_id
        AND g.owns_eval = 1
        AND g.state IN ('candidate', 'evaluating', 'promoting', 'guard_check', 'rolling_back')
  )
ORDER BY created_at_ms ASC, eval_id ASC
LIMIT 16";

const UPSERT_CASE_RESULT_SQL: &str = "\
INSERT INTO eval_case_results (
    eval_id, case_id, arm, run_id, passed, classification, status, result_json, created_at_ms
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
ON CONFLICT(eval_id, case_id, arm) DO UPDATE SET
    run_id = excluded.run_id,
    passed = excluded.passed,
    classification = excluded.classification,
    status = excluded.status,
    result_json = excluded.result_json,
    created_at_ms = excluded.created_at_ms";

const INSERT_GATE_SQL: &str = "\
INSERT INTO promotion_gates (
    gate_id, request_digest, system, candidate_release, baseline_release,
    expected_generation, promoted_generation, rolled_back_generation, eval_id,
    owns_eval, state, abort_requested, abort_reason, request_json, apply_receipt_json,
    rollback_receipt_json, guard_diagnosis_json, error_message,
    created_at_ms, updated_at_ms
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7,
    ?8, ?9, 0, NULL, ?10, NULL, NULL, NULL, NULL, ?11, ?11
)";

const SELECT_GATE_SQL: &str = "\
SELECT gate_id, request_digest, system, candidate_release, baseline_release,
       expected_generation, promoted_generation, rolled_back_generation, eval_id,
       owns_eval, state, abort_requested, abort_reason, request_json, apply_receipt_json,
       rollback_receipt_json, guard_diagnosis_json, error_message,
       created_at_ms, updated_at_ms
FROM promotion_gates WHERE gate_id = ?1";

const LIST_ACTIVE_GATES_SQL: &str = "\
SELECT gate_id, request_digest, system, candidate_release, baseline_release,
       expected_generation, promoted_generation, rolled_back_generation, eval_id,
       owns_eval, state, abort_requested, abort_reason, request_json, apply_receipt_json,
       rollback_receipt_json, guard_diagnosis_json, error_message,
       created_at_ms, updated_at_ms
FROM promotion_gates
WHERE state IN ('candidate', 'evaluating', 'promoting', 'guard_check', 'rolling_back')
ORDER BY created_at_ms ASC, gate_id ASC
LIMIT 16";

#[derive(Clone, Debug)]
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

#[derive(Clone, Debug)]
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

#[derive(Clone)]
pub struct EvalStore {
    conn: Arc<Mutex<Connection>>,
    db_path: PathBuf,
    eval_dir: PathBuf,
    scratch_dir: PathBuf,
    changes: watch::Sender<u64>,
    wake: Arc<Notify>,
}

impl EvalStore {
    /// Open or initialize `<state_dir>/eval/eval.sqlite` through `nofy-sqlite-journal`.
    pub fn open(state_dir: &Path) -> Result<Self> {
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

        let db_path = eval_dir.join("eval.sqlite");
        let mode = nofy_sqlite_journal::JournalMode::for_db_path(&db_path);
        let mut conn = mode
            .open_exact(&db_path)
            .map_err(|e| EvalError::Storage(format!("open eval.sqlite: {e}")))?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|e| EvalError::Storage(format!("eval.sqlite synchronous pragma: {e}")))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| EvalError::Storage(format!("eval.sqlite init tx: {e}")))?;
        tx.execute_batch(SCHEMA_SQL)
            .map_err(|e| EvalError::Storage(format!("eval.sqlite schema: {e}")))?;
        ensure_promotion_gates_owns_eval_column(&tx)?;
        tx.commit()
            .map_err(|e| EvalError::Storage(format!("eval.sqlite commit schema: {e}")))?;

        let (changes, _) = watch::channel(0u64);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path,
            eval_dir,
            scratch_dir,
            changes,
            wake: Arc::new(Notify::new()),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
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
        self.changes.send_modify(|seq| {
            *seq = seq.saturating_add(1);
        });
        self.wake.notify_waiters();
    }

    async fn run_db<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| EvalError::Storage("eval store connection lock poisoned".into()))?;
            f(&mut guard)
        })
        .await
        .map_err(|e| EvalError::Storage(format!("eval store task join error: {e}")))?
    }

    /// Insert a new evaluation run idempotently. Returns `(record, created_new)`.
    pub async fn insert_eval_run(
        &self,
        eval_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        request: EvalRunRequest,
        initial_diagnosis: EvalDiagnosis,
    ) -> Result<(EvalRunRecord, bool)> {
        let diag_json = initial_diagnosis.to_compact_json()?;
        let req_json = serde_json::to_string(&request)
            .map_err(|e| EvalError::Storage(format!("serialize eval request: {e}")))?;
        let now = now_ms();
        let outcome = self
            .run_db(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_err)?;
                if let Some(existing) = read_eval_run_tx(&tx, &eval_id)? {
                    if existing.request_digest != request_digest {
                        return Err(EvalError::Conflict(
                            "eval_id already exists with a different request".into(),
                        ));
                    }
                    return Ok((existing, false));
                }
                check_pending_eval_capacity(&tx)?;
                tx.execute(
                    INSERT_EVAL_SQL,
                    params![
                        eval_id,
                        request_digest,
                        request.system,
                        request.program,
                        request.candidate_release,
                        baseline_release,
                        "queued",
                        EvalVerdict::Running.as_str(),
                        EvalStage::Queued.as_str(),
                        req_json,
                        diag_json,
                        i64::try_from(now).unwrap_or(i64::MAX),
                    ],
                )
                .map_err(storage_err)?;
                let created = read_eval_run_tx(&tx, &eval_id)?
                    .ok_or_else(|| EvalError::Storage("inserted eval row missing".into()))?;
                tx.commit().map_err(storage_err)?;
                Ok((created, true))
            })
            .await?;
        if outcome.1 {
            self.notify_change();
        }
        Ok(outcome)
    }

    pub async fn get_eval_run(&self, eval_id: &str) -> Result<Option<EvalRunRecord>> {
        let id = eval_id.to_owned();
        self.run_db(move |conn| read_eval_run_conn(conn, &id)).await
    }

    pub async fn list_pending_evals(&self) -> Result<Vec<EvalRunRecord>> {
        self.run_db(move |conn| {
            let mut stmt = conn.prepare(LIST_PENDING_EVALS_SQL).map_err(storage_err)?;
            let rows = stmt
                .query_map([], decode_eval_row)
                .map_err(storage_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage_err)?;
            rows.into_iter().map(parse_eval_row).collect()
        })
        .await
    }

    pub async fn update_eval_stage(
        &self,
        eval_id: &str,
        status: &str,
        stage: EvalStage,
        baseline_release: Option<String>,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<()> {
        let id = eval_id.to_owned();
        let status = status.to_owned();
        let stage_str = stage.as_str().to_owned();
        let diag_json = diagnosis.map(EvalDiagnosis::to_compact_json).transpose()?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE eval_runs
                 SET status = ?1,
                     stage = ?2,
                     baseline_release = COALESCE(?3, baseline_release),
                     diagnosis_json = COALESCE(?4, diagnosis_json),
                     updated_at_ms = ?5
                 WHERE eval_id = ?6",
                params![
                    status,
                    stage_str,
                    baseline_release,
                    diag_json,
                    i64::try_from(now).unwrap_or(i64::MAX),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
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
        let id = eval_id.to_owned();
        let verdict = diagnosis.verdict.as_str().to_owned();
        let stage = diagnosis.stage.as_str().to_owned();
        let primary = diagnosis
            .primary_failure_class
            .map(|c| c.as_str().to_owned());
        let diag_json = diagnosis.to_compact_json()?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE eval_runs
                 SET status = ?1,
                     verdict = ?1,
                     stage = ?2,
                     primary_failure_class = ?3,
                     diagnosis_json = ?4,
                     error_message = ?5,
                     updated_at_ms = ?6
                 WHERE eval_id = ?7",
                params![
                    verdict,
                    stage,
                    primary,
                    diag_json,
                    error_message,
                    i64::try_from(now).unwrap_or(i64::MAX),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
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
        let eval_id = eval_id.to_owned();
        let case_id = result.case_id.clone();
        let arm = arm.to_owned();
        let run_id = result.run_id.clone();
        let passed = i64::from(result.passed);
        let class_str = classification.map(|c| c.as_str().to_owned());
        let status = result.status.clone();
        let json = serde_json::to_string(result)
            .map_err(|e| EvalError::Storage(format!("serialize case result: {e}")))?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                UPSERT_CASE_RESULT_SQL,
                params![
                    eval_id,
                    case_id,
                    arm,
                    run_id,
                    passed,
                    class_str,
                    status,
                    json,
                    i64::try_from(now).unwrap_or(i64::MAX),
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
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
        let eval_id = eval_id.to_owned();
        let arm = arm.to_owned();
        self.run_db(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT case_id, result_json FROM eval_case_results
                     WHERE eval_id = ?1 AND arm = ?2",
                )
                .map_err(storage_err)?;
            let rows = stmt
                .query_map(params![eval_id, arm], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(storage_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage_err)?;
            let mut out = BTreeMap::new();
            for (case_id, payload) in rows {
                let parsed: CaseExecutionResult = serde_json::from_str(&payload)
                    .map_err(|e| EvalError::Storage(format!("decode case result: {e}")))?;
                out.insert(case_id, parsed);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_baseline_cache(
        &self,
        cache_key: &str,
    ) -> Result<Option<BTreeMap<String, CaseExecutionResult>>> {
        let key = cache_key.to_owned();
        self.run_db(move |conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT results_json FROM eval_baseline_cache WHERE cache_key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_err)?;
            match raw {
                Some(payload) => {
                    let parsed: BTreeMap<String, CaseExecutionResult> =
                        serde_json::from_str(&payload).map_err(|e| {
                            EvalError::Storage(format!("decode baseline cache: {e}"))
                        })?;
                    Ok(Some(parsed))
                }
                None => Ok(None),
            }
        })
        .await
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
        let payload = serde_json::to_string(results)
            .map_err(|e| EvalError::Storage(format!("serialize baseline cache: {e}")))?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "INSERT INTO eval_baseline_cache (
                    cache_key, baseline_release, program, suite_digest,
                    fixture_digest, model_identity, results_json, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(cache_key) DO UPDATE SET
                    results_json = excluded.results_json,
                    created_at_ms = excluded.created_at_ms",
                params![
                    cache_key,
                    baseline_release,
                    program,
                    suite_digest,
                    fixture_digest,
                    model_identity,
                    payload,
                    i64::try_from(now).unwrap_or(i64::MAX),
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    /// Insert a new promotion gate idempotently. Returns `(record, created_new)`.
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
        let req_json = serde_json::to_string(&request)
            .map_err(|e| EvalError::Storage(format!("serialize gate request: {e}")))?;
        let now = now_ms();
        let outcome = self
            .run_db(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_err)?;
                if let Some(existing) = read_gate_tx(&tx, &gate_id)? {
                    if existing.request_digest != request_digest {
                        return Err(EvalError::Conflict(
                            "gate_id already exists with a different request".into(),
                        ));
                    }
                    return Ok((existing, false));
                }
                check_active_gate_capacity(&tx)?;
                let expected_gen_i64 = expected_generation
                    .map(|g| i64::try_from(g).map_err(storage_err))
                    .transpose()?;
                tx.execute(
                    INSERT_GATE_SQL,
                    params![
                        gate_id,
                        request_digest,
                        request.system,
                        request.candidate_release,
                        baseline_release,
                        expected_gen_i64,
                        eval_id,
                        0i64,
                        initial_state.as_str(),
                        req_json,
                        i64::try_from(now).unwrap_or(i64::MAX),
                    ],
                )
                .map_err(storage_err)?;
                let created = read_gate_tx(&tx, &gate_id)?
                    .ok_or_else(|| EvalError::Storage("inserted gate row missing".into()))?;
                tx.commit().map_err(storage_err)?;
                Ok((created, true))
            })
            .await?;
        if outcome.1 {
            self.notify_change();
        }
        Ok(outcome)
    }

    /// Insert a promotion gate and optional inline evaluation run atomically in one
    /// SQLite transaction so the background worker never observes the inline eval
    /// before its owning gate exists.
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
        let gate_req_json = serde_json::to_string(&gate_request)
            .map_err(|e| EvalError::Storage(format!("serialize gate request: {e}")))?;
        let inline_prepared = match inline_eval {
            Some((eval_req_digest, eval_req, eval_diag)) => {
                let eval_req_json = serde_json::to_string(&eval_req).map_err(|e| {
                    EvalError::Storage(format!("serialize inline eval request: {e}"))
                })?;
                let eval_diag_json = eval_diag.to_compact_json()?;
                Some((
                    eval_req_digest,
                    eval_req.system,
                    eval_req.program,
                    eval_req.candidate_release,
                    eval_req_json,
                    eval_diag_json,
                ))
            }
            None => None,
        };
        let now = now_ms();
        let outcome = self
            .run_db(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_err)?;
                if let Some(existing) = read_gate_tx(&tx, &gate_id)? {
                    if existing.request_digest != gate_request_digest {
                        return Err(EvalError::Conflict(
                            "gate_id already exists with a different request".into(),
                        ));
                    }
                    return Ok((existing, false));
                }
                check_active_gate_capacity(&tx)?;
                let owns_eval = inline_prepared.is_some();
                if let Some((
                    eval_req_digest,
                    eval_system,
                    eval_program,
                    eval_candidate,
                    eval_req_json,
                    eval_diag_json,
                )) = inline_prepared
                {
                    if let Some(existing_eval) = read_eval_run_tx(&tx, &eval_id)? {
                        if existing_eval.request_digest != eval_req_digest {
                            return Err(EvalError::Conflict(
                                "inline eval_id already exists with a different request".into(),
                            ));
                        }
                    } else {
                        check_pending_eval_capacity(&tx)?;
                        tx.execute(
                            INSERT_EVAL_SQL,
                            params![
                                eval_id,
                                eval_req_digest,
                                eval_system,
                                eval_program,
                                eval_candidate,
                                baseline_release,
                                "queued",
                                EvalVerdict::Running.as_str(),
                                EvalStage::Queued.as_str(),
                                eval_req_json,
                                eval_diag_json,
                                i64::try_from(now).unwrap_or(i64::MAX),
                            ],
                        )
                        .map_err(storage_err)?;
                    }
                }
                let expected_gen_i64 = expected_generation
                    .map(|g| i64::try_from(g).map_err(storage_err))
                    .transpose()?;
                tx.execute(
                    INSERT_GATE_SQL,
                    params![
                        gate_id,
                        gate_request_digest,
                        gate_request.system,
                        gate_request.candidate_release,
                        baseline_release,
                        expected_gen_i64,
                        eval_id,
                        i64::from(owns_eval),
                        initial_state.as_str(),
                        gate_req_json,
                        i64::try_from(now).unwrap_or(i64::MAX),
                    ],
                )
                .map_err(storage_err)?;
                let created = read_gate_tx(&tx, &gate_id)?
                    .ok_or_else(|| EvalError::Storage("inserted gate row missing".into()))?;
                tx.commit().map_err(storage_err)?;
                Ok((created, true))
            })
            .await?;
        if outcome.1 {
            self.notify_change();
        }
        Ok(outcome)
    }

    pub async fn get_gate(&self, gate_id: &str) -> Result<Option<PromotionGateRecord>> {
        let id = gate_id.to_owned();
        self.run_db(move |conn| read_gate_conn(conn, &id)).await
    }

    pub async fn has_aborted_gate_for_eval(&self, eval_id: &str) -> Result<bool> {
        let id = eval_id.to_owned();
        self.run_db(move |conn| {
            let aborted: bool = conn
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM promotion_gates
                        WHERE eval_id = ?1 AND owns_eval = 1 AND abort_requested = 1
                     )",
                    [id],
                    |row| row.get(0),
                )
                .map_err(storage_err)?;
            Ok(aborted)
        })
        .await
    }

    pub async fn list_active_gates(&self) -> Result<Vec<PromotionGateRecord>> {
        self.run_db(move |conn| {
            let mut stmt = conn.prepare(LIST_ACTIVE_GATES_SQL).map_err(storage_err)?;
            let rows = stmt
                .query_map([], decode_gate_row)
                .map_err(storage_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage_err)?;
            rows.into_iter().map(parse_gate_row).collect()
        })
        .await
    }

    pub async fn update_gate_state(
        &self,
        gate_id: &str,
        state: PromotionGateState,
        error_message: Option<String>,
    ) -> Result<()> {
        let id = gate_id.to_owned();
        let state_str = state.as_str().to_owned();
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE promotion_gates
                 SET state = ?1,
                     error_message = COALESCE(?2, error_message),
                     updated_at_ms = ?3
                 WHERE gate_id = ?4",
                params![
                    state_str,
                    error_message,
                    i64::try_from(now).unwrap_or(i64::MAX),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        self.notify_change();
        Ok(())
    }

    pub async fn record_gate_promoted(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()> {
        let id = gate_id.to_owned();
        let promoted_gen = i64::try_from(receipt.active.generation).map_err(storage_err)?;
        let first_activation = receipt.previous.is_none();
        let receipt_json = serde_json::to_string(receipt)
            .map_err(|e| EvalError::Storage(format!("serialize apply receipt: {e}")))?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE promotion_gates
                 SET state = CASE WHEN ?7 THEN 'accepted'
                                      WHEN abort_requested = 1 THEN ?1 ELSE ?2 END,
                     promoted_generation = ?3,
                     apply_receipt_json = ?4,
                     error_message = CASE
                         WHEN abort_requested = 1 AND error_message IS NULL THEN COALESCE(abort_reason, 'aborted after activation; initiating rollback')
                         ELSE error_message
                     END,
                     updated_at_ms = ?5
                 WHERE gate_id = ?6",
                params![
                    PromotionGateState::RollingBack.as_str(),
                    PromotionGateState::GuardCheck.as_str(),
                    promoted_gen,
                    receipt_json,
                    i64::try_from(now).unwrap_or(i64::MAX),
                    id,
                    first_activation,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        self.notify_change();
        Ok(())
    }

    /// Atomically transition a gate from `guard_check` to `accepted` ONLY when
    /// `abort_requested = 0`. Returns `true` if accepted, or `false` if an abort
    /// raced in (the caller must transition to `rolling_back`).
    pub async fn try_mark_gate_accepted(
        &self,
        gate_id: &str,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<bool> {
        let id = gate_id.to_owned();
        let diag_json = diagnosis.map(EvalDiagnosis::to_compact_json).transpose()?;
        let now = now_ms();
        let accepted = self
            .run_db(move |conn| {
                let rows = conn
                    .execute(
                        "UPDATE promotion_gates
                         SET state = ?1,
                             guard_diagnosis_json = COALESCE(?2, guard_diagnosis_json),
                             updated_at_ms = ?3
                         WHERE gate_id = ?4
                           AND state = 'guard_check'
                           AND abort_requested = 0",
                        params![
                            PromotionGateState::Accepted.as_str(),
                            diag_json,
                            i64::try_from(now).unwrap_or(i64::MAX),
                            id,
                        ],
                    )
                    .map_err(storage_err)?;
                Ok(rows == 1)
            })
            .await?;
        if accepted {
            self.notify_change();
        }
        Ok(accepted)
    }

    pub async fn record_gate_guard_diagnosis(
        &self,
        gate_id: &str,
        next_state: PromotionGateState,
        diagnosis: &EvalDiagnosis,
        error_message: Option<String>,
    ) -> Result<()> {
        let id = gate_id.to_owned();
        let state_str = next_state.as_str().to_owned();
        let diag_json = diagnosis.to_compact_json()?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE promotion_gates
                 SET state = ?1,
                     guard_diagnosis_json = ?2,
                     error_message = COALESCE(?3, error_message),
                     updated_at_ms = ?4
                 WHERE gate_id = ?5",
                params![
                    state_str,
                    diag_json,
                    error_message,
                    i64::try_from(now).unwrap_or(i64::MAX),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        self.notify_change();
        Ok(())
    }

    pub async fn record_gate_rolled_back(
        &self,
        gate_id: &str,
        receipt: &ApplyReceipt,
    ) -> Result<()> {
        let id = gate_id.to_owned();
        let rolled_gen = i64::try_from(receipt.active.generation).map_err(storage_err)?;
        let receipt_json = serde_json::to_string(receipt)
            .map_err(|e| EvalError::Storage(format!("serialize rollback receipt: {e}")))?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE promotion_gates
                 SET state = ?1,
                     rolled_back_generation = ?2,
                     rollback_receipt_json = ?3,
                     updated_at_ms = ?4
                 WHERE gate_id = ?5",
                params![
                    PromotionGateState::RolledBack.as_str(),
                    rolled_gen,
                    receipt_json,
                    i64::try_from(now).unwrap_or(i64::MAX),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        self.notify_change();
        Ok(())
    }

    /// Record an abort request for a promotion gate.
    /// Returns `(updated_record, already_terminal_ok)`.
    pub async fn request_gate_abort(
        &self,
        gate_id: &str,
        reason: Option<String>,
    ) -> Result<(PromotionGateRecord, bool)> {
        let id = gate_id.to_owned();
        let now = now_ms();
        let res = self
            .run_db(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_err)?;
                let Some(existing) = read_gate_tx(&tx, &id)? else {
                    return Err(EvalError::NotFound(format!("gate not found: {id}")));
                };
                if matches!(
                    existing.state,
                    PromotionGateState::Aborted | PromotionGateState::RolledBack
                ) {
                    return Ok((existing, true));
                }
                // After first-release guards pass, activation is the commit point.
                // There is no previous activation to restore after a committed apply.
                if existing.state == PromotionGateState::Promoting
                    && existing.expected_generation.is_none()
                    && (existing.request.guard_cases.is_empty()
                        || existing
                            .guard_diagnosis
                            .as_ref()
                            .is_some_and(|d| d.verdict == crate::diagnosis::EvalVerdict::Passed))
                {
                    return Err(EvalError::Conflict("first activation is committing".into()));
                }
                if existing.state.is_terminal() {
                    return Err(EvalError::Conflict(format!(
                        "gate {id} is already in terminal state {}",
                        existing.state.as_str()
                    )));
                }
                tx.execute(
                    "UPDATE promotion_gates
                     SET abort_requested = 1,
                         abort_reason = COALESCE(?1, abort_reason),
                         updated_at_ms = ?2
                     WHERE gate_id = ?3",
                    params![reason, i64::try_from(now).unwrap_or(i64::MAX), id],
                )
                .map_err(storage_err)?;
                let updated = read_gate_tx(&tx, &id)?
                    .ok_or_else(|| EvalError::NotFound(format!("gate not found: {id}")))?;
                tx.commit().map_err(storage_err)?;
                Ok((updated, false))
            })
            .await?;
        self.notify_change();
        Ok(res)
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(i64::MAX as u64)) as u64
}

fn ensure_promotion_gates_owns_eval_column(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let mut stmt = tx
        .prepare("PRAGMA table_info(promotion_gates)")
        .map_err(storage_err)?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(storage_err)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(storage_err)?;
    if !cols.iter().any(|c| c == "owns_eval") {
        tx.execute(
            "ALTER TABLE promotion_gates ADD COLUMN owns_eval INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(storage_err)?;
    }
    Ok(())
}

fn check_pending_eval_capacity(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let pending: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM eval_runs WHERE status IN ('queued', 'evaluating')",
            [],
            |row| row.get(0),
        )
        .map_err(storage_err)?;
    if usize::try_from(pending).unwrap_or(usize::MAX) >= MAX_PENDING_EVALS {
        return Err(EvalError::Unavailable(format!(
            "evaluation queue capacity exceeded (max {MAX_PENDING_EVALS} pending)"
        )));
    }
    Ok(())
}

fn check_active_gate_capacity(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let active: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM promotion_gates
             WHERE state IN ('candidate', 'evaluating', 'promoting', 'guard_check', 'rolling_back')",
            [],
            |row| row.get(0),
        )
        .map_err(storage_err)?;
    if usize::try_from(active).unwrap_or(usize::MAX) >= MAX_ACTIVE_GATES {
        return Err(EvalError::Unavailable(format!(
            "promotion gate queue capacity exceeded (max {MAX_ACTIVE_GATES} active)"
        )));
    }
    Ok(())
}

fn storage_err(err: impl std::fmt::Display) -> EvalError {
    EvalError::Storage(format!("eval sqlite: {err}"))
}

struct RawEvalRow {
    eval_id: String,
    request_digest: String,
    system: String,
    program: String,
    candidate_release: String,
    baseline_release: Option<String>,
    status: String,
    verdict: Option<String>,
    stage: String,
    primary_failure_class: Option<String>,
    request_json: String,
    diagnosis_json: Option<String>,
    error_message: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn decode_eval_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawEvalRow> {
    Ok(RawEvalRow {
        eval_id: row.get(0)?,
        request_digest: row.get(1)?,
        system: row.get(2)?,
        program: row.get(3)?,
        candidate_release: row.get(4)?,
        baseline_release: row.get(5)?,
        status: row.get(6)?,
        verdict: row.get(7)?,
        stage: row.get(8)?,
        primary_failure_class: row.get(9)?,
        request_json: row.get(10)?,
        diagnosis_json: row.get(11)?,
        error_message: row.get(12)?,
        created_at_ms: row.get(13)?,
        updated_at_ms: row.get(14)?,
    })
}

fn parse_eval_row(raw: RawEvalRow) -> Result<EvalRunRecord> {
    let request: EvalRunRequest = serde_json::from_str(&raw.request_json)
        .map_err(|e| EvalError::Storage(format!("decode eval request: {e}")))?;
    let diagnosis = raw
        .diagnosis_json
        .as_deref()
        .map(serde_json::from_str::<EvalDiagnosis>)
        .transpose()
        .map_err(|e| EvalError::Storage(format!("decode eval diagnosis: {e}")))?;
    Ok(EvalRunRecord {
        eval_id: raw.eval_id,
        request_digest: raw.request_digest,
        system: raw.system,
        program: raw.program,
        candidate_release: raw.candidate_release,
        baseline_release: raw.baseline_release,
        status: raw.status,
        verdict: raw.verdict,
        stage: raw.stage,
        primary_failure_class: raw.primary_failure_class,
        request,
        diagnosis,
        error_message: raw.error_message,
        created_at_ms: u64::try_from(raw.created_at_ms).unwrap_or(0),
        updated_at_ms: u64::try_from(raw.updated_at_ms).unwrap_or(0),
    })
}

fn read_eval_run_tx(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<Option<EvalRunRecord>> {
    let raw = tx
        .query_row(SELECT_EVAL_SQL, [id], decode_eval_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(parse_eval_row).transpose()
}

fn read_eval_run_conn(conn: &Connection, id: &str) -> Result<Option<EvalRunRecord>> {
    let raw = conn
        .query_row(SELECT_EVAL_SQL, [id], decode_eval_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(parse_eval_row).transpose()
}

struct RawGateRow {
    gate_id: String,
    request_digest: String,
    system: String,
    candidate_release: String,
    baseline_release: Option<String>,
    expected_generation: Option<i64>,
    promoted_generation: Option<i64>,
    rolled_back_generation: Option<i64>,
    eval_id: Option<String>,
    owns_eval: i64,
    state: String,
    abort_requested: i64,
    abort_reason: Option<String>,
    request_json: String,
    apply_receipt_json: Option<String>,
    rollback_receipt_json: Option<String>,
    guard_diagnosis_json: Option<String>,
    error_message: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn decode_gate_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawGateRow> {
    Ok(RawGateRow {
        gate_id: row.get(0)?,
        request_digest: row.get(1)?,
        system: row.get(2)?,
        candidate_release: row.get(3)?,
        baseline_release: row.get(4)?,
        expected_generation: row.get(5)?,
        promoted_generation: row.get(6)?,
        rolled_back_generation: row.get(7)?,
        eval_id: row.get(8)?,
        owns_eval: row.get(9)?,
        state: row.get(10)?,
        abort_requested: row.get(11)?,
        abort_reason: row.get(12)?,
        request_json: row.get(13)?,
        apply_receipt_json: row.get(14)?,
        rollback_receipt_json: row.get(15)?,
        guard_diagnosis_json: row.get(16)?,
        error_message: row.get(17)?,
        created_at_ms: row.get(18)?,
        updated_at_ms: row.get(19)?,
    })
}

fn parse_gate_row(raw: RawGateRow) -> Result<PromotionGateRecord> {
    let request: GatePromoteRequest = serde_json::from_str(&raw.request_json)
        .map_err(|e| EvalError::Storage(format!("decode gate request: {e}")))?;
    let apply_receipt = raw
        .apply_receipt_json
        .as_deref()
        .map(serde_json::from_str::<ApplyReceipt>)
        .transpose()
        .map_err(|e| EvalError::Storage(format!("decode apply receipt: {e}")))?;
    let rollback_receipt = raw
        .rollback_receipt_json
        .as_deref()
        .map(serde_json::from_str::<ApplyReceipt>)
        .transpose()
        .map_err(|e| EvalError::Storage(format!("decode rollback receipt: {e}")))?;
    let guard_diagnosis = raw
        .guard_diagnosis_json
        .as_deref()
        .map(serde_json::from_str::<EvalDiagnosis>)
        .transpose()
        .map_err(|e| EvalError::Storage(format!("decode guard diagnosis: {e}")))?;
    Ok(PromotionGateRecord {
        gate_id: raw.gate_id,
        request_digest: raw.request_digest,
        system: raw.system,
        candidate_release: raw.candidate_release,
        baseline_release: raw.baseline_release,
        expected_generation: raw.expected_generation.and_then(|v| u64::try_from(v).ok()),
        promoted_generation: raw.promoted_generation.and_then(|v| u64::try_from(v).ok()),
        rolled_back_generation: raw
            .rolled_back_generation
            .and_then(|v| u64::try_from(v).ok()),
        eval_id: raw.eval_id,
        owns_eval: raw.owns_eval != 0,
        state: PromotionGateState::parse(&raw.state)?,
        abort_requested: raw.abort_requested != 0,
        abort_reason: raw.abort_reason,
        request,
        apply_receipt,
        rollback_receipt,
        guard_diagnosis,
        error_message: raw.error_message,
        created_at_ms: u64::try_from(raw.created_at_ms).unwrap_or(0),
        updated_at_ms: u64::try_from(raw.updated_at_ms).unwrap_or(0),
    })
}

fn read_gate_tx(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<Option<PromotionGateRecord>> {
    let raw = tx
        .query_row(SELECT_GATE_SQL, [id], decode_gate_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(parse_gate_row).transpose()
}

fn read_gate_conn(conn: &Connection, id: &str) -> Result<Option<PromotionGateRecord>> {
    let raw = conn
        .query_row(SELECT_GATE_SQL, [id], decode_gate_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(parse_gate_row).transpose()
}
