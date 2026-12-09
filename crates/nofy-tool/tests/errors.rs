use std::error::Error;

use nofy_tool::protocol::ToolId;
use nofy_tool::runtime::{ToolError, ToolErrorKind};
use serde_json::json;

#[test]
fn tool_error_constructors_and_serialization() {
    let tid = ToolId::new("calc").unwrap();
    let err = ToolError::timeout(tid.clone(), "exceeded budget")
        .with_source(anyhow::anyhow!("inner timeout"));

    assert_eq!(err.kind, ToolErrorKind::Timeout);
    assert_eq!(err.kind.as_str(), "timeout");
    assert_eq!(err.to_string(), "exceeded budget");
    assert!(err.source().is_some());
    assert_eq!(err.details, Some(json!({"tool_id": "calc"})));

    let encoded = serde_json::to_string(&err).unwrap();
    let decoded: ToolError = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.kind, ToolErrorKind::Timeout);
    assert_eq!(decoded.detail, "exceeded budget");
    assert!(decoded.source().is_none());

    let custom = ToolError::custom("my_code", "custom failure");
    assert_eq!(custom.kind, ToolErrorKind::Custom);
    assert_eq!(custom.details, Some(json!({"code": "my_code"})));
}
