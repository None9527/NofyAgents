//! Pure evaluation helpers: deterministic run/thread IDs, suite/fixture/model digests,
//! workspace rebinding, auto-approval matching, and release loading.

use super::*;

pub fn document_uses_resources(
    ctx: &KernelContext,
    document: &nofy_agent_runtime::system::SystemDocument,
) -> bool {
    document_has_resources(document, ctx.registry())
}

pub(super) fn is_permanent_task_error(err: &EvalError) -> bool {
    match err {
        EvalError::Invalid(_)
        | EvalError::NotFound(_)
        | EvalError::Conflict(_)
        | EvalError::VerifierTamper(_)
        | EvalError::IsolationUnavailable(_) => true,
        EvalError::Runtime(err) => {
            !err.transient_storage_failure()
                && !matches!(err, nofy_agent_runtime::Error::Storage(failure)
                if failure.kind == nofy_agent_runtime::StorageFailureKind::CommitUnknown)
                && !matches!(
                    err,
                    nofy_agent_runtime::Error::PolicyEvaluation {
                        safe_to_retry: true,
                        ..
                    }
                )
        }
        EvalError::Control(ctrl) => !matches!(
            ctrl,
            ControlError::Busy | ControlError::Storage(_) | ControlError::CommitUncertain(_)
        ),
        EvalError::Storage(_)
        | EvalError::Unavailable(_)
        | EvalError::Host(_)
        | EvalError::Cancelled => false,
    }
}

pub(super) async fn validate_cases_eager(cases: &[EvalCaseSpec], state_dir: &Path) -> Result<()> {
    let fixtures: Vec<crate::spec::WorkspaceFixture> =
        cases.iter().filter_map(|c| c.workspace.clone()).collect();
    let verifiers: Vec<crate::spec::SandboxVerifierSpec> =
        cases.iter().filter_map(|c| c.verifier.clone()).collect();
    if fixtures.is_empty() && verifiers.is_empty() {
        return Ok(());
    }
    let private_root = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        for fixture in &fixtures {
            validate_workspace_fixture_eager(fixture)?;
        }
        for verifier in &verifiers {
            validate_verifier_paths_eager(verifier, &private_root)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| EvalError::Unavailable(format!("case validation task failed: {e}")))?
}

pub(super) fn derive_inline_eval_id(gate_id: &str) -> String {
    let candidate = format!("eval-for-{gate_id}");
    if candidate.len() <= 128 {
        candidate
    } else {
        format!("eval-g-{}", short_sha256(&[gate_id]))
    }
}

pub(super) fn baseline_results_cacheable(results: &BTreeMap<String, CaseExecutionResult>) -> bool {
    !results.is_empty()
        && results.values().all(|r| {
            // A completed business-negative result can be a useful baseline.
            // A technical failure, retained run or unobserved usage cannot.
            // Do not cache a temporarily broken provider as model weakness.
            let no_model_activity = r.model_start_count == Some(0)
                && r.model_usage_event_count == Some(0)
                && r.metrics.total_confirmed_tokens == 0;
            r.status == "completed"
                && (r.usage_evidence_complete || no_model_activity)
                && !r.upstream_fault
                && matches!(
                    r.failure_class,
                    None | Some(
                        FailureClass::AssertionFailed
                            | FailureClass::VerifierFailed
                            | FailureClass::VerifierTamperRejected
                    )
                )
                && r.verifier.as_ref().is_none_or(|verifier| {
                    !verifier.isolation_unavailable
                        && (verifier.exit_code.is_some() || !verifier.tampered_paths.is_empty())
                })
        })
}

pub(super) async fn cancel_managed_run(
    ctx: &KernelContext,
    run_id: &str,
    command_id: &str,
) -> Result<()> {
    let Some(record) = ctx.history().execution_record(run_id).await? else {
        let _ = ctx.supervisor().cancel_submitted(run_id).await;
        ctx.wake().notify_one();
        return Ok(());
    };
    let address = InputAddress {
        root_run_id: run_id.to_owned(),
        run_id: run_id.to_owned(),
        thread_id: record.thread_id,
        agent: record.snapshot.name().into(),
    };
    ctx.runtime().cancel(&address, command_id).await?;
    ctx.wake().notify_one();
    Ok(())
}

