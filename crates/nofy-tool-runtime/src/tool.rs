//! Typed and type-erased tool traits plus streaming result primitives.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use nofy_tool_protocol::{ToolCapabilities, ToolId};
use nofy_tool_types::ToolDescription;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context::{ListToolsContext, ToolCallContext};
use crate::error::ToolError;
use crate::render::{ToolOutput, extract_content_blocks};

/// Typed tool implementation trait.
///
/// Implement either [`Tool::run`] for single-shot execution or
/// [`Tool::execute`] for streaming progress followed by one terminal item.
pub trait Tool: Send + Sync {
    type Args: for<'de> Deserialize<'de> + JsonSchema + Send + 'static;
    type Output: Serialize + ToolOutput + Send + 'static;

    fn id(&self) -> ToolId;

    fn description(&self, _ctx: &ListToolsContext) -> ToolDescription;

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities::default()
    }

    fn has_dynamic_description(&self) -> bool {
        false
    }

    fn should_list(&self, _ctx: &ListToolsContext) -> bool {
        true
    }

    fn execute(
        &self,
        ctx: ToolCallContext,
        args: Self::Args,
    ) -> impl Future<Output = ToolStream<Self::Output>> + Send {
        async move { terminal_only(self.run(ctx, args).await) }
    }

    fn run(
        &self,
        _ctx: ToolCallContext,
        _args: Self::Args,
    ) -> impl Future<Output = Result<Self::Output, ToolError>> + Send {
        async move {
            Err(ToolError::not_implemented(
                "Tool must implement either `run` or `execute`",
            ))
        }
    }
}

/// Pinned boxed stream yielding zero or more progress items and one terminal item.
pub type ToolStream<T> = Pin<Box<dyn Stream<Item = ToolStreamItem<T>> + Send>>;

/// Single event emitted by a [`ToolStream`].
#[derive(Debug)]
pub enum ToolStreamItem<T> {
    Progress(ToolProgress),
    Terminal(Result<T, ToolError>),
}

impl<T> ToolStreamItem<T> {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal(_))
    }
}

/// Incremental progress emitted before a tool call terminates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolProgress {
    Text { text: String },
    Content { blocks: Vec<ContentBlock> },
    Custom { subkind: String, payload: Value },
}

/// Model-facing content block carried in progress items and tool outputs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        #[serde(alias = "mimeType")]
        mime_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        metadata: HashMap<String, String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none", alias = "mimeType")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

/// Wrap a single terminal result into a [`ToolStream`].
pub fn terminal_only<T: Send + 'static>(result: Result<T, ToolError>) -> ToolStream<T> {
    Box::pin(stream::iter(std::iter::once(ToolStreamItem::Terminal(
        result,
    ))))
}

/// Emit all items from `progress`, then resolve `terminal` as the final item.
pub fn with_progress<T, P, F>(progress: P, terminal: F) -> ToolStream<T>
where
    T: Send + 'static,
    P: Stream<Item = ToolProgress> + Send + 'static,
    F: Future<Output = Result<T, ToolError>> + Send + 'static,
{
    let head = progress.map(ToolStreamItem::Progress);
    let tail = stream::once(async move { ToolStreamItem::Terminal(terminal.await) });
    Box::pin(head.chain(tail))
}

/// Type-erased tool result carrying both structured JSON and model content blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypedToolOutput {
    pub tool_id: ToolId,
    pub value: Value,
    pub model_output: Vec<ContentBlock>,
}

impl TypedToolOutput {
    pub fn from_value(tool_id: ToolId, value: Value) -> Self {
        let model_output = extract_content_blocks(&value);
        Self {
            tool_id,
            value,
            model_output,
        }
    }
}

impl ToolOutput for TypedToolOutput {
    fn model_output(&self) -> Vec<ContentBlock> {
        self.model_output.clone()
    }
}

/// Object-safe dynamic wrapper automatically implemented for every [`Tool`].
#[async_trait]
pub trait ToolDyn: Send + Sync {
    fn id(&self) -> ToolId;
    fn description(&self, ctx: &ListToolsContext) -> ToolDescription;

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities::default()
    }

    fn has_dynamic_description(&self) -> bool {
        false
    }

    fn should_list(&self, _ctx: &ListToolsContext) -> bool {
        true
    }

    async fn execute(&self, ctx: ToolCallContext, args: Value) -> ToolStream<TypedToolOutput>;
}

#[async_trait]
impl<T: Tool> ToolDyn for T {
    fn id(&self) -> ToolId {
        Tool::id(self)
    }

    fn description(&self, ctx: &ListToolsContext) -> ToolDescription {
        Tool::description(self, ctx)
    }

    fn capabilities(&self) -> ToolCapabilities {
        Tool::capabilities(self)
    }

    fn has_dynamic_description(&self) -> bool {
        Tool::has_dynamic_description(self)
    }

    fn should_list(&self, ctx: &ListToolsContext) -> bool {
        Tool::should_list(self, ctx)
    }

    async fn execute(&self, ctx: ToolCallContext, args: Value) -> ToolStream<TypedToolOutput> {
        let parsed: T::Args = match serde_json::from_value(args) {
            Ok(args) => args,
            Err(err) => return terminal_only(Err(ToolError::invalid_arguments(err.to_string()))),
        };
        let tool_id = Tool::id(self);
        let inner = Tool::execute(self, ctx, parsed).await;

        Box::pin(inner.map(move |item| {
            match item {
                ToolStreamItem::Progress(progress) => ToolStreamItem::Progress(progress),
                ToolStreamItem::Terminal(Ok(output)) => match serde_json::to_value(&output) {
                    Ok(value) => {
                        let custom = output.model_output();
                        let model_output = if custom.is_empty() {
                            extract_content_blocks(&value)
                        } else {
                            custom
                        };
                        ToolStreamItem::Terminal(Ok(TypedToolOutput {
                            tool_id: tool_id.clone(),
                            value,
                            model_output,
                        }))
                    }
                    Err(err) => ToolStreamItem::Terminal(Err(ToolError::execution(
                        tool_id.clone(),
                        format!("serializing tool output to JSON: {err}"),
                    )
                    .with_source(err))),
                },
                ToolStreamItem::Terminal(Err(err)) => ToolStreamItem::Terminal(Err(err)),
            }
        }))
    }
}
