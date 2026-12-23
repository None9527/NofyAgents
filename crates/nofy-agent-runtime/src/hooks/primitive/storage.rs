use super::*;
use crate::{
    Checkpoint,
    durable::{GuardedCheckpointer, SqliteStore, check_lease, db_error},
    runtime_contract::{
        FencedHookEffects, HookEffectIntent as Intent, HookEffectLocation, HookEffectReplay,
        HookEffectSource as Source, effect_id,
    },
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

mod recovery;
pub(crate) use recovery::{accept, accepted, target, targets};

#[derive(Serialize, Deserialize)]
struct Frame {
    version: u32,
    intent: Intent,
    result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reconciliation: Option<String>,
}

fn effect_key(id: &str) -> String {
    format!("hook-effect-v1:{id}")
}
fn frame_composition(intent: &Intent) -> Result<String, Error> {
    Ok(format!(
        "hook-effect/v1:{}",
        crate::system::content_digest(intent)?
    ))
}
fn load(tx: &Transaction<'_>, key: &str) -> Result<Option<Checkpoint>, Error> {
    let row: Option<(u64, String)> = tx
        .query_row(
            "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    row.map(|(revision, payload)| {
        let cp: Checkpoint = serde_json::from_str(&payload).map_err(db_error)?;
        if cp.version != 1 || cp.revision != revision {
            return Err(checkpoint(
                "Hook effect checkpoint version/revision changed",
            ));
        }
        Ok(cp)
    })
    .transpose()
}
fn save(
    tx: &Transaction<'_>,
    key: &str,
    old: Option<u64>,
    mut cp: Checkpoint,
) -> Result<u64, Error> {
    cp.revision = old
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| checkpoint("Hook effect revision exhausted"))?;
    let payload = serde_json::to_string(&cp).map_err(db_error)?;
    let changed = if let Some(old) = old {
        tx.execute("UPDATE agent_runtime_checkpoints SET revision=?1,payload=?2 WHERE key=?3 AND revision=?4",params![cp.revision,payload,key,old]).map_err(db_error)?
    } else {
        tx.execute("INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES(?1,?2,?3) ON CONFLICT(key) DO NOTHING",params![key,cp.revision,payload]).map_err(db_error)?
    };
    if changed != 1 {
        return Err(checkpoint("Hook effect checkpoint changed"));
    }
    Ok(cp.revision)
}
fn decode(cp: &Checkpoint) -> Result<Frame, Error> {
    let frame: Frame = serde_json::from_value(cp.state.data.clone()).map_err(db_error)?;
    if frame.version != 1
        || cp.composition != frame_composition(&frame.intent)?
        || !digest_id(&frame.intent.id)
        || frame.intent.id
            != effect_id(
                &frame.intent.event_id,
                &frame.intent.hook,
                &frame.intent.journal_key,
            )
    {
        return Err(checkpoint("Hook effect intent identity changed"));
    }
    Ok(frame)
}
fn frame_checkpoint(frame: &Frame) -> Result<Checkpoint, Error> {
    Ok(Checkpoint {
        version: 1,
        revision: 0,
        composition: frame_composition(&frame.intent)?,
        state: RunState {
            data: serde_json::to_value(frame).map_err(db_error)?,
            ..Default::default()
        },
    })
}
fn outer(
    tx: &Transaction<'_>,
    intent: &Intent,
) -> Result<(Checkpoint, crate::hooks::journal::Saved), Error> {
    let cp =
        load(tx, &intent.journal_key)?.ok_or_else(|| checkpoint("original Hook intent missing"))?;
    let saved: crate::hooks::journal::Saved =
        serde_json::from_value(cp.state.data.clone()).map_err(db_error)?;
    if cp.composition != intent.bus
        || saved.hook != intent.hook
        || saved.event.id != intent.event_id
        || crate::system::content_digest(&saved.event)? != intent.event_digest
        || saved.event.scope.root_run_id != intent.root
        || saved.controller.is_some()
        || saved.resume.as_deref() != Some(intent.authority.as_str())
    {
        return Err(checkpoint("original Hook effect authority changed"));
    }
    Ok((cp, saved))
}
fn source_matches(tx: &Transaction<'_>, intent: &Intent, event: &HookEvent) -> Result<bool, Error> {
    let Some(cp) = load(tx, &intent.source.key)? else {
        return Ok(false);
    };
    let owner = if intent.source.graph {
        cp.state.data.get("run_id").and_then(Value::as_str) == Some(event.scope.run_id.as_str())
    } else {
        cp.state
            .execution_run_id
            .as_deref()
            .or(cp.state.hook_progress.run_id.as_deref())
            == Some(event.scope.run_id.as_str())
    };
    Ok(cp.composition == intent.source.composition
        && owner
        && parent_fingerprint(&cp.state, event)? == intent.source.fingerprint)
}

