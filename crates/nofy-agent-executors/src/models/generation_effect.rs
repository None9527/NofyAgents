//! Native codec effect classification. The policy belongs to installed Host
//! code/configuration, never to a model request or mutable release module.
//! Business schema values are not interpreted as tool/transport instructions.
use super::{connection::Connection, invalid, native::NativeCodec, program::Protocol};
use nofy_agent_runtime::{
    Error, model::physical::GenerationEffectAuthority, system::content_digest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedGenerationRoute {
    pub base_url: String,
    pub model: String,
    pub codec: NativeCodec,
    /// Exact credential reference in the Host's installed credential authority.
    /// None permits an explicitly trusted unauthenticated endpoint only.
    pub credential_reference: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct GenerationRoutePolicy {
    grants: Vec<TrustedGenerationRoute>,
}
impl GenerationRoutePolicy {
    pub fn with_trusted_routes(grants: Vec<TrustedGenerationRoute>) -> Result<Self, Error> {
        if grants.len() > 1024 {
            return Err(invalid("too many trusted generation routes"));
        }
        for grant in &grants {
            let base = reqwest::Url::parse(&grant.base_url)
                .map_err(|_| invalid("invalid trusted generation route"))?;
            if grant.base_url.len() > 4096
                || base.as_str() != grant.base_url
                || !matches!(base.scheme(), "http" | "https")
                || base.host_str().is_none()
                || !base.username().is_empty()
                || base.password().is_some()
                || base.query().is_some()
                || base.fragment().is_some()
                || !base.path().ends_with('/')
                || grant.model.trim().is_empty()
                || grant.model.len() > 256
                || grant.credential_reference.as_ref().is_some_and(|r| {
                    r.is_empty()
                        || r.len() > 128
                        || !r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
            {
                return Err(invalid("invalid trusted generation route"));
            }
        }
        Ok(Self { grants })
    }
}

pub(super) struct BoundGenerationAuthority<'a> {
    route: &'a str,
    wire: &'a [u8],
    identity: String,
}
impl GenerationEffectAuthority for BoundGenerationAuthority<'_> {
    fn certify_generation_only(&self, route: &str, body: &[u8]) -> Option<String> {
        (route == self.route && body == self.wire).then(|| self.identity.clone())
    }
}

fn path_for(codec: NativeCodec) -> &'static str {
    match codec {
        NativeCodec::ChatCompletionsV1 | NativeCodec::ChatCompletionsV2 => "chat/completions",
        NativeCodec::ResponsesV1 | NativeCodec::ResponsesV2 => "responses",
        NativeCodec::MessagesV1 | NativeCodec::MessagesV2 | NativeCodec::MessagesV3 => "messages",
    }
}

fn official_base(codec: NativeCodec, base: &str) -> bool {
    match codec {
        NativeCodec::ChatCompletionsV1 | NativeCodec::ChatCompletionsV2 => matches!(
            base,
            "https://api.openai.com/v1/"
                | "https://api.deepseek.com/v1/"
                | "https://api.deepseek.com/"
        ),
        NativeCodec::ResponsesV1 | NativeCodec::ResponsesV2 => base == "https://api.openai.com/v1/",
        NativeCodec::MessagesV1 | NativeCodec::MessagesV2 | NativeCodec::MessagesV3 => {
            base == "https://api.anthropic.com/v1/"
        }
    }
}
fn keys(value: &Value, allowed: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.keys().all(|key| allowed.contains(&key.as_str())))
}
fn local_tools(body: &Value, codec: NativeCodec) -> bool {
    let Some(tools) = body.get("tools") else {
        return true;
    };
    tools.as_array().is_some_and(|tools| {
        tools.iter().all(|tool| match codec {
            NativeCodec::ChatCompletionsV1 | NativeCodec::ChatCompletionsV2 => {
                tool["type"] == "function"
                    && keys(tool, &["type", "function"])
                    && keys(
                        &tool["function"],
                        &["name", "description", "parameters", "strict"],
                    )
                    && tool
                        .get("function")
                        .and_then(|function| function.get("name"))
                        .is_some_and(Value::is_string)
            }
            NativeCodec::ResponsesV1 | NativeCodec::ResponsesV2 => {
                tool["type"] == "function"
                    && keys(
                        tool,
                        &["type", "name", "description", "parameters", "strict"],
                    )
                    && tool["name"].is_string()
            }
            NativeCodec::MessagesV1 | NativeCodec::MessagesV2 | NativeCodec::MessagesV3 => {
                keys(
                    tool,
                    &[
                        "name",
                        "description",
                        "input_schema",
                        "strict",
                        "cache_control",
                    ],
                ) && tool["name"].is_string()
                    && tool["input_schema"].is_object()
            }
        })
    })
}
fn allowed_message_blocks(body: &Value, codec: NativeCodec) -> bool {
    match codec {
        NativeCodec::ResponsesV1 | NativeCodec::ResponsesV2 => {
            body["input"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .all(|item| match item.get("type").and_then(Value::as_str) {
                        None => matches!(
                            item["role"].as_str(),
                            Some("user" | "assistant" | "system" | "developer")
                        ),
                        Some(
                            "message" | "function_call" | "function_call_output" | "reasoning",
                        ) => true,
                        _ => false,
                    })
            })
        }
        NativeCodec::MessagesV1 | NativeCodec::MessagesV2 | NativeCodec::MessagesV3 => {
            body["messages"].as_array().is_some_and(|messages| {
                messages.iter().all(|message| {
                    matches!(message["role"].as_str(), Some("user" | "assistant"))
                        && message["content"].as_array().is_some_and(|blocks| {
                            blocks.iter().all(|block| {
                                matches!(
                                    block["type"].as_str(),
                                    Some(
                                        "text"
                                            | "image"
                                            | "tool_use"
                                            | "tool_result"
                                            | "thinking"
                                            | "redacted_thinking"
                                    )
                                )
                            })
                        })
                })
            })
        }
        NativeCodec::ChatCompletionsV1 | NativeCodec::ChatCompletionsV2 => {
            body["messages"].as_array().is_some_and(|messages| {
                messages.iter().all(|message| {
                    matches!(
                        message["role"].as_str(),
                        Some("user" | "assistant" | "system" | "developer" | "tool" | "function")
                    ) && message.get("tool_calls").is_none_or(|calls| {
                        calls.as_array().is_some_and(|calls| {
                            calls.iter().all(|call| call["type"] == "function")
                        })
                    })
                })
            })
        }
    }
}
fn pure_body(codec: NativeCodec, model: &str, body: &Value) -> bool {
    if body["model"].as_str() != Some(model)
        || !local_tools(body, codec)
        || !allowed_message_blocks(body, codec)
    {
        return false;
    }
    match codec {
        NativeCodec::ChatCompletionsV1 | NativeCodec::ChatCompletionsV2 => {
            keys(
                body,
                &[
                    "model",
                    "messages",
                    "stream",
                    "stream_options",
                    "tools",
                    "tool_choice",
                    "max_completion_tokens",
                    "max_tokens",
                    "temperature",
                    "top_p",
                    "reasoning_effort",
                    "response_format",
                    "store",
                ],
            ) && body.get("store").is_none_or(|v| v == false)
        }
        NativeCodec::ResponsesV1 | NativeCodec::ResponsesV2 => {
            keys(
                body,
                &[
                    "model",
                    "input",
                    "stream",
                    "store",
                    "tools",
                    "max_output_tokens",
                    "temperature",
                    "top_p",
                    "prompt_cache_key",
                    "reasoning",
                    "tool_choice",
                    "text",
                ],
            ) && body["store"] == false
        }
        NativeCodec::MessagesV1 | NativeCodec::MessagesV2 | NativeCodec::MessagesV3 => keys(
            body,
            &[
                "model",
                "messages",
                "max_tokens",
                "stream",
                "system",
                "tools",
                "tool_choice",
                "thinking",
                "output_config",
                "temperature",
                "top_p",
            ],
        ),
    }
}

