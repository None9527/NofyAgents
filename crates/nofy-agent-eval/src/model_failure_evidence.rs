//! Bounded, redacted structured failure projection from committed leaf/root
//! termination events. Arbitrary provider strings and payloads are not copied.
use nofy_agent_runtime::events::{EventEnvelope, RunEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_RECEIPTS: usize = 32;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmedFailedResponseUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub physical_requests: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscardedResponseUsage {
    pub request: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartialFailedResponseUsage {
    pub dispatched_requests: u64,
    /// Requests not represented by this narrow discard receipt. Their
    /// billed/confirmed usage is not inferred to be zero.
    pub unclassified_requests: u64,
    pub discarded_responses: Vec<DiscardedResponseUsage>,
}
impl PartialFailedResponseUsage {
    fn valid(&self) -> bool {
        let count = self.discarded_responses.len() as u64;
        (1..=8).contains(&self.dispatched_requests)
            && count > 0
            && count <= self.dispatched_requests
            && self.unclassified_requests == self.dispatched_requests - count
            && self.discarded_responses.iter().all(|r| {
                (1..=self.dispatched_requests).contains(&r.request)
                    && r.input_tokens
                        .checked_add(r.output_tokens)
                        .is_some_and(|total| total > 0)
            })
            && self
                .discarded_responses
                .iter()
                .zip(self.discarded_responses.iter().skip(1))
                .all(|(a, b)| a.request < b.request)
            && self
                .discarded_responses
                .iter()
                .try_fold(0u64, |total, r| {
                    total
                        .checked_add(r.input_tokens)?
                        .checked_add(r.output_tokens)
                })
                .is_some()
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFailureReceipt {
    pub run_id: String,
    pub cursor: u64,
    pub category: String,
    pub code: Option<String>,
    pub status: Option<u16>,
    pub retryable: bool,
    /// Provider-reported counts on completed rejected response(s), not a
    /// claim about the final budget settlement or a successful model result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_response_usage: Option<ConfirmedFailedResponseUsage>,
    /// Driver-owned partial observation; not a successful ModelUsage or bill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_response_usage: Option<PartialFailedResponseUsage>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFailureEvidence {
    pub root_evidence_digest: String,
    pub receipts: Vec<ModelFailureReceipt>,
    pub omitted: usize,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RuntimeConfirmedFailure {
    version: u8,
    operation_id: String,
    attempt: u64,
    generation: u64,
    input_tokens: u64,
    output_tokens: u64,
    physical_requests: u64,
}

#[derive(Debug)]
struct FailedUsageObservation {
    operation_id: String,
    attempt: u64,
    generation: u64,
    input_tokens: u64,
    output_tokens: u64,
}

#[derive(Default)]
pub(crate) struct Tracker {
    receipts: Vec<ModelFailureReceipt>,
    omitted: usize,
    // Bounded, most recent runtime-owned usage for each live run. A missing
    // match is unknown, never a reason to synthesize a settlement.
    failed_usage: BTreeMap<String, FailedUsageObservation>,
    // Parent terminal projections can retain a child proof: they are not
    // another physical request. Keep a bounded exact lineage index.
    verified_failure: BTreeMap<String, RuntimeConfirmedFailure>,
}

fn matched_runtime_usage(
    raw: &Value,
    observation: Option<FailedUsageObservation>,
) -> Option<ConfirmedFailedResponseUsage> {
    let observation = observation?;
    let value = raw
        .get("details")?
        .get(nofy_agent_runtime::model::CONFIRMED_FAILED_USAGE_KEY)?;
    let proof: RuntimeConfirmedFailure = serde_json::from_value(value.clone()).ok()?;
    (proof.version == 1
        && proof.operation_id == observation.operation_id
        && proof.attempt.checked_add(1) == Some(observation.attempt)
        && proof.generation == observation.generation
        && proof.input_tokens == observation.input_tokens
        && proof.output_tokens == observation.output_tokens
        && proof
            .input_tokens
            .checked_add(proof.output_tokens)
            .is_some_and(|n| n > 0)
        && proof.physical_requests > 0
        && raw
            .pointer("/details/_model_runtime_partial_usage")
            .is_none())
    .then_some(ConfirmedFailedResponseUsage {
        input_tokens: proof.input_tokens,
        output_tokens: proof.output_tokens,
        physical_requests: proof.physical_requests,
    })
}
fn category(raw: &str) -> &'static str {
    match raw {
        "protocol" => "protocol",
        "model_protocol" => "model_protocol",
        "authentication" => "authentication",
        "rate_limit" => "rate_limit",
        "http" => "http",
        "transport" => "transport",
        "timeout" => "timeout",
        "model_evaluator" => "model_evaluator",
        "budget" => "budget",
        _ => "other",
    }
}
fn code(raw: &str) -> &'static str {
    match raw {
        "completion_length" => "completion_length",
        "completion_terminal" => "completion_terminal",
        "refusal_tool_conflict" => "refusal_tool_conflict",
        "invalid_tool_call_identity" => "invalid_tool_call_identity",
        "invalid_tool_call_parse_metadata" => "invalid_tool_call_parse_metadata",
        "tool_arguments" => "tool_arguments",
        "structured_output_invalid" => "structured_output_invalid",
        "usage_unavailable" => "usage_unavailable",
        "usage_invalid" => "usage_invalid",
        "empty_response" => "empty_response",
        "truncated_stream" => "truncated_stream",
        "invalid_settings" => "invalid_settings",
        "strict_tool_schema" => "strict_tool_schema",
        "transport" => "transport",
        "response_transport" => "response_transport",
        "error_response_transport" => "error_response_transport",
        "idle_deadline" => "idle_deadline",
        "deadline" => "deadline",
        "timeout" => "timeout",
        "request_count" => "request_count",
        _ => "other",
    }
}
impl Tracker {
    pub(crate) fn observe(&mut self, event: &EventEnvelope) {
        if let RunEvent::ModelUsage {
            input_tokens,
            output_tokens,
            info,
        } = &event.event
            && event.scope.agent == "runtime.model"
            && info.provider.get("purpose").and_then(Value::as_str) == Some("failed_model_response")
        {
            let observation = (|| {
                let gov = info.provider.get("governance")?;
                let operation_id = gov.get("operation_id")?.as_str()?;
                let parts: Vec<Value> = serde_json::from_str(operation_id).ok()?;
                if parts.len() != 4
                    || parts.first()?.as_str() != Some("model")
                    || parts.get(1)?.as_str() != Some(event.scope.thread_id.as_str())
                    || parts.get(2)?.as_str() != Some(event.scope.run_id.as_str())
                    || parts.get(3)?.as_u64().is_none_or(|n| n == 0)
                    || info
                        .provider
                        .pointer("/_nofy_physical_usage/unknown_requests")
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n > 0)
                {
                    return None;
                }
                Some(FailedUsageObservation {
                    operation_id: operation_id.to_owned(),
                    attempt: gov.get("attempts")?.as_u64().filter(|n| *n > 0)?,
                    generation: gov.get("user_retry_generation")?.as_u64()?,
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                })
            })();
            if let Some(observation) = observation
                && (self.failed_usage.len() < MAX_RECEIPTS
                    || self.failed_usage.contains_key(&event.scope.run_id))
            {
                self.failed_usage
                    .insert(event.scope.run_id.clone(), observation);
            }
            return;
        }
        let RunEvent::Terminated { reason, .. } = &event.event else {
            return;
        };
        let observation = self.failed_usage.remove(&event.scope.run_id);
        let Some(raw) = reason
            .as_ref()
            .and_then(|reason| reason.get("model_failure"))
        else {
            return;
        };
        let Some(category_raw) = raw.get("category").and_then(serde_json::Value::as_str) else {
            return;
        };
        let Some(retryable) = raw.get("retryable").and_then(serde_json::Value::as_bool) else {
            return;
        };
        let proof = raw
            .get("details")
            .and_then(|d| d.get(nofy_agent_runtime::model::CONFIRMED_FAILED_USAGE_KEY))
            .and_then(|v| serde_json::from_value::<RuntimeConfirmedFailure>(v.clone()).ok());
        let matched = matched_runtime_usage(raw, observation);
        if let Some(proof) = &proof {
            // A wrapper may copy the exact failure of its child. Only an
            // already-verified original proof and explicit runtime lineage
            // qualify as the same observed failure; an unmatched projection
            // remains a separate unknown observation.
            let propagated = raw
                .pointer("/details/_nofy_child_scope/run_id")
                .and_then(Value::as_str)
                .filter(|child| *child != event.scope.run_id)
                .and_then(|child| self.verified_failure.get(child))
                == Some(proof);
            if propagated || matched.is_some() {
                if self.verified_failure.len() < MAX_RECEIPTS
                    || self.verified_failure.contains_key(&event.scope.run_id)
                {
                    self.verified_failure
                        .insert(event.scope.run_id.clone(), proof.clone());
                }
                if propagated && matched.is_none() {
                    return;
                }
            }
        }
        if self.receipts.len() >= MAX_RECEIPTS {
            self.omitted = self.omitted.saturating_add(1);
            return;
        }
        self.receipts.push(ModelFailureReceipt {
            run_id: event.scope.run_id.clone(),
            cursor: event.cursor,
            category: category(category_raw).into(),
            code: raw
                .get("code")
                .and_then(serde_json::Value::as_str)
                .map(|v| code(v).into()),
            status: raw
                .get("status")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .filter(|v| (100..=599).contains(v)),
            retryable,
            confirmed_response_usage: if raw
                .get("details")
                .and_then(|d| d.get(nofy_agent_runtime::model::CONFIRMED_FAILED_USAGE_KEY))
                .is_some()
            {
                matched
            } else if category_raw == "protocol"
                && raw.get("code").and_then(serde_json::Value::as_str) == Some("completion_length")
            {
                raw.get("details")
                    .and_then(|d| d.get("_model_runtime_failure_usage"))
                    .and_then(|u| {
                        serde_json::from_value::<ConfirmedFailedResponseUsage>(u.clone()).ok()
                    })
                    .filter(|u| {
                        (1..=8).contains(&u.physical_requests)
                            && u.input_tokens.checked_add(u.output_tokens).is_some()
                    })
            } else {
                None
            },
            partial_response_usage: if raw
                .get("details")
                .and_then(|d| d.get("_model_runtime_failure_usage"))
                .is_none()
                && raw
                    .get("details")
                    .and_then(|d| d.get(nofy_agent_runtime::model::CONFIRMED_FAILED_USAGE_KEY))
                    .is_none()
            {
                raw.get("details")
                    .and_then(|d| d.get("_model_runtime_partial_usage"))
                    .and_then(|u| {
                        serde_json::from_value::<PartialFailedResponseUsage>(u.clone()).ok()
                    })
                    .filter(PartialFailedResponseUsage::valid)
            } else {
                None
            },
        });
    }
    pub(crate) fn finish(self, root_digest: &str) -> ModelFailureEvidence {
        ModelFailureEvidence {
            root_evidence_digest: root_digest.into(),
            receipts: self.receipts,
            omitted: self.omitted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::events::{EventScope, RunStatus};
    use serde_json::json;
    #[test]
    fn partial_receipts_reject_duplicates_invalid_counts_and_overflow() {
        let value = json!({"dispatched_requests":2,"unclassified_requests":1,
            "discarded_responses":[{"request":1,"input_tokens":10,"output_tokens":5}]});
        let check = |v: serde_json::Value| {
            serde_json::from_value::<PartialFailedResponseUsage>(v).is_ok_and(|r| r.valid())
        };
        assert!(check(value.clone()));
        for (key, invalid) in [
            ("dispatched_requests", json!(0)),
            ("unclassified_requests", json!(2)),
            (
                "discarded_responses",
                json!([{"request":1,"input_tokens":10,"output_tokens":5},{"request":1,"input_tokens":3,"output_tokens":5}]),
            ),
            (
                "discarded_responses",
                json!([{"request":3,"input_tokens":10,"output_tokens":5}]),
            ),
            (
                "discarded_responses",
                json!([{"request":1,"input_tokens":u64::MAX,"output_tokens":5}]),
            ),
        ] {
            let mut invalid_value = value.clone();
            invalid_value[key] = invalid;
            assert!(!check(invalid_value), "{key}");
        }
    }

    #[test]
    fn generic_failure_usage_requires_exact_runtime_event_binding() {
        let operation = json!(["model", "leaf", "leaf", 1]).to_string();
        let scope = EventScope {
            root_run_id: "root".into(),
            run_id: "leaf".into(),
            thread_id: "leaf".into(),
            parent_run_id: Some("root".into()),
            node_id: None,
            agent: "runtime.model".into(),
        };
        let usage = EventEnvelope {
            version: 1,
            cursor: 10,
            timestamp_ms: 0,
            scope: scope.clone(),
            event: RunEvent::ModelUsage {
                input_tokens: 10,
                output_tokens: 5,
                info: nofy_agent_runtime::CompletionInfo {
                    provider: json!({"purpose":"failed_model_response","governance":{
                        "operation_id":operation, "attempts":1,"user_retry_generation":0
                    }}),
                    ..Default::default()
                },
            },
        };
        let proof = json!({"version":1,"operation_id":operation,"attempt":0,"generation":0,
            "input_tokens":10,"output_tokens":5,"physical_requests":1});
        let terminal = |proof: Value, agent: &str| EventEnvelope {
            version: 1,
            cursor: 11,
            timestamp_ms: 0,
            scope: EventScope {
                agent: agent.into(),
                ..scope.clone()
            },
            event: RunEvent::Terminated {
                status: RunStatus::Failed,
                reason: Some(json!({
                    "model_failure":{"category":"protocol","code":"empty_response","retryable":false,
                        "details":{(nofy_agent_runtime::model::CONFIRMED_FAILED_USAGE_KEY): proof}}
                })),
            },
        };
        let observe = |usage: Option<EventEnvelope>, proof: Value| {
            let mut tracker = Tracker::default();
            if let Some(usage) = usage {
                tracker.observe(&usage);
            }
            tracker.observe(&terminal(proof, "leaf"));
            tracker
                .finish("digest")
                .receipts
                .remove(0)
                .confirmed_response_usage
        };
        assert_eq!(
            observe(Some(usage.clone()), proof.clone()),
            Some(ConfirmedFailedResponseUsage {
                input_tokens: 10,
                output_tokens: 5,
                physical_requests: 1
            })
        );
        assert_eq!(observe(None, proof.clone()), None);
        for (key, value) in [
            ("attempt", json!(1)),
            ("generation", json!(2)),
            ("input_tokens", json!(11)),
            ("operation_id", json!("foreign")),
            ("physical_requests", json!(0)),
        ] {
            let mut invalid = proof.clone();
            invalid[key] = value;
            assert_eq!(observe(Some(usage.clone()), invalid), None);
        }
        let mut tracker = Tracker::default();
        tracker.observe(&usage);
        let child = terminal(proof.clone(), "leaf");
        tracker.observe(&child);
        let mut parent = child;
        parent.cursor += 1;
        parent.scope.run_id = "root".into();
        parent.scope.thread_id = "root".into();
        parent.scope.parent_run_id = None;
        if let RunEvent::Terminated {
            reason: Some(reason),
            ..
        } = &mut parent.event
        {
            reason["model_failure"]["details"]["_nofy_child_scope"] =
                json!({"run_id":"leaf","thread_id":"leaf"});
        }
        tracker.observe(&parent);
        let retained = tracker.finish("digest");
        assert_eq!(
            retained.receipts.len(),
            1,
            "same child physical proof is not a second request"
        );
        assert_eq!(retained.receipts[0].run_id, "leaf");

        let mut foreign = usage;
        foreign.scope.agent = "provider-agent".into();
        assert_eq!(observe(Some(foreign), proof), None);
    }

    #[test]
    fn retains_known_code_but_not_provider_strings_or_details() {
        let mut tracker = Tracker::default();
        for i in 0..34 {
            let event = EventEnvelope {
                version: 1,
                cursor: i + 1,
                timestamp_ms: 0,
                scope: EventScope {
                    root_run_id: "root".into(),
                    run_id: "leaf".into(),
                    thread_id: "leaf".into(),
                    parent_run_id: Some("root".into()),
                    node_id: None,
                    agent: "leaf".into(),
                },
                event: RunEvent::Terminated {
                    status: RunStatus::Failed,
                    reason: Some(json!({"model_failure":{
                        "category":"protocol","code":if i==0{"completion_length"}else{"provider_secret"},
                        "retryable":false,"status":null,"message":"secret payload","details":{"raw":"secret arguments"}
                    }})),
                },
            };
            tracker.observe(&event);
        }
        let proof = tracker.finish("digest");
        assert_eq!(proof.receipts.len(), 32);
        assert_eq!(proof.omitted, 2);
        assert_eq!(proof.receipts[0].code.as_deref(), Some("completion_length"));
        assert_eq!(proof.receipts[1].code.as_deref(), Some("other"));
        assert!(!serde_json::to_string(&proof).unwrap().contains("secret"));
    }
}
