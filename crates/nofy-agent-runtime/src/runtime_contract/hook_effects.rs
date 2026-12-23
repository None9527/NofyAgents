//! Fenced primitive Hook effects. Admission, replay and budget receipts remain
//! one native authority operation; the portable caller never receives SQL.
use crate::{
    Error,
    governance::BudgetScope,
    hooks::{EventDeclaration, HookEvent},
    lease::Lease,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Serialize, Deserialize)]
pub struct HookEffectSource {
    pub key: String,
    pub composition: String,
    pub graph: bool,
    pub fingerprint: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HookEffectIntent {
    pub id: String,
    pub root: String,
    pub root_composition: String,
    pub event_id: String,
    pub event_digest: String,
    pub bus: String,
    pub hook: String,
    pub journal_key: String,
    pub declaration: EventDeclaration,
    pub source: HookEffectSource,
    pub tool: String,
    pub operation: String,
    pub fingerprint: String,
    pub scopes: Vec<BudgetScope>,
    pub authority: String,
}

#[derive(Clone, Debug)]
pub struct HookEffectLocation {
    pub key: String,
    pub composition: String,
    pub graph: bool,
}

pub enum HookEffectReplay {
    Result(Value),
    Empty,
    Pause(Value),
}

/// The state must be issued by the same authority as the checkpoint, inbox
/// and BudgetStore. All mutations validate the live lease, original journal,
/// source checkpoint and exact intent identity in the native transaction.
#[async_trait::async_trait]
pub trait FencedHookEffects: Send + Sync {
    fn lease(&self) -> &Lease;
    async fn resolve_hook_source(
        &self,
        root: String,
        root_composition: String,
        event: HookEvent,
        location: Option<HookEffectLocation>,
    ) -> Result<HookEffectSource, Error>;
    async fn replay_hook_effect(&self, intent: HookEffectIntent)
    -> Result<HookEffectReplay, Error>;
    async fn begin_hook_effect(&self, intent: HookEffectIntent) -> Result<(), Error>;
    async fn complete_hook_effect(
        &self,
        intent: HookEffectIntent,
        result: Value,
    ) -> Result<(), Error>;
    async fn hook_reconciliation_id(&self, effect_id: String) -> Result<Option<String>, Error>;
}
pub(crate) fn effect_id(event: &str, hook: &str, journal: &str) -> String {
    crate::identity::key_hash_hex("hook-effect", &[event, hook, journal])
}
