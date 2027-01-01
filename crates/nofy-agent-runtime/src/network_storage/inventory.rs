//! Observational retention inventory, independent of the native SQL dialect.
//! This is not a deletion fence. Unrecognized auxiliary compositions remain
//! opaque until the authority can prove their inherited ownership.
use super::*;
use crate::{
    registry::ModuleDefinition,
    retention_contract::{
        RetentionInspection, RetentionLimits, RetentionOrigin, Scan, account,
        decode as retention_decode,
    },
};
use futures::TryStreamExt;
use sqlx::Connection;

// Fixed internal identifiers only. Producer declarations precede compositions
// so the common decoder can resolve the original frozen module closure.
const SOURCES: &[(&str, &str, &str, &str, &str, &str)] = &[
    (
        "approval_grant",
        "grants",
        "grant_id",
        "grant_id",
        "payload",
        "",
    ),
    (
        "session",
        "sessions",
        "session_id",
        "session_hash",
        "payload",
        "",
    ),
    (
        "session_admission",
        "jobs",
        "run_id",
        "run_hash",
        "admission_payload",
        " WHERE admission_payload IS NOT NULL",
    ),
    (
        "session_operation",
        "session_ops",
        "command_id",
        "command_hash",
        "payload",
        "",
    ),
    ("job", "jobs", "run_id", "run_hash", "payload", ""),
    ("execution", "runs", "run_id", "run_hash", "payload", ""),
    (
        "checkpoint",
        "checkpoints",
        "original_key",
        "key_hash",
        "payload",
        "",
    ),
    (
        "child",
        "children",
        "CONCAT(root_hash,':',child_hash)",
        "root_hash,child_hash",
        "payload",
        " WHERE mode='attached'",
    ),
];

