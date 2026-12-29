use nofy_agent_runtime::{
    hooks::{EventCatalog, HookFactory},
    registry::ModuleFactory,
    settings::{validate_json_schema, validate_json_value},
};
use serde_json::json;

#[test]
fn repeated_declarations_still_validate_each_value_and_changed_schema() {
    let schema = HookFactory::new(EventCatalog::runtime())
        .descriptor()
        .config_schema;
    let value = json!({"event":"before_model"});
    let started = std::time::Instant::now();
    for _ in 0..512 {
        validate_json_value(&schema, &value).unwrap();
        assert!(
            validate_json_value(&schema, &json!({"event":"before_model","timeout_ms":0})).is_err()
        );
    }
    eprintln!(
        "512 valid+invalid real Hook schema pairs: {:?}",
        started.elapsed()
    );
    let mut changed = schema.clone();
    changed["properties"]["timeout_ms"]["minimum"] = json!(0);
    validate_json_value(&changed, &json!({"event":"before_model","timeout_ms":0})).unwrap();
    assert!(validate_json_value(&schema, &json!({"event":"before_model","timeout_ms":0})).is_err());
    for key in ["$ref", "$dynamicRef", "$recursiveRef"] {
        let external = json!({"type":"object",key:"file:///not-a-schema"});
        assert!(validate_json_schema(&external).is_err());
        assert!(validate_json_value(&external, &json!({})).is_err());
    }
}

#[test]
fn recursive_local_schemas_preserve_decisions_and_error_pointers() {
    let schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "$ref":"#/$defs/node",
        "$defs":{"node":{
            "type":"object",
            "properties":{"value":{"type":"integer"},"child":{"$ref":"#/$defs/node"}},
            "required":["value"],"additionalProperties":false
        }}
    });
    validate_json_schema(&schema).unwrap();
    validate_json_value(&schema, &json!({"value":1,"child":{"value":2}})).unwrap();
    let invalid = json!({"value":1,"child":{"value":"wrong"}});
    let details = nofy_agent_runtime::settings::validate_json_value_detailed(&schema, &invalid)
        .unwrap()
        .unwrap_err();
    assert!(details.iter().any(|(path, _)| path == "/child/value"));
    assert!(validate_json_value(&schema, &json!({"value":1,"child":{}})).is_err());
    assert!(validate_json_value(&schema, &json!({"value":1,"unexpected":true})).is_err());
    assert!(validate_json_schema(&json!({"type":"not-a-json-type"})).is_err());
    assert!(validate_json_schema(&json!({"$ref":"#/$defs/missing"})).is_err());
}
