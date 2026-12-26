//! Bounded observation of the resident ledger. Reading never enrolls a scope,
//! advances its clock, replaces limits, or settles an outstanding operation.
use super::*;
use crate::durable::{SqliteStore, db_error};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::json;

pub use crate::runtime_contract::BudgetPage;

impl SqliteStore {
    /// Read numeric operation evidence and the root summary from the same snapshot.
    /// Tool arguments, model output and the contents of recovery commands stay private.
    pub async fn budget_operation_page(
        &self,
        scope: BudgetScope,
        after: String,
        limit: usize,
    ) -> Result<Value, Error> {
        if !(1..=64).contains(&limit) || after.len() > 512 * 1024 {
            return Err(Error::Composition(
                "invalid budget operation page bounds".into(),
            ));
        }
        self.read_transaction(move |tx| {
            let key = scope.key();
            let summary: Option<String> = tx.query_row(
                "SELECT payload FROM agent_runtime_budget_roots WHERE key=?1", [&key], |r| r.get(0),
            ).optional().map_err(db_error)?;
            let summary: Option<BudgetSummary> = summary.as_deref().map(serde_json::from_str).transpose().map_err(db_error)?;
            if summary.as_ref().is_some_and(|s| !matches!(s.version, 1 | 2) || s.spec.scope != scope) {
                return Err(Error::Checkpoint("stored budget identity changed".into()));
            }
            let mut denied = std::collections::BTreeSet::new();
            if summary.as_ref().is_some_and(|s| s.blocked.is_some()) {
                let mut q = tx.prepare(
                    "SELECT json_extract(payload,'$.operation_id') FROM agent_runtime_budget_events
                     WHERE root_key=?1 AND json_extract(payload,'$.kind')='settled'
                     AND json_extract(payload,'$.denial') IS NOT NULL",
                ).map_err(db_error)?;
                for row in q.query_map([&key], |r| r.get::<_, String>(0)).map_err(db_error)? {
                    denied.insert(row.map_err(db_error)?);
                }
            }
            let mut query = tx.prepare(
                "SELECT operation_key, json_object(
                   'reserve', json_extract(payload,'$.request.reserve'),
                   'activity', json_extract(payload,'$.request.activity'),
                   'dispatched', json(iif(json_extract(payload,'$.dispatched'),'true','false')),
                   'fingerprint', json_extract(payload,'$.request.fingerprint'),
                   'deferred_digest', json_extract(payload,'$.deferred_digest'),
                   'local_heartbeat_until_ms', json_extract(payload,'$.liveness.until_ms'),
                   'used', json_extract(payload,'$.receipt.used'),
                   'outcome', json_extract(payload,'$.receipt.value.outcome'),
                   'accounting', json_extract(payload,'$.receipt.value.accounting'),
                   'transport_timing', json_extract(payload,'$.receipt.value.transport_timing'),
                   'transport_dispatches', json_extract(payload,'$.receipt.value.transport_dispatches'),
                   'physical_receipts', json_extract(payload,'$.receipt.value.physical_receipts'),
                   'response_input', json_extract(payload,'$.receipt.value.response.input_tokens'),
                   'response_output', json_extract(payload,'$.receipt.value.response.output_tokens'),
                   'failure_usage', json_extract(payload,'$.receipt.value.failure_usage'))
                 FROM agent_runtime_budget_operations
                 WHERE root_key=?1 AND operation_key>?2 ORDER BY operation_key LIMIT ?3",
            ).map_err(db_error)?;
            let mut rows = query.query_map(params![key, after, limit + 1], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }).map_err(db_error)?.collect::<Result<Vec<_>, _>>().map_err(db_error)?;
            let next = if rows.len() > limit {
                rows.truncate(limit);
                rows.last().map(|(id, _)| id.clone())
            } else {
                None
            };
            let mut operations = Vec::with_capacity(rows.len());
            for (id, data) in rows {
                let mut op: serde_json::Map<String, Value> = serde_json::from_str(&data).map_err(db_error)?;
                super::operation_view::annotate_operation_view(&mut op)?;
                let fingerprint = op.remove("fingerprint");
                op.insert("settlement_denied".into(), Value::Bool(denied.contains(&id)));
                let model_calls = op.get("reserve").and_then(|v| v.get("model_calls")).and_then(Value::as_u64);
                if model_calls.unwrap_or(0) > 0 && (op.get("outcome").and_then(Value::as_str) == Some("completed") || matches!(op.get("accounting").and_then(Value::as_str), Some("reconciled_after_cancel" | "reconciled_provider_usage"))) {
                    let usage = recovered_model_usage(tx, &scope.root_run_id, &id,
                                                      fingerprint.as_ref().and_then(Value::as_str))?;
                    op.insert("recovery_usage".into(), usage);
                }
                op.insert("id".into(), Value::String(id));
                operations.push(op);
            }
            Ok(json!({"protocol":"nofy.budget-operations/v1","summary":summary,"operations":operations,"next":next}))
        }).await
    }
    /// Read one ordered page of this store's original budget summaries.
    /// The cursor is opaque and must be passed back unchanged. External
    /// BudgetStore implementations are not inferred from this projection.
    pub async fn budget_page(&self, after: &str, limit: usize) -> Result<BudgetPage, Error> {
        if !(1..=64).contains(&limit) || after.len() > 512 * 1024 {
            return Err(Error::Composition("invalid budget page bounds".into()));
        }
        let after = after.to_owned();
        self.read_transaction(move |tx| {
            let mut statement = tx
                .prepare(
                    "SELECT key,payload FROM agent_runtime_budget_roots
                 WHERE key>?1 ORDER BY key LIMIT ?2",
                )
                .map_err(db_error)?;
            let rows = statement
                .query_map(params![after, limit + 1], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            let next = (rows.len() > limit)
                .then(|| rows.get(limit.saturating_sub(1)).map(|row| row.0.clone()))
                .flatten();
            let ledgers = rows
                .into_iter()
                .take(limit)
                .map(|(key, payload)| {
                    let value: BudgetSummary = serde_json::from_str(&payload).map_err(db_error)?;
                    if !matches!(value.version, 1 | 2) || value.spec.scope.key() != key {
                        return Err(Error::Checkpoint("stored budget identity changed".into()));
                    }
                    Ok(value)
                })
                .collect::<Result<Vec<_>, Error>>()?;
            Ok(BudgetPage {
                protocol: "nofy.budget-page/v1",
                ledgers,
                next,
            })
        })
        .await
    }
}

