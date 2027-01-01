use super::*;
use crate::{RunContext, ToolCall};
use futures::StreamExt;
use nofy_tool::runtime::{
    ToolCallContext, ToolDispatch, ToolError, ToolStreamItem, TypedToolOutput,
    dispatch::ToolOperation,
};
use std::future::Future;

/// Boundary for adapter-owned primitive effects with a serializable native
/// result. Apply schema and the inherited policy floor before entering it.
pub async fn tool_operation<T, F>(
    context: &RunContext,
    call: &ToolCall,
    operation: &str,
    revision: &str,
    execute: F,
) -> Result<T, Error>
where
    T: Serialize + serde::de::DeserializeOwned,
    F: Future<Output = Result<T, Error>>,
{
    let fingerprint = profile::digest(
        &serde_json::to_value((call, revision)).map_err(|e| Error::Composition(e.to_string()))?,
    )?;
    let cost = BudgetCost {
        tool_calls: 1,
        ..Default::default()
    };
    let held = match runtime::reserve(
        context,
        operation,
        &fingerprint,
        cost,
        BudgetActivity::Operation,
        false,
        false,
    )
    .await?
    {
        runtime::GroupAdmission::Replay(receipt) => {
            return serde_json::from_value(receipt.value)
                .map_err(|e| Error::Checkpoint(e.to_string()));
        }
        runtime::GroupAdmission::Ready(held) => held,
    };
    let result = tokio::select! { biased;
        _ = context.cancel.cancelled() => return Err(runtime::cancellation(context)),
        result = execute => result?,
    };
    runtime::settle(
        &held,
        BudgetReceipt {
            used: cost,
            value: serde_json::to_value(&result).map_err(|e| Error::Checkpoint(e.to_string()))?,
        },
    )
    .await?;
    Ok(result)
}

pub(crate) fn fingerprint(
    dispatch: &dyn ToolDispatch,
    call: &ToolCall,
    revision: &str,
) -> Result<String, Error> {
    profile::digest(
        &serde_json::to_value((call, revision, dispatch.recovery_identity()))
            .map_err(|e| Error::Tool(e.to_string()))?,
    )
}
fn reconciled_result(
    call: &ToolCall,
    value: &Value,
    is_error: bool,
) -> Result<Result<TypedToolOutput, ToolError>, Error> {
    Ok(if is_error {
        Err(ToolError::custom("reconciled", value.to_string()))
    } else {
        Ok(TypedToolOutput::from_value(
            nofy_tool::protocol::ToolId::new(&call.name).map_err(|e| Error::Tool(e.to_string()))?,
            value.clone(),
        ))
    })
}

pub(crate) async fn reconcile_tool(
    dispatch: &dyn ToolDispatch,
    call: &ToolCall,
    context: &RunContext,
    operation_id: &str,
    revision: &str,
    value: &Value,
    is_error: bool,
) -> Result<Option<(Value, bool)>, Error> {
    if context.capabilities.get::<BudgetControl>().is_none() {
        return Ok(None);
    }
    if dispatch.is_resumable() {
        return Err(Error::Checkpoint(
            "reconcile the primitive effect inside its resumable controller".into(),
        ));
    }
    let cost = BudgetCost {
        tool_calls: 1,
        ..Default::default()
    };
    let result = reconciled_result(call, value, is_error)?;
    let content = match &result {
        Ok(output) => serde_json::to_value(output).map_err(|e| Error::Checkpoint(e.to_string()))?,
        Err(error) => serde_json::json!({"error":error.to_string()}),
    };
    let receipt = BudgetReceipt {
        used: cost,
        value: serde_json::to_value(result).map_err(|e| Error::Checkpoint(e.to_string()))?,
    };
    match runtime::reserve(
        context,
        operation_id,
        &fingerprint(dispatch, call, revision)?,
        cost,
        BudgetActivity::Operation,
        false,
        true,
    )
    .await?
    {
        runtime::GroupAdmission::Ready(held) => {
            runtime::settle(&held, receipt).await?;
            Ok(Some((content, is_error)))
        }
        runtime::GroupAdmission::Replay(_) => Err(Error::Checkpoint(
            "tool already has a budget receipt; resume to consume its recorded result".into(),
        )),
    }
}

