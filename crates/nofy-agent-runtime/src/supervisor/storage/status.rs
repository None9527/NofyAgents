//! Polling must not repeatedly deserialize or transfer implementation snapshots.
use super::*;
use serde_json::{Value, json};

impl SqliteStore {
    pub async fn execution_result_snapshot(
        &self,
        run: &str,
    ) -> Result<Option<crate::runtime_contract::RunResultSnapshot>, Error> {
        crate::system::bounded_name(run)?;
        let id = run.to_owned();
        self.read_transaction(move |tx| {
            let row: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT j.status,r.payload FROM agent_runtime_jobs j
                 LEFT JOIN agent_runtime_runs r ON r.id=j.run_id
                 WHERE j.run_id=?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            let Some((status, payload)) = row else {
                return Ok(None);
            };
            let record: Option<ExecutionRecord> = payload
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(db_error)?;
            if record.as_ref().is_some_and(|r| r.run_id != id) {
                return Err(Error::Checkpoint("execution result owner changed".into()));
            }
            let mut stmt = tx
                .prepare(
                    "SELECT json_extract(payload,'$.status'),count(*)
                FROM agent_runtime_children WHERE root_id=?1 AND mode='attached'
                GROUP BY json_extract(payload,'$.status')",
                )
                .map_err(db_error)?;
            let children_by_status = stmt
                .query_map([&id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))
                .map_err(db_error)?
                .collect::<Result<std::collections::BTreeMap<_, _>, _>>()
                .map_err(db_error)?;
            Ok(Some(crate::runtime_contract::RunResultSnapshot {
                job_status: jobs::JobStatus::from_storage(&status)?,
                record,
                children_by_status,
            }))
        })
        .await
    }
    pub async fn execution_status(&self, run: &str) -> Result<Value, Error> {
        crate::system::bounded_name(run)?;
        let id = run.to_owned();
        self.read_transaction(move |tx| {
            let result = tx
                .query_row(
                    "SELECT json_extract(payload, '$.run_id'),
                            json_extract(payload, '$.status'),
                            substr(json_extract(payload, '$.error'), 1, 4096),
                            length(CAST(json_extract(payload, '$.error') AS BLOB)),
                            substr(json_extract(payload, '$.outcome.Completed.output'), 1, 4096),
                            length(CAST(json_extract(payload, '$.outcome.Completed.output') AS BLOB)),
                            json_extract(payload, '$.model_failure')
                     FROM agent_runtime_runs WHERE id = ?1",
                    [&id],
                    |row| {
                        let owner: String = row.get(0)?;
                        let status: String = row.get(1)?;
                        let error: Option<String> = row.get(2)?;
                        let error_bytes: Option<u64> = row.get(3)?;
                        let preview: Option<String> = row.get(4)?;
                        let bytes: Option<u64> = row.get(5)?;
                        let model_failure: Option<String> = row.get(6)?;
                        let execution = json!({
                            "run_id": owner,
                            "status": status,
                            "error": error,
                            "error_bytes": error_bytes,
                            "error_truncated": error_bytes.is_some_and(|n| n > error.as_ref().map_or(0, |s| s.len() as u64)),
                            "output": preview.as_ref().map(|text| json!({
                                "preview": text,
                                "bytes": bytes,
                                "truncated": bytes.is_some_and(|n| n > text.len() as u64),
                            })),
                        });
                        Ok((execution, model_failure))
                    },
                )
                .optional()
                .map_err(db_error)?;
            let mut execution = None;
            if let Some((mut status, model_failure)) = result {
                if let Some(failure) = model_failure {
                    let parsed: serde_json::Value =
                        serde_json::from_str(&failure).map_err(db_error)?;
                    if let Some(obj) = status.as_object_mut() {
                        obj.insert("model_failure".into(), parsed);
                    }
                }
                execution = Some(status);
            }
            if execution
                .as_ref()
                .is_some_and(|e| e.get("run_id").and_then(serde_json::Value::as_str) != Some(id.as_str()))
            {
                return Err(Error::Checkpoint("execution status owner changed".into()));
            }
            let mut statement = tx
                .prepare(
                    "SELECT json_extract(payload, '$.status'), count(*)
                     FROM agent_runtime_children
                     WHERE root_id = ?1 AND mode = 'attached'
                     GROUP BY json_extract(payload, '$.status')",
                )
                .map_err(db_error)?;
            let counts = statement
                .query_map([&id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
                })
                .map_err(db_error)?
                .collect::<Result<std::collections::BTreeMap<_, _>, _>>()
                .map_err(db_error)?;
            Ok(json!({
                "execution": execution,
                "live": Value::Null,
                "children_summary": { "by_status": counts },
            }))
        })
        .await
    }
}
