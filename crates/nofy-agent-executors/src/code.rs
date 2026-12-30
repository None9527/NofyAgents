//! Native context planning and optional isolated pure-JSON script execution.
//! The native policy and executor contracts do not depend on an interpreter.
mod context;
mod execution;
#[cfg(feature = "rhai")]
mod rhai;
#[cfg(feature = "rhai")]
mod session;
#[cfg(feature = "rhai")]
mod tool;
pub use context::ContextPolicyFactory;
pub use execution::{Executor, Request, Trusted};
#[cfg(feature = "rhai")]
pub use session::SessionPolicyFactory;
#[cfg(feature = "rhai")]
pub use tool::RhaiToolFactory;

// The legacy source path is explicitly unsupported in a native-only build.
// Keeping this narrow boundary preserves one ContextPolicyFactory and its
// frozen config contract rather than introducing a parallel native factory.
#[cfg(not(feature = "rhai"))]
mod rhai {
    use nofy_tool::runtime::ToolError;
    use serde_json::Value;
    use tokio_util::sync::CancellationToken;

    pub(super) fn validate(_: &str, _: u64) -> Result<(), String> {
        Err("script context requires enabling the rhai feature".into())
    }

    pub(super) fn run(
        _: &str,
        _: Value,
        _: u64,
        _: u64,
        _: usize,
        _: usize,
        _: CancellationToken,
    ) -> Result<Value, ToolError> {
        Err(crate::tool_error(
            "script_unavailable",
            "script execution requires enabling the rhai feature",
        ))
    }
}
