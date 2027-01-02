//! In-process run launch and observation handlers (`run.start`, `run.list`,
//! `run.inspect`, `run.wait`) with session/run lineage and target fences.

use super::{dispatch::KernelSdkDispatch, ensure_root_run, forbidden, parse_dto};
use nofy_agent_host::{
    HostError, Result,
    extension::{KernelContext, structured_error},
};
use nofy_agent_runtime::{
    RunContext,
    supervisor::WorkCaller,
    system::{ProgramDefinition, SystemBundle},
    tasks::Scope as TaskScope,
};
use nofy_protocol::{
    ErrorCode, ExactU64, RunInspectInput, RunListInput, RunScope, RunStartInput, RunWaitInput,
};
use nofy_tool::runtime::ToolCallContext;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn append_attached_page(listed: &mut Value, mut page: Value) -> Result<()> {
    let object = listed
        .as_object_mut()
        .ok_or_else(|| HostError::Unavailable("run list must be an object".into()))?;
    let fields = page
        .as_object_mut()
        .ok_or_else(|| HostError::Unavailable("attached task page must be an object".into()))?;
    let tasks = fields
        .remove("tasks")
        .filter(Value::is_array)
        .ok_or_else(|| HostError::Unavailable("attached task page missing descriptors".into()))?;
    let more = fields
        .get("has_more")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            HostError::Unavailable("attached task page missing continuation status".into())
        })?;
    let next = match (more, fields.get("next_cursor")) {
        (true, Some(cursor)) => Some(cursor.as_u64().filter(|cursor| *cursor != 0).ok_or_else(
            || HostError::Unavailable("attached task page missing continuation cursor".into()),
        )?),
        (false, Some(Value::Null) | None) => None,
        _ => {
            return Err(HostError::Unavailable(
                "attached task page continuation disagrees".into(),
            ));
        }
    };
    object.insert("attached_tasks".into(), tasks);
    object.insert("attached_has_more".into(), json!(more));
    if let Some(cursor) = next {
        object.insert(
            "attached_next_cursor".into(),
            json!(format!("attached-v1:{cursor}")),
        );
    }
    Ok(())
}

pub(super) async fn resolve_work_root(ctx: &KernelContext, target_id: &str) -> Result<String> {
    match ctx.runtime_queries().locate_work(target_id).await? {
        Some(found) => Ok(found),
        None => Ok(ctx.runtime_queries().work_root_run(target_id).await?),
    }
}

async fn verify_run_lineage(
    ctx: &KernelContext,
    caller: &WorkCaller,
    target_id: &str,
) -> Result<String> {
    let root = resolve_work_root(ctx, target_id).await?;
    if !ctx
        .runtime_queries()
        .work_scope_allows(caller.run_id(), &root)
        .await?
    {
        return Err(forbidden(
            "run_lineage_denied",
            format!("run `{target_id}` is outside the current session/run lineage"),
        ));
    }
    Ok(root)
}

fn program_kind(bundle: &SystemBundle, program: &str) -> Option<&'static str> {
    match bundle.document.programs.get(program)? {
        ProgramDefinition::Agent { .. } => Some("agent"),
        ProgramDefinition::Workflow { .. } => Some("workflow"),
        ProgramDefinition::Tool { .. } | ProgramDefinition::Event { .. } => None,
    }
}

impl KernelSdkDispatch {
    pub(super) async fn handle_run_start(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunStartInput = parse_dto(args)?;
        let scope = input.scope.unwrap_or_default();
        match scope {
            RunScope::Standalone => Err(forbidden(
                "standalone_forbidden",
                "in-process kernel SDK cannot start standalone runs; use scope \"attached\" or \"background\"",
            )),
            RunScope::Attached => self.start_attached_run(input, tool_ctx).await,
            RunScope::Background => self.start_background_run(input, run_ctx, tool_ctx).await,
        }
    }

