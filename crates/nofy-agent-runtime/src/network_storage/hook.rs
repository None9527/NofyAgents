//! Primitive Hook effect native authority. The outer Hook journal, source
//! checkpoint, immutable effect frame and all original budget floors remain
//! part of the same fenced native transaction.
use super::*;
use crate::{
    governance::{self, PrimitiveState},
    hooks::{
        HookDecision, HookEvent,
        journal::Saved,
        primitive::{
            self,
            frame::{self, Frame},
        },
    },
    runtime_contract::{
        FencedHookEffects, HookEffectIntent as Intent, HookEffectLocation, HookEffectReplay,
        HookEffectSource as Source, effect_id,
    },
    system::content_digest,
};
use serde_json::{Value, json};
mod recovery;

impl NetworkRuntimeCore {
    async fn check_hook_root(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        root: &str,
        composition: &str,
    ) -> Result<(), Error> {
        let row = self.check_root(tx, lease, root).await?;
        if row.record.composition != composition {
            return Err(invalid("Hook root composition changed"));
        }
        Ok(())
    }
    async fn hook_checkpoint(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
    ) -> Result<Option<Checkpoint>, Error> {
        let cp = self.load_checkpoint(tx, key, true).await?;
        if cp.as_ref().is_some_and(|c| c.version != 1) {
            return Err(invalid("Hook checkpoint version changed"));
        }
        Ok(cp)
    }
    async fn save_hook_checkpoint(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        old: Option<u64>,
        mut cp: Checkpoint,
    ) -> Result<(), Error> {
        cp.revision = old
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("Hook checkpoint revision exhausted"))?;
        self.save_checkpoint(tx, key, old, cp).await
    }
    async fn hook_outer(
        &self,
        tx: &mut NativeTransaction<'_>,
        intent: &Intent,
    ) -> Result<(Checkpoint, Saved), Error> {
        let cp = self
            .hook_checkpoint(tx, &intent.journal_key)
            .await?
            .ok_or_else(|| invalid("original Hook intent missing"))?;
        let saved = frame::validate_outer(&cp, intent)?;
        Ok((cp, saved))
    }
    async fn hook_source_matches(
        &self,
        tx: &mut NativeTransaction<'_>,
        intent: &Intent,
        event: &HookEvent,
    ) -> Result<bool, Error> {
        if let Some(cp) = self.hook_checkpoint(tx, &intent.source.key).await? {
            frame::source_matches_checkpoint(&cp, intent, event)
        } else {
            Ok(false)
        }
    }
    async fn validate_hook_access(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        intent: &Intent,
    ) -> Result<(), Error> {
        self.check_hook_root(tx, lease, &intent.root, &intent.root_composition)
            .await?;
        if intent.id != effect_id(&intent.event_id, &intent.hook, &intent.journal_key) {
            return Err(invalid("Hook effect intent identity changed"));
        }
        let (_, saved) = self.hook_outer(tx, intent).await?;
        if !self.hook_source_matches(tx, intent, &saved.event).await? {
            return Err(invalid("Hook source advanced"));
        }
        // A supervised Hook may inherit the session budget root, not an
        // unrelated run's ledger. This also establishes the original member.
        let ledger = self.budget_root_in_tx(tx, lease, &intent.root).await?;
        if intent.scopes.iter().any(|s| s.root_run_id != ledger) {
            return Err(invalid("Hook budget scope belongs to another root"));
        }
        Ok(())
    }
    async fn hook_index(&self, tx: &mut NativeTransaction<'_>, frame: &Frame) -> Result<(), Error> {
        let intent = &frame.intent;
        let stmt = self.query(
            concat!(
                "SELECT root_id,root_hash,checkpoint_key,intent_digest ",
                "FROM nofy_runtime_hook_effects_v1 WHERE effect_id=$1",
            ),
            concat!(
                "SELECT root_id,root_hash,checkpoint_key,intent_digest ",
                "FROM nofy_runtime_hook_effects_v1 WHERE effect_id=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(&intent.id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("Hook effect index missing"))?;
        if row.try_get::<String, _>("root_id").map_err(db_error)? != intent.root
            || row.try_get::<String, _>("root_hash").map_err(db_error)? != digest_key(&intent.root)
            || row
                .try_get::<String, _>("checkpoint_key")
                .map_err(db_error)?
                != frame::effect_key(&intent.id)
            || row
                .try_get::<String, _>("intent_digest")
                .map_err(db_error)?
                != content_digest(intent)?
        {
            return Err(invalid("Hook effect index identity changed"));
        }
        Ok(())
    }
    async fn load_hook_frame(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
    ) -> Result<Option<(Checkpoint, Frame)>, Error> {
        let key = frame::effect_key(id);
        let Some(cp) = self.hook_checkpoint(tx, &key).await? else {
            return Ok(None);
        };
        let frame = frame::decode(&cp)?;
        if frame.intent.id != id {
            return Err(invalid("Hook frame key changed"));
        }
        self.hook_index(tx, &frame).await?;
        Ok(Some((cp, frame)))
    }
    async fn store_hook_frame(
        &self,
        tx: &mut NativeTransaction<'_>,
        old: Option<u64>,
        frame: &Frame,
    ) -> Result<(), Error> {
        let key = frame::effect_key(&frame.intent.id);
        if old.is_none() {
            let stmt = self.query(
                concat!(
                    "INSERT INTO nofy_runtime_hook_effects_v1(effect_id,root_",
                    "hash,root_id,checkpoint_key,intent_digest) ",
                    "VALUES($1,$2,$3,$4,$5)",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_hook_effects_v1(effect_id,root_",
                    "hash,root_id,checkpoint_key,intent_digest) ",
                    "VALUES(?,?,?,?,?)",
                ),
            );
            sqlx::query(stmt)
                .bind(&frame.intent.id)
                .bind(digest_key(&frame.intent.root))
                .bind(&frame.intent.root)
                .bind(&key)
                .bind(content_digest(&frame.intent)?)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
        } else {
            self.hook_index(tx, frame).await?;
        }
        self.save_hook_checkpoint(tx, &key, old, frame::frame_checkpoint(frame)?)
            .await
    }
}

#[async_trait::async_trait]
impl FencedHookEffects for NetworkFencedState {
    fn lease(&self) -> &Lease {
        &self.proof
    }
    async fn resolve_hook_source(
        &self,
        root: String,
        root_composition: String,
        event: HookEvent,
        location: Option<HookEffectLocation>,
    ) -> Result<Source, Error> {
        let mut tx = self.core.begin().await?;
        self.core
            .check_hook_root(&mut tx, &self.proof, &root, &root_composition)
            .await?;
        if event.scope.root_run_id != root {
            return Err(invalid("Hook source root changed"));
        }
        let (key, composition, graph) = if let Some(p) = location {
            (p.key, p.composition, p.graph)
        } else if event.scope.run_id == root {
            (self.proof.key().to_owned(), root_composition, false)
        } else {
            let child = self
                .core
                .read_child(&mut tx, &root, &event.scope.run_id)
                .await?
                .ok_or_else(|| invalid("Hook source not recorded descendant"))?;
            (
                child.checkpoint_key.unwrap_or_else(|| {
                    crate::state::checkpoint_key(&child.agent_name, &child.thread_id)
                }),
                child.composition,
                false,
            )
        };
        let cp = self
            .core
            .hook_checkpoint(&mut tx, &key)
            .await?
            .ok_or_else(|| invalid("Hook source checkpoint missing"))?;
        if cp.composition != composition {
            return Err(invalid("Hook source composition changed"));
        }
        let source = Source {
            key,
            composition,
            graph,
            fingerprint: primitive::parent_fingerprint(&cp.state, &event)?,
        };
        self.core.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await?;
        Ok(source)
    }
    async fn replay_hook_effect(&self, intent: Intent) -> Result<HookEffectReplay, Error> {
        let c = &self.core;
        let mut tx = c.begin().await?;
        c.validate_hook_access(&mut tx, &self.proof, &intent)
            .await?;
        let old = c.load_hook_frame(&mut tx, &intent.id).await?;
        let (revision, mut frame) = if let Some((cp, frame)) = old {
            if content_digest(&frame.intent)? != content_digest(&intent)? {
                return Err(invalid("Hook primitive contract changed"));
            }
            (Some(cp.revision), frame)
        } else {
            (
                None,
                Frame {
                    version: 1,
                    intent: intent.clone(),
                    result: None,
                    reconciliation: None,
                },
            )
        };
        let result = if let Some(result) = frame.result.clone() {
            HookEffectReplay::Result(result)
        } else {
            let state = governance::network::inspect_primitive_in_tx(
                c,
                &mut tx,
                &intent.scopes,
                &intent.operation,
                &intent.fingerprint,
            )
            .await?;
            match state {
                PrimitiveState::Recorded(receipt) => {
                    let now = u64::try_from(c.now(&mut tx).await?)
                        .map_err(|_| invalid("negative database time"))?;
                    governance::network::settle_primitive_in_tx(
                        c,
                        &mut tx,
                        &intent.scopes,
                        &intent.operation,
                        &intent.fingerprint,
                        &receipt,
                        false,
                        now,
                    )
                    .await?;
                    frame.result = Some(receipt.value.clone());
                    c.store_hook_frame(&mut tx, revision, &frame).await?;
                    HookEffectReplay::Result(receipt.value)
                }
                PrimitiveState::Uncertain => {
                    if let Some(scope) = intent.scopes.first() {
                        if revision.is_none() {
                            c.store_hook_frame(&mut tx, None, &frame).await?;
                        }
                        HookEffectReplay::Pause(
                            json!({"kind":"budget_uncertain","operation_id":intent.operation,"scope":scope}),
                        )
                    } else if revision.is_some() {
                        HookEffectReplay::Pause(
                            json!({"kind":"uncertain_hook","event_id":intent.event_id,"hook":intent.hook}),
                        )
                    } else {
                        HookEffectReplay::Empty
                    }
                }
                PrimitiveState::Undispatched if revision.is_some() && intent.scopes.is_empty() => {
                    HookEffectReplay::Pause(
                        json!({"kind":"uncertain_hook","event_id":intent.event_id,"hook":intent.hook}),
                    )
                }
                _ => HookEffectReplay::Empty,
            }
        };
        c.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await?;
        Ok(result)
    }
    async fn begin_hook_effect(&self, intent: Intent) -> Result<(), Error> {
        let c = &self.core;
        let mut tx = c.begin().await?;
        c.validate_hook_access(&mut tx, &self.proof, &intent)
            .await?;
        if let Some((_, old)) = c.load_hook_frame(&mut tx, &intent.id).await? {
            if content_digest(&old.intent)? != content_digest(&intent)? {
                return Err(invalid("Hook primitive contract changed"));
            }
        } else {
            c.store_hook_frame(
                &mut tx,
                None,
                &Frame {
                    version: 1,
                    intent,
                    result: None,
                    reconciliation: None,
                },
            )
            .await?;
        }
        c.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await
    }
    async fn complete_hook_effect(&self, intent: Intent, result: Value) -> Result<(), Error> {
        let c = &self.core;
        let mut tx = c.begin().await?;
        c.validate_hook_access(&mut tx, &self.proof, &intent)
            .await?;
        let (cp, mut frame) = c
            .load_hook_frame(&mut tx, &intent.id)
            .await?
            .ok_or_else(|| invalid("Hook primitive intent missing"))?;
        if content_digest(&frame.intent)? != content_digest(&intent)?
            || frame.result.as_ref().is_some_and(|old| old != &result)
        {
            return Err(invalid("Hook primitive receipt changed"));
        }
        if frame.result.is_none() {
            if !intent.scopes.is_empty() {
                match governance::network::inspect_primitive_in_tx(
                    c,
                    &mut tx,
                    &intent.scopes,
                    &intent.operation,
                    &intent.fingerprint,
                )
                .await?
                {
                    PrimitiveState::Recorded(r) if r.value == result => {}
                    _ => {
                        return Err(invalid(
                            "Hook primitive result lacks original budget receipts",
                        ));
                    }
                }
            }
            frame.result = Some(result);
            c.store_hook_frame(&mut tx, Some(cp.revision), &frame)
                .await?;
        }
        c.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await
    }
    async fn hook_reconciliation_id(&self, id: String) -> Result<Option<String>, Error> {
        let c = &self.core;
        let mut tx = c.begin().await?;
        c.check_lease(&mut tx, &self.proof).await?;
        let result = if let Some((_, frame)) = c.load_hook_frame(&mut tx, &id).await? {
            c.check_hook_root(
                &mut tx,
                &self.proof,
                &frame.intent.root,
                &frame.intent.root_composition,
            )
            .await?;
            frame.reconciliation
        } else {
            None
        };
        tx.commit().await?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
