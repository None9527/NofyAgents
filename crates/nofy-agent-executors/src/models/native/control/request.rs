use super::super::value::{Result, field, nullable_array, reject};
use super::{Provider, has_tools, put, retry_state, schema_strict, setting, strings};
use crate::models::{failure, json_resilience};
use nofy_agent_runtime::model::ModelFailure;
use serde_json::{Value, json};

pub(super) fn request(input: &Value, cap: usize, provider: Provider) -> Result<Value> {
    if field(input, "request_message_projection").as_bool() != Some(true) {
        return Err(failure("request_message_projection_contract"));
    }
    exchange(
        json!({
            "model":field(input,"model"),"request":field(input,"request"),
            "trail":[],"attempt":0,"admission":field(input,"admission"),
            "strict_tools_disabled":false,"structured_format_disabled":false,"deferred_messages":true,
        }),
        cap,
        provider,
    )
}

pub(super) fn exchange(mut state: Value, cap: usize, provider: Provider) -> Result<Value> {
    let request = field(&state, "request");
    let s = field(request, "settings");
    let tools = nullable_array(field(request, "tools"))?;
    let hosted = nullable_array(field(s, "hosted_tools"))?;
    let strict_disabled = field(&state, "strict_tools_disabled")
        .as_bool()
        .unwrap_or(false);
    let format_disabled = field(&state, "structured_format_disabled")
        .as_bool()
        .unwrap_or(false)
        || (setting(s, "structured_output_fallback", "auto") == "prompt" && has_tools(request)?);
    let streaming = field(s, "stream").as_bool().unwrap_or(true);
    if field(&state, "deferred_messages").as_bool() != Some(true) {
        return Err(failure("request_message_projection_contract"));
    }
    let mut projected = nullable_array(field(request, "messages"))?.to_vec();
    let mut body = json!({"model":field(&state,"model"),"stream":streaming});
    match provider {
        Provider::Chat if streaming => {
            put(&mut body, "stream_options", json!({"include_usage":true}))?
        }
        Provider::Responses => put(&mut body, "store", json!(false))?,
        _ => {}
    }
    let choice = field(s, "tool_choice");
    let mode = setting(s, "strict_tools", "off");
    let mut mapped = Vec::new();
    if provider != Provider::Messages || choice != "none" {
        if provider == Provider::Chat && (mode == "off" || strict_disabled) {
            mapped.extend(tools.iter().cloned());
        } else {
            for tool in tools {
                let f = field(tool, "function");
                let schema = field(f, "parameters");
                let strict = if mode == "off" || strict_disabled {
                    None
                } else {
                    schema_strict(schema)?
                };
                if strict.is_none() && mode == "require" && !strict_disabled {
                    return Err(reject(
                        "strict_tool_schema",
                        &format!(
                            "tool schema cannot be expressed in strict mode: {}",
                            field(f, "name").as_str().unwrap_or("")
                        ),
                    ));
                }
                let is_strict = strict.is_some();
                let parameters = strict.unwrap_or_else(|| schema.clone());
                let mut func = match provider {
                    Provider::Chat | Provider::Responses => {
                        json!({"name":field(f,"name"),"parameters":parameters})
                    }
                    Provider::Messages => json!({"name":field(f,"name"),"input_schema":parameters}),
                };
                if !field(f, "description").is_null() {
                    put(&mut func, "description", field(f, "description").clone())?;
                }
                if is_strict {
                    put(&mut func, "strict", json!(true))?;
                }
                let wire = match provider {
                    Provider::Chat => json!({"type":"function","function":func}),
                    Provider::Responses => {
                        put(&mut func, "type", json!("function"))?;
                        func
                    }
                    Provider::Messages => func,
                };
                mapped.push(wire);
            }
        }
        if provider != Provider::Chat {
            mapped.extend(hosted.iter().cloned());
        }
    }
    let output = field(s, "max_output_tokens");
    let output = if output.is_null() {
        field(field(&state, "admission"), "max_output_tokens")
    } else {
        output
    };
    match provider {
        Provider::Chat if !output.is_null() => {
            put(&mut body, "max_completion_tokens", output.clone())?
        }
        Provider::Responses if !output.is_null() => {
            put(&mut body, "max_output_tokens", output.clone())?
        }
        Provider::Messages => {
            put(
                &mut body,
                "max_tokens",
                if output.is_null() {
                    json!(4096)
                } else {
                    output.clone()
                },
            )?;
        }
        _ => {}
    }
    for key in ["temperature", "top_p"] {
        if !field(s, key).is_null() {
            put(&mut body, key, field(s, key).clone())?;
        }
    }
    let effort = field(s, "reasoning_effort");
    match provider {
        Provider::Chat if !effort.is_null() => put(&mut body, "reasoning_effort", effort.clone())?,
        Provider::Responses => {
            let mut reasoning = serde_json::Map::new();
            if !effort.is_null() {
                reasoning.insert("effort".into(), effort.clone());
            }
            let summary = field(s, "reasoning_summary");
            if !summary.is_null() && summary != "none" {
                reasoning.insert("summary".into(), summary.clone());
            }
            if !reasoning.is_empty() {
                put(&mut body, "reasoning", Value::Object(reasoning))?;
            }
            if !field(s, "prompt_cache_key").is_null() {
                put(
                    &mut body,
                    "prompt_cache_key",
                    field(s, "prompt_cache_key").clone(),
                )?;
            }
        }
        Provider::Messages if !effort.is_null() && effort != "none" && effort != "minimal" => {
            put(
                &mut body,
                "thinking",
                json!({"type":"adaptive","display":"summarized"}),
            )?;
            put(
                &mut body,
                "output_config",
                json!({"effort":if effort=="xhigh"{json!("high")}else{effort.clone()}}),
            )?;
        }
        _ => {}
    }
    if !choice.is_null() && (provider != Provider::Messages || choice != "none") {
        put(
            &mut body,
            "tool_choice",
            match provider {
                Provider::Chat if choice.is_object() => {
                    json!({"type":"function","function":{"name":field(choice,"function")}})
                }
                Provider::Responses if choice.is_object() => {
                    json!({"type":"function","name":field(choice,"function")})
                }
                Provider::Messages if choice.is_object() => {
                    json!({"type":"tool","name":field(choice,"function")})
                }
                Provider::Messages if choice == "required" => json!({"type":"any"}),
                Provider::Messages => json!({"type":"auto"}),
                _ => choice.clone(),
            },
        )?;
    }
    let schema = field(s, "json_schema");
    if !schema.is_null() {
        if provider == Provider::Messages {
            let schema_text = strings(schema, cap)?;
            let prompt = if choice != "none" {
                mapped.push(json!({"name":"StructuredOutput","description":"Submit only the final structured answer in value, without other tool calls.","input_schema":{"type":"object","required":["value"],"additionalProperties":false,"properties":{"value":{"description":format!("The value must satisfy this JSON Schema: {schema_text}")}}}}));
                format!(
                    "For the final answer call StructuredOutput with {{value: your_answer}}. Its value must satisfy {schema_text}. Do not combine finalization with other tools."
                )
            } else {
                format!("Return the final answer as JSON satisfying {schema_text}")
            };
            put(&mut body, "system", json!([{"type":"text","text":prompt}]))?;
        } else if format_disabled {
            let prompt = if schema == true {
                "Return the final answer as valid JSON.".into()
            } else {
                format!(
                    "Return the final answer as valid JSON matching this JSON Schema (no surrounding prose): {}",
                    strings(schema, cap)?
                )
            };
            projected.push(json!({"role":"system","content":prompt}));
        } else {
            projected.push(json!({"role":"system","content":"Return the final answer as JSON matching its declared schema."}));
            let format = if schema == true {
                json!({"type":"json_object"})
            } else {
                let strict = schema_strict(schema)?;
                let is_strict = strict.is_some();
                let wire_schema = strict.unwrap_or_else(|| schema.clone());
                if provider == Provider::Chat {
                    json!({"type":"json_schema","json_schema":{"name":"answer","strict":is_strict,"schema":wire_schema}})
                } else {
                    json!({"type":"json_schema","name":"answer","strict":is_strict,"schema":wire_schema})
                }
            };
            if provider == Provider::Chat {
                put(&mut body, "response_format", format)?;
            } else {
                put(&mut body, "text", json!({"format":format}))?;
            }
        }
    }
    if !mapped.is_empty() {
        put(&mut body, "tools", json!(mapped))?;
    }
    put(&mut state, "strict_tools_disabled", json!(strict_disabled))?;
    let path = match provider {
        Provider::Chat => {
            put(
                &mut state,
                "structured_format_disabled",
                json!(format_disabled),
            )?;
            put(
                &mut state,
                "message",
                json!({"role":"assistant","content":""}),
            )?;
            put(&mut state, "calls", json!([]))?;
            put(&mut state, "usage", json!({}))?;
            put(&mut state, "metadata", json!({}))?;
            put(&mut state, "stop", Value::Null)?;
            put(&mut state, "seen", json!(false))?;
            "chat/completions"
        }
        Provider::Responses => {
            put(
                &mut state,
                "structured_format_disabled",
                json!(format_disabled),
            )?;
            put(&mut state, "response", json!({}))?;
            put(&mut state, "items", json!([]))?;
            put(&mut state, "completed", json!([]))?;
            put(&mut state, "seen", json!(false))?;
            "responses"
        }
        Provider::Messages => {
            state
                .as_object_mut()
                .ok_or_else(|| failure("request_contract"))?
                .remove("structured_format_disabled");
            put(
                &mut state,
                "message",
                json!({"role":"assistant","content":[]}),
            )?;
            put(&mut state, "blocks", json!([]))?;
            put(&mut state, "arguments", json!([]))?;
            put(&mut state, "stopped", json!([]))?;
            put(&mut state, "usage", json!({}))?;
            "messages"
        }
    };
    Ok(
        json!({"path":path,"body":body,"mode":if streaming{"sse"}else{"json"},"state":state,"project_messages":projected}),
    )
}

