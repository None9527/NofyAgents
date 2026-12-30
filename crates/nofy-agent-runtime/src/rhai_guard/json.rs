//! Rhai's serde serializer promotes out-of-range unsigned integers to FLOAT.
//! Keep those as its native u64 variant instead and perform single-pass bounded
//! conversion so callers neither re-walk trees nor allocate unbounded structures.
use rhai::Dynamic;
use serde_json::{Map, Number, Value};

/// Exact failure class; callers keep their existing public error surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConversionError {
    #[error("JSON node limit")]
    NodeLimit,
    #[error("JSON byte limit")]
    ByteLimit,
    #[error("JSON nesting limit")]
    NestingLimit,
    #[error("unsupported JSON number")]
    UnsupportedNumber,
    #[error("JSON number cannot be represented losslessly")]
    LossyNumber,
    #[error("non-finite JSON number")]
    NonFiniteNumber,
    #[error("unserializable JSON value")]
    Unserializable,
}
type Result<T> = std::result::Result<T, ConversionError>;

/// A caller supplies its existing domain node and byte limits. Number fidelity
/// is strict for model transports; legacy scope and tool serialization keep
/// their previous finite-f64 compatibility.
#[derive(Clone, Copy)]
pub struct Conversion {
    pub max_nodes: usize,
    pub max_bytes: usize,
    pub require_lossless_float: bool,
}

const MAX_DEPTH: usize = 128;

struct Budget {
    nodes: usize,
    max_nodes: usize,
    bytes: usize,
    max_bytes: usize,
}

impl Budget {
    fn new(limits: Conversion) -> Self {
        Self {
            nodes: 0,
            max_nodes: limits.max_nodes,
            bytes: 0,
            max_bytes: limits.max_bytes,
        }
    }

    fn node(&mut self) -> Result<()> {
        self.nodes = self
            .nodes
            .checked_add(1)
            .filter(|n| *n <= self.max_nodes)
            .ok_or(ConversionError::NodeLimit)?;
        Ok(())
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|n| *n <= self.max_bytes)
            .ok_or(ConversionError::ByteLimit)?;
        Ok(())
    }
}

fn json_string_bytes(text: &str) -> usize {
    let mut len = 2usize;
    for byte in text.bytes() {
        len = len.saturating_add(match byte {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        });
    }
    len
}

fn signed_digits(value: i64) -> usize {
    let negative = usize::from(value < 0);
    unsigned_digits(value.unsigned_abs()) + negative
}