pub(super) async fn load_release_for_system(
    ctx: &KernelContext,
    system: &str,
    release: &str,
) -> Result<SystemBundle> {
    let bundle = ctx.control().export(release).await?;
    if bundle.document.name != system {
        return Err(EvalError::Invalid(format!(
            "release `{release}` belongs to system `{}`, not `{system}`",
            bundle.document.name
        )));
    }
    Ok(bundle)
}

pub(super) async fn current_active_release(
    ctx: &KernelContext,
    system: &str,
) -> Result<Option<nofy_agent_runtime::control::Activation>> {
    Ok(ctx
        .control()
        .inspect()
        .await?
        .and_then(|v| v.data.active.get(system).cloned()))
}

pub(super) async fn compile_bundle(
    ctx: &KernelContext,
    bundle: SystemBundle,
) -> Result<CompiledSystem> {
    let registry = ctx.registry().clone();
    tokio::task::spawn_blocking(move || bundle.restore(&registry))
        .await
        .map_err(|e| EvalError::Unavailable(format!("compile release task failed: {e}")))?
        .map_err(EvalError::Runtime)
}

pub(super) fn diagnosis_for_record(record: &EvalRunRecord) -> Result<EvalDiagnosis> {
    if let Some(diag) = &record.diagnosis {
        return diag.clone().compact_to_budget();
    }
    let stage = match record.stage.as_str() {
        "policy_check" => EvalStage::PolicyCheck,
        "evaluating" => EvalStage::Evaluating,
        "guard_check" => EvalStage::GuardCheck,
        "completed" => EvalStage::Completed,
        _ => EvalStage::Queued,
    };
    EvalDiagnosis::pending(
        record.eval_id.clone(),
        stage,
        EvalSubject {
            system: record.system.clone(),
            program: record.program.clone(),
            candidate_release: record.candidate_release.clone(),
            baseline_release: record.baseline_release.clone(),
            changed_modules: Vec::new(),
        },
        record.request.cases.len(),
    )
    .compact_to_budget()
}

pub(super) fn substitute_workspace_value(value: &Value, workspace_path: Option<&str>) -> Value {
    let Some(ws) = workspace_path else {
        return value.clone();
    };
    match value {
        Value::String(s) => Value::String(s.replace("{{workspace}}", ws)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_workspace_value(item, Some(ws)))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute_workspace_value(v, Some(ws))))
                .collect(),
        ),
        other => other.clone(),
    }
}

pub(super) fn deterministic_case_run_id_attempt(
    eval_id: &str,
    arm: &str,
    case_id: &str,
    attempt: u32,
) -> String {
    let hash = if attempt == 0 {
        short_sha256(&[eval_id, arm, case_id])
    } else {
        let attempt_str = attempt.to_string();
        short_sha256(&[eval_id, arm, case_id, &attempt_str])
    };
    format!("eval-{arm}-{hash}")
}

pub(super) fn deterministic_case_thread_id_attempt(
    eval_id: &str,
    arm: &str,
    case_id: &str,
    attempt: u32,
) -> String {
    let hash = if attempt == 0 {
        short_sha256(&[eval_id, arm, case_id, "thread"])
    } else {
        let attempt_str = attempt.to_string();
        short_sha256(&[eval_id, arm, case_id, "thread", &attempt_str])
    };
    format!("eval-t-{arm}-{hash}")
}

pub(super) fn short_sha256(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let hex = format!("{:x}", hasher.finalize());
    hex.get(..24).unwrap_or(&hex).to_owned()
}

pub(super) async fn lookup_locked_score(
    parent_state: &Path,
    evidence: &crate::CaseEvidenceLocation,
    case_id: &str,
) -> Result<Option<CaseExecutionResult>> {
    let root = parent_state.to_owned();
    let evidence = evidence.clone();
    let case_id = case_id.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::case_host::admission_intent::lookup_independent_score(&root, &evidence, &case_id)
    })
    .await
    .map_err(|e| EvalError::Unavailable(format!("independent score lookup task: {e}")))?
}