    async fn start_attached_run(
        &self,
        input: RunStartInput,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        let tool = input
            .tool
            .as_deref()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                HostError::Invalid("run.start with scope=\"attached\" requires `tool`".into())
            })?;
        if !self
            .policy
            .attached_targets
            .iter()
            .any(|allowed| allowed == tool)
        {
            return Err(forbidden(
                "attached_target_denied",
                format!("attached target tool `{tool}` is not authorized in attached_targets"),
            ));
        }
        let task_scope = tool_ctx
            .get::<TaskScope>()
            .ok_or_else(|| HostError::Unavailable("attached task scope is unavailable".into()))?;
        let target = task_scope.drivers().get(tool).ok_or_else(|| {
            forbidden(
                "attached_driver_unavailable",
                format!("attached target tool `{tool}` is not a resumable driver in this run"),
            )
        })?;
        let task_id = input
            .run_id
            .as_deref()
            .or(input.idempotency_key.as_deref())
            .unwrap_or(tool_ctx.call_id.as_str());
        let arguments = input.arguments.map(|v| v.0).unwrap_or_else(|| json!({}));
        if let Err(error) = nofy_agent_runtime::settings::validate_json_value(
            &target.definition.function.parameters,
            &arguments,
        ) {
            return Err(structured_error(
                ErrorCode::Invalid,
                format!("invalid tool arguments: arguments for attached target {tool}: {error}"),
                json!({"field":"arguments","target":tool,"expected":target.definition.function.parameters}),
            ));
        }
        let mut launched = task_scope.spawn(task_id, tool, arguments, tool_ctx).await?;
        if let Some(obj) = launched.as_object_mut() {
            obj.insert("scope".into(), json!("attached"));
            obj.entry("run_id".to_owned())
                .or_insert_with(|| json!(task_id));
        }
        Ok(launched)
    }

    async fn start_background_run(
        &self,
        input: RunStartInput,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "background runs require a supervised root run context",
            )
        })?;
        let caller_session = ctx.runtime_queries().work_session(caller.run_id()).await?;
        if let Some(explicit_session) = input.session_id.as_deref()
            && caller_session.as_deref() != Some(explicit_session)
        {
            return Err(forbidden(
                "cross_session_denied",
                "background run cannot target a different session_id",
            ));
        }
        let session_id = caller_session.ok_or_else(|| {
            HostError::Invalid("background runs require a session-scoped parent run".into())
        })?;
        let managed = ctx
            .runtime_queries()
            .managed_run(caller.run_id())
            .await?
            .ok_or(HostError::NotFound)?;

        let program = input
            .program
            .as_deref()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                HostError::Invalid("run.start with scope=\"background\" requires `program`".into())
            })?;
        let target_system = input
            .system
            .as_deref()
            .unwrap_or(managed.request.system.as_str());
        let target_release = input
            .release
            .as_deref()
            .unwrap_or(managed.request.release.as_str());

        let authorized = self.policy.background_targets.iter().any(|target| {
            target.matches(
                &managed.request.system,
                &managed.request.release,
                target_system,
                target_release,
                program,
            )
        });
        if !authorized {
            return Err(forbidden(
                "background_target_denied",
                format!(
                    "background target ({target_system}, {target_release}, {program}) is not authorized in background_targets"
                ),
            ));
        }
        if target_system == managed.request.system
            && target_release == managed.request.release
            && program == managed.request.program
        {
            return Err(forbidden(
                "self_background_target_denied",
                "a program cannot launch itself as a background target in the same release",
            ));
        }

        let bundle = ctx.control().export(target_release).await?;
        if bundle.document.name != target_system {
            return Err(forbidden(
                "background_target_system_mismatch",
                "target release does not belong to target system",
            ));
        }
        if program_kind(&bundle, program).is_none() {
            return Err(forbidden(
                "background_target_unsupported_kind",
                "background targets must be agent or workflow programs",
            ));
        }

        let registry = ctx.registry().clone();
        let system = tokio::task::spawn_blocking(move || bundle.restore(&registry))
            .await
            .map_err(|err| HostError::Unavailable(err.to_string()))??;
        let compiled = system.program(program)?;
        let _leases = ctx.admit_program(compiled).await?;

        let inherited_approval_mode = managed.request.approval_mode.and_then(|mode| {
            serde_json::to_value(mode)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
        });
        if let Some(requested_raw) = input.approval_mode.as_deref() {
            let parsed_requested = serde_json::from_value::<
                nofy_agent_runtime::supervisor::ApprovalMode,
            >(Value::String(requested_raw.to_owned()))
            .ok();
            if parsed_requested.is_none() || parsed_requested != managed.request.approval_mode {
                return Err(forbidden(
                    "approval_mode_override_denied",
                    "in-process run.start cannot override or weaken approval_mode",
                ));
            }
        }
        let scoped_input = RunStartInput {
            scope: Some(RunScope::Background),
            system: Some(target_system.to_owned()),
            release: Some(target_release.to_owned()),
            program: Some(program.to_owned()),
            session_id: Some(session_id.clone()),
            tool: None,
            arguments: None,
            text: input.text,
            attachments: input.attachments,
            parameters: input.parameters,
            run_id: input.run_id,
            thread_id: input.thread_id,
            approval_mode: inherited_approval_mode,
            idempotency_key: input
                .idempotency_key
                .or_else(|| Some(tool_ctx.call_id.as_str().to_owned())),
        };
        let parent_run_id = caller.run_id().to_owned();
        ctx.start_run_in_process(
            scoped_input,
            Some(session_id),
            Some(parent_run_id),
            Some(caller),
        )
        .await
    }

    pub(super) async fn handle_run_list(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let mut input: RunListInput = parse_dto(args)?;
        if input.targets == Some(true) {
            return self.list_authorized_targets(run_ctx, tool_ctx).await;
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.list requires a supervised root run context",
            )
        })?;
        let own_session = ctx.runtime_queries().work_session(caller.run_id()).await?;
        if let Some(explicit_session) = input.session_id.as_deref()
            && own_session.as_deref() != Some(explicit_session)
        {
            return Err(forbidden(
                "cross_session_denied",
                "run.list cannot inspect another session_id",
            ));
        }
        if let Some(target_run) = input.run_id.as_deref() {
            verify_run_lineage(&ctx, &caller, target_run).await?;
        } else if input.session_id.is_none() {
            if let Some(session_id) = own_session {
                input.session_id = Some(session_id);
            } else {
                input.run_id = Some(caller.run_id().to_owned());
            }
        }
        // Reuse the existing opaque cursor field. Attached task pages are
        // independent of the Host work-tree cursor and belong to this caller.
        let attached_after = input
            .after
            .as_deref()
            .and_then(|cursor| cursor.strip_prefix("attached-v1:"));
        let attached_limit = usize::try_from(input.limit.unwrap_or(64))
            .map_err(|_| HostError::Invalid("invalid attached task page limit".into()))?;
        if let Some(cursor) = attached_after {
            let after = ExactU64::parse_canonical(cursor)
                .map(ExactU64::value)
                .map_err(|_| HostError::Invalid("invalid attached task cursor".into()))?;
            let scope = tool_ctx.get::<TaskScope>().ok_or_else(|| {
                HostError::Invalid("attached task cursor requires the original task scope".into())
            })?;
            let mut listed = json!({});
            let page = scope.list_page(after, attached_limit).await?;
            append_attached_page(&mut listed, page)?;
            return Ok(listed);
        }
        let mut listed = ctx.list_runs_in_process(input).await?;
        if let Some(task_scope) = tool_ctx.get::<TaskScope>() {
            let page = task_scope.list_page(0, attached_limit).await?;
            append_attached_page(&mut listed, page)?;
        }
        Ok(listed)
    }

    async fn list_authorized_targets(
        &self,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        let mut attached = Vec::new();
        if let Some(task_scope) = tool_ctx.get::<TaskScope>() {
            let drivers = task_scope.drivers();
            for name in &self.policy.attached_targets {
                if let Some(entry) = drivers.get(name) {
                    attached.push(json!({
                        "tool": entry.definition.function.name,
                        "description": entry.definition.function.description,
                        "input_schema": entry.definition.function.parameters,
                    }));
                }
            }
        }

        let mut session_id: Option<String> = None;
        let mut background = Vec::new();
        if let Ok(ctx) = self.service.upgrade_context()
            && let Some(caller) = WorkCaller::from_context(run_ctx)
        {
            session_id = ctx.runtime_queries().work_session(caller.run_id()).await?;
            let managed = ctx.runtime_queries().managed_run(caller.run_id()).await?;
            let mut bundles: BTreeMap<String, SystemBundle> = BTreeMap::new();
            for target in &self.policy.background_targets {
                let target_system = match (target.system(), managed.as_ref()) {
                    (Some(sys), _) => sys,
                    (None, Some(m)) => m.request.system.as_str(),
                    (None, None) => continue,
                };
                let target_release = match (target.release(), managed.as_ref()) {
                    (Some(rel), _) => rel,
                    (None, Some(m)) => m.request.release.as_str(),
                    (None, None) => continue,
                };
                if let Some(m) = managed.as_ref()
                    && target_system == m.request.system
                    && target_release == m.request.release
                    && target.program() == m.request.program
                {
                    continue;
                }
                if !bundles.contains_key(target_release)
                    && let Ok(bundle) = ctx.control().export(target_release).await
                {
                    bundles.insert(target_release.to_owned(), bundle);
                }
                let Some(bundle) = bundles.get(target_release) else {
                    continue;
                };
                if bundle.document.name != target_system {
                    continue;
                }
                let Some(kind) = program_kind(bundle, target.program()) else {
                    continue;
                };
                let parameters_schema =
                    if let Some(ProgramDefinition::Workflow { document, .. }) =
                        bundle.document.programs.get(target.program())
                    {
                        document
                            .workflows
                            .iter()
                            .find(|spec| spec.reference == document.entry)
                            .map(|spec| &spec.input_schema)
                    } else {
                        None
                    };
                background.push(json!({
                    "system": target_system,
                    "release": target_release,
                    "program": target.program(),
                    "kind": kind,
                    "accepts_message": kind == "agent",
                    "parameters_schema": parameters_schema,
                }));
            }
        }

        Ok(json!({
            "session_id": session_id,
            "background": background,
            "attached": attached,
        }))
    }

    pub(super) async fn handle_run_inspect(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunInspectInput = parse_dto(args)?;
        if let Some(task_scope) = tool_ctx.get::<TaskScope>()
            && task_scope.contains(&input.run_id).await?
        {
            return Ok(task_scope.read(Some(&input.run_id), 0).await?);
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.inspect requires a supervised root run context",
            )
        })?;
        verify_run_lineage(&ctx, &caller, &input.run_id).await?;
        ctx.inspect_run(&input.run_id, input.view.unwrap_or_default())
            .await
    }

    pub(super) async fn handle_run_wait(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let mut input: RunWaitInput = parse_dto(args)?;
        if let Some(target_run) = input.run_id.as_deref()
            && target_run != "_"
            && let Some(task_scope) = tool_ctx.get::<TaskScope>()
            && task_scope.contains(target_run).await?
        {
            let waited = task_scope
                .read(Some(target_run), input.timeout_ms.unwrap_or(0))
                .await?;
            return Ok(waited);
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.wait requires a supervised root run context",
            )
        })?;
        let own_session = ctx.runtime_queries().work_session(caller.run_id()).await?;
        if let Some(explicit_session) = input.session_id.as_deref()
            && own_session.as_deref() != Some(explicit_session)
        {
            return Err(forbidden(
                "cross_session_denied",
                "run.wait cannot observe another session_id",
            ));
        }
        if let Some(target_run) = input.run_id.as_deref()
            && target_run != "_"
        {
            verify_run_lineage(&ctx, &caller, target_run).await?;
        } else if input.session_id.is_none() {
            if let Some(session_id) = own_session {
                input.session_id = Some(session_id);
            } else {
                input.run_id = Some(caller.run_id().to_owned());
            }
        }
        ctx.wait_run_in_process(input).await
    }
}
