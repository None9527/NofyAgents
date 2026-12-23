//! Optional candidate-only proof of a direct, data-bearing workflow handoff.
//! This is an Eval contract, not a new workflow executor or Agent loop.
//! Evidence derives from frozen graph, committed node inputs/outputs, durable
//! child lineage and distinct model receipts; no prompt/output text is archived
//! in this compact projection.
use crate::{EvalError, Result, spec::bounded_identifier};
use nofy_agent_runtime::{
    compile::AgentDefinition,
    events::{EventEnvelope, RunEvent},
    history::{ChildRunRecord, ExecutionRecord},
    program::ProgramSnapshot,
    registry::ModuleRef,
    workflow::spec::{NodeKind, NodeSpec, ValueBinding},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// Independent evaluator requirement for an upstream Agent, an immutable
/// Prompt adapter combining original input and upstream output, then a
/// downstream Agent. All IDs identify modules in the independently admitted
/// effective release; the case provider still owns content pin validation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowHandoffRequirement {
    pub model: String,
    pub shared_bindings: BTreeSet<String>,
    pub adapter: String,
    pub upstream_tool_packs: BTreeSet<String>,
    pub downstream_tool_packs: BTreeSet<String>,
    pub upstream_required_policies: BTreeSet<String>,
    pub task_field: String,
    pub handoff_field: String,
}

impl WorkflowHandoffRequirement {
    pub fn validate(&self) -> Result<()> {
        for value in [
            &self.model,
            &self.adapter,
            &self.task_field,
            &self.handoff_field,
        ] {
            bounded_identifier(value, "workflow handoff identifier")?;
        }
        if self.task_field == self.handoff_field {
            return Err(EvalError::Invalid(
                "workflow handoff fields must be distinct".into(),
            ));
        }
        for set in [
            &self.shared_bindings,
            &self.upstream_tool_packs,
            &self.downstream_tool_packs,
            &self.upstream_required_policies,
        ] {
            if set.len() > 64 {
                return Err(EvalError::Invalid(
                    "workflow handoff role exceeds module limit".into(),
                ));
            }
            for id in set {
                bounded_identifier(id, "workflow handoff module")?;
            }
        }
        Ok(())
    }

    pub(crate) fn matches(
        &self,
        proof: &WorkflowHandoffEvidence,
        run: &str,
        digest: Option<&str>,
    ) -> bool {
        proof.root_run_id == run
            && digest == Some(proof.root_evidence_digest.as_str())
            && proof.adapter.id == self.adapter
            && proof.task_field == self.task_field
            && proof.handoff_field == self.handoff_field
            && proof.upstream.run_id != proof.downstream.run_id
            && proof.upstream.model == self.model
            && proof.downstream.model == self.model
            && proof.upstream.bindings == self.shared_bindings
            && proof.downstream.bindings == self.shared_bindings
            && proof.upstream.tool_packs == self.upstream_tool_packs
            && proof.downstream.tool_packs == self.downstream_tool_packs
            && self
                .upstream_required_policies
                .is_subset(&proof.upstream.policies)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowAgentEvidence {
    pub agent: ModuleRef,
    pub node: String,
    pub wrapper_run_id: String,
    pub control_run_id: String,
    pub run_id: String,
    pub model: String,
    pub bindings: BTreeSet<String>,
    pub tool_packs: BTreeSet<String>,
    pub policies: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowHandoffEvidence {
    pub root_run_id: String,
    pub root_evidence_digest: String,
    pub workflow: ModuleRef,
    pub upstream: WorkflowAgentEvidence,
    pub adapter: ModuleRef,
    pub adapter_node: String,
    pub adapter_run_id: String,
    pub downstream: WorkflowAgentEvidence,
    pub task_field: String,
    pub handoff_field: String,
    /// Start/end cursors for upstream, adapter, downstream in that order.
    pub node_cursors: [u64; 6],
}

pub(crate) fn eligible_snapshot(execution: &ExecutionRecord) -> bool {
    matches!(&execution.snapshot.program, ProgramSnapshot::Workflow { snapshot, .. }
        if snapshot.document.agents.len() == 2 && snapshot.document.workflows.len() == 1
        && snapshot.document.workflows.first().is_some_and(|w| w.nodes.len() == 3))
}

fn single<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let one = items.next()?;
    items.next().is_none().then_some(one)
}

fn ids(refs: &[ModuleRef]) -> Option<BTreeSet<String>> {
    let ids = refs.iter().map(|m| m.id.clone()).collect::<BTreeSet<_>>();
    (ids.len() == refs.len()).then_some(ids)
}

fn direct<'a>(
    children: &'a [ChildRunRecord],
    root: &str,
    kind: &str,
    node: &str,
) -> Option<&'a ChildRunRecord> {
    single(children.iter().filter(|row| {
        row.root_run_id == root
            && row.parent_run_id == root
            && row.kind.as_deref() == Some(kind)
            && row.node_id.as_deref() == Some(node)
            && row.status == "completed"
    }))
}

