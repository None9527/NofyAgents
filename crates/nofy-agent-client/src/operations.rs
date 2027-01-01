//! Single-contract `nofy.kernel` execution engine driven directly by
//! [`nofy_protocol::OPERATIONS`].

use crate::{
    CONTRACT_REVISION, ERROR_CODES, Envelope, Error, KernelClient, OperationSpec, OperationView,
    PROTOCOL, Result, SSE_STREAMS, ToolsetMask, envelope_accepted, envelope_failed, envelope_ok,
    envelope_schema, identity, set_field, text, validate,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
pub struct Engine {
    pub client: KernelClient,
    pub offline: bool,
    visibility: OperationView,
}

impl Engine {
    pub fn new(client: KernelClient) -> Self {
        Self {
            client,
            offline: false,
            visibility: OperationView::default(),
        }
    }

    pub fn with_toolset(mut self, mask: ToolsetMask) -> Self {
        self.visibility = if self.visibility.is_mcp() {
            OperationView::mcp(mask)
        } else {
            OperationView::sdk(mask)
        };
        self
    }

    pub fn with_operation_view(mut self, visibility: OperationView) -> Self {
        self.visibility = visibility;
        self
    }

    pub const fn operation_view(&self) -> OperationView {
        self.visibility
    }

    pub const fn toolset(&self) -> ToolsetMask {
        self.visibility.mask()
    }

    pub fn require_operation(&self, name: &str) -> Result<&'static OperationSpec> {
        self.visibility.require(name)
    }

    pub fn for_token(&self, token: String) -> Self {
        let mut engine = self.clone();
        engine.client = self.client.with_token(token);
        engine
    }

    /// Validate and issue the original business key before entering a cancellable
    /// dispatch future. Callers can retain input for reconciliation even when
    /// the future is dropped. Calling this again preserves the issued key.
    pub fn prepare_input(
        &self,
        operation_name: &str,
        input: &mut Value,
    ) -> Result<&'static OperationSpec> {
        let spec = self.require_operation(operation_name)?;
        validate(spec.operation, input)?;
        if spec.idempotent
            && !spec.read_only
            && accepts_idempotency_key(spec)
            && input
                .get("idempotency_key")
                .and_then(Value::as_str)
                .is_none()
        {
            set_field(
                input,
                "idempotency_key",
                json!(uuid::Uuid::now_v7().to_string()),
            );
        }
        Ok(spec)
    }

    /// Execute a `nofy.kernel` operation through the active capability mask,
    /// local JSON Schema validation, automatic UUIDv7 idempotency key issuance,
    /// and 1:1 protocol route dispatch.
    pub async fn execute(&self, operation_name: &str, input: Value) -> Envelope {
        let mut effective_input = input;
        let prepared = self.prepare_input(operation_name, &mut effective_input);

        let initial_refs = refs_from_input(&effective_input);
        let result = match prepared {
            Ok(spec) => self.dispatch(spec, &effective_input).await,
            Err(error) => Err(error),
        };

        match result {
            Ok(mut envelope) => {
                for (key, value) in initial_refs {
                    envelope.refs.entry(key).or_insert(value);
                }
                envelope
            }
            Err(mut error) => {
                for (key, value) in initial_refs {
                    error.refs.entry(key).or_insert(value);
                }
                enrich_error(&mut error, operation_name, &effective_input);
                envelope_failed(operation_name, error)
            }
        }
    }

    /// Store or update a secret credential via the private CLI channel (`PUT /api/v1/credentials/{reference}`).
    pub async fn put_credential(
        &self,
        input: Value,
        secret: zeroize::Zeroizing<String>,
    ) -> Envelope {
        let initial_refs = refs_from_input(&input);
        let result: Result<Envelope> = async {
            self.require_operation("credential.put")?;
            validate("credential.put", &input)?;
            let reference = text(&input, "reference")?;
            let mut body = Map::new();
            body.insert("value".to_owned(), Value::String(secret.to_string()));
            if let Some(revision) = input.get("expected_revision")
                && !revision.is_null()
            {
                body.insert("expected_revision".to_owned(), revision.clone());
            }
            let response = self
                .client
                .send(
                    "PUT",
                    &["api", "v1", "credentials", reference],
                    &Value::Object(body),
                )
                .await?;
            let data = response.value_for_write("credential.put")?;
            validate_write_receipt("credential.put", &input, &data, response.status)?;
            let mut envelope = if response.status == 202 {
                envelope_accepted("credential.put", data)
            } else {
                envelope_ok("credential.put", data)
            };
            extract_response_refs(&envelope.data, &mut envelope.refs);
            Ok(envelope)
        }
        .await;

        match result {
            Ok(mut envelope) => {
                for (key, value) in initial_refs {
                    envelope.refs.entry(key).or_insert(value);
                }
                envelope
            }
            Err(mut error) => {
                for (key, value) in initial_refs {
                    error.refs.entry(key).or_insert(value);
                }
                enrich_error(&mut error, "credential.put", &input);
                envelope_failed("credential.put", error)
            }
        }
    }

    async fn dispatch(&self, spec: &'static OperationSpec, input: &Value) -> Result<Envelope> {
        if spec.operation == "credential.put" {
            return Err(Error::new(
                "local_input",
                "credential.put requires the private CLI credential input channel",
            ));
        }

        if spec.operation == "schema"
            && let Some(target_op) = input.get("operation").and_then(Value::as_str)
        {
            let target_spec = self.require_operation(target_op)?;
            if self.offline {
                return Ok(envelope_ok(
                    spec.operation,
                    json!({
                        "operation": target_spec.operation,
                        "spec": target_spec.to_export(),
                        "input_schema": target_spec.detailed_input_schema(),
                        "envelope_schema": envelope_schema(),
                    }),
                ));
            }
        }

        if spec.operation == "package.init" && self.offline {
            let parsed: nofy_protocol::PackageInitInput = serde_json::from_value(input.clone())?;
            let data = nofy_agent_project::package_template(
                parsed.name.as_deref(),
                parsed.version.as_deref(),
                parsed.kind.unwrap_or_default(),
            )?;
            return Ok(envelope_ok(spec.operation, data));
        }

        let (segments, consumed_fields) = build_route_segments(spec, input)?;
        let path_refs: Vec<&str> = segments.iter().map(String::as_str).collect();

        let (query, body) = match spec.http_method {
            "GET" => {
                let mut query = encode_query_params(input, &consumed_fields)?;
                if spec.operation == "describe" {
                    query.push((
                        "toolset".to_owned(),
                        self.visibility.mask().canonical_name(),
                    ));
                }
                (query, None)
            }
            "DELETE" => {
                let query = encode_query_params(input, &consumed_fields)?;
                (query, None)
            }
            "POST" | "PUT" => {
                let payload = if spec.operation == "gate.abort" {
                    strip_fields(input, &consumed_fields)?
                } else {
                    input.clone()
                };
                (Vec::new(), Some(serde_json::to_string(&payload)?))
            }
            _ => {
                return Err(Error::new(
                    "unsupported_protocol",
                    format!("unsupported HTTP method {}", spec.http_method),
                ));
            }
        };

        let response = self
            .client
            .request(spec.http_method, &path_refs, &query, body)
            .await?;
        let mut data = if spec.read_only
            || (spec.operation == "session.mutate"
                && input.get("dry_run").and_then(Value::as_bool) == Some(true))
        {
            response.value()?
        } else {
            let data = response.value_for_write(spec.operation)?;
            validate_write_receipt(spec.operation, input, &data, response.status)?;
            data
        };

        if spec.operation == "describe" {
            self.finalize_describe(&mut data, input)?;
        }

        if !spec.read_only && data.get("phase").and_then(Value::as_str) == Some("rejected") {
            let native_code = data
                .pointer("/error/code")
                .and_then(Value::as_str)
                .map(str::to_owned);
            // Admission was durably rejected, but the policy evaluator may
            // have caused an unconfirmed effect. Do not authorize a fresh ID.
            let unknown = matches!(
                native_code.as_deref(),
                Some("policy_evaluation_unconfirmed" | "result_unconfirmed")
            );
            let code = if unknown {
                "result_unconfirmed"
            } else {
                native_code
                    .as_deref()
                    .filter(|code| nofy_protocol::lookup_error_code(code).is_some())
                    .unwrap_or("policy_rejected")
            };
            let message = data
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("session command was rejected");
            let mut error = Error::new(code, message);
            error.unconfirmed = unknown;
            extract_response_refs(&data, &mut error.refs);
            error.details =
                json!({"origin": "kernel", "receipt": data, "native_code": native_code});
            return Err(error);
        }

        let accepted =
            response.status == 202 || data.get("phase").and_then(Value::as_str) == Some("prepared");
        let next_cursor = extract_next_cursor(spec.operation, &data);
        let mut refs = BTreeMap::new();
        extract_response_refs(&data, &mut refs);

        let mut envelope = if accepted {
            envelope_accepted(spec.operation, data)
        } else {
            envelope_ok(spec.operation, data)
        };
        envelope.refs = refs;
        envelope.next_cursor = next_cursor;
        Ok(envelope)
    }

    fn finalize_describe(&self, data: &mut Value, input: &Value) -> Result<()> {
        if let Some(proto) = data.get("protocol").and_then(Value::as_str)
            && proto != PROTOCOL
        {
            let mut error = Error::new(
                "unsupported_protocol",
                format!("kernel speaks protocol `{proto}`; expected `{PROTOCOL}`"),
            );
            error.details = json!({
                "origin": "adapter",
                "expected_protocol": PROTOCOL,
                "kernel_protocol": proto,
            });
            return Err(error);
        }
        if let Some(rev) = data.get("contract_revision").and_then(Value::as_str)
            && rev != CONTRACT_REVISION
        {
            let mut error = Error::new(
                "unsupported_protocol",
                format!(
                    "kernel contract revision `{rev}` differs from client `{CONTRACT_REVISION}`"
                ),
            );
            error.details = json!({
                "origin": "adapter",
                "expected_contract_revision": CONTRACT_REVISION,
                "kernel_contract_revision": rev,
            });
            return Err(error);
        }

        let group = input.get("group").and_then(Value::as_str);
        let include_details = input.get("include_details").and_then(Value::as_bool) == Some(true);
        let ops: Vec<Value> = self
            .visibility
            .operations()
            .filter(|spec| {
                group.is_none_or(|prefix| {
                    spec.operation == prefix || spec.operation.starts_with(&format!("{prefix}."))
                })
            })
            .map(|spec| {
                if include_details {
                    serde_json::to_value(spec.to_export()).unwrap_or_else(|_| json!({}))
                } else {
                    json!({
                        "operation": spec.operation,
                        "cli_path": spec.cli_path,
                        "mcp_tool": spec.mcp_tool,
                        "read_only": spec.read_only,
                        "idempotent": spec.idempotent,
                        "required_scopes": spec.required_scopes,
                        "summary": spec.summary,
                    })
                }
            })
            .collect();

        set_field(data, "protocol", json!(PROTOCOL));
        set_field(data, "contract_revision", json!(CONTRACT_REVISION));
        set_field(
            data,
            "toolset",
            json!(self.visibility.mask().canonical_name()),
        );
        set_field(data, "operations", Value::Array(ops));
        set_field(
            data,
            "sse_streams",
            serde_json::to_value(SSE_STREAMS).unwrap_or_else(|_| json!([])),
        );
        Ok(())
    }
}

