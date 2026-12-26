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
        if modules.next().is_some()
            || module.factory != "tool.rhai.verified"
            || module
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
}
