//! Shared bounded Serde JSON visitor for native wire handling and optional scripts.
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Number, Value};

pub const MAX_EVAL_MEMORY_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_SINGLE_STRING_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_JSON_DEPTH: usize = 64;
pub const MAX_JSON_NODES: usize = 65_536;

/// Optional invocation-wide accounting, independent of the scripting engine.
pub trait AllocationGuard {
    fn remaining_bytes(&self) -> usize;
    fn charge_bytes(&self, bytes: usize) -> bool;
    fn mark_exceeded(&self);
}

/// Error returned by [`parse_bounded_json`] and [`parse_bounded_json_objects`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedJsonError {
    pub message: String,
    pub line: u64,
    pub column: u64,
    pub is_limit: bool,
}

const JSON_LIMIT_MARKER: &str = "JSON memory/node/depth limit exceeded";

struct JsonParseBudget<'a> {
    nodes: usize,
    max_nodes: usize,
    bytes: usize,
    max_bytes: usize,
    guard: Option<&'a dyn AllocationGuard>,
    hit_limit: bool,
}

impl<'a> JsonParseBudget<'a> {
    fn new(max_bytes: usize, max_nodes: usize, guard: Option<&'a dyn AllocationGuard>) -> Self {
        let capped_bytes = match guard {
            Some(g) => max_bytes.min(g.remaining_bytes()),
            None => max_bytes.min(MAX_EVAL_MEMORY_BYTES),
        };
        Self {
            nodes: 0,
            max_nodes: max_nodes.min(MAX_JSON_NODES),
            bytes: 0,
            max_bytes: capped_bytes,
            guard,
            hit_limit: false,
        }
    }

    fn charge_node<E: serde::de::Error>(&mut self, extra_bytes: usize) -> Result<(), E> {
        self.nodes = self.nodes.saturating_add(1);
        self.charge_bytes(extra_bytes.saturating_add(std::mem::size_of::<Value>()))
    }

    fn charge_bytes<E: serde::de::Error>(&mut self, extra_bytes: usize) -> Result<(), E> {
        self.bytes = self.bytes.saturating_add(extra_bytes);
        if self.nodes > self.max_nodes || self.bytes > self.max_bytes {
            self.hit_limit = true;
            if let Some(guard) = self.guard {
                guard.mark_exceeded();
            }
            return Err(E::custom(JSON_LIMIT_MARKER));
        }
        if let Some(guard) = self.guard
            && !guard.charge_bytes(extra_bytes)
        {
            self.hit_limit = true;
            return Err(E::custom(JSON_LIMIT_MARKER));
        }
        Ok(())
    }
}

struct BoundedKeySeed<'a, 'b> {
    budget: &'b mut JsonParseBudget<'a>,
}

impl<'de> DeserializeSeed<'de> for BoundedKeySeed<'_, '_> {
    type Value = String;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyVisitor<'a, 'b>(&'b mut JsonParseBudget<'a>);
        impl<'de> Visitor<'de> for KeyVisitor<'_, '_> {
            type Value = String;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON object key")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                self.0.charge_bytes(v.len().saturating_add(24))?;
                Ok(v.to_owned())
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                self.0.charge_bytes(v.len().saturating_add(24))?;
                Ok(v)
            }
        }
        deserializer.deserialize_string(KeyVisitor(self.budget))
    }
}

struct BoundedJsonSeed<'a, 'b> {
    depth: usize,
    budget: &'b mut JsonParseBudget<'a>,
}

impl<'de> DeserializeSeed<'de> for BoundedJsonSeed<'_, '_> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth > MAX_JSON_DEPTH {
            self.budget.hit_limit = true;
            if let Some(guard) = self.budget.guard {
                guard.mark_exceeded();
            }
            return Err(serde::de::Error::custom(JSON_LIMIT_MARKER));
        }
        deserializer.deserialize_any(BoundedJsonVisitor {
            depth: self.depth,
            budget: self.budget,
        })
    }
}

