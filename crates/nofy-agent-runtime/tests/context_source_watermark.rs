#![cfg(feature = "sqlite")]

use nofy_agent_runtime::{
    Checkpoint, Checkpointer, Message, RunState,
    context_policy::{
        ActiveContextProjection, ProjectionAnchor, projection_indexed_source,
        projection_source_index, read_projected_evidence,
    },
    durable::SqliteStore,
    system::content_digest,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn rule(seq: u64, version: u64, name: &str) -> Value {
    json!({"seq":seq,"version":version,"name":name,"verified":true})
}

fn receipt(value: &Value) -> Message {
    // Enough visible data to force the real durable companion archive.
    let document = json!({"rule":value,"audit":"source proof ".repeat(500)});
    Message::Tool {
        call_id: format!("source-{}", value["seq"]),
        content: json!({"tool_id":"read_rule",
            "value":{"internal": {"seq":999,"version":999,"name":"FORGED-HIDDEN"}},
            "model_output":[{"type":"text","text":document.to_string()}]}),
        is_error: false,
    }
}

fn decode_visible(message: &Message) -> Value {
    let Message::Tool { content, .. } = message else {
        panic!("expected original text receipt");
    };
    serde_json::from_str::<Value>(content["model_output"][0]["text"].as_str().unwrap())
        .unwrap()["rule"]
        .clone()
}

fn oracle(events: &[Value], watermark: u64) -> (BTreeSet<u64>, Value) {
    let visible = events
        .iter()
        .filter(|event| event["seq"].as_u64().unwrap() <= watermark && event["verified"] == true);
    let ids = visible
        .clone()
        .map(|event| event["seq"].as_u64().unwrap())
        .collect();
    let rule = visible
        .max_by_key(|event| event["version"].as_u64().unwrap())
        .unwrap();
    (ids, rule.clone())
}

#[tokio::test]
async fn frozen_cut_index_recall_matches_independent_event_oracle_after_archive_reopen() {
    let watermark = 43;
    let events = vec![
        rule(2, 1, "rule-old"),
        rule(6, 2, "rule-current"),
        // The recent source contains near-identical stale policy material.
        rule(40, 1, "rule-old-copy"),
        // Future evidence never belongs to this frozen branch state.
        rule(44, 3, "rule-future"),
    ];
    let expected = oracle(&events, watermark);
    let mut state = RunState::default();
    state.messages.push(Message::System {
        content: "observe sources, do not assume current version".into(),
    });
    let mut spans = Vec::new();
    for value in events.iter().take(3) {
        state.messages.push(Message::User {
            content: format!("evidence at {}", value["seq"]),
        });
        let anchor = state.messages.len() - 1;
        state.messages.push(Message::Opaque {
            provider: "test-native/v1".into(),
            value: json!({"native":"read pending"}),
        });
        let start = state.messages.len();
        state.messages.push(receipt(value));
        spans.push((anchor, start, start + 1));
        // Long later history makes the authoritative revision non-recent.
        if value["version"] == 2 {
            for index in 0..32 {
                state.messages.push(Message::User {
                    content: format!("later unrelated observation {index}"),
                });
                state.messages.push(Message::Opaque {
                    provider: "test-native/v1".into(),
                    value: json!({"native":"unrelated"}),
                });
            }
        }
    }
    state.hook_progress.input_start_index = Some(state.messages.len());
    state.messages.push(Message::User {
        content: "as of 43, export verified current rule".into(),
    });

    let index = projection_source_index(&state).unwrap();
    let mut observed = Vec::new();
    for span in &index.spans {
        let (source, _, _) =
            projection_indexed_source(&state, span.start, span.end, span.tool_result).unwrap();
        assert_eq!(source.len(), 1);
        let serialized = serde_json::to_string(&source).unwrap();
        assert!(!serialized.contains("FORGED-HIDDEN"));
        observed.push(decode_visible(&source[0]));
    }
    assert_eq!(oracle(&observed, watermark), expected);
    assert_eq!(observed.len(), 3);
    assert_eq!(expected.1["name"], "rule-current");

    let (anchor, start, end) = spans[1];
    let digest = content_digest(&&state.messages[start..end]).unwrap();
    let anchor_digest = content_digest(&state.messages[anchor]).unwrap();
    // Simulate a lossy but valid compact note: only scoped recall reveals the
    // exact rule version. The original source remains authoritative.
    state
        .context_progress
        .active_projections
        .push(ActiveContextProjection {
            start,
            end,
            source_digest: digest.clone(),
            summary: Message::Tool {
                call_id: "source-6".into(),
                content: json!("source receipt superseded an earlier rule; consult exact original"),
                is_error: false,
            },
            source_anchor: Some(ProjectionAnchor {
                index: anchor,
                digest: anchor_digest,
            }),
        });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watermark.sqlite");
    let key = "frozen-cut-43";
    let checkpoint = Checkpoint {
        version: 1,
        revision: 1,
        composition: "indexed-source-watermark".into(),
        state,
    };
    let expected_digest = content_digest(&checkpoint).unwrap();
    let store = SqliteStore::open(&path).unwrap();
    store.save(key, None, checkpoint).await.unwrap();
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    let reopened = store.load(key).await.unwrap().unwrap();
    assert_eq!(content_digest(&reopened).unwrap(), expected_digest);

    let index = projection_source_index(&reopened.state).unwrap();
    assert_eq!(
        index.spans.len(),
        2,
        "already projected source must not be offered again"
    );
    let mut observed = Vec::new();
    for span in &index.spans {
        let (source, _, _) =
            projection_indexed_source(&reopened.state, span.start, span.end, span.tool_result)
                .unwrap();
        observed.push(decode_visible(&source[0]));
    }
    let page = read_projected_evidence(
        &reopened.state,
        &digest,
        0,
        "/content/model_output/0/text",
        0,
        16384,
    )
    .unwrap();
    assert!(page["next_offset"].is_null());
    let text: String = serde_json::from_str(page["json_fragment"].as_str().unwrap()).unwrap();
    let archived: Value = serde_json::from_str(&text).unwrap();
    assert!(!text.contains("FORGED-HIDDEN"));
    observed.push(archived["rule"].clone());
    assert_eq!(oracle(&observed, watermark), expected);
    assert_eq!(observed.len(), 3);
    assert!(!observed.iter().any(|event| event["version"] == 3));
    assert!(read_projected_evidence(&reopened.state, &"0".repeat(64), 0, "", 0, 256).is_err());

    // Independent create-only export oracle; the paid L7 Host separately
    // verifies actual write_file commit receipts and idempotency.
    let export = dir.path().join("oracle.json");
    let expected_bytes = serde_json::to_vec(&expected.1).unwrap();
    use std::io::Write;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&export)
        .unwrap();
    out.write_all(&serde_json::to_vec(&oracle(&observed, watermark).1).unwrap())
        .unwrap();
    drop(out);
    assert!(
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&export)
            .is_err()
    );
    assert_eq!(std::fs::read(&export).unwrap(), expected_bytes);
}
