use async_trait::async_trait;
use futures::stream;
use nofy_tool::protocol::ToolId;
use nofy_tool::runtime::{
    ToolCallContext, ToolDispatch, ToolError, ToolErrorKind, ToolProgress, ToolStream,
    TypedToolOutput, terminal_only, with_progress,
};
use serde_json::{Value, json};

struct RouterDispatch;

#[async_trait]
impl ToolDispatch for RouterDispatch {
    async fn call(
        &self,
        tool_id: ToolId,
        args: Value,
        _ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        match tool_id.as_str() {
            "echo" => with_progress(
                stream::iter(vec![ToolProgress::Text {
                    text: "working".into(),
                }]),
                async move { Ok(TypedToolOutput::from_value(tool_id, args)) },
            ),
            "broken" => Box::pin(stream::empty()),
            _ => terminal_only(Err(ToolError::not_found(tool_id, "unknown tool"))),
        }
    }
}

#[tokio::test]
async fn tool_dispatch_object_safety_and_call_terminal() {
    let dispatch: Box<dyn ToolDispatch> = Box::new(RouterDispatch);

    let ok = dispatch
        .call_terminal(
            ToolId::new("echo").unwrap(),
            json!({"v": 1}),
            ToolCallContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(ok.value, json!({"v": 1}));

    let missing = dispatch
        .call_terminal(
            ToolId::new("missing").unwrap(),
            json!({}),
            ToolCallContext::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(missing.kind, ToolErrorKind::NotFound);

    let broken = dispatch
        .call_terminal(
            ToolId::new("broken").unwrap(),
            json!({}),
            ToolCallContext::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(broken.kind, ToolErrorKind::Custom);
}
