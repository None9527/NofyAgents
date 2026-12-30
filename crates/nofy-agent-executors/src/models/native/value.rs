//! Shared native protocol value bounds and exact incremental accounting.
use crate::models::{count_encoded_size, encoded, failure};
use nofy_agent_runtime::{
    Error,
    bounded_json::{MAX_JSON_NODES, MAX_SINGLE_STRING_BYTES},
    model::ModelFailure,
};
use serde_json::{Map, Value};
pub(super) type Result<T> = std::result::Result<T, Error>;

pub(super) fn reject(code: &str, message: &str) -> Error {
    ModelFailure {
        category: "protocol".into(),
        message: message.into(),
        status: None,
        retryable: false,
        retry_after_ms: None,
        code: Some(code.into()),
        details: Value::Null,
    }
    .into()
}
pub(super) fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&Value::Null)
}
pub(super) fn object(value: &mut Value) -> Result<&mut Map<String, Value>> {
    value
        .as_object_mut()
        .ok_or_else(|| failure("event_contract"))
}
pub(super) fn array(value: &mut Value) -> Result<&mut Vec<Value>> {
    value
        .as_array_mut()
        .ok_or_else(|| failure("event_contract"))
}
pub(super) fn text(value: &Value) -> Result<&str> {
    value.as_str().ok_or_else(|| failure("event_contract"))
}
pub(super) fn field_mut<'a>(value: &'a mut Map<String, Value>, key: &str) -> Result<&'a mut Value> {
    value.get_mut(key).ok_or_else(|| failure("event_contract"))
}
pub(super) fn nullable_array(value: &Value) -> Result<&[Value]> {
    if value.is_null() {
        Ok(&[])
    } else {
        value
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| failure("event_contract"))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Size {
    pub(super) bytes: usize,
    pub(super) nodes: usize,
}
impl Size {
    pub(super) fn plus(self, rhs: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(rhs.bytes),
            nodes: self.nodes.saturating_add(rhs.nodes),
        }
    }
}
pub(super) fn measure(value: &Value, cap: usize) -> Result<Size> {
    measure_with_string_cap(value, cap, MAX_SINGLE_STRING_BYTES)
}

/// Trusted provider request data is not a Rhai scalar. A Base64 original
/// may legitimately be larger than any script string; retain shape bounds
/// and the explicitly declared transport cap, not a synthetic image cap.
pub(super) fn measure_wire(value: &Value, cap: usize) -> Result<Size> {
    measure_with_string_cap(value, cap, cap)
}
fn measure_with_string_cap(value: &Value, cap: usize, string_cap: usize) -> Result<Size> {
    fn nodes(value: &Value, depth: usize, string_cap: usize) -> Result<usize> {
        if depth > 128 {
            return Err(failure("json_depth_limit"));
        }
        let mut n = 1usize;
        match value {
            Value::String(s) if s.len() > string_cap => {
                return Err(failure("json_string_limit"));
            }
            Value::Array(a) => {
                if a.len() > 16384 {
                    return Err(failure("json_array_limit"));
                }
                for item in a {
                    n = n.saturating_add(nodes(item, depth + 1, string_cap)?);
                    if n > MAX_JSON_NODES {
                        return Err(failure("json_node_limit"));
                    }
                }
            }
            Value::Object(m) => {
                if m.len() > 4096 {
                    return Err(failure("json_map_limit"));
                }
                for (key, item) in m {
                    if key.len() > MAX_SINGLE_STRING_BYTES {
                        return Err(failure("json_string_limit"));
                    }
                    n = n.saturating_add(nodes(item, depth + 1, string_cap)?);
                    if n > MAX_JSON_NODES {
                        return Err(failure("json_node_limit"));
                    }
                }
            }
            _ => {}
        }
        Ok(n)
    }
    Ok(Size {
        bytes: count_encoded_size(value, cap)?,
        nodes: nodes(value, 0, string_cap)?,
    })
}

