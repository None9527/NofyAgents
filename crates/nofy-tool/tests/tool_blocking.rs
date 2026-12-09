use futures::StreamExt;
use nofy_tool::protocol::ToolId;
use nofy_tool::runtime::{
    ListToolsContext, Tool, ToolCallContext, ToolError, ToolErrorKind, ToolOutput, ToolStreamItem,
};
use nofy_tool::types::ToolDescription;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct EchoArgs {
    message: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct EchoOutput {
    echoed: String,
}

impl ToolOutput for EchoOutput {}

struct EchoTool;

impl Tool for EchoTool {
    type Args = EchoArgs;
    type Output = EchoOutput;

    fn id(&self) -> ToolId {
        ToolId::new("echo").unwrap()
    }

    fn description(&self, _ctx: &ListToolsContext) -> ToolDescription {
        ToolDescription::new("echo", "Echoes a message")
    }

    async fn run(&self, _ctx: ToolCallContext, args: EchoArgs) -> Result<EchoOutput, ToolError> {
        Ok(EchoOutput {
            echoed: args.message,
        })
    }
}

struct UnimplementedTool;

impl Tool for UnimplementedTool {
    type Args = EchoArgs;
    type Output = EchoOutput;

    fn id(&self) -> ToolId {
        ToolId::new("unimpl").unwrap()
    }

    fn description(&self, _ctx: &ListToolsContext) -> ToolDescription {
        ToolDescription::new("unimpl", "No impl")
    }
}

#[tokio::test]
async fn blocking_tool_wraps_into_terminal_stream() {
    let items: Vec<_> = EchoTool
        .execute(
            ToolCallContext::default(),
            EchoArgs {
                message: "hi".into(),
            },
        )
        .await
        .collect()
        .await;
    assert_eq!(items.len(), 1);
    assert!(items[0].is_terminal());
    match &items[0] {
        ToolStreamItem::Terminal(Ok(out)) => assert_eq!(out.echoed, "hi"),
        other => panic!("unexpected stream item: {other:?}"),
    }
}

#[tokio::test]
async fn default_run_reports_not_implemented() {
    let mut stream = UnimplementedTool
        .execute(
            ToolCallContext::default(),
            EchoArgs {
                message: "x".into(),
            },
        )
        .await;
    match stream.next().await {
        Some(ToolStreamItem::Terminal(Err(err))) => {
            assert_eq!(err.kind, ToolErrorKind::NotImplemented);
        }
        other => panic!("expected NotImplemented, got {other:?}"),
    }
}
