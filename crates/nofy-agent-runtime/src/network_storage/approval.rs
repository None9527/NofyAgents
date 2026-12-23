//! Native approvals retain original request, compiled scope offer, decision
//! and grant in one root/thread transaction. SQL is private to this adapter.
use super::*;
use crate::{
    mailbox::InputAddress,
    runtime_contract::{
        ApprovalGrant, ApprovalLifecycle, ApprovalRequest, ApprovalRuleOffer, ApprovalScope,
        PendingApproval, RuleApprovalEvidence,
    },
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn bad(message: &str) -> Error {
    Error::Checkpoint(format!("approval scope: {message}"))
}
fn content(value: &impl Serialize) -> Result<String, Error> {
    crate::system::content_digest(value)
}
fn decision_number(value: Option<bool>) -> Option<i64> {
    value.map(i64::from)
}
fn decision_value(value: Option<i64>) -> Result<Option<bool>, Error> {
    match value {
        None => Ok(None),
        Some(0) => Ok(Some(false)),
        Some(1) => Ok(Some(true)),
        _ => Err(bad("invalid recorded decision")),
    }
}
struct ApprovalRow {
    root: String,
    request: ApprovalRequest,
    payload: Value,
    decision: Option<bool>,
    call: String,
}
fn decode_approval(row: &sqlx::any::AnyRow, key: Option<&str>) -> Result<ApprovalRow, Error> {
    let original: String = row.try_get("original_key").map_err(db_error)?;
    let root: String = row.try_get("root_id").map_err(db_error)?;
    let run: String = row.try_get("run_id").map_err(db_error)?;
    let call: String = row.try_get("call_json").map_err(db_error)?;
    let payload: Value = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
    let request: ApprovalRequest =
        serde_json::from_value(payload.clone()).map_err(|_| bad("stored request invalid"))?;
    let decision = decision_value(row.try_get("decision").map_err(db_error)?)?;
    if key.is_some_and(|k| k != original)
        || request.key()? != original
        || request.run_id != run
        || encode(&request.call)? != call
        || root.is_empty()
    {
        return Err(bad("approval request identity changed"));
    }
    Ok(ApprovalRow {
        root,
        request,
        payload,
        decision,
        call,
    })
}
fn payload_object(payload: &mut Value) -> Result<&mut serde_json::Map<String, Value>, Error> {
    payload
        .as_object_mut()
        .ok_or_else(|| bad("stored approval payload must be a JSON object"))
}
fn scope_offer(payload: &Value, request: &ApprovalRequest) -> Result<Value, Error> {
    let Some(raw) = payload.get("_rule_offer") else {
        return Ok(json!({"scopes":["once"],"memory":"not_offered"}));
    };
    let offer: ApprovalRuleOffer =
        serde_json::from_value(raw.clone()).map_err(|_| bad("invalid stored approval offer"))?;
    if offer.request_digest != content(request)? {
        return Err(bad("stored offer request changed"));
    }
    Ok(
        json!({"policy_id":offer.hint.policy_id,"match":offer.hint.summary,"scopes":std::iter::once("once".to_string()).chain(offer.anchors.keys().cloned()).collect::<Vec<_>>(),"memory":"only this compiled rule and the selected original scope"}),
    )
}
impl NetworkRuntimeCore {
    async fn read_approval(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        locked: bool,
    ) -> Result<Option<ApprovalRow>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE key_hash=$1 ",
                    "FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE key_hash=? ",
                    "FOR UPDATE",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE key_hash=$1",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE key_hash=?",
                )
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| decode_approval(&r, Some(key))).transpose()
    }

    async fn write_approval(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        row: &ApprovalRow,
        exists: bool,
    ) -> Result<(), Error> {
        let previous = if exists {
            Some(
                self.read_approval(tx, key, false)
                    .await?
                    .ok_or_else(|| bad("approval disappeared"))?
                    .decision,
            )
        } else {
            None
        };
        let stmt = if exists {
            self.query(
                "UPDATE nofy_runtime_approvals_v1 SET payload=$1,decision=$2 WHERE key_hash=$3",
                "UPDATE nofy_runtime_approvals_v1 SET payload=?,decision=? WHERE key_hash=?",
            )
        } else {
            self.query(
                concat!(
                    "INSERT INTO nofy_runtime_approvals_v1(payload,decision,k",
                    "ey_hash,original_key,root_hash,root_id,run_hash,run_id,c",
                    "all_json) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_approvals_v1(payload,decision,k",
                    "ey_hash,original_key,root_hash,root_id,run_hash,run_id,c",
                    "all_json) VALUES(?,?,?,?,?,?,?,?,?)",
                ),
            )
        };
        let mut q = sqlx::query(stmt)
            .bind(encode(&row.payload)?)
            .bind(decision_number(row.decision))
            .bind(digest_key(key));
        if !exists {
            q = q
                .bind(key)
                .bind(digest_key(&row.root))
                .bind(&row.root)
                .bind(digest_key(&row.request.run_id))
                .bind(&row.request.run_id)
                .bind(&row.call);
        }
        q.execute(&mut **tx).await.map_err(db_error)?;
        match previous {
            None if row.decision.is_none() => {
                tx.work_change(&row.root, &row.request.run_id, "approval_requested", None)?
            }
            Some(old) if old != row.decision => {
                tx.work_change(&row.root, &row.request.run_id, "approval_decided", None)?
            }
            _ => {}
        }
        Ok(())
    }

    async fn read_grant(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
        locked: bool,
    ) -> Result<Option<ApprovalGrant>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                    ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                    "grant_id=$1 FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                    ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                    "grant_id=? FOR UPDATE",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                    ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                    "grant_id=$1",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                    ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                    "grant_id=?",
                )
            }
        };
        let row = sqlx::query(stmt)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| decode_grant(&r, Some(id))).transpose()
    }
    async fn matching_grant(
        &self,
        tx: &mut NativeTransaction<'_>,
        offer: &ApprovalRuleOffer,
    ) -> Result<Option<(bool, String)>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                "anchor_hash=$1 AND policy_hash=$2 AND rule_hash=$3 AND ",
                "active=1 ORDER BY allowed,grant_id LIMIT 1 FOR UPDATE",
            ),
            concat!(
                "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                "anchor_hash=? AND policy_hash=? AND rule_hash=? AND ",
                "active=1 ORDER BY allowed,grant_id LIMIT 1 FOR UPDATE",
            ),
        );
        let mut result = None;
        for anchor in offer.anchors.values() {
            let row = sqlx::query(stmt)
                .bind(digest_key(anchor))
                .bind(digest_key(&offer.hint.policy_id))
                .bind(digest_key(&offer.hint.rule_key))
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?;
            if let Some(row) = row {
                let grant = decode_grant(&row, None)?;
                if grant.anchor != *anchor
                    || grant.policy_id != offer.hint.policy_id
                    || grant.rule_key != offer.hint.rule_key
                    || !grant.active
                {
                    return Err(bad("matching grant identity changed"));
                }
                let allow = grant.allow;
                result = Some((allow, grant.grant_id));
                if !allow {
                    break;
                }
            }
        }
        Ok(result)
    }
    async fn write_grant(
        &self,
        tx: &mut NativeTransaction<'_>,
        grant: &ApprovalGrant,
        exists: bool,
    ) -> Result<(), Error> {
        let stmt = if exists {
            self.query(
                concat!(
                    "UPDATE nofy_runtime_grants_v1 SET ",
                    "active=$1,allowed=$2,digest=$3,payload=$4 WHERE ",
                    "grant_id=$5",
                ),
                concat!(
                    "UPDATE nofy_runtime_grants_v1 SET ",
                    "active=?,allowed=?,digest=?,payload=? WHERE grant_id=?",
                ),
            )
        } else {
            self.query(
                concat!(
                    "INSERT INTO nofy_runtime_grants_v1(active,allowed,digest",
                    ",payload,grant_id,anchor_hash,policy_hash,rule_hash,anch",
                    "or,policy_id,rule_key) ",
                    "VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_grants_v1(active,allowed,digest",
                    ",payload,grant_id,anchor_hash,policy_hash,rule_hash,anch",
                    "or,policy_id,rule_key) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                ),
            )
        };
        let mut q = sqlx::query(stmt)
            .bind(i64::from(grant.active))
            .bind(i64::from(grant.allow))
            .bind(content(grant)?)
            .bind(encode(grant)?)
            .bind(&grant.grant_id);
        if !exists {
            q = q
                .bind(digest_key(&grant.anchor))
                .bind(digest_key(&grant.policy_id))
                .bind(digest_key(&grant.rule_key))
                .bind(&grant.anchor)
                .bind(&grant.policy_id)
                .bind(&grant.rule_key);
        }
        q.execute(&mut **tx).await.map_err(db_error)?;
        Ok(())
    }

    async fn approval_open(
        &self,
        tx: &mut NativeTransaction<'_>,
        thread: &super::execution::ThreadRow,
        run: &super::execution::RunRow,
        request: &ApprovalRequest,
    ) -> Result<bool, Error> {
        if thread.active != run.record.run_id
            || thread.abandoned.is_some()
            || !matches!(run.record.status.as_str(), "running" | "paused")
        {
            return Ok(false);
        }
        let root_address = InputAddress {
            root_run_id: run.record.run_id.clone(),
            run_id: run.record.run_id.clone(),
            thread_id: run.record.thread_id.clone(),
            agent: run.record.snapshot.name().into(),
        };
        let mut addresses = vec![root_address];
        if request.run_id != run.record.run_id {
            let child = self
                .read_child(tx, &run.record.run_id, &request.run_id)
                .await?
                .ok_or_else(|| bad("approval is outside this managed run tree"))?;
            if !matches!(child.status.as_str(), "running" | "paused") {
                return Ok(false);
            }
            addresses.push(InputAddress {
                root_run_id: run.record.run_id.clone(),
                run_id: child.run_id,
                thread_id: child.thread_id,
                agent: child.agent_name,
            });
        }
        for address in addresses {
            let key = address.key()?;
            let stmt = self.query(
                concat!(
                    "SELECT address_key FROM nofy_runtime_commands_v1 WHERE ",
                    "address_hash=$1 AND kind='cancel' AND acknowledged=0 ",
                    "LIMIT 1",
                ),
                concat!(
                    "SELECT address_key FROM nofy_runtime_commands_v1 WHERE ",
                    "address_hash=? AND kind='cancel' AND acknowledged=0 ",
                    "LIMIT 1",
                ),
            );
            if let Some(row) = sqlx::query(stmt)
                .bind(digest_key(&key))
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?
            {
                let original: Option<String> = row.try_get("address_key").map_err(db_error)?;
                if original.as_deref() != Some(&key) {
                    return Err(bad("cancel recipient identity changed"));
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn decide_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        proof: Option<(&Lease, &str)>,
        request: &ApprovalRequest,
        allow: bool,
        scope: ApprovalScope,
        continue_root: Option<&str>,
    ) -> Result<(), Error> {
        let key = request.key()?;
        let before = self
            .read_approval(tx, &key, false)
            .await?
            .ok_or_else(|| bad("no matching pending approval"))?;
        if let Some((lease, root)) = proof {
            if root != before.root {
                return Err(bad("approval is outside this managed run tree"));
            }
            self.check_root(tx, lease, root).await?;
        }
        let (thread, root) = self.lock_run_thread(tx, &before.root).await?;
        let mut row = self
            .read_approval(tx, &key, true)
            .await?
            .ok_or_else(|| bad("no matching pending approval"))?;
        if row.root != before.root
            || row.call != encode(&request.call)?
            || content(&row.request)? != content(request)?
            || row.decision.is_some_and(|previous| previous != allow)
        {
            return Err(bad("decision conflicts with original call"));
        }
        if row.decision.is_none() && !self.approval_open(tx, &thread, &root, request).await? {
            return Err(bad("approval run is no longer active"));
        }
        if row.decision.is_some()
            && row
                .payload
                .get("_decision_scope")
                .and_then(Value::as_str)
                .unwrap_or("once")
                != scope.name()
        {
            return Err(bad("recorded decision scope cannot be changed"));
        }
        if let Some(expected) = continue_root.or_else(|| proof.map(|(_, root)| root)) {
            if expected != row.root
                || self.read_job(tx, expected, true).await?.is_none()
                || request.run_id != expected
                    && self
                        .read_child(tx, expected, &request.run_id)
                        .await?
                        .is_none()
            {
                return Err(bad("approval is outside this managed run tree"));
            }
            if continue_root.is_some() {
                if self
                    .managed_request_in_tx(tx, expected, true)
                    .await?
                    .is_none()
                {
                    return Err(bad("approval is outside this managed run tree"));
                }
                payload_object(&mut row.payload)?.insert("_continue_root".into(), json!(expected));
            }
        }
        if scope != ApprovalScope::Once {
            let offer: ApprovalRuleOffer = serde_json::from_value(
                row.payload
                    .get("_rule_offer")
                    .cloned()
                    .ok_or_else(|| bad("this policy did not offer remembered approval"))?,
            )
            .map_err(|_| bad("invalid stored approval offer"))?;
            if offer.request_digest != content(request)? {
                return Err(bad("offer differs from original request"));
            }
            let anchor = offer
                .anchors
                .get(scope.name())
                .ok_or_else(|| bad("scope is not available for this original root"))?
                .clone();
            let id = content(&(
                "approval-grant-v1",
                scope.name(),
                &anchor,
                &offer.hint.policy_id,
                &offer.hint.rule_key,
                &key,
            ))?;
            if let Some(old) = self.read_grant(tx, &id, true).await? {
                if old.allow != allow {
                    return Err(bad("grant decision changed"));
                }
            } else {
                let now = self.now(tx).await? as u64;
                self.write_grant(
                    tx,
                    &ApprovalGrant {
                        protocol: "nofy.approval-grant/v1".into(),
                        grant_id: id,
                        scope: scope.name().into(),
                        anchor,
                        policy_id: offer.hint.policy_id,
                        rule_key: offer.hint.rule_key,
                        summary: offer.hint.summary,
                        source_approval: key.clone(),
                        allow,
                        revision: 0,
                        active: true,
                        created_at_ms: now,
                        revoke_command_id: None,
                    },
                    false,
                )
                .await?;
            }
        }
        payload_object(&mut row.payload)?.insert("_decision_scope".into(), json!(scope.name()));
        row.decision = Some(allow);
        self.write_approval(tx, &key, &row, true).await?;
        Ok(())
    }

    pub(super) async fn approval_continue_ready(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        reason: &Value,
    ) -> Result<bool, Error> {
        let Some(value) = reason.get("request") else {
            return Ok(false);
        };
        let Ok(request) = serde_json::from_value::<ApprovalRequest>(value.clone()) else {
            return Ok(false);
        };
        let key = request.key()?;
        let Some(row) = self.read_approval(tx, &key, true).await? else {
            return Ok(false);
        };
        Ok(row.root == root
            && row.decision.is_some()
            && row.payload.get("_continue_root").and_then(Value::as_str) == Some(root)
            && content(&row.request)? == content(&request)?)
    }

    pub(super) async fn pending_work_approval(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        run: &str,
    ) -> Result<Option<String>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT original_key,root_id,run_id,call_json,payload,dec",
                "ision FROM nofy_runtime_approvals_v1 WHERE root_hash=$1 ",
                "AND run_hash=$2 AND decision IS NULL ORDER BY ",
                "original_key COLLATE \"C\" LIMIT 1",
            ),
            concat!(
                "SELECT original_key,root_id,run_id,call_json,payload,dec",
                "ision FROM nofy_runtime_approvals_v1 WHERE root_hash=? ",
                "AND run_hash=? AND decision IS NULL ORDER BY BINARY ",
                "original_key LIMIT 1",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(root))
            .bind(digest_key(run))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        if let Some(row) = row {
            let pending = decode_approval(&row, None)?;
            if pending.root != root || pending.request.run_id != run {
                return Err(bad("work approval identity changed"));
            }
            let (thread, record) = self.lock_run_thread(tx, root).await?;
            if self
                .approval_open(tx, &thread, &record, &pending.request)
                .await?
            {
                return Ok(Some(pending.request.call.id));
            }
        }
        Ok(None)
    }
    async fn approval_rows(&self, run: &str, pending: bool) -> Result<Vec<ApprovalRow>, Error> {
        let stmt = match (self.dialect, pending) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE run_hash=$1 ",
                    "AND decision IS NULL ORDER BY key_hash",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE run_hash=? ",
                    "AND decision IS NULL ORDER BY key_hash",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE run_hash=$1 ",
                    "ORDER BY key_hash",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT original_key,root_id,run_id,call_json,payload,dec",
                    "ision FROM nofy_runtime_approvals_v1 WHERE run_hash=? ",
                    "ORDER BY key_hash",
                )
            }
        };
        let mut tx = self.begin().await?;
        let rows = sqlx::query(stmt)
            .bind(digest_key(run))
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let value = decode_approval(&row, None)?;
            if value.request.run_id != run {
                return Err(bad("approval run identity changed"));
            }
            result.push(value);
        }
        if pending {
            // Match the admission gate: pending displays cannot report closed
            // or cancelled approvals as actionable. A decision still checks
            // this under its own transaction.
            result.sort_by(|a, b| a.root.cmp(&b.root));
            let mut open = Vec::with_capacity(result.len());
            for old in result {
                if self.read_run(&mut tx, &old.root, false).await?.is_none() {
                    continue;
                }
                let (thread, root) = self.lock_run_thread(&mut tx, &old.root).await?;
                let current = self
                    .read_approval(&mut tx, &old.request.key()?, true)
                    .await?
                    .ok_or_else(|| bad("pending approval disappeared"))?;
                if current.root != old.root {
                    return Err(bad("approval root identity changed"));
                }
                if current.decision.is_none()
                    && self
                        .approval_open(&mut tx, &thread, &root, &current.request)
                        .await?
                {
                    open.push(current);
                }
            }
            result = open;
        }
        tx.commit().await?;
        Ok(result)
    }
    pub async fn pending_approvals(&self, run: &str) -> Result<Vec<ApprovalRequest>, Error> {
        Ok(self
            .approval_rows(run, true)
            .await?
            .into_iter()
            .map(|r| r.request)
            .collect())
    }
    pub async fn pending_approval_options(&self, run: &str) -> Result<Vec<PendingApproval>, Error> {
        Ok(self
            .approval_rows(run, true)
            .await?
            .into_iter()
            .map(|r| {
                let can_allow_for_session = r
                    .payload
                    .get("_rule_offer")
                    .and_then(|v| v.get("anchors"))
                    .and_then(|v| v.get("session"))
                    .is_some();
                PendingApproval {
                    request: r.request,
                    can_allow_for_session,
                }
            })
            .collect())
    }
    pub async fn recorded_approvals(
        &self,
        run: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<bool>, String, Option<String>)>, Error> {
        Ok(self
            .approval_rows(run, false)
            .await?
            .into_iter()
            .map(|r| {
                (
                    r.request,
                    r.decision,
                    r.payload
                        .get("_decision_scope")
                        .and_then(Value::as_str)
                        .unwrap_or("once")
                        .into(),
                    r.payload
                        .get("_continue_root")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                )
            })
            .collect())
    }
    pub async fn approval_grants(
        &self,
        after: &str,
        limit: usize,
        include_revoked: bool,
    ) -> Result<Vec<ApprovalGrant>, Error> {
        if !(1..=256).contains(&limit) || after.len() > 64 {
            return Err(bad("invalid grants cursor or limit"));
        }
        let stmt = self.query(
            concat!(
                "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                "grant_id>$1 AND ($2=1 OR active=1) ORDER BY grant_id ",
                "LIMIT $3",
            ),
            concat!(
                "SELECT grant_id,anchor,policy_id,rule_key,active,allowed",
                ",digest,payload FROM nofy_runtime_grants_v1 WHERE ",
                "grant_id>? AND (?=1 OR active=1) ORDER BY grant_id ",
                "LIMIT ?",
            ),
        );
        let mut tx = self.begin().await?;
        let rows = sqlx::query(stmt)
            .bind(after)
            .bind(i64::from(include_revoked))
            .bind(limit as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let grants = rows
            .iter()
            .map(|row| decode_grant(row, None))
            .collect::<Result<Vec<_>, _>>()?;
        tx.commit().await?;
        Ok(grants)
    }
}
fn decode_grant(row: &sqlx::any::AnyRow, id: Option<&str>) -> Result<ApprovalGrant, Error> {
    let stored: String = row.try_get("grant_id").map_err(db_error)?;
    let anchor: String = row.try_get("anchor").map_err(db_error)?;
    let policy: String = row.try_get("policy_id").map_err(db_error)?;
    let rule: String = row.try_get("rule_key").map_err(db_error)?;
    let hash: String = row.try_get("digest").map_err(db_error)?;
    let active: i64 = row.try_get("active").map_err(db_error)?;
    let allow: i64 = row.try_get("allowed").map_err(db_error)?;
    let grant: ApprovalGrant = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
    if grant.protocol != "nofy.approval-grant/v1"
        || id.is_some_and(|id| id != stored)
        || grant.grant_id != stored
        || grant.anchor != anchor
        || grant.policy_id != policy
        || grant.rule_key != rule
        || i64::from(grant.active) != active
        || i64::from(grant.allow) != allow
        || content(&grant)? != hash
    {
        return Err(bad("grant identity changed"));
    }
    Ok(grant)
}

