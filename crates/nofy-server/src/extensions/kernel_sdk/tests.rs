use super::{
    KernelSdkExtension,
    config::KernelSdkFactory,
    dispatch::{sdk_live_wait, sdk_tool_output},
    runs::append_attached_page,
};
use nofy_agent_project::{ProjectStore, repository::ModuleStore};
use nofy_agent_runtime::registry::{ModuleFactory, ModuleInstance};
use nofy_tool::runtime::dispatch::ApprovalEffect;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

#[test]
fn sdk_live_wait_requires_explicit_blocking_wait_on_an_actual_live_target() {
    let active = json!({"task_id":"child-1","status":"running"});
    let waiting = json!({"run_id":"child-1","timeout_ms":1000});
    assert!(sdk_live_wait(&waiting, &active, "root"));
    assert!(!sdk_live_wait(&waiting, &active, "child-1"));
    assert!(!sdk_live_wait(
        &json!({"run_id":"child-1","timeout_ms":0}),
        &active,
        "root"
    ));
    assert!(!sdk_live_wait(
        &json!({"run_id":"child-1","timeout_ms":20}),
        &active,
        "root"
    ));
    assert!(!sdk_live_wait(
        &json!({"run_id":"child-1"}),
        &active,
        "root"
    ));
    assert!(!sdk_live_wait(
        &waiting,
        &json!({"task_id":"child-2","status":"running"}),
        "root"
    ));
    for status in [
        "completed",
        "failed",
        "paused",
        "cancelled",
        "checkpoint",
        "budget_exceeded",
    ] {
        assert!(!sdk_live_wait(
            &waiting,
            &json!({"task_id":"child-1","status":status}),
            "root"
        ));
    }
    let managed = json!({"mode":"settled","settled":false,"run_id":"child-1",
        "status":{"run":{"status":"running"}}});
    assert!(sdk_live_wait(&waiting, &managed, "root"));
    let mut paused = managed.clone();
    paused["status"]["run"]["status"] = json!("waiting");
    assert!(!sdk_live_wait(&waiting, &paused, "root"));
    let mut settled = managed.clone();
    settled["settled"] = json!(true);
    assert!(!sdk_live_wait(&waiting, &settled, "root"));
    assert!(!sdk_live_wait(
        &json!({"session_id":"s","timeout_ms":1000}),
        &managed,
        "root"
    ));
    assert!(!sdk_live_wait(
        &waiting,
        &json!({"mode":"events","run_id":"child-1","events":[]}),
        "root"
    ));
}

#[test]
fn attached_page_keeps_host_cursor_and_exact_large_task_cursor_separate() {
    let mut response = json!({"next_cursor":"host-cursor","runs":[]});
    append_attached_page(&mut response, json!({"tasks":[{"task_id":"first","status":"running"}],"has_more":true,"next_cursor":9007199254740993u64})).unwrap();
    assert_eq!(response.get("next_cursor"), Some(&json!("host-cursor")));
    assert_eq!(
        response.get("attached_next_cursor"),
        Some(&json!("attached-v1:9007199254740993"))
    );
    assert_eq!(response.get("attached_has_more"), Some(&json!(true)));
    let mut response = json!({});
    append_attached_page(
        &mut response,
        json!({"tasks":[],"has_more":false,"next_cursor":null}),
    )
    .unwrap();
    assert_eq!(response.get("attached_tasks"), Some(&json!([])));
    assert!(
        !response
            .as_object()
            .unwrap()
            .contains_key("attached_next_cursor")
    );
    assert!(
        append_attached_page(
            &mut response,
            json!({"tasks":[],"has_more":true,"next_cursor":null})
        )
        .is_err()
    );
}

fn test_factory() -> (tempfile::TempDir, KernelSdkFactory) {
    let dir = tempfile::tempdir().unwrap();
    let projects = ProjectStore::open(&dir.path().join("projects")).unwrap();
    let modules = ModuleStore::open(&dir.path().join("modules")).unwrap();
    let ext = KernelSdkExtension::new(projects, modules, None);
    let factory = KernelSdkFactory {
        service: Arc::clone(&ext.service),
    };
    (dir, factory)
}

#[test]
fn config_rejects_unknown_fields_empty_ops_and_cli_only_ops() {
    let (_dir, factory) = test_factory();

    // Unknown field rejected
    let err = factory.build(
        &json!({"allow_operations": ["schema"], "extra": true}),
        &BTreeMap::new(),
    );
    assert!(err.is_err());

    // Empty allow_operations rejected
    let err = factory.build(&json!({"allow_operations": []}), &BTreeMap::new());
    assert!(err.is_err());

    // Unknown operation rejected
    let err = factory.build(
        &json!({"allow_operations": ["not.a.real.op"]}),
        &BTreeMap::new(),
    );
    assert!(err.is_err());

    // CLI-only operations (mcp_tool == None) rejected
    for cli_only in ["credential.put", "credential.delete"] {
        let err = factory.build(&json!({"allow_operations": [cli_only]}), &BTreeMap::new());
        assert!(err.is_err(), "{cli_only} must be rejected");
    }
}

