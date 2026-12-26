//! Opt-in, task-local execution evidence. The existing checkpoint CAS is the
//! authority; this index does not create a second effect journal.
use crate::{
    Error, Message, RunContext, RunState, context::ContextBinding, events::EventScope, registry::*,
    system,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone)]
struct RecordTaskEvidence;

pub fn enabled(context: &RunContext) -> bool {
    context.capabilities.get::<RecordTaskEvidence>().is_some()
}

pub struct TaskEvidenceBinding;
impl ContextBinding for TaskEvidenceBinding {
    fn bind(&self, context: &mut RunContext) -> Result<(), Error> {
        context.capabilities.insert(RecordTaskEvidence);
        Ok(())
    }
}

pub struct TaskEvidenceBindingFactory;
impl ModuleFactory for TaskEvidenceBindingFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "binding.task_evidence".into(),
            revision: "1".into(),
            kind: ModuleKind::Binding,
            config_schema: json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            required_capabilities: Default::default(),
            dependencies: Default::default(),
        }
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        if !config.as_object().is_some_and(|v| v.is_empty()) {
            return Err(Error::Composition(
                "task evidence binding requires empty config".into(),
            ));
        }
        Ok(ModuleInstance::Binding(Arc::new(TaskEvidenceBinding)))
    }
}

#[derive(Clone, Copy)]
pub struct TaskEvidenceAvailability(pub bool);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceDisposition {
    Completed,
    TerminalError,
}

/// Compact metadata only, written in the same checkpoint CAS as the result.
/// Only this engine-created index can supply evidence to a lesson proposal.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommittedToolEvidence {
    pub id: String,
    pub tool_name: String,
    pub call_id: String,
    pub disposition: EvidenceDisposition,
    pub checkpoint_revision: u64,
    pub message_index: usize,
    pub source_digest: String,
    pub visible_digest: String,
    root_run_id: String,
    run_id: String,
    thread_id: String,
    agent: String,
    composition: String,
    operation_id: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct EvidenceDescriptor {
    pub id: String,
    pub tool_name: String,
    pub call_id: String,
    pub disposition: EvidenceDisposition,
    pub checkpoint_revision: u64,
    pub visible_digest: String,
}

fn integrity(reason: &str) -> Error {
    Error::Checkpoint(format!("task evidence: {reason}"))
}

fn visible(message: &Message) -> Option<Message> {
    let Message::Tool {
        content, is_error, ..
    } = message
    else {
        return None;
    };
    // Successful native typed results must explicitly advertise textual
    // model_output. Never fall back to an unadvertised typed business value.
    if !is_error && content.get("tool_id").is_some() {
        let blocks = content.get("model_output")?.as_array()?;
        if blocks.is_empty()
            || blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) != Some("text"))
        {
            return None;
        }
    }
    crate::context_policy::visible_epoch_tool(message)
}

impl CommittedToolEvidence {
    fn identity(&self) -> Result<String, Error> {
        system::content_digest(&(
            "nofy.task-tool-evidence/v1",
            &self.root_run_id,
            &self.run_id,
            &self.thread_id,
            &self.agent,
            &self.composition,
            &self.operation_id,
            &self.tool_name,
            &self.call_id,
            self.message_index,
            &self.source_digest,
            &self.visible_digest,
            self.checkpoint_revision,
            &self.disposition,
        ))
    }
    pub(crate) fn record(
        state: &mut RunState,
        scope: &EventScope,
        composition: &str,
        operation_id: &str,
        call: &crate::ToolCall,
        revision: u64,
    ) -> Result<(), Error> {
        let Some(message_index) = state.messages.len().checked_sub(1) else {
            return Err(integrity("result missing"));
        };
        let source = state
            .messages
            .get(message_index)
            .ok_or_else(|| integrity("result missing"))?;
        let Message::Tool {
            call_id, is_error, ..
        } = source
        else {
            return Err(integrity("result is not a tool message"));
        };
        if call_id != &call.id || revision == 0 || operation_id.is_empty() {
            return Err(integrity("invalid committed result identity"));
        }
        let Some(view) = visible(source) else {
            return Ok(());
        };
        let mut entry = Self {
            id: String::new(),
            tool_name: call.name.clone(),
            call_id: call.id.clone(),
            disposition: if *is_error {
                EvidenceDisposition::TerminalError
            } else {
                EvidenceDisposition::Completed
            },
            checkpoint_revision: revision,
            message_index,
            source_digest: system::content_digest(source)?,
            visible_digest: system::content_digest(&view)?,
            root_run_id: scope.root_run_id.clone(),
            run_id: scope.run_id.clone(),
            thread_id: scope.thread_id.clone(),
            agent: scope.agent.clone(),
            composition: composition.into(),
            operation_id: operation_id.into(),
        };
        entry.id = entry.identity()?;
        if state
            .committed_tool_evidence
            .iter()
            .any(|r| r.operation_id == entry.operation_id && r.run_id == entry.run_id)
        {
            return Err(integrity("duplicate result operation"));
        }
        state.committed_tool_evidence.push(entry);
        Ok(())
    }
    fn in_scope(&self, scope: &EventScope, composition: &str, revision: u64) -> bool {
        self.root_run_id == scope.root_run_id
            && self.run_id == scope.run_id
            && self.thread_id == scope.thread_id
            && self.agent == scope.agent
            && self.composition == composition
            && self.checkpoint_revision != 0
            && self.checkpoint_revision <= revision
    }
    fn descriptor(&self) -> EvidenceDescriptor {
        EvidenceDescriptor {
            id: self.id.clone(),
            tool_name: self.tool_name.clone(),
            call_id: self.call_id.clone(),
            disposition: self.disposition.clone(),
            checkpoint_revision: self.checkpoint_revision,
            visible_digest: self.visible_digest.clone(),
        }
    }
}

