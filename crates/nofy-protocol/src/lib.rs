//! Layer 0 zero-IO shared protocol primitives and single Code-First contract
//! source for the Nofy ecosystem (`nofy.kernel/v2`).
//!
//! This crate is strictly pure data and contract definitions: zero `tokio`,
//! zero networking, zero runtime, and zero filesystem IO. All upper layers
//! (`nofy-agent-host`, `nofy-agent-eval`, `nofy-agent-client`, `nofy-server`,
//! `nofy-cli`) depend downward on `nofy-protocol`.

pub mod discovery;
pub mod dto;
pub mod errors;
pub mod exact_u64;
pub mod operations;
pub mod toolset;

pub use discovery::{
    AuthenticationSpec, EventsSpec, ProtocolSpec, SemanticsSpec, WorkspaceChangesSpec,
    discovery_catalog, kernel_protocol_spec, kernel_protocol_value,
};
pub use dto::{
    ApprovalScopeDto, CredentialDeleteInput, CredentialListInput, CredentialPutInput,
    CredentialValueFrom, DescribeInput, Envelope, EnvelopeError, EnvelopeStatus,
    EvalApprovalPolicy, EvalInspectInput, EvalRunInput, FileEncodingDto, GateAbortInput,
    GatePromoteInput, GateStatusInput, JsonAny, JsonObject, ModuleRefDto, OperationOutput,
    PackageAdminAction, PackageAdminInput, PackageCoord, PackageInitInput, PackageInspectInput,
    PackageListInput, PackagePublishInput, PackageRepoManageInput, PackageReposInput,
    PackageTemplateKind, PatchOp, PatchOpList, PinModeDto, PolicyInspectInput, PolicyInspectMode,
    PolicyRevokeInput, PolicySelectionDto, ProgramKindDto, ProjectCreateInput, ProjectDeleteInput,
    ProjectExportFormat, ProjectExportInput, ProjectInspectInput, ProjectListInput,
    ProjectPatchInput, ReconcileKind, ReleaseCheckInput, ReleaseCheckMode, ReleaseDeployInput,
    ReleaseDeployMode, ReleaseInspectInput, ReleaseInspectView, ReleaseListInput, ReleaseListView,
    ReleaseSource, RepoManageAction, ResourceApplyInput, ResourceInspectInput, RunControlAction,
    RunControlInput, RunInputKind, RunInputRequest, RunInspectInput, RunInspectView, RunListInput,
    RunScope, RunStartInput, RunWaitInput, RunWaitMode, SchemaInput, SessionBranchInput,
    SessionInspectInput, SessionInspectView, SessionListInput, SessionMutateAction,
    SessionMutateInput, SessionSendInput, TerminalActionKind, TerminalOpInput,
};
pub use errors::{ERROR_CODES, ErrorCode, ErrorCodeSpec, ErrorOrigin, lookup_error_code};
pub use exact_u64::{ExactU64, ExactU64Error};
pub use operations::{
    OPERATIONS, OperationExport, OperationSpec, SSE_STREAMS, SseStreamSpec, capability_name,
    compact_schema, contract_document, envelope_schema, lookup_cli_path, lookup_mcp_tool,
    lookup_operation, operations_for_mask,
};
pub use toolset::{
    CAP_BUILD, CAP_EVAL, CAP_FULL, CAP_META, CAP_OPS, CAP_RUN, ToolsetMask, ToolsetParseError,
};

/// Canonical single-track kernel operation and discovery protocol identifier (`nofy.kernel/v2`).
pub const KERNEL_PROTOCOL_V2: &str = "nofy.kernel/v2";
/// Canonical single-track contract revision (`"2.0"`).
pub const CONTRACT_REVISION: &str = "2.0";
/// Canonical single-track deployment envelope format.
pub const DEPLOYMENT_FORMAT_V2: &str = "nofy.deployment/v2";