/// Exact JSON serialized byte accounting, with node and container bounds.
/// Replacements measure old/new changed subtree only. Token text append charges
/// escaped delta bytes, not all prior accumulated reasoning/content.
pub(super) struct Meter {
    pub(super) size: Size,
    cap: usize,
}
impl Meter {
    pub(super) fn new(state: &Value, cap: usize) -> Result<Self> {
        Ok(Self {
            size: measure(state, cap)?,
            cap,
        })
    }
    pub(super) fn change(&mut self, old: Size, new: Size) -> Result<()> {
        let size = Size {
            bytes: self
                .size
                .bytes
                .checked_sub(old.bytes)
                .ok_or_else(|| failure("state_accounting"))?
                .saturating_add(new.bytes),
            nodes: self
                .size
                .nodes
                .checked_sub(old.nodes)
                .ok_or_else(|| failure("state_accounting"))?
                .saturating_add(new.nodes),
        };
        if size.bytes > self.cap || size.nodes > MAX_JSON_NODES {
            return Err(failure("json_byte_limit"));
        }
        self.size = size;
        Ok(())
    }
    pub(super) fn replace(&mut self, slot: &mut Value, new: Value) -> Result<()> {
        self.change(measure(slot, self.cap)?, measure(&new, self.cap)?)?;
        *slot = new;
        Ok(())
    }
    pub(super) fn insert(
        &mut self,
        map: &mut Map<String, Value>,
        key: &str,
        value: Value,
    ) -> Result<()> {
        if let Some(old) = map.get_mut(key) {
            return self.replace(old, value);
        }
        if map.len() >= 4096 {
            return Err(failure("json_map_limit"));
        }
        let overhead = count_encoded_size(&key, self.cap)?
            .saturating_add(1)
            .saturating_add(usize::from(!map.is_empty()));
        self.change(
            Size::default(),
            measure(&value, self.cap)?.plus(Size {
                bytes: overhead,
                nodes: 0,
            }),
        )?;
        map.insert(key.into(), value);
        Ok(())
    }
    pub(super) fn append(&mut self, slot: &mut Value, suffix: &str) -> Result<()> {
        if slot.is_null() {
            self.replace(slot, Value::String(String::new()))?;
        }
        let Value::String(target) = slot else {
            return Err(failure("event_contract"));
        };
        if target.len().saturating_add(suffix.len()) > MAX_SINGLE_STRING_BYTES {
            return Err(failure("json_string_limit"));
        }
        let bytes = count_encoded_size(&suffix, self.cap)?.saturating_sub(2);
        self.change(Size::default(), Size { bytes, nodes: 0 })?;
        target
            .try_reserve(suffix.len())
            .map_err(|_| failure("json_byte_limit"))?;
        target.push_str(suffix);
        Ok(())
    }
    pub(super) fn grow_null(&mut self, values: &mut Vec<Value>, index: usize) -> Result<()> {
        self.grow(values, index, &Value::Null)
    }
    pub(super) fn grow(
        &mut self,
        values: &mut Vec<Value>,
        index: usize,
        value: &Value,
    ) -> Result<()> {
        let size = measure(value, self.cap)?;
        while values.len() <= index {
            self.change(
                Size::default(),
                size.plus(Size {
                    bytes: usize::from(!values.is_empty()),
                    nodes: 0,
                }),
            )?;
            values.push(value.clone());
        }
        Ok(())
    }
}

pub(super) fn index(value: &Value) -> Result<usize> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n < 1024)
        .ok_or_else(|| {
            reject(
                "stream_index",
                "provider content/tool index is outside the bounded range",
            )
        })
}

pub(super) fn canonical_json_string(value: &Value, cap: usize) -> Result<String> {
    // Same canonical key order as the Rhai map conversion, even when another
    // crate enables serde_json's insertion-ordered map feature.
    fn canonical(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let sorted: std::collections::BTreeMap<_, _> = map
                    .iter()
                    .map(|(key, value)| (key.clone(), canonical(value)))
                    .collect();
                Value::Object(sorted.into_iter().collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
            _ => value.clone(),
        }
    }
    String::from_utf8(encoded(&canonical(value), cap)?).map_err(|_| failure("input"))
}
