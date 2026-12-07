//! Structured error types returned by tool execution.

use std::fmt;

use nofy_tool_protocol::ToolId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Category tag describing why a tool invocation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ToolErrorKind {
    NotImplemented,
    InvalidArguments,
    NotFound,
    PermissionDenied,
    Unauthorized,
    Timeout,
    Cancelled,
    RateLimited,
    ServiceUnavailable,
    NetworkError,
    Execution,
    TerminalError,
    Custom,
}

impl ToolErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotImplemented => "not_implemented",
            Self::InvalidArguments => "invalid_arguments",
            Self::NotFound => "not_found",
            Self::PermissionDenied => "permission_denied",
            Self::Unauthorized => "unauthorized",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::RateLimited => "rate_limited",
            Self::ServiceUnavailable => "service_unavailable",
            Self::NetworkError => "network_error",
            Self::Execution => "execution",
            Self::TerminalError => "terminal_error",
            Self::Custom => "custom",
        }
    }
}

/// Serializable error returned by tools and dispatchers.
#[derive(Serialize, Deserialize)]
pub struct ToolError {
    pub kind: ToolErrorKind,
    pub detail: String,
    #[serde(skip)]
    source: Option<anyhow::Error>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl fmt::Debug for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("ToolError");
        builder
            .field("kind", &self.kind)
            .field("detail", &self.detail);
        if let Some(source) = &self.source {
            builder.field("source", &format!("{source:#}"));
        }
        if let Some(details) = &self.details {
            builder.field("details", details);
        }
        builder.finish()
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for ToolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|err| err.as_ref() as &_)
    }
}

impl ToolError {
    pub fn new(kind: ToolErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            source: None,
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn with_source(mut self, source: impl Into<anyhow::Error>) -> Self {
        self.source = Some(source.into());
        self
    }

    pub fn not_implemented(detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::NotImplemented, detail)
    }

    pub fn invalid_arguments(detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::InvalidArguments, detail)
    }

    pub fn not_found(tool_id: ToolId, detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::NotFound, detail)
            .with_details(json!({ "tool_id": tool_id.as_str() }))
    }

    pub fn permission_denied(detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::PermissionDenied, detail)
    }

    pub fn unauthorized(detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::Unauthorized, detail)
    }

    pub fn timeout(tool_id: ToolId, detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::Timeout, detail)
            .with_details(json!({ "tool_id": tool_id.as_str() }))
    }

    pub fn cancelled(tool_id: ToolId, detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::Cancelled, detail)
            .with_details(json!({ "tool_id": tool_id.as_str() }))
    }

    pub fn execution(tool_id: ToolId, detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::Execution, detail)
            .with_details(json!({ "tool_id": tool_id.as_str() }))
    }

    pub fn custom(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::Custom, detail).with_details(json!({ "code": code.into() }))
    }
}

impl From<serde_json::Error> for ToolError {
    fn from(err: serde_json::Error) -> Self {
        Self::invalid_arguments(err.to_string())
    }
}
