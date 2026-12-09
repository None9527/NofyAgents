//! Protocol discovery (`GET /api/v1/protocol`), schema lookup (`POST /api/v1/schema`),
//! and canonical decimal event cursor parsing for `nofy.kernel/v2`.

use super::*;
use nofy_protocol::{ExactU64, SchemaInput, ToolsetMask, capability_name};

pub(super) fn router() -> Router<KernelHost> {
    Router::new()
        .route("/api/v1/protocol", get(describe))
        .route("/api/v1/schema", post(schema))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DescribeQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    toolset: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    group: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none_bool")]
    include_details: Option<bool>,
}

async fn describe(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Query(query): Query<DescribeQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let mask = match &query.toolset {
        Some(raw) => ToolsetMask::parse(raw).map_err(|e| HostError::Invalid(e.to_string()))?,
        None => ToolsetMask::FULL,
    };
    let mut contract = nofy_protocol::kernel_protocol_value()
        .map_err(|_| HostError::Unavailable("invalid embedded kernel protocol".into()))?;
    let operations: Vec<nofy_protocol::OperationExport> =
        nofy_protocol::operations_for_mask(mask, false)
            .filter(|spec| match query.group.as_deref() {
                None => true,
                Some(group) => {
                    capability_name(spec.capability_bit) == group
                        || spec.operation == group
                        || spec
                            .operation
                            .split_once('.')
                            .is_some_and(|(prefix, _)| prefix == group)
                }
            })
            .map(nofy_protocol::OperationSpec::to_export)
            .collect();
    let scopes = host.auth.grants(&headers)?;
    let include_details = query.include_details.unwrap_or(false);
    let factories = if include_details {
        serde_json::to_value(host.registry.descriptors())
            .map_err(|e| HostError::Unavailable(e.to_string()))?
    } else {
        Value::Array(
            host.registry
                .descriptors()
                .into_iter()
                .map(|desc| {
                    json!({
                        "factory": desc.factory,
                        "revision": desc.revision,
                        "kind": desc.kind,
                    })
                })
                .collect(),
        )
    };
    let ext_metadata = host.describe_extensions_metadata(&headers).await?;

    if let Some(root) = contract.as_object_mut() {
        for (key, value) in ext_metadata {
            if !matches!(
                key.as_str(),
                "protocol"
                    | "contract_revision"
                    | "transports"
                    | "authentication"
                    | "events"
                    | "workspace_changes"
                    | "semantics"
                    | "scopes"
                    | "toolset"
                    | "operations"
                    | "sse_streams"
                    | "factories"
                    | "capabilities"
            ) {
                root.insert(key, value);
            }
        }
        root.insert("toolset".into(), json!(mask.canonical_name()));
        root.insert("scopes".into(), json!(scopes));
        root.insert("operations".into(), json!(operations));
        root.insert("sse_streams".into(), json!(nofy_protocol::SSE_STREAMS));
        root.insert("factories".into(), factories);
        root.insert("capabilities".into(), development::capabilities(&host));
    }
    Ok(Json(contract))
}

async fn schema(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(request): Json<SchemaInput>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    schema_for_request(&host, &headers, &request)
        .await
        .map(Json)
}

