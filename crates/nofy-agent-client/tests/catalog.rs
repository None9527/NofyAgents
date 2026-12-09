//! Contract catalog, validation, and ToolsetMask invariants for `nofy.kernel/v2`.

use nofy_agent_client::{
    ERROR_CODES, OperationView, ToolsetMask, nearest, operation, operations, validate,
};
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn operation_catalog_is_43_sdk_41_mcp_with_unique_english_summaries() {
    let all = operations();
    assert_eq!(all.len(), 43);
    let mcp_count = all.iter().filter(|spec| spec.mcp_tool.is_some()).count();
    assert_eq!(mcp_count, 41);

    let mut owners: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for spec in all {
        let summary = spec.summary.trim();
        assert!(
            summary.len() >= 20,
            "{} has no real summary: {summary:?}",
            spec.operation
        );
        assert!(
            !summary
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "{} summary is not English",
            spec.operation
        );
        owners.entry(summary).or_default().push(spec.operation);
    }
    let shared: Vec<_> = owners.iter().filter(|(_, ops)| ops.len() > 1).collect();
    assert!(shared.is_empty(), "shared summaries: {shared:?}");
}

#[test]
fn error_messages_say_what_is_wrong_without_echoing_sensitive_input() {
    let secret = "do-not-print-this-secret-value";
    let err = validate(
        "run.wait",
        &json!({
            "run_id": "r1",
            "limit": secret,
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, "local_input");
    assert!(err.message.contains("/limit"), "{}", err.message);
    assert!(err.message.contains("expected integer"), "{}", err.message);
    assert!(
        !err.message.contains(secret) && !err.details.to_string().contains(secret),
        "offending value must never be echoed"
    );

    let missing_rev = validate("project.delete", &json!({"project_id": "p1"})).unwrap_err();
    assert!(
        missing_rev.message.contains("/expected_revision"),
        "{}",
        missing_rev.message
    );
    assert!(
        missing_rev.message.contains("last read"),
        "{}",
        missing_rev.message
    );
}

#[test]
fn unknown_names_point_to_the_nearest_real_v2_operations() {
    let names = || operations().iter().map(|spec| spec.operation);
    assert_eq!(
        nearest("run.inspekt", names()).first().map(String::as_str),
        Some("run.inspect")
    );
    let fragment = nearest("inspect", names());
    assert!(
        !fragment.is_empty() && fragment.iter().all(|n| n.contains("inspect")),
        "{fragment:?}"
    );
    assert!(nearest("zzzzzzzzzz", names()).is_empty());
    assert!(nearest("", names()).is_empty());

    let error = operation("session.sned").unwrap_err();
    assert_eq!(error.code, "unsupported_operation");
    assert!(
        error.message.contains("did you mean session.send"),
        "{}",
        error.message
    );
    assert!(
        error.details["suggestions"]
            .as_array()
            .is_some_and(|s| !s.is_empty())
    );
}

#[test]
fn toolset_masks_support_single_and_comma_combinations_and_isolate_cli_only_ops() {
    assert_eq!(ToolsetMask::default(), ToolsetMask::RUN);
    let combo = ToolsetMask::parse("build,eval").unwrap();
    assert_eq!(combo.canonical_name(), "build,eval");

    let view = OperationView::sdk(combo);
    assert!(view.require("describe").is_ok());
    assert!(view.require("schema").is_ok());
    assert!(view.require("project.patch").is_ok());
    assert!(view.require("eval.run").is_ok());
    assert!(view.require("gate.promote").is_ok());
    assert!(view.require("session.send").is_err());
    assert!(view.require("credential.put").is_err());

    let ops_sdk = OperationView::sdk(ToolsetMask::OPS);
    let ops_mcp = OperationView::mcp(ToolsetMask::OPS);
    assert!(ops_sdk.require("credential.put").is_ok());
    assert!(ops_sdk.require("credential.delete").is_ok());
    assert!(ops_mcp.require("credential.list").is_ok());
    assert!(ops_mcp.require("credential.put").is_err());
    assert!(ops_mcp.require("credential.delete").is_err());

    for spec in ERROR_CODES {
        assert_eq!(
            nofy_agent_client::error_exit_code(spec.code),
            spec.error.exit_code()
        );
    }
}
