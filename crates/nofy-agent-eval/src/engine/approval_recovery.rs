//! A pending approval is different from uncertain external execution. Durable
//! workflow controllers have advisory in-flight slots too; recognize only the
//! exact frozen root and directly attached Agent wrapper on the paused approval
//! path. Never reinterpret an arbitrary tool's advisory slot as approved work.
use nofy_agent_runtime::{
    history::{ChildRunRecord, ExecutionRecord},
    program::ProgramSnapshot,
    runtime_contract::{ApprovalRequest, ChildRecoveryPage, RootRecoveryTarget},
    workflow::spec::NodeKind,
};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApprovalRecovery {
    Ordinary,
    DirectWorkflow,
}

fn empty_page(value: &Value) -> bool {
    value.get("schema_version").and_then(Value::as_u64) == Some(1)
        && value.get("next").is_some_and(Value::is_null)
        && value
            .get("targets")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
}

pub(super) fn recognize(
    recovery: &Value,
    execution: &ExecutionRecord,
    children: &[ChildRunRecord],
    leaf: &ApprovalRequest,
    reason: &Value,
) -> Option<ApprovalRecovery> {
    // The canonical recovery projection uses typed *pages* for descendants
    // and hooks, not arrays. Unknown, truncated or nonempty reconciliation
    // evidence must not be treated as absence of evidence.
    if recovery.get("format")?.as_str()? != "nofy.run-recovery/v1"
        || recovery.get("run_id")?.as_str()? != execution.run_id
        || !recovery.get("model_retry")?.is_null()
        || !recovery.get("human_gates")?.as_array()?.is_empty()
    {
        return None;
    }
    let rec = recovery.get("reconciliation")?;
    if !rec.get("models")?.as_array()?.is_empty() || !empty_page(rec.get("hooks")?) {
        return None;
    }
    let root: Option<RootRecoveryTarget> =
        serde_json::from_value(rec.get("root_tool")?.clone()).ok()?;
    let page: ChildRecoveryPage = serde_json::from_value(rec.get("children")?.clone()).ok()?;
    if page.schema_version != 1 || page.next.is_some() {
        return None;
    }
    if root.is_none() && page.targets.is_empty() {
        return Some(ApprovalRecovery::Ordinary);
    }

    // Supported exception: a directly attached Agent node in a frozen root
    // workflow. A root workflow controller and its Agent-node tool wrapper
    // both retain the pending call while the leaf waits for approval. None of
    // these wrappers is the leaf external effect; approval is accepted only
    // for the single exact leaf request, not for either wrapper.
    let root = root?;
    let [target] = page.targets.as_slice() else {
        return None;
    };
    let ProgramSnapshot::Workflow { snapshot, input } = &execution.snapshot.program else {
        return None;
    };
    if root.run_id != execution.run_id
        || root.thread_id != execution.thread_id
        || root.call.id != "workflow-root"
        || root.call.name != "workflow_execute"
        || root.call.arguments != json!({"input":input})
        || target.root_run_id != execution.run_id
        || target.kind != "tool_program"
        || target.call.name != "workflow_agent"
        || target.call.arguments.as_object()?.len() != 1
        || !target.call.arguments.get("prompt")?.is_string()
    {
        return None;
    }
    let wrapper = children.iter().find(|row| row.run_id == target.run_id)?;
    if wrapper.root_run_id != execution.run_id
        || wrapper.parent_run_id != execution.run_id
        || wrapper.thread_id != target.thread_id
        || wrapper.kind.as_deref() != Some("tool_program")
        || wrapper.status != "paused"
    {
        return None;
    }
    let node_id = wrapper.node_id.as_deref()?;
    let attempt_text = target.call.id.strip_prefix(&format!("node:{node_id}:"))?;
    let attempt = attempt_text.parse::<u32>().ok()?;
    if attempt.to_string() != attempt_text {
        return None;
    }
    let entry = snapshot
        .document
        .workflows
        .iter()
        .find(|w| w.reference == snapshot.document.entry)?;
    let node = entry.nodes.iter().find(|n| n.id == node_id)?;
    let NodeKind::Agent { agent } = &node.action else {
        return None;
    };
    if attempt > node.on_error.retries {
        return None;
    }
    let definition = snapshot
        .document
        .agents
        .iter()
        .find(|a| a.reference == *agent)?;
    // The workflow records both an executable invocation and a logical,
    // durable control marker. Bind them to the exact waiting Agent node and
    // the frozen entry workflow, not just the reserved tool name.
    let marker_id = format!(
        "workflow-control:{}",
        target.run_id.strip_prefix("workflow-node:")?
    );
    let marker = children.iter().find(|row| row.run_id == marker_id)?;
    if marker.root_run_id != execution.run_id
        || marker.parent_run_id != execution.run_id
        || marker.kind.as_deref() != Some("workflow_agent")
        || marker.status != "waiting"
        || marker.workflow_ref.as_ref() != Some(&snapshot.document.entry)
        || marker.node_id.as_deref() != Some(node_id)
    {
        return None;
    }

    if reason.get("kind")?.as_str()? != "child_paused"
        || reason.get("reason")?.get("kind")?.as_str()? != "approval"
    {
        return None;
    }
    let leaf_id = reason.get("run_id")?.as_str()?;
    let child = children.iter().find(|row| row.run_id == leaf_id)?;
    if child.root_run_id != execution.run_id
        || child.parent_run_id != wrapper.run_id
        || child.kind.as_deref() != Some("agent")
        || child.status != "paused"
        || child.agent_name != definition.definition.name
        || child.node_id.as_deref() != Some(target.call.id.as_str())
        || child.thread_id != leaf.thread_id
        || reason.get("thread_id")?.as_str()? != child.thread_id
        || (leaf.run_id != execution.run_id && leaf.run_id != child.run_id)
        || leaf.call.name == "workflow_agent"
        || leaf.call.name == "workflow_execute"
    {
        return None;
    }
    Some(ApprovalRecovery::DirectWorkflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        Value,
        ExecutionRecord,
        Vec<ChildRunRecord>,
        ApprovalRequest,
        Value,
    ) {
        let r = |id: &str| json!({"id":id,"version":"1"});
        let execution:ExecutionRecord=serde_json::from_value(json!({
            "run_id":"root","thread_id":"root-thread","composition":"fixture","status":"paused",
            "snapshot":{"version":2,"program":{"kind":"workflow","input":"task","snapshot":{
                "version":1,"modules":[],"required_policies":[],"required_governance":[],"program_identities":{},
                "document":{"host":{"name":"host"},"entry":r("flow"),"agents":[{"reference":r("coder"),
                    "definition":{"name":"coder","model":r("model"),"prompt":r("prompt")}}],
                    "workflows":[{"reference":r("flow"),"input_schema":{"type":"string"},"output_schema":true,
                        "nodes":[{"id":"repair","action":{"kind":"agent","agent":r("coder")}}],
                        "output":{"from":"node","node":"repair"}}]}}}}
        })).unwrap();
        let children:Vec<ChildRunRecord>=serde_json::from_value(json!([
            {"root_run_id":"root","parent_run_id":"root","run_id":"workflow-node:proof","thread_id":"workflow-node:proof",
                "agent_name":"workflow-node","composition":"wrapper","status":"paused","kind":"tool_program","node_id":"repair"},
            {"root_run_id":"root","parent_run_id":"root","run_id":"workflow-control:proof","thread_id":"workflow-control:proof",
                "agent_name":"workflow.node:repair","composition":"control","status":"waiting","kind":"workflow_agent",
                "workflow_ref":r("flow"),"node_id":"repair"},
            {"root_run_id":"root","parent_run_id":"workflow-node:proof","run_id":"leaf","thread_id":"leaf-thread",
                "agent_name":"coder","composition":"leaf","status":"paused","kind":"agent","node_id":"node:repair:0"}
        ])).unwrap();
        let leaf: ApprovalRequest =
            serde_json::from_value(json!({"run_id":"root","thread_id":"leaf-thread","step":2,
            "call":{"id":"edit","name":"edit_file","arguments":{"path":"repair.py"}}}))
            .unwrap();
        let reason = json!({"kind":"child_paused","run_id":"leaf","thread_id":"leaf-thread","reason":{"kind":"approval","request":leaf}});
        let view = json!({"format":"nofy.run-recovery/v1","run_id":"root","approvals":[],"human_gates":[],"model_retry":null,
        "reconciliation":{"models":[],"hooks":{"schema_version":1,"targets":[],"next":null},
            "root_tool":{"run_id":"root","thread_id":"root-thread","checkpoint_revision":2,"model_sequence":0,
                "call":{"id":"workflow-root","name":"workflow_execute","arguments":{"input":"task"}}},
            "children":{"schema_version":1,"next":null,"targets":[{
                "root_run_id":"root","run_id":"workflow-node:proof","thread_id":"workflow-node:proof",
                "kind":"tool_program","checkpoint_revision":2,"model_sequence":0,
                "call":{"id":"node:repair:0","name":"workflow_agent","arguments":{"prompt":"task and plan"}}
            }]}}});
        (view, execution, children, leaf, reason)
    }

    #[test]
    fn exact_direct_workflow_wrapper_is_not_an_uncertain_external_effect() {
        let (view, record, children, leaf, reason) = fixture();
        assert_eq!(
            recognize(&view, &record, &children, &leaf, &reason),
            Some(ApprovalRecovery::DirectWorkflow)
        );
        let mut mismatch = children.clone();
        mismatch[1].kind = Some("workflow_tool".into());
        assert_eq!(
            recognize(&view, &record, &mismatch, &leaf, &reason),
            None,
            "lookalike Tool node cannot be authorized"
        );
        mismatch = children.clone();
        mismatch[2].parent_run_id = "different".into();
        assert_eq!(
            recognize(&view, &record, &mismatch, &leaf, &reason),
            None,
            "unrelated leaf"
        );
        let mut bad = view.clone();
        bad["reconciliation"]["root_tool"]["call"]["arguments"]["input"] = json!("different");
        assert_eq!(
            recognize(&bad, &record, &children, &leaf, &reason),
            None,
            "root call must match exact frozen input"
        );
        let mut fake_snapshot = serde_json::to_value(&record).unwrap();
        fake_snapshot["snapshot"]["program"]["snapshot"]["document"]["workflows"][0]["nodes"][0]
            ["action"] = json!({"kind":"tool","runtime":{"id":"arbitrary","version":"1"},"tool":"workflow_agent"});
        let fake: ExecutionRecord = serde_json::from_value(fake_snapshot).unwrap();
        assert_eq!(
            recognize(&view, &fake, &children, &leaf, &reason),
            None,
            "reserved spelling alone is not authority"
        );
        let mut forged = leaf.clone();
        forged.call.arguments["path"] = json!("different.py");
        assert!(!super::super::approval_requests_match(&leaf, &forged));
    }

    #[test]
    fn reconciliation_pages_are_typed_and_fail_closed() {
        let (view, record, children, leaf, reason) = fixture();
        let mut ordinary = view.clone();
        ordinary["reconciliation"]["root_tool"] = Value::Null;
        ordinary["reconciliation"]["children"]["targets"] = json!([]);
        assert_eq!(
            recognize(&ordinary, &record, &children, &leaf, &reason),
            Some(ApprovalRecovery::Ordinary)
        );
        for (pointer, value) in [
            ("/reconciliation/children/next", json!("more")),
            ("/reconciliation/hooks/targets", json!([{"unknown":true}])),
            ("/reconciliation/hooks/next", json!("more")),
            ("/reconciliation/models", json!([{"unknown":true}])),
            ("/model_retry", json!({"ticket":"retry"})),
            ("/human_gates", json!([{"unknown":true}])),
            ("/reconciliation/children", json!([])),
        ] {
            let mut bad = ordinary.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert_eq!(
                recognize(&bad, &record, &children, &leaf, &reason),
                None,
                "{pointer}"
            );
        }
        let mut other = view.clone();
        let target = other["reconciliation"]["children"]["targets"][0].clone();
        other["reconciliation"]["children"]["targets"]
            .as_array_mut()
            .unwrap()
            .push(target);
        assert_eq!(
            recognize(&other, &record, &children, &leaf, &reason),
            None,
            "extra reconciliation target"
        );
    }
}