struct BoundedJsonVisitor<'a, 'b> {
    depth: usize,
    budget: &'b mut JsonParseBudget<'a>,
}

impl<'de> Visitor<'de> for BoundedJsonVisitor<'_, '_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any bounded JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite JSON float"))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Null)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Null)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.budget.charge_node(v.len())?;
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        self.budget.charge_node(v.len())?;
        Ok(Value::String(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        self.budget.charge_node(24)?;
        let mut out = Vec::new();
        while let Some(elem) = seq.next_element_seed(BoundedJsonSeed {
            depth: self.depth + 1,
            budget: self.budget,
        })? {
            out.push(elem);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        self.budget.charge_node(48)?;
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key_seed(BoundedKeySeed {
            budget: self.budget,
        })? {
            let value = map.next_value_seed(BoundedJsonSeed {
                depth: self.depth + 1,
                budget: self.budget,
            })?;
            out.insert(key, value);
        }
        Ok(Value::Object(out))
    }
}

/// Streaming bounded JSON parser: enforces byte, node, and nesting-depth caps during
/// deserialization (preventing unbounded `serde_json::Value` DOM peaks such as `[0,0,...]`).
pub fn parse_bounded_json(
    text: &str,
    max_bytes: usize,
    max_nodes: usize,
    guard: Option<&dyn AllocationGuard>,
) -> Result<Value, BoundedJsonError> {
    if text.len() > max_bytes {
        return Err(BoundedJsonError {
            message: "JSON byte limit exceeded".into(),
            line: 1,
            column: 1,
            is_limit: true,
        });
    }
    let mut budget = JsonParseBudget::new(max_bytes, max_nodes, guard);
    let mut de = serde_json::Deserializer::from_str(text);
    let value = BoundedJsonSeed {
        depth: 0,
        budget: &mut budget,
    }
    .deserialize(&mut de)
    .map_err(|err| BoundedJsonError {
        message: if budget.hit_limit {
            JSON_LIMIT_MARKER.into()
        } else {
            err.to_string()
        },
        line: err.line() as u64,
        column: err.column() as u64,
        is_limit: budget.hit_limit,
    })?;
    de.end().map_err(|err| BoundedJsonError {
        message: err.to_string(),
        line: err.line() as u64,
        column: err.column() as u64,
        is_limit: false,
    })?;
    Ok(value)
}

/// Parse up to `max_items` concatenated top-level JSON objects under a shared node/byte budget.
pub fn parse_bounded_json_objects(
    text: &str,
    max_bytes: usize,
    max_nodes: usize,
    max_items: usize,
    guard: Option<&dyn AllocationGuard>,
) -> Vec<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes || !trimmed.starts_with('{') {
        return Vec::new();
    }
    let mut budget = JsonParseBudget::new(max_bytes, max_nodes, guard);
    let mut objects = Vec::new();
    let mut de = serde_json::Deserializer::from_str(trimmed);
    loop {
        if objects.len() >= max_items {
            return Vec::new();
        }
        let Ok(Value::Object(map)) = BoundedJsonSeed {
            depth: 0,
            budget: &mut budget,
        }
        .deserialize(&mut de) else {
            return Vec::new();
        };
        objects.push(Value::Object(map));
        if de.end().is_ok() {
            break;
        }
    }
    if objects.len() >= 2 {
        objects
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_preserves_integer_bounds_and_distinguishes_limits_from_syntax() {
        let val = parse_bounded_json(
            r#"{"u":18446744073709551615,"i":-9223372036854775808}"#,
            1024,
            32,
            None,
        )
        .unwrap();
        assert_eq!(val["u"].as_u64(), Some(u64::MAX));
        assert_eq!(val["i"].as_i64(), Some(i64::MIN));
        assert!(
            !parse_bounded_json("{", 1024, 32, None)
                .unwrap_err()
                .is_limit
        );
        assert!(
            parse_bounded_json("[0,0]", 1024, 2, None)
                .unwrap_err()
                .is_limit
        );
    }
}
