//! Single Code-First registry of the 43 SDK / 41 MCP `nofy.kernel` operations
//! and 2 SSE streams.

use crate::{
    CONTRACT_REVISION, ERROR_CODES, KERNEL_PROTOCOL,
    dto::*,
    toolset::{CAP_BUILD, CAP_EVAL, CAP_META, CAP_OPS, CAP_RUN, ToolsetMask},
};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Static SSE stream declaration served by the kernel alongside operation routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SseStreamSpec {
    pub name: &'static str,
    pub http_method: &'static str,
    pub http_route: &'static str,
    pub sse_event: &'static str,
    pub required_scopes: &'static [&'static str],
    pub summary: &'static str,
}

/// Complete list of SSE streams in `nofy.kernel`.
pub const SSE_STREAMS: &[SseStreamSpec] = &[
    SseStreamSpec {
        name: "run.stream",
        http_method: "GET",
        http_route: "/api/v1/runs/{id}/stream",
        sse_event: "runtime",
        required_scopes: &["read"],
        summary: "Stream committed runtime events for a managed run over SSE.",
    },
    SseStreamSpec {
        name: "workspace.changes",
        http_method: "GET",
        http_route: "/api/v1/workspace/changes",
        sse_event: "workspace",
        required_scopes: &["read"],
        summary: "Stream coalesced workspace session/run invalidation notifications over SSE.",
    },
];

/// Authoritative Code-First specification for one `nofy.kernel` operation.
#[derive(Clone, Copy, Debug)]
pub struct OperationSpec {
    pub operation: &'static str,
    pub mcp_tool: Option<&'static str>,
    pub read_only: bool,
    pub idempotent: bool,
    pub requires_explicit_revision: bool,
    pub capability_bit: u8,
    pub required_scopes: &'static [&'static str],
    pub cli_path: &'static str,
    pub positional_args: &'static [&'static str],
    pub http_method: &'static str,
    pub http_route: &'static str,
    pub summary: &'static str,
    input_schema_fn: fn() -> Value,
}

impl OperationSpec {
    /// Compact JSON Schema for MCP `inputSchema` and local validation (no `$schema`,
    /// no redundant titles, no inlined `Source` trees).
    pub fn input_schema(&self) -> Value {
        (self.input_schema_fn)()
    }

    /// Full JSON Schema returned by `nofy schema --operation <op>` (expands detailed
    /// sub-schemas such as all 7 `PatchOp` variants for `project.patch`).
    pub fn detailed_input_schema(&self) -> Value {
        if self.operation == "project.patch" {
            let mut schema = self.input_schema();
            if let Some(ops_prop) = schema
                .as_object_mut()
                .and_then(|obj| obj.get_mut("properties"))
                .and_then(Value::as_object_mut)
                .and_then(|props| props.get_mut("ops"))
            {
                let patch_schema = compact_schema::<Vec<PatchOp>>();
                *ops_prop = patch_schema;
            }
            return schema;
        }
        self.input_schema()
    }

    /// Serializable summary object for `describe` and `nofy contract export`.
    pub fn to_export(&self) -> OperationExport {
        OperationExport {
            operation: self.operation.to_owned(),
            mcp_tool: self.mcp_tool.map(str::to_owned),
            read_only: self.read_only,
            idempotent: self.idempotent,
            requires_explicit_revision: self.requires_explicit_revision,
            capability: capability_name(self.capability_bit).to_owned(),
            capability_bit: self.capability_bit,
            required_scopes: self
                .required_scopes
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            cli_path: self.cli_path.to_owned(),
            positional_args: self
                .positional_args
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            http_method: self.http_method.to_owned(),
            http_route: self.http_route.to_owned(),
            summary: self.summary.to_owned(),
        }
    }
}

/// Serializable projection of [`OperationSpec`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationExport {
    pub operation: String,
    pub mcp_tool: Option<String>,
    pub read_only: bool,
    pub idempotent: bool,
    pub requires_explicit_revision: bool,
    pub capability: String,
    pub capability_bit: u8,
    pub required_scopes: Vec<String>,
    pub cli_path: String,
    pub positional_args: Vec<String>,
    pub http_method: String,
    pub http_route: String,
    pub summary: String,
}

