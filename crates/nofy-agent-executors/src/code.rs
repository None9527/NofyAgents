//! Optional pure JSON source methods. Workflow/Agent orchestration remains a
//! separate capability; this profile installs no external host functions.
mod context;
mod session;
pub use session::SessionPolicyFactory;
mod execution;
mod rhai;
use crate::config::{self, JsonBinding, ToolContract};
pub use context::ContextPolicyFactory;
pub use execution::{Executor, Request, Trusted};
use nofy_agent_runtime::{Error, registry::*};
use nofy_tool::runtime::{ToolCallContext, ToolDispatch, ToolStream, TypedToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio_util::sync::CancellationToken;
fn max_ops() -> u64 {
    100000
}
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ResultDelivery {
    #[default]
    Direct,
    Observe,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    contract: ToolContract,
    source: String,
    #[serde(default)]
    verify_source: Option<String>,
    #[serde(default)]
    result_delivery: ResultDelivery,
    #[serde(default)]
    input: JsonBinding,
    #[serde(default = "max_ops")]
    max_operations: u64,
}
pub struct RhaiToolFactory {
    executor: Arc<dyn Executor>,
    verified: bool,
}
impl RhaiToolFactory {
    pub fn new(executor: Arc<dyn Executor>) -> Self {
        Self {
            executor,
            verified: false,
        }
    }
    /// Distinct capability factory keeps frozen pure-json-v1 schemas intact.
    /// It shares the same isolated evaluator, but additionally requires an
    /// explicitly declared verifier executed before terminal success.
    pub fn verified(executor: Arc<dyn Executor>) -> Self {
        Self {
            executor,
            verified: true,
        }
    }
    /// No OS confinement: only an explicitly trusted SDK caller may select it.
    pub fn trusted() -> Self {
        Self::new(Arc::new(Trusted))
    }
}
impl ModuleFactory for RhaiToolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        let mut descriptor = config::descriptor(
            "tool.rhai",
            "pure-json-v1",
            json!({"type":"object","additionalProperties":false,"required":["contract","source"],"properties":{
            "contract":config::contract_schema(),"source":{"type":"string","minLength":1,"maxLength":1048576},"input":{"$ref":"#/$defs/binding"},
            "max_operations":{"type":"integer","minimum":1,"maximum":10000000}
        },"$defs":{"binding":config::binding_schema()}}),
        );
        if self.verified {
            descriptor.factory = "tool.rhai.verified".into();
            descriptor.revision = "verified-json-v1".into();
            descriptor.config_schema = json!({"type":"object","additionalProperties":false,"required":["contract","source","verify_source"],"properties":{
                "contract":config::contract_schema(),"source":{"type":"string","minLength":1,"maxLength":1048576},"input":{"$ref":"#/$defs/binding"},
                "max_operations":{"type":"integer","minimum":1,"maximum":10000000},
                "verify_source":{"type":"string","minLength":1,"maxLength":1048576},
                "result_delivery":{"enum":["direct","observe"],"description":"Direct may close the selected task with a verified JSON result; observe retains the same verifier but returns to normal Agent reasoning."}
            },"$defs":{"binding":config::binding_schema()}});
        }
        descriptor
    }
    fn build(
        &self,
        value: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(&self.descriptor().config_schema, value)?;
        let config: Config = serde_json::from_value(value.clone())
            .map_err(|e| crate::composition(format!("tool.rhai: {e}")))?;
        config.contract.validate()?;
        config.input.validate()?;
        if config.source.trim().is_empty()
            || config.source.len() > 1048576
            || !(1..=10000000).contains(&config.max_operations)
        {
            return Err(crate::composition("invalid Rhai source or operation limit"));
        }
        rhai::validate(&config.source, config.max_operations).map_err(crate::composition)?;
        let direct_identity = if self.verified {
            let verifier = config
                .verify_source
                .as_ref()
                .ok_or_else(|| crate::composition("verified tool requires verifier source"))?;
            if !matches!(
                config.contract.effect,
                crate::config::EffectSemantics::ReadOnly
            ) || !config.contract.output_schema.is_object()
                || config
                    .contract
                    .output_schema
                    .as_object()
                    .is_some_and(|schema| schema.is_empty())
            {
                return Err(crate::composition(
                    "verified tool requires read_only and an explicit output schema",
                ));
            }
            rhai::validate(verifier, config.max_operations).map_err(crate::composition)?;
            use sha2::{Digest, Sha256};
            Some(format!(
                "verified-rhai-json-v1:{:x}",
                Sha256::digest(
                    serde_json::to_vec(value).map_err(|e| crate::composition(e.to_string()))?
                )
            ))
        } else {
            None
        };
        let contract = config.contract.clone();
        Ok(ModuleInstance::ToolPack(crate::catalog(
            &contract,
            Arc::new(Dispatch {
                config,
                direct_identity,
                executor: self.executor.clone(),
            }),
        )?))
    }
}
struct Dispatch {
    config: Config,
    direct_identity: Option<String>,
    executor: Arc<dyn Executor>,
}
struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
#[async_trait::async_trait]
impl ToolDispatch for Dispatch {
    fn approval_effect(&self) -> nofy_tool::runtime::dispatch::ApprovalEffect {
        if matches!(
            self.config.contract.effect,
            crate::config::EffectSemantics::ReadOnly
        ) {
            nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly
        } else {
            nofy_tool::runtime::dispatch::ApprovalEffect::Unknown
        }
    }

