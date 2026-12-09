use std::path::PathBuf;

use nofy_tool::protocol::ToolId;
use nofy_tool::runtime::{
    Cwd, ListToolsContext, Tool, ToolCallContext, ToolDyn, ToolError, ToolOutput,
};
use nofy_tool::types::ToolDescription;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct Empty {}

#[derive(Serialize)]
struct Unit {}

impl ToolOutput for Unit {}

struct CwdGatedTool;

impl Tool for CwdGatedTool {
    type Args = Empty;
    type Output = Unit;

    fn id(&self) -> ToolId {
        ToolId::new("cwd_tool").unwrap()
    }

    fn description(&self, _ctx: &ListToolsContext) -> ToolDescription {
        ToolDescription::new("cwd_tool", "Only visible when Cwd is attached")
    }

    fn should_list(&self, ctx: &ListToolsContext) -> bool {
        ctx.extensions.contains::<Cwd>()
    }

    async fn run(&self, _ctx: ToolCallContext, _args: Empty) -> Result<Unit, ToolError> {
        Ok(Unit {})
    }
}

#[test]
fn should_list_respects_context_extensions() {
    let tool = CwdGatedTool;
    let mut ctx = ListToolsContext::new();
    assert!(!ToolDyn::should_list(&tool, &ctx));
    ctx.extensions.insert(Cwd(PathBuf::from("/tmp")));
    assert!(ToolDyn::should_list(&tool, &ctx));
}