/// Canonical capability group name for a `capability_bit`.
pub const fn capability_name(bit: u8) -> &'static str {
    match bit {
        CAP_META => "meta",
        CAP_RUN => "run",
        CAP_BUILD => "build",
        CAP_EVAL => "eval",
        CAP_OPS => "ops",
        _ => "unknown",
    }
}

/// Generate a compact JSON Schema object for `T` suitable for MCP `tools/list` and
/// local JSON Schema validation.
pub fn compact_schema<T: JsonSchema>() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.meta_schema = None;
    settings.inline_subschemas = true;
    let generator = settings.into_generator();
    let schema = generator.into_root_schema_for::<T>();
    let mut value = serde_json::to_value(schema).unwrap_or_else(|_| json!({"type": "object"}));
    prune_schema_bloat(&mut value, true, false);
    value
}

/// Shared unified response envelope JSON Schema published once at `nofy://schemas/envelope`.
pub fn envelope_schema() -> Value {
    compact_schema::<Envelope>()
}

fn prune_schema_bloat(value: &mut Value, is_root: bool, is_properties_map: bool) {
    match value {
        Value::Object(map) => {
            if is_properties_map {
                for child in map.values_mut() {
                    prune_schema_bloat(child, false, false);
                }
                return;
            }
            map.remove("$schema");
            map.remove("title");
            map.remove("format");
            // Simplify `{"type": ["T", "null"]}` to `{"type": "T"}` for optional fields so
            // gateways and MCP payloads stay concise and standard.
            if let Some(Value::Array(types)) = map.get("type")
                && types.len() == 2
                && types.iter().any(|t| t.as_str() == Some("null"))
                && let Some(primary) = types
                    .iter()
                    .find(|t| t.as_str() != Some("null"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            {
                map.insert("type".into(), Value::String(primary));
            }
            // Simplify `anyOf: [inner, {"type": "null"}]` emitted for optional enum/struct fields.
            if let Some(Value::Array(branches)) = map.get("anyOf")
                && branches.len() == 2
                && branches.iter().any(is_null_schema)
                && let Some(inner) = branches.iter().find(|b| !is_null_schema(b)).cloned()
            {
                map.remove("anyOf");
                if let Value::Object(inner_map) = inner {
                    for (k, v) in inner_map {
                        map.entry(k).or_insert(v);
                    }
                }
            }
            // Drop redundant ExactU64 verbose prose inside MCP schemas (pattern speaks for itself).
            if map.get("pattern").and_then(Value::as_str) == Some("^(0|[1-9][0-9]*)$") {
                map.remove("description");
            }
            // Drop `default: null` noise from optional fields.
            if map.get("default").is_some_and(Value::is_null) {
                map.remove("default");
            }
            // Ensure root object schema always carries `type: "object"` and `properties`.
            if is_root {
                map.entry("type".to_owned())
                    .or_insert_with(|| Value::String("object".to_owned()));
                if map.get("type").and_then(Value::as_str) == Some("object") {
                    map.entry("properties".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                }
            }
            for (k, child) in map.iter_mut() {
                let child_is_map = matches!(k.as_str(), "properties" | "$defs" | "definitions");
                prune_schema_bloat(child, false, child_is_map);
            }
        }
        Value::Array(items) => {
            for item in items {
                prune_schema_bloat(item, false, false);
            }
        }
        _ => {}
    }
}

fn is_null_schema(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        obj.len() == 1 && obj.get("type").and_then(Value::as_str) == Some("null")
    })
}

/// Complete, authoritative table of all 43 SDK operations (41 MCP tools + 2 CLI-only).
pub const OPERATIONS: &[OperationSpec] = &[
    // =========================================================================
    // meta (2)
    // =========================================================================
    OperationSpec {
        operation: "describe",
        mcp_tool: Some("nofy_describe"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_META,
        required_scopes: &["read"],
        cli_path: "describe",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/protocol",
        summary: "Describe kernel protocol, scopes, factories, extensions, and visible operations.",
        input_schema_fn: compact_schema::<DescribeInput>,
    },
    OperationSpec {
        operation: "schema",
        mcp_tool: Some("nofy_schema"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_META,
        required_scopes: &["read"],
        cli_path: "schema",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/schema",
        summary: "Inspect contract schema and guide for an operation, factory, preset, or package.",
        input_schema_fn: compact_schema::<SchemaInput>,
    },
    // =========================================================================
    // run: session (5) + run (6) = 11
    // =========================================================================
    OperationSpec {
        operation: "session.send",
        mcp_tool: Some("nofy_session_send"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["execute"],
        cli_path: "session send",
        positional_args: &["session_id"],
        http_method: "POST",
        http_route: "/api/v1/sessions/send",
        summary: "Start a new session or append a turn to an existing durable session.",
        input_schema_fn: compact_schema::<SessionSendInput>,
    },
    OperationSpec {
        operation: "session.list",
        mcp_tool: Some("nofy_session_list"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["read"],
        cli_path: "session list",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/sessions",
        summary: "List durable sessions with pagination and optional archived filter.",
        input_schema_fn: compact_schema::<SessionListInput>,
    },
    OperationSpec {
        operation: "session.inspect",
        mcp_tool: Some("nofy_session_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["read"],
        cli_path: "session inspect",
        positional_args: &["session_id"],
        http_method: "GET",
        http_route: "/api/v1/sessions/{id}",
        summary: "Inspect a session summary, turn history, branch tree, policy, or command receipt.",
        input_schema_fn: compact_schema::<SessionInspectInput>,
    },
    OperationSpec {
        operation: "session.branch",
        mcp_tool: Some("nofy_session_branch"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["execute"],
        cli_path: "session branch",
        positional_args: &["source_session_id"],
        http_method: "POST",
        http_route: "/api/v1/sessions/branch",
        summary: "Fork or rewind a closed session turn into a new independent session branch.",
        input_schema_fn: compact_schema::<SessionBranchInput>,
    },
    OperationSpec {
        operation: "session.mutate",
        mcp_tool: Some("nofy_session_mutate"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["execute"],
        cli_path: "session mutate",
        positional_args: &["session_id"],
        http_method: "POST",
        http_route: "/api/v1/sessions/{id}/mutate",
        summary: "Update session metadata, lifecycle state, policy, or release pin mode.",
        input_schema_fn: compact_schema::<SessionMutateInput>,
    },
    OperationSpec {
        operation: "run.start",
        mcp_tool: Some("nofy_run_start"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["execute"],
        cli_path: "run start",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/runs",
        summary: "Start a standalone, attached child, or session-scoped background run.",
        input_schema_fn: compact_schema::<RunStartInput>,
    },
    OperationSpec {
        operation: "run.list",
        mcp_tool: Some("nofy_run_list"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["read"],
        cli_path: "run list",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/runs",
        summary: "List managed runs, work tree nodes, or authorized child/background targets. For further attached tasks, pass the returned attached_next_cursor as after; inspect a task ID for its exact result.",
        input_schema_fn: compact_schema::<RunListInput>,
    },
    OperationSpec {
        operation: "run.inspect",
        mcp_tool: Some("nofy_run_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["read"],
        cli_path: "run inspect",
        positional_args: &["run_id"],
        http_method: "GET",
        http_route: "/api/v1/runs/{id}",
        summary: "Inspect bounded run status, terminal result, or short-ID recovery blockers.",
        input_schema_fn: compact_schema::<RunInspectInput>,
    },
    OperationSpec {
        operation: "run.wait",
        mcp_tool: Some("nofy_run_wait"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["read"],
        cli_path: "run wait",
        positional_args: &["run_id"],
        http_method: "GET",
        http_route: "/api/v1/runs/{id}/wait",
        summary: "Wait for run events, work-tree changes, or terminal settlement.",
        input_schema_fn: compact_schema::<RunWaitInput>,
    },
    OperationSpec {
        operation: "run.input",
        mcp_tool: Some("nofy_run_input"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["execute"],
        cli_path: "run input",
        positional_args: &["run_id"],
        http_method: "POST",
        http_route: "/api/v1/runs/{id}/inputs",
        summary: "Deliver durable steer, follow-up, or host-tool input to an active run.",
        input_schema_fn: compact_schema::<RunInputRequest>,
    },
    OperationSpec {
        operation: "run.control",
        mcp_tool: Some("nofy_run_control"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_RUN,
        required_scopes: &["execute"],
        cli_path: "run control",
        positional_args: &["run_id"],
        http_method: "POST",
        http_route: "/api/v1/runs/{id}/control",
        summary: "Control a run via cancel, resume, approve, human, retry_model, reconcile, amend_budget, or abandon.",
        input_schema_fn: compact_schema::<RunControlInput>,
    },
    // =========================================================================
    // build: project (6) + release (4) + package (6) = 16
    // =========================================================================
    OperationSpec {
        operation: "project.list",
        mcp_tool: Some("nofy_project_list"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "project list",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/projects",
        summary: "List managed Agent source projects.",
        input_schema_fn: compact_schema::<ProjectListInput>,
    },
    OperationSpec {
        operation: "project.create",
        mcp_tool: Some("nofy_project_create"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["edit"],
        cli_path: "project create",
        positional_args: &["project_id"],
        http_method: "POST",
        http_route: "/api/v1/projects",
        summary: "Create a managed source project from an empty template, preset, or source object.",
        input_schema_fn: compact_schema::<ProjectCreateInput>,
    },
    OperationSpec {
        operation: "project.inspect",
        mcp_tool: Some("nofy_project_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "project inspect",
        positional_args: &["project_id"],
        http_method: "GET",
        http_route: "/api/v1/projects/{id}",
        summary: "Inspect a managed project's revision, digest, modules, programs, and readiness.",
        input_schema_fn: compact_schema::<ProjectInspectInput>,
    },
    OperationSpec {
        operation: "project.patch",
        mcp_tool: Some("nofy_project_patch"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["edit"],
        cli_path: "project patch",
        positional_args: &["project_id"],
        http_method: "POST",
        http_route: "/api/v1/projects/{id}/patch",
        summary: "Apply an atomic batch of orthogonal patch ops to a managed project.",
        input_schema_fn: compact_schema::<ProjectPatchInput>,
    },
    OperationSpec {
        operation: "project.export",
        mcp_tool: Some("nofy_project_export"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "project export",
        positional_args: &["project_id"],
        http_method: "GET",
        http_route: "/api/v1/projects/{id}/export",
        summary: "Export a managed project as source JSON or a chunked tar.gz archive.",
        input_schema_fn: compact_schema::<ProjectExportInput>,
    },
    OperationSpec {
        operation: "project.delete",
        mcp_tool: Some("nofy_project_delete"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: true,
        capability_bit: CAP_BUILD,
        required_scopes: &["edit"],
        cli_path: "project delete",
        positional_args: &["project_id"],
        http_method: "DELETE",
        http_route: "/api/v1/projects/{id}",
        summary: "Delete a managed project with an explicit expected_revision guard.",
        input_schema_fn: compact_schema::<ProjectDeleteInput>,
    },
    OperationSpec {
        operation: "release.check",
        mcp_tool: Some("nofy_release_check"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "release check",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/releases/check",
        summary: "Validate a candidate project, document, or release and optionally plan its diff.",
        input_schema_fn: compact_schema::<ReleaseCheckInput>,
    },
    OperationSpec {
        operation: "release.deploy",
        mcp_tool: Some("nofy_release_deploy"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["publish"],
        cli_path: "release deploy",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/releases/deploy",
        summary: "Publish an immutable release or atomically activate/roll back a system generation.",
        input_schema_fn: compact_schema::<ReleaseDeployInput>,
    },
    OperationSpec {
        operation: "release.list",
        mcp_tool: Some("nofy_release_list"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "release list",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/releases",
        summary: "List active system generations, published releases, or activation history.",
        input_schema_fn: compact_schema::<ReleaseListInput>,
    },
    OperationSpec {
        operation: "release.inspect",
        mcp_tool: Some("nofy_release_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "release inspect",
        positional_args: &["release"],
        http_method: "GET",
        http_route: "/api/v1/releases/{release}",
        summary: "Inspect a published release's programs, locked bundle, or sourced deployment.",
        input_schema_fn: compact_schema::<ReleaseInspectInput>,
    },
    OperationSpec {
        operation: "package.repos",
        mcp_tool: Some("nofy_package_repos"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "package repos",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/packages/repos",
        summary: "List module repositories or inspect one repository by name.",
        input_schema_fn: compact_schema::<PackageReposInput>,
    },
    OperationSpec {
        operation: "package.repo_manage",
        mcp_tool: Some("nofy_package_repo_manage"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["edit"],
        cli_path: "package repo-manage",
        positional_args: &["repository"],
        http_method: "POST",
        http_route: "/api/v1/packages/repos/{repository}",
        summary: "Add, synchronize, or remove a module package repository.",
        input_schema_fn: compact_schema::<PackageRepoManageInput>,
    },
    OperationSpec {
        operation: "package.list",
        mcp_tool: Some("nofy_package_list"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "package list",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/packages",
        summary: "List versioned module packages across repositories.",
        input_schema_fn: compact_schema::<PackageListInput>,
    },
    OperationSpec {
        operation: "package.inspect",
        mcp_tool: Some("nofy_package_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "package inspect",
        positional_args: &["repository", "name"],
        http_method: "GET",
        http_route: "/api/v1/packages/{repository}/{name}/{version}",
        summary: "Inspect a versioned module package manifest and optional source tree.",
        input_schema_fn: compact_schema::<PackageInspectInput>,
    },
    OperationSpec {
        operation: "package.init",
        mcp_tool: Some("nofy_package_init"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["read"],
        cli_path: "package init",
        positional_args: &["name"],
        http_method: "POST",
        http_route: "/api/v1/packages/init",
        summary: "Generate a starter module package source template without modifying kernel state.",
        input_schema_fn: compact_schema::<PackageInitInput>,
    },
    OperationSpec {
        operation: "package.publish",
        mcp_tool: Some("nofy_package_publish"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_BUILD,
        required_scopes: &["publish"],
        cli_path: "package publish",
        positional_args: &["repository"],
        http_method: "POST",
        http_route: "/api/v1/packages/repos/{repository}/publish",
        summary: "Publish a validated module package version into a managed repository.",
        input_schema_fn: compact_schema::<PackagePublishInput>,
    },
    // =========================================================================
    // eval: eval (2) + gate (3) = 5
    // =========================================================================
    OperationSpec {
        operation: "eval.run",
        mcp_tool: Some("nofy_eval_run"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_EVAL,
        required_scopes: &["execute"],
        cli_path: "eval run",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/evals",
        summary: "Submit an asynchronous paired baseline/candidate evaluation suite.",
        input_schema_fn: compact_schema::<EvalRunInput>,
    },
    OperationSpec {
        operation: "eval.inspect",
        mcp_tool: Some("nofy_eval_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_EVAL,
        required_scopes: &["read"],
        cli_path: "eval inspect",
        positional_args: &["eval_id"],
        http_method: "GET",
        http_route: "/api/v1/evals/{eval_id}",
        summary: "Inspect an evaluation's compact diagnosis or operator-only archived candidate/baseline cases.",
        input_schema_fn: compact_schema::<EvalInspectInput>,
    },
    OperationSpec {
        operation: "gate.promote",
        mcp_tool: Some("nofy_gate_promote"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_EVAL,
        required_scopes: &["publish", "execute"],
        cli_path: "gate promote",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/gates",
        summary: "Submit a guarded promotion gate with automatic post-promotion rollback.",
        input_schema_fn: compact_schema::<GatePromoteInput>,
    },
    OperationSpec {
        operation: "gate.status",
        mcp_tool: Some("nofy_gate_status"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_EVAL,
        required_scopes: &["read"],
        cli_path: "gate status",
        positional_args: &["gate_id"],
        http_method: "GET",
        http_route: "/api/v1/gates/{gate_id}",
        summary: "Inspect a promotion gate's lifecycle state, receipts, and guard diagnosis.",
        input_schema_fn: compact_schema::<GateStatusInput>,
    },
    OperationSpec {
        operation: "gate.abort",
        mcp_tool: Some("nofy_gate_abort"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_EVAL,
        required_scopes: &["publish"],
        cli_path: "gate abort",
        positional_args: &["gate_id"],
        http_method: "POST",
        http_route: "/api/v1/gates/{gate_id}/abort",
        summary: "Abort an active promotion gate and trigger rollback if already promoted.",
        input_schema_fn: compact_schema::<GateAbortInput>,
    },
    // =========================================================================
    // ops: 7 MCP + 2 CLI-only = 9
    // =========================================================================
    OperationSpec {
        operation: "package.admin",
        mcp_tool: Some("nofy_package_admin"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_OPS,
        required_scopes: &["publish"],
        cli_path: "package admin",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/packages/admin",
        summary: "Yank/unyank a published package version or garbage-collect orphaned blobs.",
        input_schema_fn: compact_schema::<PackageAdminInput>,
    },
    OperationSpec {
        operation: "terminal.op",
        mcp_tool: Some("nofy_terminal_op"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_OPS,
        required_scopes: &["execute", "resources"],
        cli_path: "terminal op",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/terminal",
        summary: "Start, poll, write, resize, or close a published interactive terminal resource.",
        input_schema_fn: compact_schema::<TerminalOpInput>,
    },
    OperationSpec {
        operation: "resource.inspect",
        mcp_tool: Some("nofy_resource_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_OPS,
        required_scopes: &["read"],
        cli_path: "resource inspect",
        positional_args: &["kind"],
        http_method: "POST",
        http_route: "/api/v1/resources/inspect",
        summary: "Inspect kernel resources, artifacts, images, sources, storage, budgets, or memory.",
        input_schema_fn: compact_schema::<ResourceInspectInput>,
    },
    OperationSpec {
        operation: "resource.apply",
        mcp_tool: Some("nofy_resource_apply"),
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_OPS,
        required_scopes: &["resources"],
        cli_path: "resource apply",
        positional_args: &["kind"],
        http_method: "POST",
        http_route: "/api/v1/resources/apply",
        summary: "Mutate or transfer kernel resources, loader caches, runtime storage, or memory.",
        input_schema_fn: compact_schema::<ResourceApplyInput>,
    },
    OperationSpec {
        operation: "policy.inspect",
        mcp_tool: Some("nofy_policy_inspect"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_OPS,
        required_scopes: &["read"],
        cli_path: "policy inspect",
        positional_args: &[],
        http_method: "POST",
        http_route: "/api/v1/policy/inspect",
        summary: "List durable approval grants or analyze a shell command without executing it.",
        input_schema_fn: compact_schema::<PolicyInspectInput>,
    },
    OperationSpec {
        operation: "policy.revoke",
        mcp_tool: Some("nofy_policy_revoke"),
        read_only: false,
        idempotent: true,
        requires_explicit_revision: true,
        capability_bit: CAP_OPS,
        required_scopes: &["execute"],
        cli_path: "policy revoke",
        positional_args: &["grant_id"],
        http_method: "POST",
        http_route: "/api/v1/policy/grants/{id}/revoke",
        summary: "Revoke a durable approval grant with an explicit expected_revision guard.",
        input_schema_fn: compact_schema::<PolicyRevokeInput>,
    },
    OperationSpec {
        operation: "credential.list",
        mcp_tool: Some("nofy_credential_list"),
        read_only: true,
        idempotent: true,
        requires_explicit_revision: false,
        capability_bit: CAP_OPS,
        required_scopes: &["resources"],
        cli_path: "credential list",
        positional_args: &[],
        http_method: "GET",
        http_route: "/api/v1/credentials",
        summary: "List stored credential references and revisions without revealing secret values.",
        input_schema_fn: compact_schema::<CredentialListInput>,
    },
    OperationSpec {
        operation: "credential.put",
        mcp_tool: None,
        read_only: false,
        idempotent: false,
        requires_explicit_revision: false,
        capability_bit: CAP_OPS,
        required_scopes: &["resources"],
        cli_path: "credential put",
        positional_args: &["reference"],
        http_method: "PUT",
        http_route: "/api/v1/credentials/{reference}",
        summary: "Store or update a secret credential via the private CLI channel only.",
        input_schema_fn: compact_schema::<CredentialPutInput>,
    },
    OperationSpec {
        operation: "credential.delete",
        mcp_tool: None,
        read_only: false,
        idempotent: false,
        requires_explicit_revision: true,
        capability_bit: CAP_OPS,
        required_scopes: &["resources"],
        cli_path: "credential delete",
        positional_args: &["reference"],
        http_method: "DELETE",
        http_route: "/api/v1/credentials/{reference}",
        summary: "Delete a stored credential reference via CLI with an explicit expected_revision guard.",
        input_schema_fn: compact_schema::<CredentialDeleteInput>,
    },
];

/// Look up an [`OperationSpec`] by its canonical dot-separated operation ID.
pub fn lookup_operation(name: &str) -> Option<&'static OperationSpec> {
    OPERATIONS.iter().find(|spec| spec.operation == name)
}

/// Look up an [`OperationSpec`] by its MCP tool name (e.g. `nofy_run_start`).
pub fn lookup_mcp_tool(tool: &str) -> Option<&'static OperationSpec> {
    OPERATIONS.iter().find(|spec| spec.mcp_tool == Some(tool))
}

/// Look up an [`OperationSpec`] by its CLI command path (without leading `nofy `, e.g. `run start`).
pub fn lookup_cli_path(path: &str) -> Option<&'static OperationSpec> {
    OPERATIONS.iter().find(|spec| spec.cli_path == path)
}

/// Return all operations visible under `mask` (optionally restricted to MCP-exposed tools).
pub fn operations_for_mask(
    mask: ToolsetMask,
    mcp_only: bool,
) -> impl Iterator<Item = &'static OperationSpec> {
    OPERATIONS.iter().filter(move |spec| {
        mask.allows_bit(spec.capability_bit) && (!mcp_only || spec.mcp_tool.is_some())
    })
}

/// Build the complete, self-contained `nofy.kernel` contract export document
/// served by `nofy contract export` and verified by `scripts/verify-contract.py`.
pub fn contract_document(mask: ToolsetMask, include_schemas: bool) -> Value {
    let ops: Vec<Value> = operations_for_mask(mask, false)
        .map(|spec| {
            let mut item = serde_json::to_value(spec.to_export()).unwrap_or_else(|_| json!({}));
            if include_schemas && let Some(obj) = item.as_object_mut() {
                obj.insert("input_schema".into(), spec.input_schema());
            }
            item
        })
        .collect();
    let error_codes: Vec<Value> = ERROR_CODES
        .iter()
        .map(|entry| {
            json!({
                "code": entry.code,
                "origin": entry.origin_str(),
                "http_status": entry.http_status,
                "primary_http_status": entry.error.primary_http_status(),
                "exit_code": entry.exit_code,
                "retryable": entry.retryable,
                "meaning": entry.meaning,
            })
        })
        .collect();
    let mcp_tools_count = operations_for_mask(mask, true).count();
    json!({
        "protocol": KERNEL_PROTOCOL,
        "contract_revision": CONTRACT_REVISION,
        "toolset": mask.canonical_name(),
        "counts": {
            "sdk_operations": ops.len(),
            "mcp_tools": mcp_tools_count,
            "sse_streams": SSE_STREAMS.len(),
            "error_codes": error_codes.len(),
        },
        "operations": ops,
        "sse_streams": SSE_STREAMS,
        "error_codes": error_codes,
        "envelope_schema": envelope_schema(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn has_forbidden_json_carrier(value: &Value) -> Option<String> {
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    if k.ends_with("_json") {
                        return Some(k.clone());
                    }
                    if let Some(found) = has_forbidden_json_carrier(v) {
                        return Some(found);
                    }
                }
                None
            }
            Value::Array(items) => items.iter().find_map(has_forbidden_json_carrier),
            _ => None,
        }
    }

    #[test]
    fn operation_table_is_exact_43_sdk_41_mcp_and_unique() {
        assert_eq!(OPERATIONS.len(), 43, "expected exactly 43 SDK operations");
        let mcp_count = OPERATIONS.iter().filter(|o| o.mcp_tool.is_some()).count();
        assert_eq!(mcp_count, 41, "expected exactly 41 MCP tools");

        let cli_only: Vec<&str> = OPERATIONS
            .iter()
            .filter(|o| o.mcp_tool.is_none())
            .map(|o| o.operation)
            .collect();
        assert_eq!(cli_only, vec!["credential.put", "credential.delete"]);

        let mut ops = BTreeSet::new();
        let mut mcp = BTreeSet::new();
        let mut cli = BTreeSet::new();
        let mut routes = BTreeSet::new();
        let mut summaries = BTreeSet::new();

        for spec in OPERATIONS {
            assert!(ops.insert(spec.operation), "dup op {}", spec.operation);
            assert!(cli.insert(spec.cli_path), "dup cli {}", spec.cli_path);
            assert!(
                routes.insert((spec.http_method, spec.http_route)),
                "dup route {} {}",
                spec.http_method,
                spec.http_route
            );
            assert!(
                summaries.insert(spec.summary),
                "dup summary for {}",
                spec.operation
            );
            assert!(!spec.summary.is_empty());
            assert!(
                !spec
                    .summary
                    .chars()
                    .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "summary must be English for {}",
                spec.operation
            );
            if let Some(tool) = spec.mcp_tool {
                assert!(mcp.insert(tool), "dup mcp tool {tool}");
                assert!(
                    tool.starts_with("nofy_"),
                    "mcp tool {tool} missing nofy_ prefix"
                );
            }
            if spec.read_only {
                assert!(
                    !spec
                        .required_scopes
                        .iter()
                        .any(|s| matches!(*s, "edit" | "publish" | "execute")),
                    "{} is read_only but requires write scope {:?}",
                    spec.operation,
                    spec.required_scopes
                );
            }
            let schema = spec.input_schema();
            assert!(
                schema.is_object(),
                "schema for {} not object",
                spec.operation
            );
            assert!(
                has_forbidden_json_carrier(&schema).is_none(),
                "schema for {} still contains *_json carrier: {:?}",
                spec.operation,
                has_forbidden_json_carrier(&schema)
            );
            let props = schema
                .get("properties")
                .and_then(Value::as_object)
                .expect("object properties");
            for pos in spec.positional_args {
                assert!(
                    props.contains_key(*pos),
                    "positional arg `{pos}` missing from schema of {}",
                    spec.operation
                );
            }
            assert!(
                !props.contains_key("target"),
                "schema for {} must flatten parameters without `target` wrapper",
                spec.operation
            );
        }
        let export_schema = lookup_operation("project.export").unwrap().input_schema();
        assert!(
            export_schema["properties"].get("format").is_some(),
            "prune_schema_bloat must preserve user property named `format`"
        );
    }

    #[test]
    fn mcp_tools_list_payloads_stay_well_within_byte_budgets() {
        for (mask, max_tools, max_bytes) in [
            (ToolsetMask::RUN, 15usize, 16 * 1024usize),
            (ToolsetMask::BUILD, 20usize, 24 * 1024usize),
            (ToolsetMask::FULL, 42usize, 48 * 1024usize),
        ] {
            let tools: Vec<Value> = operations_for_mask(mask, true)
                .map(|spec| {
                    json!({
                        "name": spec.mcp_tool.unwrap_or_default(),
                        "description": spec.summary,
                        "inputSchema": spec.input_schema(),
                        "annotations": {
                            "readOnlyHint": spec.read_only,
                            "destructiveHint": !spec.read_only,
                            "idempotentHint": spec.idempotent,
                        }
                    })
                })
                .collect();
            let payload = serde_json::to_vec(&json!({"tools": tools})).unwrap();
            assert!(
                tools.len() <= max_tools,
                "{}: {} tools exceeded max {}",
                mask.canonical_name(),
                tools.len(),
                max_tools
            );
            assert!(
                payload.len() <= max_bytes,
                "{}: {} bytes exceeded budget {} bytes",
                mask.canonical_name(),
                payload.len(),
                max_bytes
            );
        }
    }
}
