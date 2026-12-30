use super::*;
use crate::registry::{ModuleDescriptor, ModuleFactory, ModuleInstance, ModuleKind};
use nofy_tool::runtime::{ToolDispatch, ToolStream, TypedToolOutput};
use nofy_tool::types::ToolDefinition;

/// Declarative factory for intra-run-tree peer collaboration messaging (`tool.agent_messages`).
pub struct MessagesToolFactory;

impl ModuleFactory for MessagesToolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "tool.agent_messages".into(),
            revision: "1".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({"type":"object","additionalProperties":false,"properties":{"media_handoff":{"type":"boolean"},"paged_reads":{"type":"boolean"}}}),
            input_schema: None,
            output_schema: None,
            required_capabilities: Default::default(),
            dependencies: BTreeMap::new(),
        }
    }

    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        let media_handoff = config
            .get("media_handoff")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let paged_reads = config
            .get("paged_reads")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["action"],
            "properties": {
                "action": {"enum": ["send", "read", "wait"]},
                "message_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "to": {"type": "string", "minLength": 1, "maxLength": 128},
                "body": {},
                "after": {"type": "integer", "minimum": 0},
                "timeout_ms": {"type": "integer", "minimum": 0, "maximum": 60000}
            }
        });
        let mut description = "Send idempotent messages to a run_id or '*' broadcast within this run tree; read/wait with a cursor. Sender identity is supplied by the runtime.".to_owned();
        if media_handoff {
            let fields = schema
                .get_mut("properties")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| Error::Composition("message schema properties missing".into()))?;
            fields.insert(
                "action".into(),
                json!({"enum":["send","read","wait","send_media"]}),
            );
            fields.insert(
                "reference_id".into(),
                json!({"type":"string","minLength":1}),
            );
            fields.insert("part_index".into(), json!({"type":"integer","minimum":0}));
            fields.insert("note".into(), json!({"type":"string","maxLength":65536}));
            description.push_str(" send_media transfers an exact retained original/view to one active run_id (not broadcast), without copying bytes; choose reference_id or latest media (optional part_index). Its note is untrusted peer data. Pending means offered, not received or read.");
        }
        if paged_reads {
            schema
                .get_mut("properties")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| Error::Composition("message schema properties missing".into()))?
                .insert(
                    "limit".into(),
                    json!({"type":"integer","minimum":1,"maximum":256}),
                );
            description.push_str(" Read/wait returns a bounded ordinal page (default 64). Follow next_cursor with after while has_more is true, including empty filtered pages. Reads never acknowledge automatic report delivery.");
        }
        let mut tools = ToolCatalog::new();
        tools.insert(crate::ToolEntry {
            definition: ToolDefinition::function("agent_messages", Some(&description), schema),
            dispatch: Arc::new(MessagesDispatch {
                media_handoff,
                paged_reads,
            }),
        })?;
        Ok(ModuleInstance::ToolPack(tools))
    }
}

struct MessagesDispatch {
    media_handoff: bool,
    paged_reads: bool,
}

fn field<'a>(args: &'a Value, key: &str) -> Result<&'a str, Error> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Tool(format!("{key} is required")))
}

fn output(
    id: nofy_tool::protocol::ToolId,
    result: Result<Value, Error>,
) -> ToolStream<TypedToolOutput> {
    let result = match result {
        Err(Error::Tool(message)) => {
            Ok(json!({"success":false,"error":{"code":"invalid_task_request","message":message}}))
        }
        result => result,
    };
    nofy_tool::runtime::terminal_only(
        result
            .map(|value| TypedToolOutput::from_value(id, value))
            .map_err(|e| {
                nofy_tool::runtime::ToolError::custom("agent_coordination", e.to_string())
            }),
    )
}

