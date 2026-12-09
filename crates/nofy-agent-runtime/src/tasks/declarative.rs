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
            config_schema: json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            required_capabilities: Default::default(),
            dependencies: BTreeMap::new(),
        }
    }

    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        let mut tools = ToolCatalog::new();
        tools.insert(crate::ToolEntry {
            definition: ToolDefinition::function(
                "agent_messages",
                Some(
                    "Send idempotent messages to a run_id or '*' broadcast within this run tree; read/wait with a cursor. Sender identity is supplied by the runtime.",
                ),
                json!({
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
                }),
            ),
            dispatch: Arc::new(MessagesDispatch),
        })?;
        Ok(ModuleInstance::ToolPack(tools))
    }
}

struct MessagesDispatch;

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
        Some("agent-messages/v1".into())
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
                "read" => {
                    board
                        .read(
                            &context,
                            args.get("after").and_then(Value::as_u64).unwrap_or(0),
                            0,
                        )
                        .await
                }
                "wait" => {
                    board
                        .read(
                            &context,
                            args.get("after").and_then(Value::as_u64).unwrap_or(0),
                            args.get("timeout_ms")
                                .and_then(Value::as_u64)
                                .unwrap_or(60000),
                        )
                        .await
                }
                _ => Err(Error::Tool("unknown message action".into())),
            }
        }
        .await;
        output(id, result)
    }
}
