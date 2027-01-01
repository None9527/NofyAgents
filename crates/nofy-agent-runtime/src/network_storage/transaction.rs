//! Every committed work change shares its owning mutation transaction.
//! Changes accumulate in memory until commit, when the global cursor rail is
//! acquired *after* domain mutations. Rollback drops the batch with SQL state.
use super::*;
use sqlx::{Any, AnyConnection, Transaction};
use std::{
    collections::BTreeMap,
    ops::{Deref, DerefMut},
};

struct Change {
    root: String,
    run: String,
    kind: &'static str,
    status: Option<String>,
}

pub(super) struct Savepoint {
    changes: usize,
    hints: observe::Hints,
    declarations: usize,
    identities: usize,
}

pub(crate) struct NativeTransaction<'a> {
    core: &'a NetworkRuntimeCore,
    authority_version: i64,
    inner: Transaction<'a, Any>,
    changes: Vec<Change>,
    proofs: BTreeMap<String, Lease>,
    hints: observe::Hints,
    declarations: Vec<admission::Declaration>,
    identities: Vec<admission::Identity>,
}

impl<'a> NativeTransaction<'a> {
    pub(super) fn new(
        core: &'a NetworkRuntimeCore,
        inner: Transaction<'a, Any>,
        authority_version: i64,
    ) -> Self {
        Self {
            core,
            authority_version,
            inner,
            changes: vec![],
            proofs: BTreeMap::new(),
            hints: observe::Hints::default(),
            declarations: vec![],
            identities: vec![],
        }
    }
    pub(super) fn reclamation_marked(&self) -> bool {
        self.authority_version == 6
    }
    pub(super) fn mark_reclamation(&mut self) {
        self.authority_version = 6;
    }

