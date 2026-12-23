//! Host-layer structural authoring policy shared by SDK publication and the
//! independent case provider. Runtime workflow compilation/execution remains
//! the ordinary microkernel path.
use nofy_agent_host::{HostError, Result};
use nofy_agent_runtime::system::{ProgramDefinition, SystemDocument, content_digest};
use nofy_protocol::{ProgramKindDto, StructuralBuildGrant};
use std::collections::BTreeSet;

fn denied(code: &str, message: impl Into<String>) -> HostError {
    nofy_agent_host::extension::structured_error(
        nofy_protocol::ErrorCode::Forbidden,
        message.into(),
        serde_json::json!({"reason":code}),
    )
}

/// Count each immutable nested resource document once, as compile_system
/// normalizes reachable definitions. Runtime repetitions remain budgeted by
/// the ordinary required governance floor.
pub(crate) fn validate_document(
    grant: &StructuralBuildGrant,
    document: &SystemDocument,
) -> Result<()> {
    let mut meter = StructureMeter::new(grant);
    meter.programs(document)?;
    let mut stack = document.modules.clone();
    for p in document.programs.values() {
        if let ProgramDefinition::Workflow { document, .. } = p {
            stack.extend(document.modules.iter().cloned());
        }
    }
    let mut count = 0usize;
    let mut seen = BTreeSet::new();
    while let Some(module) = stack.pop() {
        count += 1;
        if count > 4096 {
            return Err(HostError::Invalid(
                "structure module traversal limit".into(),
            ));
        }
        if module.factory == "tool.kernel_sdk" {
            return Err(denied(
                "build_structure_sdk_denied",
                "structured leaf candidates cannot mount kernel SDK authoring",
            ));
        }
        if module.factory == "resource.workflow" && seen.insert(content_digest(&module)?) {
            let raw = module
                .config
                .get("document")
                .ok_or_else(|| HostError::Invalid("workflow resource missing document".into()))?;
            let doc: nofy_agent_runtime::workflow::compile::WorkflowDocument =
                serde_json::from_value(raw.clone())
                    .map_err(|_| HostError::Invalid("invalid nested workflow document".into()))?;
            meter.workflow(&doc)?;
            stack.extend(doc.modules.iter().cloned());
        }
    }
    Ok(())
}

// Count executable graph shape separately from exact module definition pins.
// Limits are aggregate across root and nested workflow resources, before build.
struct StructureMeter<'a> {
    grant: &'a StructuralBuildGrant,
    nodes: usize,
    agents: usize,
    workflows: usize,
    tool_runtimes: usize,
}
impl<'a> StructureMeter<'a> {
    fn new(grant: &'a StructuralBuildGrant) -> Self {
        Self {
            grant,
            nodes: 0,
            agents: 0,
            workflows: 0,
            tool_runtimes: 0,
        }
    }
    fn programs(&mut self, document: &SystemDocument) -> Result<()> {
        if !document.programs.contains_key(&self.grant.entry_program)
            || document.programs.len() > self.grant.programs.len()
        {
            return Err(denied(
                "build_structure_entry_denied",
                "required entry program missing or too many programs",
            ));
        }
        for (name, program) in &document.programs {
            let kind = match program {
                ProgramDefinition::Agent { .. } => ProgramKindDto::Agent,
                ProgramDefinition::Tool { .. } => ProgramKindDto::Tool,
                ProgramDefinition::Workflow { .. } => ProgramKindDto::Workflow,
                ProgramDefinition::Event { .. } => {
                    return Err(denied(
                        "build_structure_event_denied",
                        "structured candidate cannot add autonomous event program",
                    ));
                }
            };
            if !self
                .grant
                .programs
                .get(name)
                .is_some_and(|kinds| kinds.contains(&kind))
            {
                return Err(denied(
                    "build_structure_program_denied",
                    format!("unauthorized program name or kind: {name}"),
                ));
            }
            if let ProgramDefinition::Workflow { document, .. } = program {
                self.workflow(document)?;
            }
        }
        Ok(())
    }
    fn workflow(
        &mut self,
        document: &nofy_agent_runtime::workflow::compile::WorkflowDocument,
    ) -> Result<()> {
        use nofy_agent_runtime::workflow::spec::NodeKind;
        self.agents = self.agents.saturating_add(document.agents.len());
        self.workflows = self.workflows.saturating_add(document.workflows.len());
        self.tool_runtimes = self
            .tool_runtimes
            .saturating_add(document.tool_runtimes.len());
        for workflow in &document.workflows {
            self.nodes = self.nodes.saturating_add(workflow.nodes.len());
            if workflow.parallelism > self.grant.max_parallelism as usize {
                return Err(denied(
                    "build_structure_parallelism_denied",
                    "workflow parallelism exceeds grant",
                ));
            }
            for node in &workflow.nodes {
                match &node.action {
                    NodeKind::Loop { max_iterations, .. }
                        if *max_iterations > self.grant.max_loop_iterations =>
                    {
                        return Err(denied(
                            "build_structure_loop_denied",
                            "workflow loop exceeds grant",
                        ));
                    }
                    NodeKind::Human { .. } if !self.grant.allow_human_nodes => {
                        return Err(denied(
                            "build_structure_human_denied",
                            "human workflow node is not granted",
                        ));
                    }
                    _ => {}
                }
            }
        }
        if self.nodes > self.grant.max_workflow_nodes as usize
            || self.agents > self.grant.max_workflow_agents as usize
            || self.workflows > self.grant.max_workflows as usize
            || self.tool_runtimes > self.grant.max_tool_runtimes as usize
        {
            return Err(denied(
                "build_structure_limit_denied",
                "aggregate workflow graph exceeds grant",
            ));
        }
        Ok(())
    }
}
