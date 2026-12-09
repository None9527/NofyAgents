use std::str::FromStr;

use nofy_tool::protocol::{IdError, ToolCallId, ToolId};

#[test]
fn tool_id_accepts_valid_shapes_and_rejects_malformed() {
    assert_eq!(ToolId::new("read_file").unwrap().as_str(), "read_file");
    assert_eq!(
        ToolId::from_str("fs:read-file_2").unwrap().as_str(),
        "fs:read-file_2"
    );
    assert_eq!(ToolId::new("").unwrap_err(), IdError::Empty);

    for bad in ["a:b:c", ":name", "ns:", "bad name", "ns/tool"] {
        assert_eq!(
            ToolId::new(bad).unwrap_err(),
            IdError::InvalidFormat { value: bad.into() }
        );
        let json = serde_json::to_string(bad).unwrap();
        assert!(serde_json::from_str::<ToolId>(&json).is_err());
    }
}

#[test]
fn tool_call_id_roundtrip_and_uuid_v7() {
    let generated = ToolCallId::new_v7();
    assert!(!generated.as_str().is_empty());
    let encoded = serde_json::to_string(&generated).unwrap();
    let decoded: ToolCallId = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, generated);

    assert_eq!(ToolCallId::new("").unwrap_err(), IdError::Empty);
    assert!(serde_json::from_str::<ToolCallId>(r#""""#).is_err());
}
