//! Public SDK smoke, deliberately runnable with and without the optional interpreter.
use nofy_agent_executors::models::{
    declarative::{NativeCodec, Protocol, ProtocolLimits},
    execution::{Executor, Trusted},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn protocol(codec: NativeCodec, source: String) -> Protocol {
    Protocol {
        source,
        native_codec: Some(codec),
        capabilities: Default::default(),
        native_epoch: matches!(codec, NativeCodec::ChatCompletionsV2),
        request_message_projection: true,
        media_navigation: false,
        native_wire_input: false,
        stream_retained_keys: vec!["request".into(), "trail".into()],
        limits: ProtocolLimits {
            max_requests: 8,
            ..Default::default()
        },
    }
}

fn frames(codec: NativeCodec) -> Vec<Value> {
    let frame = |data: Value| json!({"event":data["type"],"data":data.to_string()});
    match codec {
        NativeCodec::ChatCompletionsV2 => [
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"native SDK"},"finish_reason":null}]}).to_string(),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}).to_string(),
            "[DONE]".to_owned(),
        ].into_iter().map(|data| json!({"event":"message","data":data})).collect(),
        NativeCodec::ResponsesV2 => vec![
            frame(json!({"type":"response.created","response":{"id":"r1"}})),
            frame(json!({"type":"response.output_text.delta","delta":"native SDK"})),
            frame(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"native SDK"}]}})),
            frame(json!({"type":"response.completed","response":{"id":"r1","status":"completed","usage":{"input_tokens":3,"output_tokens":2}}})),
        ],
        NativeCodec::MessagesV3 => vec![
            frame(json!({"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":3}}})),
            frame(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
            frame(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"native SDK"}})),
            frame(json!({"type":"content_block_stop","index":0})),
            frame(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}})),
            frame(json!({"type":"message_stop"})),
        ],
        _ => panic!("unexpected provider"),
    }
}

async fn run(protocol: Protocol) -> Value {
    let frames = frames(protocol.native_codec.unwrap());
    let trusted = Trusted;
    let p = Arc::new(protocol);
    let cancel = CancellationToken::new();
    let cap = 4 * 1024 * 1024;
    let request = json!({"messages":[],"tools":[],"settings":{}});
    let admission = trusted.evaluate(p.clone(),json!({"phase":"admit","request":request,"model":"test","endpoint_limits":{"max_output_tokens":100},"max_requests":8}),0,cap,cancel.clone()).await.unwrap();
    let exchange = trusted.evaluate(p.clone(),json!({"phase":"request","model":"test","request":request,"admission":admission.value,"request_message_projection":true}),admission.spent,cap,cancel.clone()).await.unwrap();
    let stream = trusted
        .begin_stream(p, exchange.value["state"].clone(), cap, cancel.clone())
        .await
        .unwrap();
    let mut spent = exchange.spent;
    for frame in frames {
        spent = stream
            .push_event(frame, spent, cap, cancel.clone())
            .await
            .unwrap()
            .spent;
    }
    stream.finish(spent, cap, cancel).await.unwrap().value
}

#[tokio::test]
async fn native_without_source_and_explicit_retired_protocol_boundary() {
    for codec in [
        NativeCodec::ChatCompletionsV2,
        NativeCodec::ResponsesV2,
        NativeCodec::MessagesV3,
    ] {
        let native = protocol(codec, String::new());
        native.validate().unwrap();
        let output = run(native).await;
        assert_eq!(output["response"]["output"], "native SDK", "{codec:?}");
        assert_eq!(output["response"]["input_tokens"], 3);
        assert_eq!(output["response"]["output_tokens"], 2);
        assert_eq!(
            output["observed_usage"],
            json!({"input_tokens":3,"output_tokens":2})
        );
        assert_eq!(output["response"]["tool_calls"], json!([]));
        assert!(output.get("native_failure").is_none());
        assert!(output.get("next").is_none());
    }
    for codec in [
        NativeCodec::ChatCompletionsV1,
        NativeCodec::ResponsesV1,
        NativeCodec::MessagesV1,
        NativeCodec::MessagesV2,
    ] {
        let legacy = protocol(codec, "return true;".into());
        let error = legacy.validate().unwrap_err();
        assert!(
            error.to_string().contains("model_protocol_retired"),
            "{error}"
        );
        assert!(
            Trusted
                .evaluate(
                    Arc::new(legacy),
                    json!({"phase":"admit"}),
                    0,
                    1024,
                    CancellationToken::new()
                )
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("model_protocol_retired")
        );
    }
}

#[tokio::test]
#[ignore = "explicit historical Git source fixtures, never bundled into the working tree"]
async fn archived_official_source_without_codec_cannot_compile() {
    let dir = std::env::var_os("NOFY_RETIRED_PROTOCOL_FIXTURES")
        .expect("directory of exact archived Git sources");
    let mut count = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let source = std::fs::read_to_string(entry.path()).unwrap();
        for source in [
            source.clone(),
            format!("{source}\n"),
            source.replace('\n', "\r\n"),
        ] {
            let mut archived = protocol(NativeCodec::ChatCompletionsV2, source);
            archived.native_codec = None;
            archived.request_message_projection = false;
            archived.native_epoch = false;
            assert!(
                archived
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("model_protocol_retired"),
                "{:?}",
                entry.path()
            );
            let error = Trusted
                .evaluate(
                    Arc::new(archived),
                    json!({"phase":"admit"}),
                    0,
                    1024,
                    CancellationToken::new(),
                )
                .await
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("model_protocol_retired"),
                "{:?}: {error}",
                entry.path()
            );
            count += 1;
        }
    }
    assert_eq!(count, 48 * 3);
}
