//! Evaluation and promotion-gate submission, inspection, abort, and terminal state helpers.

use super::*;

impl EvalEngine {
    /// Submit a declarative evaluation run (`POST /api/v1/evals`).
    pub async fn submit_eval(
        &self,
        ctx: &KernelContext,
        request: EvalRunRequest,
    ) -> Result<(EvalSubmitReceipt, bool)> {
        self.submit_eval_with_baseline_resolution(ctx, request, false)
            .await
    }

    /// Scoped campaigns bind the baseline before admission. In formation
    /// None means no comparison arm, never a raced active release.
    pub async fn submit_eval_exact_baseline(
        &self,
        ctx: &KernelContext,
        request: EvalRunRequest,
    ) -> Result<(EvalSubmitReceipt, bool)> {
        self.submit_eval_with_baseline_resolution(ctx, request, true)
            .await
    }

    async fn submit_eval_with_baseline_resolution(
        &self,
        ctx: &KernelContext,
        request: EvalRunRequest,
        exact: bool,
    ) -> Result<(EvalSubmitReceipt, bool)> {
        request.validate()?;
        self.validate_case_host(request.case_host.as_deref(), &request.cases)?;
        validate_cases_eager(&request.cases, ctx.state_dir()).await?;
        let candidate_bundle =
            load_release_for_system(ctx, &request.system, &request.candidate_release).await?;
        if let Some(requirement) = &request.thresholds.candidate_direct_result {
            requirement.validate_bundle(&candidate_bundle, &request.program, false)?;
        }
        if !candidate_bundle
            .document
            .programs
            .contains_key(&request.program)
        {
            return Err(EvalError::Invalid(format!(
                "program `{}` not found in candidate release `{}`",
                request.program, request.candidate_release
            )));
        }

        let resolved_baseline = match &request.baseline_release {
            Some(base) => {
                let _ = load_release_for_system(ctx, &request.system, base).await?;
                Some(base.clone())
            }
            None if exact => None,
            None => current_active_release(ctx, &request.system)
                .await?
                .map(|a| a.release),
        };

        let eval_id = request
            .eval_id
            .clone()
            .or_else(|| request.idempotency_key.clone())
            .unwrap_or_else(|| format!("eval-{}", uuid::Uuid::new_v4()));
        let req_digest = content_digest(&request)?;

        let initial_diag = EvalDiagnosis::pending(
            eval_id.clone(),
            EvalStage::Queued,
            EvalSubject {
                system: request.system.clone(),
                program: request.program.clone(),
                candidate_release: request.candidate_release.clone(),
                baseline_release: resolved_baseline.clone(),
                changed_modules: Vec::new(),
            },
            request.cases.len(),
        );

        let (record, created) = self
            .store
            .insert_eval_run(
                eval_id,
                req_digest,
                resolved_baseline.clone(),
                request,
                initial_diag,
            )
            .await?;

        if exact && record.baseline_release != resolved_baseline {
            return Err(EvalError::Conflict(
                "existing evaluation baseline does not match exact admission".into(),
            ));
        }
        Ok((
            EvalSubmitReceipt {
                eval_id: record.eval_id,
                status: record.status,
                stage: record.stage,
                system: record.system,
                program: record.program,
                candidate_release: record.candidate_release,
                baseline_release: record.baseline_release,
            },
            created,
        ))
    }

    /// Inspect an evaluation run (`GET /api/v1/evals/{eval_id}?wait_ms=...`),
    /// returning a compact `EvalDiagnosis` strictly `<= 8192` bytes.
    pub async fn inspect_eval(&self, eval_id: &str, wait_ms: u64) -> Result<EvalDiagnosis> {
        let clamped_wait = wait_ms.min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped_wait);
        let mut rx = self.store.observe();