/// Reject an unverified success receipt at the operation boundary; this is
/// distinct from JSON decoding. Heterogeneous resource/terminal payloads
/// retain their native result schema. A missing or inconsistent write receipt
/// must not be turned into a confirmed success or retry.
fn validate_write_receipt(operation: &str, input: &Value, data: &Value, status: u16) -> Result<()> {
    let has = |pointer: &str| {
        data.pointer(pointer)
            .and_then(identity)
            .is_some_and(|v| !v.is_empty())
    };
    let object = data.as_object().is_some_and(|v| !v.is_empty());
    let shape = match operation {
        "session.mutate" if input.get("dry_run").and_then(Value::as_bool) == Some(true) => {
            has("/session_id") && data.get("applicable").and_then(Value::as_bool).is_some()
        }
        "session.send" | "session.branch" | "session.mutate" => {
            has("/session_id") && (has("/command_id") || has("/idempotency_key"))
        }
        "run.start" => {
            has("/run_id")
                || data
                    .pointer("/run/request/run_id")
                    .and_then(identity)
                    .is_some_and(|v| !v.is_empty())
                || has("/work_id")
        }
        "run.input" => has("/envelope/input_id") && has("/status"),
        "run.control" => {
            has("/run_id")
                && (has("/command_id") || has("/receipt/command_id") || has("/approval_id"))
        }
        "project.create" | "project.patch" | "project.delete" => has("/project_id"),
        "release.deploy" => has("/release") || has("/active/release"),
        "eval.run" => has("/eval_id"),
        "gate.promote" | "gate.abort" => has("/gate_id"),
        "credential.put" | "credential.delete" => {
            has("/reference") || (has("/revision") && data.get("entries").is_some())
        }
        "resource.apply" | "terminal.op" => true,
        _ => object,
    };
    let pairs: &[(&str, &str)] = match operation {
        "session.send" | "session.branch" | "session.mutate" => &[
            ("session_id", "/session_id"),
            ("idempotency_key", "/command_id"),
            ("idempotency_key", "/idempotency_key"),
        ],
        "run.start"
            if !matches!(
                input.get("scope").and_then(Value::as_str),
                Some("background" | "attached")
            ) =>
        {
            &[("run_id", "/run_id")]
        }
        "run.input" => &[("idempotency_key", "/envelope/input_id")],
        "run.control" => &[
            ("idempotency_key", "/command_id"),
            ("approval_id", "/approval_id"),
        ],
        "project.create" | "project.patch" | "project.delete" => &[("project_id", "/project_id")],
        "credential.put" | "credential.delete" => &[("reference", "/reference")],
        "gate.abort" => &[("gate_id", "/gate_id")],
        _ => &[],
    };
    let mut identity_ok = true;
    for (field, pointer) in pairs {
        if let (Some(expected), Some(actual)) = (
            input.get(*field).and_then(identity),
            data.pointer(pointer).and_then(identity),
        ) {
            identity_ok &= expected == actual;
        }
    }
    if shape && identity_ok {
        return Ok(());
    }
    Err(crate::transport::unconfirmed_response(
        operation,
        status,
        if identity_ok {
            "invalid_receipt_shape"
        } else {
            "receipt_identity_mismatch"
        },
    ))
}

