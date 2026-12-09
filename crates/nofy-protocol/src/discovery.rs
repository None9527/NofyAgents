//! Typed HTTP/SSE client protocol discovery specification (`GET /api/v1/protocol`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Single-source embedded JSON document served by `GET /api/v1/protocol`.
pub const HTTP_CLIENT_PROTOCOL_JSON: &str = include_str!("../contracts/http-client.json");

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuthenticationSpec {
    pub scheme: String,
    pub header: String,
    pub token_in_url: bool,
    pub access: String,
    pub scope_authority: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsQueryDefaults {
    pub encoding: String,
    pub after: String,
    pub limit: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsSpec {
    pub protocol: String,
    pub event_protocol: String,
    pub page: String,
    pub stream: String,
    pub query: EventsQueryDefaults,
    pub limit_max: u64,
    pub cursor_type: String,
    pub cursor_max: String,
    pub ordering: String,
    pub resume_header: String,
    pub resume_header_precedence: bool,
    pub resume_exclusive: bool,
    pub sse_event: String,
    pub sse_error_event: String,
    pub heartbeat_seconds: u64,
    pub delivery: String,
    pub empty_page_cursor: String,
    pub terminal_state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SchemasSpec {
    pub event: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionsSpec {
    pub list: String,
    pub inspect: String,
    pub start: String,
    pub turn: String,
    pub turn_binding: String,
    pub command_receipt: String,
    pub capabilities: String,
    pub revision_type: String,
    pub command_phases: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceChangesSpec {
    pub stream: String,
    pub sse_event: String,
    pub topics: Vec<String>,
    pub reconnect: String,
    pub scope: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandsSpec {
    pub writes_auto_retry: bool,
    pub stable_identity_required: bool,
    pub same_identity_changed_payload: String,
    pub uncertain_delivery: String,
    pub receipt_is_execution_completion: bool,
    pub run_status: String,
    pub managed_action_receipt: String,
    pub approvals: String,
    pub approval_default_scope: String,
    pub identity_scope: String,
    pub guarded_replays: Vec<String>,
    pub approval_resume: String,
    pub input_receipt: String,
    pub input_receipt_query: Vec<String>,
    pub input_receipt_scope: String,
    pub input_receipt_response: String,
    pub input_receipt_not_found: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CompatibilitySpec {
    pub default_event_encoding: String,
    pub exact_encoding: String,
    pub unknown_runtime_event: String,
    pub native_json: String,
}

/// Complete client discovery contract returned by `GET /api/v1/protocol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolSpec {
    pub protocol: String,
    pub kernel_protocol: String,
    pub transports: Vec<String>,
    pub authentication: AuthenticationSpec,
    pub events: EventsSpec,
    pub schemas: SchemasSpec,
    pub sessions: SessionsSpec,
    pub workspace_changes: WorkspaceChangesSpec,
    pub commands: CommandsSpec,
    pub compatibility: CompatibilitySpec,
}

/// Parse the embedded client protocol discovery specification into [`ProtocolSpec`].
pub fn client_protocol_spec() -> Result<ProtocolSpec, serde_json::Error> {
    serde_json::from_str(HTTP_CLIENT_PROTOCOL_JSON)
}

/// Parse the embedded client protocol discovery specification into a raw JSON [`Value`].
pub fn client_protocol_value() -> Result<Value, serde_json::Error> {
    serde_json::from_str(HTTP_CLIENT_PROTOCOL_JSON)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CLIENT_PROTOCOL_V1, KERNEL_PROTOCOL_V1};

    #[test]
    fn embedded_client_protocol_parses_cleanly_and_matches_constants() {
        let spec = client_protocol_spec().unwrap();
        assert_eq!(spec.protocol, CLIENT_PROTOCOL_V1);
        assert_eq!(spec.kernel_protocol, KERNEL_PROTOCOL_V1);
        assert_eq!(spec.transports, vec!["http-sse"]);
        assert_eq!(spec.events.query.encoding, "exact");
        assert_eq!(spec.events.cursor_max, i64::MAX.to_string());
        assert!(!spec.authentication.token_in_url);

        let raw = client_protocol_value().unwrap();
        let roundtrip = serde_json::to_value(&spec).unwrap();
        assert_eq!(roundtrip, raw);
    }
}