#[async_trait::async_trait]
impl ToolDispatch for MessagesDispatch {
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some(
            match (self.media_handoff, self.paged_reads) {
                (true, true) => "agent-messages/v3",
                (false, true) => "agent-messages/v3-text",
                (true, false) => "agent-messages/v2",
                (false, false) => "agent-messages/v1",
            }
            .into(),
        )
    }
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let result = async {
            let board = ctx
                .get::<Board>()
                .ok_or_else(|| Error::Composition("message board unavailable".into()))?;
            let context = ctx
                .get::<RunContext>()
                .ok_or_else(|| Error::Composition("messages require RunContext".into()))?;
            match field(&args, "action")? {
                "send_media" if self.media_handoff => {
                    let invocation = ctx
                        .get::<crate::context::ToolInvocationState>()
                        .ok_or_else(|| {
                            Error::Composition(
                                "media handoff requires committed tool invocation".into(),
                            )
                        })?;
                    let reference_id = args.get("reference_id").and_then(Value::as_str);
                    let part_index = args
                        .get("part_index")
                        .and_then(Value::as_u64)
                        .map(usize::try_from)
                        .transpose()
                        .map_err(|_| Error::Tool("part_index out of range".into()))?;
                    let reference = crate::context_policy::select_retained_media(
                        invocation.state(),
                        reference_id,
                        part_index,
                    )
                    .map_err(|e| Error::Tool(format!("media selection failed: {e:?}")))?;
                    let recipient = field(&args, "to")?.to_owned();
                    let note = args
                        .get("note")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let reference_id = reference.id().to_owned();
                    let delivery =
                        crate::media::offer_tool_media(&ctx, recipient, reference, note).await?;
                    Ok(json!({
                        "offer_id": delivery.envelope.input_id,
                        "sequence": delivery.sequence,
                        "status": delivery.status,
                        "recipient_run_id": delivery.envelope.address.run_id,
                        "reference_id": reference_id,
                        "meaning": "native peer media offer status, not proof of model observation"
                    }))
                }
                "send" => {
                    board
                        .send(
                            &context,
                            field(&args, "message_id")?,
                            field(&args, "to")?,
                            args.get("body")
                                .cloned()
                                .ok_or_else(|| Error::Tool("body required".into()))?,
                        )
                        .await
                }
                action @ ("read" | "wait") => {
                    let after = args.get("after").and_then(Value::as_u64).unwrap_or(0);
                    let timeout = if action == "wait" {
                        args.get("timeout_ms")
                            .and_then(Value::as_u64)
                            .unwrap_or(60000)
                    } else {
                        0
                    };
                    if self.paged_reads {
                        let limit = usize::try_from(
                            args.get("limit").and_then(Value::as_u64).unwrap_or(64),
                        )
                        .map_err(|_| Error::Tool("message page limit out of range".into()))?;
                        board.read_page(&context, after, limit, timeout).await
                    } else {
                        board.read(&context, after, timeout).await
                    }
                }
                _ => Err(Error::Tool("unknown message action".into())),
            }
        }
        .await;
        output(id, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_media_action_is_explicitly_versioned_and_opt_in() {
        let build = |config: Value| {
            let ModuleInstance::ToolPack(tools) = MessagesToolFactory
                .build(&config, &BTreeMap::new())
                .unwrap()
            else {
                panic!("message tool pack");
            };
            tools
        };
        let legacy = build(json!({}));
        let explicit_off = build(json!({"media_handoff":false}));
        let current = build(json!({"media_handoff":true}));
        let paged = build(json!({"media_handoff":true,"paged_reads":true}));
        let paged_text = build(json!({"paged_reads":true}));
        let a = legacy.get("agent_messages").unwrap();
        let b = explicit_off.get("agent_messages").unwrap();
        let c = current.get("agent_messages").unwrap();
        let d = paged.get("agent_messages").unwrap();
        let e = paged_text.get("agent_messages").unwrap();
        assert!(
            c.definition.function.parameters["properties"]
                .get("limit")
                .is_none()
        );
        assert_eq!(
            d.definition.function.parameters["properties"]["limit"]["maximum"],
            256
        );
        assert_eq!(
            d.dispatch.recovery_identity().as_deref(),
            Some("agent-messages/v3")
        );
        assert_eq!(
            e.dispatch.recovery_identity().as_deref(),
            Some("agent-messages/v3-text")
        );
        assert_eq!(
            a.definition.function.parameters,
            b.definition.function.parameters
        );
        assert_eq!(
            a.definition.function.description,
            b.definition.function.description
        );
        assert_eq!(
            a.dispatch.recovery_identity().as_deref(),
            Some("agent-messages/v1")
        );
        assert_eq!(
            b.dispatch.recovery_identity(),
            a.dispatch.recovery_identity()
        );
        assert_eq!(
            c.dispatch.recovery_identity().as_deref(),
            Some("agent-messages/v2")
        );
        assert_eq!(
            a.definition.function.parameters["properties"]["action"]["enum"],
            json!(["send", "read", "wait"])
        );
        assert_eq!(
            c.definition.function.parameters["properties"]["action"]["enum"],
            json!(["send", "read", "wait", "send_media"])
        );
    }
}