fn accepts_idempotency_key(spec: &OperationSpec) -> bool {
    spec.input_schema()
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| props.contains_key("idempotency_key"))
}

fn build_route_segments(
    spec: &OperationSpec,
    input: &Value,
) -> Result<(Vec<String>, BTreeSet<&'static str>)> {
    let mut segments = Vec::new();
    let mut consumed = BTreeSet::new();
    for raw in spec.http_route.split('/') {
        if raw.is_empty() {
            continue;
        }
        if let Some(placeholder) = raw.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            let field: &'static str = if placeholder == "id" {
                spec.positional_args.first().copied().ok_or_else(|| {
                    Error::new(
                        "unsupported_protocol",
                        format!(
                            "operation {} has {{id}} route without positional arg",
                            spec.operation
                        ),
                    )
                })?
            } else {
                static_placeholder_field(placeholder).ok_or_else(|| {
                    Error::new(
                        "unsupported_protocol",
                        format!(
                            "unknown route placeholder {{{placeholder}}} for {}",
                            spec.operation
                        ),
                    )
                })?
            };
            consumed.insert(field);
            let value = match input.get(field).and_then(Value::as_str) {
                Some(text) => text.to_owned(),
                None if spec.operation == "run.wait" && field == "run_id" => "_".to_owned(),
                None => {
                    return Err(Error::new(
                        "local_input",
                        format!("{field} is required for {}", spec.operation),
                    ));
                }
            };
            segments.push(value);
        } else {
            segments.push(raw.to_owned());
        }
    }
    Ok((segments, consumed))
}

