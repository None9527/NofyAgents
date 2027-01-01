//! Canonical Nofy error code vocabulary with HTTP status and CLI exit-code mappings.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Component layer that may originate an error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorOrigin {
    Kernel,
    Adapter,
    Both,
}

impl ErrorOrigin {
    /// Canonical lowercase string representation matching the operation contract.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kernel => "kernel",
            Self::Adapter => "adapter",
            Self::Both => "both",
        }
    }
}

/// Canonical error codes shared across kernel HTTP responses, clients, MCP, and CLI exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Invalid,
    Incomplete,
    PolicyInvalid,
    PolicyRejected,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    RuntimeConflict,
    SessionClosed,
    SessionArchived,
    SessionBusy,
    Busy,
    Unavailable,
    StorageFault,
    ResultUnconfirmed,
    LocalInput,
    LocalIo,
    UnsupportedProtocol,
    UnsupportedOperation,
    HttpError,
    Cancelled,
}

/// Static contract metadata for one canonical error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorCodeSpec {
    pub code: &'static str,
    pub error: ErrorCode,
    pub origin: ErrorOrigin,
    pub http_status: &'static [u16],
    pub exit_code: i32,
    pub retryable: bool,
    pub meaning: &'static str,
}

impl ErrorCodeSpec {
    /// Canonical lowercase string for `origin` (`"kernel"`, `"adapter"`, or `"both"`).
    pub const fn origin_str(&self) -> &'static str {
        self.origin.as_str()
    }
}