    pub(super) fn record_proof(&mut self, proof: &Lease) {
        self.proofs.insert(proof.key().into(), proof.clone());
    }
    pub(super) fn managed(&self) -> bool {
        self.core.managed.is_some()
    }
    pub(super) fn stage_declaration(
        &mut self,
        kind: &'static str,
        key: &str,
        payload: &str,
    ) -> Result<(), Error> {
        if self.managed() {
            let bytes = self
                .declarations
                .iter()
                .map(|d| d.payload.len() + d.key.len())
                .sum::<usize>();
            if self.declarations.len() >= 1024
                || bytes
                    .saturating_add(payload.len())
                    .saturating_add(key.len())
                    > 256 * 1024 * 1024
                || payload.len() > 64 * 1024 * 1024
                || key.is_empty()
                || key.len() > 65536
            {
                return Err(invalid("declared mutation exceeds limits"));
            }
            self.declarations.push(admission::Declaration {
                kind,
                key: key.to_owned(),
                payload: payload.to_owned(),
            });
        }
        Ok(())
    }
    pub(super) fn stage_identity(
        &mut self,
        kind: &'static str,
        key: &str,
        composition: &str,
        root: Option<&str>,
    ) -> Result<(), Error> {
        if self.managed() {
            if self.identities.len() >= 1024
                || key.is_empty()
                || key.len() > 65536
                || composition.len() > 16 * 1024 * 1024
            {
                return Err(invalid("retained identity exceeds limits"));
            }
            self.identities.push(admission::Identity {
                kind,
                key: key.to_owned(),
                digest: digest_key(composition),
                root: root.map(str::to_owned),
            });
        }
        Ok(())
    }
    pub(super) fn work_change(
        &mut self,
        root: &str,
        run: &str,
        kind: &'static str,
        status: Option<&str>,
    ) -> Result<(), Error> {
        if root.is_empty()
            || run.is_empty()
            || root.len() > 4096
            || run.len() > 4096
            || kind.len() > 32
            || status.is_some_and(|s| s.len() > 32)
            || self.changes.len() >= 32768
        {
            return Err(invalid("native work change batch exceeds contract"));
        }
        self.hints.runs = true;
        if matches!(kind, "run" | "job") {
            self.hints.sessions = true;
        }
        self.changes.push(Change {
            root: root.into(),
            run: run.into(),
            kind,
            status: status.map(str::to_owned),
        });
        Ok(())
    }
    pub(super) fn note_job(&mut self) {
        self.hints.sessions = true;
        self.hints.runs = true;
    }
    pub(super) fn note_session(&mut self) {
        self.hints.sessions = true;
    }
    pub(super) fn note_event(&mut self, root: &str) {
        self.hints.event(root);
    }
    pub(super) async fn administrative_savepoint(&mut self) -> Result<Savepoint, Error> {
        sqlx::raw_sql("SAVEPOINT administrative_action")
            .execute(&mut **self)
            .await
            .map_err(db_error)?;
        Ok(Savepoint {
            changes: self.changes.len(),
            hints: self.hints.clone(),
            declarations: self.declarations.len(),
            identities: self.identities.len(),
        })
    }
    pub(super) async fn administrative_finish(
        &mut self,
        marker: Savepoint,
        accepted: bool,
    ) -> Result<(), Error> {
        if !accepted {
            sqlx::raw_sql("ROLLBACK TO SAVEPOINT administrative_action")
                .execute(&mut **self)
                .await
                .map_err(db_error)?;
            self.changes.truncate(marker.changes);
            self.hints = marker.hints;
            self.declarations.truncate(marker.declarations);
            self.identities.truncate(marker.identities);
        }
        sqlx::raw_sql("RELEASE SAVEPOINT administrative_action")
            .execute(&mut **self)
            .await
            .map_err(db_error)?;
        Ok(())
    }
    pub(crate) async fn commit(mut self) -> Result<(), Error> {
        let core = self.core;
        let declarations = std::mem::take(&mut self.declarations);
        let identities = std::mem::take(&mut self.identities);
        let proofs = self.proofs.values().cloned().collect::<Vec<_>>();
        let retained_mutation = !declarations.is_empty() || !identities.is_empty();
        // The permit and native shared rail remain held through the original
        // durable commit. Auxiliary state may only borrow retained roots.
        let _permit = core
            .admit_declarations(&mut self, declarations, identities, &proofs)
            .await?;
        if retained_mutation {
            for proof in &proofs {
                core.check_lease(&mut self, proof).await?;
            }
        }
        if !self.changes.is_empty() {
            let core = self.core;
            let changes = std::mem::take(&mut self.changes);
            // Reserve a contiguous range while holding the single global row
            // lock. This lock survives through commit; a later cursor cannot
            // become visible ahead of an earlier transaction.
            let first = core.checked_sequence(&mut self, "work_change").await?;
            let last = first
                .checked_add(
                    i64::try_from(changes.len().saturating_sub(1))
                        .map_err(|_| invalid("work change range exhausted"))?,
                )
                .ok_or_else(|| invalid("work change range exhausted"))?;
            if last != first {
                let stmt = core.query(
                    concat!(
                        "UPDATE nofy_runtime_sequences_v1 SET seq_value=$1 WHERE ",
                        "rail='work_change' AND seq_value=$2",
                    ),
                    concat!(
                        "UPDATE nofy_runtime_sequences_v1 SET seq_value=? WHERE ",
                        "rail='work_change' AND seq_value=?",
                    ),
                );
                let updated = sqlx::query(stmt)
                    .bind(last)
                    .bind(first)
                    .execute(&mut *self)
                    .await
                    .map_err(db_error)?
                    .rows_affected();
                if updated != 1 {
                    return Err(invalid("work change range changed"));
                }
            }
            for (cursor, c) in (first..=last).zip(changes) {
                let stmt = core.query(
                    concat!(
                        "INSERT INTO nofy_runtime_work_changes_v1(change_seq,root",
                        "_hash,root_id,run_hash,run_id,change_kind,native_status)",
                        " VALUES($1,$2,$3,$4,$5,$6,$7)",
                    ),
                    concat!(
                        "INSERT INTO nofy_runtime_work_changes_v1(change_seq,root",
                        "_hash,root_id,run_hash,run_id,change_kind,native_status)",
                        " VALUES(?,?,?,?,?,?,?)",
                    ),
                );
                sqlx::query(stmt)
                    .bind(cursor)
                    .bind(digest_key(&c.root))
                    .bind(&c.root)
                    .bind(digest_key(&c.run))
                    .bind(&c.run)
                    .bind(c.kind)
                    .bind(c.status)
                    .execute(&mut *self)
                    .await
                    .map_err(db_error)?;
            }
            // The cursor lock can block until another command commits.
            // Recheck the already-owned lease rows after obtaining it.
            // No new cross-root domain lock is acquired here.
            let proofs = std::mem::take(&mut self.proofs);
            for proof in proofs.values() {
                core.check_lease(&mut self, proof).await?;
            }
        }
        core.check_scheduler(&mut self.inner, true).await?;
        self.inner.commit().await.map_err(commit_error)?;
        // Durable commit has already succeeded. A failed advisory signal is
        // not a failed SQL command; callers poll committed evidence instead.
        if let Err(error) = self.core.observer.committed(self.hints) {
            eprintln!("native runtime observation hint unavailable: {error}");
        }
        Ok(())
    }
}
impl Deref for NativeTransaction<'_> {
    type Target = AnyConnection;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl DerefMut for NativeTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
