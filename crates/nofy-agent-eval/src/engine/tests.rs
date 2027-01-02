use super::helpers::extract_leaf_approval_request;
use super::*;

#[test]
fn baseline_cache_rejects_unconfirmed_or_technical_results() {
    let case = EvalCaseSpec {
        id: "case".into(),
        tags: vec![],
        input: None,
        parameters: None,
        workspace: None,
        assertions: Default::default(),
        verifier: None,
        timeout_ms: None,
        approval_policy: None,
    };
    let score = |status: &str, usage: bool| {
        score_case_execution(
            &case,
            "run".into(),
            ExtractedTrace {
                status: status.into(),
                usage_evidence_complete: usage,
                model_start_count: Some(1),
                model_usage_event_count: Some(1),
                ..Default::default()
            },
            None,
            false,
        )
    };
    let cacheable = |result: CaseExecutionResult| {
        baseline_results_cacheable(&BTreeMap::from([("case".into(), result)]))
    };
    assert!(!cacheable(score("failed", false)), "technical failure");
    assert!(!cacheable(score("paused", false)), "unsettled run");
    assert!(!cacheable(score("completed", false)), "unqualified usage");
    assert!(cacheable(score("completed", true)), "confirmed completion");
    let mut business = score("completed", true);
    business.passed = false;
    business.business_passed = Some(false);
    business.failure_class = Some(FailureClass::AssertionFailed);
    assert!(
        cacheable(business),
        "verified business failure is useful evidence"
    );
    let mut no_model = score("completed", false);
    no_model.model_start_count = Some(0);
    no_model.model_usage_event_count = Some(0);
    assert!(
        cacheable(no_model),
        "pure tool workflow without model activity"
    );
}

#[test]
fn rebind_document_workspace_updates_directory_cwd_scope_and_nested_workflows() {
    let mut doc: SystemDocument = serde_json::from_value(json!({
        "schema_version": 1,
        "name": "omni-test",
        "modules": [
            {
                "reference": { "id": "files.project-read", "version": "1" },
                "factory": "resource.directory",
                "config": { "path": "/orig/ws", "access": "read_only" }
            },
            {
                "reference": { "id": "files.project-write", "version": "1" },
                "factory": "resource.directory",
                "config": { "path": "/orig/ws", "access": "read_write" }
            },
            {
                "reference": { "id": "command.project-execute", "version": "1" },
                "factory": "resource.directory",
                "config": { "path": "/orig/ws", "access": "read_write_execute" }
            },
            {
                "reference": { "id": "files.cwd", "version": "1" },
                "factory": "binding.cwd",
                "config": { "cwd": "/orig/ws" }
            },
            {
                "reference": { "id": "scope", "version": "1" },
                "factory": "resource.scope_program",
                "config": {
                    "source": { "kind": "artifact", "entries": ["scope.rhai"] },
                    "cwd": "/orig/ws"
                }
            },
            {
                "reference": { "id": "nested-wf", "version": "1" },
                "factory": "resource.workflow",
                "config": {
                    "document": {
                        "modules": [
                            {
                                "reference": { "id": "inner-dir", "version": "1" },
                                "factory": "resource.directory",
                                "config": { "path": "/orig/inner", "access": "read_only" }
                            }
                        ]
                    }
                }
            },
            {
                "reference": { "id": "prompt", "version": "1" },
                "factory": "prompt.static",
                "config": { "text": "unchanged" }
            }
        ],
        "programs": {}
    }))
    .unwrap();

    let changed = rebind_document_workspace(&mut doc, "/tmp/case-ws-123").unwrap();
    assert!(changed);
    assert_eq!(doc.modules[0].config["path"], "/tmp/case-ws-123");
    assert_eq!(doc.modules[0].config["access"], "read_only");
    assert_eq!(doc.modules[1].config["path"], "/tmp/case-ws-123");
    assert_eq!(doc.modules[1].config["access"], "read_write");
    assert_eq!(doc.modules[2].config["path"], "/tmp/case-ws-123");
    assert_eq!(doc.modules[2].config["access"], "read_write_execute");
    assert_eq!(doc.modules[3].config["cwd"], "/tmp/case-ws-123");
    assert_eq!(doc.modules[4].config["cwd"], "/tmp/case-ws-123");
    assert_eq!(
        doc.modules[5].config["document"]["modules"][0]["config"]["path"],
        "/tmp/case-ws-123"
    );
    assert_eq!(
        doc.modules[5].config["document"]["modules"][0]["config"]["access"],
        "read_only"
    );
    assert_eq!(doc.modules[6].config["text"], "unchanged");

    // System with no directory/cwd modules returns false (no recompile needed).
    let mut plain: SystemDocument = serde_json::from_value(json!({
        "schema_version": 1,
        "name": "plain",
        "modules": [
            {
                "reference": { "id": "prompt", "version": "1" },
                "factory": "prompt.static",
                "config": { "text": "hi" }
            }
        ],
        "programs": {}
    }))
    .unwrap();
    assert!(!rebind_document_workspace(&mut plain, "/tmp/case-ws-123").unwrap());
}

#[test]
fn compute_suite_digest_distinguishes_approval_policies() {
    let cases = vec![EvalCaseSpec {
        id: "c1".into(),
        tags: vec![],
        input: Some(json!("hi")),
        parameters: None,
        workspace: None,
        assertions: Default::default(),
        verifier: None,
        timeout_ms: None,
        approval_policy: None,
    }];
    let d_auto =
        compute_suite_digest(&cases, 60_000, EvalApprovalPolicy::AutoApproveEffects).unwrap();
    let d_fail = compute_suite_digest(&cases, 60_000, EvalApprovalPolicy::FailOnPause).unwrap();
    assert_ne!(d_auto, d_fail);
}

#[test]
fn extract_leaf_approval_request_unwraps_nested_child_and_rejects_non_approval() {
    let approval_reason = json!({
        "kind": "child_paused",
        "run_id": "child-1",
        "reason": {
            "kind": "approval",
            "request": {
                "run_id": "child-1",
                "thread_id": "thread-child-1",
                "step": 2,
                "call": { "id": "call-1", "name": "edit_file", "arguments": {} },
                "policy_id": "effect-approval@1"
            }
        }
    });
    let req = extract_leaf_approval_request(&approval_reason).unwrap();
    assert_eq!(req.run_id, "child-1");
    assert_eq!(req.call.name, "edit_file");

    let human_reason = json!({
        "kind": "child_paused",
        "run_id": "wf-human-1",
        "reason": { "kind": "human", "question": "Proceed?" }
    });
    assert!(extract_leaf_approval_request(&human_reason).is_none());

    let uncertain_reason = json!({ "kind": "uncertain_tool" });
    assert!(extract_leaf_approval_request(&uncertain_reason).is_none());
}
