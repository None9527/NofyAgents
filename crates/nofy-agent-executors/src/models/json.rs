//! Model-protocol serialization policy; conversion and budgets are shared.
use nofy_agent_runtime::rhai_guard::json::{self, Conversion};
use rhai::{Dynamic, EvalAltResult};
use serde_json::Value;
type Result<T> = std::result::Result<T, Box<EvalAltResult>>;

fn limits(max_bytes: usize) -> Conversion {
    Conversion {
        max_nodes: 131_072,
        max_bytes,
        require_lossless_float: true,
    }
}

pub(crate) fn dynamic(value: &Value, max_bytes: usize) -> Result<Dynamic> {
    json::dynamic(value, limits(max_bytes)).map_err(|error| error.to_string().into())
}

pub(crate) fn value(value: &Dynamic, max_bytes: usize) -> Result<Value> {
    json::value(value, limits(max_bytes)).map_err(|error| error.to_string().into())
}

pub(crate) fn check_dynamic_budget(value: &Dynamic, max_bytes: usize) -> Result<()> {
    check_dynamic_budget_reserving(value, max_bytes, 0).map(|_| ())
}

pub(crate) fn check_dynamic_budget_reserving(
    value: &Dynamic,
    max_bytes: usize,
    reserved_nodes: usize,
) -> Result<usize> {
    json::check_dynamic_budget_reserving(value, limits(max_bytes), reserved_nodes)
        .map_err(|error| error.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_json_is_lossless_but_unserializable_values_and_excessive_depth_fail() {
        let expected = serde_json::json!([
            u64::MAX,
            i64::MIN,
            9007199254740993u64,
            1.0,
            1.25,
            null,
            {"id": u64::MAX}
        ]);
        let dyn_val = dynamic(&expected, 1024 * 1024).unwrap();
        assert_eq!(value(&dyn_val, 1024 * 1024).unwrap(), expected);
        check_dynamic_budget(&dyn_val, 1024 * 1024).unwrap();
        assert!(value(&Dynamic::from(rhai::FnPtr::new("work").unwrap()), 1024).is_err());
        assert!(
            check_dynamic_budget(&Dynamic::from(rhai::FnPtr::new("work").unwrap()), 1024).is_err()
        );
        let mut nested = Dynamic::UNIT;
        for _ in 0..130 {
            nested = Dynamic::from_array(vec![nested]);
        }
        assert!(value(&nested, 1024 * 1024).is_err());
        assert!(check_dynamic_budget(&nested, 1024 * 1024).is_err());
    }

    #[test]
    fn node_and_byte_budgets_reject_amplified_nested_containers() {
        let mut node = Dynamic::from_array(vec![Dynamic::from_int(1); 8]);
        for _ in 0..16 {
            node = Dynamic::from_array(vec![node.clone(), node]);
        }
        assert!(value(&node, 16 * 1024 * 1024).is_err());
        assert!(check_dynamic_budget(&node, 16 * 1024 * 1024).is_err());
    }
}