#[async_trait::async_trait]
impl ApprovalLifecycle for NetworkRuntimeCore {
    async fn request_approval(
        &self,
        proof: &Lease,
        request: ApprovalRequest,
        rule: Option<RuleApprovalEvidence>,
    ) -> Result<(Option<bool>, Value), Error> {
        if let Some(rule) = rule.as_ref() {
            rule.validate_for(&request)?;
        }
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, proof, &request.run_id).await?;
        let root = request.run_id.clone();
        let key = request.key()?;
        let mut previous = self.read_approval(&mut tx, &key, true).await?;
        if let Some(old) = &previous
            && (old.root != root
                || old.call != encode(&request.call)?
                || content(&old.request)? != content(&request)?)
        {
            return Err(bad("call identity changed"));
        }
        let exists = previous.is_some();
        let mut offer_value = None;
        let mut remembered = None;
        if let Some(rule) = rule.as_ref() {
            if request.policy_id.as_deref() != Some(&rule.policy_id) {
                return Err(bad("hint belongs to another compiled policy"));
            }
            let mut anchors = BTreeMap::from([
                ("root".into(), format!("root:{root}")),
                ("thread".into(), format!("thread:{}", proof.key())),
            ]);
            if let Some(session) = self.session_on_thread(&mut tx, proof.key()).await? {
                let job = self
                    .read_job(&mut tx, &root, false)
                    .await?
                    .ok_or_else(|| bad("session root job missing"))?;
                self.verify_session_member(&mut tx, &session, &job).await?;
                anchors.insert("session".into(), format!("session:{}", session.session.id));
            }
            let offer = ApprovalRuleOffer {
                hint: rule.clone(),
                anchors,
                request_digest: content(&request)?,
            };
            offer_value =
                Some(serde_json::to_value(&offer).map_err(|_| bad("invalid rule offer"))?);
            remembered = self.matching_grant(&mut tx, &offer).await?;
        }
        let mut row = if let Some(old) = previous.take() {
            old
        } else {
            let mut payload =
                serde_json::to_value(&request).map_err(|_| bad("approval request encoding"))?;
            if let Some(offer) = offer_value.clone() {
                payload_object(&mut payload)?.insert("_rule_offer".into(), offer);
            }
            ApprovalRow {
                root,
                call: encode(&request.call)?,
                request: request.clone(),
                payload,
                decision: None,
            }
        };
        if row.decision.is_none() {
            if let Some((allow, id)) = remembered {
                payload_object(&mut row.payload)?.insert("_decision_scope".into(), json!("once"));
                payload_object(&mut row.payload)?.insert("_grant_id".into(), json!(id));
                row.decision = Some(allow);
            } else if row.payload.get("_rule_offer").is_none()
                && let Some(offer) = offer_value
            {
                payload_object(&mut row.payload)?.insert("_rule_offer".into(), offer);
            }
        }
        if encode(&row.payload)?.len() > 512 * 1024 {
            return Err(bad("approval offer exceeds 512 KiB"));
        }
        let public = if rule.is_some() {
            scope_offer(&row.payload, &request)?
        } else {
            Value::Null
        };
        self.write_approval(&mut tx, &key, &row, exists).await?;
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await?;
        Ok((row.decision, public))
    }
    async fn decide_approval(
        &self,
        request: &ApprovalRequest,
        allow: bool,
        scope: ApprovalScope,
        continue_root: Option<&str>,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.decide_in_tx(&mut tx, None, request, allow, scope, continue_root)
            .await?;
        tx.commit().await
    }
    async fn decide_fenced_approval(
        &self,
        proof: &Lease,
        root: &str,
        request: &ApprovalRequest,
        allow: bool,
        scope: ApprovalScope,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, proof).await?;
        self.decide_in_tx(&mut tx, Some((proof, root)), request, allow, scope, None)
            .await?;
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
    async fn revoke_approval(
        &self,
        id: &str,
        revision: u64,
        command: &str,
    ) -> Result<ApprovalGrant, Error> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad("expected exact grant ID"));
        }
        crate::system::bounded_name(command)?;
        let mut tx = self.begin().await?;
        let mut record = self
            .read_grant(&mut tx, id, true)
            .await?
            .ok_or_else(|| bad("grant not found"))?;
        if !record.active
            && record.revoke_command_id.as_deref() == Some(command)
            && record.revision == revision.saturating_add(1)
        {
            return Ok(record);
        }
        if record.revision != revision || !record.active {
            return Err(bad("grant revision changed or already revoked"));
        }
        record.active = false;
        record.revision = record
            .revision
            .checked_add(1)
            .ok_or_else(|| bad("grant revision exhausted"))?;
        record.revoke_command_id = Some(command.into());
        self.write_grant(&mut tx, &record, true).await?;
        tx.commit().await?;
        Ok(record)
    }
}
