//! SQLite implementation of the evaluation persistence contract.
//! The existing schema, journal policy and transactions are preserved.
use super::codec::{
    self, GateAbortDecision, RawEvalRow, RawGateRow, decode_json, encode_generation_i64,
    encode_generation_opt_i64, encode_json, encode_timestamp_ms, ensure_matching_request_digest,
    project_eval_row, project_gate_row, validate_active_gate_capacity, validate_gate_abort,
    validate_pending_eval_capacity,
};
use super::*;
use crate::diagnosis::EvalVerdict;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::sync::Mutex;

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

pub struct SqliteEvalBackend {
    conn: Arc<Mutex<Connection>>,
    db_path: PathBuf,
}

impl SqliteEvalBackend {
    pub fn open(db_path: &Path) -> Result<Self> {
        if !db_path.is_absolute() {
            return Err(EvalError::Invalid(
                "eval database path must be absolute".into(),
            ));
        }
        let mode = nofy_sqlite_journal::JournalMode::for_db_path(db_path);
        let mut conn = mode
            .open_exact(db_path)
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

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: db_path.to_path_buf(),
        })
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
}

#[async_trait::async_trait]
impl EvalPersistence for SqliteEvalBackend {
    fn managed_sqlite_path(&self) -> Option<&Path> {
        Some(&self.db_path)
    }
    async fn insert_eval_run(
        &self,
        eval_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        request: EvalRunRequest,
        initial_diagnosis: EvalDiagnosis,
    ) -> Result<(EvalRunRecord, bool)> {
        let diag_json = initial_diagnosis.to_compact_json()?;
        let req_json = encode_json(&request, "eval request")?;
        let now = now_ms();
        self.run_db(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_err)?;
            if let Some(existing) = read_eval_run_tx(&tx, &eval_id)? {
                ensure_matching_request_digest(
                    &existing.request_digest,
                    &request_digest,
                    "eval_id",
                )?;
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
                    encode_timestamp_ms(now),
                ],
            )
            .map_err(storage_err)?;
            let created = read_eval_run_tx(&tx, &eval_id)?
                .ok_or_else(|| EvalError::Storage("inserted eval row missing".into()))?;
            tx.commit().map_err(storage_err)?;
            Ok((created, true))
        })
        .await
    }

    async fn get_eval_run(&self, eval_id: &str) -> Result<Option<EvalRunRecord>> {
        let id = eval_id.to_owned();
        self.run_db(move |conn| read_eval_run_conn(conn, &id)).await
    }

    async fn list_pending_evals(&self) -> Result<Vec<EvalRunRecord>> {
        self.run_db(move |conn| {
            let mut stmt = conn.prepare(LIST_PENDING_EVALS_SQL).map_err(storage_err)?;
            let rows = stmt
                .query_map([], decode_eval_row)
                .map_err(storage_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage_err)?;
            rows.into_iter().map(project_eval_row).collect()
        })
        .await
    }

    async fn update_eval_stage(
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
                    encode_timestamp_ms(now),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn complete_eval_run(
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
                    encode_timestamp_ms(now),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn save_case_result(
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
        let json = encode_json(result, "case result")?;
        let now = now_ms();
        let incoming = result.clone();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_err)?;
            let previous:Option<(String,Option<String>)>=tx.query_row(
                "SELECT result_json, classification FROM eval_case_results WHERE eval_id=?1 AND arm=?2 AND case_id=?3",
                params![eval_id,arm,case_id], |row| Ok((row.get(0)?,row.get(1)?))
            ).optional().map_err(storage_err)?;
            if let Some((payload,old_class))=previous {
                let old:CaseExecutionResult=serde_json::from_str(&payload).map_err(storage_err)?;
                if immutable_case_projection(&old,old_class.as_deref(),&incoming,class_str.as_deref())? {
                    tx.commit().map_err(storage_err)?;
                    return Ok(());
                }
            }
            tx.execute(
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
                    encode_timestamp_ms(now),
                ],
            )
            .map_err(storage_err)?;
            tx.commit().map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    async fn archived_case_results(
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
                let parsed: CaseExecutionResult = decode_json(&payload, "case result")?;
                out.insert(case_id, parsed);
            }
            Ok(out)
        })
        .await
    }

    async fn get_baseline_cache(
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
                Some(payload) => Ok(Some(decode_json(&payload, "baseline cache")?)),
                None => Ok(None),
            }
        })
        .await
    }

    async fn put_baseline_cache(
        &self,
        cache_key: String,
        baseline_release: String,
        program: String,
        suite_digest: String,
        fixture_digest: String,
        model_identity: String,
        results: &BTreeMap<String, CaseExecutionResult>,
    ) -> Result<()> {
        let payload = encode_json(results, "baseline cache")?;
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
                    encode_timestamp_ms(now),
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    async fn insert_gate(
        &self,
        gate_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        expected_generation: Option<u64>,
        eval_id: Option<String>,
        initial_state: PromotionGateState,
        request: GatePromoteRequest,
    ) -> Result<(PromotionGateRecord, bool)> {
        let req_json = encode_json(&request, "gate request")?;
        let now = now_ms();
        self.run_db(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_err)?;
            if let Some(existing) = read_gate_tx(&tx, &gate_id)? {
                ensure_matching_request_digest(
                    &existing.request_digest,
                    &request_digest,
                    "gate_id",
                )?;
                return Ok((existing, false));
            }
            check_active_gate_capacity(&tx)?;
            let expected_gen_i64 = encode_generation_opt_i64(expected_generation)?;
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
                    encode_timestamp_ms(now),
                ],
            )
            .map_err(storage_err)?;
            let created = read_gate_tx(&tx, &gate_id)?
                .ok_or_else(|| EvalError::Storage("inserted gate row missing".into()))?;
            tx.commit().map_err(storage_err)?;
            Ok((created, true))
        })
        .await
    }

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
    ) -> Result<(PromotionGateRecord, bool)> {
        let gate_req_json = encode_json(&gate_request, "gate request")?;
        let inline_prepared = match inline_eval {
            Some((eval_req_digest, eval_req, eval_diag)) => {
                let eval_req_json = encode_json(&eval_req, "inline eval request")?;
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
        self.run_db(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_err)?;
            if let Some(existing) = read_gate_tx(&tx, &gate_id)? {
                ensure_matching_request_digest(
                    &existing.request_digest,
                    &gate_request_digest,
                    "gate_id",
                )?;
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
                    ensure_matching_request_digest(
                        &existing_eval.request_digest,
                        &eval_req_digest,
                        "inline eval_id",
                    )?;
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
                            encode_timestamp_ms(now),
                        ],
                    )
                    .map_err(storage_err)?;
                }
            }
            let expected_gen_i64 = encode_generation_opt_i64(expected_generation)?;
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
                    encode_timestamp_ms(now),
                ],
            )
            .map_err(storage_err)?;
            let created = read_gate_tx(&tx, &gate_id)?
                .ok_or_else(|| EvalError::Storage("inserted gate row missing".into()))?;
            tx.commit().map_err(storage_err)?;
            Ok((created, true))
        })
        .await
    }

    async fn get_gate(&self, gate_id: &str) -> Result<Option<PromotionGateRecord>> {
        let id = gate_id.to_owned();
        self.run_db(move |conn| read_gate_conn(conn, &id)).await
    }

    async fn has_aborted_gate_for_eval(&self, eval_id: &str) -> Result<bool> {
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

    async fn list_active_gates(&self) -> Result<Vec<PromotionGateRecord>> {
        self.run_db(move |conn| {
            let mut stmt = conn.prepare(LIST_ACTIVE_GATES_SQL).map_err(storage_err)?;
            let rows = stmt
                .query_map([], decode_gate_row)
                .map_err(storage_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage_err)?;
            rows.into_iter().map(project_gate_row).collect()
        })
        .await
    }

    async fn update_gate_state(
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
                params![state_str, error_message, encode_timestamp_ms(now), id,],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn record_gate_promoted(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()> {
        let id = gate_id.to_owned();
        let promoted_gen = encode_generation_i64(receipt.active.generation)?;
        let first_activation = receipt.previous.is_none();
        let receipt_json = encode_json(receipt, "apply receipt")?;
        let now = now_ms();
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE promotion_gates
                 SET state = CASE WHEN ?7 THEN 'accepted'
                                      WHEN abort_requested = 1 THEN ?1
                                      WHEN json_extract(request_json, '$.guard_before_activation') = 1
                                          THEN CASE WHEN json_extract(guard_diagnosis_json, '$.verdict') = 'passed'
                                              THEN 'accepted' ELSE ?1 END
                                      ELSE ?2 END,
                     promoted_generation = ?3,
                     apply_receipt_json = ?4,
                     error_message = CASE
                         WHEN abort_requested = 1 AND error_message IS NULL THEN COALESCE(abort_reason, ?8)
                         ELSE error_message
                     END,
                     updated_at_ms = ?5
                 WHERE gate_id = ?6",
                params![
                    PromotionGateState::RollingBack.as_str(),
                    PromotionGateState::GuardCheck.as_str(),
                    promoted_gen,
                    receipt_json,
                    encode_timestamp_ms(now),
                    id,
                    first_activation,
                    codec::DEFAULT_ABORT_AFTER_ACTIVATION_MSG,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn try_mark_gate_accepted(
        &self,
        gate_id: &str,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<bool> {
        let id = gate_id.to_owned();
        let diag_json = diagnosis.map(EvalDiagnosis::to_compact_json).transpose()?;
        let now = now_ms();
        self.run_db(move |conn| {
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
                        encode_timestamp_ms(now),
                        id,
                    ],
                )
                .map_err(storage_err)?;
            Ok(rows == 1)
        })
        .await
    }

    async fn record_gate_guard_diagnosis(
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
                    encode_timestamp_ms(now),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn record_gate_rolled_back(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()> {
        let id = gate_id.to_owned();
        let rolled_gen = encode_generation_i64(receipt.active.generation)?;
        let receipt_json = encode_json(receipt, "rollback receipt")?;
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
                    encode_timestamp_ms(now),
                    id,
                ],
            )
            .map_err(storage_err)?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn request_gate_abort(
        &self,
        gate_id: &str,
        reason: Option<String>,
    ) -> Result<(PromotionGateRecord, bool)> {
        let id = gate_id.to_owned();
        let now = now_ms();
        self.run_db(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_err)?;
            let Some(existing) = read_gate_tx(&tx, &id)? else {
                return Err(EvalError::NotFound(format!("gate not found: {id}")));
            };
            if validate_gate_abort(&id, &existing)? == GateAbortDecision::AlreadyTerminated {
                return Ok((existing, true));
            }
            tx.execute(
                "UPDATE promotion_gates
                     SET abort_requested = 1,
                         abort_reason = COALESCE(?1, abort_reason),
                         updated_at_ms = ?2
                     WHERE gate_id = ?3",
                params![reason, encode_timestamp_ms(now), id],
            )
            .map_err(storage_err)?;
            let updated = read_gate_tx(&tx, &id)?
                .ok_or_else(|| EvalError::NotFound(format!("gate not found: {id}")))?;
            tx.commit().map_err(storage_err)?;
            Ok((updated, false))
        })
        .await
    }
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
    validate_pending_eval_capacity(pending)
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
    validate_active_gate_capacity(active)
}

fn storage_err(err: impl std::fmt::Display) -> EvalError {
    EvalError::Storage(format!("eval sqlite: {err}"))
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

fn read_eval_run_tx(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<Option<EvalRunRecord>> {
    let raw = tx
        .query_row(SELECT_EVAL_SQL, [id], decode_eval_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(project_eval_row).transpose()
}

fn read_eval_run_conn(conn: &Connection, id: &str) -> Result<Option<EvalRunRecord>> {
    let raw = conn
        .query_row(SELECT_EVAL_SQL, [id], decode_eval_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(project_eval_row).transpose()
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

fn read_gate_tx(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<Option<PromotionGateRecord>> {
    let raw = tx
        .query_row(SELECT_GATE_SQL, [id], decode_gate_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(project_gate_row).transpose()
}

fn read_gate_conn(conn: &Connection, id: &str) -> Result<Option<PromotionGateRecord>> {
    let raw = conn
        .query_row(SELECT_GATE_SQL, [id], decode_gate_row)
        .optional()
        .map_err(storage_err)?;
    raw.map(project_gate_row).transpose()
}