pub(super) fn http_error(input: &Value, cap: usize, provider: Provider) -> Result<Value> {
    let status = field(input, "status")
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| failure("http_error_contract"))?;
    let body = field(input, "body").as_str().unwrap_or("");
    let state = field(input, "state");
    if state.is_object() && !field(state, "request").is_null() {
        let request = field(state, "request");
        let s = field(request, "settings");
        let lower = body.to_lowercase();
        let strict_off = field(state, "strict_tools_disabled")
            .as_bool()
            .unwrap_or(false);
        let format_off = field(state, "structured_format_disabled")
            .as_bool()
            .unwrap_or(false);
        let mentions_format = [
            "response_format",
            "json_schema",
            "text.format",
            "structured",
        ]
        .iter()
        .any(|v| lower.contains(*v));
        let mentions_conflict = [
            "not supported",
            "unsupported",
            "cannot be used",
            "with tools",
            "conflict",
            "not allowed",
        ]
        .iter()
        .any(|v| lower.contains(*v));
        if provider != Provider::Messages
            && !field(s, "json_schema").is_null()
            && has_tools(request)?
            && setting(s, "structured_output_fallback", "auto") == "auto"
            && !format_off
            && matches!(status, 400 | 422)
            && mentions_format
            && mentions_conflict
        {
            let mut next = retry_state(state)?;
            put(&mut next, "structured_format_disabled", json!(true))?;
            return Ok(
                json!({"next":exchange(next,cap,provider)?,"input_tokens":0,"output_tokens":0}),
            );
        }
        if setting(s, "strict_tools", "off") == "prefer"
            && !strict_off
            && status == 400
            && (lower.contains("strict")
                || (lower.contains("grammar")
                    && ["tool", "schema", "limit"]
                        .iter()
                        .any(|v| lower.contains(*v)))
                || lower.contains("maximum of 20 strict"))
        {
            let mut next = retry_state(state)?;
            put(&mut next, "strict_tools_disabled", json!(true))?;
            return Ok(
                json!({"next":exchange(next,cap,provider)?,"input_tokens":0,"output_tokens":0}),
            );
        }
    }
    let mut code = format!("http_{status}");
    if let Ok(val) = json_resilience::parse_detailed_guarded(body, cap, None) {
        let inner = if val.is_object() && !field(&val, "error").is_null() {
            field(&val, "error")
        } else {
            &val
        };
        if inner.is_object() {
            let raw = if !field(inner, "code").is_null() {
                field(inner, "code")
            } else {
                field(inner, "type")
            };
            if !raw.is_null() {
                code = if let Some(v) = raw.as_str() {
                    v.to_owned()
                } else {
                    strings(raw, cap)?
                };
            }
        }
    }
    if code.len() > 256 {
        return Err(failure("failure_contract"));
    }
    Err(ModelFailure {
        category: if matches!(status, 401 | 403) {
            "authentication"
        } else if status == 429 {
            "rate_limit"
        } else {
            "http"
        }
        .into(),
        message: "provider rejected request".into(),
        status: Some(status),
        retryable: status == 429 || (500..=599).contains(&status),
        retry_after_ms: field(input, "retry_after_ms").as_u64(),
        code: Some(code),
        details: Value::Null,
    }
    .into())
}
