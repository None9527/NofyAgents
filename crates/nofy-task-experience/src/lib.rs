//! Optional task-local experience proposals. Evidence and lessons are
//! ordinary committed tool receipts; no additional store, inference, release
//! activation or long-term user-memory write occurs here.
use nofy_agent_runtime::{
    Error, Message, ToolCatalog, ToolEntry,
    registry::*,
    task_evidence::{EvidenceDescriptor, TaskEvidenceAvailability, TaskEvidenceView},
};
use nofy_tool::{
    protocol::ToolId,
    runtime::{
        ApprovalEffect, ContentBlock, ToolCallContext, ToolDispatch, ToolError, ToolErrorKind,
        ToolStream, TypedToolOutput, terminal_only,
    },
    types::ToolDefinition,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub struct TaskExperienceFactory;
struct Dispatch;
const NAME: &str = "task_experience";
fn limit() -> usize {
    16
}
fn page() -> usize {
    4096
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Evidence {
        #[serde(default)]
        offset: usize,
        #[serde(default = "limit")]
        limit: usize,
    },
    Read {
        evidence_id: String,
        #[serde(default)]
        pointer: String,
        #[serde(default)]
        byte_offset: usize,
        #[serde(default = "page")]
        page_bytes: usize,
    },
    Propose {
        lesson: String,
        applies_when: String,
        evidence_ids: Vec<String>,
        #[serde(default)]
        supersedes: Option<String>,
    },
    Lessons {
        #[serde(default)]
        offset: usize,
        #[serde(default = "limit")]
        limit: usize,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    id: String,
    lesson: String,
    applies_when: String,
    evidence_ids: Vec<String>,
    evidence: Vec<EvidenceDescriptorWire>,
    supersedes: Option<String>,
    authority: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceDescriptorWire {
    id: String,
    visible_digest: String,
    disposition: String,
}
impl From<EvidenceDescriptor> for EvidenceDescriptorWire {
    fn from(v: EvidenceDescriptor) -> Self {
        Self {
            id: v.id,
            visible_digest: v.visible_digest,
            disposition: match v.disposition {
                nofy_agent_runtime::task_evidence::EvidenceDisposition::Completed => "completed",
                nofy_agent_runtime::task_evidence::EvidenceDisposition::TerminalError => {
                    "terminal_error"
                }
            }
            .into(),
        }
    }
}

impl ModuleFactory for TaskExperienceFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "tool.task_experience".into(),
            revision: "1".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            dependencies: Default::default(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(
            &self.descriptor().config_schema,
            config,
        )?;
        let definition = ToolDefinition::function(
            NAME,
            Some(
                "Optional task-local evidence and working lessons. Use evidence to discover committed tool observations; read to inspect one. Propose only a useful conditional lesson grounded in actual evidence when it helps later subgoals; lessons lists current proposals. A proposal is not verified truth, not user memory, and grants no permission. Do not use for routine one-off work.",
            ),
            json!({"type":"object","additionalProperties":false,"required":["action"],"properties":{
                "action":{"type":"string","enum":["evidence","read","propose","lessons"]},
                "offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":64},
                "evidence_id":{"type":"string","minLength":64,"maxLength":64},
                "pointer":{"type":"string","maxLength":512},"byte_offset":{"type":"integer","minimum":0},
                "page_bytes":{"type":"integer","minimum":256,"maximum":16384},
                "lesson":{"type":"string","minLength":1,"maxLength":2048},
                "applies_when":{"type":"string","minLength":1,"maxLength":1024},
                "evidence_ids":{"type":"array","minItems":1,"maxItems":8,"uniqueItems":true,"items":{"type":"string","minLength":64,"maxLength":64}},
                "supersedes":{"type":"string","minLength":64,"maxLength":64}
            }}),
        );
        let mut tools = ToolCatalog::new();
        tools.insert(ToolEntry {
            definition,
            dispatch: Arc::new(Dispatch),
        })?;
        Ok(ModuleInstance::ToolPack(tools))
    }
}

fn invalid(reason: impl Into<String>) -> ToolError {
    ToolError::invalid_arguments(reason)
}
fn read(
    view: &TaskEvidenceView,
    id: &str,
    tool_id: &ToolId,
) -> Result<(EvidenceDescriptor, Message), ToolError> {
    view.read(id)
        .map_err(|error| ToolError::execution(tool_id.clone(), error.to_string()))?
        .ok_or_else(|| invalid("no such committed evidence in the current task"))
}

fn lessons(
    view: &TaskEvidenceView,
    tool_id: &ToolId,
) -> Result<BTreeMap<String, Proposal>, ToolError> {
    let mut proposals = BTreeMap::new();
    for descriptor in view
        .descriptors()
        .into_iter()
        .filter(|r| r.tool_name == NAME)
    {
        let (_, message) = read(view, &descriptor.id, tool_id)?;
        let Message::Tool {
            content,
            is_error: false,
            ..
        } = message
        else {
            continue;
        };
        let Some(text) = content
            .pointer("/model_output/0/text")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let value: Value = serde_json::from_str(text).map_err(|_| {
            ToolError::execution(tool_id.clone(), "invalid task experience receipt")
        })?;
        let Some(proposal) = value.get("proposal") else {
            continue;
        };
        let p: Proposal = serde_json::from_value(proposal.clone()).map_err(|_| {
            ToolError::execution(tool_id.clone(), "invalid task experience proposal")
        })?;
        if p.authority != "model_proposal" {
            return Err(ToolError::execution(
                tool_id.clone(),
                "invalid task experience authority",
            ));
        }
        proposals.insert(p.id.clone(), p);
    }
    Ok(proposals)
}
/// Only this userland reader constructs an exportable proposal proof.
/// Serialization is supported for durable identity, deserialization is not.
#[derive(Clone, Debug, Serialize)]
pub struct BoundExperience {
    proposal: Proposal,
    proposal_receipt: EvidenceDescriptor,
    scope: nofy_agent_runtime::task_evidence::EvidenceScope,
}
impl BoundExperience {
    pub fn proposal_id(&self) -> &str {
        &self.proposal.id
    }
    pub fn lesson(&self) -> &str {
        &self.proposal.lesson
    }
    pub fn applies_when(&self) -> &str {
        &self.proposal.applies_when
    }
    pub fn evidence_ids(&self) -> &[String] {
        &self.proposal.evidence_ids
    }
    pub fn supersedes(&self) -> Option<&str> {
        self.proposal.supersedes.as_deref()
    }
    pub fn scope(&self) -> &nofy_agent_runtime::task_evidence::EvidenceScope {
        &self.scope
    }
}
/// Bind an active proposal to the actual current committed receipts again.
/// Never accept caller-provided content, source IDs or authority.
pub fn bind_experience(
    view: &TaskEvidenceView,
    proposal_id: &str,
) -> Result<Option<BoundExperience>, ToolError> {
    let id = ToolId::new(NAME).map_err(|e| invalid(e.to_string()))?;
    let all = lessons(view, &id)?;
    let Some(proposal) = all.get(proposal_id).cloned() else {
        return Ok(None);
    };
    if all
        .values()
        .any(|p| p.supersedes.as_deref() == Some(proposal_id))
    {
        return Ok(None);
    }
    let expected = nofy_agent_runtime::system::content_digest(&(
        "nofy.task-experience/v1",
        &proposal.lesson,
        &proposal.applies_when,
        &proposal.evidence_ids,
        &proposal.supersedes,
    ))
    .map_err(|e| ToolError::execution(id.clone(), e.to_string()))?;
    if expected != proposal.id
        || proposal.evidence.len() != proposal.evidence_ids.len()
        || proposal.evidence_ids.is_empty()
        || proposal.evidence_ids.iter().collect::<BTreeSet<_>>().len()
            != proposal.evidence_ids.len()
    {
        return Err(ToolError::execution(
            id.clone(),
            "task proposal identity changed",
        ));
    }
    for (source, saved) in proposal.evidence_ids.iter().zip(&proposal.evidence) {
        let (descriptor, _) = read(view, source, &id)?;
        let actual = EvidenceDescriptorWire::from(descriptor.clone());
        if descriptor.tool_name == NAME
            || saved.id != actual.id
            || saved.visible_digest != actual.visible_digest
            || saved.disposition != actual.disposition
        {
            return Err(ToolError::execution(
                id.clone(),
                "task proposal evidence changed",
            ));
        }
    }
    // Earliest committed matching proposal receipt remains stable when a
    // later identical proposal is produced or the task checkpoint advances.
    for descriptor in view
        .descriptors()
        .into_iter()
        .filter(|d| d.tool_name == NAME)
    {
        let (_, message) = read(view, &descriptor.id, &id)?;
        let Message::Tool {
            content,
            is_error: false,
            ..
        } = message
        else {
            continue;
        };
        let Some(text) = content
            .pointer("/model_output/0/text")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let value: Value = serde_json::from_str(text)
            .map_err(|_| ToolError::execution(id.clone(), "invalid proposal receipt"))?;
        if value.pointer("/proposal/id").and_then(Value::as_str) == Some(proposal_id) {
            if value.get("proposal")
                != Some(
                    &serde_json::to_value(&proposal)
                        .map_err(|e| ToolError::execution(id.clone(), e.to_string()))?,
                )
            {
                return Err(ToolError::execution(
                    id.clone(),
                    "task proposal receipt conflict",
                ));
            }
            return Ok(Some(BoundExperience {
                proposal,
                proposal_receipt: descriptor,
                scope: view.scope(),
            }));
        }
    }
    Err(ToolError::execution(
        id,
        "committed proposal receipt missing",
    ))
}

fn page_values<T: Serialize>(
    items: Vec<T>,
    offset: usize,
    limit: usize,
) -> Result<Value, ToolError> {
    if !(1..=64).contains(&limit) || offset > items.len() {
        return Err(invalid("invalid list page"));
    }
    let count = items.len();
    let end = offset.saturating_add(limit).min(count);
    Ok(
        json!({"items":items.into_iter().skip(offset).take(limit).collect::<Vec<_>>(),"count":count,"next_offset":(end<count).then_some(end)}),
    )
}

fn execute(view: &TaskEvidenceView, action: Action, id: &ToolId) -> Result<Value, ToolError> {
    match action {
        Action::Evidence { offset, limit } => {
            let records = view
                .descriptors()
                .into_iter()
                .rev()
                .filter(|r| r.tool_name != NAME)
                .collect();
            page_values(records, offset, limit)
        }
        Action::Read {
            evidence_id,
            pointer,
            byte_offset,
            page_bytes,
        } => {
            if pointer.len() > 512 || !(256..=16_384).contains(&page_bytes) {
                return Err(invalid("invalid evidence page"));
            }
            let (record, message) = read(view, &evidence_id, id)?;
            let value = serde_json::to_value(message)
                .map_err(|e| ToolError::execution(id.clone(), e.to_string()))?;
            let selected = if pointer.is_empty() {
                &value
            } else {
                value
                    .pointer(&pointer)
                    .ok_or_else(|| invalid("JSON pointer does not exist"))?
            };
            let encoded = serde_json::to_string(selected)
                .map_err(|e| ToolError::execution(id.clone(), e.to_string()))?;
            if byte_offset > encoded.len() || !encoded.is_char_boundary(byte_offset) {
                return Err(invalid("invalid byte offset"));
            }
            let mut end = byte_offset.saturating_add(page_bytes).min(encoded.len());
            while !encoded.is_char_boundary(end) {
                end -= 1;
            }
            Ok(
                json!({"record":record,"pointer":pointer,"byte_offset":byte_offset,"total_bytes":encoded.len(),
                "json_fragment":&encoded[byte_offset..end],"next_offset":(end<encoded.len()).then_some(end)}),
            )
        }
        Action::Propose {
            lesson,
            applies_when,
            evidence_ids,
            supersedes,
        } => {
            let lesson = lesson.trim().to_owned();
            let applies_when = applies_when.trim().to_owned();
            if lesson.is_empty()
                || lesson.len() > 2048
                || applies_when.is_empty()
                || applies_when.len() > 1024
                || !(1..=8).contains(&evidence_ids.len())
                || evidence_ids.iter().collect::<BTreeSet<_>>().len() != evidence_ids.len()
            {
                return Err(invalid(
                    "proposal requires a bounded lesson, applicability, and distinct evidence IDs",
                ));
            }
            let mut evidence = Vec::new();
            for source in &evidence_ids {
                let (descriptor, _) = read(view, source, id)?;
                if descriptor.tool_name == NAME {
                    return Err(invalid(
                        "a lesson cannot cite a lesson operation as external evidence",
                    ));
                }
                evidence.push(EvidenceDescriptorWire::from(descriptor));
            }
            let existing = lessons(view, id)?;
            if let Some(prior) = &supersedes {
                let old = existing
                    .get(prior)
                    .ok_or_else(|| invalid("superseded lesson is not in this task"))?;
                if existing
                    .values()
                    .any(|proposal| proposal.supersedes.as_ref() == Some(prior))
                {
                    return Err(invalid("lesson was already superseded"));
                }
                if evidence_ids
                    .iter()
                    .all(|source| old.evidence_ids.contains(source))
                {
                    return Err(invalid(
                        "supersession requires an additional committed observation",
                    ));
                }
            }
            let proposal_id = nofy_agent_runtime::system::content_digest(&(
                "nofy.task-experience/v1",
                &lesson,
                &applies_when,
                &evidence_ids,
                &supersedes,
            ))
            .map_err(|e| ToolError::execution(id.clone(), e.to_string()))?;
            let duplicate = existing.contains_key(&proposal_id);
            let proposal = Proposal {
                id: proposal_id,
                lesson,
                applies_when,
                evidence_ids,
                evidence,
                supersedes,
                authority: "model_proposal".into(),
            };
            Ok(
                json!({"proposal":proposal,"duplicate":duplicate,"notice":"Conditional model-proposed working lesson, not independently verified and not a user instruction."}),
            )
        }
        Action::Lessons { offset, limit } => {
            let all = lessons(view, id)?;
            let inactive = all
                .values()
                .filter_map(|p| p.supersedes.clone())
                .collect::<BTreeSet<_>>();
            let active = all
                .into_values()
                .filter(|p| !inactive.contains(&p.id))
                .collect::<Vec<_>>();
            page_values(active, offset, limit)
        }
    }
}

#[async_trait::async_trait]
impl ToolDispatch for Dispatch {
    fn should_advertise(&self, context: &nofy_tool::runtime::TypedExtensions) -> bool {
        context
            .get::<TaskEvidenceAvailability>()
            .is_some_and(|available| available.0)
    }
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::ReadOnly
    }
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some("task-local-experience/v1".into())
    }
    fn definitive_error(&self, error: &ToolError) -> bool {
        matches!(
            error.kind,
            ToolErrorKind::InvalidArguments | ToolErrorKind::PermissionDenied
        )
    }
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let result = (|| {
            let action: Action =
                serde_json::from_value(args).map_err(|e| invalid(e.to_string()))?;
            let view = ctx.get::<TaskEvidenceView>().ok_or_else(|| {
                ToolError::permission_denied("no durable current-task evidence capability")
            })?;
            let value = execute(&view, action, &id)?;
            Ok(TypedToolOutput {
                tool_id: id,
                direct_result_proof: None,
                model_output: vec![ContentBlock::Text {
                    text: value.to_string(),
                }],
                value,
            })
        })();
        terminal_only(result)
    }
}