const SPEC_INVALID: ErrorCodeSpec = ErrorCodeSpec {
    code: "invalid",
    error: ErrorCode::Invalid,
    origin: ErrorOrigin::Kernel,
    http_status: &[400, 405, 413, 415, 422],
    exit_code: 2,
    retryable: false,
    meaning: "The request cannot succeed as written: a field is missing or malformed, or the body is not what the endpoint takes. details.reason names the class.",
};
const SPEC_INCOMPLETE: ErrorCodeSpec = ErrorCodeSpec {
    code: "incomplete",
    error: ErrorCode::Incomplete,
    origin: ErrorOrigin::Kernel,
    http_status: &[422],
    exit_code: 2,
    retryable: false,
    meaning: "The Agent source still has empty required slots; fill them before building or publishing.",
};
const SPEC_POLICY_INVALID: ErrorCodeSpec = ErrorCodeSpec {
    code: "policy_invalid",
    error: ErrorCode::PolicyInvalid,
    origin: ErrorOrigin::Kernel,
    http_status: &[422],
    exit_code: 2,
    retryable: false,
    meaning: "A session policy document does not satisfy the policy schema.",
};
const SPEC_POLICY_REJECTED: ErrorCodeSpec = ErrorCodeSpec {
    code: "policy_rejected",
    error: ErrorCode::PolicyRejected,
    origin: ErrorOrigin::Kernel,
    http_status: &[422],
    exit_code: 2,
    retryable: false,
    meaning: "The session policy refused this input.",
};
const SPEC_UNAUTHORIZED: ErrorCodeSpec = ErrorCodeSpec {
    code: "unauthorized",
    error: ErrorCode::Unauthorized,
    origin: ErrorOrigin::Kernel,
    http_status: &[401],
    exit_code: 3,
    retryable: false,
    meaning: "No access token was sent, or the kernel did not accept it.",
};
const SPEC_FORBIDDEN: ErrorCodeSpec = ErrorCodeSpec {
    code: "forbidden",
    error: ErrorCode::Forbidden,
    origin: ErrorOrigin::Kernel,
    http_status: &[403],
    exit_code: 3,
    retryable: false,
    meaning: "The token is valid but lacks the scope this operation needs.",
};
const SPEC_NOT_FOUND: ErrorCodeSpec = ErrorCodeSpec {
    code: "not_found",
    error: ErrorCode::NotFound,
    origin: ErrorOrigin::Kernel,
    http_status: &[404],
    exit_code: 5,
    retryable: false,
    meaning: "The named resource or endpoint does not exist.",
};
const SPEC_CONFLICT: ErrorCodeSpec = ErrorCodeSpec {
    code: "conflict",
    error: ErrorCode::Conflict,
    origin: ErrorOrigin::Kernel,
    http_status: &[409],
    exit_code: 4,
    retryable: false,
    meaning: "The expected revision or command identity no longer matches; read the current state, then decide again.",
};
const SPEC_RUNTIME_CONFLICT: ErrorCodeSpec = ErrorCodeSpec {
    code: "runtime_conflict",
    error: ErrorCode::RuntimeConflict,
    origin: ErrorOrigin::Kernel,
    http_status: &[409],
    exit_code: 4,
    retryable: false,
    meaning: "The runtime state conflicts with this request.",
};
const SPEC_SESSION_CLOSED: ErrorCodeSpec = ErrorCodeSpec {
    code: "session_closed",
    error: ErrorCode::SessionClosed,
    origin: ErrorOrigin::Kernel,
    http_status: &[409],
    exit_code: 4,
    retryable: false,
    meaning: "The session is closed; reopen it first.",
};
const SPEC_SESSION_ARCHIVED: ErrorCodeSpec = ErrorCodeSpec {
    code: "session_archived",
    error: ErrorCode::SessionArchived,
    origin: ErrorOrigin::Kernel,
    http_status: &[409],
    exit_code: 4,
    retryable: false,
    meaning: "The session is archived; unarchive it first.",
};
const SPEC_SESSION_BUSY: ErrorCodeSpec = ErrorCodeSpec {
    code: "session_busy",
    error: ErrorCode::SessionBusy,
    origin: ErrorOrigin::Kernel,
    http_status: &[409],
    exit_code: 4,
    retryable: false,
    meaning: "The session has unfinished or queued work; try again when it settles.",
};
const SPEC_BUSY: ErrorCodeSpec = ErrorCodeSpec {
    code: "busy",
    error: ErrorCode::Busy,
    origin: ErrorOrigin::Kernel,
    http_status: &[503],
    exit_code: 6,
    retryable: true,
    meaning: "The kernel is momentarily at capacity; retry later with the same ids.",
};
const SPEC_UNAVAILABLE: ErrorCodeSpec = ErrorCodeSpec {
    code: "unavailable",
    error: ErrorCode::Unavailable,
    origin: ErrorOrigin::Kernel,
    http_status: &[503],
    exit_code: 6,
    retryable: true,
    meaning: "The kernel or its store cannot serve the request now; a retry with the same ids is safe.",
};
const SPEC_STORAGE_FAULT: ErrorCodeSpec = ErrorCodeSpec {
    code: "storage_fault",
    error: ErrorCode::StorageFault,
    origin: ErrorOrigin::Kernel,
    http_status: &[500],
    exit_code: 6,
    retryable: false,
    meaning: "The kernel detected a storage fault that requires diagnosis; do not treat it as a revision conflict or blindly retry.",
};
const SPEC_RESULT_UNCONFIRMED: ErrorCodeSpec = ErrorCodeSpec {
    code: "result_unconfirmed",
    error: ErrorCode::ResultUnconfirmed,
    origin: ErrorOrigin::Both,
    http_status: &[500, 503],
    exit_code: 6,
    retryable: false,
    meaning: "The write may or may not have happened. Inspect it by its original ids before retrying; never resend under a new id.",
};
const SPEC_LOCAL_INPUT: ErrorCodeSpec = ErrorCodeSpec {
    code: "local_input",
    error: ErrorCode::LocalInput,
    origin: ErrorOrigin::Adapter,
    http_status: &[],
    exit_code: 2,
    retryable: false,
    meaning: "The input was rejected locally, before reaching the kernel.",
};
const SPEC_LOCAL_IO: ErrorCodeSpec = ErrorCodeSpec {
    code: "local_io",
    error: ErrorCode::LocalIo,
    origin: ErrorOrigin::Adapter,
    http_status: &[],
    exit_code: 9,
    retryable: false,
    meaning: "A local file could not be read or written.",
};
const SPEC_UNSUPPORTED_PROTOCOL: ErrorCodeSpec = ErrorCodeSpec {
    code: "unsupported_protocol",
    error: ErrorCode::UnsupportedProtocol,
    origin: ErrorOrigin::Adapter,
    http_status: &[],
    exit_code: 10,
    retryable: false,
    meaning: "The kernel speaks a protocol or response shape this client does not.",
};
const SPEC_UNSUPPORTED_OPERATION: ErrorCodeSpec = ErrorCodeSpec {
    code: "unsupported_operation",
    error: ErrorCode::UnsupportedOperation,
    origin: ErrorOrigin::Adapter,
    http_status: &[],
    exit_code: 10,
    retryable: false,
    meaning: "The kernel or this client does not offer the operation.",
};
const SPEC_HTTP_ERROR: ErrorCodeSpec = ErrorCodeSpec {
    code: "http_error",
    error: ErrorCode::HttpError,
    origin: ErrorOrigin::Adapter,
    http_status: &[],
    exit_code: 6,
    retryable: false,
    meaning: "The kernel answered with an HTTP failure that carries no recognizable error body.",
};
const SPEC_CANCELLED: ErrorCodeSpec = ErrorCodeSpec {
    code: "cancelled",
    error: ErrorCode::Cancelled,
    origin: ErrorOrigin::Adapter,
    http_status: &[],
    exit_code: 130,
    retryable: false,
    meaning: "The command was interrupted.",
};

/// Complete, authoritative error vocabulary shared by every layer of Nofy.
pub const ERROR_CODES: &[ErrorCodeSpec] = &[
    SPEC_INVALID,
    SPEC_INCOMPLETE,
    SPEC_POLICY_INVALID,
    SPEC_POLICY_REJECTED,
    SPEC_UNAUTHORIZED,
    SPEC_FORBIDDEN,
    SPEC_NOT_FOUND,
    SPEC_CONFLICT,
    SPEC_RUNTIME_CONFLICT,
    SPEC_SESSION_CLOSED,
    SPEC_SESSION_ARCHIVED,
    SPEC_SESSION_BUSY,
    SPEC_BUSY,
    SPEC_UNAVAILABLE,
    SPEC_STORAGE_FAULT,
    SPEC_RESULT_UNCONFIRMED,
    SPEC_LOCAL_INPUT,
    SPEC_LOCAL_IO,
    SPEC_UNSUPPORTED_PROTOCOL,
    SPEC_UNSUPPORTED_OPERATION,
    SPEC_HTTP_ERROR,
    SPEC_CANCELLED,
];

