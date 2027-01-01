//! Slim `nofy.kernel` MCP bridge (stdio + Streamable HTTP) integrated into `nofy-cli`.
//!
//! Payload budget enforcement:
//! 1. Zero per-tool `outputSchema` inlining — unified envelope schema is exposed
//!    once as MCP Resource `nofy://schemas/envelope` and summarized in server instructions.
//! 2. Zero repeated tail prose — each tool description is `spec.summary` verbatim.
//! 3. Zero inlined `Source` trees — input schemas come directly from `spec.input_schema()`.
//! 4. Flat top-level parameters and `ToolAnnotations` driven directly by `spec.read_only`
//!    and `spec.idempotent`.

use nofy_agent_client::{
    Engine, EnvelopeExt, Error, OperationView, ToolsetMask, envelope_failed, envelope_schema,
    nearest, refs_from_input,
};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt, model::*, service::RequestContext,
};
use serde_json::{Map, Value, json};
use std::{borrow::Cow, net::SocketAddr, sync::Arc};
use tokio_util::sync::CancellationToken;

pub const ENVELOPE_SCHEMA_URI: &str = "nofy://schemas/envelope";
pub const OPERATIONS_CATALOG_URI: &str = "nofy://schemas/operations";

const SERVER_INSTRUCTIONS: &str = "All Nofy tools return a unified JSON envelope {protocol, operation, status, data, error?, refs, next_cursor?}; read resource nofy://schemas/envelope for its schema. Call nofy_describe to discover scopes, presets, and visible operations, and nofy_schema for full variant contracts (such as project.patch ops). Idempotent writes auto-issue a UUIDv7 idempotency_key echoed in refs; on result_unconfirmed or cancellation, inspect original refs before retrying.";

#[derive(Clone)]
pub struct NofyServer {
    engine: Engine,
    http_identity: bool,
}

impl NofyServer {
    pub fn stdio(engine: Engine) -> Self {
        let visibility = OperationView::mcp(engine.toolset());
        Self {
            engine: engine.with_operation_view(visibility),
            http_identity: false,
        }
    }

    pub fn http(mut engine: Engine) -> Self {
        engine.client = engine.client.without_token();
        let visibility = OperationView::mcp(engine.toolset());
        Self {
            engine: engine.with_operation_view(visibility),
            http_identity: true,
        }
    }

    fn engine(&self, context: &RequestContext<RoleServer>) -> Result<Engine, McpError> {
        if !self.http_identity {
            return Ok(self.engine.clone());
        }
        let token = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| bearer(&parts.headers))
            .ok_or_else(|| {
                McpError::invalid_request("request Bearer identity is required", None)
            })?;
        Ok(self.engine.for_token(token))
    }
}

/// Build the authoritative `rmcp::model::ListToolsResult` for `mask` directly
/// from `nofy_protocol::OPERATIONS`.
pub fn build_list_tools_result(mask: ToolsetMask) -> nofy_agent_client::Result<ListToolsResult> {
    let view = OperationView::mcp(mask);
    let mut tools = Vec::new();
    for spec in view.operations() {
        let Some(tool_name) = spec.mcp_tool else {
            continue;
        };
        let input = spec.input_schema().as_object().cloned().ok_or_else(|| {
            Error::new("unsupported_protocol", "tool input schema must be object")
        })?;
        tools.push(
            Tool::new_with_raw(tool_name, Some(Cow::Borrowed(spec.summary)), input)
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(spec.read_only)
                        .destructive(!spec.read_only)
                        .idempotent(spec.idempotent),
                ),
        );
    }
    Ok(ListToolsResult::with_all_items(tools))
}

