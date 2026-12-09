//! Layer 0 zero-IO shared protocol primitives for the Nofy ecosystem.
//!
//! This crate is strictly pure data and contract definitions: zero `tokio`,
//! zero networking, zero runtime, and zero filesystem IO. All upper layers
//! (`nofy-agent-host`, `nofy-agent-client`, `nofy-server`, `nofy-cli`) depend
//! downward on `nofy-protocol`.

pub mod discovery;
pub mod errors;
pub mod exact_u64;

pub use discovery::{
    AuthenticationSpec, CommandsSpec, CompatibilitySpec, EventsSpec, HTTP_CLIENT_PROTOCOL_JSON,
    ProtocolSpec, SchemasSpec, SessionsSpec, WorkspaceChangesSpec, client_protocol_spec,
    client_protocol_value,
};
pub use errors::{ERROR_CODES, ErrorCode, ErrorCodeSpec, ErrorOrigin, lookup_error_code};
pub use exact_u64::{ExactU64, ExactU64Error};

/// Kernel operation contract protocol identifier (Wave 3a baseline; switches to v2 in Wave 4).
pub const KERNEL_PROTOCOL_V1: &str = "nofy.kernel/v1";
/// Client HTTP/SSE discovery contract identifier.
pub const CLIENT_PROTOCOL_V1: &str = "nofy.client/v1";
/// Canonical single-track deployment envelope format.
pub const DEPLOYMENT_FORMAT_V2: &str = "nofy.deployment/v2";
/// Runtime module inventory protocol identifier.
pub const RUNTIME_PROTOCOL_V1: &str = "nofy.runtime/v1";
/// Exact event page envelope protocol identifier.
pub const EVENTS_PROTOCOL_V1: &str = "nofy.events/v1";
/// Exact single event carrier protocol identifier.
pub const EVENT_PROTOCOL_V1: &str = "nofy.event/v1";
/// Session control protocol identifier.
pub const SESSION_CONTROL_PROTOCOL_V1: &str = "nofy.session-control/v1";
/// Development capabilities discovery protocol identifier.
pub const DEVELOPMENT_CAPABILITIES_PROTOCOL_V1: &str = "nofy.development-capabilities/v1";
/// Current contract revision string.
pub const CONTRACT_REVISION: &str = "0.7";