fn check_hook_root(
    tx: &Transaction<'_>,
    lease: &crate::lease::Lease,
    root: &str,
    composition: &str,
    now: u64,
) -> Result<(), Error> {
    crate::supervisor::check_supervised_root(tx, lease, root, now)?;
    let stored: String = tx
        .query_row(
            "SELECT json_extract(payload,'$.composition') FROM agent_runtime_runs WHERE id=?1",
            [root],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if stored != composition {
        return Err(checkpoint("Hook root composition changed"));
    }
    Ok(())
}

impl GuardedCheckpointer {
    async fn hook_effect_access<T: Send + 'static>(
        &self,
        intent: Intent,
        operation: impl FnOnce(&Transaction<'_>, &Intent) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let guard = self.clone();
        self.store
            .clone()
            .transaction_owned(guard.lease.clone(), move |tx| {
                check_hook_root(
                    tx,
                    &guard.lease,
                    &intent.root,
                    &intent.root_composition,
                    guard.store.clock.now_ms(),
                )?;
                if intent.id != effect_id(&intent.event_id, &intent.hook, &intent.journal_key) {
                    return Err(checkpoint("Hook effect intent identity changed"));
                }
                let (_, saved) = outer(tx, &intent)?;
                if !source_matches(tx, &intent, &saved.event)? {
                    return Err(checkpoint("Hook source advanced"));
                }
                operation(tx, &intent)
            })
            .await
    }
}
#[async_trait::async_trait]
impl FencedHookEffects for GuardedCheckpointer {
    fn lease(&self) -> &crate::lease::Lease {
        &self.lease
    }

    async fn resolve_hook_source(
        &self,
        root: String,
        root_composition: String,
        event: HookEvent,
        location: Option<HookEffectLocation>,
    ) -> Result<Source, Error> {
        let guard = self.clone();
        self.store
            .clone()
            .transaction(move |tx| {
                check_hook_root(
                    tx,
                    &guard.lease,
                    &root,
                    &root_composition,
                    guard.store.clock.now_ms(),
                )?;
                if event.scope.root_run_id != root {
                    return Err(checkpoint("Hook source root changed"));
                }
                let found = location.map(|p| (p.key, p.composition, p.graph));
                let (key, composition, graph) = if let Some(found) = found {
                    found
                } else if event.scope.run_id == root {
                    (guard.lease.key.clone(), root_composition.clone(), false)
                } else {
                    let child_key =
                        serde_json::to_string(&(&root, &event.scope.run_id)).map_err(db_error)?;
                    let payload: Option<String> = tx
                        .query_row(
                            "SELECT payload FROM agent_runtime_children
                         WHERE root_id = ?1 AND key = ?2 AND mode = 'attached'",
                            params![root, child_key],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_error)?;
                    let child: crate::supervisor::ChildRunRecord =
                        serde_json::from_str(&payload.ok_or_else(|| {
                            checkpoint("Hook source is not a recorded descendant")
                        })?)
                        .map_err(db_error)?;
                    (
                        child.checkpoint_key.unwrap_or_else(|| {
                            crate::state::checkpoint_key(&child.agent_name, &child.thread_id)
                        }),
                        child.composition,
                        false,
                    )
                };
                let cp =
                    load(tx, &key)?.ok_or_else(|| checkpoint("Hook source checkpoint missing"))?;
                if cp.composition != composition {
                    return Err(checkpoint("Hook source composition changed"));
                }
                Ok(Source {
                    key,
                    composition,
                    graph,
                    fingerprint: parent_fingerprint(&cp.state, &event)?,
                })
            })
            .await
    }
    async fn replay_hook_effect(&self, intent: Intent) -> Result<HookEffectReplay, Error> {
        let clock = self.store.clock.clone();
        self.hook_effect_access(intent,move|tx,intent| {
            let key=effect_key(&intent.id);
            let old=load(tx,&key)?;
            let mut frame=match &old {
                Some(cp)=>{let frame=decode(cp)?;if crate::system::content_digest(&frame.intent)?!=crate::system::content_digest(intent)? {return Err(checkpoint("Hook primitive contract changed"));} frame},
                None=>Frame {version:1,intent:intent.clone(),result:None,reconciliation:None},
            };
            if let Some(result)=frame.result {return Ok(HookEffectReplay::Result(result));}
            let state=crate::governance::sqlite::inspect_primitive(tx,&intent.scopes,&intent.operation,&intent.fingerprint)?;
            match state {
                crate::governance::sqlite::PrimitiveState::Recorded(receipt)=>{
                    crate::governance::sqlite::settle_primitive(tx,&intent.scopes,&intent.operation,&intent.fingerprint,&receipt,false,clock.now_ms())?;
                    frame.result=Some(receipt.value.clone());save(tx,&key,old.as_ref().map(|p|p.revision),frame_checkpoint(&frame)?)?;
                    Ok(HookEffectReplay::Result(receipt.value))
                }
                crate::governance::sqlite::PrimitiveState::Uncertain => {
                    if let Some(first_scope) = intent.scopes.first() {
                        if old.is_none() {
                            save(tx, &key, None, frame_checkpoint(&frame)?)?;
                        }
                        Ok(HookEffectReplay::Pause(
                            json!({"kind":"budget_uncertain","operation_id":intent.operation,"scope":first_scope}),
                        ))
                    } else if old.is_some() {
                        Ok(HookEffectReplay::Pause(
                            json!({"kind":"uncertain_hook","event_id":intent.event_id,"hook":intent.hook}),
                        ))
                    } else {
                        Ok(HookEffectReplay::Empty)
                    }
                }
                _ if old.is_some() && intent.scopes.is_empty()=>Ok(HookEffectReplay::Pause(json!({"kind":"uncertain_hook","event_id":intent.event_id,"hook":intent.hook}))),
                _=>Ok(HookEffectReplay::Empty),
            }
        }).await
    }
    async fn begin_hook_effect(&self, intent: Intent) -> Result<(), Error> {
        self.hook_effect_access(intent, |tx, intent| {
            let key = effect_key(&intent.id);
            if let Some(cp) = load(tx, &key)? {
                let old = decode(&cp)?;
                if crate::system::content_digest(&old.intent)?
                    != crate::system::content_digest(intent)?
                {
                    return Err(checkpoint("Hook primitive contract changed"));
                }
            } else {
                save(
                    tx,
                    &key,
                    None,
                    frame_checkpoint(&Frame {
                        version: 1,
                        intent: intent.clone(),
                        result: None,
                        reconciliation: None,
                    })?,
                )?;
            }
            Ok(())
        })
        .await
    }

    async fn complete_hook_effect(&self, intent: Intent, result: Value) -> Result<(), Error> {
        self.hook_effect_access(intent, move |tx, intent| {
            let key = effect_key(&intent.id);
            let cp = load(tx, &key)?.ok_or_else(|| checkpoint("Hook primitive intent missing"))?;
            let mut frame = decode(&cp)?;
            if crate::system::content_digest(&frame.intent)?
                != crate::system::content_digest(intent)?
                || frame.result.as_ref().is_some_and(|old| old != &result)
            {
                return Err(checkpoint("Hook primitive receipt changed"));
            }
            if frame.result.is_some() {
                return Ok(());
            }
            if !intent.scopes.is_empty() {
                match crate::governance::sqlite::inspect_primitive(
                    tx,
                    &intent.scopes,
                    &intent.operation,
                    &intent.fingerprint,
                )? {
                    crate::governance::sqlite::PrimitiveState::Recorded(receipt)
                        if receipt.value == result => {}
                    _ => {
                        return Err(checkpoint(
                            "Hook primitive result lacks its original budget receipts",
                        ));
                    }
                }
            }
            frame.result = Some(result);
            save(tx, &key, Some(cp.revision), frame_checkpoint(&frame)?)?;
            Ok(())
        })
        .await
    }

    async fn hook_reconciliation_id(&self, id: String) -> Result<Option<String>, Error> {
        let key = effect_key(&id);
        let guard = self.clone();
        self.store
            .transaction(move |tx| {
                let Some(cp) = load(tx, &key)? else {
                    return Ok(None);
                };
                let frame = decode(&cp)?;
                check_hook_root(
                    tx,
                    &guard.lease,
                    &frame.intent.root,
                    &frame.intent.root_composition,
                    guard.store.clock.now_ms(),
                )?;
                Ok(frame.reconciliation)
            })
            .await
    }
}

#[cfg(test)]
mod tests;
