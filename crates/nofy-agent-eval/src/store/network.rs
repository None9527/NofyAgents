//! PostgreSQL/MySQL evaluation persistence. SQL is private to this storage role;
//! the engine sees exactly the same business transaction contract as SQLite.
use super::*;
use crate::diagnosis::EvalVerdict;
use serde::de::DeserializeOwned;
use sqlx::{Any, AnyPool, Row, Transaction, any::AnyPoolOptions};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkDialect {
    Postgres,
    MySql,
}

impl NetworkDialect {
    fn from_url(url: &str) -> Result<Self> {
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            Ok(Self::Postgres)
        } else if url.starts_with("mysql://") {
            Ok(Self::MySql)
        } else {
            Err(EvalError::Invalid(
                "evaluation network storage requires a PostgreSQL or MySQL URL".into(),
            ))
        }
    }
}

pub struct NetworkEvalBackend {
    dialect: NetworkDialect,
    pool: AnyPool,
    identity: String,
}

fn db_error(error: sqlx::Error) -> EvalError {
    // Connection URLs and SQL values may contain credentials/user data.
    // Report only error classes and, if available, native error codes.
    let detail = match &error {
        sqlx::Error::Database(e) => {
            format!("database code {}", e.code().as_deref().unwrap_or("unknown"))
        }
        sqlx::Error::PoolTimedOut => "pool timeout".into(),
        sqlx::Error::PoolClosed => "pool closed".into(),
        sqlx::Error::Io(_) => "connection I/O".into(),
        _ => "database operation failed".into(),
    };
    EvalError::Storage(format!("eval network storage: {detail}"))
}

fn encode<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|_| EvalError::Storage("encode evaluation data".into()))
}
fn decode<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|_| EvalError::Storage("decode evaluation data".into()))
}
fn compact(value: &EvalDiagnosis) -> Result<EvalDiagnosis> {
    decode(&value.to_compact_json()?)
}
fn generation(value: Option<u64>) -> Result<Option<u64>> {
    if value.is_some_and(|v| i64::try_from(v).is_err()) {
        return Err(EvalError::Storage(
            "generation exceeds durable integer range".into(),
        ));
    }
    Ok(value)
}