/// Compute real serialized `ListToolsResult` tool count and byte size for each
/// canonical profile (`run`, `build`, `eval`, `ops`, `full`).
pub fn mcp_metrics() -> nofy_agent_client::Result<Value> {
    let mut metrics = Map::new();
    for (name, mask) in [
        ("run", ToolsetMask::RUN),
        ("build", ToolsetMask::BUILD),
        ("eval", ToolsetMask::EVAL),
        ("ops", ToolsetMask::OPS),
        ("full", ToolsetMask::FULL),
    ] {
        let result = build_list_tools_result(mask)?;
        let bytes = serde_json::to_vec(&result)?.len();
        metrics.insert(
            name.to_owned(),
            json!({
                "tools": result.tools.len(),
                "bytes": bytes,
            }),
        );
    }
    Ok(Value::Object(metrics))
}

fn no_cursor(request: Option<PaginatedRequestParams>) -> Result<(), McpError> {
    if request.and_then(|r| r.cursor).is_some() {
        Err(McpError::invalid_params(
            "this list is returned in one complete page",
            None,
        ))
    } else {
        Ok(())
    }
}

fn protocol_error(error: Error) -> McpError {
    McpError::invalid_request(
        error.message,
        Some(json!({"code": error.code, "details": error.details})),
    )
}

impl ServerHandler for NofyServer {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&ProtocolVersion::V_2025_11_25))
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
        .with_server_info(Implementation::new("nofy", env!("CARGO_PKG_VERSION")))
        .with_instructions(SERVER_INSTRUCTIONS)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        self.engine(&context)?
            .client
            .authorize()
            .await
            .map_err(protocol_error)?;
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        no_cursor(request)?;
        let engine = self.engine(&context)?;
        build_list_tools_result(engine.toolset()).map_err(protocol_error)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let engine = self.engine(&context)?;
        let view = engine.operation_view();
        let spec = view
            .operations()
            .find(|spec| spec.mcp_tool == Some(request.name.as_ref()))
            .ok_or_else(|| {
                let suggestions = nearest(
                    request.name.as_ref(),
                    view.operations().filter_map(|spec| spec.mcp_tool),
                );
                let toolset_name = view.mask().canonical_name();
                let message = if suggestions.is_empty() {
                    format!(
                        "Nofy tool `{}` is unavailable in the `{toolset_name}` toolset",
                        request.name
                    )
                } else {
                    format!(
                        "unknown Nofy tool `{}`; did you mean {}?",
                        request.name,
                        suggestions.join(" or ")
                    )
                };
                McpError::invalid_params(
                    message,
                    Some(json!({"toolset": toolset_name, "suggestions": suggestions})),
                )
            })?;

        let mut input = Value::Object(request.arguments.unwrap_or_default());
        let _ = engine.prepare_input(spec.operation, &mut input);
        let output = tokio::select! {
            biased;
            _ = context.ct.cancelled() => {
                let mut err = Error::new(
                    if spec.read_only { "cancelled" } else { "result_unconfirmed" },
                    "request wait cancelled; inspect the original refs before retrying",
                );
                err.unconfirmed = !spec.read_only;
                err.refs = refs_from_input(&input);
                envelope_failed(spec.operation, err)
            }
            output = engine.execute(spec.operation, input.clone()) => output,
        };

        let is_err = output.is_error();
        let value = serde_json::to_value(output)
            .map_err(|_| McpError::internal_error("result serialization failed", None))?;
        Ok(if is_err {
            CallToolResult::structured_error(value)
        } else {
            CallToolResult::structured(value)
        }
        .into())
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        no_cursor(request)?;
        Ok(ListResourcesResult::with_all_items(list_static_resources()))
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        no_cursor(request)?;
        let engine = self.engine(&context)?;
        let mut templates = Vec::new();
        if engine.require_operation("project.export").is_ok() {
            templates.push(
                ResourceTemplate::new(
                    "nofy://projects/{project_id}/export{?format,offset,limit}",
                    "Managed project source JSON or chunked archive export",
                )
                .with_mime_type("application/json"),
            );
        }
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let engine = self.engine(&context)?;
        let (mime, text) = read_resource_contents(&engine, &request.uri)
            .await
            .map_err(protocol_error)?;
        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(text, request.uri).with_mime_type(mime),
        ])
        .into())
    }
}