/// Inspect the in-memory body rendered by the hash-verified installed codec,
/// then bind the classification to the exact encoded wire slice and route.
/// No reparse or extra inference, and no clone of the long context.
pub(super) fn classify<'a>(
    connection: &Connection,
    program: &Protocol,
    model: &str,
    path: &str,
    body: &Value,
    wire: &'a [u8],
    route: &'a str,
) -> Result<Option<BoundGenerationAuthority<'a>>, Error> {
    let Some(codec) = program.native_codec else {
        return Ok(None);
    };
    if !connection.resilient
        || !program
            .native_codec
            .is_some_and(|codec| codec.validates_control(&program.source))
        || path != path_for(codec)
        || !pure_body(codec, model, body)
        || connection.config.proxy_url.is_some()
        || !connection.config.query.is_empty()
        || !connection.config.tls.system_roots
        || !connection.config.tls.roots_pem.is_empty()
        || connection.config.tls.identity_ref.is_some()
        || !connection.config.headers.keys().all(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "openai-organization" | "openai-project" | "anthropic-version"
            )
        })
        || !connection
            .config
            .header_credentials
            .keys()
            .all(|name| matches!(name.as_str(), "authorization" | "x-api-key" | "api-key"))
        || connection.config.header_credentials.len() > 1
        || connection
            .config
            .header_credentials
            .iter()
            .any(|(name, binding)| {
                if name == "authorization" {
                    binding.prefix != "Bearer "
                } else {
                    !binding.prefix.is_empty()
                }
            })
    {
        return Ok(None);
    }
    let credentials = connection
        .config
        .header_credentials
        .values()
        .next()
        .map(|binding| binding.reference.as_str());
    let explicit = connection.generation_policy.grants.iter().find(|grant| {
        grant.base_url == connection.config.base_url
            && grant.model == model
            && grant.codec == codec
            && grant.credential_reference.as_deref() == credentials
    });
    let official = official_base(codec, &connection.config.base_url)
        && !connection.config.allow_private_networks
        && !connection.config.allow_insecure_http;
    if !official && explicit.is_none() {
        return Ok(None);
    }
    let identity = content_digest(&(
        "native-generation-effect-v1",
        if official { "official" } else { "deployment" },
        explicit,
        route,
        connection.credentials.identity(),
        codec,
    ))?;
    Ok(Some(BoundGenerationAuthority {
        route,
        wire,
        identity,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn native_effect_classifier_rejects_hosted_storage_and_unrecognized_fields() {
        let chat = json!({"model":"m","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"function","function":{"name":"x","parameters":{"type":"object","properties":{"store":{"type":"boolean"}}}}}]});
        assert!(pure_body(NativeCodec::ChatCompletionsV1, "m", &chat));
        let mut response = json!({"model":"m","input":[{"role":"user","content":"hi"}],"store":false,"tools":[{"type":"function","name":"x","parameters":{"type":"object"}}]});
        assert!(pure_body(NativeCodec::ResponsesV1, "m", &response));
        response["store"] = json!(true);
        assert!(!pure_body(NativeCodec::ResponsesV1, "m", &response));
        response["store"] = json!(false);
        response["tools"] = json!([{"type":"web_search"}]);
        assert!(!pure_body(NativeCodec::ResponsesV1, "m", &response));
        response["tools"] = json!([]);
        response["background"] = json!(true);
        assert!(!pure_body(NativeCodec::ResponsesV1, "m", &response));
        let messages = json!({"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],"tools":[{"name":"x","input_schema":{"type":"object"}}]});
        assert!(pure_body(NativeCodec::MessagesV2, "m", &messages));
        let mut hosted = messages.clone();
        hosted["tools"] = json!([{"type":"web_search","name":"search"}]);
        assert!(!pure_body(NativeCodec::MessagesV2, "m", &hosted));
    }
}
