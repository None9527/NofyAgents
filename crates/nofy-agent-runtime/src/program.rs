//! Frozen executable roots. Each variant binds an actual existing runtime;
//! model-free programs never acquire a synthetic model or Agent definition.
use crate::{Agent, Error, ToolCall, compile::*, registry::ModuleRegistry, tool_program::*};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProgramSnapshot {
    Event {
        snapshot: crate::event_program::EventCompilationSnapshot,
    },
    Agent {
        snapshot: CompilationSnapshot,
    },
    Tool {
        snapshot: ToolCompilationSnapshot,
        call: ToolCall,
    },
    #[cfg(feature = "workflow")]
    Workflow {
        snapshot: crate::workflow::compile::WorkflowCompilationSnapshot,
        input: serde_json::Value,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSnapshot {
    pub version: u32,
    pub program: ProgramSnapshot,
}
impl ExecutionSnapshot {
    pub fn restore(&self, registry: &ModuleRegistry) -> Result<CompiledProgram, Error> {
        if self.version != 2
            || serde_json::to_vec(self).map_or(true, |v| v.len() > 16 * 1024 * 1024)
        {
            return Err(Error::Composition(
                "execution snapshot requires version 2 and at most 16 MiB".into(),
            ));
        }
        match &self.program {
            ProgramSnapshot::Event { snapshot } => {
                CompiledProgram::for_event(&snapshot.restore(registry)?)
            }
            ProgramSnapshot::Agent { snapshot } => {
                CompiledProgram::for_agent(&snapshot.restore(registry)?)
            }
            ProgramSnapshot::Tool { snapshot, call } => {
                CompiledProgram::for_tool(&snapshot.restore(registry)?, call.clone())
            }
            #[cfg(feature = "workflow")]
            ProgramSnapshot::Workflow { snapshot, input } => {
                CompiledProgram::for_workflow(&snapshot.restore(registry)?, input.clone())
            }
        }
    }
    pub fn name(&self) -> &str {
        match &self.program {
            ProgramSnapshot::Event { snapshot } => &snapshot.definition.host.name,
            ProgramSnapshot::Agent { snapshot } => &snapshot.agent.name,
            ProgramSnapshot::Tool { snapshot, .. } => &snapshot.definition.name,
            #[cfg(feature = "workflow")]
            ProgramSnapshot::Workflow { snapshot, .. } => &snapshot.document.host.name,
        }
    }
    pub fn is_agent(&self) -> bool {
        matches!(self.program, ProgramSnapshot::Agent { .. })
    }
    /// A new release may alter prompts, models, tools or other implementation
    /// details without granting a continued task a fresh resource authority.
    /// Require each original governance definition and its full resolved
    /// dependency closure to survive unchanged. This is a conservative native
    /// admission check, not a claim that different declarations are equivalent.
    /// Extra authority floors are allowed; an independent user task is exempt.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn verify_continuation_governance(&self, origin: &Self) -> Result<(), Error> {
        use crate::registry::ModuleRef;
        use std::collections::{BTreeMap, BTreeSet};
        let (
            ProgramSnapshot::Agent { snapshot: next },
            ProgramSnapshot::Agent { snapshot: previous },
        ) = (&self.program, &origin.program)
        else {
            return Err(Error::Composition(
                "task continuation requires Agent snapshots".into(),
            ));
        };
        let mut required: Vec<ModuleRef> = previous
            .required_governance
            .iter()
            .chain(&previous.agent.governance)
            .cloned()
            .collect();
        let next_governance: BTreeSet<_> = next
            .required_governance
            .iter()
            .chain(&next.agent.governance)
            .cloned()
            .collect();
        let changed = || {
            Error::Composition(
            "task_governance_changed: continued task must retain its original resource authorities; use the original release or start a separate user task".into()
        )
        };
        if required.iter().any(|r| !next_governance.contains(r)) {
            return Err(changed());
        }
        let old_modules: BTreeMap<_, _> = previous
            .modules
            .iter()
            .map(|m| (&m.definition.reference, m))
            .collect();
        let new_modules: BTreeMap<_, _> = next
            .modules
            .iter()
            .map(|m| (&m.definition.reference, m))
            .collect();
        let mut visited = BTreeSet::new();
        while let Some(reference) = required.pop() {
            if !visited.insert(reference.clone()) {
                continue;
            }
            let old = old_modules.get(&reference).ok_or_else(changed)?;
            let new = new_modules.get(&reference).ok_or_else(changed)?;
            if crate::system::content_digest(old)? != crate::system::content_digest(new)? {
                return Err(changed());
            }
            required.extend(old.definition.dependencies.values().cloned());
        }
        Ok(())
    }

    pub(crate) fn background_governance(
        &self,
    ) -> Result<std::collections::BTreeSet<crate::registry::ModuleRef>, Error> {
        let (required, local) = match &self.program {
            ProgramSnapshot::Agent { snapshot } => {
                (&snapshot.required_governance, &snapshot.agent.governance)
            }
            #[cfg(feature = "workflow")]
            ProgramSnapshot::Workflow { snapshot, .. } => (
                &snapshot.required_governance,
                &snapshot.document.host.governance,
            ),
            _ => {
                return Err(Error::Composition(
                    "background governance requires an Agent or Workflow origin".into(),
                ));
            }
        };
        Ok(required.iter().chain(local).cloned().collect())
    }
    pub(crate) fn verify_background_governance(&self, origin: &Self) -> Result<(), Error> {
        if !origin
            .background_governance()?
            .is_subset(&self.background_governance()?)
        {
            return Err(Error::Composition(
                "background execution lost an origin governance floor".into(),
            ));
        }
        Ok(())
    }
}
/// Native budget evidence derived from the actually assembled program,
/// not from a self-declared capability or the candidate's raw JSON. This
/// projection does not alter immutable Release or compilation snapshot bytes.
#[derive(Clone, Debug, Serialize)]
pub struct NativeBudgetFloorEvidence {
    pub(crate) contract_version: u32,
    pub(crate) reference: crate::registry::ModuleRef,
    pub(crate) implementation_digest: String,
    pub(crate) profile_identity: String,
    pub(crate) authority_digest: String,
    pub(crate) effective_limits: crate::governance::BudgetLimits,
}

#[derive(Clone)]
pub struct CompiledProgram {
    pub snapshot: ExecutionSnapshot,
    pub agent: Agent,
}
impl CompiledProgram {
    fn new(agent: Agent, program: ProgramSnapshot) -> Result<Self, Error> {
        let snapshot = ExecutionSnapshot {
            version: 2,
            program,
        };
        if serde_json::to_vec(&snapshot).map_or(true, |v| v.len() > 16 * 1024 * 1024) {
            return Err(Error::Composition(
                "execution snapshot exceeds 16 MiB".into(),
            ));
        }
        Ok(Self { agent, snapshot })
    }
    pub fn for_event(compiled: &crate::event_program::CompiledEventProgram) -> Result<Self, Error> {
        Self::new(
            compiled.agent.clone(),
            ProgramSnapshot::Event {
                snapshot: compiled.snapshot.clone(),
            },
        )
    }
    pub fn for_agent(compiled: &CompiledAgent) -> Result<Self, Error> {
        Self::new(
            compiled.agent.clone(),
            ProgramSnapshot::Agent {
                snapshot: compiled.snapshot.clone(),
            },
        )
    }
    pub fn for_tool(compiled: &CompiledToolRuntime, call: ToolCall) -> Result<Self, Error> {
        crate::tool_program::validate_call(&call)?;
        Self::new(
            compiled.runtime.program(call.clone())?,
            ProgramSnapshot::Tool {
                snapshot: compiled.snapshot.clone(),
                call,
            },
        )
    }
    #[cfg(feature = "workflow")]
    pub fn for_workflow(
        compiled: &crate::workflow::compile::CompiledWorkflow,
        input: serde_json::Value,
    ) -> Result<Self, Error> {
        let call = ToolCall {
            id: "workflow-root".into(),
            name: "workflow_execute".into(),
            arguments: serde_json::json!({"input":input}),
        };
        crate::tool_program::validate_call(&call)?;
        Self::new(
            compiled.host.program(call)?,
            ProgramSnapshot::Workflow {
                snapshot: compiled.snapshot.clone(),
                input,
            },
        )
    }
    /// Verify the effective required native floor on the independently
    /// installed authority. A compatible contract is no grant to change the
    /// original task's installed ledger or admit a new physical operation.
    pub fn prove_required_native_budget(
        &self,
        authority: &dyn crate::governance::BudgetStore,
        max_model_calls: u64,
        max_total_tokens: u64,
    ) -> Result<NativeBudgetFloorEvidence, Error> {
        let (modules, required) = match &self.snapshot.program {
            ProgramSnapshot::Agent { snapshot } => {
                (&snapshot.modules, &snapshot.required_governance)
            }
            ProgramSnapshot::Tool { snapshot, .. } => {
                (&snapshot.modules, &snapshot.required_governance)
            }
            ProgramSnapshot::Event { snapshot } => {
                (&snapshot.host.modules, &snapshot.host.required_governance)
            }
            #[cfg(feature = "workflow")]
            ProgramSnapshot::Workflow { snapshot, .. } => {
                (&snapshot.modules, &snapshot.required_governance)
            }
        };
        self.agent.prove_required_budget_floor(
            modules,
            required,
            authority,
            max_model_calls,
            max_total_tokens,
        )
    }
    pub fn composition_identity(&self) -> &str {
        self.agent.composition_identity()
    }
    pub fn checkpoint_key(&self, thread_id: &str) -> String {
        self.agent.checkpoint_key(thread_id)
    }
    pub fn with_checkpointer(mut self, store: std::sync::Arc<dyn crate::Checkpointer>) -> Self {
        self.agent = self.agent.with_checkpointer(store);
        self
    }
    pub async fn invoke(
        &self,
        input: crate::RunInput,
        mut context: crate::RunContext,
    ) -> Result<crate::RunOutcome, Error> {
        if self.snapshot.is_agent() {
            if !input.resume && input.prompt.is_none() && input.content.is_none() {
                return Err(Error::Composition(
                    "Agent program requires initial input".into(),
                ));
            }
        } else if input.prompt.is_some() || input.content.is_some() {
            return Err(Error::Composition(
                "model-free program input is fixed by its snapshot".into(),
            ));
        }
        context.capabilities.insert(ProgramRoot {
            thread_id: context.thread_id.clone(),
            run_id: context.run_id.clone(),
        });
        self.agent.invoke(input, context).await
    }
}

/// Single unified execution snapshot for all supervised roots (`Program` model).
pub type RunSnapshot = ExecutionSnapshot;

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) struct ExecutionPlan {
    pub agent: Agent,
    pub snapshot: RunSnapshot,
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl ExecutionPlan {
    pub fn program(compiled: &CompiledProgram) -> Self {
        Self {
            agent: compiled.agent.clone(),
            snapshot: compiled.snapshot.clone(),
        }
    }
    pub fn runtime_agent(&self) -> &Agent {
        &self.agent
    }
    pub fn effective_snapshot(&self) -> &RunSnapshot {
        &self.snapshot
    }
}
#[derive(Clone)]
pub(crate) struct ProgramRoot {
    pub thread_id: String,
    pub run_id: String,
}
impl ProgramRoot {
    pub fn matches(&self, context: &crate::RunContext) -> bool {
        self.thread_id == context.thread_id && self.run_id == context.run_id
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod native_budget_contract_tests {
    use super::*;
    use crate::{
        Model, ModelRequest, ModelResponse, RunContext, StaticPrompt,
        compile::{AgentDefinition, compile_agent},
        durable::SqliteStore,
        governance::{BudgetLimits, ModelRecoveryWindow, declarative::*},
        registry::{InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry},
    };
    use serde_json::json;
    use std::sync::Arc;

    struct Never;
    #[async_trait::async_trait]
    impl Model for Never {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            Err(Error::Composition("proof must not dispatch model".into()))
        }
    }

    fn fixture(
        store: &SqliteStore,
        window: bool,
        required: bool,
    ) -> (ModuleRegistry, AgentDefinition) {
        let mut registry = ModuleRegistry::default();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "fixture.model",
                "1",
                ModuleInstance::Model(Arc::new(Never)),
            )))
            .unwrap();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "fixture.prompt",
                "1",
                ModuleInstance::Prompt(Arc::new(StaticPrompt("test".into()))),
            )))
            .unwrap();
        let (resource, governor) = if window {
            registry
                .register_factory(Arc::new(
                    WindowBudgetResourceFactory::new(
                        Arc::new(store.clone()),
                        "native-contract-test",
                        BudgetLimits::default(),
                        ModelRecoveryWindow::default(),
                    )
                    .unwrap(),
                ))
                .unwrap();
            registry
                .register_factory(Arc::new(ConnectedWindowBudgetFactory))
                .unwrap();
            ("resource.budget_window", "governance.budget_window")
        } else {
            registry
                .register_factory(Arc::new(
                    BudgetResourceFactory::new(
                        Arc::new(store.clone()),
                        "native-contract-test",
                        BudgetLimits::default(),
                        5,
                    )
                    .unwrap(),
                ))
                .unwrap();
            registry
                .register_factory(Arc::new(ConnectedBudgetFactory))
                .unwrap();
            ("resource.budget", "governance.budget")
        };
        let r = |id| ModuleRef::new(id, "1");
        for (id, factory) in [
            ("model", "fixture.model"),
            ("prompt", "fixture.prompt"),
            ("ledger", resource),
        ] {
            registry
                .define(ModuleDefinition {
                    reference: r(id),
                    factory: factory.into(),
                    config: json!({}),
                    dependencies: Default::default(),
                })
                .unwrap();
        }
        registry
            .define(ModuleDefinition {
                reference: r("quota"),
                factory: governor.into(),
                config: json!({"limits":{"max_model_calls":4,"max_total_tokens":20000}}),
                dependencies: std::collections::BTreeMap::from([("budget".into(), r("ledger"))]),
            })
            .unwrap();
        if required {
            registry.require_governance(r("quota"));
        }
        let definition = serde_json::from_value(json!({
            "name":"native-floor-proof",
            "model":r("model"), "prompt":r("prompt"), "governance":[r("quota")]
        }))
        .unwrap();
        (registry, definition)
    }

    #[test]
    fn both_native_families_prove_effective_required_floor_without_changing_frozen_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&temp.path().join("runtime.sqlite")).unwrap();
        let foreign = SqliteStore::open(&temp.path().join("foreign.sqlite")).unwrap();
        for window in [false, true] {
            let (registry, definition) = fixture(&store, window, true);
            let compiled = compile_agent(definition, &registry).unwrap();
            let program = CompiledProgram::for_agent(&compiled).unwrap();
            let snapshot = serde_json::to_vec(&program.snapshot).unwrap();
            let proof = program
                .prove_required_native_budget(&store, 4, 20000)
                .unwrap();
            assert_eq!(proof.contract_version, 1);
            assert_eq!(proof.reference, ModuleRef::new("quota", "1"));
            assert_eq!(proof.effective_limits.max_model_calls, Some(4));
            assert_eq!(proof.effective_limits.max_total_tokens, Some(20000));
            assert!(
                program
                    .prove_required_native_budget(&store, 3, 20000)
                    .is_err()
            );
            assert!(
                program
                    .prove_required_native_budget(&store, 4, 19999)
                    .is_err()
            );
            assert!(
                program
                    .prove_required_native_budget(&foreign, 4, 20000)
                    .is_err()
            );
            // No new serialized fields or identity mutation caused by proof.
            assert_eq!(serde_json::to_vec(&program.snapshot).unwrap(), snapshot);
            let restored = compiled.snapshot.restore(&registry).unwrap();
            let restored = CompiledProgram::for_agent(&restored).unwrap();
            assert_eq!(serde_json::to_vec(&restored.snapshot).unwrap(), snapshot);
            assert_eq!(
                serde_json::to_value(
                    restored
                        .prove_required_native_budget(&store, 4, 20000)
                        .unwrap()
                )
                .unwrap(),
                serde_json::to_value(proof).unwrap()
            );

            // A changed public snapshot cannot forge a compiled binding.
            let mut changed = program.clone();
            if let ProgramSnapshot::Agent { snapshot } = &mut changed.snapshot.program {
                snapshot
                    .modules
                    .iter_mut()
                    .find(|module| module.definition.reference == ModuleRef::new("quota", "1"))
                    .unwrap()
                    .factory
                    .revision
                    .push_str("-forged");
            }
            assert!(
                changed
                    .prove_required_native_budget(&store, 4, 20000)
                    .is_err()
            );
        }
    }

    #[test]
    fn optional_or_falsely_declared_governor_cannot_prove_required_native_floor() {
        let temp = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&temp.path().join("runtime.sqlite")).unwrap();
        let (registry, definition) = fixture(&store, true, false);
        let compiled = compile_agent(definition, &registry).unwrap();
        let mut program = CompiledProgram::for_agent(&compiled).unwrap();
        assert!(
            program
                .prove_required_native_budget(&store, 4, 20000)
                .is_err()
        );
        if let ProgramSnapshot::Agent { snapshot } = &mut program.snapshot.program {
            snapshot
                .required_governance
                .push(ModuleRef::new("quota", "1"));
        }
        assert!(
            program
                .prove_required_native_budget(&store, 4, 20000)
                .is_err()
        );
    }
}
