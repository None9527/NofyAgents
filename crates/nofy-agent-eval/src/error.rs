//! Structured error types and canonical `HostError` conversions for `nofy-agent-eval`.

use nofy_agent_host::HostError;
use nofy_protocol::ErrorCode;
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("invalid evaluation request: {0}")]
    Invalid(String),
    #[error("evaluation resource not found: {0}")]
    NotFound(String),
    #[error("evaluation conflict: {0}")]
    Conflict(String),
    #[error("evaluation storage unavailable: {0}")]
    Storage(String),
    #[error("evaluation execution unavailable: {0}")]
    Unavailable(String),
    #[error("isolation unavailable: {0}")]
    IsolationUnavailable(String),
    #[error("verifier tamper detected: {0}")]
    VerifierTamper(String),
    #[error("evaluation cancelled")]
    Cancelled,
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Runtime(#[from] nofy_agent_runtime::Error),
    #[error(transparent)]
    Control(#[from] nofy_agent_runtime::control::ControlError),
}

pub type Result<T> = std::result::Result<T, EvalError>;

impl EvalError {
    pub fn into_host_error(self) -> HostError {
        match self {
            Self::Invalid(msg) => HostError::Invalid(msg),
            Self::NotFound(msg) => {
                nofy_agent_host::extension::structured_error(ErrorCode::NotFound, msg, Value::Null)
            }
            Self::Conflict(msg) => {
                nofy_agent_host::extension::structured_error(ErrorCode::Conflict, msg, Value::Null)
            }
            Self::Storage(msg) | Self::Unavailable(msg) => HostError::Unavailable(msg),
            Self::IsolationUnavailable(msg) => nofy_agent_host::extension::structured_error(
                ErrorCode::Unavailable,
                msg,
                json!({ "reason": "isolation_unavailable" }),
            ),
            Self::VerifierTamper(msg) => nofy_agent_host::extension::structured_error(
                ErrorCode::PolicyRejected,
                msg,
                json!({ "reason": "verifier_tamper_rejected" }),
            ),
            Self::Cancelled => nofy_agent_host::extension::structured_error(
                ErrorCode::Cancelled,
                "evaluation cancelled",
                Value::Null,
            ),
            Self::Host(err) => err,
            Self::Runtime(err) => HostError::Runtime(err),
            Self::Control(err) => HostError::Control(err),
        }
    }
}
