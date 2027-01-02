//! Single evaluation case execution, isolated case-host dispatch, observation scoring, and managed run polling.

use super::*;

pub(super) struct CaseRunOptions<'a> {
    pub(super) default_timeout_ms: u64,
    pub(super) approval_policy: EvalApprovalPolicy,
    pub(super) gate_id: Option<&'a str>,
    pub(super) case_host: Option<&'a str>,
}

pub(super) struct CaseRunObservation {
    execution_record_digest: Option<String>,
    run_id: String,
    trace: ExtractedTrace,
    timed_out: bool,
    pause_hint: Option<String>,
    temporary_workspace: Option<PreparedWorkspace>,
}

pub(super) struct WaitRunOutcome {
    execution: Option<ExecutionRecord>,
    timed_out: bool,
    pause_hint: Option<String>,
}

pub(super) enum PausedRunDecision {
    Settle(Option<String>),
    ContinueWaiting,
}

impl EvalEngine {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_single_case(
        &self,
        parent: &KernelContext,
        eval_id: &str,
        arm: &str,
        bundle: &SystemBundle,
        shared: Option<&CompiledSystem>,
        program: &str,
        case: &EvalCaseSpec,
        options: CaseRunOptions<'_>,
        shutdown: &CancellationToken,
    ) -> Result<LockedCaseEvaluation> {
        if let Some(profile) = options.case_host {
            let provider = self.case_host_provider(profile)?;
            let ceiling = provider.native_budget_ceiling();
            let timeout_ms = case.timeout_ms.unwrap_or(options.default_timeout_ms);
            let request = CaseHostRequest::new(
                profile,
                eval_id,
                arm,
                &case.id,
                program,
                &content_digest(case)?,
                bundle,
                timeout_ms,
            )?
            .with_workspace(case.workspace.as_ref())?
            .with_protected_parent_root(parent.state_dir());
            let expected = request.evidence().clone();
            let parent_root = parent.state_dir().to_path_buf();
            let lock_root = parent_root.clone();
            let lock_evidence = expected.clone();
            let _score_guard = tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::lock_independent_score(
                    &lock_root,
                    &lock_evidence,
                )
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("independent scoring lock task: {e}")))??;
            if let Some(result) = lookup_locked_score(&parent_root, &expected, &case.id).await? {
                if result.native_case_budget_ceiling != ceiling {
                    return Err(EvalError::Conflict(
                        "frozen score native case ceiling changed".into(),
                    ));
                }
                // Standalone replay is historical. A campaign cannot use a
                // stale scoring protocol as new promotion evidence.
                if arm != "standalone"
                    && result.scoring_version != crate::diagnosis::SCORING_VERSION
                {
                    return Err(EvalError::Conflict("retained case uses a different scoring version; choose a new evaluation identity".into()));
                }
                return Ok(LockedCaseEvaluation {
                    result,
                    replayed: true,
                });
            }
            let lookup_root = parent_root.clone();
            let lookup_evidence = expected.clone();
            let prior = tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::lookup(&lookup_root, &lookup_evidence)
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("case admission lookup task: {e}")))??;
            let mut lease = provider
                .open(request.with_expected_admission(prior)?)
                .await?;
            let result = async {
                if lease.evidence() != &expected
                    || lease.context().state_dir() == parent.state_dir()
                    || case.workspace.is_some() != lease.workspace().is_some()
                {
                    return Err(EvalError::Invalid(
                        "case Host provider returned the wrong authority".into(),
                    ));
                }
                let effective = lease.effective_bundle().unwrap_or(bundle);
                let intent = crate::case_host::admission_intent::CaseAdmissionIntent::bound(
                    expected.clone(),
                    effective.digest.clone(),
                    lease.deadline_unix_ms(),
                    lease.workspace(),
                )?;
                let persist_root = parent_root.clone();
                tokio::task::spawn_blocking(move || {
                    crate::case_host::admission_intent::persist(&persist_root, &intent)
                })
                .await
                .map_err(|e| {
                    EvalError::Unavailable(format!("case admission persist task: {e}"))
                })??;
                let compiled = compile_bundle(lease.context(), effective.clone()).await?;
                self.execute_case_on_host(
                    lease.context(),
                    eval_id,
                    arm,
                    &compiled,
                    program,
                    case,
                    options,
                    shutdown,
                    Some((
                        &expected,
                        lease.deadline_unix_ms(),
                        lease.workspace(),
                        parent.state_dir(),
                    )),
                )
                .await
            }
            .await;
            // Join the child worker before observing its workspace or verifier.
            // This is not proof of job closure or reservation settlement.
            let closed = lease.quiesce().await;
            let observation = match (result, closed) {
                (Ok(observation), Ok(())) => observation,
                (Err(error), _) | (_, Err(error)) => return Err(error),
            };
            let root_evidence =
                observation
                    .trace
                    .root_evidence_digest
                    .clone()
                    .ok_or_else(|| {
                        EvalError::Invalid("independent case root evidence missing".into())
                    })?;
            let runtime = lease
                .observe_runtime(root_evidence, observation.execution_record_digest.clone())
                .await?;
            let mut result = self
                .score_observation(parent, case, observation, Some(&lease), shutdown)
                .await?;
            result.case_evidence = Some(expected.clone());
            result.case_runtime_observation = Some(runtime);
            result.native_case_budget_ceiling = ceiling;
            result.case_effective_release =
                Some(lease.effective_bundle().unwrap_or(bundle).digest.clone());
            if let Some(ws) = lease.workspace() {
                result.case_workspace_identity = Some(
                    ws.durable_identity()
                        .ok_or_else(|| {
                            EvalError::Invalid("case workspace receipt identity missing".into())
                        })?
                        .to_owned(),
                );
            }
            if let Some(assertion) = &case.assertions.case_gate {
                let observation = lease.observe_gate(assertion).await?;
                result.business_passed =
                    Some(result.business_passed.unwrap_or(true) && observation.passed);
                if !observation.passed {
                    result.passed = false;
                    result.business_passed = Some(false);
                    if result.failure_class.is_none() {
                        result.failure_class = Some(FailureClass::AssertionFailed);
                    }
                    result
                        .assertion_diffs
                        .push(crate::diagnosis::AssertionDiff {
                            kind: "case_gate".into(),
                            expected: format!(
                                "gate {} accepted with its candidate active",
                                assertion.gate_id
                            ),
                            actual: format!(
                                "state={:?}, active={:?}",
                                observation.state, observation.active_release
                            ),
                        });
                    result.actionable_hints.push(
                        "verify the child gate receipt, not the model's completion text".into(),
                    );
                }
                result.case_gate_observation = Some(observation);
            }
            if !result.passed {
                result
                    .actionable_hints
                    .retain(|hint| !hint.starts_with("inspect run "));
                result.actionable_hints.push(format!(
                    "inspect retained case authority {} run {}",
                    expected.authority, result.run_id
                ));
            }
            let archived = result.clone();
            tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::persist_independent_score(
                    &parent_root,
                    &expected,
                    &archived,
                )
            })
            .await
            .map_err(|e| {
                EvalError::Unavailable(format!("independent score persist task: {e}"))
            })??;
            Ok(LockedCaseEvaluation {
                result,
                replayed: false,
            })
        } else {
            let compiled = shared
                .ok_or_else(|| EvalError::Invalid("shared case Host compilation missing".into()))?;
            let observation = self
                .execute_case_on_host(
                    parent, eval_id, arm, compiled, program, case, options, shutdown, None,
                )
                .await?;
            let result = self
                .score_observation(parent, case, observation, None, shutdown)
                .await?;
            Ok(LockedCaseEvaluation {
                result,
                replayed: false,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_case_on_host(
        &self,
        ctx: &KernelContext,
        eval_id: &str,
        arm: &str,
        compiled: &CompiledSystem,
        program: &str,
        case: &EvalCaseSpec,
        options: CaseRunOptions<'_>,
        shutdown: &CancellationToken,
        independent: Option<(
            &crate::CaseEvidenceLocation,
            u64,
            Option<&PreparedWorkspace>,
            &Path,
        )>,
    ) -> Result<CaseRunObservation> {
        let temporary_workspace = match (&case.workspace, independent) {
            (Some(fixture), None) => {
                let fixture_owned = fixture.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    PreparedWorkspace::materialize(&fixture_owned)
                })
                .await
                .map_err(|e| {
                    EvalError::Unavailable(format!("workspace materialize task failed: {e}"))
                })??;
                Some(prepared)
            }
            _ => None,
        };
        let workspace = independent
            .and_then(|(_, _, w, _)| w)
            .or(temporary_workspace.as_ref());
        let ws_path_str = workspace.and_then(|w| w.root().to_str()).map(str::to_owned);

        // Independent providers must bind and import the effective release
        // before admission, not compile a new temporary-path release here.
        let rebound_compiled = match (ws_path_str.as_deref(), independent) {
            (Some(ws_root), None) => rebind_compiled_workspace(ctx, compiled, ws_root).await?,
            _ => None,
        };
        if workspace.is_some() && ws_path_str.is_none() {
            return Err(EvalError::Invalid(
                "case workspace path is not valid UTF-8".into(),
            ));
        }
        let effective_compiled = rebound_compiled.as_ref().unwrap_or(compiled);

        let substituted_input = case
            .input
            .as_ref()
            .map(|v| substitute_workspace_value(v, ws_path_str.as_deref()));
        let substituted_params = case
            .parameters
            .as_ref()
            .map(|v| substitute_workspace_value(v, ws_path_str.as_deref()));

        let (run_id, thread_id) = if let Some((identity, _, _, _)) = independent {
            (identity.run_id(), identity.thread_id())
        } else if workspace.is_some() {
            // Workspace cases are tied to this freshly materialized TempDir; if a
            // prior host crashed mid-case before persisting `eval_case_results`,
            // allocate a fresh attempt run_id instead of reusing a stale run that
            // operated on a deleted TempDir.
            let mut attempt: u32 = 0;
            loop {
                let cand_run = deterministic_case_run_id_attempt(eval_id, arm, &case.id, attempt);
                if ctx
                    .runtime_queries()
                    .managed_run(&cand_run)
                    .await?
                    .is_none()
                {
                    let cand_thread =
                        deterministic_case_thread_id_attempt(eval_id, arm, &case.id, attempt);
                    break (cand_run, cand_thread);
                }
                attempt = attempt.saturating_add(1);
                if attempt > 64 {
                    return Err(EvalError::Unavailable(format!(
                        "exceeded workspace recovery attempts for case `{}`",
                        case.id
                    )));
                }
            }
        } else {
            (
                deterministic_case_run_id_attempt(eval_id, arm, &case.id, 0),
                deterministic_case_thread_id_attempt(eval_id, arm, &case.id, 0),
            )
        };

        // Idempotent submit: bind replay to the original effective release,
        // parameters and substituted input, not merely the deterministic ID.
        let request = ManagedRunRequest {
            approval_mode: None,
            run_id: run_id.clone(),
            thread_id,
            system: effective_compiled.bundle.document.name.clone(),
            release: effective_compiled.bundle.digest.clone(),
            program: program.to_owned(),
            input: parse_case_input(substituted_input.as_ref())?,
            parameters: substituted_params,
        };
        let existing = ctx.runtime_queries().managed_run(&run_id).await?;
        if let Some(existing) = &existing
            && independent.is_some()
            && content_digest(&existing.request)? != content_digest(&request)?
        {
            return Err(EvalError::Conflict(
                "retained case run request differs from its authority binding".into(),
            ));
        }
        let _admitted = if existing.is_none() {
            if independent.is_some_and(|(_, deadline, _, _)| deadline <= crate::case_host::now_ms())
            {
                return Err(EvalError::Invalid(
                    "case Host deadline expired before admission".into(),
                ));
            }
            Some(
                ctx.admit_program(effective_compiled.program(program)?)
                    .await?,
            )
        } else {
            None
        };
        if let Some((identity, _, _, parent_root)) = independent {
            let identity = identity.clone();
            let parent_root = parent_root.to_path_buf();
            let request_digest = content_digest(&request)?;
            let already_admitted = existing.is_some();
            tokio::task::spawn_blocking(move || {
                crate::case_host::admission_intent::fence_dispatch(
                    &parent_root,
                    &identity,
                    &request_digest,
                    already_admitted,
                )
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("case dispatch fence task: {e}")))??;
        }
        if existing.is_none() {
            ctx.supervisor()
                .submit_managed(request, effective_compiled)
                .await?;
        }
        ctx.wake().notify_one();
        drop(_admitted);

        let timeout = Duration::from_millis(
            independent
                .map(|(_, deadline, _, _)| deadline.saturating_sub(crate::case_host::now_ms()))
                .unwrap_or_else(|| case.timeout_ms.unwrap_or(options.default_timeout_ms)),
        );
        let started = Instant::now();
        let wait_outcome = self
            .wait_for_managed_run(
                ctx,
                eval_id,
                &run_id,
                timeout,
                options.approval_policy,
                options.gate_id,
                shutdown,
            )
            .await?;
        let measured_wall_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        let mut trace = extract_run_trace_with_evidence(
            ctx.history(),
            &run_id,
            wait_outcome.execution.as_ref(),
            measured_wall_ms,
            independent.is_some(),
        )
        .await?;

        if let (Some(execution), Some(digest)) = (
            wait_outcome.execution.as_ref(),
            trace.root_evidence_digest.as_deref(),
        ) && !trace.workflow_node_facts.is_empty()
            && execution.status == "completed"
        {
            let children = ctx.history().children(&run_id).await?;
            trace.workflow_handoff_evidence = crate::workflow_handoff::recognize(
                execution,
                &children,
                &trace.workflow_node_facts,
                &trace.model_completed_runs,
                digest,
            );
            if let Some(overlap) = &mut trace.model_overlap_evidence {
                overlap.workflow_fan_in = crate::workflow_handoff::recognize_fan_in(
                    execution,
                    &children,
                    &trace.workflow_node_facts,
                    &trace.model_completed_runs,
                    digest,
                    overlap,
                );
            }
        }
        trace.workflow_node_facts.clear();

        if let Some(contract) = &case.assertions.attached_exchange {
            trace.attached_exchange_errors =
                Some(crate::attached::verify(ctx.history(), &run_id, contract).await?);
        }
        if let Some(contract) = &case.assertions.read_fallback {
            trace.read_fallback_passed =
                Some(crate::read_fallback::verify(ctx.history(), &run_id, contract).await?);
        }
        let timed_out = wait_outcome.timed_out
            || independent.is_some_and(|(_, deadline, _, _)| {
                trace.last_event_ms.is_none_or(|last| last > deadline)
            });
        let execution_record_digest = if independent.is_some() {
            wait_outcome
                .execution
                .as_ref()
                .map(content_digest)
                .transpose()?
        } else {
            None
        };
        Ok(CaseRunObservation {
            execution_record_digest,
            run_id,
            trace,
            timed_out,
            pause_hint: wait_outcome.pause_hint,
            temporary_workspace,
        })
    }

    pub(super) async fn score_observation(
        &self,
        verifier_ctx: &KernelContext,
        case: &EvalCaseSpec,
        observation: CaseRunObservation,
        independent: Option<&CaseHostLease>,
        shutdown: &CancellationToken,
    ) -> Result<CaseExecutionResult> {
        let CaseRunObservation {
            execution_record_digest: _,
            run_id,
            trace,
            timed_out,
            pause_hint,
            temporary_workspace,
        } = observation;
        let workspace = independent
            .and_then(CaseHostLease::workspace)
            .or(temporary_workspace.as_ref());
        let mut verifier_evidence = None;
        let readonly_tamper = if !timed_out && independent.is_some() {
            if let Some(ws) = workspace {
                let report = ws.check_readonly_integrity_async().await?;
                (!report.tampered_paths.is_empty()).then(|| build_tamper_verifier_outcome(report))
            } else {
                None
            }
        } else {
            None
        };
        let verifier_outcome = if timed_out {
            None
        } else if let Some(tamper) = readonly_tamper {
            Some(tamper)
        } else if let Some(verifier_spec) = &case.verifier {
            let agent_ctx = VerifierAgentContext {
                case_id: case.id.clone(),
                run_id: run_id.clone(),
                status: trace.status.clone(),
                output: trace.output.clone(),
                structured_output: trace.structured_output.clone(),
            };
            let verifier_cancel = shutdown.child_token();
            if let Some(lease) = independent {
                let root_evidence = trace.root_evidence_digest.as_deref().ok_or_else(|| {
                    EvalError::Invalid("retained verifier requires root execution evidence".into())
                })?;
                let (outcome, receipt) = lease
                    .verify_case(
                        verifier_ctx,
                        self.store.scratch_dir(),
                        verifier_spec,
                        &agent_ctx,
                        root_evidence,
                        verifier_cancel,
                    )
                    .await?;
                verifier_evidence = Some(receipt);
                Some(outcome)
            } else {
                match run_sandbox_verifier(
                    verifier_ctx,
                    self.store.scratch_dir(),
                    verifier_spec,
                    workspace,
                    &agent_ctx,
                    verifier_cancel,
                )
                .await
                {
                    Ok(outcome) => Some(outcome),
                    Err(EvalError::IsolationUnavailable(msg)) => Some(VerifierOutcome {
                        passed: false,
                        isolation_unavailable: true,
                        stderr_tail: truncate_utf8_tail(&msg, STDERR_TAIL_MAX_BYTES),
                        ..VerifierOutcome::default()
                    }),
                    Err(EvalError::VerifierTamper(msg)) => Some(VerifierOutcome {
                        passed: false,
                        tampered_paths: vec!["readonly_paths".into()],
                        stderr_tail: truncate_utf8_tail(&msg, STDERR_TAIL_MAX_BYTES),
                        ..VerifierOutcome::default()
                    }),
                    Err(err) => Some(VerifierOutcome {
                        passed: false,
                        stderr_tail: truncate_utf8_tail(&err.to_string(), STDERR_TAIL_MAX_BYTES),
                        ..VerifierOutcome::default()
                    }),
                }
            }
        } else if let Some(ws) = workspace.filter(|_| independent.is_none()) {
            let report = ws.check_readonly_integrity_async().await?;
            if !report.tampered_paths.is_empty() {
                Some(build_tamper_verifier_outcome(report))
            } else {
                None
            }
        } else {
            None
        };

        let mut scored = score_case_execution(case, run_id, trace, verifier_outcome, timed_out);
        scored.case_verifier_evidence = verifier_evidence;
        if independent.is_some()
            && scored
                .verifier
                .as_ref()
                .is_some_and(|outcome| !outcome.tampered_paths.is_empty())
        {
            scored.business_passed = Some(false);
        }
        if timed_out && let (Some(ws), Some(fixture)) = (workspace, case.workspace.as_ref()) {
            let root = ws.root().to_owned();
            let paths = fixture.files.keys().cloned().collect::<Vec<_>>();
            scored.timeout_workspace_files = tokio::task::spawn_blocking(move || {
                crate::verifier::timeout_files::observe(&root, paths)
            })
            .await
            .map_err(|e| EvalError::Unavailable(format!("observe timed-out workspace: {e}")))?;
        }
        if !scored.passed
            && let Some(hint) = pause_hint
        {
            scored.actionable_hints.push(hint);
        }
        Ok(scored)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn wait_for_managed_run(
        &self,
        ctx: &KernelContext,
        eval_id: &str,
        run_id: &str,
        timeout: Duration,
        approval_policy: EvalApprovalPolicy,
        gate_id: Option<&str>,
        shutdown: &CancellationToken,
    ) -> Result<WaitRunOutcome> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut run_watch = ctx.runtime().watch_run(run_id)?;
        let mut ws_watch = ctx.runtime().observe_workspace();
        let mut eval_watch = self.store.observe();
        let host_stop = ctx.stop_token().clone();
        let mut approved_ids: BTreeSet<String> = BTreeSet::new();

        loop {
            let seen_run = *run_watch.borrow_and_update();
            let seen_ws = *ws_watch.borrow_and_update();
            let seen_eval = *eval_watch.borrow_and_update();

            let aborted = if let Some(gid) = gate_id {
                self.is_gate_aborted(gid).await?
            } else {
                self.store.has_aborted_gate_for_eval(eval_id).await?
            };
            if aborted {
                let _ = cancel_managed_run(ctx, run_id, &format!("eval-abort-{run_id}")).await;
                return Err(EvalError::Cancelled);
            }

            let managed = ctx.runtime_queries().managed_run(run_id).await?;
            let execution = ctx.history().execution_record(run_id).await?;
            match managed.as_ref().map(|m| m.status) {
                Some(
                    JobStatus::Closed
                    | JobStatus::Failed
                    | JobStatus::Cancelled
                    | JobStatus::Abandoned,
                ) => {
                    return Ok(WaitRunOutcome {
                        execution,
                        timed_out: false,
                        pause_hint: None,
                    });
                }
                Some(JobStatus::Queued | JobStatus::Running) => {}
                Some(JobStatus::Waiting) => {
                    if let Some(exec) = execution.as_ref()
                        && exec.status != "running"
                        && exec.status != "queued"
                    {
                        if exec.status != "paused" {
                            return Ok(WaitRunOutcome {
                                execution,
                                timed_out: false,
                                pause_hint: None,
                            });
                        }
                        match approval_policy {
                            EvalApprovalPolicy::FailOnPause => {
                                return Ok(WaitRunOutcome {
                                    execution,
                                    timed_out: false,
                                    pause_hint: Some(
                                        "run paused under approval_policy=fail_on_pause".into(),
                                    ),
                                });
                            }
                            EvalApprovalPolicy::AutoApproveEffects => {
                                match try_auto_approve_paused_run(
                                    ctx,
                                    eval_id,
                                    run_id,
                                    exec,
                                    &mut approved_ids,
                                )
                                .await?
                                {
                                    PausedRunDecision::Settle(hint) => {
                                        return Ok(WaitRunOutcome {
                                            execution,
                                            timed_out: false,
                                            pause_hint: hint,
                                        });
                                    }
                                    PausedRunDecision::ContinueWaiting => {}
                                }
                            }
                        }
                    }
                }
                None => {
                    if execution
                        .as_ref()
                        .is_some_and(|e| e.status != "running" && e.status != "queued")
                    {
                        return Ok(WaitRunOutcome {
                            execution,
                            timed_out: false,
                            pause_hint: None,
                        });
                    }
                }
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                cancel_managed_run(ctx, run_id, &format!("eval-timeout-{run_id}")).await?;
                // Cancellation is a durable command. Give the worker time to publish its
                // terminal state before snapshotting metrics and releasing the workspace.
                let drain_until = tokio::time::Instant::now() + Duration::from_secs(5);
                let exec_after = loop {
                    run_watch.borrow_and_update();
                    let record = ctx.history().execution_record(run_id).await?;
                    if record.as_ref().is_none_or(|r| {
                        !matches!(r.status.as_str(), "running" | "queued" | "paused")
                    }) {
                        break record;
                    }
                    tokio::select! {
                        _ = host_stop.cancelled() => return Err(EvalError::Cancelled),
                        _ = shutdown.cancelled() => return Err(EvalError::Cancelled),
                        _ = self.engine_stop.cancelled() => return Err(EvalError::Cancelled),
                        _ = tokio::time::sleep_until(drain_until) => break ctx.history().execution_record(run_id).await?,
                        changed = run_watch.changed() => if changed.is_err() { break record; },
                    }
                };
                return Ok(WaitRunOutcome {
                    execution: exec_after,
                    timed_out: true,
                    pause_hint: None,
                });
            }

            if *run_watch.borrow_and_update() != seen_run
                || *ws_watch.borrow_and_update() != seen_ws
                || *eval_watch.borrow_and_update() != seen_eval
            {
                continue;
            }

            let step_wait = remaining.min(Duration::from_millis(250));
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Err(EvalError::Cancelled),
                _ = host_stop.cancelled() => return Err(EvalError::Cancelled),
                _ = self.engine_stop.cancelled() => return Err(EvalError::Cancelled),
                _ = eval_watch.changed() => {}
                _ = run_watch.changed() => {}
                _ = ws_watch.changed() => {}
                _ = tokio::time::sleep(step_wait) => {}
            }
        }
    }
}
