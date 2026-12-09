use futures::stream::{self, StreamExt};
use nofy_tool::protocol::{StreamingSpec, ToolCapabilities, ToolId};
use nofy_tool::runtime::{
    ContentBlock, ListToolsContext, Tool, ToolCallContext, ToolOutput, ToolProgress, ToolStream,
    ToolStreamItem, with_progress,
};
use nofy_tool::types::ToolDescription;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize, JsonSchema)]
struct Empty {}

#[derive(Serialize, Debug, PartialEq)]
struct Done {
    ok: bool,
}

impl ToolOutput for Done {}

struct StreamingTool;

impl Tool for StreamingTool {
    type Args = Empty;
    type Output = Done;

    fn id(&self) -> ToolId {
        ToolId::new("stream_demo").unwrap()
    }

    fn description(&self, _ctx: &ListToolsContext) -> ToolDescription {
        ToolDescription::new("stream_demo", "Emits progress then completes")
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            streaming: Some(StreamingSpec {
                subkind: "step".into(),
                max_delta_bytes: None,
            }),
            ..Default::default()
        }
    }

    async fn execute(&self, _ctx: ToolCallContext, _args: Empty) -> ToolStream<Done> {
        let updates = stream::iter(vec![
            ToolProgress::Text {
                text: "step-1".into(),
            },
            ToolProgress::Content {
                blocks: vec![ContentBlock::Text {
                    text: "step-2".into(),
                }],
            },
            ToolProgress::Custom {
                subkind: "pct".into(),
                payload: json!({"percent": 100}),
            },
        ]);
        with_progress(updates, async { Ok(Done { ok: true }) })
    }
}

#[tokio::test]
async fn streaming_tool_emits_progress_before_terminal() {
    let items: Vec<_> = StreamingTool
        .execute(ToolCallContext::default(), Empty {})
        .await
        .collect()
        .await;
    assert_eq!(items.len(), 4);
    assert!(!items[0].is_terminal());
    assert!(!items[1].is_terminal());
    assert!(!items[2].is_terminal());
    assert!(matches!(
        items[3],
        ToolStreamItem::Terminal(Ok(Done { ok: true }))
    ));
}