fn static_placeholder_field(placeholder: &str) -> Option<&'static str> {
    match placeholder {
        "release" => Some("release"),
        "repository" => Some("repository"),
        "name" => Some("name"),
        "version" => Some("version"),
        "eval_id" => Some("eval_id"),
        "gate_id" => Some("gate_id"),
        "reference" => Some("reference"),
        _ => None,
    }
}

fn encode_query_params(
    input: &Value,
    consumed: &BTreeSet<&'static str>,
) -> Result<Vec<(String, String)>> {
    let Some(map) = input.as_object() else {
        return Ok(Vec::new());
    };
    let mut query = Vec::new();
    for (key, value) in map {
        if consumed.contains(key.as_str()) || value.is_null() {
            continue;
        }
        match value {
            Value::String(text) => query.push((key.clone(), text.clone())),
            Value::Bool(flag) => query.push((key.clone(), flag.to_string())),
            Value::Number(num) => query.push((key.clone(), num.to_string())),
            Value::Array(items) => {
                let mut parts = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::String(s) => parts.push(s.clone()),
                        Value::Number(n) => parts.push(n.to_string()),
                        Value::Bool(b) => parts.push(b.to_string()),
                        _ => {
                            return Err(Error::new(
                                "local_input",
                                format!("query array field `{key}` must contain primitive values"),
                            ));
                        }
                    }
                }
                if !parts.is_empty() {
                    query.push((key.clone(), parts.join(",")));
                }
            }
            Value::Object(_) => {
                query.push((key.clone(), serde_json::to_string(value)?));
            }
            Value::Null => {}
        }
    }
    Ok(query)
}

