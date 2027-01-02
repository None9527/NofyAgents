use super::sizing::{json_string_size, visible_model_message_size};
use super::*;
use crate::ToolCall;
use serde_json::json;

fn assistant(ids: &[&str]) -> Message {
    Message::Assistant {
        content: "working decision and exact evidence ".repeat(32),
        tool_calls: ids
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "work".into(),
                arguments: json!({}),
            })
            .collect(),
    }
}
fn tool(id: &str) -> Message {
    Message::Tool {
        call_id: id.into(),
        content: json!({"value":"source proof".repeat(32)}),
        is_error: false,
    }
}
fn original() -> RunState {
    let mut state = RunState {
        messages: vec![
            Message::System {
                content: "system".into(),
            },
            Message::User {
                content: "goal".into(),
            },
            assistant(&["a", "b"]),
            tool("b"),
            tool("a"),
            Message::User {
                content: "new constraint".into(),
            },
            assistant(&["c"]),
            tool("c"),
        ],
        ..Default::default()
    };
    state.hook_progress.input_start_index = Some(1);
    state
}
#[test]
fn native_index_selects_only_closed_visible_sources_without_hidden_values() {
    let mut state = original();
    state.messages[3] = Message::Tool {
        call_id: "b".into(),
        content: json!({"tool_id":"work","value":{"private":"hidden-authoritative-data"},
                "model_output":[{"type":"text","text":"visible result"}]}),
        is_error: false,
    };
    let index = projection_source_index(&state).unwrap();
    assert_eq!(
        index
            .spans
            .iter()
            .map(|s| (s.start, s.end, s.tool_result))
            .collect::<Vec<_>>(),
        vec![(2, 5, false), (6, 8, false)]
    );
    let (source, anchor, goal) = projection_indexed_source(&state, 2, 5, false).unwrap();
    let encoded = serde_json::to_string(&source).unwrap();
    assert!(encoded.contains("visible result"));
    assert!(!encoded.contains("hidden-authoritative-data"));
    assert_eq!(anchor, state.messages[1]);
    assert_eq!(goal, state.messages[1]);
    assert!(projection_indexed_source(&state, 2, 4, false).is_err());
    let projection = ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).unwrap();
    projection.install(&mut state);
    assert_eq!(projection_source_index(&state).unwrap().spans.len(), 1);
    assert!(projection_indexed_source(&state, 2, 5, false).is_err());
}