/// Resolve any `schema` request (`operation`, `factory`, or extension-backed `preset`/`package`).
pub(crate) async fn schema_for_request(
    host: &KernelHost,
    headers: &HeaderMap,
    request: &SchemaInput,
) -> Result<Value> {
    let selected = usize::from(request.operation.is_some())
        + usize::from(request.factory.is_some())
        + usize::from(request.preset.is_some())
        + usize::from(request.package.is_some());
    if selected != 1 {
        return Err(HostError::Invalid(
            "schema request requires exactly one of: operation, factory, preset, or package".into(),
        ));
    }
    if let Some(op_name) = &request.operation {
        let spec = nofy_protocol::lookup_operation(op_name).ok_or(HostError::NotFound)?;
        return Ok(json!({
            "kind": "operation",
            "operation": spec.operation,
            "mcp_tool": spec.mcp_tool,
            "read_only": spec.read_only,
            "idempotent": spec.idempotent,
            "requires_explicit_revision": spec.requires_explicit_revision,
            "capability": capability_name(spec.capability_bit),
            "required_scopes": spec.required_scopes,
            "cli_path": spec.cli_path,
            "positional_args": spec.positional_args,
            "http_method": spec.http_method,
            "http_route": spec.http_route,
            "summary": spec.summary,
            "input_schema": spec.detailed_input_schema(),
        }));
    }
    if let Some(factory_name) = &request.factory {
        let descriptor = host
            .registry
            .descriptors()
            .into_iter()
            .find(|desc| desc.factory == *factory_name)
            .ok_or(HostError::NotFound)?;
        let required_dependencies = match &request.config {
            Some(config) => Some(
                host.registry
                    .required_dependencies(factory_name, &Value::Object(config.0.clone()))?,
            ),
            None => None,
        };
        let mut response = json!({
            "kind": "factory",
            "factory": descriptor.factory,
            "descriptor": descriptor,
        });
        if let Some(deps) = required_dependencies
            && let Some(obj) = response.as_object_mut()
        {
            obj.insert("required_dependencies".into(), json!(deps));
        }
        return Ok(response);
    }
    host.resolve_extension_schema(headers, request)
        .await?
        .ok_or(HostError::NotFound)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EventPage {
    #[serde(default = "zero_cursor")]
    after: String,
    #[serde(default = "default_event_limit")]
    pub limit: usize,
}

fn zero_cursor() -> String {
    "0".into()
}

fn default_event_limit() -> usize {
    100
}

impl EventPage {
    fn parse_cursor(value: &str) -> Result<u64> {
        ExactU64::parse_cursor(value)
            .map(ExactU64::value)
            .map_err(|_| HostError::Invalid("invalid event cursor".into()))
    }

    pub(super) fn cursor(&self) -> Result<u64> {
        if !(1..=1000).contains(&self.limit) {
            return Err(HostError::Invalid(
                "event page limit must be 1..=1000".into(),
            ));
        }
        Self::parse_cursor(&self.after)
    }

    pub(super) fn resume_after(&self, headers: &HeaderMap) -> Result<u64> {
        let after = self.cursor()?;
        match headers.get("last-event-id") {
            Some(value) => Self::parse_cursor(
                value
                    .to_str()
                    .map_err(|_| HostError::Invalid("invalid Last-Event-ID".into()))?,
            ),
            None => Ok(after),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(after: &str) -> EventPage {
        EventPage {
            after: after.into(),
            limit: 100,
        }
    }

    #[test]
    fn event_cursor_rejects_aliases_and_overflow() {
        for invalid in [
            "",
            "01",
            "+1",
            "-1",
            "1.0",
            " 1",
            "1e3",
            "9223372036854775808",
            "18446744073709551616",
        ] {
            assert!(page(invalid).cursor().is_err(), "{invalid}");
        }
        assert_eq!(page("9007199254740993").cursor().unwrap(), 9007199254740993);
        assert_eq!(
            page("9223372036854775807").cursor().unwrap(),
            i64::MAX as u64
        );
        assert!(
            EventPage {
                limit: 0,
                ..page("0")
            }
            .cursor()
            .is_err()
        );
        assert!(
            EventPage {
                limit: 1001,
                ..page("0")
            }
            .cursor()
            .is_err()
        );
    }

    #[test]
    fn resume_header_wins_without_rounding() {
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", "9007199254740993".parse().unwrap());
        assert_eq!(page("7").resume_after(&headers).unwrap(), 9007199254740993);
        headers.insert("last-event-id", "01".parse().unwrap());
        assert!(page("7").resume_after(&headers).is_err());
    }

    #[test]
    fn discovery_describes_v2_single_track_contract() {
        let contract = nofy_protocol::kernel_protocol_value().unwrap();
        assert_eq!(contract["protocol"], nofy_protocol::KERNEL_PROTOCOL_V2);
        assert_eq!(contract["transports"], json!(["http-sse"]));
        assert_eq!(contract["events"]["cursor_max"], i64::MAX.to_string());
        assert_eq!(contract["authentication"]["token_in_url"], false);
        assert_eq!(contract["semantics"]["single_track"], true);
    }
}
