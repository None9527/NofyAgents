//! Scoped read-only recall of the original model-visible evidence behind an
//! active projection. No storage or filesystem authority is acquired here.
use nofy_agent_runtime::{
    Error, ToolCatalog, ToolEntry,
    context::ToolInvocationState,
    context_policy::{
        ContextEvidenceAvailability, EvidenceQueryError, browse_projected_evidence,
        query_projected_evidence, search_projected_evidence, select_projected_media,
        select_retained_media,
    },
    registry::*,
};
use nofy_tool::{
    protocol::ToolId,
    runtime::{
        ApprovalEffect, ContentBlock, ToolCallContext, ToolDispatch, ToolError, ToolErrorKind,
        ToolStream, TypedToolOutput, terminal_only,
    },
    types::ToolDefinition,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub struct ContextEvidenceFactory;
struct EvidenceDispatch(bool, bool, bool, bool);
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    #[serde(default)]
    operation: Option<String>,
    query: String,
    #[serde(default)]
    source_digest: Option<String>,
    #[serde(default)]
    after: Option<String>,
    #[serde(default = "search_items")]
    page_items: usize,
}
fn search_items() -> usize {
    4
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowseArgs {
    operation: String,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default = "page_items")]
    page_items: usize,
}
fn page_items() -> usize {
    8
}
fn page_bytes() -> usize {
    4096
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    source_digest: String,
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    message_offset: usize,
    #[serde(default)]
    pointer: String,
    #[serde(default)]
    byte_offset: usize,
    #[serde(default = "page_bytes")]
    page_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MediaArgs {
    operation: String,
    #[serde(default)]
    source_digest: Option<String>,
    #[serde(default)]
    reference_id: Option<String>,
    #[serde(default)]
    message_offset: Option<usize>,
    #[serde(default)]
    part_index: Option<usize>,
}

impl ModuleFactory for ContextEvidenceFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "tool.context_evidence".into(),
            revision: "1".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({"type":"object","additionalProperties":false,"properties":{"discover_scopes":{"type":"boolean"},"search_evidence":{"type":"boolean"},"media_evidence":{"type":"boolean"},"retained_media_evidence":{"type":"boolean"}}}),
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
        let discover = config
            .get("discover_scopes")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let search = config
            .get("search_evidence")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let media = config
            .get("media_evidence")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let retained = config
            .get("retained_media_evidence")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if retained && !media {
            return Err(Error::Composition(
                "retained media evidence requires media evidence".into(),
            ));
        }
        if media && !discover {
            return Err(Error::Composition(
                "media evidence requires discovery".into(),
            ));
        }
        if search && !discover {
            return Err(Error::Composition(
                "evidence search requires discovery".into(),
            ));
        }
        let mut tools = ToolCatalog::new();
        let mut definition = ToolDefinition::function(
            "context_evidence",
            Some(
                "Recover retained model-visible evidence from this authorized session\u{27}s compacted source digest. Use a zero-based relative message_offset (not the original absolute transcript index); native epoch offset 0 is the assistant then local tool results. The response reports message_count. Select optional JSON pointer and byte page; no external effects.",
            ),
            json!({"type":"object","additionalProperties":false,"required":["source_digest"],"properties":{
                "source_digest":{"type":"string","minLength":64,"maxLength":64},
                "message_offset":{"type":"integer","minimum":0,"description":"Zero-based offset inside this source, not the raw transcript index."},
                "pointer":{"type":"string","maxLength":512},
                "byte_offset":{"type":"integer","minimum":0},
                "page_bytes":{"type":"integer","minimum":256,"maximum":16384}
            }}),
        );
        if discover {
            definition = ToolDefinition::function(
                "context_evidence",
                Some(
                    "Explore or recover this session\u{27}s original model-visible evidence. operation=browse lists chronological sources and cues, optionally with literal query and after cursor; you choose relevance and can browse all pages. operation=read (default) reads exact source_digest, relative message_offset, optional JSON pointer and byte page. Historical notes are not verified facts. Use original evidence to reconsider earlier conclusions when useful.",
                ),
                json!({"type":"object","additionalProperties":false,"properties":{
              "operation":{"enum":["browse","read"]},"source_digest":{"type":"string","minLength":64,"maxLength":64},"message_offset":{"type":"integer","minimum":0},"pointer":{"type":"string","maxLength":512},"byte_offset":{"type":"integer","minimum":0},"page_bytes":{"type":"integer","minimum":256,"maximum":16384},"after":{"type":"string","minLength":64,"maxLength":64},"query":{"type":"string","minLength":1,"maxLength":512},"page_items":{"type":"integer","minimum":1,"maximum":16}}}),
            );
        }
        if search {
            definition = ToolDefinition::function(
                "context_evidence",
                Some(
                    "Find or recover original session evidence. operation=search with query is the direct way to find exact text: it returns original JSON fragments, source_digest, relative message_offset, and byte offsets; no extra read is needed if a fragment answers your question. Search any phrase (ASCII case-insensitive), optionally restrict source_digest, page with next_cursor/after. operation=browse lists all chronological sources and navigation cues; browse plus query also searches original text. operation=read with source_digest and relative message_offset reads the chosen original message, not its raw transcript index. Select pointer or byte_offset/page_bytes if more detail is needed. Notes are not verified facts. You choose what to explore; no ranked cutoff.",
                ),
                json!({"type":"object","additionalProperties":false,"properties":{
                    "operation":{"type":"string","enum":["search","browse","read"],"description":"search returns exact matched evidence fragments; browse lists source cues; read retrieves exact selected message"},
                    "query":{"type":"string","minLength":1,"maxLength":512,"description":"Text phrase to find in original evidence, not a guessed source ID"},
                    "source_digest":{"type":"string","minLength":64,"maxLength":64,"description":"Optional search scope, required for reading"},
                    "message_offset":{"type":"integer","minimum":0,"description":"For read only: offset from result, not raw transcript index"},
                    "pointer":{"type":"string","maxLength":512},"byte_offset":{"type":"integer","minimum":0},"page_bytes":{"type":"integer","minimum":256,"maximum":16384},
                    "after":{"type":"string","minLength":64,"maxLength":64,"description":"Use next_cursor from previous browse/search"},"page_items":{"type":"integer","minimum":1,"maximum":16}
                }}),
            );
        }
        if media {
            definition = ToolDefinition::function(
                "context_evidence",
                Some(
                    "Recover original session evidence. operation=browse lists source digests, operation=read reads exact JSON, operation=search finds original text when enabled. For a retained original attachment choose operation=media with source_digest and relative message_offset, plus zero-based part_index if multiple content parts contain media. The actual original image is delivered to your model through the authorized native route. Media metadata is not visual evidence; recall the original when the task requires seeing it. Notes are navigation, not verified facts.",
                ),
                json!({"type":"object","additionalProperties":false,"properties":{
                    "operation":{"type":"string","enum":if search { vec!["browse","read","search","media"] } else { vec!["browse","read","media"] }},
                    "query":{"type":"string","minLength":1,"maxLength":512},
                    "source_digest":{"type":"string","minLength":64,"maxLength":64},
                    "message_offset":{"type":"integer","minimum":0},
                    "part_index":{"type":"integer","minimum":0,"description":"Original zero-based content part index; omit only when there is exactly one retained media part."},
                    "pointer":{"type":"string","maxLength":512},
                    "byte_offset":{"type":"integer","minimum":0},"page_bytes":{"type":"integer","minimum":256,"maximum":16384},
                    "after":{"type":"string","minLength":64,"maxLength":64},"page_items":{"type":"integer","minimum":1,"maximum":16}
                }}),
            );
        }
        if retained {
            definition.function.parameters.get_mut("properties").and_then(Value::as_object_mut).ok_or_else(|| Error::Composition("media evidence schema properties missing".into()))?.insert("reference_id".into(),json!({"type":"string","description":"Exact retained original or derived reference ID; alternative to projected source_digest and offsets for operation=media."}));
            definition.function.description=Some("Recover original session evidence. operation=browse lists projected source digests, operation=read reads exact JSON, operation=search finds original text when enabled. operation=media selects an exact retained reference_id, or a certified projected source_digest with relative message_offset and optional part_index. The reference stays the same; the native route may deliver pixels or an explicit NOT observed marker when it cannot fit/support the media. Use media_image_info and media_image_region if helpful. Metadata is not a pixel observation; do not assert unseen contents. Notes are navigation, not verified facts.".into());
        }
        tools.insert(ToolEntry {
            definition,
            dispatch: Arc::new(EvidenceDispatch(discover, search, media, retained)),
        })?;
        Ok(ModuleInstance::ToolPack(tools))
    }
}
#[async_trait::async_trait]
impl ToolDispatch for EvidenceDispatch {
    fn should_advertise(&self, context: &nofy_tool::runtime::TypedExtensions) -> bool {
        context
            .get::<ContextEvidenceAvailability>()
            .is_some_and(|availability| availability.0)
            || (self.3 && nofy_agent_runtime::media::media_navigation_available(context))
    }
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::ReadOnly
    }
    fn is_resumable(&self) -> bool {
        true
    }
    fn definitive_error(&self, error: &ToolError) -> bool {
        matches!(
            error.kind,
            ToolErrorKind::InvalidArguments | ToolErrorKind::PermissionDenied
        )
    }
    fn recovery_identity(&self) -> Option<String> {
        Some(
            if self.3 {
                "active-context-evidence/v5-retained-media"
            } else if self.2 {
                "active-context-evidence/v4-media"
            } else if self.1 {
                "active-context-evidence/v3"
            } else if self.0 {
                "active-context-evidence/v2"
            } else {
                "active-context-evidence/v1"
            }
            .into(),
        )
    }
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let result = (|| {
            let view = ctx
                .get::<ToolInvocationState>()
                .ok_or_else(|| ToolError::permission_denied("no active run evidence view"))?;
            let operation = args.get("operation").and_then(Value::as_str);
            if operation == Some("media") {
                if !self.2 {
                    return Err(ToolError::invalid_arguments(
                        "media evidence is not enabled",
                    ));
                }
                let request: MediaArgs = serde_json::from_value(args)
                    .map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
                debug_assert_eq!(request.operation, "media");
                let selected = if let Some(reference_id) = request.reference_id.as_deref() {
                    if !self.3
                        || request.source_digest.is_some()
                        || request.message_offset.is_some()
                        || request.part_index.is_some()
                    {
                        return Err(ToolError::invalid_arguments(
                            "reference_id requires retained-media capability and excludes projected selectors",
                        ));
                    }
                    select_retained_media(view.state(), Some(reference_id), None)
                } else {
                    let digest = request.source_digest.as_deref().ok_or_else(|| {
                        ToolError::invalid_arguments(
                            "source_digest or retained reference_id required",
                        )
                    })?;
                    select_projected_media(
                        view.state(),
                        digest,
                        request.message_offset.unwrap_or(0),
                        request.part_index,
                    )
                };
                let reference = selected.map_err(|e| match e {
                    EvidenceQueryError::Selection { reason, .. } => {
                        ToolError::invalid_arguments(reason)
                    }
                    EvidenceQueryError::Integrity(error) => {
                        ToolError::execution(id.clone(), error.to_string())
                    }
                })?;
                let description = if let Some(view) = reference.view() {
                    format!(
                        "Exact retained derived media follows, not the original. Parent {}, adapter {}, selector {}, observations {}.",
                        view.parent_id,
                        view.transform.adapter,
                        view.transform.selector,
                        view.transform.observations
                    )
                } else {
                    "Exact retained original media follows; infer from the image, not from metadata.".into()
                };
                let description = if self.3 {
                    format!(
                        "{description} Reference selected; the physical route may report NOT observed. Only infer from actually delivered media."
                    )
                } else {
                    description
                };
                let descriptor = reference.descriptor();
                let value = if let Some(reference_id) = request.reference_id {
                    json!({"reference_id":reference_id,"reference":descriptor})
                } else {
                    json!({"source_digest":request.source_digest,"message_offset":request.message_offset.unwrap_or(0),"part_index":request.part_index,"reference":descriptor})
                };
                return Ok(TypedToolOutput {
                    tool_id: id,
                    value,
                    model_output: vec![
                        ContentBlock::Text { text: description },
                        ContentBlock::Media {
                            reference: descriptor,
                        },
                    ],
                    direct_result_proof: None,
                });
            }
            if self.1
                && (operation == Some("search")
                    || (operation.is_none() || operation == Some("browse"))
                        && args.get("query").is_some_and(Value::is_string))
            {
                let request: SearchArgs = serde_json::from_value(args)
                    .map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
                debug_assert!(
                    request
                        .operation
                        .as_deref()
                        .is_none_or(|op| op == "search" || op == "browse")
                );
                let output = search_projected_evidence(
                    view.state(),
                    &request.query,
                    request.source_digest.as_deref(),
                    request.after.as_deref(),
                    request.page_items,
                )
                .map_err(|e| match e {
                    EvidenceQueryError::Selection { reason, .. } => {
                        ToolError::invalid_arguments(reason)
                    }
                    EvidenceQueryError::Integrity(error) => {
                        ToolError::execution(id.clone(), error.to_string())
                    }
                })?;
                return Ok(TypedToolOutput::from_value(id, output));
            }
            if args.get("operation").and_then(Value::as_str) == Some("browse") {
                if !self.0 {
                    return Err(ToolError::invalid_arguments("browse is not enabled"));
                }
                let browse: BrowseArgs = serde_json::from_value(args)
                    .map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
                debug_assert_eq!(browse.operation, "browse");
                let output = browse_projected_evidence(
                    view.state(),
                    browse.after.as_deref(),
                    browse.query.as_deref(),
                    browse.page_items,
                )
                .map_err(|e| match e {
                    EvidenceQueryError::Selection { reason, .. } => {
                        ToolError::invalid_arguments(reason)
                    }
                    EvidenceQueryError::Integrity(error) => {
                        ToolError::execution(id.clone(), error.to_string())
                    }
                })?;
                return Ok(TypedToolOutput::from_value(id, output));
            }
            let args: ReadArgs = serde_json::from_value(args)
                .map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
            if args
                .operation
                .as_deref()
                .is_some_and(|op| !self.0 || op != "read")
            {
                return Err(ToolError::invalid_arguments(
                    "unsupported evidence operation",
                ));
            }
            let output = query_projected_evidence(
                view.state(),
                &args.source_digest,
                args.message_offset,
                &args.pointer,
                args.byte_offset,
                args.page_bytes,
            )
            .map_err(|e| match e {
                EvidenceQueryError::Selection { reason, message_count } =>
                    ToolError::invalid_arguments(reason).with_details(json!({
                        "code":"evidence_selection_invalid",
                        "message_count":message_count,
                        "message_offset_basis":"zero-based relative to this source",
                        "hint":"Use message_offset 0 to inspect the first message; valid offsets are 0..message_count-1 when known."
                    })),
                EvidenceQueryError::Integrity(error) => ToolError::execution(id.clone(), error.to_string()),
            })?;
            Ok(TypedToolOutput::from_value(id, output))
        })();
        terminal_only(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::{
        AgentBuilder, Components, Message, Model, ModelRequest, ModelResponse, RunContext,
        RunInput, RunOutcome, RunState, StaticPrompt, ToolCall,
        context_policy::{ContextPolicy, ContextUpdate},
    };
    use nofy_tool::runtime::{ContentBlock, Tool, ToolOutput};
    use nofy_tool::types::ToolDescription;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(serde::Serialize)]
    struct SecretResult {
        hidden: &'static str,
    }
    impl ToolOutput for SecretResult {
        fn model_output(&self) -> Vec<ContentBlock> {
            vec![ContentBlock::Text {
                text: "VISIBLE-RECALL-PROOF ".repeat(300),
            }]
        }
    }
    struct Work(Arc<AtomicUsize>);
    impl Tool for Work {
        type Args = Value;
        type Output = SecretResult;
        fn id(&self) -> ToolId {
            ToolId::new("work").unwrap()
        }
        fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
            let mut desc = ToolDescription::new("work", "fixture effect");
            desc.arguments_schema = Some(json!({"type":"object"}));
            desc
        }
        async fn run(&self, _: ToolCallContext, _: Value) -> Result<SecretResult, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(SecretResult {
                hidden: "HIDDEN-BUSINESS-PAYLOAD",
            })
        }
    }
    struct Project;
    #[async_trait::async_trait]
    impl ContextPolicy for Project {
        fn allows_active_projection(&self) -> bool {
            true
        }
        async fn plan(&self, state: &RunState, _: &RunContext) -> Result<Option<Value>, Error> {
            Ok(
                (state.messages.len() == 4 && state.context_progress.active_projections.is_empty())
                    .then_some(json!({"ready":true})),
            )
        }
        async fn apply(
            &self,
            state: &RunState,
            _: &Value,
            _: &RunContext,
        ) -> Result<ContextUpdate, Error> {
            let mut messages = state.messages.clone();
            messages[3] = Message::Tool {
                call_id: "fixture-call".into(),
                content: json!("Concise evidence note."),
                is_error: false,
            };
            Ok(ContextUpdate {
                messages,
                retained_from: 4,
                retained_at: 4,
                input_tokens: 0,
                output_tokens: 0,
                metadata: json!({}),
            })
        }
    }
    struct Ask(AtomicUsize);
    #[async_trait::async_trait]
    impl Model for Ask {
        async fn complete(
            &self,
            request: ModelRequest,
            _: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let stage = self.0.fetch_add(1, Ordering::SeqCst);
            let advertised = request
                .tools
                .iter()
                .any(|tool| tool.function.name == "context_evidence");
            assert_eq!(
                advertised,
                stage > 0,
                "evidence tool should not cost schema tokens before projection"
            );
            let response = match stage {
                0 => ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "fixture-call".into(),
                        name: "work".into(),
                        arguments: json!({}),
                    }],
                    ..Default::default()
                },
                1 | 3 => {
                    let summary = request
                        .messages
                        .iter()
                        .find_map(|m| match m {
                            Message::Tool {
                                call_id, content, ..
                            } if call_id == "fixture-call" => content.as_str(),
                            _ => None,
                        })
                        .unwrap();
                    let digest = summary
                        .split("original source ")
                        .nth(1)
                        .unwrap()
                        .split_whitespace()
                        .next()
                        .unwrap();
                    assert_eq!(digest.len(), 64);
                    ModelResponse {
                        tool_calls: vec![ToolCall {
                            id: if stage == 1 { "recall" } else { "recall-again" }.into(),
                            name: "context_evidence".into(),
                            arguments: json!({"source_digest":digest,"message_offset":0,"pointer":"/content/model_output/0/text","page_bytes":256}),
                        }],
                        ..Default::default()
                    }
                }
                2 | 4 => {
                    let recall = request
                        .messages
                        .iter()
                        .find_map(|m| match m {
                            Message::Tool {
                                call_id,
                                content,
                                is_error: false,
                            } if call_id == if stage == 2 { "recall" } else { "recall-again" } => {
                                Some(content)
                            }
                            _ => None,
                        })
                        .unwrap();
                    let raw = recall.to_string();
                    assert!(raw.contains("VISIBLE-RECALL-PROOF"));
                    assert!(!raw.contains("HIDDEN-BUSINESS-PAYLOAD"));
                    assert!(recall["value"]["next_offset"].is_number());
                    ModelResponse {
                        output: "verified recall".into(),
                        ..Default::default()
                    }
                }
                _ => panic!("unexpected model step"),
            };
            Ok(response)
        }
    }
    #[tokio::test]
    async fn evidence_tool_reads_original_current_projection_without_hidden_business_value() {
        let ModuleInstance::ToolPack(mut tools) = ContextEvidenceFactory
            .build(&json!({}), &BTreeMap::new())
            .unwrap()
        else {
            panic!("tool pack")
        };
        let count = Arc::new(AtomicUsize::new(0));
        tools.insert(ToolEntry::typed(Work(count.clone()))).unwrap();
        let mut components = Components::default();
        components
            .models
            .insert("model".into(), Arc::new(Ask(AtomicUsize::new(0))));
        components
            .prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
        components.tool_packs.insert("tools".into(), tools);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("recall.sqlite");
        let build = || {
            AgentBuilder::new("recall")
                .model("model")
                .prompt("prompt")
                .tools("tools")
                .compile(&components)
                .unwrap()
                .with_context_policy("projection", Arc::new(Project))
                .unwrap()
                .with_checkpointer(Arc::new(
                    nofy_agent_runtime::durable::SqliteStore::open(&path).unwrap(),
                ))
        };
        let agent = build();
        let RunOutcome::Completed { state, .. } = agent
            .invoke(
                RunInput::new("read source"),
                RunContext::new("recall-thread", "recall-run"),
            )
            .await
            .unwrap()
        else {
            panic!("completed")
        };
        assert_eq!(state.output, "verified recall");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(agent);
        let reopened = build();
        let RunOutcome::Completed {
            state: continued, ..
        } = reopened
            .invoke(
                RunInput::new("recall previous evidence again"),
                RunContext::new("recall-thread", "recall-run-2"),
            )
            .await
            .unwrap()
        else {
            panic!("same session continuation")
        };
        assert_eq!(continued.output, "verified recall");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(
            serde_json::to_string(&state.messages)
                .unwrap()
                .contains("HIDDEN-BUSINESS-PAYLOAD")
        );
    }
}