fn update(state: &RunState, start: usize, end: usize) -> ContextUpdate {
    let mut messages = state.messages[..start].to_vec();
    messages.push(Message::Assistant {
        content: "verified working note".into(),
        tool_calls: vec![],
    });
    messages.extend_from_slice(&state.messages[end..]);
    ContextUpdate {
        messages,
        retained_from: end,
        retained_at: start + 1,
        input_tokens: 0,
        output_tokens: 0,
        metadata: json!({}),
    }
}
#[test]
fn closed_ranges_are_lossless_and_preserve_corrections_across_reopen() {
    let mut state = original();
    let raw = state.messages.clone();
    let first = ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).unwrap();
    first.install(&mut state);
    let next = ActiveContextProjection::from_update(&state, &update(&state, 6, 8)).unwrap();
    next.install(&mut state);
    assert_eq!(state.messages, raw);
    let state: RunState = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    let view = projected_messages(&state).unwrap();
    assert_eq!(view.len(), 5);
    assert_eq!(view[0], raw[0]);
    assert_eq!(view[1], raw[1]);
    assert_eq!(view[3], raw[5]);
    assert_eq!(state.messages, raw);
    assert_eq!(state.hook_progress.input_start_index, Some(1));
    let mut corrupt = state;
    corrupt.messages[3] = tool("other");
    assert!(projected_messages(&corrupt).is_err());
}
#[test]
fn unsafe_cut_and_forged_prefix_fail_closed() {
    let mut state = original();
    for (start, end) in [(1, 5), (2, 4), (3, 5), (2, 6), (4, 5)] {
        assert!(
            ActiveContextProjection::from_update(&state, &update(&state, start, end)).is_err(),
            "{start}:{end}"
        );
    }
    let mut changed = update(&state, 2, 5);
    changed.messages[1] = Message::User {
        content: "forged goal".into(),
    };
    assert!(ActiveContextProjection::from_update(&state, &changed).is_err());
    state.messages[3] = Message::Opaque {
        provider: "native".into(),
        value: json!({"x":1}),
    };
    assert!(ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).is_err());
    state = original();
    state.pending_tools.push_back(ToolCall {
        id: "pending".into(),
        name: "work".into(),
        arguments: json!({}),
    });
    assert!(ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).is_err());
}
#[test]
fn native_tool_receipt_projection_recall_is_scoped_bounded_and_never_reads_hidden_value() {
    let mut state = original();
    state.messages[2] = Message::Opaque {
        provider: "native".into(),
        value: json!({"reasoning":"keep exact"}),
    };
    state.messages[3] = Message::Tool {
        call_id: "b".into(),
        is_error: true,
        content: json!({"tool_id":"work","value":{"secret":"PRIVATE-VALUE"},"model_output":[{"type":"text","text":"证据".repeat(500)}]}),
    };
    let mut proposed = update(&state, 3, 4);
    proposed.messages[3] = Message::Tool {
        call_id: "b".into(),
        is_error: true,
        content: json!("concise original error"),
    };
    let projection = ActiveContextProjection::from_update(&state, &proposed).unwrap();
    let digest = projection.source_digest.clone();
    projection.install(&mut state);
    let view = projected_messages(&state).unwrap();
    assert_eq!(view[2], state.messages[2]);
    assert_eq!(view[4], state.messages[4]);
    assert!(matches!(&view[3],Message::Tool{call_id,is_error:true,..} if call_id=="b"));
    let first = read_projected_evidence(&state, &digest, 0, "/content/model_output/0/text", 0, 257)
        .unwrap();
    assert!(first["json_fragment"].as_str().unwrap().contains("证据"));
    assert!(!first.to_string().contains("PRIVATE-VALUE"));
    let next = first["next_offset"].as_u64().unwrap() as usize;
    let second = read_projected_evidence(
        &state,
        &digest,
        0,
        "/content/model_output/0/text",
        next,
        257,
    )
    .unwrap();
    assert_eq!(second["byte_offset"], next);
    assert!(read_projected_evidence(&state, &digest, 0, "/content/value", 0, 256).is_err());
    assert!(read_projected_evidence(&state, &"0".repeat(64), 0, "", 0, 256).is_err());
    assert!(read_projected_evidence(&state, &digest, 1, "", 0, 256).is_err());
    let mut forged = proposed;
    forged.messages[3] = Message::Tool {
        call_id: "a".into(),
        is_error: false,
        content: json!("forged"),
    };
    let mut unprojected = state.clone();
    unprojected.context_progress.active_projections.clear();
    assert!(ActiveContextProjection::from_update(&unprojected, &forged).is_err());
}
#[test]
fn earlier_closed_group_projects_after_new_input_without_dropping_user_authority() {
    let mut state = original();
    let current = state.messages.len();
    state.messages.push(Message::User {
        content: "new corrective constraint".into(),
    });
    state.hook_progress.input_start_index = Some(current);
    let proposal = update(&state, 2, 5);
    let projection = ActiveContextProjection::from_update(&state, &proposal).unwrap();
    assert_eq!(projection.source_anchor.as_ref().unwrap().index, 1);
    projection.install(&mut state);
    let view = projected_messages(&state).unwrap();
    assert!(
        view.iter()
            .any(|m| matches!(m,Message::User{content} if content=="new corrective constraint"))
    );
    let carry = ActiveContextProjection::anchored_for_next_turn(&state).unwrap();
    state.context_progress.active_projections = carry;
    state.hook_progress.input_start_index = Some(state.messages.len());
    state.messages.push(Message::User {
        content: "next".into(),
    });
    assert!(projected_messages(&state).is_ok());
    state.messages[1] = Message::User {
        content: "changed original authority".into(),
    };
    assert!(projected_messages(&state).is_err());
}