pub(super) fn extract_leaf_approval_request(reason: &Value) -> Option<ApprovalRequest> {
    let mut cursor = reason;
    for _ in 0..32 {
        match cursor.get("kind").and_then(Value::as_str)? {
            "approval" => {
                let req_val = cursor.get("request")?;
                return serde_json::from_value::<ApprovalRequest>(req_val.clone()).ok();
            }
            "child_paused" | "hook_workflow_paused" => {
                cursor = cursor.get("reason")?;
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn approval_requests_match(a: &ApprovalRequest, b: &ApprovalRequest) -> bool {
    a.run_id == b.run_id
        && a.thread_id == b.thread_id
        && a.step == b.step
        && a.policy_id == b.policy_id
        && a.call == b.call
}

pub(super) async fn try_auto_approve_paused_run(
    ctx: &KernelContext,
    eval_id: &str,
    run_id: &str,
    execution: &ExecutionRecord,
    approved_ids: &mut BTreeSet<String>,
) -> Result<PausedRunDecision> {
    let Some(RunOutcome::Paused { reason, .. }) = execution.outcome.as_ref() else {
        return Ok(PausedRunDecision::Settle(None));
    };

    // Inspect the canonical recovery view (including `human_gates`) BEFORE taking any action.
    let recovery = ctx.inspect_run(run_id, RunInspectView::Recovery).await?;
    let has_human_gates = recovery
        .get("human_gates")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    if has_human_gates {
        return Ok(PausedRunDecision::Settle(Some(
            "run paused on human input gate (hum_*); human gates are never auto-approved".into(),
        )));
    }

    let Some(leaf_request) = extract_leaf_approval_request(reason) else {
        return Ok(PausedRunDecision::Settle(Some(
            "run paused on non-approval gate; only apr_* effect approvals are auto-approved".into(),
        )));
    };

    let children = ctx.history().children(run_id).await?;
    let Some(recovery_mode) =
        approval_recovery::recognize(&recovery, execution, &children, &leaf_request, reason)
    else {
        return Ok(PausedRunDecision::Settle(Some(
            "run paused awaiting model retry or reconciliation; not auto-approved".into(),
        )));
    };
    let mut owned_run_ids: BTreeSet<String> = BTreeSet::from([run_id.to_owned()]);
    for child in &children {
        if child.root_run_id == run_id {
            owned_run_ids.insert(child.run_id.clone());
        }
    }
    if !owned_run_ids.contains(&leaf_request.run_id) {
        return Ok(PausedRunDecision::Settle(Some(
            "paused approval target is outside this eval-owned run tree".into(),
        )));
    }

    let mut pending_apr_ids = Vec::new();
    if let Some(items) = recovery.get("approvals").and_then(Value::as_array) {
        for item in items {
            let Some(apr_id) = item.get("approval_id").and_then(Value::as_str) else {
                return Ok(PausedRunDecision::Settle(Some(
                    "malformed pending approval entry in recovery view".into(),
                )));
            };
            let Some(target_run) = item.get("run_id").and_then(Value::as_str) else {
                return Ok(PausedRunDecision::Settle(Some(
                    "malformed pending approval run_id in recovery view".into(),
                )));
            };
            if !apr_id.starts_with("apr_") || !owned_run_ids.contains(target_run) {
                return Ok(PausedRunDecision::Settle(Some(
                    "pending approval entry is not an owned apr_* effect approval".into(),
                )));
            }
            if recovery_mode == approval_recovery::ApprovalRecovery::DirectWorkflow
                && !serde_json::from_value::<ApprovalRequest>(item.clone())
                    .is_ok_and(|pending| approval_requests_match(&pending, &leaf_request))
            {
                return Ok(PausedRunDecision::Settle(Some(
                    "workflow approval continuation contains an unrelated approval".into(),
                )));
            }
            pending_apr_ids.push(apr_id.to_owned());
        }
    }

    if !pending_apr_ids.is_empty() {
        // Count persisted decisions across the run tree so restart recovery cannot
        // exceed the per-case `MAX_AUTO_APPROVAL_STEPS` bound.
        let mut recorded_allowed = 0usize;
        for owned in &owned_run_ids {
            for (_, decision, _, _) in ctx.runtime_queries().recorded_approvals(owned).await? {
                if decision == Some(true) {
                    recorded_allowed = recorded_allowed.saturating_add(1);
                }
            }
        }
        let mut total_approved = approved_ids.len().max(recorded_allowed);

        for apr_id in pending_apr_ids {
            if !approved_ids.contains(&apr_id) {
                if total_approved >= MAX_AUTO_APPROVAL_STEPS {
                    return Ok(PausedRunDecision::Settle(Some(format!(
                        "auto-approval limit reached ({MAX_AUTO_APPROVAL_STEPS} steps) for run `{run_id}`"
                    ))));
                }
                let idempotency_key =
                    format!("eval-apr-{}", short_sha256(&[eval_id, run_id, &apr_id]));
                let control_input = RunControlInput {
                    run_id: run_id.to_owned(),
                    action: RunControlAction::Approve,
                    work_id: None,
                    approval_id: Some(apr_id.clone()),
                    allow: Some(true),
                    continue_run: Some(true),
                    scope: Some(ApprovalScopeDto::Once),
                    gate_id: None,
                    ticket_id: None,
                    value: None,
                    reconcile_kind: None,
                    receipt: None,
                    limits: None,
                    profile_identity: None,
                    reason: None,
                    acknowledge_unresolved: None,
                    expected_revision: None,
                    idempotency_key: Some(idempotency_key),
                };
                match ctx.control_run_in_process(control_input, None).await {
                    Ok(_) => {
                        approved_ids.insert(apr_id);
                        total_approved = total_approved.saturating_add(1);
                    }
                    Err(err) => {
                        if ctx
                            .runtime_queries()
                            .managed_run(run_id)
                            .await?
                            .is_some_and(|m| m.status != JobStatus::Waiting)
                        {
                            return Ok(PausedRunDecision::ContinueWaiting);
                        }
                        return Ok(PausedRunDecision::Settle(Some(format!(
                            "auto-approval control action failed: {err}"
                        ))));
                    }
                }
            }
        }
        ctx.wake().notify_one();
        return Ok(PausedRunDecision::ContinueWaiting);
    }

    // No pending approvals remain: check whether the pause's leaf approval was already
    // granted with continuation so we keep waiting while the worker claims and resumes it.
    let recorded = ctx
        .runtime_queries()
        .recorded_approvals(&leaf_request.run_id)
        .await?;
    let continuation_in_flight = recorded.iter().any(|(req, decision, _, continue_root)| {
        *decision == Some(true)
            && continue_root.as_deref() == Some(run_id)
            && approval_requests_match(req, &leaf_request)
    });
    if continuation_in_flight {
        ctx.wake().notify_one();
        return Ok(PausedRunDecision::ContinueWaiting);
    }

    Ok(PausedRunDecision::Settle(None))
}

pub(super) async fn rebind_compiled_workspace(
    ctx: &KernelContext,
    compiled: &CompiledSystem,
    ws_root: &str,
) -> Result<Option<CompiledSystem>> {
    let mut rebound_doc = compiled.bundle.document.clone();
    if !rebind_document_workspace(&mut rebound_doc, ws_root)? {
        return Ok(None);
    }
    let registry = ctx.registry().clone();
    let rebound = tokio::task::spawn_blocking(move || {
        nofy_agent_runtime::system::compile_system(rebound_doc, &registry)
    })
    .await
    .map_err(|e| EvalError::Unavailable(format!("rebind workspace compile task failed: {e}")))?
    .map_err(EvalError::Runtime)?;
    Ok(Some(rebound))
}

pub fn rebind_document_workspace(document: &mut SystemDocument, ws_root: &str) -> Result<bool> {
    let mut count = 0usize;
    let mut changed = false;
    for module in &mut document.modules {
        if rebind_module_workspace(module, ws_root, 0, &mut count)? {
            changed = true;
        }
    }
    for program in document.programs.values_mut() {
        if let ProgramDefinition::Workflow { document, .. } = program {
            for module in &mut document.modules {
                if rebind_module_workspace(module, ws_root, 0, &mut count)? {
                    changed = true;
                }
            }
        }
    }
    Ok(changed)
}

fn rebind_module_workspace(
    module: &mut ModuleDefinition,
    ws_root: &str,
    depth: usize,
    count: &mut usize,
) -> Result<bool> {
    *count = count.saturating_add(1);
    if *count > 4096 {
        return Err(EvalError::Invalid(
            "system exceeds 4096 modules during workspace rebinding".into(),
        ));
    }
    let mut changed = false;
    match module.factory.as_str() {
        "resource.directory" => {
            if let Some(obj) = module.config.as_object_mut() {
                obj.insert("path".into(), Value::String(ws_root.to_owned()));
                changed = true;
            }
        }
        "binding.cwd" | "resource.scope_program" => {
            if let Some(obj) = module.config.as_object_mut() {
                obj.insert("cwd".into(), Value::String(ws_root.to_owned()));
                changed = true;
            }
        }
        "resource.workflow" => {
            if depth >= 16 {
                return Err(EvalError::Invalid(
                    "nested workflow resources exceed 16 during workspace rebinding".into(),
                ));
            }
            if let Some(modules) = module
                .config
                .get_mut("document")
                .and_then(Value::as_object_mut)
                .and_then(|doc| doc.get_mut("modules"))
                .and_then(Value::as_array_mut)
            {
                for raw in modules {
                    let mut child: ModuleDefinition =
                        serde_json::from_value(raw.clone()).map_err(|e| {
                            EvalError::Invalid(format!("invalid nested workflow module: {e}"))
                        })?;
                    if rebind_module_workspace(&mut child, ws_root, depth.saturating_add(1), count)?
                    {
                        *raw = serde_json::to_value(child).map_err(|e| {
                            EvalError::Unavailable(format!(
                                "serialize rebound nested workflow module: {e}"
                            ))
                        })?;
                        changed = true;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(changed)
}

pub fn compute_suite_digest(
    cases: &[EvalCaseSpec],
    default_timeout_ms: u64,
    default_approval_policy: EvalApprovalPolicy,
) -> Result<String> {
    let projected: Vec<Value> = cases
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "tags": c.tags,
                "input": c.input,
                "parameters": c.parameters,
                "assertions": c.assertions,
                "verifier": c.verifier,
                "effective_timeout_ms": c.timeout_ms.unwrap_or(default_timeout_ms),
                "effective_approval_policy": c.approval_policy.unwrap_or(default_approval_policy),
            })
        })
        .collect();
    Ok(content_digest(&projected)?)
}

pub fn compute_fixture_digest(cases: &[EvalCaseSpec]) -> Result<String> {
    let projected: BTreeMap<&str, &Option<crate::spec::WorkspaceFixture>> = cases
        .iter()
        .map(|c| (c.id.as_str(), &c.workspace))
        .collect();
    Ok(content_digest(&projected)?)
}

pub fn compute_model_identity(bundle: &SystemBundle, program: &str) -> Result<String> {
    let prog_digest = bundle
        .lock
        .programs
        .get(program)
        .map(|p| p.composition_digest.clone())
        .unwrap_or_default();
    let model_modules: Vec<Value> = bundle
        .lock
        .modules
        .iter()
        .filter(|m| {
            m.factory.kind == ModuleKind::Model || m.definition.factory.starts_with("model.")
        })
        .map(|m| {
            json!({
                "reference": m.definition.reference,
                "factory": m.definition.factory,
                "revision": m.factory.revision,
                "config": m.definition.config,
            })
        })
        .collect();
    Ok(content_digest(&json!({
        "program_composition": prog_digest,
        "models": model_modules,
    }))?)
}

pub fn compute_baseline_cache_key(
    baseline_release: &str,
    program: &str,
    suite_digest: &str,
    fixture_digest: &str,
    model_identity: &str,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        "nofy.eval.baseline_cache/v3",
        &crate::diagnosis::SCORING_VERSION.to_string(),
        baseline_release,
        program,
        suite_digest,
        fixture_digest,
        model_identity,
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}