fn role(
    root: &str,
    workflow: &ModuleRef,
    node: &NodeSpec,
    reference: &ModuleRef,
    definition: &AgentDefinition,
    children: &[ChildRunRecord],
    completed: &BTreeSet<String>,
) -> Option<WorkflowAgentEvidence> {
    if !definition.tool_sources.is_empty() || definition.recipe.is_some() {
        return None;
    }
    let wrapper = direct(children, root, "tool_program", &node.id)?;
    let control = direct(children, root, "workflow_agent", &node.id)?;
    if control.workflow_ref.as_ref()? != workflow
        || control.run_id
            != format!(
                "workflow-control:{}",
                wrapper.run_id.strip_prefix("workflow-node:")?
            )
    {
        return None;
    }
    let leaf = single(children.iter().filter(|row| {
        row.root_run_id == root
            && row.parent_run_id == wrapper.run_id
            && row.kind.as_deref() == Some("agent")
            && row.status == "completed"
            && row.agent_name == definition.name
            && row.node_id.as_deref() == Some(&format!("node:{}:0", node.id))
            && completed.contains(&row.run_id)
    }))?;
    Some(WorkflowAgentEvidence {
        agent: reference.clone(),
        node: node.id.clone(),
        wrapper_run_id: wrapper.run_id.clone(),
        control_run_id: control.run_id.clone(),
        run_id: leaf.run_id.clone(),
        model: definition.model.id.clone(),
        bindings: ids(&definition.bindings)?,
        tool_packs: ids(&definition.tool_packs)?,
        policies: ids(&definition.policies)?,
    })
}

fn fact<'a>(
    event: &'a EventEnvelope,
    execution: &ExecutionRecord,
    workflow: &ModuleRef,
    name: &str,
    node: &str,
    field: &str,
) -> Option<&'a Value> {
    if event.scope.root_run_id != execution.run_id
        || event.scope.run_id != execution.run_id
        || event.scope.thread_id != execution.thread_id
    {
        return None;
    }
    let RunEvent::Workflow {
        reference,
        name: actual,
        node_id,
        payload,
        ..
    } = &event.event
    else {
        return None;
    };
    if reference != workflow
        || actual != name
        || node_id.as_deref() != Some(node)
        || payload.get("node")?.as_str()? != node
        || payload.get("attempt")?.as_u64()? != 0
    {
        return None;
    }
    payload.get(field)
}