fn unsigned_digits(mut value: u64) -> usize {
    let mut digits = 1usize;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

pub fn dynamic(value: &Value, limits: Conversion) -> Result<Dynamic> {
    fn convert(value: &Value, depth: usize, budget: &mut Budget, strict: bool) -> Result<Dynamic> {
        if depth > MAX_DEPTH {
            return Err(ConversionError::NestingLimit);
        }
        budget.node()?;
        Ok(match value {
            Value::Null => {
                budget.charge(4)?;
                Dynamic::UNIT
            }
            Value::Bool(v) => {
                budget.charge(if *v { 4 } else { 5 })?;
                Dynamic::from_bool(*v)
            }
            Value::String(v) => {
                budget.charge(json_string_bytes(v))?;
                Dynamic::from(v.clone())
            }
            Value::Number(number) => {
                if let Some(value) = number.as_i64() {
                    budget.charge(signed_digits(value))?;
                    Dynamic::from_int(value)
                } else if let Some(value) = number.as_u64() {
                    budget.charge(unsigned_digits(value))?;
                    Dynamic::from(value)
                } else {
                    let float = number
                        .as_f64()
                        .filter(|v| v.is_finite())
                        .ok_or(ConversionError::UnsupportedNumber)?;
                    if strict && Number::from_f64(float).as_ref() != Some(number) {
                        return Err(ConversionError::LossyNumber);
                    }
                    budget.charge(number.to_string().len())?;
                    Dynamic::from_float(float)
                }
            }
            Value::Array(values) => {
                budget.charge(2 + values.len().saturating_sub(1))?;
                let mut array = rhai::Array::with_capacity(values.len());
                for item in values {
                    array.push(convert(item, depth + 1, budget, strict)?);
                }
                Dynamic::from_array(array)
            }
            Value::Object(values) => {
                budget.charge(2 + values.len().saturating_sub(1) + values.len())?;
                let mut map = rhai::Map::new();
                for (key, item) in values {
                    budget.charge(json_string_bytes(key))?;
                    map.insert(
                        key.clone().into(),
                        convert(item, depth + 1, budget, strict)?,
                    );
                }
                Dynamic::from_map(map)
            }
        })
    }
    let mut budget = Budget::new(limits);
    convert(value, 0, &mut budget, limits.require_lossless_float)
}

pub fn value(dynamic: &Dynamic, limits: Conversion) -> Result<Value> {
    fn convert(value: &Dynamic, depth: usize, budget: &mut Budget) -> Result<Value> {
        if depth > MAX_DEPTH {
            return Err(ConversionError::NestingLimit);
        }
        budget.node()?;
        if value.is_unit() {
            budget.charge(4)?;
            return Ok(Value::Null);
        }
        if let Ok(flag) = value.as_bool() {
            budget.charge(if flag { 4 } else { 5 })?;
            return Ok(Value::Bool(flag));
        }
        if let Ok(integer) = value.as_int() {
            budget.charge(signed_digits(integer))?;
            return Ok(Value::Number(Number::from(integer)));
        }
        if let Some(unsigned) = value.read_lock::<u64>() {
            let integer = *unsigned;
            budget.charge(unsigned_digits(integer))?;
            return Ok(Value::Number(Number::from(integer)));
        }
        if let Ok(float) = value.as_float() {
            let number = Number::from_f64(float).ok_or(ConversionError::NonFiniteNumber)?;
            budget.charge(number.to_string().len())?;
            return Ok(Value::Number(number));
        }
        if let Some(text) = value.read_lock::<rhai::ImmutableString>() {
            budget.charge(json_string_bytes(text.as_str()))?;
            return Ok(Value::String(text.as_str().to_owned()));
        }
        if let Ok(ch) = value.as_char() {
            let mut encoded = [0u8; 4];
            let text = ch.encode_utf8(&mut encoded);
            budget.charge(json_string_bytes(text))?;
            return Ok(Value::String(text.to_owned()));
        }
        if let Some(array) = value.read_lock::<rhai::Array>() {
            budget.charge(2 + array.len().saturating_sub(1))?;
            let mut result = Vec::with_capacity(array.len());
            for item in array.iter() {
                result.push(convert(item, depth + 1, budget)?);
            }
            return Ok(Value::Array(result));
        }
        if let Some(map) = value.read_lock::<rhai::Map>() {
            budget.charge(2 + map.len().saturating_sub(1) + map.len())?;
            let mut result = Map::with_capacity(map.len());
            for (key, item) in map.iter() {
                budget.charge(json_string_bytes(key.as_str()))?;
                result.insert(key.as_str().to_owned(), convert(item, depth + 1, budget)?);
            }
            return Ok(Value::Object(result));
        }
        if let Some(v) = value.read_lock::<u32>() {
            budget.charge(unsigned_digits(u64::from(*v)))?;
            return Ok(Value::Number(Number::from(*v)));
        }
        if let Some(v) = value.read_lock::<i32>() {
            budget.charge(signed_digits(i64::from(*v)))?;
            return Ok(Value::Number(Number::from(*v)));
        }
        if let Some(v) = value.read_lock::<f32>() {
            let number = Number::from_f64(f64::from(*v)).ok_or(ConversionError::NonFiniteNumber)?;
            budget.charge(number.to_string().len())?;
            return Ok(Value::Number(number));
        }
        Err(ConversionError::Unserializable)
    }
    let mut budget = Budget::new(limits);
    convert(dynamic, 0, &mut budget)
}

/// Fast O(1)-per-string budget validator for worker-resident SSE state.
/// Rejects unserializable values, excessive nesting, node explosions and
/// estimated byte growth above `max_bytes` without serializing the state.
/// The retained immutable subtree is counted against the same node budget
/// before a mutable state is accepted. Return the measured node count to
/// allow the retained subtree to be measured just once.
pub fn check_dynamic_budget_reserving(
    dynamic: &Dynamic,
    limits: Conversion,
    reserved_nodes: usize,
) -> Result<usize> {
    fn visit(value: &Dynamic, depth: usize, budget: &mut Budget) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(ConversionError::NestingLimit);
        }
        budget.node()?;
        if value.is_unit() {
            return budget.charge(4);
        }
        if let Ok(flag) = value.as_bool() {
            return budget.charge(if flag { 4 } else { 5 });
        }
        if let Ok(integer) = value.as_int() {
            return budget.charge(signed_digits(integer));
        }
        if let Some(unsigned) = value.read_lock::<u64>() {
            return budget.charge(unsigned_digits(*unsigned));
        }
        if let Ok(float) = value.as_float() {
            if !float.is_finite() {
                return Err(ConversionError::NonFiniteNumber);
            }
            return budget.charge(16);
        }
        if let Some(text) = value.read_lock::<rhai::ImmutableString>() {
            return budget.charge(text.len().saturating_add(2));
        }
        if value.as_char().is_ok() {
            return budget.charge(6);
        }
        if let Some(array) = value.read_lock::<rhai::Array>() {
            budget.charge(2 + array.len().saturating_sub(1))?;
            for item in array.iter() {
                visit(item, depth + 1, budget)?;
            }
            return Ok(());
        }
        if let Some(map) = value.read_lock::<rhai::Map>() {
            budget.charge(2 + map.len().saturating_sub(1) + map.len())?;
            for (key, item) in map.iter() {
                budget.charge(key.len().saturating_add(2))?;
                visit(item, depth + 1, budget)?;
            }
            return Ok(());
        }
        if value.read_lock::<u32>().is_some()
            || value.read_lock::<i32>().is_some()
            || value
                .read_lock::<f32>()
                .is_some_and(|float| float.is_finite())
        {
            return budget.charge(16);
        }
        Err(ConversionError::Unserializable)
    }
    let mut budget = Budget::new(limits);
    budget.max_nodes = limits
        .max_nodes
        .checked_sub(reserved_nodes)
        .ok_or(ConversionError::NodeLimit)?;
    visit(dynamic, 0, &mut budget)?;
    Ok(budget.nodes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shared_conversion_preserves_exact_values_and_distinct_limit_failures() {
        let value = json!({"integer":u64::MAX,"string":"\n\"é","value":[1.25,true,null]});
        let size = serde_json::to_vec(&value).unwrap().len();
        for require_lossless_float in [false, true] {
            let limits = Conversion {
                max_nodes: 7,
                max_bytes: size,
                require_lossless_float,
            };
            let encoded = dynamic(&value, limits).unwrap();
            assert_eq!(super::value(&encoded, limits).unwrap(), value);
            let smaller = Conversion {
                max_bytes: size - 1,
                ..limits
            };
            assert_eq!(
                dynamic(&value, smaller).unwrap_err(),
                ConversionError::ByteLimit
            );
            assert_eq!(
                super::value(&encoded, smaller).unwrap_err(),
                ConversionError::ByteLimit
            );
            let fewer = Conversion {
                max_nodes: 6,
                ..limits
            };
            assert_eq!(
                dynamic(&value, fewer).unwrap_err(),
                ConversionError::NodeLimit
            );
            assert_eq!(
                super::value(&encoded, fewer).unwrap_err(),
                ConversionError::NodeLimit
            );
            assert_eq!(
                check_dynamic_budget_reserving(
                    &encoded,
                    Conversion {
                        max_bytes: 1024,
                        ..limits
                    },
                    0
                )
                .unwrap(),
                7
            );
            assert_eq!(
                check_dynamic_budget_reserving(
                    &encoded,
                    Conversion {
                        max_bytes: 1024,
                        ..limits
                    },
                    1
                )
                .unwrap_err(),
                ConversionError::NodeLimit
            );
            assert_eq!(
                super::value(&Dynamic::from_float(f64::NAN), limits).unwrap_err(),
                ConversionError::NonFiniteNumber
            );
            assert_eq!(
                super::value(&Dynamic::from(rhai::FnPtr::new("work").unwrap()), limits)
                    .unwrap_err(),
                ConversionError::Unserializable
            );
        }
    }
}