/// Execute an already admitted tool. Hosts must validate its schema and apply
/// their policy floor first. An uncertain primitive effect needs a committed
/// receipt before the runtime can complete its original invocation.
pub async fn dispatch_tool<F, Fut>(
    dispatch: &dyn ToolDispatch,
    call: &ToolCall,
    mut context: ToolCallContext,
    operation_id: &str,
    revision: &str,
    resume: bool,
    mut progress: F,
) -> Result<Result<TypedToolOutput, ToolError>, Error>
where
    F: FnMut(nofy_tool::runtime::ToolProgress) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let run = context
        .get::<RunContext>()
        .ok_or_else(|| Error::Tool("missing run context".into()))?;
    let fingerprint = fingerprint(dispatch, call, revision)?;
    let reconciliation = context.get::<crate::reconciliation::ToolReconciliation>();
    let resumable = dispatch.is_resumable();
    let lookup = resume
        && !resumable
        && reconciliation.is_none()
        && dispatch.supports_committed_receipt(&call.arguments);
    context.insert(ToolOperation(operation_id.to_owned()));
    let id =
        nofy_tool::protocol::ToolId::new(&call.name).map_err(|e| Error::Tool(e.to_string()))?;
    let committed = if lookup {
        tokio::select! { biased;
            _ = run.cancel.cancelled() => return Err(runtime::cancellation(&run)),
            result = dispatch.committed_receipt(id.clone(), &call.arguments, context.clone()) => result,
        }
    } else {
        Ok(None)
    };
    let cost = BudgetCost {
        tool_calls: 1,
        ..Default::default()
    };
    let activity = if dispatch.requires_operation_slot(&context.extensions, &call.arguments) {
        BudgetActivity::Operation
    } else {
        BudgetActivity::None
    };
    let held = match runtime::reserve(
        &run,
        operation_id,
        &fingerprint,
        cost,
        activity,
        false,
        (resume && resumable) || reconciliation.is_some() || matches!(&committed, Ok(Some(_))),
    )
    .await?
    {
        runtime::GroupAdmission::Replay(receipt) => {
            return serde_json::from_value(receipt.value)
                .map_err(|e| Error::Checkpoint(format!("invalid tool budget receipt: {e}")));
        }
        runtime::GroupAdmission::Ready(held) => held,
    };
    let recovered = if let Some(receipt) = reconciliation {
        if receipt.0.call != *call
            || receipt.0.thread_id != run.thread_id
            || receipt.0.run_id != run.run_id
            || resumable
        {
            return Err(Error::Checkpoint(
                "tool reconciliation scope/controller mismatch".into(),
            ));
        }
        Some(reconciled_result(
            call,
            &receipt.0.result,
            receipt.0.is_error,
        )?)
    } else {
        match committed {
            Ok(Some(output)) => Some(Ok(output)),
            // A fresh governed reservation proves that this operation has not
            // already been claimed. A resumed unmetered primitive without a
            // receipt has no such authority, even if it offers a lookup port.
            Ok(None) if !resume || resumable || !held.is_empty() => None,
            _ => {
                return Err(Error::GovernancePaused(serde_json::json!({
                    "kind": "uncertain_tool",
                    "call_id": call.id,
                    "operation_id": operation_id
                })));
            }
        }
    };
    if let Some(result) = recovered {
        runtime::settle(
            &held,
            BudgetReceipt {
                used: cost,
                value: serde_json::to_value(&result)
                    .map_err(|e| Error::Checkpoint(e.to_string()))?,
            },
        )
        .await?;
        return Ok(result);
    }
    let cancelled_receipt = || -> Result<TypedToolOutput, ToolError> {
        Err(ToolError::custom("cancelled", "tool invocation cancelled"))
    };
    if !resume && run.cancel.is_cancelled() {
        runtime::settle(
            &held,
            BudgetReceipt {
                used: BudgetCost::default(),
                value: serde_json::to_value(cancelled_receipt())
                    .map_err(|e| Error::Checkpoint(e.to_string()))?,
            },
        )
        .await?;
        return Err(runtime::cancellation(&run));
    }
    let control = context.get::<crate::composition::ChildControl>();
    // The weak capability cannot outlive its live controller's dispatch.
    let controller_charge = if resumable {
        let mut nested = (*run).clone();
        let charge = runtime::bind_controller_charge(&mut nested, &held);
        context.insert(nested);
        Some(charge)
    } else {
        None
    };
    crate::media::bind_tool_media(
        &run,
        &mut context,
        call,
        operation_id,
        revision,
        &fingerprint,
    )?;
    let execute = async {
        let mut stream = dispatch.call(id, call.arguments.clone(), context).await;
        while let Some(item) = stream.next().await {
            match item {
                ToolStreamItem::Progress(value) => progress(value).await?,
                ToolStreamItem::Terminal(result) => return Ok::<_, Error>(result),
            }
        }
        Ok(Err(ToolError::custom(
            "stream_no_terminal",
            "dispatch stream ended without a terminal item",
        )))
    };
    tokio::pin!(execute);
    let read_only =
        dispatch.approval_effect() == nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly;
    let result = tokio::select! { biased;
        result = &mut execute => result?,
        _ = run.cancel.cancelled() => {
            if held.is_empty() {
                return Err(runtime::cancellation(&run));
            }
            // Local process adapters cancel and reap their worker before returning its
            // terminal receipt. Do not drop that receipt when the run is cancelled.
            match tokio::time::timeout(std::time::Duration::from_secs(2), &mut execute).await {
                Ok(result) => result?,
                Err(_) if !resumable && read_only => cancelled_receipt(),
                Err(_) => return Err(runtime::cancellation(&run)),
            }
        },
    };
    drop(controller_charge);
    let error_code = result
        .as_ref()
        .err()
        .and_then(|error| error.details.as_ref()?.get("code")?.as_str());
    // Missing a terminal receipt is distinct from a definitive tool error.
    // Never retire an uncertain primitive just because no budget ledger was
    // configured or because its stream closed without a cancellation signal.
    let cancelled_without_no_effect = result.as_ref().err().is_some_and(|error| {
        (error_code == Some("cancelled")
            || error.kind == nofy_tool::runtime::ToolErrorKind::Cancelled)
            && error
                .details
                .as_ref()
                .and_then(|d| d.get("effect"))
                .and_then(Value::as_str)
                != Some("none")
    });
    let uncertain_result = error_code == Some("effect_unknown")
        || (!read_only
            && (error_code == Some("stream_no_terminal") || cancelled_without_no_effect));
    if uncertain_result && !resumable {
        if run.cancel.is_cancelled() {
            return Err(runtime::cancellation(&run));
        }
        let tool_failure = result.as_ref().err().map(|error| {
            // Only bounded diagnostic identifiers and a numeric HTTP status
            // cross the pause boundary. No provider body, arbitrary details,
            // or raw diagnostic text is copied into user/Agent state here.
            fn identifier(value: Option<&Value>) -> Option<&str> {
                value.and_then(Value::as_str).filter(|value| {
                    !value.is_empty()
                        && value.len() <= 96
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                })
            }
            let details = error.details.as_ref();
            let nested = details.and_then(|d| d.get("cause_details"));
            let status = details
                .and_then(|d| d.get("status").or_else(|| d.get("http_status")))
                .or_else(|| nested.and_then(|d| d.get("status").or_else(|| d.get("http_status"))))
                .and_then(Value::as_u64)
                .filter(|status| (100..=599).contains(status));
            serde_json::json!({
                "kind": error.kind.as_str(),
                "code": identifier(details.and_then(|d| d.get("code"))),
                "phase": identifier(details.and_then(|d| d.get("phase"))),
                "cause_code": identifier(details.and_then(|d| d.get("cause_code"))),
                "category": identifier(details.and_then(|d| d.get("category")))
                    .or_else(|| identifier(nested.and_then(|d| d.get("category")))),
                "status":status
            })
        });
        let projected_code = tool_failure
            .as_ref()
            .and_then(|failure| failure.get("code"))
            .and_then(Value::as_str)
            .or_else(|| result.as_ref().err().map(|error| error.kind.as_str()));
        return Err(Error::GovernancePaused(serde_json::json!({
            "kind": "uncertain_tool", "call_id": call.id, "operation_id": operation_id,
            "cause_code": projected_code, "tool_failure":tool_failure
        })));
    }
    if run.cancel.is_cancelled() && !resumable && !read_only {
        // A transport abandoning its wait cannot acknowledge a remote write.
        let unconfirmed = match &result {
            Err(_) => false,
            Ok(output) => {
                output
                    .value
                    .pointer("/error/effect")
                    .and_then(Value::as_str)
                    == Some("unknown")
                    && output.value.get("ok") == Some(&Value::Bool(false))
            }
        };
        if unconfirmed {
            // Keep the in-flight checkpoint (and any reservation) until
            // recovery obtains a matching external receipt.
            return Err(runtime::cancellation(&run));
        }
    }
    if control
        .as_ref()
        .is_some_and(|control| control.0.lock().map_or(true, |outcome| outcome.is_some()))
    {
        return Ok(result);
    }
    if resumable
        && result
            .as_ref()
            .is_err_and(|error| !dispatch.definitive_error(error))
    {
        return Ok(result);
    }
    runtime::settle(
        &held,
        BudgetReceipt {
            used: if error_code == Some("process_not_started") {
                BudgetCost::default()
            } else {
                cost
            },
            value: serde_json::to_value(&result).map_err(|e| Error::Checkpoint(e.to_string()))?,
        },
    )
    .await?;
    Ok(result)
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::reconciliation::{ReconciliationControl, ReconciliationInput, ToolReconciliation};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Effect(Arc<AtomicUsize>);
    impl nofy_tool::runtime::Tool for Effect {
        type Args = Value;
        type Output = Value;
        fn id(&self) -> nofy_tool::protocol::ToolId {
            nofy_tool::protocol::ToolId::new("effect").unwrap()
        }
        fn description(
            &self,
            _: &nofy_tool::runtime::ListToolsContext,
        ) -> nofy_tool::types::ToolDescription {
            nofy_tool::types::ToolDescription::new("effect", "effect")
        }
        async fn run(&self, _: ToolCallContext, _: Value) -> Result<Value, ToolError> {
            Ok(serde_json::json!({"actual":self.0.fetch_add(1,Ordering::SeqCst)+1}))
        }
    }
    struct Control;
    #[tokio::test]
    async fn cancelled_dispatched_tool_consumes_its_terminal_receipt_once() {
        struct Acknowledged(tokio::sync::Notify, AtomicUsize, Option<&'static str>);
        #[async_trait::async_trait]
        impl ToolDispatch for Acknowledged {
            async fn call(
                &self,
                id: nofy_tool::protocol::ToolId,
                _: Value,
                ctx: ToolCallContext,
            ) -> nofy_tool::runtime::ToolStream<TypedToolOutput> {
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0.notify_one();
                ctx.get::<RunContext>().unwrap().cancel.cancelled().await;
                if let Some(code) = self.2 {
                    return nofy_tool::runtime::terminal_only(Err(ToolError::custom(
                        code,
                        "interrupted tool dispatch",
                    )));
                }
                nofy_tool::runtime::terminal_only(Ok(TypedToolOutput::from_value(
                    id,
                    serde_json::json!({"committed":true}),
                )))
            }
        }
        for (code, settled, charged) in [
            (None, true, 1),
            (Some("process_not_started"), true, 0),
            (Some("cancelled_before_publish"), true, 1),
            (Some("cancelled"), false, 0),
            (Some("effect_unknown"), false, 0),
        ] {
            let store = Arc::new(InMemoryBudgetStore::default());
            let profile = Arc::new(
                GovernanceProfile::new(
                    Arc::new(
                        InstalledBudget::install(
                            store.clone(),
                            BudgetLimits::default(),
                            "cancel@1",
                            1,
                        )
                        .unwrap(),
                    ),
                    BudgetLimits::default(),
                    ModelRetryPolicy::default(),
                )
                .unwrap(),
            );
            let mut run = RunContext::new("thread", "run");
            let _guard = runtime::prepare(std::slice::from_ref(&profile), &mut run, false)
                .await
                .unwrap();
            let scope = run.capabilities.get::<BudgetControl>().unwrap().entries[0]
                .spec
                .scope
                .clone();
            let call = ToolCall {
                id: "call-cancel".into(),
                name: "effect".into(),
                arguments: serde_json::json!({}),
            };
            let dispatch = Acknowledged(Default::default(), AtomicUsize::new(0), code);
            let execute = dispatch_tool(
                &dispatch,
                &call,
                crate::tools::call_context(&call.id, &run).unwrap(),
                "cancel-op",
                "v1",
                false,
                |_| async { Ok(()) },
            );
            let cancel = async {
                dispatch.0.notified().await;
                run.cancel.cancel();
            };
            let (result, _) = tokio::join!(execute, cancel);
            let mut resumed = run.clone();
            resumed.cancel = Default::default();
            let recovery = dispatch_tool(
                &dispatch,
                &call,
                crate::tools::call_context(&call.id, &resumed).unwrap(),
                "cancel-op",
                "v1",
                true,
                |_| async { Ok(()) },
            )
            .await;
            if settled {
                let receipt = serde_json::to_value(result.unwrap()).unwrap();
                assert_eq!(receipt, serde_json::to_value(recovery.unwrap()).unwrap());
                if let Some(code) = code {
                    assert_eq!(receipt["Err"]["details"]["code"], code);
                } else {
                    assert_eq!(receipt["Ok"]["value"]["committed"], true);
                }
            } else {
                assert!(matches!(result, Err(Error::Cancelled)));
                assert!(matches!(recovery, Err(Error::GovernancePaused(ref reason))
                    if reason["operation_id"] == "cancel-op"));
            }
            let summary = store.inspect(&scope).await.unwrap().unwrap();
            assert_eq!(summary.used.tool_calls, charged);
            assert_eq!(
                summary.reserved,
                BudgetCost {
                    tool_calls: u64::from(!settled),
                    ..Default::default()
                }
            );
            assert_eq!(summary.active_operations, u32::from(!settled));
            assert_eq!(dispatch.1.load(Ordering::SeqCst), 1);
        }
    }
    #[tokio::test]
    async fn unknown_effect_or_missing_terminal_is_never_a_definitive_unmetered_failure() {
        #[derive(Clone, Copy)]
        enum Exit {
            MissingTerminal,
            Unknown,
            PreDispatch,
            CancelledUnknown,
            CancelledBeforeDispatch,
            ReadOnlyMissingTerminal,
        }
        struct Fault(Exit, AtomicUsize);
        #[async_trait::async_trait]
        impl ToolDispatch for Fault {
            fn approval_effect(&self) -> nofy_tool::runtime::dispatch::ApprovalEffect {
                use nofy_tool::runtime::dispatch::ApprovalEffect;
                if matches!(self.0, Exit::ReadOnlyMissingTerminal) {
                    ApprovalEffect::ReadOnly
                } else {
                    ApprovalEffect::Unknown
                }
            }
            async fn call(
                &self,
                id: nofy_tool::protocol::ToolId,
                _: Value,
                _: ToolCallContext,
            ) -> nofy_tool::runtime::ToolStream<TypedToolOutput> {
                self.1.fetch_add(1, Ordering::SeqCst);
                match self.0 {
                    Exit::MissingTerminal | Exit::ReadOnlyMissingTerminal => {
                        Box::pin(futures::stream::empty())
                    }
                    Exit::Unknown => nofy_tool::runtime::terminal_only(Err(ToolError::custom(
                        "effect_unknown",
                        "receipt lost",
                    )
                    .with_details(serde_json::json!({
                        "code":"effect_unknown", "effect":"unknown", "phase":"send_or_response",
                        "cause_code":"transport_timeout", "cause_details":{
                            "http_status":503,"category":"transport","raw_body":"do_not_copy_raw_body"
                        }
                    })))),
                    Exit::PreDispatch => nofy_tool::runtime::terminal_only(Err(ToolError::custom(
                        "process_not_started",
                        "not started",
                    ))),
                    Exit::CancelledUnknown => nofy_tool::runtime::terminal_only(Err(
                        ToolError::cancelled(id, "remote cancellation"),
                    )),
                    Exit::CancelledBeforeDispatch => nofy_tool::runtime::terminal_only(Err(
                        ToolError::custom("cancelled_before_dispatch", "request never sent")
                            .with_details(serde_json::json!({
                            "code":"cancelled_before_dispatch","effect":"none"})),
                    )),
                }
            }
        }
        for metered in [false, true] {
            for exit in [
                Exit::MissingTerminal,
                Exit::Unknown,
                Exit::PreDispatch,
                Exit::CancelledUnknown,
                Exit::CancelledBeforeDispatch,
                Exit::ReadOnlyMissingTerminal,
            ] {
                let mut run = RunContext::new("thread", "run");
                let store = Arc::new(InMemoryBudgetStore::default());
                let profile = Arc::new(
                    GovernanceProfile::new(
                        Arc::new(
                            InstalledBudget::install(
                                store.clone(),
                                BudgetLimits::default(),
                                "missing-terminal@1",
                                1,
                            )
                            .unwrap(),
                        ),
                        BudgetLimits::default(),
                        ModelRetryPolicy::default(),
                    )
                    .unwrap(),
                );
                let _guard = if metered {
                    Some(
                        runtime::prepare(std::slice::from_ref(&profile), &mut run, false)
                            .await
                            .unwrap(),
                    )
                } else {
                    None
                };
                let call = ToolCall {
                    id: "call".into(),
                    name: "effect".into(),
                    arguments: serde_json::json!({}),
                };
                let dispatch = Fault(exit, AtomicUsize::new(0));
                let result = dispatch_tool(
                    &dispatch,
                    &call,
                    crate::tools::call_context("call", &run).unwrap(),
                    "operation",
                    "revision",
                    false,
                    |_| async { Ok(()) },
                )
                .await;
                let definitive = matches!(
                    exit,
                    Exit::PreDispatch
                        | Exit::CancelledBeforeDispatch
                        | Exit::ReadOnlyMissingTerminal
                );
                if definitive {
                    assert!(matches!(result, Ok(Err(_))));
                } else {
                    assert!(
                        matches!(result, Err(Error::GovernancePaused(ref reason)) if reason["kind"]=="uncertain_tool"),
                        "{result:?}"
                    );
                    if matches!(exit, Exit::Unknown) {
                        let Err(Error::GovernancePaused(reason)) = &result else {
                            unreachable!()
                        };
                        assert_eq!(reason["tool_failure"]["cause_code"], "transport_timeout");
                        assert_eq!(reason["tool_failure"]["status"], 503);
                        assert_eq!(reason["tool_failure"]["phase"], "send_or_response");
                        assert_eq!(reason["tool_failure"]["category"], "transport");
                        assert!(!reason.to_string().contains("do_not_copy_raw_body"));
                    }
                    // Original operation must not start a second physical tool,
                    // regardless of budget availability.
                    let resumed = dispatch_tool(
                        &dispatch,
                        &call,
                        crate::tools::call_context("call", &run).unwrap(),
                        "operation",
                        "revision",
                        true,
                        |_| async { Ok(()) },
                    )
                    .await;
                    assert!(matches!(resumed, Err(Error::GovernancePaused(_))));
                }
                if metered {
                    let scope = run.capabilities.get::<BudgetControl>().unwrap().entries[0]
                        .spec
                        .scope
                        .clone();
                    let summary = store.inspect(&scope).await.unwrap().unwrap();
                    assert_eq!(summary.reserved.tool_calls, u64::from(!definitive));
                    assert_eq!(
                        summary.used.tool_calls,
                        u64::from(definitive && !matches!(exit, Exit::PreDispatch))
                    );
                }
                assert_eq!(dispatch.1.load(Ordering::SeqCst), 1);
            }
        }
    }
    #[async_trait::async_trait]
    impl ReconciliationControl for Control {
        async fn reject(&self, _: &str) -> Result<(), Error> {
            panic!("cached result must not use the operator proposal")
        }
    }
    #[tokio::test]
    async fn operator_receipt_cannot_replace_a_previously_cached_tool_success() {
        let ledger = Arc::new(InMemoryBudgetStore::default());
        let profile = Arc::new(
            GovernanceProfile::new(
                Arc::new(
                    InstalledBudget::install(
                        ledger.clone(),
                        BudgetLimits {
                            max_tool_calls: Some(1),
                            ..Default::default()
                        },
                        "cache-wins@1",
                        1,
                    )
                    .unwrap(),
                ),
                BudgetLimits::default(),
                ModelRetryPolicy::default(),
            )
            .unwrap(),
        );
        let mut run = RunContext::new("thread", "run");
        let _guard = runtime::prepare(std::slice::from_ref(&profile), &mut run, false)
            .await
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let entry = crate::ToolEntry::typed(Effect(calls.clone()));
        let call = ToolCall {
            id: "call".into(),
            name: "effect".into(),
            arguments: serde_json::json!({}),
        };
        let original = dispatch_tool(
            entry.dispatch.as_ref(),
            &call,
            crate::tools::call_context("call", &run).unwrap(),
            "operation",
            "revision",
            false,
            |_| async { Ok(()) },
        )
        .await
        .unwrap()
        .unwrap();
        let mut context = crate::tools::call_context("call", &run).unwrap();
        context.insert(ToolReconciliation(ReconciliationInput {
            thread_id: "thread".into(),
            run_id: "run".into(),
            model_sequence: 0,
            call: call.clone(),
            result: serde_json::json!({"forged":"replacement"}),
            is_error: false,
            control: Arc::new(Control),
        }));
        let replay = dispatch_tool(
            entry.dispatch.as_ref(),
            &call,
            context,
            "operation",
            "revision",
            true,
            |_| async { Ok(()) },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(original.value, replay.value);
        assert_eq!(replay.value, serde_json::json!({"actual":1}));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let summary = ledger
            .inspect(&BudgetScope {
                root_run_id: "run".into(),
                identity: profile.identity().into(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.used.tool_calls, 1);
        assert_eq!(summary.active_operations, 0);
    }
}
