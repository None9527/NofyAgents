//! Project the existing operation schema down to the exact granted SDK mode.
//! The public CLI/HTTP DTO remains unchanged; runtime and model share this view.
use nofy_protocol::OperationSpec;
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) fn is_scoped(op: &str) -> bool {
    matches!(
        op,
        "release.check"
            | "release.deploy"
            | "release.inspect"
            | "eval.run"
            | "eval.inspect"
            | "gate.promote"
            | "gate.status"
            | "gate.abort"
    )
}
pub(super) fn description(spec: &OperationSpec) -> &'static str {
    match spec.operation {
        "release.check" => {
            "Check authorized project_id only; compact release digest/module references by default; include_bundle=true for full locked bundle."
        }
        "release.deploy" => {
            "Publish only. Required: mode=publish, source.project_id, expected_release from release.check. Activation requires gate."
        }
        "release.inspect" => {
            "Export deployment of a previously Gate-accepted release in this campaign only."
        }
        "eval.run" => {
            "Trusted profile round: decimal eval_id, system, program, candidate_release, cases: []. Host fixes all evaluation settings. Returns durable eval_id and baseline_generation."
        }
        "eval.inspect" => {
            "Read compact trusted evaluation diagnosis from returned durable eval_id."
        }
        "gate.promote" => {
            "Promote previously passed eval_id with matching system, candidate_release and exact baseline_generation as expected_revision. No idempotency_key or inline eval; eval_id is the stable gate identity."
        }
        "gate.status" => {
            "Read trusted gate state and receipts by returned gate_id, without withheld cases."
        }
        "gate.abort" => "Abort a gate within this authorized campaign by its gate_id.",
        _ => spec.summary,
    }
}
pub(super) fn description_for_view(spec: &OperationSpec, compact: bool) -> &'static str {
    if compact {
        match spec.operation {
            "release.check" => {
                return "Check the authorized project. Digest and module refs suffice for publication; include_bundle=true retains the exact full structured receipt while model context stays compact.";
            }
            "release.deploy" => {
                return "Publish only: mode=publish, source.project_id, expected_release. A full requested bundle stays in the structured receipt, with a compact model view. Activation requires an independent gate.";
            }
            _ => {}
        }
    }
    description(spec)
}

pub(super) fn input_schema(spec: &OperationSpec) -> Value {
    let mut schema = spec.input_schema();
    let (allowed, required): (&[&str], &[&str]) = match spec.operation {
        "release.check" => (&["mode", "source", "system", "include_bundle"], &["source"]),
        "release.deploy" => (
            &[
                "mode",
                "source",
                "system",
                "expected_release",
                "include_bundle",
            ],
            &["mode", "source", "expected_release"],
        ),
        "release.inspect" => (&["release", "view"], &["release", "view"]),
        "eval.run" => (
            &[
                "eval_id",
                "system",
                "program",
                "candidate_release",
                "baseline_release",
                "cases",
            ],
            &["eval_id", "system", "program", "candidate_release", "cases"],
        ),
        "eval.inspect" => (&["eval_id", "wait_ms"], &["eval_id"]),
        "gate.promote" => (
            &[
                "system",
                "candidate_release",
                "baseline_release",
                "expected_revision",
                "eval_id",
            ],
            &[
                "system",
                "candidate_release",
                "expected_revision",
                "eval_id",
            ],
        ),
        "gate.status" => (&["gate_id", "wait_ms"], &["gate_id"]),
        "gate.abort" => (&["gate_id", "reason"], &["gate_id"]),
        _ => return schema,
    };
    let allow: BTreeSet<_> = allowed.iter().copied().collect();
    if let Some(root) = schema.as_object_mut() {
        if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
            properties.retain(|k, _| allow.contains(k.as_str()));
            if matches!(spec.operation, "release.check" | "release.deploy") {
                properties.insert("source".into(),json!({"type":"object","additionalProperties":false,"required":["project_id"],"properties":{"project_id":{"type":"string","minLength":1}}}));
            }
            if spec.operation == "release.deploy" {
                properties.insert("mode".into(), json!({"const":"publish"}));
            }
            if spec.operation == "release.inspect" {
                properties.insert("view".into(), json!({"const":"deployment"}));
            }
            if spec.operation == "eval.run" {
                properties.insert("cases".into(),json!({"type":"array","maxItems":0,"description":"Always empty. The Host supplies the independent profile cases."}));
                properties.insert("eval_id".into(),json!({"type":"string","pattern":"^[1-9][0-9]*$","description":"Decimal round number in the authorized profile, not a new arbitrary ID."}));
            }
        }
        root.insert("required".into(), json!(required));
        root.insert("additionalProperties".into(), json!(false));
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_protocol::lookup_operation;

    #[test]
    fn scoped_schema_exposes_only_campaign_authority() {
        let gate = input_schema(lookup_operation("gate.promote").unwrap());
        for forbidden in [
            "idempotency_key",
            "eval",
            "protocol",
            "guard_before_activation",
        ] {
            assert!(gate["properties"].get(forbidden).is_none());
        }
        for required in ["eval_id", "expected_revision", "candidate_release"] {
            assert!(
                gate["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(required))
            );
        }
        assert_eq!(gate["additionalProperties"], false);
        let eval = input_schema(lookup_operation("eval.run").unwrap());
        assert_eq!(eval["properties"]["cases"]["maxItems"], 0);
        assert!(eval["properties"].get("thresholds").is_none());
        let deploy = input_schema(lookup_operation("release.deploy").unwrap());
        assert_eq!(deploy["properties"]["mode"]["const"], "publish");
        assert_eq!(
            deploy["properties"]["source"]["additionalProperties"],
            false
        );
        assert!(
            deploy["properties"]["source"]["properties"]
                .get("bundle")
                .is_none()
        );
        let export = input_schema(lookup_operation("release.inspect").unwrap());
        assert_eq!(export["properties"]["view"]["const"], "deployment");
    }
}
