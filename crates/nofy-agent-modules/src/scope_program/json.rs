//! Scope-program serialization policy preserving legacy finite-f64 compatibility.
use nofy_agent_runtime::rhai_guard::json::{self, Conversion, ConversionError};
use rhai::{Dynamic, EvalAltResult};
use serde_json::Value;
type Result<T> = std::result::Result<T, Box<EvalAltResult>>;

fn limits(max_bytes: usize) -> Conversion {
    Conversion {
        max_nodes: 65_536,
        max_bytes,
        require_lossless_float: false,
    }
}

fn scope_error(error: ConversionError) -> Box<EvalAltResult> {
    match error {
        ConversionError::NodeLimit => "scope JSON node limit".into(),
        ConversionError::ByteLimit => "scope JSON byte limit".into(),
        other => other.to_string().into(),
    }
}

pub(super) fn dynamic(value: &Value, max_bytes: usize) -> Result<Dynamic> {
    json::dynamic(value, limits(max_bytes)).map_err(scope_error)
}

pub(super) fn value(value: &Dynamic, max_bytes: usize) -> Result<Value> {
    json::value(value, limits(max_bytes)).map_err(scope_error)
}