fn list_static_resources() -> Vec<Resource> {
    vec![
        Resource::new(ENVELOPE_SCHEMA_URI, "Nofy unified response envelope schema")
            .with_mime_type("application/schema+json"),
        Resource::new(OPERATIONS_CATALOG_URI, "Nofy visible operation catalog")
            .with_mime_type("application/json"),
    ]
}

fn bearer(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
        .map(str::to_owned)
}

fn decode_uri_segment(raw: &str) -> nofy_agent_client::Result<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        if byte == b'%' {
            let digit = |at: usize| bytes.get(at).and_then(|d| char::from(*d).to_digit(16));
            let (Some(high), Some(low)) = (digit(i + 1), digit(i + 2)) else {
                return Err(Error::new("local_input", "invalid resource URI escaping"));
            };
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(byte);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| Error::new("local_input", "resource URI segment must be UTF-8"))
}

pub(crate) async fn read_resource_contents(
    engine: &Engine,
    uri: &str,
) -> nofy_agent_client::Result<(&'static str, String)> {
    match uri {
        ENVELOPE_SCHEMA_URI => {
            return Ok((
                "application/schema+json",
                serde_json::to_string(&envelope_schema())?,
            ));
        }
        OPERATIONS_CATALOG_URI => {
            return Ok((
                "application/json",
                serde_json::to_string(&engine.operation_view().catalog())?,
            ));
        }
        _ => {}
    }

    let url =
        url::Url::parse(uri).map_err(|_| Error::new("local_input", "invalid Nofy resource URI"))?;
    if url.scheme() != "nofy"
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(Error::new("local_input", "unsupported resource URI"));
    }
    let parts: Vec<_> = url.path_segments().into_iter().flatten().collect();
    match (url.host_str(), parts.as_slice()) {
        (Some("projects"), [project_segment, "export"]) => {
            engine.require_operation("project.export")?;
            let project_id = decode_uri_segment(project_segment)?;
            let mut query = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for (k, v) in url.query_pairs() {
                if !seen.insert(k.to_string()) {
                    return Err(Error::new(
                        "local_input",
                        "duplicate resource query parameter",
                    ));
                }
                match k.as_ref() {
                    "format" if matches!(v.as_ref(), "source" | "archive") => {}
                    "offset" | "limit" if v.parse::<u64>().is_ok() => {}
                    _ => {
                        return Err(Error::new(
                            "local_input",
                            "project export resource accepts format=source|archive and numeric offset/limit",
                        ));
                    }
                }
                query.push((k.into_owned(), v.into_owned()));
            }
            let text = engine
                .client
                .request(
                    "GET",
                    &["api", "v1", "projects", &project_id, "export"],
                    &query,
                    None,
                )
                .await?
                .text;
            Ok(("application/json", text))
        }
        _ => Err(Error::new(
            "local_input",
            "resource URI is outside registered schemas and project exports",
        )),
    }
}

pub async fn serve_stdio(engine: Engine) -> anyhow::Result<()> {
    engine.client.authorize().await?;
    let running = NofyServer::stdio(engine)
        .serve(rmcp::transport::stdio())
        .await?;
    running.waiting().await?;
    Ok(())
}

#[derive(Clone)]
struct HttpAuth {
    engine: Engine,
}

async fn authenticate(
    axum::extract::State(state): axum::extract::State<HttpAuth>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(token) = bearer(request.headers()) else {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            [("www-authenticate", "Bearer")],
            axum::Json(json!({"error": "Bearer token required"})),
        )
            .into_response();
    };
    match state.engine.for_token(token).client.authorize().await {
        Ok(_) => next.run(request).await,
        Err(error) => {
            let status = if error.code == "unauthorized" {
                axum::http::StatusCode::UNAUTHORIZED
            } else if error.code == "forbidden" {
                axum::http::StatusCode::FORBIDDEN
            } else {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            };
            (
                status,
                axum::Json(json!({"error": {"code": error.code, "message": error.message}})),
            )
                .into_response()
        }
    }
}

