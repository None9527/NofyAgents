use serde_json::{Value, json};
fn integer(min: u64, max: u64) -> Value {
    json!({"type":"integer","minimum":min,"maximum":max})
}
pub(super) fn protocol() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["source","capabilities"],"properties":{
        "source":{"oneOf":[
            {"type":"object","additionalProperties":false,"required":["kind","text"],"properties":{
                "kind":{"const":"inline"},"text":{"type":"string","minLength":1,"maxLength":65536}}},
            {"type":"object","additionalProperties":false,"required":["kind","entries"],"properties":{
                "kind":{"const":"artifact"},"entries":{"type":"array","minItems":1,"maxItems":16,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":256}},"settings_schema":{"type":["string","null"],"minLength":1,"maxLength":256}}},
            {"type":"object","additionalProperties":false,"required":["kind"],"properties":{
                "kind":{"const":"native"},"settings_schema":{"type":["string","null"],"minLength":1,"maxLength":256}}}
        ]},
        "native_codec":{"enum":["chat_completions_v2","responses_v2","messages_v3"],"description":"Active source-free native codecs. The original Rhai providers are retired; compose a new release and explicitly migrate history."},
        "native_epoch":{"type":"boolean"},
        "request_message_projection":{"type":"boolean"},
        "media_navigation":{"type":"boolean"},
        "native_wire_input":{"type":"boolean"},
        "stream_retained_keys":{"type":"array","maxItems":16,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":128}},
        "capabilities":{"type":"object","additionalProperties":false,"properties":{
            "streaming":{"type":"boolean"},"image_input":{"type":"boolean"},"structured_output":{"type":"boolean"},
            "settings_schema":{"type":["object","boolean","null"]}
        }},
        "limits":{"type":"object","additionalProperties":false,"properties":{
            "max_requests":integer(1,8),"max_frames":integer(1,1000000),
            "max_input_bytes":integer(256,16*1024*1024),"max_wire_input_bytes":{"type":"integer","minimum":256},"max_state_bytes":integer(256,16*1024*1024),
            "max_frame_bytes":integer(256,16*1024*1024),"max_response_bytes":integer(256,256*1024*1024),
            "max_operations":integer(1,100000000),"max_step_operations":integer(1,10000000),"step_timeout_ms":integer(1,10000),"max_eval_memory_bytes":integer(16*1024*1024,128*1024*1024)
        }}
    }})
}
pub(super) fn connection(resilient: bool) -> Value {
    let reference = json!({"type":"string","pattern":"^[A-Za-z0-9_]{1,128}$"});
    let headers = json!({"type":"object","maxProperties":64,"propertyNames":{"maxLength":256},
        "additionalProperties":{"type":"string","maxLength":8192}});
    let mut schema = json!({"type":"object","additionalProperties":false,"required":["base_url","models"],"properties":{
        "base_url":{"type":"string","minLength":1,"maxLength":4096},
        "models":{"type":"array","minItems":1,"maxItems":1024,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":256}},
        "headers":headers,"query":headers,
        "header_credentials":{"type":"object","maxProperties":64,"propertyNames":{"maxLength":256},
            "additionalProperties":{"type":"object","additionalProperties":false,"required":["reference"],"properties":{
                "reference":reference,"prefix":{"type":"string","maxLength":64}
            }}},
        "api_key_ref":{"anyOf":[reference,{"type":"null"}]},
        "tls":{"type":"object","additionalProperties":false,"properties":{
            "system_roots":{"type":"boolean"},"roots_pem":{"type":"array","maxItems":32,"items":{"type":"string","maxLength":1048576}},
            "identity_ref":{"anyOf":[reference,{"type":"null"}]}
        }},
        "proxy_url":{"type":["string","null"],"maxLength":4096},"allow_insecure_http":{"type":"boolean"},"allow_private_networks":{"type":"boolean"},
        "timeout_ms":integer(1,600000),"idle_timeout_ms":integer(1,600000),"max_concurrency":integer(1,32),
        "endpoint_image_input":{"type":"object","maxProperties":1024,"additionalProperties":{"type":"boolean"}},
        "endpoint_limits":{"type":"object","maxProperties":1024,"additionalProperties":{
            "type":"object","additionalProperties":false,"required":["max_input_tokens","max_output_tokens"],"properties":{
                "max_input_tokens":integer(1,u64::MAX/8),"max_output_tokens":integer(1,u64::MAX/8)
            }
        }}
    }});
    if resilient
        && let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut)
    {
        for key in [
            "timeout_ms",
            "idle_timeout_ms",
            "connect_timeout_ms",
            "headers_timeout_ms",
            "first_body_timeout_ms",
        ] {
            properties.insert(key.into(), integer(1, 86_400_000));
        }
    }
    schema
}
