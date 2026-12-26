//! Extraction of model-facing content blocks from serialized tool outputs.

use serde::Serialize;
use serde_json::{Map, Value};

use super::tool::ContentBlock;

/// Trait implemented by typed tool outputs to customize model-facing blocks.
pub trait ToolOutput: Serialize {
    /// Return explicit model-facing content blocks, or an empty `Vec` to fall
    /// back to automatic extraction via [`extract_content_blocks`].
    fn model_output(&self) -> Vec<ContentBlock> {
        Vec::new()
    }
}

impl ToolOutput for Value {}
impl ToolOutput for String {}

impl<T: ToolOutput + Serialize + ?Sized> ToolOutput for Box<T> {
    fn model_output(&self) -> Vec<ContentBlock> {
        (**self).model_output()
    }
}

/// Convert an arbitrary JSON tool output into one or more [`ContentBlock`]s.
pub fn extract_content_blocks(value: &Value) -> Vec<ContentBlock> {
    if let Some(block) = parse_block(value) {
        return vec![block];
    }

    if let Some(items) = value.as_array()
        && !items.is_empty()
        && items.iter().any(has_block_tag)
    {
        return items.iter().map(as_block).collect();
    }

    if let Some(map) = value.as_object() {
        if let Some(blocks) = extract_mcp_result(map) {
            return blocks;
        }
        if let Some(blocks) = extract_mixed_object(map) {
            return blocks;
        }
    }

    vec![as_block(value)]
}

fn extract_mcp_result(map: &Map<String, Value>) -> Option<Vec<ContentBlock>> {
    let items = map.get("content")?.as_array()?;
    if items.is_empty() || !items.iter().any(has_block_tag) {
        return None;
    }
    let mut blocks = Vec::with_capacity(items.len() + 1);
    if let Some(structured) = map.get("structuredContent").filter(|v| !v.is_null()) {
        blocks.push(ContentBlock::Text {
            text: structured.to_string(),
        });
    }
    blocks.extend(items.iter().map(as_block));
    Some(blocks)
}

fn extract_mixed_object(map: &Map<String, Value>) -> Option<Vec<ContentBlock>> {
    let mut promoted = Vec::new();
    let mut rest = Map::new();

    for (key, item) in map {
        if let Some(block) = parse_block(item) {
            promoted.push(block);
        } else if let Some(blocks) = parse_strict_block_array(item) {
            promoted.extend(blocks);
        } else {
            rest.insert(key.clone(), item.clone());
        }
    }

    if promoted.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(promoted.len() + usize::from(!rest.is_empty()));
    if !rest.is_empty() {
        out.push(ContentBlock::Text {
            text: Value::Object(rest).to_string(),
        });
    }
    out.extend(promoted);
    Some(out)
}

fn has_block_tag(value: &Value) -> bool {
    matches!(
        value
            .as_object()
            .and_then(|obj| obj.get("type"))
            .and_then(Value::as_str),
        Some("text" | "image" | "resource" | "media")
    )
}

fn parse_block(value: &Value) -> Option<ContentBlock> {
    if !has_block_tag(value) {
        return None;
    }
    serde_json::from_value(value.clone()).ok()
}

fn parse_strict_block_array(value: &Value) -> Option<Vec<ContentBlock>> {
    let items = value.as_array()?;
    if items.is_empty() || !items.iter().all(has_block_tag) {
        return None;
    }
    items
        .iter()
        .map(|item| serde_json::from_value::<ContentBlock>(item.clone()).ok())
        .collect()
}

fn as_block(value: &Value) -> ContentBlock {
    parse_block(value).unwrap_or_else(|| ContentBlock::Text {
        text: match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_single_block_array_mcp_mixed_and_scalar() {
        let single = json!({"type": "text", "text": "hello"});
        assert_eq!(
            extract_content_blocks(&single),
            vec![ContentBlock::Text {
                text: "hello".into()
            }]
        );

        let mcp = json!({
            "structuredContent": {"id": 7},
            "content": [{"type": "text", "text": "done"}]
        });
        let blocks = extract_content_blocks(&mcp);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            ContentBlock::Text {
                text: r#"{"id":7}"#.into()
            }
        );
        assert_eq!(
            blocks[1],
            ContentBlock::Text {
                text: "done".into()
            }
        );

        let mixed = json!({
            "summary": "ok",
            "preview": {"type": "image", "mime_type": "image/png", "data": "abc"}
        });
        let mixed_blocks = extract_content_blocks(&mixed);
        assert_eq!(mixed_blocks.len(), 2);
        assert!(
            matches!(&mixed_blocks[0], ContentBlock::Text { text } if text.contains("summary"))
        );
        assert!(matches!(&mixed_blocks[1], ContentBlock::Image { .. }));

        assert_eq!(
            extract_content_blocks(&json!("plain")),
            vec![ContentBlock::Text {
                text: "plain".into()
            }]
        );
        assert_eq!(
            extract_content_blocks(&json!(42)),
            vec![ContentBlock::Text { text: "42".into() }]
        );
    }
}