pub(crate) fn available(
    state: &RunState,
    scope: &EventScope,
    composition: &str,
    revision: u64,
) -> bool {
    state
        .committed_tool_evidence
        .iter()
        .any(|r| r.in_scope(scope, composition, revision))
}

/// Actual task identity for a userland evidence consumer. No model-supplied
/// scope enters this value. It is stable through same-task checkpoint reopen.
#[derive(Clone, Debug, Serialize)]
pub struct EvidenceScope {
    pub root_run_id: String,
    pub run_id: String,
    pub thread_id: String,
    pub agent: String,
    pub composition: String,
}

/// Read-only, private-constructor capability installed at an admitted tool
/// boundary after durable checkpoint commit. No foreign task/session access.
#[derive(Clone)]
pub struct TaskEvidenceView {
    state: Arc<RunState>,
    scope: EventScope,
    composition: String,
    revision: u64,
}
impl TaskEvidenceView {
    pub(crate) fn new(
        state: Arc<RunState>,
        scope: EventScope,
        composition: String,
        revision: u64,
    ) -> Self {
        Self {
            state,
            scope,
            composition,
            revision,
        }
    }
    pub fn scope(&self) -> EvidenceScope {
        EvidenceScope {
            root_run_id: self.scope.root_run_id.clone(),
            run_id: self.scope.run_id.clone(),
            thread_id: self.scope.thread_id.clone(),
            agent: self.scope.agent.clone(),
            composition: self.composition.clone(),
        }
    }
    pub fn descriptors(&self) -> Vec<EvidenceDescriptor> {
        self.state
            .committed_tool_evidence
            .iter()
            .filter(|r| r.in_scope(&self.scope, &self.composition, self.revision))
            .map(|r| r.descriptor())
            .collect()
    }
    pub fn read(&self, id: &str) -> Result<Option<(EvidenceDescriptor, Message)>, Error> {
        let Some(r) = self
            .state
            .committed_tool_evidence
            .iter()
            .find(|r| r.id == id && r.in_scope(&self.scope, &self.composition, self.revision))
        else {
            return Ok(None);
        };
        if r.id != r.identity()? {
            return Err(integrity("record identity changed"));
        }
        let source = self
            .state
            .messages
            .get(r.message_index)
            .ok_or_else(|| integrity("source range absent"))?;
        if system::content_digest(source)? != r.source_digest {
            return Err(integrity("source digest changed"));
        }
        let Message::Tool {
            call_id, is_error, ..
        } = source
        else {
            return Err(integrity("source is not a tool result"));
        };
        if call_id != &r.call_id
            || *is_error != (r.disposition == EvidenceDisposition::TerminalError)
        {
            return Err(integrity("source disposition changed"));
        }
        let view = visible(source).ok_or_else(|| integrity("source visibility changed"))?;
        if system::content_digest(&view)? != r.visible_digest {
            return Err(integrity("visible digest changed"));
        }
        Ok(Some((r.descriptor(), view)))
    }
}

/// Scoped read-only context input. Unlike the tool-bound view, this cannot
/// authorize a lesson write. Only the just-completed exchange is eligible;
/// earlier unrelated user turns or previously consumed receipts do not
/// repeatedly reactivate experience.
#[derive(Clone)]
pub struct ContextTaskEvidence(TaskEvidenceView);
impl ContextTaskEvidence {
    pub(crate) fn new(view: TaskEvidenceView) -> Self {
        Self(view)
    }

    pub fn latest(&self) -> Result<Vec<(EvidenceDescriptor, Message)>, Error> {
        let state = &self.0.state;
        let start = state
            .messages
            .iter()
            .rposition(|m| !matches!(m, Message::Tool { .. }))
            .map_or(0, |i| i.saturating_add(1));
        let mut entries = Vec::new();
        for r in state
            .committed_tool_evidence
            .iter()
            .rev()
            .filter(|r| {
                r.message_index >= start
                    && r.disposition == EvidenceDisposition::Completed
                    && r.in_scope(&self.0.scope, &self.0.composition, self.0.revision)
            })
            .take(4)
        {
            if let Some((descriptor, message)) = self.0.read(&r.id)? {
                entries.push((descriptor, message));
            }
        }
        entries.reverse();
        Ok(entries)
    }
}