    fn recovery_identity(&self) -> Option<String> {
        self.direct_identity.clone()
    }
    fn direct_result_contract(&self) -> Option<nofy_tool::runtime::dispatch::DirectResultContract> {
        if self.config.result_delivery == ResultDelivery::Observe {
            return None;
        }
        self.direct_identity.as_ref().map(|identity| {
            nofy_tool::runtime::dispatch::DirectResultContract {
                identity: identity.clone(),
                output_schema: self.config.contract.output_schema.clone(),
            }
        })
    }

    fn deterministic_input_failure(&self, error: &nofy_tool::runtime::ToolError) -> bool {
        self.direct_identity.is_some()
            && matches!(
                error
                    .details
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str),
                Some(
                    "verification_failed"
                        | "invalid_output"
                        | "input_limit"
                        | "output_limit"
                        | "operation_limit"
                )
            )
    }

    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        context: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let operation = async {
            let config = &self.config;
            crate::validate_input(&config.contract, &args)?;
            let input = config.input.render(&args)?;
            let started = std::time::Instant::now();
            if serde_json::to_vec(&input)
                .map_err(|_| crate::tool_error("input_mapping", "script input is not JSON"))?
                .len()
                > config.contract.max_input_bytes
            {
                return Err(crate::tool_error(
                    "input_limit",
                    "script input exceeds byte limit",
                ));
            }
            let cancel = context
                .get::<nofy_tool::runtime::Cancellation>()
                .map(|c| c.0.child_token())
                .unwrap_or_default();
            let _guard = CancelOnDrop(cancel.clone());
            let result = self
                .executor
                .evaluate(
                    Request {
                        source: config.source.clone(),
                        input,
                        max_operations: config.max_operations,
                        timeout_ms: config.contract.timeout_ms,
                        max_input_bytes: config.contract.max_input_bytes,
                        max_output_bytes: config.contract.max_output_bytes,
                    },
                    cancel.clone(),
                )
                .await?;
            if serde_json::to_vec(&result)
                .map_err(|_| crate::tool_error("invalid_output", "script result is not JSON"))?
                .len()
                > config.contract.max_output_bytes
            {
                return Err(crate::tool_error(
                    "output_limit",
                    "script result exceeds byte limit",
                ));
            }
            let value = crate::output(&config.contract, result)?;
            if let Some(verifier) = &config.verify_source {
                // Verify actual raw call arguments and schema-validated value.
                // The verifier uses the same confinement and cancellation,
                // and shares the original wall deadline. It may not make
                // model, network, or filesystem calls.
                let remaining = config
                    .contract
                    .timeout_ms
                    .saturating_sub(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
                if remaining == 0 || cancel.is_cancelled() {
                    return Err(crate::tool_error(
                        "verification_timeout",
                        "direct result verification deadline exhausted",
                    ));
                }
                let proof_input = json!({"arguments":&args,"result":&value});
                let accepted = self
                    .executor
                    .evaluate(
                        Request {
                            source: verifier.clone(),
                            input: proof_input,
                            max_operations: config.max_operations,
                            timeout_ms: remaining,
                            max_input_bytes: config.contract.max_input_bytes,
                            max_output_bytes: config.contract.max_output_bytes,
                        },
                        cancel,
                    )
                    .await?;
                if accepted != Value::Bool(true) {
                    return Err(crate::tool_error(
                        "verification_failed",
                        "direct result applicability or result verification failed; continue with normal reasoning",
                    ));
                }
            }
            let mut output = TypedToolOutput::from_value(id, value);
            if self.config.result_delivery == ResultDelivery::Direct
                && let (Some(identity), Some(operation)) = (
                    self.direct_identity.as_ref(),
                    context.get::<nofy_tool::runtime::ToolOperation>(),
                )
            {
                output = output.with_verified_direct_result(identity, &operation, &args);
            }
            Ok(output)
        };
        nofy_tool::runtime::terminal_only(operation.await)
    }
}
