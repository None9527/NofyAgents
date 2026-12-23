//! Backend-neutral Hook caller; only the fenced adapter may mutate receipts.
use super::*;
use crate::{
    governance::BudgetControl,
    runtime_contract::{
        FencedHookEffects, HookEffectIntent as Intent, HookEffectLocation, HookEffectReplay,
        effect_id,
    },
};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct NativeControl {
    pub guard: Arc<dyn FencedHookEffects>,
    pub(crate) root: String,
    composition: String,
    pub(crate) storage: String,
}
impl NativeControl {
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    pub(crate) fn new(
        guard: impl FencedHookEffects + 'static,
        root: &str,
        composition: &str,
    ) -> Self {
        Self {
            storage: guard.lease().authority().to_owned(),
            guard: Arc::new(guard),
            root: root.into(),
            composition: composition.into(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Scope {
    control: Arc<NativeControl>,
    event: Arc<HookEvent>,
    bus: String,
    hook: String,
    declaration: EventDeclaration,
    pub(super) journal_key: Option<String>,
    location: Option<HookEffectLocation>,
}

impl Scope {
    pub(super) fn new(
        control: Arc<NativeControl>,
        bus: &HookBus,
        registration: &HookRegistration,
        event: &HookEvent,
        context: &RunContext,
    ) -> Self {
        #[cfg(not(feature = "workflow"))]
        let _ = context;
        Self {
            control,
            event: Arc::new(event.clone()),
            bus: bus.identity.clone(),
            hook: registration.identity.clone(),
            declaration: registration.declaration.clone(),
            journal_key: None,
            #[cfg(feature = "workflow")]
            location: context
                .capabilities
                .get::<crate::controllers::ExecutionCheckpoint>()
                .map(|p| HookEffectLocation {
                    key: p.key.clone(),
                    composition: p.composition.clone(),
                    graph: p.run_id.is_none(),
                }),
            #[cfg(not(feature = "workflow"))]
            location: None,
        }
    }
    pub(super) fn identity(&self) -> String {
        crate::identity::key_hash(
            "hook.effects/v1",
            &[
                &self.control.storage,
                &self.control.root,
                &self.event.id,
                &self.bus,
                &self.hook,
            ],
        )
    }
    async fn intent(
        &self,
        context: &RunContext,
        call: &ToolCall,
        revision: &str,
        dispatch: &dyn ToolDispatch,
    ) -> Result<Intent, Error> {
        if dispatch.is_resumable() {
            return Err(checkpoint(
                "primitive Hook evidence cannot settle an owned controller",
            ));
        }
        let journal_key = self
            .journal_key
            .clone()
            .ok_or_else(|| checkpoint("native Hook requires its original journal"))?;
        let mut scopes = Vec::new();
        if let Some(control) = context.capabilities.get::<BudgetControl>() {
            for entry in &control.entries {
                if entry.store.storage_identity().as_deref() != Some(self.control.storage.as_str())
                {
                    return Err(checkpoint("Hook budget storage changed"));
                }
                scopes.push(entry.spec.scope.clone());
            }
        }
        let source = self
            .control
            .guard
            .resolve_hook_source(
                self.control.root.clone(),
                self.control.composition.clone(),
                self.event.as_ref().clone(),
                self.location.clone(),
            )
            .await?;
        Ok(Intent {
            id: effect_id(&self.event.id, &self.hook, &journal_key),
            root: self.control.root.clone(),
            root_composition: self.control.composition.clone(),
            event_id: self.event.id.clone(),
            event_digest: crate::system::content_digest(self.event.as_ref())?,
            bus: self.bus.clone(),
            hook: self.hook.clone(),
            journal_key,
            declaration: self.declaration.clone(),
            source,
            tool: call.name.clone(),
            operation: call.id.clone(),
            fingerprint: crate::governance::primitive_fingerprint(dispatch, call, revision)?,
            scopes,
            authority: crate::governance::receipt_identity(context)
                .unwrap_or_else(|| self.identity()),
        })
    }
    pub(super) async fn replay(
        &self,
        context: &RunContext,
        call: &ToolCall,
        revision: &str,
        dispatch: &dyn ToolDispatch,
    ) -> Result<Option<Result<TypedToolOutput, ToolError>>, Error> {
        let intent = self.intent(context, call, revision, dispatch).await?;
        let replay = self.control.guard.replay_hook_effect(intent).await?;
        match replay {
            HookEffectReplay::Result(value) => {
                serde_json::from_value(value).map(Some).map_err(checkpoint)
            }
            HookEffectReplay::Empty => Ok(None),
            HookEffectReplay::Pause(reason) => Err(Error::GovernancePaused(reason)),
        }
    }
    pub(super) async fn start(
        &self,
        context: &RunContext,
        call: &ToolCall,
        revision: &str,
        dispatch: &dyn ToolDispatch,
    ) -> Result<(), Error> {
        let intent = self.intent(context, call, revision, dispatch).await?;
        self.control.guard.begin_hook_effect(intent).await
    }
    pub(super) async fn complete(
        &self,
        context: &RunContext,
        call: &ToolCall,
        revision: &str,
        dispatch: &dyn ToolDispatch,
        result: &Result<TypedToolOutput, ToolError>,
    ) -> Result<(), Error> {
        let intent = self.intent(context, call, revision, dispatch).await?;
        let result = serde_json::to_value(result).map_err(checkpoint)?;
        self.control
            .guard
            .complete_hook_effect(intent, result)
            .await
    }
    pub(super) async fn reconciled(&self) -> Result<Option<String>, Error> {
        let Some(journal) = self.journal_key.as_ref() else {
            return Ok(None);
        };
        self.control
            .guard
            .hook_reconciliation_id(effect_id(&self.event.id, &self.hook, journal))
            .await
    }
}
