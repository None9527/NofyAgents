//! Candidate-only direct-result qualification. The held-out oracle remains
//! independent of both the candidate source and its local output verifier.
use crate::{
    EvalError, Result,
    diagnosis::CaseExecutionResult,
    spec::{EvalCaseSpec, bounded_identifier},
};
use nofy_agent_runtime::{
    RunOutcome, RunState,
    events::{EventEnvelope, RunEvent, RunStatus},
    state::DirectResultReceipt,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

pub(crate) fn native_direct_result_contract_identity(
    factory: &str,
    config: &Value,
) -> Result<String> {
    let encoded =
        serde_json::to_string(&(factory, config)).map_err(|e| EvalError::Invalid(e.to_string()))?;
    Ok(format!("verified-native-json-v1:{}", digest(&encoded)))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndependentVerifierBinding {
    pub module: nofy_agent_runtime::registry::ModuleRef,
    /// Digest obtained by the trusted promotion authority from its own
    /// verifier source, not from the candidate's self-attestation.
    pub source_sha256: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectResultRequirement {
    pub tool: String,
    pub contract_identity: String,
    pub eligible_tag: String,
    pub bypass_tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_verifier: Option<IndependentVerifierBinding>,
}
impl DirectResultRequirement {
    pub fn validate(&self) -> Result<()> {
        for field in [
            &self.tool,
            &self.contract_identity,
            &self.eligible_tag,
            &self.bypass_tag,
        ] {
            bounded_identifier(field, "direct result qualification")?;
        }
        if self.eligible_tag == self.bypass_tag {
            return Err(EvalError::Invalid(
                "direct result eligibility and bypass tags must differ".into(),
            ));
        }
        if let Some(binding) = &self.independent_verifier {
            bounded_identifier(&binding.module.id, "independent verifier module")?;
            bounded_identifier(&binding.module.version, "independent verifier revision")?;
            if binding.source_sha256.len() != 64
                || !binding.source_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(EvalError::Invalid(
                    "invalid independent verifier source digest".into(),
                ));
            }
        }
        Ok(())
    }
    pub(crate) fn validate_bundle(
        &self,
        bundle: &nofy_agent_runtime::system::SystemBundle,
        program: &str,
        require_binding: bool,
    ) -> Result<()> {
        let Some(binding) = &self.independent_verifier else {
            return if require_binding {
                Err(EvalError::Invalid(
                    "direct-result promotion requires independently bound verifier source".into(),
                ))
            } else {
                Ok(())
            };
        };
        let wrong = || {
            EvalError::Invalid(
                "candidate release does not bind the independently pinned direct verifier".into(),
            )
        };
        let Some(nofy_agent_runtime::system::ProgramDefinition::Agent { definition }) =
            bundle.document.programs.get(program)
        else {
            return Err(wrong());
        };
        if !definition.tool_packs.contains(&binding.module) {
            return Err(wrong());
        }
        let mut modules = bundle
            .document
            .modules
            .iter()
            .filter(|m| m.reference == binding.module);
        let module = modules.next().ok_or_else(wrong)?;
        if modules.next().is_some() {
            return Err(wrong());
        }
        match module.factory.as_str() {
            "tool.rhai.verified" => {
                if module
                    .config
                    .pointer("/contract/name")
                    .and_then(Value::as_str)
                    != Some(&self.tool)
                    || module
                        .config
                        .get("result_delivery")
                        .and_then(Value::as_str)
                        .unwrap_or("direct")
                        != "direct"
                {
                    return Err(wrong());
                }
                let source = module
                    .config
                    .get("verify_source")
                    .and_then(Value::as_str)
                    .ok_or_else(wrong)?;
                let source_digest = nofy_agent_runtime::system::content_digest(&source)
                    .map_err(|e| EvalError::Invalid(e.to_string()))?;
                let effective = format!(
                    "verified-rhai-json-v1:{}",
                    digest(
                        &serde_json::to_string(&module.config)
                            .map_err(|e| EvalError::Invalid(e.to_string()))?
                    )
                );
                if source_digest != binding.source_sha256 || effective != self.contract_identity {
                    return Err(wrong());
                }
            }
            // Plain unverified Rhai tools can never satisfy independent verifier binding.
            "tool.rhai" => return Err(wrong()),
            native_factory => {
                // Native / process direct-result verifiers must opt into `result_delivery: "direct"`
                // explicitly, bind the tool name, and carry a cryptographically pinned verifier spec.
                let tool_name = module
                    .config
                    .pointer("/contract/name")
                    .or_else(|| module.config.get("tool"))
                    .and_then(Value::as_str);
                if tool_name != Some(&self.tool)
                    || module.config.get("result_delivery").and_then(Value::as_str)
                        != Some("direct")
                {
                    return Err(wrong());
                }
                let source_digest = if let Some(verifier) = module
                    .config
                    .get("verifier")
                    .filter(|value| !value.is_null())
                {
                    nofy_agent_runtime::system::content_digest(verifier)
                        .map_err(|e| EvalError::Invalid(e.to_string()))?
                } else if let Some(source) = module
                    .config
                    .get("verify_source")
                    .and_then(Value::as_str)
                    .filter(|source| !source.is_empty())
                {
                    nofy_agent_runtime::system::content_digest(&source)
                        .map_err(|e| EvalError::Invalid(e.to_string()))?
                } else {
                    return Err(wrong());
                };
                let effective =
                    native_direct_result_contract_identity(native_factory, &module.config)?;
                if source_digest != binding.source_sha256 || effective != self.contract_identity {
                    return Err(wrong());
                }
            }
        }
        Ok(())
    }
    pub(crate) fn validate_gate(
        &self,
        bundle: &nofy_agent_runtime::system::SystemBundle,
        eval: &crate::spec::EvalRunRequest,
        gate: &crate::spec::GatePromoteRequest,
    ) -> Result<()> {
        self.validate_bundle(bundle, &eval.program, true)?;
        if eval.case_host.is_none()
            || gate.guard_before_activation != Some(true)
            || gate.guard_cases.is_empty()
            || gate
                .guard_thresholds
                .as_ref()
                .and_then(|t| t.candidate_direct_result.as_ref())
                != Some(self)
            || gate
                .guard_program
                .as_ref()
                .is_some_and(|p| p != &eval.program)
        {
            return Err(EvalError::Invalid("direct promotion requires the same independent verifier on a pre-activation case Host and separate guards".into()));
        }
        let signature = |case: &EvalCaseSpec| {
            nofy_agent_runtime::system::content_digest(&(
                &case.input,
                &case.parameters,
                &case.workspace,
            ))
            .map_err(|e| EvalError::Invalid(e.to_string()))
        };
        let known = eval
            .cases
            .iter()
            .map(signature)
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        if gate
            .guard_cases
            .iter()
            .any(|c| eval.cases.iter().any(|e| e.id == c.id))
            || gate
                .guard_cases
                .iter()
                .map(signature)
                .collect::<Result<Vec<_>>>()?
                .iter()
                .any(|s| known.contains(s))
        {
            return Err(EvalError::Invalid(
                "direct promotion guards must be independently distinct from evaluation cases"
                    .into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn matches(
        &self,
        case: &EvalCaseSpec,
        row: &CaseExecutionResult,
        release: &str,
    ) -> bool {
        let eligible = case.tags.contains(&self.eligible_tag);
        let bypass = case.tags.contains(&self.bypass_tag);
        // Status/shape-only assertions and a same-candidate verifier cannot
        // stand in for independent held-out business correctness.
        let exact_or_external = case.assertions.json_pointer_equals.contains_key("")
            || case.assertions.output_equals.is_some()
            || (case.verifier.is_some() && row.case_verifier_evidence.is_some());
        if eligible == bypass
            || !exact_or_external
            || !row.passed
            || row.business_passed != Some(true)
            || !row.usage_evidence_complete
            || row
                .case_evidence
                .as_ref()
                .is_none_or(|e| e.release != release || e.run_id() != row.run_id)
            || row.case_evidence_digest.is_none()
        {
            return false;
        }
        if bypass {
            // The existing trusted per-case assertion checks all tool starts.
            return case.assertions.forbid_tool_calls.contains(&self.tool)
                && row.tool_contract_passed == Some(true)
                && row.metrics.tool_errors == 0;
        }
        row.direct_result_evidence.as_ref().is_some_and(|proof| {
            proof.root_run_id == row.run_id
                && Some(proof.root_evidence_digest.as_str()) == row.case_evidence_digest.as_deref()
                && proof.receipt.tool == self.tool
                && proof.receipt.contract_identity == self.contract_identity
                && row.metrics.tool_errors == 0
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectResultEvidence {
    pub root_run_id: String,
    pub root_evidence_digest: String,
    pub receipt: DirectResultReceipt,
    pub tool_start_cursor: u64,
    pub tool_result_cursor: u64,
    pub terminal_cursor: u64,
}

#[derive(Default)]
pub(crate) struct Tracker {
    pending: Option<(String, String, String, u64)>, // id, name, args digest, cursor
    completed: Option<(DirectResultReceipt, u64, u64)>,
    terminal: Option<u64>,
}
impl Tracker {
    pub(crate) fn observe(&mut self, env: &EventEnvelope) {
        if env.scope.run_id != env.scope.root_run_id {
            return;
        }
        match &env.event {
            RunEvent::ModelStarted { .. } => {
                self.pending = None;
                self.completed = None;
                self.terminal = None;
            }
            RunEvent::ToolStarted { call } | RunEvent::ToolResumed { call } => {
                self.completed = None;
                self.terminal = None;
                self.pending = Some((
                    call.id.clone(),
                    call.name.clone(),
                    digest(&call.arguments.to_string()),
                    env.cursor,
                ));
            }
            RunEvent::ToolCompleted {
                call_id,
                result,
                is_error,
            } => {
                self.completed = None;
                self.terminal = None;
                let Some((id, tool, args_digest, start)) = self.pending.take() else {
                    return;
                };
                if *is_error
                    || id != *call_id
                    || start >= env.cursor
                    || result.get("tool_id").and_then(Value::as_str) != Some(&tool)
                {
                    return;
                }
                let Some(value) = result.get("value") else {
                    return;
                };
                let Some(p) = result.get("direct_result_proof").and_then(Value::as_object) else {
                    return;
                };
                let Some(identity) = p.get("contract_identity").and_then(Value::as_str) else {
                    return;
                };
                let Some(operation) = p.get("operation_id").and_then(Value::as_str) else {
                    return;
                };
                let result_sha256 = digest(&value.to_string());
                if p.len() != 4
                    || p.get("arguments_sha256").and_then(Value::as_str) != Some(&args_digest)
                    || p.get("result_sha256").and_then(Value::as_str) != Some(&result_sha256)
                {
                    return;
                }
                self.completed = Some((
                    DirectResultReceipt {
                        call_id: id,
                        tool,
                        operation_id: operation.into(),
                        contract_identity: identity.into(),
                        result_sha256,
                    },
                    start,
                    env.cursor,
                ));
            }
            RunEvent::Terminated { status, reason } => {
                let Some((receipt, _, result_cursor)) = &self.completed else {
                    return;
                };
                if self.terminal.is_some()
                    || *status != RunStatus::Completed
                    || env.cursor <= *result_cursor
                    || reason
                        .as_ref()
                        .and_then(|r| r.get("direct_result"))
                        .and_then(|r| serde_json::from_value::<DirectResultReceipt>(r.clone()).ok())
                        .as_ref()
                        != Some(receipt)
                {
                    self.completed = None;
                    self.terminal = None;
                    return;
                }
                self.terminal = Some(env.cursor);
            }
            _ => {}
        }
    }

    pub(crate) fn finish(
        self,
        root: &str,
        evidence: &str,
        outcome: &RunOutcome,
    ) -> Option<DirectResultEvidence> {
        let RunOutcome::Completed { output, state } = outcome else {
            return None;
        };
        let (receipt, start, result) = self.completed?;
        let terminal = self.terminal?;
        if !matches_final(state, output, &receipt) {
            return None;
        }
        Some(DirectResultEvidence {
            root_run_id: root.into(),
            root_evidence_digest: evidence.into(),
            receipt,
            tool_start_cursor: start,
            tool_result_cursor: result,
            terminal_cursor: terminal,
        })
    }
}
fn matches_final(state: &RunState, output: &str, receipt: &DirectResultReceipt) -> bool {
    state.direct_result.as_ref() == Some(receipt)
        && state.completion_info.stop_reason.as_deref() == Some("direct_tool_result")
        && state.output == output
        && digest(output) == receipt.result_sha256
        && state
            .completion_info
            .structured_output
            .as_ref()
            .is_some_and(|v| digest(&v.to_string()) == receipt.result_sha256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::{RunContext, ToolCall, events::EventScope};
    use serde_json::json;

    fn envelope(cursor: u64, event: RunEvent) -> EventEnvelope {
        EventEnvelope {
            version: 1,
            cursor,
            timestamp_ms: cursor,
            scope: EventScope::new("fixture", &RunContext::new("thread", "root")),
            event,
        }
    }

    #[test]
    fn direct_terminal_proof_requires_exact_ordered_evidence_and_final_state() {
        let args = json!({"x":7});
        let value = json!({"answer":14});
        let output = value.to_string();
        let receipt = DirectResultReceipt {
            call_id: "one".into(),
            tool: "calculate".into(),
            operation_id: "real-op".into(),
            contract_identity: "pinned".into(),
            result_sha256: digest(&output),
        };
        let make = |mutate_args: bool, terminal: bool, late_model: bool| {
            let mut tracker = Tracker::default();
            tracker.observe(&envelope(
                1,
                RunEvent::ToolStarted {
                    call: ToolCall {
                        id: "one".into(),
                        name: "calculate".into(),
                        arguments: if mutate_args {
                            json!({"x":8})
                        } else {
                            args.clone()
                        },
                    },
                },
            ));
            tracker.observe(&envelope(2,RunEvent::ToolCompleted {call_id:"one".into(),result:json!({
                "tool_id":"calculate","value":value,"direct_result_proof":{"contract_identity":"pinned","operation_id":"real-op","arguments_sha256":digest(&args.to_string()),"result_sha256":digest(&output)}
            }),is_error:false}));
            if late_model {
                tracker.observe(&envelope(3, RunEvent::ModelStarted { step: 2 }));
            }
            if terminal {
                tracker.observe(&envelope(
                    4,
                    RunEvent::Terminated {
                        status: RunStatus::Completed,
                        reason: Some(json!({"direct_result":receipt})),
                    },
                ));
            }
            tracker
        };
        let state = RunState {
            direct_result: Some(receipt.clone()),
            output: output.clone(),
            completion_info: nofy_agent_runtime::CompletionInfo {
                stop_reason: Some("direct_tool_result".into()),
                structured_output: Some(value.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let outcome = RunOutcome::Completed {
            output: output.clone(),
            state: state.clone(),
        };
        let p = make(false, true, false)
            .finish("root", "root-digest", &outcome)
            .unwrap();
        assert_eq!(p.receipt, receipt);
        assert_eq!(
            (p.tool_start_cursor, p.tool_result_cursor, p.terminal_cursor),
            (1, 2, 4)
        );
        assert!(
            make(true, true, false)
                .finish("root", "root-digest", &outcome)
                .is_none()
        );
        assert!(
            make(false, false, false)
                .finish("root", "root-digest", &outcome)
                .is_none()
        );
        assert!(
            make(false, true, true)
                .finish("root", "root-digest", &outcome)
                .is_none()
        );
        let wrong = RunOutcome::Completed {
            output: "wrong".into(),
            state,
        };
        assert!(
            make(false, true, false)
                .finish("root", "root-digest", &wrong)
                .is_none()
        );
    }

    fn fixture_bundle(
        module_ref: nofy_agent_runtime::registry::ModuleRef,
        factory: &str,
        config: Value,
        attach_to_agent: bool,
    ) -> nofy_agent_runtime::system::SystemBundle {
        use nofy_agent_runtime::system::{SystemBundle, SystemDocument, SystemLock};
        use std::collections::BTreeMap;

        let tool_packs = if attach_to_agent {
            json!([module_ref])
        } else {
            json!([])
        };
        let document: SystemDocument = serde_json::from_value(json!({
            "schema_version": 1,
            "name": "fixture",
            "modules": [{
                "reference": module_ref,
                "factory": factory,
                "config": config,
                "dependencies": {}
            }],
            "programs": {
                "agent": {
                    "kind": "agent",
                    "definition": {
                        "schema_version": 2,
                        "name": "agent",
                        "model": {"id": "model", "version": "v1"},
                        "prompt": {"id": "prompt", "version": "v1"},
                        "tool_packs": tool_packs
                    }
                }
            }
        }))
        .unwrap();
        SystemBundle {
            schema_version: 1,
            document,
            lock: SystemLock {
                schema_version: 1,
                protocol: "nofy.system/v1".into(),
                modules: vec![],
                programs: BTreeMap::new(),
            },
            digest: String::new(),
        }
    }

    #[test]
    fn validate_bundle_supports_legacy_rhai_and_native_direct_verifiers_fail_closed() {
        use nofy_agent_runtime::registry::ModuleRef;
        use nofy_agent_runtime::system::content_digest;

        let module_ref = ModuleRef {
            id: "calc".into(),
            version: "v1".into(),
        };

        // 1. Legacy `tool.rhai.verified` preserves exact `verified-rhai-json-v1:*` verification.
        let verify_source = "output.answer == args.x * 2";
        let rhai_cfg = json!({
            "contract": { "name": "calculate" },
            "source": "#{answer: args.x * 2}",
            "verify_source": verify_source,
        });
        let rhai_identity = format!(
            "verified-rhai-json-v1:{}",
            digest(&serde_json::to_string(&rhai_cfg).unwrap())
        );
        let rhai_req = DirectResultRequirement {
            tool: "calculate".into(),
            contract_identity: rhai_identity,
            eligible_tag: "eligible".into(),
            bypass_tag: "bypass".into(),
            independent_verifier: Some(IndependentVerifierBinding {
                module: module_ref.clone(),
                source_sha256: content_digest(&verify_source).unwrap(),
            }),
        };
        rhai_req.validate().unwrap();
        let rhai_bundle = fixture_bundle(
            module_ref.clone(),
            "tool.rhai.verified",
            rhai_cfg.clone(),
            true,
        );
        rhai_req
            .validate_bundle(&rhai_bundle, "agent", true)
            .unwrap();

        // Tampered verify_source or observe delivery or unattached module must fail closed.
        let mut tampered_rhai = rhai_cfg.clone();
        tampered_rhai["verify_source"] = json!("true");
        assert!(
            rhai_req
                .validate_bundle(
                    &fixture_bundle(
                        module_ref.clone(),
                        "tool.rhai.verified",
                        tampered_rhai,
                        true
                    ),
                    "agent",
                    true
                )
                .is_err()
        );
        let mut observe_rhai = rhai_cfg.clone();
        observe_rhai["result_delivery"] = json!("observe");
        assert!(
            rhai_req
                .validate_bundle(
                    &fixture_bundle(module_ref.clone(), "tool.rhai.verified", observe_rhai, true),
                    "agent",
                    true
                )
                .is_err()
        );
        assert!(
            rhai_req
                .validate_bundle(
                    &fixture_bundle(module_ref.clone(), "tool.rhai.verified", rhai_cfg, false),
                    "agent",
                    true
                )
                .is_err()
        );

        // 2. Native direct-result verifier binds factory + config + canonical verifier digest.
        let native_verifier = json!({
            "kind": "process_verifier_v1",
            "program": "verify-calc",
            "args": ["--strict"]
        });
        let native_cfg = json!({
            "contract": { "name": "calculate" },
            "result_delivery": "direct",
            "verifier": native_verifier,
        });
        let native_identity =
            native_direct_result_contract_identity("tool.native.verified", &native_cfg).unwrap();
        let native_req = DirectResultRequirement {
            tool: "calculate".into(),
            contract_identity: native_identity,
            eligible_tag: "eligible".into(),
            bypass_tag: "bypass".into(),
            independent_verifier: Some(IndependentVerifierBinding {
                module: module_ref.clone(),
                source_sha256: content_digest(&native_verifier).unwrap(),
            }),
        };
        native_req.validate().unwrap();
        let native_bundle = fixture_bundle(
            module_ref.clone(),
            "tool.native.verified",
            native_cfg.clone(),
            true,
        );
        native_req
            .validate_bundle(&native_bundle, "agent", true)
            .unwrap();

        // Cross-factory replay must fail closed because factory is bound in contract_identity.
        assert!(
            native_req
                .validate_bundle(
                    &fixture_bundle(
                        module_ref.clone(),
                        "tool.other.verified",
                        native_cfg.clone(),
                        true
                    ),
                    "agent",
                    true
                )
                .is_err()
        );
        // Plain unverified `tool.rhai` must always be rejected even with matching config fields.
        let unverified_rhai_identity =
            native_direct_result_contract_identity("tool.rhai", &native_cfg).unwrap();
        let unverified_req = DirectResultRequirement {
            contract_identity: unverified_rhai_identity,
            ..native_req.clone()
        };
        assert!(
            unverified_req
                .validate_bundle(
                    &fixture_bundle(module_ref.clone(), "tool.rhai", native_cfg.clone(), true),
                    "agent",
                    true
                )
                .is_err()
        );
        // Omitting explicit `result_delivery: "direct"` on native verifier must fail closed.
        let mut missing_delivery = native_cfg.clone();
        missing_delivery
            .as_object_mut()
            .unwrap()
            .remove("result_delivery");
        let missing_delivery_req = DirectResultRequirement {
            contract_identity: native_direct_result_contract_identity(
                "tool.native.verified",
                &missing_delivery,
            )
            .unwrap(),
            ..native_req.clone()
        };
        assert!(
            missing_delivery_req
                .validate_bundle(
                    &fixture_bundle(
                        module_ref.clone(),
                        "tool.native.verified",
                        missing_delivery,
                        true
                    ),
                    "agent",
                    true
                )
                .is_err()
        );
        // Tampering verifier spec must fail closed.
        let mut tampered_native = native_cfg;
        tampered_native["verifier"]["args"] = json!(["--relaxed"]);
        assert!(
            native_req
                .validate_bundle(
                    &fixture_bundle(module_ref, "tool.native.verified", tampered_native, true),
                    "agent",
                    true
                )
                .is_err()
        );
    }
}
