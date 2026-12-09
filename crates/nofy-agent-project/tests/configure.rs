use nofy_agent_project::*;
use nofy_protocol::{JsonAny, JsonObject, PatchOp};
use serde_json::{Map, json};
use std::collections::BTreeMap;

fn no_pkg(_: &str, _: &str, _: &str) -> Result<repository::PackageView> {
    Err(Error::new("not_found", "no packages"))
}

#[test]
fn configure_updates_actual_settings_atomically_and_preserves_literal_values() {
    let mut source = Source::empty("coder", "system").unwrap();
    source
        .put_json("project.json", &json!({"settings":"public/settings.json"}))
        .unwrap();
    source
        .put_json(
            "public/settings.json",
            &json!({"connection":{"endpoint":"original","limit":1}}),
        )
        .unwrap();
    source.settings_json =
        Some(json!({"connection":{"endpoint":"override","limit":2}}).to_string());
    source.refresh_manifest().unwrap();
    let literal = json!({"$file":"this-is-business-data"});
    let mut settings_map = Map::new();
    settings_map.insert("connection".into(), json!({"limit": 3}));
    settings_map.insert("literal".into(), literal.clone());
    let mut set_map = BTreeMap::new();
    set_map.insert("/connection/endpoint".into(), JsonAny(json!("updated")));
    set_map.insert("/flag".into(), JsonAny(json!(null)));
    patch(
        &mut source,
        &[PatchOp::Configure {
            agent: Some("coder".into()),
            system_name: None,
            settings: Some(JsonObject(settings_map)),
            set: Some(set_map),
            required_policies: None,
            required_governance: None,
        }],
        &FactoryKinds::new(),
        no_pkg,
    )
    .unwrap();
    assert!(source.settings_json.is_none());
    let settings = source.json("public/settings.json").unwrap();
    assert_eq!(
        settings,
        json!({"connection":{"endpoint":"updated","limit":3},"literal":literal,"flag":null})
    );
    let before = source.digest().unwrap();
    let mut bad_set = BTreeMap::new();
    bad_set.insert("".into(), JsonAny(json!("invalid-root")));
    assert!(
        patch(
            &mut source,
            &[PatchOp::Configure {
                agent: Some("coder".into()),
                system_name: None,
                settings: None,
                set: Some(bad_set),
                required_policies: None,
                required_governance: None,
            }],
            &FactoryKinds::new(),
            no_pkg,
        )
        .is_err()
    );
    assert_eq!(source.digest().unwrap(), before);
    complete(&source).unwrap();
}
