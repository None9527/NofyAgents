//! Code-First protocol discovery contract (`GET /api/v1/protocol`, `nofy.kernel/v2`).

use crate::{
    CONTRACT_REVISION, KERNEL_PROTOCOL_V2,
    operations::{OPERATIONS, OperationExport, SSE_STREAMS, SseStreamSpec},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuthenticationSpec {
    pub scheme: String,
    pub header: String,
    pub token_in_url: bool,
    pub scope_authority: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsSpec {
    pub stream: String,
    pub wait: String,
    pub limit_default: u64,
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
pub struct SemanticsSpec {
    pub revision_field: String,
    pub idempotency_field: String,
    pub explicit_revision_required_on: Vec<String>,
    pub optimistic_conflict_status: u16,
    pub approve_default_continue_run: bool,
    pub run_inspect_views: Vec<String>,
    pub single_track: bool,
}

/// Code-First `nofy.kernel/v2` protocol discovery contract returned by `GET /api/v1/protocol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolSpec {
    pub protocol: String,
    pub contract_revision: String,
    pub transports: Vec<String>,
    pub authentication: AuthenticationSpec,
    pub events: EventsSpec,
    pub workspace_changes: WorkspaceChangesSpec,
    pub semantics: SemanticsSpec,
}

/// Construct the canonical `nofy.kernel/v2` [`ProtocolSpec`] directly in Rust (zero JSON mirror).
pub fn kernel_protocol_spec() -> ProtocolSpec {
    let explicit_revision_required_on = OPERATIONS
        .iter()
        .filter(|op| op.requires_explicit_revision)
        .map(|op| op.operation.to_owned())
        .chain(std::iter::once("release.deploy(rollback=true)".to_owned()))
        .collect();

    ProtocolSpec {
        protocol: KERNEL_PROTOCOL_V2.to_owned(),
        contract_revision: CONTRACT_REVISION.to_owned(),
        transports: vec!["http-sse".to_owned()],
        authentication: AuthenticationSpec {
            scheme: "bearer".to_owned(),
            header: "Authorization".to_owned(),
            token_in_url: false,
            scope_authority: "kernel".to_owned(),
        },
        events: EventsSpec {
            stream: "/api/v1/runs/{id}/stream".to_owned(),
            wait: "/api/v1/runs/{id}/wait".to_owned(),
            limit_default: 100,
            limit_max: 1000,
            cursor_type: "decimal-string-u64".to_owned(),
            cursor_max: i64::MAX.to_string(),
            ordering: "strictly-increasing-per-root-run".to_owned(),
            resume_header: "Last-Event-ID".to_owned(),
            resume_header_precedence: true,
            resume_exclusive: true,
            sse_event: "runtime".to_owned(),
            sse_error_event: "error".to_owned(),
            heartbeat_seconds: 10,
            delivery: "at-least-once-deduplicate-by-cursor".to_owned(),
        },
        workspace_changes: WorkspaceChangesSpec {
            stream: "/api/v1/workspace/changes".to_owned(),
            sse_event: "workspace".to_owned(),
            topics: vec!["sessions".to_owned(), "runs".to_owned()],
            reconnect: "reconcile-authoritative-reads".to_owned(),
            scope: "workspace-invalidation".to_owned(),
        },
        semantics: SemanticsSpec {
            revision_field: "expected_revision".to_owned(),
            idempotency_field: "idempotency_key".to_owned(),
            explicit_revision_required_on,
            optimistic_conflict_status: 409,
            approve_default_continue_run: true,
            run_inspect_views: vec![
                "status".to_owned(),
                "result".to_owned(),
                "recovery".to_owned(),
            ],
            single_track: true,
        },
    }
}

/// Serialize the canonical `nofy.kernel/v2` [`ProtocolSpec`] to a JSON [`Value`].
pub fn kernel_protocol_value() -> Result<Value, serde_json::Error> {
    serde_json::to_value(kernel_protocol_spec())
}

/// Return exported operation specs and SSE streams for inclusion in discovery endpoints.
pub fn discovery_catalog() -> (Vec<OperationExport>, &'static [SseStreamSpec]) {
    (
        OPERATIONS
            .iter()
            .map(crate::OperationSpec::to_export)
            .collect(),
        SSE_STREAMS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_first_protocol_spec_matches_v2_constants_and_sse_streams() {
        let spec = kernel_protocol_spec();
        assert_eq!(spec.protocol, KERNEL_PROTOCOL_V2);
        assert_eq!(spec.contract_revision, CONTRACT_REVISION);
        assert_eq!(spec.transports, vec!["http-sse"]);
        assert_eq!(spec.events.stream, "/api/v1/runs/{id}/stream");
        assert_eq!(spec.workspace_changes.stream, "/api/v1/workspace/changes");
        assert_eq!(spec.events.cursor_max, i64::MAX.to_string());
        assert!(!spec.authentication.token_in_url);
        assert!(spec.semantics.single_track);
        assert!(spec.semantics.approve_default_continue_run);
        assert_eq!(
            spec.semantics.run_inspect_views,
            vec!["status", "result", "recovery"]
        );

        let val = kernel_protocol_value().unwrap();
        let roundtrip: ProtocolSpec = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip, spec);
    }
}
