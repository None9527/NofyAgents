//! Capability-mask visibility view driven directly by [`nofy_protocol::ToolsetMask`].

use crate::{
    Error, OperationSpec, Result, ToolsetMask, contract_document, lookup_operation, nearest,
    operations_for_mask,
};
use serde_json::{Value, json};

/// Operation visibility filter combining an orthogonal [`ToolsetMask`] and whether
/// CLI-only secret operations (`mcp_tool == None`) are excluded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperationView {
    mask: ToolsetMask,
    mcp: bool,
}

impl Default for OperationView {
    fn default() -> Self {
        Self::sdk(ToolsetMask::default())
    }
}

impl OperationView {
    /// Construct an SDK/CLI operation view for `mask` (includes CLI-only operations when enabled by `mask`).
    pub const fn sdk(mask: ToolsetMask) -> Self {
        Self { mask, mcp: false }
    }

    /// Construct an MCP operation view for `mask` (excludes CLI-only operations where `mcp_tool == None`).
    pub const fn mcp(mask: ToolsetMask) -> Self {
        Self { mask, mcp: true }
    }

    /// Return the underlying orthogonal [`ToolsetMask`].
    pub const fn mask(self) -> ToolsetMask {
        self.mask
    }

    /// Return `true` if this view restricts operations to MCP-exposed tools.
    pub const fn is_mcp(self) -> bool {
        self.mcp
    }

    /// Return `true` if `spec` is visible under this view.
    pub const fn allows(self, spec: &OperationSpec) -> bool {
        self.mask.allows_bit(spec.capability_bit) && (!self.mcp || spec.mcp_tool.is_some())
    }

    /// Iterate over all [`OperationSpec`] entries visible under this view.
    pub fn operations(self) -> impl Iterator<Item = &'static OperationSpec> {
        operations_for_mask(self.mask, self.mcp)
    }

    /// Look up `name` and verify it is allowed under this view.
    pub fn require(self, name: &str) -> Result<&'static OperationSpec> {
        if let Some(spec) = lookup_operation(name)
            && self.allows(spec)
        {
            return Ok(spec);
        }
        let suggestions = nearest(name, self.operations().map(|spec| spec.operation));
        let mut error = Error::new(
            "unsupported_operation",
            format!(
                "operation `{name}` is unavailable in the `{}` toolset",
                self.mask.canonical_name()
            ),
        );
        error.details = json!({
            "origin": "adapter",
            "toolset": self.mask.canonical_name(),
            "operation": name,
            "suggestions": suggestions,
        });
        Err(error)
    }

    /// Export the filtered `nofy.kernel/v2` contract document for this view.
    pub fn catalog(self) -> Value {
        let mut doc = contract_document(self.mask, false);
        if self.mcp
            && let Some(ops) = doc.get_mut("operations").and_then(Value::as_array_mut)
        {
            ops.retain(|entry| entry.get("mcp_tool").is_some_and(Value::is_string));
        }
        doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_filter_sdk_and_mcp_operations_without_leaking_cli_only_credentials() {
        let run_mcp: Vec<_> = OperationView::mcp(ToolsetMask::RUN).operations().collect();
        assert_eq!(run_mcp.len(), 13);
        assert!(run_mcp.iter().any(|op| op.operation == "session.send"));
        assert!(run_mcp.iter().any(|op| op.operation == "run.control"));
        assert!(!run_mcp.iter().any(|op| op.operation == "project.patch"));

        let combo = ToolsetMask::parse("run,build").unwrap();
        let combo_view = OperationView::sdk(combo);
        assert!(combo_view.require("session.send").is_ok());
        assert!(combo_view.require("project.patch").is_ok());
        assert!(combo_view.require("eval.run").is_err());

        let full_sdk: Vec<_> = OperationView::sdk(ToolsetMask::FULL).operations().collect();
        let full_mcp: Vec<_> = OperationView::mcp(ToolsetMask::FULL).operations().collect();
        assert_eq!(full_sdk.len(), 43);
        assert_eq!(full_mcp.len(), 41);
        assert!(
            OperationView::sdk(ToolsetMask::OPS)
                .require("credential.put")
                .is_ok()
        );
        assert!(
            OperationView::mcp(ToolsetMask::OPS)
                .require("credential.put")
                .is_err()
        );
        assert!(
            OperationView::mcp(ToolsetMask::FULL)
                .require("credential.delete")
                .is_err()
        );
    }
}
