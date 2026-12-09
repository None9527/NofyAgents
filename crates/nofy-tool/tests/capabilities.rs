use nofy_tool::protocol::{StreamingSpec, ToolCapabilities, ToolScope};
use serde_json::json;

#[test]
fn capabilities_default_and_roundtrip() {
    let empty: ToolCapabilities = serde_json::from_value(json!({})).unwrap();
    assert_eq!(empty, ToolCapabilities::default());
    assert_eq!(
        serde_json::to_value(&empty).unwrap(),
        json!({"supports_cancel": false, "is_read_only": false})
    );

    let full = ToolCapabilities {
        streaming: Some(StreamingSpec {
            subkind: "delta".into(),
            max_delta_bytes: Some(1024),
        }),
        supports_cancel: true,
        max_concurrency: Some(4),
        is_read_only: false,
        behavior_version: Some("v1".into()),
        max_frame_bytes: Some(4096),
        timeout_ms: Some(3000),
        tool_scope: Some(ToolScope::Write),
    };
    let encoded = serde_json::to_value(&full).unwrap();
    assert_eq!(encoded["tool_scope"], "write");
    assert_eq!(
        serde_json::from_value::<ToolCapabilities>(encoded).unwrap(),
        full
    );
    assert_eq!(
        serde_json::from_value::<ToolScope>(json!("read")).unwrap(),
        ToolScope::Read
    );
}

#[test]
fn unknown_capability_fields_fail_deserialization() {
    for payload in [
        json!({"unknown_flag": true}),
        json!({"supports_canel": true}),
        json!({"streaming": {"subkind": "delta", "extra": 1}}),
    ] {
        assert!(serde_json::from_value::<ToolCapabilities>(payload).is_err());
    }
}
