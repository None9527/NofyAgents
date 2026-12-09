use futures::StreamExt;
use nofy_tool::protocol::ToolId;
use nofy_tool::runtime::{
    ContentBlock, ListToolsContext, Tool, ToolCallContext, ToolDyn, ToolError, ToolErrorKind,
    ToolOutput, ToolStreamItem, TypedToolOutput,
};
use nofy_tool::types::ToolDescription;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize, JsonSchema)]
struct AddArgs {
    a: i64,
    b: i64,
}

#[derive(Serialize)]
struct AddOut {
    sum: i64,
}

impl ToolOutput for AddOut {
    fn model_output(&self) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: format!("sum={}", self.sum),
        }]
    }
}

struct AddTool;

impl Tool for AddTool {
    type Args = AddArgs;
    type Output = AddOut;

    fn id(&self) -> ToolId {
        ToolId::new("math:add").unwrap()
    }

    fn description(&self, _ctx: &ListToolsContext) -> ToolDescription {
        ToolDescription::new("add", "Adds two integers")
    }

    async fn run(&self, _ctx: ToolCallContext, args: AddArgs) -> Result<AddOut, ToolError> {
        Ok(AddOut {
            sum: args.a + args.b,
        })
    }
}

#[tokio::test]
async fn tool_dyn_erases_types_and_rejects_bad_args() {
    let tool: Box<dyn ToolDyn> = Box::new(AddTool);

    let mut ok_stream = tool
        .execute(ToolCallContext::default(), json!({"a": 20, "b": 22}))
        .await;
    match ok_stream.next().await {
        Some(ToolStreamItem::Terminal(Ok(out))) => {
            assert_eq!(out.value, json!({"sum": 42}));
            assert_eq!(
                out.model_output,
                vec![ContentBlock::Text {
                    text: "sum=42".into()
                }]
            );
        }
        other => panic!("unexpected item: {other:?}"),
    }

    let mut err_stream = tool
        .execute(ToolCallContext::default(), json!({"a": "bad"}))
        .await;
    match err_stream.next().await {
        Some(ToolStreamItem::Terminal(Err(err))) => {
            assert_eq!(err.kind, ToolErrorKind::InvalidArguments);
        }
        other => panic!("expected InvalidArguments, got {other:?}"),
    }
}

#[test]
fn typed_tool_output_rejects_unknown_envelope_fields() {
    let id = ToolId::new("calc").unwrap();
    let mut raw = serde_json::to_value(TypedToolOutput::from_value(id, json!({"x": 1}))).unwrap();
    raw["extra_envelope"] = json!(true);
    assert!(serde_json::from_value::<TypedToolOutput>(raw).is_err());
}