pub(crate) fn recognize(
    execution: &ExecutionRecord,
    children: &[ChildRunRecord],
    facts: &[EventEnvelope],
    completed: &BTreeSet<String>,
    root_digest: &str,
) -> Option<WorkflowHandoffEvidence> {
    if execution.status != "completed" || completed.len() != 2 || !eligible_snapshot(execution) {
        return None;
    }
    let ProgramSnapshot::Workflow { snapshot, input } = &execution.snapshot.program else {
        return None;
    };
    let workflow = snapshot.document.workflows.first()?;
    if workflow.reference != snapshot.document.entry || !input.is_string() {
        return None;
    }
    let adapter = single(
        workflow
            .nodes
            .iter()
            .filter(|n| matches!(&n.action, NodeKind::Prompt { .. })),
    )?;
    let NodeKind::Prompt { prompt } = &adapter.action else {
        return None;
    };
    let upstream = single(
        workflow
            .nodes
            .iter()
            .filter(|n| adapter.needs == [n.id.clone()]),
    )?;
    let downstream = single(
        workflow
            .nodes
            .iter()
            .filter(|n| n.needs == [adapter.id.clone()]),
    )?;
    let NodeKind::Agent {
        agent: upstream_ref,
    } = &upstream.action
    else {
        return None;
    };
    let NodeKind::Agent {
        agent: downstream_ref,
    } = &downstream.action
    else {
        return None;
    };
    if upstream_ref == downstream_ref
        || !upstream.needs.is_empty()
        || !matches!(&upstream.input, ValueBinding::Input{pointer} if pointer.is_empty())
        || !matches!(&downstream.input, ValueBinding::Node{node,pointer} if node==&adapter.id && pointer.is_empty())
    {
        return None;
    }
    let ValueBinding::Object { fields } = &adapter.input else {
        return None;
    };
    if fields.len() != 2 {
        return None;
    }
    let (task_field, _) = single(
        fields
            .iter()
            .filter(|(_, v)| matches!(v,ValueBinding::Input{pointer} if pointer.is_empty())),
    )?;
    let (handoff_field, _) = single(fields.iter().filter(|(_,v)| matches!(v,ValueBinding::Node{node,pointer} if node==&upstream.id && pointer=="/output")))?;
    let [a, b, c, d, e, f] = facts else {
        return None;
    };
    let node_cursors = [a.cursor, b.cursor, c.cursor, d.cursor, e.cursor, f.cursor];
    if !node_cursors.windows(2).all(|w| matches!(w,[x,y] if x<y)) {
        return None;
    }
    let w = &workflow.reference;
    if fact(a, execution, w, "node_start", &upstream.id, "input")? != input {
        return None;
    }
    let upstream_output =
        fact(b, execution, w, "node_end", &upstream.id, "output")?.get("output")?;
    let adapter_input = fact(c, execution, w, "node_start", &adapter.id, "input")?.as_object()?;
    if adapter_input.len() != 2
        || adapter_input.get(task_field)? != input
        || adapter_input.get(handoff_field)? != upstream_output
        || !upstream_output.is_string()
    {
        return None;
    }
    let rendered = fact(d, execution, w, "node_end", &adapter.id, "output")?;
    if !rendered.is_string()
        || fact(e, execution, w, "node_start", &downstream.id, "input")? != rendered
    {
        return None;
    }
    fact(f, execution, w, "node_end", &downstream.id, "output")?;
    let upstream_definition = single(
        snapshot
            .document
            .agents
            .iter()
            .filter(|a| &a.reference == upstream_ref),
    )?;
    let downstream_definition = single(
        snapshot
            .document
            .agents
            .iter()
            .filter(|a| &a.reference == downstream_ref),
    )?;
    let adapter_control = direct(children, &execution.run_id, "workflow_prompt", &adapter.id)?;
    if adapter_control.workflow_ref.as_ref()? != w {
        return None;
    }
    Some(WorkflowHandoffEvidence {
        root_run_id: execution.run_id.clone(),
        root_evidence_digest: root_digest.into(),
        workflow: w.clone(),
        upstream: role(
            &execution.run_id,
            w,
            upstream,
            upstream_ref,
            &upstream_definition.definition,
            children,
            completed,
        )?,
        adapter: prompt.clone(),
        adapter_node: adapter.id.clone(),
        adapter_run_id: adapter_control.run_id.clone(),
        downstream: role(
            &execution.run_id,
            w,
            downstream,
            downstream_ref,
            &downstream_definition.definition,
            children,
            completed,
        )?,
        task_field: task_field.clone(),
        handoff_field: handoff_field.clone(),
        node_cursors,
    })
}