/// Look up an error code's canonical specification by its wire string.
pub fn lookup_error_code(code: &str) -> Option<&'static ErrorCodeSpec> {
    ERROR_CODES.iter().find(|entry| entry.code == code)
}

impl ErrorCode {
    /// Parse a wire error code string into an [`ErrorCode`].
    pub fn from_code(code: &str) -> Option<Self> {
        lookup_error_code(code).map(|spec| spec.error)
    }

    /// Return the static [`ErrorCodeSpec`] entry for this code.
    pub const fn spec(self) -> &'static ErrorCodeSpec {
        match self {
            Self::Invalid => &SPEC_INVALID,
            Self::Incomplete => &SPEC_INCOMPLETE,
            Self::PolicyInvalid => &SPEC_POLICY_INVALID,
            Self::PolicyRejected => &SPEC_POLICY_REJECTED,
            Self::Unauthorized => &SPEC_UNAUTHORIZED,
            Self::Forbidden => &SPEC_FORBIDDEN,
            Self::NotFound => &SPEC_NOT_FOUND,
            Self::Conflict => &SPEC_CONFLICT,
            Self::RuntimeConflict => &SPEC_RUNTIME_CONFLICT,
            Self::SessionClosed => &SPEC_SESSION_CLOSED,
            Self::SessionArchived => &SPEC_SESSION_ARCHIVED,
            Self::SessionBusy => &SPEC_SESSION_BUSY,
            Self::Busy => &SPEC_BUSY,
            Self::Unavailable => &SPEC_UNAVAILABLE,
            Self::StorageFault => &SPEC_STORAGE_FAULT,
            Self::ResultUnconfirmed => &SPEC_RESULT_UNCONFIRMED,
            Self::LocalInput => &SPEC_LOCAL_INPUT,
            Self::LocalIo => &SPEC_LOCAL_IO,
            Self::UnsupportedProtocol => &SPEC_UNSUPPORTED_PROTOCOL,
            Self::UnsupportedOperation => &SPEC_UNSUPPORTED_OPERATION,
            Self::HttpError => &SPEC_HTTP_ERROR,
            Self::Cancelled => &SPEC_CANCELLED,
        }
    }

    /// Wire code string.
    pub const fn as_str(self) -> &'static str {
        self.spec().code
    }

    /// Primary HTTP status code for kernel-originating errors, or `None` for adapter-only errors.
    pub const fn primary_http_status(self) -> Option<u16> {
        match self {
            Self::Invalid | Self::Incomplete | Self::PolicyInvalid | Self::PolicyRejected => {
                Some(422)
            }
            Self::Unauthorized => Some(401),
            Self::Forbidden => Some(403),
            Self::NotFound => Some(404),
            Self::Conflict
            | Self::RuntimeConflict
            | Self::SessionClosed
            | Self::SessionArchived
            | Self::SessionBusy => Some(409),
            Self::Busy | Self::Unavailable | Self::ResultUnconfirmed => Some(503),
            Self::StorageFault => Some(500),
            Self::LocalInput
            | Self::LocalIo
            | Self::UnsupportedProtocol
            | Self::UnsupportedOperation
            | Self::HttpError
            | Self::Cancelled => None,
        }
    }

    /// CLI exit code associated with this error.
    pub const fn exit_code(self) -> i32 {
        self.spec().exit_code
    }

    /// Whether retrying the exact same command id is safe.
    pub const fn retryable(self) -> bool {
        self.spec().retryable
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn error_code_table_is_unique_and_consistent() {
        let mut seen = BTreeSet::new();
        for entry in ERROR_CODES {
            assert!(seen.insert(entry.code), "duplicate code {}", entry.code);
            assert_eq!(entry.error.as_str(), entry.code);
            assert_eq!(ErrorCode::from_code(entry.code), Some(entry.error));
            assert_eq!(entry.error.spec(), entry);
            let has_http = !entry.http_status.is_empty();
            assert_eq!(
                has_http,
                entry.origin != ErrorOrigin::Adapter,
                "origin/http_status mismatch for {}",
                entry.code
            );
            if let Some(primary) = entry.error.primary_http_status() {
                assert!(
                    entry.http_status.contains(&primary),
                    "primary HTTP status {primary} not in {:?} for {}",
                    entry.http_status,
                    entry.code
                );
            }
            assert!(!entry.meaning.is_empty());
        }
        assert_eq!(ERROR_CODES.len(), 22);
        let storage = ErrorCode::StorageFault;
        assert_eq!(storage.primary_http_status(), Some(500));
        assert_eq!(storage.exit_code(), 6);
        assert!(!storage.retryable());
    }
}
