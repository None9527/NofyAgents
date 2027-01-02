//! Pre-activation and post-activation guard evaluation and match checks.

use super::*;

impl EvalEngine {
    pub(super) async fn pre_activation_guard_matches(
        &self,
        ctx: &KernelContext,
        gate: &PromotionGateRecord,
        evidence: &EvalRunRecord,
    ) -> Result<bool> {
        let (Some(profile), Some(diag)) = (
            evidence.request.case_host.as_deref(),
            gate.guard_diagnosis.as_ref(),
        ) else {
            return Ok(false);
        };
        if gate.request.guard_cases.is_empty() {
            return Ok(false);
        }
        self.validate_case_host(Some(profile), &gate.request.guard_cases)?;
        let ceiling = self.case_host_provider(profile)?.native_budget_ceiling();
        let key = format!("guard-{}", gate.gate_id);
        let program = gate
            .request
            .guard_program
            .as_deref()
            .unwrap_or(&evidence.program);
        let subject = EvalSubject {
            system: gate.system.clone(),
            program: program.into(),
            candidate_release: gate.candidate_release.clone(),
            baseline_release: gate.baseline_release.clone(),
            changed_modules: Vec::new(),
        };
        if diag.eval_id != key
            || diag.stage != EvalStage::GuardCheck
            || diag.subject != subject
            || diag.verdict != EvalVerdict::Passed
        {
            return Ok(false);
        }
        let bundle = load_release_for_system(ctx, &gate.system, &gate.candidate_release).await?;
        let rows = self.store.load_case_results(&key, "guard").await?;
        if rows.len() != gate.request.guard_cases.len() {
            return Ok(false);
        }
        for case in &gate.request.guard_cases {
            let Some(row) = rows.get(&case.id) else {
                return Ok(false);
            };
            let request = CaseHostRequest::new(
                profile,
                &key,
                "guard",
                &case.id,
                program,
                &content_digest(case)?,
                &bundle,
                case.timeout_ms.unwrap_or(DEFAULT_CASE_TIMEOUT_MS),
            )?
            .with_workspace(case.workspace.as_ref())?;
            if row.case_id != case.id
                || row.case_evidence.as_ref() != Some(request.evidence())
                || row.run_id != request.evidence().run_id()
                || row.case_effective_release.is_none()
                || row.case_evidence_digest.is_none()
                || row.native_case_budget_ceiling != ceiling
                || row.scoring_version != crate::diagnosis::SCORING_VERSION
            {
                return Ok(false);
            }
            if evidence.request.case_continuation.is_some() {
                let frozen =
                    lookup_locked_score(ctx.state_dir(), request.evidence(), &case.id).await?;
                if frozen.as_ref() != Some(row)
                    || CaseContinuationBlock::assess(
                        evidence.request.case_continuation,
                        "guard",
                        row,
                    )
                    .is_some()
                {
                    return Ok(false);
                }
            }
        }
        let thresholds = gate
            .request
            .guard_thresholds
            .clone()
            .unwrap_or_else(EvalThresholds::guard_default);
        let (checked, _) = evaluate_ab_gate(
            key,
            EvalStage::GuardCheck,
            subject,
            &gate.request.guard_cases,
            &rows,
            None,
            false,
            &thresholds,
        )?;
        Ok(checked.verdict == EvalVerdict::Passed && checked.ab_summary == diag.ab_summary)
    }

