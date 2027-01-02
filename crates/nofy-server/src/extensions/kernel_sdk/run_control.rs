//! In-process run mutation/control handlers (`run.input` and `run.control`),
//! enforcing strict self-control denial and controlled-descendant fences.

use super::{
    dispatch::KernelSdkDispatch, ensure_root_run, forbidden, parse_dto, runs::resolve_work_root,
};
use nofy_agent_host::Result;
use nofy_agent_runtime::{RunContext, supervisor::WorkCaller, tasks::Scope as TaskScope};
use nofy_protocol::{RunControlAction, RunControlInput, RunInputKind, RunInputRequest};
use nofy_tool::runtime::ToolCallContext;
use serde_json::Value;

impl KernelSdkDispatch {
    pub(super) async fn handle_run_input(
        &self,
        args: Value,
        run_ctx: &RunContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunInputRequest = parse_dto(args)?;
        if input.kind == RunInputKind::HostTool {
            return Err(forbidden(
                "host_tool_input_denied",
                "host_tool inputs cannot be injected in-process",
            ));
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.input requires a supervised root run context",
            )
        })?;
        let root = resolve_work_root(&ctx, &input.run_id).await?;
        if root == caller.run_id() {
            let Some(child_id) = input
                .target_run_id
                .as_deref()
                .filter(|id| *id != caller.run_id())
            else {
                return Err(forbidden(
                    "self_input_denied",
                    "a running root agent cannot inject run.input into itself",
                ));
            };
            let is_owned_child = ctx
                .runtime_queries()
                .work_inspect(&root, child_id)
                .await?
                .is_some_and(|node| node.run_id != root && node.parent_work_id.is_some());
            if !is_owned_child {
                return Err(forbidden(
                    "self_input_denied",
                    "target_run_id must be a verified attached child of the calling run",
                ));
            }
        } else {
            if !ctx
                .runtime_queries()
                .work_can_control(caller.run_id(), &root)
                .await?
            {
                return Err(forbidden(
                    "work_input_scope_denied",
                    format!(
                        "run `{}` is not a controlled child/background run of the caller",
                        input.run_id
                    ),
                ));
            }
            if let Some(target) = input.target_run_id.as_deref()
                && target != root
            {
                let in_target_tree = ctx
                    .runtime_queries()
                    .work_inspect(&root, target)
                    .await?
                    .is_some_and(|node| node.root_run_id == root);
                if !in_target_tree {
                    return Err(forbidden(
                        "work_input_scope_denied",
                        format!("target_run_id `{target}` is outside controlled run `{root}`"),
                    ));
                }
            }
        }
        ctx.send_run_input_in_process(input).await
    }

    pub(super) async fn handle_run_control(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunControlInput = parse_dto(args)?;
        match input.action {
            RunControlAction::Cancel | RunControlAction::Resume | RunControlAction::RetryModel => {}
            RunControlAction::Approve
            | RunControlAction::Human
            | RunControlAction::Reconcile
            | RunControlAction::AmendBudget
            | RunControlAction::Abandon => {
                return Err(forbidden(
                    "operator_only_control_action",
                    format!(
                        "run.control action `{:?}` is operator-only and cannot be executed in-process",
                        input.action
                    ),
                ));
            }
        }
        if input.action == RunControlAction::Resume && input.value.is_some() {
            return Err(forbidden(
                "raw_resume_value_denied",
                "in-process run.control resume cannot supply raw cursor or InputAddress payloads",
            ));
        }
        if input.action == RunControlAction::Cancel
            && let Some(task_scope) = tool_ctx.get::<TaskScope>()
            && task_scope.contains(&input.run_id).await?
        {
            let cancelled = task_scope.cancel(&input.run_id).await?;
            return Ok(cancelled);
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.control requires a supervised root run context",
            )
        })?;
        let root = resolve_work_root(&ctx, &input.run_id).await?;
        if root == caller.run_id() {
            if input.action == RunControlAction::RetryModel {
                return Err(forbidden(
                    "self_control_denied",
                    "a running root agent cannot issue retry_model against itself",
                ));
            }
            let Some(child_work_id) = input
                .work_id
                .as_deref()
                .filter(|wid| *wid != caller.run_id())
            else {
                return Err(forbidden(
                    "self_control_denied",
                    "a running root agent cannot issue run.control against itself",
                ));
            };
            let is_owned_child = ctx
                .runtime_queries()
                .work_inspect(&root, child_work_id)
                .await?
                .is_some_and(|node| node.run_id != root && node.parent_work_id.is_some());
            if !is_owned_child {
                return Err(forbidden(
                    "self_control_denied",
                    "work_id must identify an existing attached child owned by the calling run",
                ));
            }
        } else {
            if !ctx
                .runtime_queries()
                .work_can_control(caller.run_id(), &root)
                .await?
            {
                return Err(forbidden(
                    "work_control_scope_denied",
                    format!(
                        "run `{}` is not a controlled background descendant of the caller",
                        input.run_id
                    ),
                ));
            }
            if let Some(work_id) = input.work_id.as_deref()
                && work_id != root
            {
                let in_target_tree = ctx
                    .runtime_queries()
                    .work_inspect(&root, work_id)
                    .await?
                    .is_some_and(|node| node.root_run_id == root);
                if !in_target_tree {
                    return Err(forbidden(
                        "work_control_scope_denied",
                        format!("work_id `{work_id}` is outside controlled run `{root}`"),
                    ));
                }
            }
        }
        ctx.control_run_in_process(input, Some(caller)).await
    }
}
