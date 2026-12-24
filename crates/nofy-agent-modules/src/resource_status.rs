//! Optional advisory resource context. No new model call, policy or authority.
use nofy_agent_runtime::{
    Error, Message, RunContext, RunState,
    governance::{BudgetCost, BudgetLimits, BudgetSummary, resource_observations},
    memory::ContextSource,
    registry::*,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub struct ResourceStatus;

fn compact_cost(cost: BudgetCost) -> Value {
    let mut result = serde_json::Map::new();
    for (name, value) in [
        ("steps", cost.steps),
        ("model_calls", cost.model_calls),
        ("tool_calls", cost.tool_calls),
        ("child_calls", cost.child_calls),
        ("input_tokens", cost.input_tokens),
        ("output_tokens", cost.output_tokens),
    ] {
        if value > 0 {
            result.insert(name.into(), json!(value));
        }
    }
    Value::Object(result)
}

fn remaining(summary: &BudgetSummary) -> Value {
    let limits = &summary.spec.limits;
    let used = summary.used;
    let reserved = summary.reserved;
    let mut result = serde_json::Map::new();
    for (name, limit, consumed, outstanding) in [
        ("steps", limits.max_steps, used.steps, reserved.steps),
        (
            "model_calls",
            limits.max_model_calls,
            used.model_calls,
            reserved.model_calls,
        ),
        (
            "tool_calls",
            limits.max_tool_calls,
            used.tool_calls,
            reserved.tool_calls,
        ),
        (
            "child_calls",
            limits.max_child_calls,
            used.child_calls,
            reserved.child_calls,
        ),
        (
            "input_tokens",
            limits.max_input_tokens,
            used.input_tokens,
            reserved.input_tokens,
        ),
        (
            "output_tokens",
            limits.max_output_tokens,
            used.output_tokens,
            reserved.output_tokens,
        ),
        (
            "total_tokens",
            limits.max_total_tokens,
            used.input_tokens.saturating_add(used.output_tokens),
            reserved.input_tokens.saturating_add(reserved.output_tokens),
        ),
        (
            "concurrent_operations",
            limits.max_concurrent_operations.map(u64::from),
            u64::from(summary.active_operations),
            0,
        ),
        (
            "active_children",
            limits.max_active_children.map(u64::from),
            u64::from(summary.active_children),
            0,
        ),
    ] {
        if let Some(limit) = limit {
            result.insert(
                name.into(),
                json!(limit.saturating_sub(consumed).saturating_sub(outstanding)),
            );
        }
    }
    if let Some(depth) = limits.max_depth {
        result.insert("max_depth".into(), json!(depth));
    }
    if let Some(deadline) = summary.deadline_ms {
        result.insert("deadline_unix_ms".into(), json!(deadline));
    }
    Value::Object(result)
}

fn report(observations: &[BudgetSummary]) -> Vec<Message> {
    let meaningful = observations.iter().any(|s| {
        s.used != BudgetCost::default()
            || s.reserved != BudgetCost::default()
            || s.spec.limits != BudgetLimits::default()
            || s.blocked.is_some()
            || s.active_operations != 0
            || s.active_children != 0
    });
    if !meaningful {
        // An ordinary new task has no additional context overhead.
        return vec![];
    }

    let floors: Vec<_> = observations
        .iter()
        .map(|summary| {
            // Deliberately omit ledger identities, raw operation IDs, receipts and
            // arbitrary payloads. The observations may be taken at different times.
            let mut floor = serde_json::Map::new();
            floor.insert("charged".into(), compact_cost(summary.used));
            if summary.reserved != BudgetCost::default() {
                floor.insert("outstanding".into(), compact_cost(summary.reserved));
            }
            if summary.active_operations > 0 {
                floor.insert(
                    "unsettled_operations".into(),
                    json!(summary.active_operations),
                );
            }
            if summary.active_children > 0 {
                floor.insert("unsettled_children".into(), json!(summary.active_children));
            }
            let available = remaining(summary);
            if available.as_object().is_some_and(|map| !map.is_empty()) {
                floor.insert("available_under_explicit_limits".into(), available);
            }
            if let Some(denial) = &summary.blocked {
                floor.insert(
                    "blocked".into(),
                    json!({"reason":denial.reason,"dimension":denial.dimension}),
                );
            }
            Value::Object(floor)
        })
        .collect();
    vec![Message::User {
        content: format!(
            "Runtime resource observation (advisory, not a new user request): {}\nEach authority may count the same work; do not sum them. Charged tokens may include conservative failure charges, not confirmed billing. Outstanding work is not proof of live progress. Use this with task evidence to decide whether more work is valuable; admission remains authoritative.",
            json!(floors)
        ),
    }]
}

#[async_trait::async_trait]
impl ContextSource for ResourceStatus {
    // No revision invalidation: a prepared request freezes this advisory
    // observation; the real admission rechecks current durable authority.
    async fn contribute(&self, _: &RunState, context: &RunContext) -> Result<Vec<Message>, Error> {
        Ok(report(&resource_observations(context).await?))
    }
}

pub struct ResourceStatusFactory;
impl ModuleFactory for ResourceStatusFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "context.resource_status".into(),
            revision: "1:read-only-advisory".into(),
            kind: ModuleKind::ContextSource,
            config_schema: json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        value: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(&self.descriptor().config_schema, value)?;
        Ok(ModuleInstance::ContextSource(Arc::new(ResourceStatus)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::governance::{BudgetScope, BudgetSpec};
    fn empty() -> BudgetSummary {
        BudgetSummary {
            version: 1,
            spec: BudgetSpec {
                scope: BudgetScope {
                    root_run_id: "must-not-leak-root".into(),
                    identity: "must-not-leak-ledger".into(),
                },
                limits: BudgetLimits::default(),
            },
            used: BudgetCost::default(),
            reserved: BudgetCost::default(),
            active_operations: 0,
            active_children: 0,
            operation_count: 0,
            created_at_ms: 0,
            deadline_ms: None,
            last_seen_ms: 0,
            blocked: None,
            amended: false,
            tracked_claims: Default::default(),
        }
    }
    #[test]
    fn default_first_request_is_empty_and_authorities_are_not_aggregated() {
        let mut a = empty();
        assert!(report(&[]).is_empty());
        assert!(report(&[a.clone()]).is_empty());
        a.used = BudgetCost {
            model_calls: 3,
            input_tokens: 200,
            output_tokens: 100,
            ..Default::default()
        };
        a.reserved = BudgetCost {
            model_calls: 1,
            input_tokens: 40,
            ..Default::default()
        };
        a.active_operations = 1;
        let mut b = a.clone();
        b.spec.limits.max_total_tokens = Some(400);
        b.spec.limits.max_model_calls = Some(5);
        let messages = report(&[a, b]);
        let Message::User { content } = &messages[0] else {
            panic!("advisory message")
        };
        assert!(!content.contains("must-not-leak"));
        let data = content.split_once(": ").unwrap().1.lines().next().unwrap();
        let floors: Value = serde_json::from_str(data).unwrap();
        assert_eq!(floors[0]["charged"]["model_calls"], 3);
        assert_eq!(floors[1]["charged"]["model_calls"], 3);
        assert_eq!(
            floors[1]["available_under_explicit_limits"]["total_tokens"],
            60
        );
        assert_eq!(
            floors[1]["available_under_explicit_limits"]["model_calls"],
            1
        );
        assert_eq!(floors[1]["unsettled_operations"], 1);
        assert!(floors[0].get("available_under_explicit_limits").is_none());
    }
}