impl NetworkEvalBackend {
    /// One dedicated database/schema per Eval namespace. The host supplies
    /// credentials, and must keep scheduler ownership exclusive.
    pub async fn connect(url: &str) -> Result<Self> {
        let dialect = NetworkDialect::from_url(url)?;
        sqlx::any::install_default_drivers();
        let pool = AnyPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .map_err(db_error)?;
        let mut this = Self {
            dialect,
            pool,
            identity: String::new(),
        };
        this.identity = this.initialize().await?;
        Ok(this)
    }
    pub fn dialect(&self) -> NetworkDialect {
        self.dialect
    }
    pub async fn close(&self) {
        self.pool.close().await;
    }
    fn sql(&self, mysql: &'static str, postgres: &'static str) -> &'static str {
        match self.dialect {
            NetworkDialect::MySql => mysql,
            NetworkDialect::Postgres => postgres,
        }
    }

    async fn initialize(&self) -> Result<String> {
        // A new version uses a separate, immutable schema. MySQL DDL is not
        // transactional: every step is idempotent and version is checked before
        // any business operation. There is no destructive migration here.
        let statements: &[&str] = match self.dialect {
            NetworkDialect::Postgres => &[
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_store_v1 (slot BIGINT PRIMARY KEY, version BIGINT NOT NULL, identity VARCHAR(64) NOT NULL)"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_runs_v1 (id VARCHAR(128) COLLATE "C" PRIMARY KEY, status VARCHAR(128) COLLATE "C" NOT NULL, created_ms BIGINT NOT NULL, payload TEXT NOT NULL)"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_gates_v1 (id VARCHAR(128) COLLATE "C" PRIMARY KEY, state VARCHAR(128) COLLATE "C" NOT NULL, eval_id VARCHAR(128) COLLATE "C", owns_eval BIGINT NOT NULL, abort_requested BIGINT NOT NULL, created_ms BIGINT NOT NULL, payload TEXT NOT NULL)"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_cases_v1 (eval_id VARCHAR(128) COLLATE "C" NOT NULL, case_id VARCHAR(128) COLLATE "C" NOT NULL, arm VARCHAR(128) COLLATE "C" NOT NULL, classification VARCHAR(128) COLLATE "C", payload TEXT NOT NULL, PRIMARY KEY(eval_id, case_id, arm))"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_cache_v1 (id VARCHAR(128) COLLATE "C" PRIMARY KEY, baseline_release VARCHAR(128) COLLATE "C" NOT NULL, program VARCHAR(128) COLLATE "C" NOT NULL, suite_digest VARCHAR(128) COLLATE "C" NOT NULL, fixture_digest VARCHAR(128) COLLATE "C" NOT NULL, model_identity TEXT NOT NULL, created_ms BIGINT NOT NULL, payload TEXT NOT NULL)"#,
                r#"CREATE INDEX IF NOT EXISTS nofy_eval_pending_v1 ON nofy_eval_runs_v1(status,created_ms,id)"#,
                r#"CREATE INDEX IF NOT EXISTS nofy_eval_gate_active_v1 ON nofy_eval_gates_v1(state,created_ms,id)"#,
                r#"CREATE INDEX IF NOT EXISTS nofy_eval_gate_owner_v1 ON nofy_eval_gates_v1(eval_id,owns_eval,state)"#,
            ],
            NetworkDialect::MySql => &[
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_store_v1 (slot BIGINT PRIMARY KEY, version BIGINT NOT NULL, identity VARCHAR(64) NOT NULL) ENGINE=InnoDB"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_runs_v1 (id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin PRIMARY KEY, status VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, created_ms BIGINT NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, INDEX nofy_eval_pending_v1 (status,created_ms,id)) ENGINE=InnoDB"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_gates_v1 (id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin PRIMARY KEY, state VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, eval_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin, owns_eval BIGINT NOT NULL, abort_requested BIGINT NOT NULL, created_ms BIGINT NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, INDEX nofy_eval_gate_active_v1 (state,created_ms,id), INDEX nofy_eval_gate_owner_v1(eval_id,owns_eval,state)) ENGINE=InnoDB"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_cases_v1 (eval_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, case_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, arm VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, classification VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, PRIMARY KEY(eval_id, case_id, arm)) ENGINE=InnoDB"#,
                r#"CREATE TABLE IF NOT EXISTS nofy_eval_cache_v1 (id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin PRIMARY KEY, baseline_release VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, program VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, suite_digest VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, fixture_digest VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL, model_identity LONGTEXT CHARACTER SET utf8mb4 NOT NULL, created_ms BIGINT NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL) ENGINE=InnoDB"#,
            ],
        };
        for &stmt in statements {
            sqlx::query(stmt)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
        }
        let init = match self.dialect {
            NetworkDialect::Postgres => {
                concat!(
                    "INSERT INTO nofy_eval_store_v1(slot, version, identity) ",
                    "VALUES (1, 1, $1) ON CONFLICT(slot) DO NOTHING",
                )
            }
            NetworkDialect::MySql => {
                concat!(
                    "INSERT INTO nofy_eval_store_v1(slot, version, identity) ",
                    "VALUES (1, 1, ?) ON DUPLICATE KEY UPDATE slot = slot",
                )
            }
        };
        sqlx::query(init)
            .bind(uuid::Uuid::new_v4().to_string())
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        let row = sqlx::query("SELECT version,identity FROM nofy_eval_store_v1 WHERE slot=1")
            .fetch_one(&self.pool)
            .await
            .map_err(db_error)?;
        let version: i64 = row.try_get(0).map_err(db_error)?;
        let identity: String = row.try_get(1).map_err(db_error)?;
        if version != 1 || uuid::Uuid::parse_str(&identity).is_err() {
            return Err(EvalError::Storage(
                "unsupported Eval network schema or identity".into(),
            ));
        }
        Ok(identity)
    }

    // Serialize short Eval metadata writes on a DB-owned row. This mirrors
    // SQLite BEGIN IMMEDIATE without trusting an in-process mutex. Never hold
    // this transaction across model calls, verifier execution or Host apply.
    async fn write(&self) -> Result<Transaction<'_, Any>> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let row = sqlx::query(
            "SELECT version,identity FROM nofy_eval_store_v1 WHERE slot = 1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        let version: i64 = row.try_get(0).map_err(db_error)?;
        let identity: String = row.try_get(1).map_err(db_error)?;
        if version != 1 || identity != self.identity {
            return Err(EvalError::Storage(
                "Eval network storage identity changed".into(),
            ));
        }
        Ok(tx)
    }

    async fn eval_in(
        &self,
        tx: &mut Transaction<'_, Any>,
        id: &str,
    ) -> Result<Option<EvalRunRecord>> {
        let statement = self.sql(
            "SELECT payload FROM nofy_eval_runs_v1 WHERE id = ?",
            "SELECT payload FROM nofy_eval_runs_v1 WHERE id = $1",
        );
        let raw = sqlx::query(statement)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        raw.map(|r| decode(&r.try_get::<String, _>(0).map_err(db_error)?))
            .transpose()
    }
    async fn gate_in(
        &self,
        tx: &mut Transaction<'_, Any>,
        id: &str,
    ) -> Result<Option<PromotionGateRecord>> {
        let statement = self.sql(
            "SELECT payload FROM nofy_eval_gates_v1 WHERE id = ?",
            "SELECT payload FROM nofy_eval_gates_v1 WHERE id = $1",
        );
        let raw = sqlx::query(statement)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        raw.map(|r| decode(&r.try_get::<String, _>(0).map_err(db_error)?))
            .transpose()
    }
    async fn add_eval(
        &self,
        tx: &mut Transaction<'_, Any>,
        id: String,
        digest: String,
        baseline: Option<String>,
        request: EvalRunRequest,
        diagnosis: EvalDiagnosis,
    ) -> Result<EvalRunRecord> {
        let row = sqlx::query(
            "SELECT COUNT(*) FROM nofy_eval_runs_v1 WHERE status IN ('queued','evaluating')",
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if row.try_get::<i64, _>(0).map_err(db_error)? >= MAX_PENDING_EVALS as i64 {
            return Err(EvalError::Unavailable(format!(
                "evaluation queue capacity exceeded (max {MAX_PENDING_EVALS} pending)"
            )));
        }
        let now = now_ms();
        let record = EvalRunRecord {
            eval_id: id,
            request_digest: digest,
            system: request.system.clone(),
            program: request.program.clone(),
            candidate_release: request.candidate_release.clone(),
            baseline_release: baseline,
            status: "queued".into(),
            verdict: Some(EvalVerdict::Running.as_str().into()),
            stage: EvalStage::Queued.as_str().into(),
            primary_failure_class: None,
            request,
            diagnosis: Some(compact(&diagnosis)?),
            error_message: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        let stmt = self.sql(
            "INSERT INTO nofy_eval_runs_v1 (id,status,created_ms,payload) VALUES (?,?,?,?)",
            concat!(
                "INSERT INTO nofy_eval_runs_v1 ",
                "(id,status,created_ms,payload) VALUES ($1,$2,$3,$4)",
            ),
        );
        sqlx::query(stmt)
            .bind(&record.eval_id)
            .bind(&record.status)
            .bind(now as i64)
            .bind(encode(&record)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(record)
    }
    async fn replace_eval(
        &self,
        tx: &mut Transaction<'_, Any>,
        mut record: EvalRunRecord,
    ) -> Result<()> {
        record.updated_at_ms = now_ms();
        let stmt = self.sql(
            "UPDATE nofy_eval_runs_v1 SET status=?,payload=? WHERE id=?",
            "UPDATE nofy_eval_runs_v1 SET status=$1,payload=$2 WHERE id=$3",
        );
        sqlx::query(stmt)
            .bind(&record.status)
            .bind(encode(&record)?)
            .bind(&record.eval_id)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(())
    }
    async fn gate_capacity(&self, tx: &mut Transaction<'_, Any>) -> Result<()> {
        let row = sqlx::query(concat!(
            "SELECT COUNT(*) FROM nofy_eval_gates_v1 WHERE state IN ",
            "('candidate','evaluating','promoting','guard_check','rol",
            "ling_back')",
        ))
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if row.try_get::<i64, _>(0).map_err(db_error)? >= MAX_ACTIVE_GATES as i64 {
            return Err(EvalError::Unavailable(format!(
                "promotion gate queue capacity exceeded (max {MAX_ACTIVE_GATES} active)"
            )));
        }
        Ok(())
    }
    async fn add_gate(
        &self,
        tx: &mut Transaction<'_, Any>,
        gate_id: String,
        digest: String,
        baseline: Option<String>,
        expected: Option<u64>,
        eval_id: Option<String>,
        owns: bool,
        state: PromotionGateState,
        request: GatePromoteRequest,
    ) -> Result<PromotionGateRecord> {
        let now = now_ms();
        let record = PromotionGateRecord {
            gate_id,
            request_digest: digest,
            system: request.system.clone(),
            candidate_release: request.candidate_release.clone(),
            baseline_release: baseline,
            expected_generation: generation(expected)?,
            promoted_generation: None,
            rolled_back_generation: None,
            eval_id,
            owns_eval: owns,
            state,
            abort_requested: false,
            abort_reason: None,
            request,
            apply_receipt: None,
            rollback_receipt: None,
            guard_diagnosis: None,
            error_message: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        let stmt = self.sql(
            concat!(
                "INSERT INTO nofy_eval_gates_v1 ",
                "(id,state,eval_id,owns_eval,abort_requested,created_ms,p",
                "ayload) VALUES (?,?,?,?,?,?,?)",
            ),
            concat!(
                "INSERT INTO nofy_eval_gates_v1 ",
                "(id,state,eval_id,owns_eval,abort_requested,created_ms,p",
                "ayload) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            ),
        );
        sqlx::query(stmt)
            .bind(&record.gate_id)
            .bind(state.as_str())
            .bind(&record.eval_id)
            .bind(i64::from(owns))
            .bind(0i64)
            .bind(now as i64)
            .bind(encode(&record)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(record)
    }
    async fn replace_gate(
        &self,
        tx: &mut Transaction<'_, Any>,
        record: &mut PromotionGateRecord,
    ) -> Result<()> {
        record.updated_at_ms = now_ms();
        let stmt = self.sql(
            "UPDATE nofy_eval_gates_v1 SET state=?,abort_requested=?,payload=? WHERE id=?",
            concat!(
                "UPDATE nofy_eval_gates_v1 SET ",
                "state=$1,abort_requested=$2,payload=$3 WHERE id=$4",
            ),
        );
        sqlx::query(stmt)
            .bind(record.state.as_str())
            .bind(i64::from(record.abort_requested))
            .bind(encode(&record)?)
            .bind(&record.gate_id)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl EvalPersistence for NetworkEvalBackend {
    fn storage_identity(&self) -> Option<&str> {
        Some(&self.identity)
    }

    async fn insert_eval_run(
        &self,
        eval_id: String,
        request_digest: String,
        baseline_release: Option<String>,
        request: EvalRunRequest,
        initial_diagnosis: EvalDiagnosis,
    ) -> Result<(EvalRunRecord, bool)> {
        let mut tx = self.write().await?;
        if let Some(record) = self.eval_in(&mut tx, &eval_id).await? {
            if record.request_digest != request_digest {
                return Err(EvalError::Conflict(
                    "eval_id already exists with a different request".into(),
                ));
            }
            return Ok((record, false));
        }
        let record = self
            .add_eval(
                &mut tx,
                eval_id,
                request_digest,
                baseline_release,
                request,
                initial_diagnosis,
            )
            .await?;
        tx.commit().await.map_err(db_error)?;
        Ok((record, true))
    }
    async fn get_eval_run(&self, eval_id: &str) -> Result<Option<EvalRunRecord>> {
        let stmt = self.sql(
            "SELECT payload FROM nofy_eval_runs_v1 WHERE id=?",
            "SELECT payload FROM nofy_eval_runs_v1 WHERE id=$1",
        );
        sqlx::query(stmt)
            .bind(eval_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?
            .map(|r| decode(&r.try_get::<String, _>(0).map_err(db_error)?))
            .transpose()
    }
    async fn list_pending_evals(&self) -> Result<Vec<EvalRunRecord>> {
        let rows = sqlx::query(concat!(
            "SELECT r.payload FROM nofy_eval_runs_v1 r WHERE ",
            "r.status IN ('queued','evaluating') AND NOT EXISTS ",
            "(SELECT 1 FROM nofy_eval_gates_v1 g WHERE ",
            "g.eval_id=r.id AND g.owns_eval=1 AND g.state IN ",
            "('candidate','evaluating','promoting','guard_check','rol",
            "ling_back')) ORDER BY r.created_ms,r.id LIMIT 16",
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        rows.into_iter()
            .map(|r| decode(&r.try_get::<String, _>(0).map_err(db_error)?))
            .collect()
    }
    async fn update_eval_stage(
        &self,
        eval_id: &str,
        status: &str,
        stage: EvalStage,
        baseline_release: Option<String>,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<()> {
        let mut tx = self.write().await?;
        if let Some(mut row) = self.eval_in(&mut tx, eval_id).await? {
            row.status = status.into();
            row.stage = stage.as_str().into();
            if baseline_release.is_some() {
                row.baseline_release = baseline_release;
            }
            if let Some(d) = diagnosis {
                row.diagnosis = Some(compact(d)?);
            }
            self.replace_eval(&mut tx, row).await?;
        }
        tx.commit().await.map_err(db_error)
    }
    async fn complete_eval_run(
        &self,
        eval_id: &str,
        diagnosis: &EvalDiagnosis,
        error_message: Option<String>,
    ) -> Result<()> {
        let mut tx = self.write().await?;
        if let Some(mut row) = self.eval_in(&mut tx, eval_id).await? {
            row.status = diagnosis.verdict.as_str().into();
            row.verdict = Some(row.status.clone());
            row.stage = diagnosis.stage.as_str().into();
            row.primary_failure_class = diagnosis.primary_failure_class.map(|c| c.as_str().into());
            row.diagnosis = Some(compact(diagnosis)?);
            row.error_message = error_message;
            self.replace_eval(&mut tx, row).await?;
        }
        tx.commit().await.map_err(db_error)
    }
    async fn save_case_result(
        &self,
        eval_id: &str,
        arm: &str,
        classification: Option<CaseClassification>,
        result: &CaseExecutionResult,
    ) -> Result<()> {
        let class = classification.map(|c| c.as_str().to_owned());
        let upsert = match self.dialect {
            NetworkDialect::Postgres => {
                concat!(
                    "INSERT INTO nofy_eval_cases_v1 ",
                    "(eval_id,case_id,arm,classification,payload) VALUES ",
                    "($1,$2,$3,$4,$5) ON CONFLICT (eval_id,case_id,arm) DO ",
                    "UPDATE SET classification=excluded.classification,payloa",
                    "d=excluded.payload",
                )
            }
            NetworkDialect::MySql => {
                concat!(
                    "INSERT INTO nofy_eval_cases_v1 ",
                    "(eval_id,case_id,arm,classification,payload) VALUES ",
                    "(?,?,?,?,?) AS new ON DUPLICATE KEY UPDATE ",
                    "classification=new.classification,payload=new.payload",
                )
            }
        };
        let mut tx = self.write().await?;
        let lookup = self.sql(
            concat!(
                "SELECT payload,classification FROM nofy_eval_cases_v1 ",
                "WHERE eval_id=? AND arm=? AND case_id=?",
            ),
            concat!(
                "SELECT payload,classification FROM nofy_eval_cases_v1 ",
                "WHERE eval_id=$1 AND arm=$2 AND case_id=$3",
            ),
        );
        if let Some(row) = sqlx::query(lookup)
            .bind(eval_id)
            .bind(arm)
            .bind(&result.case_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
        {
            let old: CaseExecutionResult = decode(&row.try_get::<String, _>(0).map_err(db_error)?)?;
            let old_class: Option<String> = row.try_get(1).map_err(db_error)?;
            if immutable_case_projection(&old, old_class.as_deref(), result, class.as_deref())? {
                tx.commit().await.map_err(db_error)?;
                return Ok(());
            }
        }
        let stmt = upsert;
        sqlx::query(stmt)
            .bind(eval_id)
            .bind(&result.case_id)
            .bind(arm)
            .bind(class)
            .bind(encode(result)?)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await.map_err(db_error)
    }
    async fn archived_case_results(
        &self,
        eval_id: &str,
        arm: &str,
    ) -> Result<BTreeMap<String, CaseExecutionResult>> {
        let stmt = self.sql(
            "SELECT case_id,payload FROM nofy_eval_cases_v1 WHERE eval_id=? AND arm=?",
            "SELECT case_id,payload FROM nofy_eval_cases_v1 WHERE eval_id=$1 AND arm=$2",
        );
        let rows = sqlx::query(stmt)
            .bind(eval_id)
            .bind(arm)
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        rows.into_iter()
            .map(|r| {
                Ok((
                    r.try_get(0).map_err(db_error)?,
                    decode(&r.try_get::<String, _>(1).map_err(db_error)?)?,
                ))
            })
            .collect()
    }
    async fn get_baseline_cache(
        &self,
        cache_key: &str,
    ) -> Result<Option<BTreeMap<String, CaseExecutionResult>>> {
        let stmt = self.sql(
            "SELECT payload FROM nofy_eval_cache_v1 WHERE id=?",
            "SELECT payload FROM nofy_eval_cache_v1 WHERE id=$1",
        );
        sqlx::query(stmt)
            .bind(cache_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?
            .map(|r| decode(&r.try_get::<String, _>(0).map_err(db_error)?))
            .transpose()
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
        let upsert = match self.dialect {
            NetworkDialect::Postgres => {
                concat!(
                    "INSERT INTO nofy_eval_cache_v1 ",
                    "(id,baseline_release,program,suite_digest,fixture_digest",
                    ",model_identity,created_ms,payload) VALUES ",
                    "($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(id) DO UPDATE SET ",
                    "payload=excluded.payload,created_ms=excluded.created_ms",
                )
            }
            NetworkDialect::MySql => {
                concat!(
                    "INSERT INTO nofy_eval_cache_v1 ",
                    "(id,baseline_release,program,suite_digest,fixture_digest",
                    ",model_identity,created_ms,payload) VALUES ",
                    "(?,?,?,?,?,?,?,?) AS new ON DUPLICATE KEY UPDATE ",
                    "payload=new.payload,created_ms=new.created_ms",
                )
            }
        };
        let mut tx = self.write().await?;
        let stmt = upsert;
        sqlx::query(stmt)
            .bind(cache_key)
            .bind(baseline_release)
            .bind(program)
            .bind(suite_digest)
            .bind(fixture_digest)
            .bind(model_identity)
            .bind(now_ms() as i64)
            .bind(encode(results)?)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await.map_err(db_error)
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
        let mut tx = self.write().await?;
        if let Some(record) = self.gate_in(&mut tx, &gate_id).await? {
            if record.request_digest != request_digest {
                return Err(EvalError::Conflict(
                    "gate_id already exists with a different request".into(),
                ));
            }
            return Ok((record, false));
        }
        self.gate_capacity(&mut tx).await?;
        let record = self
            .add_gate(
                &mut tx,
                gate_id,
                request_digest,
                baseline_release,
                expected_generation,
                eval_id,
                false,
                initial_state,
                request,
            )
            .await?;
        tx.commit().await.map_err(db_error)?;
        Ok((record, true))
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
        let mut tx = self.write().await?;
        if let Some(record) = self.gate_in(&mut tx, &gate_id).await? {
            if record.request_digest != gate_request_digest {
                return Err(EvalError::Conflict(
                    "gate_id already exists with a different request".into(),
                ));
            }
            return Ok((record, false));
        }
        self.gate_capacity(&mut tx).await?;
        let owns = inline_eval.is_some();
        if let Some((digest, req, diag)) = inline_eval {
            if let Some(record) = self.eval_in(&mut tx, &eval_id).await? {
                if record.request_digest != digest {
                    return Err(EvalError::Conflict(
                        "inline eval_id already exists with a different request".into(),
                    ));
                }
            } else {
                self.add_eval(
                    &mut tx,
                    eval_id.clone(),
                    digest,
                    baseline_release.clone(),
                    req,
                    diag,
                )
                .await?;
            }
        }
        let record = self
            .add_gate(
                &mut tx,
                gate_id,
                gate_request_digest,
                baseline_release,
                expected_generation,
                Some(eval_id),
                owns,
                initial_state,
                gate_request,
            )
            .await?;
        tx.commit().await.map_err(db_error)?;
        Ok((record, true))
    }
    async fn get_gate(&self, gate_id: &str) -> Result<Option<PromotionGateRecord>> {
        let stmt = self.sql(
            "SELECT payload FROM nofy_eval_gates_v1 WHERE id=?",
            "SELECT payload FROM nofy_eval_gates_v1 WHERE id=$1",
        );
        sqlx::query(stmt)
            .bind(gate_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?
            .map(|r| decode(&r.try_get::<String, _>(0).map_err(db_error)?))
            .transpose()
    }
    async fn has_aborted_gate_for_eval(&self, eval_id: &str) -> Result<bool> {
        let stmt = self.sql(
            concat!(
                "SELECT COUNT(*) FROM nofy_eval_gates_v1 WHERE eval_id=? ",
                "AND owns_eval=1 AND abort_requested=1",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_eval_gates_v1 WHERE ",
                "eval_id=$1 AND owns_eval=1 AND abort_requested=1",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(eval_id)
            .fetch_one(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(row.try_get::<i64, _>(0).map_err(db_error)? > 0)
    }
    async fn list_active_gates(&self) -> Result<Vec<PromotionGateRecord>> {
        let rows = sqlx::query(concat!(
            "SELECT payload FROM nofy_eval_gates_v1 WHERE state IN ",
            "('candidate','evaluating','promoting','guard_check','rol",
            "ling_back') ORDER BY created_ms,id LIMIT 16",
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        rows.into_iter()
            .map(|r| decode(&r.try_get::<String, _>(0).map_err(db_error)?))
            .collect()
    }
    async fn update_gate_state(
        &self,
        gate_id: &str,
        state: PromotionGateState,
        error_message: Option<String>,
    ) -> Result<()> {
        let mut tx = self.write().await?;
        if let Some(mut row) = self.gate_in(&mut tx, gate_id).await? {
            row.state = state;
            if error_message.is_some() {
                row.error_message = error_message;
            }
            self.replace_gate(&mut tx, &mut row).await?;
        }
        tx.commit().await.map_err(db_error)
    }
    async fn record_gate_promoted(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()> {
        let mut tx = self.write().await?;
        if let Some(mut row) = self.gate_in(&mut tx, gate_id).await? {
            row.state = if receipt.previous.is_none() {
                PromotionGateState::Accepted
            } else if row.abort_requested {
                PromotionGateState::RollingBack
            } else if row.request.guard_before_activation == Some(true) {
                if row
                    .guard_diagnosis
                    .as_ref()
                    .is_some_and(|d| d.verdict == crate::EvalVerdict::Passed)
                {
                    PromotionGateState::Accepted
                } else {
                    PromotionGateState::RollingBack
                }
            } else {
                PromotionGateState::GuardCheck
            };
            row.promoted_generation = generation(Some(receipt.active.generation))?;
            row.apply_receipt = Some(receipt.clone());
            if row.abort_requested && row.error_message.is_none() {
                row.error_message = Some(
                    row.abort_reason
                        .clone()
                        .unwrap_or_else(|| "aborted after activation; initiating rollback".into()),
                );
            }
            self.replace_gate(&mut tx, &mut row).await?;
        }
        tx.commit().await.map_err(db_error)
    }
    async fn try_mark_gate_accepted(
        &self,
        gate_id: &str,
        diagnosis: Option<&EvalDiagnosis>,
    ) -> Result<bool> {
        let mut tx = self.write().await?;
        let Some(mut row) = self.gate_in(&mut tx, gate_id).await? else {
            return Ok(false);
        };
        if row.state != PromotionGateState::GuardCheck || row.abort_requested {
            return Ok(false);
        }
        row.state = PromotionGateState::Accepted;
        if let Some(d) = diagnosis {
            row.guard_diagnosis = Some(compact(d)?);
        }
        self.replace_gate(&mut tx, &mut row).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(true)
    }
    async fn record_gate_guard_diagnosis(
        &self,
        gate_id: &str,
        next_state: PromotionGateState,
        diagnosis: &EvalDiagnosis,
        error_message: Option<String>,
    ) -> Result<()> {
        let mut tx = self.write().await?;
        if let Some(mut row) = self.gate_in(&mut tx, gate_id).await? {
            row.state = next_state;
            row.guard_diagnosis = Some(compact(diagnosis)?);
            if error_message.is_some() {
                row.error_message = error_message;
            }
            self.replace_gate(&mut tx, &mut row).await?;
        }
        tx.commit().await.map_err(db_error)
    }
    async fn record_gate_rolled_back(&self, gate_id: &str, receipt: &ApplyReceipt) -> Result<()> {
        let mut tx = self.write().await?;
        if let Some(mut row) = self.gate_in(&mut tx, gate_id).await? {
            row.state = PromotionGateState::RolledBack;
            row.rolled_back_generation = generation(Some(receipt.active.generation))?;
            row.rollback_receipt = Some(receipt.clone());
            self.replace_gate(&mut tx, &mut row).await?;
        }
        tx.commit().await.map_err(db_error)
    }
    async fn request_gate_abort(
        &self,
        gate_id: &str,
        reason: Option<String>,
    ) -> Result<(PromotionGateRecord, bool)> {
        let mut tx = self.write().await?;
        let Some(mut row) = self.gate_in(&mut tx, gate_id).await? else {
            return Err(EvalError::NotFound(format!("gate not found: {gate_id}")));
        };
        if matches!(
            row.state,
            PromotionGateState::Aborted | PromotionGateState::RolledBack
        ) {
            return Ok((row, true));
        }
        if row.state == PromotionGateState::Promoting
            && row.expected_generation.is_none()
            && (row.request.guard_cases.is_empty()
                || row
                    .guard_diagnosis
                    .as_ref()
                    .is_some_and(|d| d.verdict == EvalVerdict::Passed))
        {
            return Err(EvalError::Conflict("first activation is committing".into()));
        }
        if row.state.is_terminal() {
            return Err(EvalError::Conflict(format!(
                "gate {gate_id} is already in terminal state {}",
                row.state.as_str()
            )));
        }
        row.abort_requested = true;
        if reason.is_some() {
            row.abort_reason = reason;
        }
        self.replace_gate(&mut tx, &mut row).await?;
        tx.commit().await.map_err(db_error)?;
        Ok((row, false))
    }
}