#[test]
fn dynamic_tool_definitions_match_protocol_and_read_only_effects() {
    let (_dir, factory) = test_factory();
    let instance = factory
        .build(
            &json!({
                "allow_operations": [
                    "schema",
                    "run.list",
                    "run.start",
                    "package.init",
                    "project.patch"
                ],
                "background_targets": [
                    "worker-a",
                    { "system": "demo", "release": "rel-1", "program": "worker-b" }
                ],
                "attached_targets": ["task", "assemble"]
            }),
            &BTreeMap::new(),
        )
        .unwrap();
    let ModuleInstance::ToolPack(catalog) = instance else {
        panic!("expected ToolPack");
    };
    for (op, expected_effect) in [
        ("schema", ApprovalEffect::ReadOnly),
        ("run.list", ApprovalEffect::ReadOnly),
        ("run.start", ApprovalEffect::Unknown),
        ("package.init", ApprovalEffect::ReadOnly),
        ("project.patch", ApprovalEffect::Unknown),
    ] {
        let spec = nofy_protocol::lookup_operation(op).unwrap();
        let mcp_name = spec.mcp_tool.unwrap();
        let entry = catalog.get(mcp_name).unwrap();
        assert_eq!(entry.definition.function.name, mcp_name);
        assert_eq!(
            entry.definition.function.description.as_deref(),
            Some(spec.summary)
        );
        assert_eq!(entry.definition.function.parameters, spec.input_schema());
        assert_eq!(entry.dispatch.approval_effect(), expected_effect);
        assert!(!entry.dispatch.is_resumable());
    }
}

#[test]
fn run_control_scoped_parameters_narrows_advertisement_without_weakening_call_validation() {
    let (_dir, factory) = test_factory();
    let instance = factory
        .build(
            &json!({
                "allow_operations": ["run.control"]
            }),
            &BTreeMap::new(),
        )
        .unwrap();
    let ModuleInstance::ToolPack(catalog) = instance else {
        panic!("expected ToolPack");
    };
    let control = catalog.get("nofy_run_control").unwrap();
    let ext = nofy_tool::runtime::TypedExtensions::default();

    // Advertisement (call == None) narrows to the 3 agent-callable actions.
    let advertised = control.dispatch.scoped_parameters(&ext, None).unwrap();
    assert_eq!(
        advertised["properties"]["action"]["enum"],
        json!(["cancel", "resume", "retry_model"])
    );
    assert!(advertised["properties"].get("approval_id").is_none());
    assert!(advertised["properties"].get("gate_id").is_none());
    assert!(advertised["properties"].get("limits").is_none());
    assert!(advertised["properties"].get("value").is_none());

    // Call validation (call == Some) uses full DTO so operator-only actions reach
    // handle_run_control and fail closed with explicit structured reason codes.
    assert!(
        control
            .dispatch
            .scoped_parameters(&ext, Some(&json!({"run_id": "r", "action": "approve"})))
            .is_none()
    );
    assert!(
        control.definition.function.parameters["properties"]
            .get("approval_id")
            .is_some()
    );
}

#[test]
fn compact_sdk_release_view_preserves_exact_bundle_and_legacy_behavior() {
    let payload = vec!["PRIVATE-LOCKED-SOURCE"; 4096].join(" ");
    let value = json!({"mode":"validate","valid":true,"release":"release-digest",
        "bundle":{"document":{"modules":[{"reference":{"id":"worker","version":"1"},
        "factory":"model.programmed","config":{"payload":payload}}]}}});
    let id = nofy_tool::protocol::ToolId::new("nofy_release_check").unwrap();
    let compact = sdk_tool_output(id.clone(), value.clone(), "release.check", true);
    assert_eq!(compact.value, value);
    let rendered = serde_json::to_string(&compact.model_output).unwrap();
    assert!(rendered.contains("release-digest"));
    assert!(rendered.contains("compact_release_receipt"));
    assert!(rendered.contains("full_bundle_retained"));
    assert!(rendered.contains("model.programmed"));
    assert!(!rendered.contains("PRIVATE-LOCKED-SOURCE"));
    let legacy = sdk_tool_output(id, value.clone(), "release.check", false);
    assert_eq!(legacy.value, value);
    assert!(
        serde_json::to_string(&legacy.model_output)
            .unwrap()
            .contains("PRIVATE-LOCKED-SOURCE")
    );
    let compact_publish = sdk_tool_output(
        nofy_tool::protocol::ToolId::new("nofy_release_deploy").unwrap(),
        value.clone(),
        "release.deploy",
        true,
    );
    assert_eq!(compact_publish.value, value);
    assert!(
        !serde_json::to_string(&compact_publish.model_output)
            .unwrap()
            .contains("PRIVATE-LOCKED-SOURCE")
    );
    let ordinary = sdk_tool_output(
        nofy_tool::protocol::ToolId::new("nofy_release_inspect").unwrap(),
        value,
        "release.inspect",
        true,
    );
    assert!(
        serde_json::to_string(&ordinary.model_output)
            .unwrap()
            .contains("PRIVATE-LOCKED-SOURCE")
    );
}
