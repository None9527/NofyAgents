//! Bounded, redacted structured failure projection from committed leaf/root
//! termination events. Arbitrary provider strings and payloads are not copied.
use nofy_agent_runtime::events::{EventEnvelope, RunEvent};
use serde::{Deserialize, Serialize};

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
#[derive(Default)]
pub(crate) struct Tracker {
    receipts: Vec<ModelFailureReceipt>,
    omitted: usize,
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
        let RunEvent::Terminated {
            reason: Some(reason),
            ..
        } = &event.event
        else {
            return;
        };
        let Some(raw) = reason.get("model_failure") else {
            return;
        };
        let Some(category_raw) = raw.get("category").and_then(serde_json::Value::as_str) else {
            return;
        };
        let Some(retryable) = raw.get("retryable").and_then(serde_json::Value::as_bool) else {
            return;
        };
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
            confirmed_response_usage: if category_raw == "protocol"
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
