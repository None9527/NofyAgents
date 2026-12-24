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

#[cfg(feature = "sqlite")]
pub(crate) struct ExecutionPlan {
    pub agent: Agent,
    pub snapshot: RunSnapshot,
}
#[cfg(feature = "sqlite")]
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