        loop {
            let observed = *rx.borrow_and_update();
            let record = self
                .store
                .get_eval_run(eval_id)
                .await?
                .ok_or_else(|| EvalError::NotFound(format!("eval not found: {eval_id}")))?;
            let diag = diagnosis_for_record(&record)?;
            if diag.verdict.is_terminal() || clamped_wait == 0 {
                return Ok(diag);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(diag);
            }
            if *rx.borrow_and_update() != observed {
                continue;
            }
            let wait_res = tokio::select! {
                biased;
                _ = self.engine_stop.cancelled() => return Ok(diag),
                _ = tokio::time::sleep(remaining) => return Ok(diag),
                changed = rx.changed() => changed,
            };
            if wait_res.is_err() {
                return Ok(diag);
            }
        }
    }

    /// Resolve the effective `baseline_release` that a promotion gate would roll back
    /// to if `guard_check` fails or `abort` is invoked. Used by both HTTP auth checks
    /// and gate submission so `Scope::Resources` enforcement stays exact.
    pub async fn resolve_gate_baseline_release(
        &self,
        ctx: &KernelContext,
        request: &GatePromoteRequest,
    ) -> Result<Option<String>> {
        if let Some(base) = &request.baseline_release {
            return Ok(Some(base.clone()));
        }
        if let Some(active) = current_active_release(ctx, &request.system).await? {
            return Ok(Some(active.release));
        }
        if let Some(existing_eval_id) = &request.eval_id {
            if let Some(eval_rec) = self.store.get_eval_run(existing_eval_id).await? {
                return Ok(eval_rec.baseline_release);
            }
            return Ok(None);
        }
        if let Some(eval_req) = &request.eval {
            return Ok(eval_req.baseline_release.clone());
        }
        Ok(None)
    }

    /// Submit a promotion gate (`POST /api/v1/gates`).
    pub async fn submit_gate(
        &self,
        ctx: &KernelContext,
        request: GatePromoteRequest,
    ) -> Result<(GateStatusView, bool)> {
        request.validate()?;
        validate_cases_eager(&request.guard_cases, ctx.state_dir()).await?;
        let candidate_bundle =
            load_release_for_system(ctx, &request.system, &request.candidate_release).await?;

        let active = current_active_release(ctx, &request.system).await?;
        let expected_generation = match (request.expected_revision, request.expected_generation) {
            (Some(rev), Some(generation)) if rev.value() != generation => {
                return Err(EvalError::Invalid(
                    "conflicting expected_revision and expected_generation".into(),
                ));
            }
            (Some(rev), _) => (rev.value() != 0).then_some(rev.value()),
            (None, Some(generation)) => Some(generation),
            (None, None) => active.as_ref().map(|a| a.generation),
        };
        let mut resolved_baseline = match &request.baseline_release {
            Some(base) => {
                let _ = load_release_for_system(ctx, &request.system, base).await?;
                Some(base.clone())
            }
            None => active.as_ref().map(|a| a.release.clone()),
        };

        let gate_id = request
            .gate_id
            .clone()
            .or_else(|| request.idempotency_key.clone())
            .unwrap_or_else(|| format!("gate-{}", uuid::Uuid::new_v4()));
        let req_digest = content_digest(&request)?;

        if let Some(existing) = self.store.get_gate(&gate_id).await? {
            if existing.request_digest != req_digest {
                return Err(EvalError::Conflict(
                    "gate_id already exists with a different request".into(),
                ));
            }
            return Ok((GateStatusView::from(&existing), false));
        }
        let (eval_id, eval_program, inline_eval) = if let Some(existing_eval_id) = &request.eval_id
        {
            let eval_rec = self
                .store
                .get_eval_run(existing_eval_id)
                .await?
                .ok_or_else(|| {
                    EvalError::NotFound(format!("eval not found: {existing_eval_id}"))
                })?;
            if eval_rec.system != request.system
                || eval_rec.candidate_release != request.candidate_release
            {
                return Err(EvalError::Invalid(
                    "referenced eval_id does not match gate system/candidate_release".into(),
                ));
            }
            if resolved_baseline.is_some() && resolved_baseline != eval_rec.baseline_release {
                return Err(EvalError::Invalid(
                    "referenced eval baseline_release does not match gate baseline_release".into(),
                ));
            }
            if request.guard_before_activation == Some(true) && eval_rec.request.case_host.is_none()
            {
                return Err(EvalError::Invalid(
                    "pre-activation guards require an independent case Host".into(),
                ));
            }
            self.validate_case_host(eval_rec.request.case_host.as_deref(), &request.guard_cases)?;
            if let Some(requirement) = &eval_rec.request.thresholds.candidate_direct_result {
                requirement.validate_gate(&candidate_bundle, &eval_rec.request, &request)?;
            }
            resolved_baseline = eval_rec.baseline_release.clone();
            (existing_eval_id.clone(), eval_rec.program, None)
        } else if let Some(mut eval_req) = request.eval.clone() {
            if eval_req.eval_id.is_none() {
                eval_req.eval_id = Some(derive_inline_eval_id(&gate_id));
            }
            if eval_req.baseline_release.is_none() {
                eval_req.baseline_release = resolved_baseline.clone();
            }
            eval_req.validate()?;
            self.validate_case_host(eval_req.case_host.as_deref(), &eval_req.cases)?;
            if request.guard_before_activation == Some(true) && eval_req.case_host.is_none() {
                return Err(EvalError::Invalid(
                    "pre-activation guards require an independent case Host".into(),
                ));
            }
            self.validate_case_host(eval_req.case_host.as_deref(), &request.guard_cases)?;
            validate_cases_eager(&eval_req.cases, ctx.state_dir()).await?;
            if let Some(requirement) = &eval_req.thresholds.candidate_direct_result {
                requirement.validate_gate(&candidate_bundle, &eval_req, &request)?;
            }
            if !candidate_bundle
                .document
                .programs
                .contains_key(&eval_req.program)
            {
                return Err(EvalError::Invalid(format!(
                    "program `{}` not found in candidate release `{}`",
                    eval_req.program, eval_req.candidate_release
                )));
            }
            if let Some(base) = &eval_req.baseline_release {
                let _ = load_release_for_system(ctx, &eval_req.system, base).await?;
                if resolved_baseline
                    .as_ref()
                    .is_some_and(|gate_base| gate_base != base)
                {
                    return Err(EvalError::Invalid(
                        "inline eval baseline_release does not match gate baseline_release".into(),
                    ));
                }
                resolved_baseline = Some(base.clone());
            }
            let eval_id = eval_req
                .eval_id
                .clone()
                .unwrap_or_else(|| derive_inline_eval_id(&gate_id));
            let eval_program = eval_req.program.clone();
            let eval_req_digest = content_digest(&eval_req)?;
            let init_diag = EvalDiagnosis::pending(
                eval_id.clone(),
                EvalStage::Queued,
                EvalSubject {
                    system: eval_req.system.clone(),
                    program: eval_req.program.clone(),
                    candidate_release: eval_req.candidate_release.clone(),
                    baseline_release: resolved_baseline.clone(),
                    changed_modules: Vec::new(),
                },
                eval_req.cases.len(),
            );
            (
                eval_id,
                eval_program,
                Some((eval_req_digest, eval_req, init_diag)),
            )
        } else {
            return Err(EvalError::Invalid(
                "gate promotion requires eval_id or inline eval".into(),
            ));
        };

        if active
            .as_ref()
            .is_some_and(|current| resolved_baseline.as_ref() != Some(&current.release))
        {
            return Err(EvalError::Invalid(
                "promotion baseline does not match the active release".into(),
            ));
        }
        if !request.guard_cases.is_empty() {
            let effective_guard_program = request
                .guard_program
                .as_deref()
                .unwrap_or(eval_program.as_str());
            if !candidate_bundle
                .document
                .programs
                .contains_key(effective_guard_program)
            {
                return Err(EvalError::Invalid(format!(
                    "guard_program `{effective_guard_program}` not found in candidate release `{}`",
                    request.candidate_release
                )));
            }
        }

        let (record, created) = self
            .store
            .insert_gate_with_inline_eval(
                gate_id,
                req_digest,
                resolved_baseline,
                expected_generation,
                eval_id,
                PromotionGateState::Candidate,
                request,
                inline_eval,
            )
            .await?;

        Ok((GateStatusView::from(&record), created))
    }

    /// Inspect a promotion gate (`GET /api/v1/gates/{gate_id}?wait_ms=...`).
    pub async fn inspect_gate(&self, gate_id: &str, wait_ms: u64) -> Result<GateStatusView> {
        let clamped_wait = wait_ms.min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped_wait);
        let mut rx = self.store.observe();

        loop {
            let observed = *rx.borrow_and_update();
            let record = self
                .store
                .get_gate(gate_id)
                .await?
                .ok_or_else(|| EvalError::NotFound(format!("gate not found: {gate_id}")))?;
            let view = GateStatusView::from(&record);
            if record.state.is_terminal() || clamped_wait == 0 {
                return Ok(view);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(view);
            }
            if *rx.borrow_and_update() != observed {
                continue;
            }
            let wait_res = tokio::select! {
                biased;
                _ = self.engine_stop.cancelled() => return Ok(view),
                _ = tokio::time::sleep(remaining) => return Ok(view),
                changed = rx.changed() => changed,
            };
            if wait_res.is_err() {
                return Ok(view);
            }
        }
    }

    /// Abort an in-progress promotion gate (`POST /api/v1/gates/{gate_id}/abort`).
    pub async fn abort_gate(
        &self,
        gate_id: &str,
        request: GateAbortRequest,
    ) -> Result<(GateStatusView, bool)> {
        request.validate()?;
        let (record, already_terminal) = self
            .store
            .request_gate_abort(gate_id, request.reason)
            .await?;
        Ok((GateStatusView::from(&record), already_terminal))
    }

    pub(super) async fn is_gate_aborted(&self, gate_id: &str) -> Result<bool> {
        Ok(self
            .store
            .get_gate(gate_id)
            .await?
            .is_some_and(|g| g.abort_requested))
    }

    pub(super) async fn mark_eval_aborted(&self, eval_id: &str) -> Result<()> {
        let Some(rec) = self.store.get_eval_run(eval_id).await? else {
            return Ok(());
        };
        let mut diag = diagnosis_for_record(&rec)?;
        if diag.verdict.is_terminal() {
            return Ok(());
        }
        diag.verdict = EvalVerdict::Aborted;
        diag.stage = EvalStage::Completed;
        self.store
            .complete_eval_run(eval_id, &diag, Some("aborted".into()))
            .await
    }

    pub(super) async fn block_eval_case(
        &self,
        eval_id: &str,
        block: CaseContinuationBlock,
    ) -> Result<()> {
        let rec = self
            .store
            .get_eval_run(eval_id)
            .await?
            .ok_or_else(|| EvalError::NotFound("blocked evaluation disappeared".into()))?;
        let mut diag = diagnosis_for_record(&rec)?;
        if diag.verdict.is_terminal() {
            return Ok(());
        }
        diag.verdict = EvalVerdict::Error;
        diag.stage = EvalStage::Completed;
        diag.primary_failure_class = Some(FailureClass::CaseContinuationBlocked);
        diag.case_continuation_block = Some(block);
        let diag = diag.compact_to_budget()?;
        self.store
            .complete_eval_run(eval_id, &diag, Some("case_continuation_blocked".into()))
            .await
    }

    pub(super) async fn block_guard_case(
        &self,
        gate: &PromotionGateRecord,
        program: &str,
        guard_eval_key: &str,
        pre_activation: bool,
        block: CaseContinuationBlock,
    ) -> Result<()> {
        let subject = EvalSubject {
            system: gate.system.clone(),
            program: program.into(),
            candidate_release: gate.candidate_release.clone(),
            baseline_release: gate.baseline_release.clone(),
            changed_modules: Vec::new(),
        };
        let mut diag = EvalDiagnosis::pending(
            guard_eval_key.into(),
            EvalStage::GuardCheck,
            subject,
            gate.request.guard_cases.len(),
        );
        diag.verdict = EvalVerdict::Error;
        diag.primary_failure_class = Some(FailureClass::CaseContinuationBlocked);
        diag.case_continuation_block = Some(block);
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
                Some("case_continuation_blocked".into()),
            )
            .await
    }

    pub(super) async fn mark_eval_error(&self, eval_id: &str, message: &str) -> Result<()> {
        let Some(rec) = self.store.get_eval_run(eval_id).await? else {
            return Ok(());
        };
        let mut diag = diagnosis_for_record(&rec)?;
        if diag.verdict.is_terminal() {
            return Ok(());
        }
        diag.verdict = EvalVerdict::Error;
        diag.stage = EvalStage::Completed;
        diag.primary_failure_class = Some(FailureClass::RunFailed);
        diag.ab_summary
            .threshold_breaches
            .push(truncate_utf8_prefix(message, 256));
        let diag = diag.compact_to_budget()?;
        self.store
            .complete_eval_run(eval_id, &diag, Some(truncate_utf8_prefix(message, 512)))
            .await
    }
}
