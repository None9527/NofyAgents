//! Paired baseline/candidate evaluation suite execution and projected score loading.

use super::*;

impl EvalEngine {
    pub(super) async fn execute_eval(
        &self,
        ctx: &KernelContext,
        record: EvalRunRecord,
        gate_id: Option<&str>,
        shutdown: &CancellationToken,
    ) -> Result<()> {
        let eval_id = record.eval_id.clone();
        let req = record.request.clone();
        self.validate_case_host(req.case_host.as_deref(), &req.cases)?;
        let candidate_bundle =
            load_release_for_system(ctx, &req.system, &req.candidate_release).await?;
        // None is the recorded single-arm comparison, including across restart.
        let baseline_release = record.baseline_release.clone();
        let baseline_bundle = match &baseline_release {
            Some(base) => Some(load_release_for_system(ctx, &req.system, base).await?),
            None => None,
        };

        // Stage 1: Static ChangePolicy preflight BEFORE any case executes.
        let policy_report = check_change_policy(
            &req.change_policy,
            &candidate_bundle,
            baseline_bundle.as_ref(),
            ctx.registry(),
        )?;
        let subject = EvalSubject {
            system: req.system.clone(),
            program: req.program.clone(),
            candidate_release: req.candidate_release.clone(),
            baseline_release: baseline_release.clone(),
            changed_modules: policy_report.changed_modules.clone(),
        };

        if !policy_report.passed() {
            let diag = EvalDiagnosis {
                protocol: EVAL_REPORT_PROTOCOL.to_owned(),
                eval_id: eval_id.clone(),
                verdict: EvalVerdict::Rejected,
                stage: EvalStage::PolicyCheck,
                primary_failure_class: Some(FailureClass::ChangePolicyViolation),
                subject,
                case_continuation_block: None,
                ab_summary: AbSummary {
                    total_cases: req.cases.len(),
                    threshold_breaches: policy_report.violations.clone(),
                    ..AbSummary::default()
                },
                policy_violations: policy_report.violations,
                failed_cases: Vec::new(),
                truncated: false,
                omitted_failed_cases: 0,
            }
            .compact_to_budget()?;
            self.store
                .complete_eval_run(
                    &eval_id,
                    &diag,
                    Some("change_policy preflight rejected candidate".into()),
                )
                .await?;
            return Ok(());
        }

        let evaluating_diag = EvalDiagnosis::pending(
            eval_id.clone(),
            EvalStage::Evaluating,
            subject.clone(),
            req.cases.len(),
        );
        self.store
            .update_eval_stage(
                &eval_id,
                "evaluating",
                EvalStage::Evaluating,
                baseline_release.clone(),
                Some(&evaluating_diag),
            )
            .await?;

        let default_timeout = req.case_timeout_ms.unwrap_or(DEFAULT_CASE_TIMEOUT_MS);
        let default_approval_policy = req.approval_policy.unwrap_or_default();

        // Stage 2: Baseline arm (cached in `eval_baseline_cache` when enabled).
        let (baseline_results, baseline_cache_hit) = if let (Some(base_rel), Some(base_bundle)) =
            (baseline_release.as_deref(), baseline_bundle.as_ref())
        {
            let suite_digest =
                compute_suite_digest(&req.cases, default_timeout, default_approval_policy)?;
            let fixture_digest = compute_fixture_digest(&req.cases)?;
            let model_identity = compute_model_identity(base_bundle, &req.program)?;
            let cache_key = compute_baseline_cache_key(
                base_rel,
                &req.program,
                &suite_digest,
                &fixture_digest,
                &model_identity,
            );

            if req.use_baseline_cache
                && let Some(cached) = self.store.get_baseline_cache(&cache_key).await?
                && req.cases.iter().all(|c| cached.contains_key(&c.id))
                && baseline_results_cacheable(&cached)
            {
                (Some(cached), true)
            } else {
                let shared_base = if req.case_host.is_none() {
                    Some(compile_bundle(ctx, base_bundle.clone()).await?)
                } else {
                    None
                };
                let mut results = self
                    .load_projected_scores(
                        ctx,
                        &eval_id,
                        "baseline",
                        base_bundle,
                        &req.program,
                        &req.cases,
                        req.case_host.as_deref(),
                        default_timeout,
                        req.case_continuation.is_some(),
                    )
                    .await?;
                if let Some(block) =
                    CaseContinuationBlock::archived(req.case_continuation, "baseline", &results)
                {
                    return self.block_eval_case(&eval_id, block).await;
                }
                for case in &req.cases {
                    if let Some(gid) = gate_id
                        && self.is_gate_aborted(gid).await?
                    {
                        self.mark_eval_aborted(&eval_id).await?;
                        return Ok(());
                    }
                    if results.contains_key(&case.id) {
                        continue;
                    }
                    match self
                        .execute_single_case(
                            ctx,
                            &eval_id,
                            "baseline",
                            base_bundle,
                            shared_base.as_ref(),
                            &req.program,
                            case,
                            CaseRunOptions {
                                default_timeout_ms: default_timeout,
                                approval_policy: req.effective_approval_policy(case),
                                gate_id,
                                case_host: req.case_host.as_deref(),
                            },
                            shutdown,
                        )
                        .await
                    {
                        Ok(LockedCaseEvaluation { result: res, .. }) => {
                            self.store
                                .save_case_result(&eval_id, "baseline", None, &res)
                                .await?;
                            if let Some(block) = CaseContinuationBlock::assess(
                                req.case_continuation,
                                "baseline",
                                &res,
                            ) {
                                return self.block_eval_case(&eval_id, block).await;
                            }
                            results.insert(case.id.clone(), res);
                        }
                        Err(EvalError::Cancelled) => {
                            if let Some(gid) = gate_id
                                && self.is_gate_aborted(gid).await?
                            {
                                self.mark_eval_aborted(&eval_id).await?;
                                return Ok(());
                            }
                            return Err(EvalError::Cancelled);
                        }
                        Err(err) => return Err(err),
                    }
                }
                if req.use_baseline_cache && baseline_results_cacheable(&results) {
                    let _ = self
                        .store
                        .put_baseline_cache(
                            cache_key,
                            base_rel.to_owned(),
                            req.program.clone(),
                            suite_digest,
                            fixture_digest,
                            model_identity,
                            &results,
                        )
                        .await;
                }
                (Some(results), false)
            }
        } else {
            (None, false)
        };

        // Stage 3: Candidate arm.
        let shared_candidate = if req.case_host.is_none() {
            Some(compile_bundle(ctx, candidate_bundle.clone()).await?)
        } else {
            None
        };
        let mut candidate_results = self
            .load_projected_scores(
                ctx,
                &eval_id,
                "candidate",
                &candidate_bundle,
                &req.program,
                &req.cases,
                req.case_host.as_deref(),
                default_timeout,
                req.case_continuation.is_some(),
            )
            .await?;
        if let Some(block) =
            CaseContinuationBlock::archived(req.case_continuation, "candidate", &candidate_results)
        {
            return self.block_eval_case(&eval_id, block).await;
        }
        for case in &req.cases {
            if let Some(gid) = gate_id
                && self.is_gate_aborted(gid).await?
            {
                self.mark_eval_aborted(&eval_id).await?;
                return Ok(());
            }
            if candidate_results.contains_key(&case.id) {
                continue;
            }
            match self
                .execute_single_case(
                    ctx,
                    &eval_id,
                    "candidate",
                    &candidate_bundle,
                    shared_candidate.as_ref(),
                    &req.program,
                    case,
                    CaseRunOptions {
                        default_timeout_ms: default_timeout,
                        approval_policy: req.effective_approval_policy(case),
                        gate_id,
                        case_host: req.case_host.as_deref(),
                    },
                    shutdown,
                )
                .await
            {
                Ok(LockedCaseEvaluation { result: res, .. }) => {
                    let baseline = baseline_results.as_ref().and_then(|map| map.get(&case.id));
                    let class = CaseClassification::from_results(baseline, &res);
                    self.store
                        .save_case_result(&eval_id, "candidate", Some(class), &res)
                        .await?;
                    if let Some(block) =
                        CaseContinuationBlock::assess(req.case_continuation, "candidate", &res)
                    {
                        return self.block_eval_case(&eval_id, block).await;
                    }
                    candidate_results.insert(case.id.clone(), res);
                }
                Err(EvalError::Cancelled) => {
                    if let Some(gid) = gate_id
                        && self.is_gate_aborted(gid).await?
                    {
                        self.mark_eval_aborted(&eval_id).await?;
                        return Ok(());
                    }
                    return Err(EvalError::Cancelled);
                }
                Err(err) => return Err(err),
            }
        }

        // Stage 4: Paired A/B scoring & compact <= 8 KiB diagnosis persistence.
        let (diagnosis, _) = evaluate_ab_gate(
            eval_id.clone(),
            EvalStage::Completed,
            subject,
            &req.cases,
            &candidate_results,
            baseline_results.as_ref(),
            baseline_cache_hit,
            &req.thresholds,
        )?;
        let error_msg = if diagnosis.verdict == EvalVerdict::Passed {
            None
        } else {
            diagnosis
                .primary_failure_class
                .map(|c| c.as_str().to_owned())
        };
        self.store
            .complete_eval_run(&eval_id, &diagnosis, error_msg)
            .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn load_projected_scores(
        &self,
        parent: &KernelContext,
        eval_id: &str,
        arm: &str,
        bundle: &SystemBundle,
        program: &str,
        cases: &[EvalCaseSpec],
        profile: Option<&str>,
        default_timeout: u64,
        require_frozen: bool,
    ) -> Result<BTreeMap<String, CaseExecutionResult>> {
        let Some(profile) = profile else {
            return self.store.load_case_results(eval_id, arm).await;
        };
        let ceiling = self.case_host_provider(profile)?.native_budget_ceiling();
        let rows = self.store.archived_case_results(eval_id, arm).await?;
        for (id, row) in &rows {
            let case = cases.iter().find(|case| case.id == *id).ok_or_else(|| {
                EvalError::Conflict("independent eval archive contains an unbound case".into())
            })?;
            let expected = CaseHostRequest::new(
                profile,
                eval_id,
                arm,
                &case.id,
                program,
                &content_digest(case)?,
                bundle,
                case.timeout_ms.unwrap_or(default_timeout),
            )?
            .with_workspace(case.workspace.as_ref())?;
            if row.case_id != *id
                || row.case_evidence.as_ref() != Some(expected.evidence())
                || row.run_id != expected.evidence().run_id()
                || row.native_case_budget_ceiling != ceiling
                || row.scoring_version != crate::diagnosis::SCORING_VERSION
            {
                return Err(EvalError::Conflict(
                    "independent eval archive identity or scoring version changed".into(),
                ));
            }
            match lookup_locked_score(parent.state_dir(), expected.evidence(), id).await? {
                Some(frozen) if frozen != *row => {
                    return Err(EvalError::Conflict(
                        "independent eval projection differs from frozen score".into(),
                    ));
                }
                None if require_frozen => {
                    return Err(EvalError::Conflict(
                        "strict independent eval projection lacks its original frozen score".into(),
                    ));
                }
                _ => {}
            }
        }
        Ok(rows)
    }
}