fn is_loopback_host_header(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        inside
    } else {
        trimmed.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

async fn require_loopback_host(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let allowed = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_loopback_host_header);
    if !allowed {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(json!({"error": "untrusted Host header"})),
        )
            .into_response();
    }
    next.run(request).await
}

pub fn http_router(
    mut engine: Engine,
    origins: Vec<String>,
    hosts: Vec<String>,
    cancel: CancellationToken,
) -> axum::Router {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };
    engine.client = engine.client.without_token();
    let server = NofyServer::http(engine.clone());
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_allowed_origins(origins)
        .enforce_origin_validation()
        .with_cancellation_token(cancel);
    config.max_request_body_bytes = 32 * 1024 * 1024;
    let enforce_default_loopback = hosts.is_empty();
    if !enforce_default_loopback {
        config = config.with_allowed_hosts(hosts);
    }
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let router = axum::Router::new().nest_service("/mcp", service).layer(
        axum::middleware::from_fn_with_state(HttpAuth { engine }, authenticate),
    );
    if enforce_default_loopback {
        router.layer(axum::middleware::from_fn(require_loopback_host))
    } else {
        router
    }
}

pub fn check_listen(address: SocketAddr, allow_non_loopback: bool) -> Result<(), String> {
    if address.ip().is_loopback() {
        return Ok(());
    }
    if !allow_non_loopback {
        return Err(format!(
            "refusing to listen on non-loopback address {address}: the MCP HTTP server is plain HTTP \
             with Bearer tokens; pass --allow-non-loopback only behind TLS termination or a tunnel"
        ));
    }
    eprintln!(
        "warning: MCP HTTP server listening on non-loopback {address} without TLS; \
         access tokens are sent in clear text unless a TLS proxy or tunnel protects this port"
    );
    Ok(())
}

fn effective_allowed_hosts(listen: SocketAddr, hosts: Vec<String>) -> Vec<String> {
    if !hosts.is_empty() {
        return hosts;
    }
    let mut defaults = vec![listen.to_string()];
    if listen.port() == 80 {
        defaults.push(match listen.ip() {
            std::net::IpAddr::V4(ip) => ip.to_string(),
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        });
    }
    if listen.ip().is_loopback() {
        defaults.push(format!("localhost:{}", listen.port()));
        if listen.port() == 80 {
            defaults.push("localhost".into());
        }
    }
    defaults
}