fn recovered_model_usage(
    tx: &Transaction<'_>,
    root: &str,
    id: &str,
    fingerprint: Option<&str>,
) -> Result<Value, Error> {
    // The persisted budget ID wraps the model operation ID, attempt and optional retry generation.
    let attempt: Value = serde_json::from_str(id).unwrap_or(Value::Null);
    let Some(logical) = attempt.get(0).and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let target: Value = serde_json::from_str(logical).unwrap_or(Value::Null);
    let (Some(thread), Some(run)) = (
        target.get(1).and_then(Value::as_str),
        target.get(2).and_then(Value::as_str),
    ) else {
        return Ok(Value::Null);
    };
    // Recovered usage belongs to the original task anchor, not whichever
    // session turn is current. Match the exact run/thread before considering
    // its immutable task binding; never attribute a sibling's receipt.
    let mut query = tx
        .prepare(
            "SELECT id,json_extract(payload,'$.composition') FROM agent_runtime_runs
         WHERE id=?1 AND json_extract(payload,'$.thread_id')=?2
         UNION ALL SELECT root_id,json_extract(payload,'$.composition')
         FROM agent_runtime_children
         WHERE mode='attached' AND (run_id=?1 OR key=json_array(root_id,?1))
           AND json_extract(payload,'$.thread_id')=?2 LIMIT 257",
        )
        .map_err(db_error)?;
    let rows = query
        .query_map(params![run, thread], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    if rows.len() > 256 {
        return Ok(Value::Null);
    }
    let mut matches = std::collections::BTreeSet::new();
    for (owner, composition) in rows {
        if let Some(composition) = composition
            && crate::supervisor::jobs::resource_root_for_run(tx, &owner)? == root
        {
            matches.insert(composition);
        }
    }
    if matches.len() != 1 {
        return Ok(Value::Null);
    }
    let Some(composition) = matches.into_iter().next() else {
        return Ok(Value::Null);
    };
    let recovery = crate::identity::key_hash("model-recovery-v1", &[&composition, thread, run]);
    let journal = crate::identity::key_hash("model-evidence-v1", &[&recovery]);
    let usage: Option<(u64,u64)> = tx.query_row(
        "SELECT json_extract(e.value,'$.result.response.input_tokens'), json_extract(e.value,'$.result.response.output_tokens')
         FROM agent_runtime_checkpoints c, json_each(c.payload,'$.state.data.receipts') e
         WHERE c.key=?1 AND json_extract(e.value,'$.result.kind')='completed'
           AND json_extract(e.value,'$.ticket.request.operation_id')=?2
           AND json_extract(e.value,'$.ticket.request.request_fingerprint')=?3
           AND json_extract(e.value,'$.ticket.attempt')=?4 AND json_extract(e.value,'$.ticket.request.generation')=?5",
        params![journal,logical,fingerprint,attempt.get(1).and_then(Value::as_u64),
                attempt.get(2).and_then(Value::as_u64).unwrap_or(0)],
        |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional().map_err(db_error)?;
    Ok(json!(usage))
}

#[cfg(test)]
#[tokio::test]
async fn paged_receipts_distinguish_eight_open_budget_units_from_token_drift() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    let spec = BudgetSpec {
        scope: BudgetScope {
            root_run_id: "parallel-merge".into(),
            identity: "case".into(),
        },
        limits: BudgetLimits::default(),
    };
    let mut reservations = Vec::new();
    for (id, child) in [
        ("merge", false),
        ("workflow-root", false),
        ("tokenizer-tool", false),
        ("aggregator-tool", false),
        ("tokenizer-child", true),
        ("aggregator-child", true),
    ] {
        let request = BudgetRequest {
            operation_id: id.into(),
            fingerprint: "private original input".into(),
            depth: 1,
            unbounded_tokens: false,
            reserve: BudgetCost {
                tool_calls: u64::from(!child),
                child_calls: u64::from(child),
                ..Default::default()
            },
            activity: if child {
                BudgetActivity::Child
            } else {
                BudgetActivity::None
            },
        };
        let BudgetDecision::Granted(held) = store.reserve(&spec, &request).await.unwrap() else {
            panic!("reserve {id}")
        };
        assert!(matches!(
            store.claim(&held).await.unwrap(),
            BudgetClaim::Dispatch
        ));
        reservations.push(held);
    }
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    let mut after = String::new();
    let mut ids = std::collections::BTreeSet::new();
    loop {
        let page = store
            .budget_operation_page(spec.scope.clone(), after, 2)
            .await
            .unwrap();
        assert!(!page.to_string().contains("private original input"));
        let summary = &page["summary"];
        assert_eq!(summary["used"]["input_tokens"], 0);
        assert_eq!(summary["used"]["output_tokens"], 0);
        assert_eq!(summary["reserved"]["tool_calls"], 4);
        assert_eq!(summary["reserved"]["child_calls"], 2);
        assert_eq!(summary["active_children"], 2);
        for op in page["operations"].as_array().unwrap() {
            assert_eq!(op["dispatched"], true);
            assert!(op["used"].is_null());
            assert!(ids.insert(op["id"].as_str().unwrap().to_owned()));
        }
        let Some(next) = page["next"].as_str() else {
            break;
        };
        after = next.to_owned();
    }
    assert_eq!(ids.len(), 6);
    for held in reservations {
        store
            .settle(
                &held,
                BudgetReceipt {
                    used: held.request().reserve,
                    value: Value::Null,
                },
            )
            .await
            .unwrap();
    }
    let settled = store
        .budget_operation_page(spec.scope, String::new(), 6)
        .await
        .unwrap();
    assert_eq!(settled["summary"]["reserved"], json!(BudgetCost::default()));
    assert_eq!(settled["summary"]["active_children"], 0);
    assert!(
        settled["operations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["used"] == o["reserve"])
    );
}
