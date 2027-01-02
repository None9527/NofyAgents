//! Promotion gate state machine transitions (`Candidate -> Evaluating -> Promoting -> GuardCheck -> Accepted / RollingBack / RolledBack`).

use super::*;

impl EvalEngine {
    pub(super) async fn advance_gate(
        &self,
        ctx: &KernelContext,
        gate: PromotionGateRecord,
        shutdown: &CancellationToken,
    ) -> Result<bool> {
        match gate.state {
            PromotionGateState::Candidate => {
                if gate.abort_requested {
                    if gate.owns_eval
                        && let Some(eval_id) = &gate.eval_id
                    {
                        let _ = self.mark_eval_aborted(eval_id).await;
                    }
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            gate.abort_reason
                                .or_else(|| Some("aborted before evaluation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                self.store
                    .update_gate_state(&gate.gate_id, PromotionGateState::Evaluating, None)
                    .await?;
                Ok(true)
            }
            PromotionGateState::Evaluating => {
                if gate.abort_requested {
                    if gate.owns_eval
                        && let Some(eval_id) = &gate.eval_id
                    {
                        let _ = self.mark_eval_aborted(eval_id).await;
                    }
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            gate.abort_reason
                                .or_else(|| Some("aborted during evaluation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                let Some(eval_id) = gate.eval_id.as_deref() else {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Rejected,
                            Some("gate missing eval_id".into()),
                        )
                        .await?;
                    return Ok(true);
                };
                let Some(eval_rec) = self.store.get_eval_run(eval_id).await? else {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Rejected,
                            Some(format!("linked eval `{eval_id}` not found")),
                        )
                        .await?;
                    return Ok(true);
                };
                if eval_rec.status == "queued" || eval_rec.status == "evaluating" {
                    if gate.owns_eval {
                        match self
                            .execute_eval(ctx, eval_rec, Some(&gate.gate_id), shutdown)
                            .await
                        {
                            Ok(()) => {}
                            Err(EvalError::Cancelled) => return Err(EvalError::Cancelled),
                            Err(err) if is_permanent_task_error(&err) => {
                                let msg = err.to_string();
                                let _ = self.mark_eval_error(eval_id, &msg).await;
                                self.store
                                    .update_gate_state(
                                        &gate.gate_id,
                                        PromotionGateState::Rejected,
                                        Some(format!("inline evaluation failed: {msg}")),
                                    )
                                    .await?;
                                return Ok(true);
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        // Shared external eval: let the standalone queue (or its owning
                        // gate) finish it so aborting this gate never cancels shared evals.
                        return Ok(false);
                    }
                }
                // Re-read gate and eval after execution (abort may have arrived mid-eval).
                let latest_gate = self.store.get_gate(&gate.gate_id).await?;
                if latest_gate.as_ref().is_some_and(|g| g.abort_requested) {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            latest_gate
                                .and_then(|g| g.abort_reason)
                                .or_else(|| Some("aborted during evaluation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                let finished = self
                    .store
                    .get_eval_run(eval_id)
                    .await?
                    .ok_or_else(|| EvalError::NotFound(format!("eval not found: {eval_id}")))?;
                match finished.verdict.as_deref() {
                    Some("passed") => {
                        self.store
                            .update_gate_state(&gate.gate_id, PromotionGateState::Promoting, None)
                            .await?;
                    }
                    Some("aborted") => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Aborted,
                                Some("linked evaluation aborted".into()),
                            )
                            .await?;
                    }
                    _ => {
                        let reason = finished
                            .primary_failure_class
                            .map(|c| format!("evaluation rejected: {c}"))
                            .or(finished.error_message)
                            .unwrap_or_else(|| "evaluation rejected".into());
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(reason),
                            )
                            .await?;
                    }
                }
                Ok(true)
            }
            PromotionGateState::Promoting => {
                let promote_cmd_id = format!("eval-gate-promote-{}", gate.gate_id);
                // Crash-recovery check BEFORE honoring abort: if the promotion apply
                // command already committed to ControlPlane prior to a crash, we MUST
                // record `promoted_generation` and roll back when `abort_requested == 1`
                // instead of marking `Aborted` and leaving the candidate active!
                if let Some(existing_receipt) = ctx
                    .control()
                    .inspect()
                    .await?
                    .and_then(|view| view.data.commands.get(&promote_cmd_id).cloned())
                {
                    if existing_receipt.command.system != gate.system
                        || existing_receipt.command.release != gate.candidate_release
                        || existing_receipt.command.expected_generation != gate.expected_generation
                    {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some("promotion command identity conflict".into()),
                            )
                            .await?;
                        return Ok(true);
                    }
                    self.store
                        .record_gate_promoted(&gate.gate_id, &existing_receipt)
                        .await?;
                    return Ok(true);
                }
                if gate.abort_requested {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            gate.abort_reason
                                .or_else(|| Some("aborted prior to activation".into())),
                        )
                        .await?;
                    return Ok(true);
                }
                let eval_id = gate
                    .eval_id
                    .as_deref()
                    .ok_or_else(|| EvalError::Invalid("gate missing eval_id".into()))?;
                let evidence =
                    self.store.get_eval_run(eval_id).await?.ok_or_else(|| {
                        EvalError::NotFound(format!("linked eval {eval_id} missing"))
                    })?;
                let diag = diagnosis_for_record(&evidence)?;
                let cases = self
                    .load_promotion_arm(ctx, &evidence, "candidate", &evidence.candidate_release)
                    .await?;
                let passed = cases.values().filter(|result| result.passed).count();
                let count = evidence.request.cases.len();
                let minimum = evidence.request.thresholds.min_pass_rate.unwrap_or(1.0);
                // Uncached paired evals retain both arms. Recheck the
                // actual receipts against the original thresholds before
                // activation, not just the cached compact diagnosis.
                let paired_evidence_matches = if evidence.baseline_release.is_some()
                    && !diag.ab_summary.baseline_cache_hit
                {
                    let baseline = self
                        .load_promotion_arm(
                            ctx,
                            &evidence,
                            "baseline",
                            evidence.baseline_release.as_deref().ok_or_else(|| {
                                EvalError::Conflict("paired promotion baseline missing".into())
                            })?,
                        )
                        .await?;
                    let (checked, _) = evaluate_ab_gate(
                        eval_id.to_owned(),
                        EvalStage::Completed,
                        diag.subject.clone(),
                        &evidence.request.cases,
                        &cases,
                        Some(&baseline),
                        false,
                        &evidence.request.thresholds,
                    )?;
                    checked.verdict == EvalVerdict::Passed
                        && checked.ab_summary.candidate_passed == diag.ab_summary.candidate_passed
                        && checked.ab_summary.baseline_passed == diag.ab_summary.baseline_passed
                        && checked.ab_summary.regressed == diag.ab_summary.regressed
                        && checked.ab_summary.candidate_metrics == diag.ab_summary.candidate_metrics
                        && checked.ab_summary.baseline_metrics == diag.ab_summary.baseline_metrics
                } else {
                    true
                };
                if diag.verdict != EvalVerdict::Passed
                    || !paired_evidence_matches
                    || evidence.system != gate.system
                    || evidence.candidate_release != gate.candidate_release
                    || evidence.baseline_release != gate.baseline_release
                    || diag.subject.baseline_release != gate.baseline_release
                    || cases.len() != count
                    || count == 0
                    || !evidence
                        .request
                        .cases
                        .iter()
                        .all(|case| cases.contains_key(&case.id))
                    || passed != diag.ab_summary.candidate_passed
                    || diag.ab_summary.total_cases != count
                    || (passed as f64) / (count as f64) + f64::EPSILON < minimum
                {
                    self.store.update_gate_state(&gate.gate_id, PromotionGateState::Rejected,
                        Some("promotion requires matching current evaluation evidence (including retained paired arms) and the absolute candidate pass-rate floor".into())).await?;
                    return Ok(true);
                }
                if let Some(requirement) = &evidence.request.thresholds.candidate_direct_result {
                    let bundle =
                        load_release_for_system(ctx, &gate.system, &gate.candidate_release).await?;
                    if let Err(err) =
                        requirement.validate_gate(&bundle, &evidence.request, &gate.request)
                    {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(format!(
                                    "independent direct verifier qualification failed: {err}"
                                )),
                            )
                            .await?;
                        return Ok(true);
                    }
                }
                let active = current_active_release(ctx, &gate.system).await?;
                if active.as_ref().map(|a| a.generation) != gate.expected_generation
                    || active
                        .as_ref()
                        .is_some_and(|a| gate.baseline_release.as_ref() != Some(&a.release))
                {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Superseded,
                            Some("active release or generation changed before promotion".into()),
                        )
                        .await?;
                    return Ok(true);
                }
                let explicit_pre_guard = gate.request.guard_before_activation == Some(true);
                if (active.is_none() || explicit_pre_guard) && !gate.request.guard_cases.is_empty()
                {
                    if gate.guard_diagnosis.is_none() {
                        self.store
                            .update_gate_state(&gate.gate_id, PromotionGateState::GuardCheck, None)
                            .await?;
                        return Ok(true);
                    }
                    if !gate
                        .guard_diagnosis
                        .as_ref()
                        .is_some_and(|d| d.verdict == EvalVerdict::Passed)
                        || ((explicit_pre_guard || evidence.request.case_continuation.is_some())
                            && !self
                                .pre_activation_guard_matches(ctx, &gate, &evidence)
                                .await?)
                    {
                        self.store.update_gate_state(
                            &gate.gate_id, PromotionGateState::Rejected,
                            Some("promotion requires matching committed pre-activation guard evidence".into()),
                        ).await?;
                        return Ok(true);
                    }
                }
                // The independent guard can take time; honor a subsequently
                // committed abort before attempting CAS. A still later abort
                // races the control receipt and is settled by the store.
                if self.is_gate_aborted(&gate.gate_id).await? {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Aborted,
                            Some("aborted prior to activation".into()),
                        )
                        .await?;
                    return Ok(true);
                }
                let cmd = ApplyCommand {
                    command_id: promote_cmd_id,
                    system: gate.system.clone(),
                    release: gate.candidate_release.clone(),
                    expected_generation: gate.expected_generation,
                };
                match ctx.control().apply(cmd).await {
                    Ok(receipt) => {
                        self.store
                            .record_gate_promoted(&gate.gate_id, &receipt)
                            .await?;
                    }
                    Err(ControlError::Conflict { expected, actual }) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Superseded,
                                Some(format!(
                                    "promotion generation conflict: expected {expected:?}, actual {actual:?}"
                                )),
                            )
                            .await?;
                    }
                    Err(err) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(format!("promotion apply failed: {err}")),
                            )
                            .await?;
                    }
                }
                Ok(true)
            }
            PromotionGateState::GuardCheck => {
                self.run_guard_check(ctx, gate, shutdown).await?;
                Ok(true)
            }
            PromotionGateState::RollingBack => {
                let Some(baseline_release) = gate
                    .apply_receipt
                    .as_ref()
                    .and_then(|r| r.previous.as_ref())
                    .map(|a| a.release.clone())
                else {
                    self.store
                        .update_gate_state(
                            &gate.gate_id,
                            PromotionGateState::Rejected,
                            Some("cannot roll back: no baseline_release recorded".into()),
                        )
                        .await?;
                    return Ok(true);
                };
                let cmd = ApplyCommand {
                    command_id: format!("eval-gate-rollback-{}", gate.gate_id),
                    system: gate.system.clone(),
                    release: baseline_release,
                    expected_generation: gate.promoted_generation,
                };
                match ctx.control().apply(cmd).await {
                    Ok(receipt) => {
                        self.store
                            .record_gate_rolled_back(&gate.gate_id, &receipt)
                            .await?;
                    }
                    Err(ControlError::Conflict { expected, actual }) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Superseded,
                                Some(format!(
                                    "rollback generation conflict: expected {expected:?}, actual {actual:?}"
                                )),
                            )
                            .await?;
                    }
                    Err(err) => {
                        self.store
                            .update_gate_state(
                                &gate.gate_id,
                                PromotionGateState::Rejected,
                                Some(format!("rollback apply failed: {err}")),
                            )
                            .await?;
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) async fn load_promotion_arm(
        &self,
        ctx: &KernelContext,
        evidence: &EvalRunRecord,
        arm: &str,
        release: &str,
    ) -> Result<BTreeMap<String, CaseExecutionResult>> {
        if evidence.request.case_continuation.is_none() {
            return self.store.load_case_results(&evidence.eval_id, arm).await;
        }
        let profile =
            evidence.request.case_host.as_deref().ok_or_else(|| {
                EvalError::Conflict("strict promotion case provider missing".into())
            })?;
        let bundle = load_release_for_system(ctx, &evidence.system, release).await?;
        let rows = self
            .load_projected_scores(
                ctx,
                &evidence.eval_id,
                arm,
                &bundle,
                &evidence.program,
                &evidence.request.cases,
                Some(profile),
                evidence
                    .request
                    .case_timeout_ms
                    .unwrap_or(DEFAULT_CASE_TIMEOUT_MS),
                true,
            )
            .await?;
        if CaseContinuationBlock::archived(evidence.request.case_continuation, arm, &rows).is_some()
        {
            return Err(EvalError::Conflict(
                "strict promotion case continuation evidence blocked".into(),
            ));
        }
        Ok(rows)
    }
}