    pub(super) async fn run_guard_check(
        &self,
        ctx: &KernelContext,
        gate: PromotionGateRecord,
        shutdown: &CancellationToken,
    ) -> Result<()> {
        // First activation, or an explicit independent pre-activation guard, runs before apply.
        let pre_activation = gate.promoted_generation.is_none();
        let aborted = if pre_activation {
            PromotionGateState::Aborted
        } else {
            PromotionGateState::RollingBack
        };
        if gate.abort_requested {
            self.store
                .update_gate_state(
                    &gate.gate_id,
                    aborted,
                    gate.abort_reason
                        .or_else(|| Some("aborted during guard_check".into())),
                )
                .await?;
            return Ok(());
        }

        if gate.request.guard_cases.is_empty() {
            if gate.request.guard_before_activation == Some(true) {
                self.store
                    .update_gate_state(
                        &gate.gate_id,
                        if pre_activation {
                            PromotionGateState::Rejected
                        } else {
                            PromotionGateState::RollingBack
                        },
                        Some("pre-activation guard suite missing".into()),
                    )
                    .await?;
                return Ok(());
            }
            if !self
                .store
                .try_mark_gate_accepted(&gate.gate_id, None)
                .await?
            {
                let reason = self
                    .store
                    .get_gate(&gate.gate_id)
                    .await?
                    .and_then(|g| g.abort_reason)
                    .unwrap_or_else(|| "aborted during guard_check".into());
                self.store
                    .update_gate_state(&gate.gate_id, aborted, Some(reason))
                    .await?;
            }
            return Ok(());
        }

        let program = if let Some(p) = &gate.request.guard_program {
            p.clone()
        } else if let Some(eval_id) = &gate.eval_id {
            self.store
                .get_eval_run(eval_id)
                .await?
                .map(|r| r.program)
                .unwrap_or_else(|| "main".into())
        } else {
            "main".into()
        };

        let bundle = load_release_for_system(ctx, &gate.system, &gate.candidate_release).await?;
        let guard_eval_request = if let Some(eval_id) = &gate.eval_id {
            self.store
                .get_eval_run(eval_id)
                .await?
                .ok_or_else(|| EvalError::Invalid("guard evaluation record missing".into()))?
                .request
        } else {
            return Err(EvalError::Invalid(
                "guard evaluation identity missing".into(),
            ));
        };
        let guard_profile = guard_eval_request.case_host;
        let guard_policy = guard_eval_request.case_continuation;
        if gate.request.guard_before_activation == Some(true) && guard_profile.is_none() {
            return Err(EvalError::Invalid(
                "pre-activation guards require independent case evaluation".into(),
            ));
        }
        self.validate_case_host(guard_profile.as_deref(), &gate.request.guard_cases)?;
        let shared_guard = if guard_profile.is_none() {
            Some(compile_bundle(ctx, bundle.clone()).await?)
        } else {
            None
        };
        let guard_eval_key = format!("guard-{}", gate.gate_id);
        let mut results = self
            .load_projected_scores(
                ctx,
                &guard_eval_key,
                "guard",
                &bundle,
                &program,
                &gate.request.guard_cases,
                guard_profile.as_deref(),
                DEFAULT_CASE_TIMEOUT_MS,
                guard_policy.is_some(),
            )
            .await?;

        if let Some(block) = CaseContinuationBlock::archived(guard_policy, "guard", &results) {
            return self
                .block_guard_case(&gate, &program, &guard_eval_key, pre_activation, block)
                .await;
        }
        for case in &gate.request.guard_cases {
            if self.is_gate_aborted(&gate.gate_id).await? {
                self.store
                    .update_gate_state(
                        &gate.gate_id,
                        aborted,
                        Some("aborted during guard_check".into()),
                    )
                    .await?;
                return Ok(());
            }
            if results.contains_key(&case.id) {
                continue;
            }
            match self
                .execute_single_case(
                    ctx,
                    &guard_eval_key,
                    "guard",
                    &bundle,
                    shared_guard.as_ref(),
                    &program,
                    case,
                    CaseRunOptions {
                        default_timeout_ms: DEFAULT_CASE_TIMEOUT_MS,
                        approval_policy: case.approval_policy.unwrap_or_default(),
                        gate_id: Some(&gate.gate_id),
                        case_host: guard_profile.as_deref(),
                    },
                    shutdown,
                )
                .await
            {
                Ok(LockedCaseEvaluation {
                    result: case_result,
                    ..
                }) => {
                    self.store
                        .save_case_result(&guard_eval_key, "guard", None, &case_result)
                        .await?;
                    if let Some(block) =
                        CaseContinuationBlock::assess(guard_policy, "guard", &case_result)
                    {
                        return self
                            .block_guard_case(
                                &gate,
                                &program,
                                &guard_eval_key,
                                pre_activation,
                                block,
                            )
                            .await;
                    }
                    results.insert(case.id.clone(), case_result);
                }
                Err(EvalError::Cancelled) => {
                    if self.is_gate_aborted(&gate.gate_id).await? {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                aborted,
                                Some("aborted during guard_check".into()),
                            )
                            .await?;
                        return Ok(());
                    }
                    return Err(EvalError::Cancelled);
                }
                Err(err) => return Err(err),
            }
        }

        if self.is_gate_aborted(&gate.gate_id).await? {
            self.store
                .update_gate_state(
                    &gate.gate_id,
                    aborted,
                    Some("aborted during guard_check".into()),
                )
                .await?;
            return Ok(());
        }

        let thresholds = gate
            .request
            .guard_thresholds
            .clone()
            .unwrap_or_else(EvalThresholds::guard_default);
        let subject = EvalSubject {
            system: gate.system.clone(),
            program,
            candidate_release: gate.candidate_release.clone(),
            baseline_release: gate.baseline_release.clone(),
            changed_modules: Vec::new(),
        };
        let (mut diag, _) = evaluate_ab_gate(
            guard_eval_key,
            EvalStage::GuardCheck,
            subject,
            &gate.request.guard_cases,
            &results,
            None,
            false,
            &thresholds,
        )?;
        if diag.verdict != EvalVerdict::Passed {
            diag.primary_failure_class = Some(
                diag.primary_failure_class
                    .unwrap_or(FailureClass::GuardCheckFailed),
            );
            let diag = diag.compact_to_budget()?;
            self.store
                .record_gate_guard_diagnosis(
                    &gate.gate_id,
                    if pre_activation {
                        PromotionGateState::Rejected
                    } else {
                        PromotionGateState::RollingBack
                    },
                    &diag,
                    Some("guard_check failed".into()),
                )
                .await?;
        } else if pre_activation {
            self.store
                .record_gate_guard_diagnosis(
                    &gate.gate_id,
                    PromotionGateState::Promoting,
                    &diag,
                    None,
                )
                .await?;
        } else if !self
            .store
            .try_mark_gate_accepted(&gate.gate_id, Some(&diag))
            .await?
        {
            let reason = self
                .store
                .get_gate(&gate.gate_id)
                .await?
                .and_then(|g| g.abort_reason)
                .unwrap_or_else(|| "aborted during guard_check".into());
            self.store
                .record_gate_guard_diagnosis(&gate.gate_id, aborted, &diag, Some(reason))
                .await?;
        }
        Ok(())
    }
}