#[test]
fn fast_json_sizing_matches_serde_to_string_bit_for_bit_across_all_bytes_and_variants() {
    fn ref_text_size(message: &Message) -> (u64, usize) {
        let encoded = serde_json::to_string(message).unwrap();
        let quarters = encoded.chars().fold(0u64, |n, ch| {
            n.saturating_add(if ch.is_ascii() { 1 } else { 6 })
        });
        (quarters.saturating_add(2), encoded.len().saturating_add(2))
    }
    fn ref_visible_model_size(message: &Message) -> (u64, usize) {
        let visible = match message {
            Message::Tool {
                call_id, is_error, ..
            } => visible_source_message(message).unwrap_or_else(|| Message::Tool {
                call_id: call_id.clone(),
                is_error: *is_error,
                content: json!("[non-text media; provider-specific cost]"),
            }),
            Message::UserParts { content } => Message::UserParts {
                content: content
                    .iter()
                    .filter(|p| matches!(p, crate::InputPart::Text { .. }))
                    .cloned()
                    .collect(),
            },
            _ => message.clone(),
        };
        ref_text_size(&visible)
    }
    fn ref_visible_or_raw_size(message: &Message) -> (u64, usize) {
        let visible = visible_source_message(message).unwrap_or_else(|| message.clone());
        ref_text_size(&visible)
    }

    // Test every ASCII byte 0x00..=0x7F and representative UTF-8 sequences at
    // every alignment offset 0..=15 relative to the 8-byte SWAR chunk boundary.
    let specials = [
        "\u{0000}", "\u{0008}", "\u{0009}", "\u{000A}", "\u{000C}", "\u{000D}", "\u{001F}", " ",
        "\"", "\\", "\u{007F}", "é", "中文", "\u{2028}", "\u{2029}", "🚀",
    ];
    for align in 0..=15 {
        let prefix = "a".repeat(align);
        for byte in 0u8..=0x7F {
            let mut s = prefix.clone();
            s.push(byte as char);
            s.push_str("tail");
            let encoded = serde_json::to_string(&s).unwrap();
            let expected_q = encoded.chars().fold(0u64, |n, ch| {
                n.saturating_add(if ch.is_ascii() { 1 } else { 6 })
            });
            assert_eq!(
                json_string_size(&s),
                (expected_q, encoded.len()),
                "ascii byte 0x{byte:02x} align {align}"
            );
        }
        for token in specials {
            let s = format!("{prefix}{token}end");
            let encoded = serde_json::to_string(&s).unwrap();
            let expected_q = encoded.chars().fold(0u64, |n, ch| {
                n.saturating_add(if ch.is_ascii() { 1 } else { 6 })
            });
            assert_eq!(
                json_string_size(&s),
                (expected_q, encoded.len()),
                "special {token:?} align {align}"
            );
        }
    }

    let media_ref: crate::media::MediaReference = serde_json::from_value(json!({
        "id": crate::media::MediaIncarnation::new().as_str(),
        "declared_mime": "image/png",
        "sha256": "a".repeat(64),
        "byte_len": 1234
    }))
    .unwrap();
    let samples = vec![
        Message::System {
            content: "sys \"quote\" \\ \n 中文 🚀".into(),
        },
        Message::User {
            content: "plain user text over 32 bytes long without escapes 1234567890".into(),
        },
        Message::User {
            content: "\x00\x07\x08\t\n\x0c\r\x1f\"\\\x7f日本語\u{2028}✨".into(),
        },
        Message::UserParts {
            content: vec![crate::InputPart::Text {
                text: "only text part 中文".into(),
            }],
        },
        Message::UserParts {
            content: vec![
                crate::InputPart::Text {
                    text: "with media".into(),
                },
                crate::InputPart::Media {
                    reference: media_ref.clone(),
                },
                crate::InputPart::Image {
                    url: "data:image/png;base64,AAAA".into(),
                },
            ],
        },
        Message::Assistant {
            content: "assistant no tools 中文 \"escaped\"".into(),
            tool_calls: Vec::new(),
        },
        assistant(&["call-1", "call-2"]),
        Message::Tool {
            call_id: "t1".into(),
            content: json!("plain tool string"),
            is_error: false,
        },
        Message::Tool {
            call_id: "t2".into(),
            content: json!({"tool_id":"read","value":{"secret":"hidden"},"model_output":[{"type":"text","text":"visible 中文"}]}),
            is_error: false,
        },
        Message::Tool {
            call_id: "t3".into(),
            content: json!({"tool_id":"read","value":{"only":"value"},"model_output":[]}),
            is_error: true,
        },
        Message::Tool {
            call_id: "t4".into(),
            content: json!({"tool_id":"read","value":{},"model_output":[{"type":"image","data":"AAAA"}]}),
            is_error: false,
        },
        Message::Tool {
            call_id: "t5".into(),
            content: json!({"content":[{"type":"text","text":"untyped"}],"structuredContent":{"k":1}}),
            is_error: false,
        },
        Message::Tool {
            call_id: "t6".into(),
            content: json!({"content":[{"type":"text","text":"untyped-no-sc"}]}),
            is_error: false,
        },
        Message::Tool {
            call_id: "t7".into(),
            content: json!({"structuredContent":{"only":"sc"}}),
            is_error: false,
        },
        Message::Tool {
            call_id: "t8".into(),
            content: json!({"content":[{"type":"image","data":"BBBB"}]}),
            is_error: false,
        },
        Message::Tool {
            call_id: "t9".into(),
            content: json!({"tool_id":"read","value":{},"model_output":[{"type":"media","reference":media_ref.descriptor()}]}),
            is_error: false,
        },
        Message::Opaque {
            provider: "fixture/v1".into(),
            value: json!({"role":"assistant","reasoning":"中文 🚀"}),
        },
    ];
    for (idx, msg) in samples.iter().enumerate() {
        assert_eq!(
            text_size(msg).unwrap(),
            ref_text_size(msg),
            "text_size mismatch at sample {idx}"
        );
        assert_eq!(
            visible_model_message_size(msg).unwrap(),
            ref_visible_model_size(msg),
            "visible_model_message_size mismatch at sample {idx}"
        );
        assert_eq!(
            visible_or_raw_text_size(msg).unwrap(),
            ref_visible_or_raw_size(msg),
            "visible_or_raw_text_size mismatch at sample {idx}"
        );
    }
}