pub async fn serve_http(
    engine: Engine,
    listen: SocketAddr,
    allow_non_loopback: bool,
    origins: Vec<String>,
    hosts: Vec<String>,
) -> anyhow::Result<()> {
    check_listen(listen, allow_non_loopback).map_err(anyhow::Error::msg)?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let bound = listener.local_addr()?;
    let hosts = effective_allowed_hosts(bound, hosts);
    let cancel = CancellationToken::new();
    let shutdown = cancel.clone();
    eprintln!("Nofy MCP listening at http://{bound}/mcp");
    axum::serve(listener, http_router(engine, origins, hosts, cancel))
        .with_graceful_shutdown(async move {
            let _ = nofy_tty_utils::shutdown_signal().await;
            shutdown.cancel();
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_client::{KernelClient, lookup_mcp_tool, operations};
    use std::{collections::BTreeSet, time::Duration};

    #[test]
    fn mcp_tools_list_meets_hard_byte_and_count_budgets_across_all_profiles() {
        let run = build_list_tools_result(ToolsetMask::RUN).unwrap();
        let run_bytes = serde_json::to_vec(&run).unwrap().len();
        assert!(
            run.tools.len() <= 15,
            "run profile exceeded tool budget: {}",
            run.tools.len()
        );
        assert!(
            run_bytes <= 16 * 1024,
            "run profile exceeded 16 KB byte budget: {run_bytes} bytes"
        );

        let build = build_list_tools_result(ToolsetMask::BUILD).unwrap();
        let build_bytes = serde_json::to_vec(&build).unwrap().len();
        assert!(
            build.tools.len() <= 20,
            "build profile exceeded tool budget: {}",
            build.tools.len()
        );
        assert!(
            build_bytes <= 24 * 1024,
            "build profile exceeded 24 KB byte budget: {build_bytes} bytes"
        );

        let full = build_list_tools_result(ToolsetMask::FULL).unwrap();
        let full_bytes = serde_json::to_vec(&full).unwrap().len();
        assert!(
            full.tools.len() <= 42,
            "full profile exceeded tool budget: {}",
            full.tools.len()
        );
        assert!(
            full_bytes <= 48 * 1024,
            "full profile exceeded 48 KB byte budget: {full_bytes} bytes"
        );

        // Verify metrics report identical counts and exact serialized byte sizes.
        let metrics = mcp_metrics().unwrap();
        assert_eq!(
            metrics["run"]["tools"].as_u64(),
            Some(run.tools.len() as u64)
        );
        assert_eq!(metrics["run"]["bytes"].as_u64(), Some(run_bytes as u64));
        assert_eq!(
            metrics["build"]["tools"].as_u64(),
            Some(build.tools.len() as u64)
        );
        assert_eq!(metrics["build"]["bytes"].as_u64(), Some(build_bytes as u64));
        assert_eq!(
            metrics["full"]["tools"].as_u64(),
            Some(full.tools.len() as u64)
        );
        assert_eq!(metrics["full"]["bytes"].as_u64(), Some(full_bytes as u64));
        assert!(metrics["eval"]["tools"].as_u64().is_some());
        assert!(metrics["ops"]["tools"].as_u64().is_some());
    }

    #[test]
    fn mcp_tools_enforce_four_slimming_rules_and_exclude_cli_only_credentials() {
        let full = build_list_tools_result(ToolsetMask::FULL).unwrap();
        assert_eq!(full.tools.len(), 41);

        let mut seen = BTreeSet::new();
        for tool in &full.tools {
            let name = tool.name.as_ref();
            assert!(seen.insert(name.to_owned()), "duplicate tool {name}");
            assert_ne!(name, "nofy_credential_put");
            assert_ne!(name, "nofy_credential_delete");

            let spec = lookup_mcp_tool(name).expect("registered protocol spec");
            // Rule 1: no per-tool outputSchema inlining.
            assert!(
                tool.output_schema.is_none(),
                "{name} must not inline outputSchema"
            );
            // Rule 2: description is spec.summary verbatim (no repeated tail).
            assert_eq!(tool.description.as_deref(), Some(spec.summary));
            // Rule 4: annotations driven directly from spec.read_only / spec.idempotent.
            let ann = tool.annotations.as_ref().expect("annotations");
            assert_eq!(ann.read_only_hint, Some(spec.read_only));
            assert_eq!(ann.destructive_hint, Some(!spec.read_only));
            assert_eq!(ann.idempotent_hint, Some(spec.idempotent));
        }

        // Only credential.put and credential.delete are omitted from MCP.
        let cli_only: Vec<_> = operations()
            .iter()
            .filter(|spec| spec.mcp_tool.is_none())
            .map(|spec| spec.operation)
            .collect();
        assert_eq!(cli_only, ["credential.put", "credential.delete"]);
    }

    #[tokio::test]
    async fn envelope_schema_resource_is_listed_and_readable() {
        let resources = list_static_resources();
        assert!(
            resources.iter().any(|r| r.uri == ENVELOPE_SCHEMA_URI),
            "nofy://schemas/envelope must be listed"
        );
        let client = KernelClient::new("http://127.0.0.1:1", None, Duration::from_secs(1)).unwrap();
        let engine = Engine::new(client).with_operation_view(OperationView::mcp(ToolsetMask::RUN));
        let (mime, text) = read_resource_contents(&engine, ENVELOPE_SCHEMA_URI)
            .await
            .unwrap();
        assert_eq!(mime, "application/schema+json");
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, envelope_schema());
        assert!(parsed["properties"]["protocol"].is_object());
        assert!(parsed["properties"]["status"].is_object());
        assert!(
            parsed["properties"]
                .as_object()
                .unwrap()
                .contains_key("data")
        );
    }

    #[test]
    fn loopback_listen_is_allowed_and_non_loopback_requires_opt_in() {
        for loopback in ["127.0.0.1:7332", "[::1]:7332", "127.0.0.2:1"] {
            assert!(check_listen(loopback.parse().unwrap(), false).is_ok());
        }
        for exposed in ["0.0.0.0:7332", "[::]:7332", "192.168.1.5:7332"] {
            let address = exposed.parse().unwrap();
            assert!(check_listen(address, false).is_err(), "{exposed}");
            assert!(check_listen(address, true).is_ok(), "{exposed}");
        }
    }

    #[test]
    fn empty_allowed_hosts_defaults_to_the_listening_address() {
        assert_eq!(
            effective_allowed_hosts("127.0.0.1:7332".parse().unwrap(), vec![]),
            vec!["127.0.0.1:7332", "localhost:7332"]
        );
        assert_eq!(
            effective_allowed_hosts("[::1]:7332".parse().unwrap(), vec![]),
            vec!["[::1]:7332", "localhost:7332"]
        );
        assert_eq!(
            effective_allowed_hosts("192.168.1.5:7332".parse().unwrap(), vec![]),
            vec!["192.168.1.5:7332"]
        );
        assert_eq!(
            effective_allowed_hosts(
                "127.0.0.1:7332".parse().unwrap(),
                vec!["mcp.example.com".into()]
            ),
            vec!["mcp.example.com"]
        );
    }

    #[tokio::test]
    async fn default_allowed_hosts_rejects_mismatched_host_headers_against_dns_rebinding() {
        let auth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth_addr = auth_listener.local_addr().unwrap();
        let auth_app = axum::Router::new().fallback(|| async {
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({"protocol": nofy_agent_client::PROTOCOL, "scopes": ["read"]})),
            )
        });
        let auth_server = tokio::spawn(async move {
            axum::serve(auth_listener, auth_app).await.unwrap();
        });
        let client =
            KernelClient::new(&format!("http://{auth_addr}"), None, Duration::from_secs(5))
                .unwrap();
        let engine = Engine::new(client);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bound = listener.local_addr().unwrap();
        let hosts = effective_allowed_hosts(bound, vec![]);
        let cancel = CancellationToken::new();
        let router = http_router(engine, vec![], hosts, cancel.clone());
        let mcp_server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let http = reqwest::Client::new();
        let url = format!("http://{bound}/mcp");
        let rebind = http
            .post(&url)
            .bearer_auth("test-token")
            .header(reqwest::header::HOST, "attacker.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(rebind.status(), reqwest::StatusCode::FORBIDDEN);

        let wrong_port = http
            .post(&url)
            .bearer_auth("test-token")
            .header(reqwest::header::HOST, "127.0.0.1:1")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_port.status(), reqwest::StatusCode::FORBIDDEN);

        let matched = http
            .post(&url)
            .bearer_auth("test-token")
            .header(reqwest::header::HOST, bound.to_string())
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_ne!(matched.status(), reqwest::StatusCode::FORBIDDEN);

        cancel.cancel();
        mcp_server.abort();
        auth_server.abort();
    }

    #[test]
    fn uri_segment_decodes_without_double_encoding_and_host_guard_blocks_non_loopback() {
        assert_eq!(decode_uri_segment("my%20project").unwrap(), "my project");
        assert!(decode_uri_segment("bad%2").is_err());

        assert!(is_loopback_host_header("localhost"));
        assert!(is_loopback_host_header("localhost:8080"));
        assert!(is_loopback_host_header("127.0.0.1:4321"));
        assert!(is_loopback_host_header("[::1]:4321"));
        assert!(!is_loopback_host_header("attacker.example"));
        assert!(!is_loopback_host_header("attacker.example:8080"));
        assert!(!is_loopback_host_header(""));
    }
}