impl NetworkRuntimeCore {
    /// Bound the SQL transfer, not merely the decoded result. The callback
    /// sees frozen module declarations only and must not perform IO.
    pub async fn inspect_retained_modules<T: Send + 'static>(
        &self,
        limits: RetentionLimits,
        value: T,
        visit: impl FnMut(&mut T, &RetentionOrigin, &[&ModuleDefinition]) -> Result<(), Error>
        + Send
        + 'static,
    ) -> Result<RetentionInspection<T>, Error> {
        if !(1..=100_000).contains(&limits.max_rows)
            || !(1..=256 * 1024 * 1024).contains(&limits.max_bytes)
            || !(1..=2000).contains(&limits.timeout_ms)
        {
            return Err(invalid("invalid retention limits"));
        }
        let timeout = Duration::from_millis(limits.timeout_ms);
        tokio::time::timeout(timeout, self.inspect_snapshot(limits, value, visit))
            .await
            .map_err(|_| invalid("retention inspection timed out"))?
    }

    async fn inspect_snapshot<T>(
        &self,
        limits: RetentionLimits,
        mut value: T,
        mut visit: impl FnMut(&mut T, &RetentionOrigin, &[&ModuleDefinition]) -> Result<(), Error>,
    ) -> Result<RetentionInspection<T>, Error> {
        let _permit = self
            .inventory_work
            .acquire()
            .await
            .map_err(|_| invalid("retention admission unavailable"))?;
        let mut scan = Scan::new(limits);
        // Connect via the existing bounded pool, then detach the snapshot
        // connection. A timeout during MySQL's pre-BEGIN isolation setting
        // must not leak transaction settings to a subsequent pool customer.
        let mut connection = self.pool.acquire().await.map_err(db_error)?.detach();
        if self.dialect == NetworkDialect::MySql {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                .execute(&mut connection)
                .await
                .map_err(db_error)?;
        }
        let mut tx = connection.begin().await.map_err(db_error)?;
        if self.dialect == NetworkDialect::Postgres {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        }
        let marker =
            sqlx::query("SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1")
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?;
        if self.decode_identity(&marker)? != self.identity
            || !matches!(
                marker.try_get::<i64, _>("version").map_err(db_error)?,
                5 | 6
            )
        {
            return Err(invalid("retention authority identity/schema changed"));
        }
        self.check_binding(&mut tx).await?;
        self.check_scheduler(&mut tx, false).await?;
        let mut certifications = std::collections::BTreeMap::<String, (String, String)>::new();
        let mut owners =
            std::collections::BTreeMap::<(String, String), (String, String, String)>::new();
        let mut root_digests = std::collections::BTreeMap::<String, String>::new();
        // Account proof sources in the same bounded snapshot. They grant no
        // coverage until their original declaration/owner has been verified.
        let limit = scan.limits.max_rows + 1;
        let query = format!(
            "SELECT digest,source_kind,CASE WHEN OCTET_LENGTH(source_key)<=65536 THEN source_key ELSE NULL END AS source_key FROM nofy_runtime_compositions_v1 ORDER BY digest LIMIT {limit}"
        );
        {
            let mut rows = sqlx::query(sqlx::AssertSqlSafe(query)).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await.map_err(db_error)? {
                let digest: String = row.try_get("digest").map_err(db_error)?;
                let kind: String = row.try_get("source_kind").map_err(db_error)?;
                let key: String = row.try_get("source_key").map_err(db_error)?;
                if digest.len() != 64
                    || !matches!(kind.as_str(), "job" | "execution" | "session_operation")
                    || key.is_empty()
                {
                    return Err(invalid("invalid composition certificate"));
                }
                account(&mut scan, (digest.len() + kind.len()) as u64, key.len())?;
                for part in [
                    b"certificate".as_slice(),
                    digest.as_bytes(),
                    kind.as_bytes(),
                    key.as_bytes(),
                ] {
                    scan.hash.update((part.len() as u64).to_be_bytes());
                    scan.hash.update(part);
                }
                certifications.insert(digest, (kind, key));
            }
        }
        let limit = scan.limits.max_rows.saturating_sub(scan.coverage.rows) + 1;
        let query = format!(
            "SELECT source_kind,source_hash,CASE WHEN OCTET_LENGTH(source_key)<=65536 THEN source_key ELSE NULL END AS source_key,composition_digest,CASE WHEN OCTET_LENGTH(root_id)<=4096 THEN root_id ELSE NULL END AS root_id,root_digest FROM nofy_runtime_retained_owners_v1 ORDER BY source_kind,source_hash LIMIT {limit}"
        );
        {
            let mut rows = sqlx::query(sqlx::AssertSqlSafe(query)).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await.map_err(db_error)? {
                let kind: String = row.try_get("source_kind").map_err(db_error)?;
                let hash: String = row.try_get("source_hash").map_err(db_error)?;
                let key: String = row.try_get("source_key").map_err(db_error)?;
                let digest: String = row.try_get("composition_digest").map_err(db_error)?;
                let root: String = row.try_get("root_id").map_err(db_error)?;
                let root_digest: String = row.try_get("root_digest").map_err(db_error)?;
                if !matches!(kind.as_str(), "checkpoint" | "child")
                    || hash != digest_key(&key)
                    || digest.len() != 64
                    || root_digest.len() != 64
                    || root.is_empty()
                {
                    return Err(invalid("invalid retained owner certificate"));
                }
                account(
                    &mut scan,
                    (kind.len() + hash.len() + digest.len() + root.len() + root_digest.len())
                        as u64,
                    key.len(),
                )?;
                for part in [
                    b"owner".as_slice(),
                    kind.as_bytes(),
                    hash.as_bytes(),
                    key.as_bytes(),
                    digest.as_bytes(),
                    root.as_bytes(),
                    root_digest.as_bytes(),
                ] {
                    scan.hash.update((part.len() as u64).to_be_bytes());
                    scan.hash.update(part);
                }
                owners.insert((kind, key), (digest, root, root_digest));
            }
        }
        for &(kind, table, key, order, payload, filter) in SOURCES {
            scan.check()?;
            let row_limit = scan.limits.max_rows.saturating_sub(scan.coverage.rows) + 1;
            // SQL CASE never transfers a value beyond the remaining byte
            // allowance (or the fixed maximum for one durable record).
            let cap = scan
                .limits
                .max_bytes
                .saturating_sub(scan.coverage.bytes)
                .min(64 * 1024 * 1024);
            let size = match self.dialect {
                NetworkDialect::Postgres => format!("CAST(OCTET_LENGTH({payload}) AS BIGINT)"),
                NetworkDialect::MySql => format!("CAST(OCTET_LENGTH({payload}) AS SIGNED)"),
            };
            let stmt = format!(
                "SELECT CASE WHEN OCTET_LENGTH({key})<=65536 THEN {key} ELSE NULL END AS source_key,{size} AS source_size,CASE WHEN {size}<={cap} THEN {payload} ELSE NULL END AS source_payload FROM nofy_runtime_{table}_v1{filter} ORDER BY {order} LIMIT {row_limit}"
            );
            // All identifiers and clauses are the fixed SOURCES table above;
            // both interpolated bounds are validated numeric runtime limits.
            let mut rows = sqlx::query(sqlx::AssertSqlSafe(stmt)).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await.map_err(db_error)? {
                let key: String = row.try_get("source_key").map_err(db_error)?;
                if key.is_empty() || key.len() > 64 * 1024 {
                    return Err(invalid("invalid retention source identity"));
                }
                let size: i64 = row.try_get("source_size").map_err(db_error)?;
                let size =
                    u64::try_from(size).map_err(|_| invalid("invalid retained payload length"))?;
                account(&mut scan, size, key.len())?;
                let payload: String = row
                    .try_get::<Option<String>, _>("source_payload")
                    .map_err(db_error)?
                    .ok_or_else(|| invalid("retention payload exceeds limit"))?;
                if size != payload.len() as u64 {
                    return Err(invalid("retained payload length changed"));
                }
                for part in [kind.as_bytes(), key.as_bytes(), payload.as_bytes()] {
                    scan.hash.update((part.len() as u64).to_be_bytes());
                    scan.hash.update(part);
                }
                let origin = RetentionOrigin {
                    kind: kind.to_owned(),
                    key: format!("sha256:{}", digest_key(&key)),
                    slot: String::new(),
                };
                let opaque = scan.coverage.opaque_compositions;
                scan.produced_compositions.clear();
                retention_decode::record(kind, &payload, &origin, &mut scan, |origin, defs| {
                    visit(&mut value, origin, defs)
                })?;
                for digest in &scan.produced_compositions {
                    if certifications
                        .get(digest)
                        .is_some_and(|(k, id)| k == kind && id == &key)
                    {
                        certifications.remove(digest);
                    }
                }
                if self.managed.is_some() && kind == "execution" {
                    #[derive(serde::Deserialize)]
                    struct Original {
                        run_id: String,
                        composition: String,
                    }
                    let original: Original = decode(&payload)?;
                    if original.run_id != key {
                        return Err(invalid("retained execution identity mismatch"));
                    }
                    root_digests.insert(key.clone(), digest_key(&original.composition));
                }
                if let Some((digest, root, root_digest)) =
                    owners.remove(&(kind.to_owned(), key.clone()))
                {
                    #[derive(serde::Deserialize)]
                    struct Composition {
                        composition: String,
                    }
                    let identity: Composition = decode(&payload)?;
                    if digest != digest_key(&identity.composition)
                        || root_digests.get(&root) != Some(&root_digest)
                        || !scan.known_compositions.contains_key(&root_digest)
                    {
                        return Err(invalid(
                            "retained owner does not match its source and frozen root",
                        ));
                    }
                    if scan.coverage.opaque_compositions > opaque {
                        scan.coverage.covered_compositions +=
                            scan.coverage.opaque_compositions - opaque;
                        scan.coverage.opaque_compositions = opaque;
                        if scan.coverage.opaque_samples.last() == Some(&origin) {
                            scan.coverage.opaque_samples.pop();
                        }
                    }
                }
                scan.check()?;
            }
        }
        if !owners.is_empty() || !certifications.is_empty() {
            return Err(invalid("retained proof source missing from snapshot"));
        }
        tx.commit().await.map_err(commit_error)?;
        scan.coverage.fingerprint = format!("{:x}", scan.hash.finalize());
        Ok(RetentionInspection {
            value,
            coverage: scan.coverage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Checkpoint, RunState, history::ExecutionRecord};
    async fn contract(url: &str) {
        let a = NetworkRuntimeCore::connect(url).await.unwrap();
        let b = NetworkRuntimeCore::connect(url).await.unwrap();
        let program = crate::network_storage::test_fixture::compiled_program();
        let thread = format!("inventory-{}", uuid::Uuid::new_v4());
        let run = format!("{thread}-run");
        let key = program.checkpoint_key(&thread);
        let lease = a
            .acquire_lease(key.clone(), "worker".into(), Duration::from_secs(60))
            .await
            .unwrap();
        let rec = ExecutionRecord {
            submission: None,
            run_id: run.clone(),
            thread_id: thread,
            snapshot: program.snapshot.clone(),
            composition: program.composition_identity().into(),
            status: "running".into(),
            outcome: None,
            error: None,
            model_failure: None,
        };
        a.begin_execution(&lease, rec, false).await.unwrap();
        let cp = Checkpoint {
            version: 1,
            revision: 1,
            composition: program.composition_identity().into(),
            state: RunState {
                data: serde_json::json!({"private":"inventory-secret-not-a-declaration"}),
                ..Default::default()
            },
        };
        a.fenced_state(&lease)
            .unwrap()
            .save(&key, None, cp)
            .await
            .unwrap();
        let unknown = Checkpoint {
            version: 1,
            revision: 1,
            composition: "unknown-original-composition".into(),
            state: RunState::default(),
        };
        a.save(&format!("{key}/opaque"), None, unknown)
            .await
            .unwrap();
        let hash = format!("sha256:{}", digest_key(&run));
        let cut = b
            .inspect_retained_modules(
                RetentionLimits::default(),
                std::collections::BTreeSet::<String>::new(),
                move |seen, origin, defs| {
                    if origin.kind == "execution" && origin.key == hash {
                        for d in defs {
                            seen.insert(d.reference.id.clone());
                        }
                    }
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(cut.value.contains("model"));
        assert!(cut.value.contains("prompt"));
        assert!(cut.coverage.covered_compositions > 0);
        assert!(cut.coverage.opaque_compositions > 0);
        assert!(
            !serde_json::to_string(&cut.coverage)
                .unwrap()
                .contains("inventory-secret")
        );
        let again = b
            .inspect_retained_modules(RetentionLimits::default(), (), |_, _, _| Ok(()))
            .await
            .unwrap();
        assert_eq!(again.coverage.fingerprint, cut.coverage.fingerprint);
        // Inject a second writer after the execution source has been read,
        // before the later checkpoint source. The cut must not mix snapshots.
        // The callback blocks only in this fault-injection fixture; normal
        // callbacks are bounded CPU folds and perform no IO.
        let (start_tx, start_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let writer = a.clone();
        let later = format!("{key}/concurrent");
        let task = tokio::spawn(async move {
            start_rx.await.unwrap();
            writer
                .save(
                    &later,
                    None,
                    Checkpoint {
                        version: 1,
                        revision: 1,
                        composition: "later-independent-composition".into(),
                        state: RunState::default(),
                    },
                )
                .await
                .unwrap();
            done_tx.send(()).unwrap();
        });
        let mut once = Some(start_tx);
        let target = format!("sha256:{}", digest_key(&run));
        let concurrent = b
            .inspect_retained_modules(RetentionLimits::default(), (), move |_, origin, _| {
                if origin.kind == "execution"
                    && origin.key == target
                    && let Some(tx) = once.take()
                {
                    tx.send(()).unwrap();
                    done_rx
                        .recv_timeout(Duration::from_millis(1200))
                        .map_err(|_| invalid("concurrent inventory writer timed out"))?;
                }
                Ok(())
            })
            .await
            .unwrap();
        task.await.unwrap();
        assert_eq!(concurrent.coverage.fingerprint, cut.coverage.fingerprint);
        assert_eq!(concurrent.coverage.rows, cut.coverage.rows);
        let after = b
            .inspect_retained_modules(RetentionLimits::default(), (), |_, _, _| Ok(()))
            .await
            .unwrap();
        assert_ne!(after.coverage.fingerprint, cut.coverage.fingerprint);
        assert_eq!(after.coverage.rows, cut.coverage.rows + 1);
        for limits in [
            RetentionLimits {
                max_rows: 1,
                ..Default::default()
            },
            RetentionLimits {
                max_bytes: 1,
                ..Default::default()
            },
        ] {
            assert!(
                b.inspect_retained_modules(limits, (), |_, _, _| Ok(()))
                    .await
                    .is_err()
            );
        }
        a.release_lease(&lease).await.unwrap();
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL native database"]
    async fn postgres_inventory() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable MySQL native database"]
    async fn mysql_inventory() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }
}