fn strip_fields(input: &Value, consumed: &BTreeSet<&'static str>) -> Result<Value> {
    let Some(map) = input.as_object() else {
        return Err(Error::new(
            "local_input",
            "operation input must be an object",
        ));
    };
    let filtered: Map<String, Value> = map
        .iter()
        .filter(|(key, value)| !consumed.contains(key.as_str()) && !value.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Ok(Value::Object(filtered))
}

fn extract_next_cursor(operation: &str, data: &Value) -> Option<String> {
    if operation == "run.wait"
        && data.get("more").and_then(Value::as_bool) == Some(true)
        && let Some(watermark) = data.get("watermark").and_then(identity)
    {
        return Some(watermark);
    }
    if let Some(cursor) = data
        .get("next_cursor")
        .or_else(|| data.get("next"))
        .and_then(identity)
    {
        return Some(cursor);
    }
    if let Some(events) = data.get("events").and_then(Value::as_array) {
        return events
            .last()
            .and_then(|item| item.get("cursor").and_then(identity));
    }
    None
}

fn extract_response_refs(data: &Value, refs: &mut BTreeMap<String, Option<String>>) {
    const TOP_KEYS: &[&str] = &[
        "session_id",
        "run_id",
        "thread_id",
        "work_id",
        "command_id",
        "idempotency_key",
        "project_id",
        "release",
        "system",
        "eval_id",
        "gate_id",
        "grant_id",
        "reference",
        "repository",
        "revision",
        "source_digest",
        "generation",
        "session_revision",
        "policy_revision",
        "live_revision",
        "sequence",
        "approval_id",
        "ticket_id",
    ];
    for key in TOP_KEYS {
        if let Some(value) = data.get(*key).and_then(identity) {
            refs.insert((*key).to_owned(), Some(value));
        }
    }
    const POINTER_KEYS: &[(&str, &str)] = &[
        ("run_id", "/run/request/run_id"),
        ("thread_id", "/run/request/thread_id"),
        ("sequence", "/run/sequence"),
        ("live_revision", "/live/revision"),
        ("release", "/bundle/digest"),
        ("release", "/active/release"),
        ("generation", "/active/generation"),
        ("system", "/bundle/document/name"),
        ("repository_revision", "/repository/revision"),
        ("package_digest", "/package/digest"),
        ("package_version", "/package/version"),
    ];
    for (key, pointer) in POINTER_KEYS {
        if !refs.contains_key(*key)
            && let Some(value) = data.pointer(pointer).and_then(identity)
        {
            refs.insert((*key).to_owned(), Some(value));
        }
    }
}

/// Extract stable business identifiers from an operation input JSON object.
pub fn refs_from_input(input: &Value) -> BTreeMap<String, Option<String>> {
    let mut refs = BTreeMap::new();
    const INPUT_KEYS: &[&str] = &[
        "session_id",
        "source_session_id",
        "run_id",
        "source_run_id",
        "thread_id",
        "work_id",
        "command_id",
        "idempotency_key",
        "project_id",
        "system",
        "release",
        "candidate_release",
        "baseline_release",
        "repository",
        "name",
        "version",
        "eval_id",
        "gate_id",
        "grant_id",
        "reference",
        "approval_id",
        "ticket_id",
        "expected_revision",
    ];
    for key in INPUT_KEYS {
        if let Some(value) = input.get(*key) {
            refs.insert((*key).to_owned(), identity(value));
        }
    }
    if let Some(source) = input.get("source").and_then(Value::as_object) {
        for key in ["project_id", "release"] {
            if let Some(value) = source.get(key) {
                refs.entry(key.to_owned())
                    .or_insert_with(|| identity(value));
            }
        }
    }
    refs
}

fn enrich_error(error: &mut Error, operation_name: &str, input: &Value) {
    if error.code == "not_found"
        && error.message.eq_ignore_ascii_case("not found")
        && operation_name == "project.create"
        && let Some(preset) = input.get("preset").and_then(Value::as_str)
    {
        error.message = format!(
            "preset `{preset}` is not registered on this kernel; run `nofy describe` to list available presets"
        );
    } else if error.code == "not_found" && error.message.eq_ignore_ascii_case("not found") {
        let looked_up: Vec<String> = error
            .refs
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={v}")))
            .take(3)
            .collect();
        if !looked_up.is_empty() {
            error.message = format!("not found: {}", looked_up.join(", "));
        }
    }

    if !error.details.is_object() {
        error.details = json!({"cause": error.details});
    }
    let recovery = build_recovery(&error.code, operation_name, input, error.unconfirmed);
    set_field(&mut error.details, "recovery", recovery);
}

fn build_recovery(code: &str, operation: &str, input: &Value, unconfirmed: bool) -> Value {
    let (action, message) = if unconfirmed {
        (
            "inspect_original_receipt",
            "The write outcome is unconfirmed. Inspect the original ids and idempotency_key before retrying; never resend under a fresh key.",
        )
    } else {
        match code {
            "conflict" | "runtime_conflict" => (
                "refresh_revision",
                "Read the current state and expected_revision before retrying.",
            ),
            "forbidden" | "unauthorized" => (
                "check_access",
                "Authenticate with a token carrying the required scope.",
            ),
            "unsupported_protocol" => (
                "rediscover",
                "Ensure client and kernel both run nofy.kernel, then call describe.",
            ),
            "not_found" => (
                "discover_identity",
                "List or describe resources first and pass the exact existing identifier.",
            ),
            "incomplete" => (
                "complete_project",
                "Inspect missing slots or settings with project.inspect and patch the project before deploying.",
            ),
            "local_input" | "invalid" => (
                "correct_input",
                "Check error.details.issues and call schema for the operation input contract.",
            ),
            "unavailable" | "busy" => (
                "retry_with_same_key",
                "The kernel is temporarily unavailable; retry later with the same idempotency_key.",
            ),
            _ => {
                let meaning = ERROR_CODES.iter().find(|entry| entry.code == code).map_or(
                    "Inspect current kernel state before choosing the next action.",
                    |entry| entry.meaning,
                );
                ("inspect_diagnostics", meaning)
            }
        }
    };

    let mut calls = vec![json!({
        "operation": "schema",
        "arguments": {"operation": operation},
    })];
    if let Some(run_id) = input.get("run_id").and_then(Value::as_str) {
        calls.push(json!({
            "operation": "run.inspect",
            "arguments": {"run_id": run_id, "view": "status"},
        }));
    }
    if let Some(project_id) = input.get("project_id").and_then(Value::as_str) {
        calls.push(json!({
            "operation": "project.inspect",
            "arguments": {"project_id": project_id},
        }));
    }
    json!({
        "action": action,
        "message": message,
        "automatic_retry": false,
        "calls": calls,
    })
}
