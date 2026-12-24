//! Trusted experiment profiles are supplied by the Host, never by a candidate.
use super::{candidate::BuildTargetConfig, ensure_root_run, forbidden, validate_target_token};
use nofy_agent_eval::{
    CaseContinuationPolicy, ChangePolicy, EVAL_SPEC_PROTOCOL, EvalApprovalPolicy, EvalCaseSpec,
    EvalEngine, EvalRunRequest, EvalThresholds, EvalVerdict, GateAbortRequest, GatePromoteRequest,
    NativeCaseBudgetCeiling,
};
use nofy_agent_host::{HostError, Result, extension::KernelContext};
use nofy_agent_runtime::{
    RunContext,
    registry::ModuleDefinition,
    system::{ProgramDefinition, SystemBundle, content_digest},
};
use nofy_protocol::{
    ErrorCode, EvalInspectInput, EvalRunInput, GateAbortInput, GatePromoteInput, GateStatusInput,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Opt-in campaign semantics. All trials share an explicitly authorized
/// baseline and compete for a single durable final guard. Legacy profiles
/// retain their per-round rolling promotion behavior and identity.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvolutionCampaign {
    Formation,
    Optimization {
        baseline_release: String,
        baseline_generation: nofy_protocol::ExactU64,
    },
}

/// A static, conservative operator-approved envelope for this exact campaign.
/// Fixed slots and at most one final guard bind the number of case
/// authorities. This is not a provider invoice, shared account quota,
/// confirmed token use, or the builder's own root budget.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CampaignBudgetEnvelope {
    pub case_ceiling: NativeCaseBudgetCeiling,
    pub max_case_authorities: u64,
    pub max_model_calls: u64,
    pub max_total_tokens: u64,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
struct CampaignBudgetPlan {
    case_authorities_upper_bound: u64,
    native_model_calls_upper_bound: u64,
    native_total_tokens_upper_bound: u64,
}

impl CampaignBudgetEnvelope {
    fn plan(self, spec: &EvolutionProfile) -> Result<CampaignBudgetPlan> {
        self.case_ceiling
            .validate()
            .map_err(|e| e.into_host_error())?;
        let arms = match spec.campaign {
            Some(EvolutionCampaign::Formation) => 1u64,
            Some(EvolutionCampaign::Optimization { .. }) => 2u64,
            None => {
                return Err(HostError::Invalid(
                    "campaign budget requires an explicit formation or optimization campaign"
                        .into(),
                ));
            }
        };
        if spec.case_continuation != Some(CaseContinuationPolicy::RequireObservedClosure)
            || (spec.allow_promotion && spec.guard_before_activation != Some(true))
        {
            return Err(HostError::Invalid("campaign budget requires strict independent continuation and pre-activation guards".into()));
        }
        let overflow = || HostError::Invalid("campaign native budget arithmetic overflow".into());
        let cases = u64::from(spec.round_limit)
            .checked_mul(arms)
            .and_then(|v| v.checked_mul(spec.cases.len() as u64))
            .and_then(|v| {
                v.checked_add(if spec.allow_promotion {
                    spec.guard_cases.len() as u64
                } else {
                    0
                })
            })
            .ok_or_else(overflow)?;
        let calls = cases
            .checked_mul(self.case_ceiling.max_model_calls)
            .ok_or_else(overflow)?;
        let tokens = cases
            .checked_mul(self.case_ceiling.max_total_tokens)
            .ok_or_else(overflow)?;
        if cases > self.max_case_authorities
            || calls > self.max_model_calls
            || tokens > self.max_total_tokens
        {
            return Err(HostError::Invalid(
                "campaign budget does not cover all authorized case slots".into(),
            ));
        }
        Ok(CampaignBudgetPlan {
            case_authorities_upper_bound: cases,
            native_model_calls_upper_bound: calls,
            native_total_tokens_upper_bound: tokens,
        })
    }
}

/// One host-authorized campaign. Immutable profile content forms its identity.
/// Independent training and guard cases are never accepted from the optimizing model.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvolutionProfile {
    pub id: String,
    pub system: String,
    pub program: String,
    pub round_limit: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign: Option<EvolutionCampaign>,
    pub cases: Vec<EvalCaseSpec>,
    pub thresholds: EvalThresholds,
    pub change_policy: ChangePolicy,
    pub guard_cases: Vec<EvalCaseSpec>,
    pub guard_thresholds: EvalThresholds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_before_activation: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<EvalApprovalPolicy>,
    #[serde(default)]
    pub allow_promotion: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_host: Option<String>,
    /// An explicit operator decision and part of the immutable profile identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_continuation: Option<CaseContinuationPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_budget: Option<CampaignBudgetEnvelope>,
}
impl EvolutionProfile {
    /// Exact immutable gate identity usable by trusted independent case assertions.
    /// Explicit campaigns share one final gate across all authorized trial rounds.
    pub fn gate_id_for_round(&self, round: u16) -> Result<String> {
        let profile = Profile::new(self.clone())?;
        if !(1..=profile.spec.round_limit).contains(&round) {
            return Err(HostError::Invalid("evolution round outside profile".into()));
        }
        Ok(profile.gate_id(round))
    }
}
struct Profile {
    spec: EvolutionProfile,
    identity: String,
    // One admission at a time within this Host's trusted profile. Durable
    // Eval records, not this mutex, decide after restart whether to proceed.
    admission: tokio::sync::Mutex<()>,
    budget_plan: Option<CampaignBudgetPlan>,
}
impl Profile {
    fn new(mut spec: EvolutionProfile) -> Result<Self> {
        let approval = spec
            .approval_policy
            .unwrap_or(EvalApprovalPolicy::FailOnPause);
        if approval == EvalApprovalPolicy::AutoApproveEffects
            && spec
                .cases
                .iter()
                .chain(&spec.guard_cases)
                .any(|c| c.workspace.is_none())
        {
            return Err(HostError::Invalid(
                "automatic evaluation effect approval requires an isolated workspace fixture for every case".into(),
            ));
        }
        for case in spec.cases.iter_mut().chain(&mut spec.guard_cases) {
            case.approval_policy = Some(approval);
        }
        // Preserve the existing canonical profile identity for the default policy.
        spec.approval_policy = (approval != EvalApprovalPolicy::FailOnPause).then_some(approval);
        for id in [&spec.id, &spec.system, &spec.program] {
            validate_target_token(id, "evolution profile identity")?;
        }
        if !(1..=32).contains(&spec.round_limit)
            || spec.cases.is_empty()
            || spec.guard_cases.is_empty()
            || spec.cases.len() > 256
            || spec.guard_cases.len() > 256
        {
            return Err(HostError::Invalid(
                "evolution profile requires 1..=32 rounds and bounded non-empty eval/guard suites"
                    .into(),
            ));
        }
        if spec.thresholds.min_pass_rate.unwrap_or(0.0) <= 0.0
            || spec.guard_thresholds.min_pass_rate.unwrap_or(0.0) <= 0.0
        {
            return Err(HostError::Invalid(
                "evolution profile requires positive eval and guard pass thresholds".into(),
            ));
        }
        let mut ids = BTreeSet::new();
        for case in spec.cases.iter().chain(&spec.guard_cases) {
            case.validate().map_err(|e| e.into_host_error())?;
            if !ids.insert(&case.id) {
                return Err(HostError::Invalid(
                    "training and guard case identities must be distinct".into(),
                ));
            }
        }
        spec.thresholds
            .validate()
            .map_err(|e| e.into_host_error())?;
        spec.guard_thresholds
            .validate()
            .map_err(|e| e.into_host_error())?;
        spec.change_policy
            .validate()
            .map_err(|e| e.into_host_error())?;
        if spec.case_continuation.is_some() && spec.case_host.is_none() {
            return Err(HostError::Invalid(
                "case continuation policy requires independent case evaluation".into(),
            ));
        }
        if spec.guard_before_activation == Some(true) && spec.case_host.is_none() {
            return Err(HostError::Invalid(
                "pre-activation guards require independent case evaluation".into(),
            ));
        }
        if let Some(campaign) = &spec.campaign {
            if spec.case_host.is_none() {
                return Err(HostError::Invalid(
                    "explicit evolution campaigns require independent case evaluation".into(),
                ));
            }
            match campaign {
                EvolutionCampaign::Formation => {
                    if spec.thresholds.min_pass_rate_delta.is_some()
                        || spec.thresholds.min_token_savings_if_equal_pass.is_some()
                        || {
                            let c = &spec.thresholds.relative_cost_bounds;
                            [
                                c.max_token_ratio,
                                c.max_input_token_ratio,
                                c.max_output_token_ratio,
                                c.max_wall_ms_ratio,
                                c.max_steps_ratio,
                                c.max_tool_calls_ratio,
                            ]
                            .iter()
                            .any(Option::is_some)
                        }
                    {
                        return Err(HostError::Invalid(
                            "formation cannot claim relative improvement without a baseline".into(),
                        ));
                    }
                }
                EvolutionCampaign::Optimization {
                    baseline_release,
                    baseline_generation,
                } => {
                    if baseline_release.len() != 64
                        || !baseline_release
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        || baseline_generation.value() == 0
                        || !spec.thresholds.forbid_any_regression
                        || (spec.thresholds.min_token_savings_if_equal_pass.is_none()
                            && spec.thresholds.min_pass_rate_delta.unwrap_or(0.0) <= 0.0)
                    {
                        return Err(HostError::Invalid(
                            "optimization requires an exact active baseline, no regression and a strict paired improvement threshold".into(),
                        ));
                    }
                }
            }
        }
        let budget_plan = spec
            .campaign_budget
            .map(|budget| budget.plan(&spec))
            .transpose()?;
        let identity = content_digest(&spec)?;
        Ok(Self {
            spec,
            identity,
            admission: tokio::sync::Mutex::new(()),
            budget_plan,
        })
    }
    fn eval_id(&self, round: u16) -> String {
        format!("rsi-{}-{round}", self.identity)
    }
    fn gate_id(&self, round: u16) -> String {
        // Zero is not a trial round. It names the unique final selection in
        // an explicit campaign, persisted by the existing Eval gate store.
        let slot = if self.spec.campaign.is_some() {
            0
        } else {
            round
        };
        format!("rsi-gate-{}-{slot}", self.identity)
    }
    fn gate_slots(&self) -> std::ops::RangeInclusive<u16> {
        1..=if self.spec.campaign.is_some() {
            1
        } else {
            self.spec.round_limit
        }
    }
    fn validate_baseline(&self, release: Option<&str>, generation: u64) -> Result<()> {
        let valid = match &self.spec.campaign {
            None => true,
            Some(EvolutionCampaign::Formation) => release.is_none() && generation == 0,
            Some(EvolutionCampaign::Optimization {
                baseline_release,
                baseline_generation,
            }) => {
                release == Some(baseline_release.as_str())
                    && generation == baseline_generation.value()
            }
        };
        if !valid {
            return Err(forbidden(
                "evolution_campaign_baseline",
                "active release and generation must match the immutable campaign baseline",
            ));
        }
        Ok(())
    }
    fn round_for(&self, id: &str, gate: bool) -> Option<u16> {
        (1..=self.spec.round_limit).find(|round| {
            if gate {
                self.gate_id(*round) == id
            } else {
                self.eval_id(*round) == id
            }
        })
    }
    fn eval_request(
        &self,
        round: u16,
        candidate: String,
        baseline: Option<String>,
        generation: u64,
    ) -> EvalRunRequest {
        EvalRunRequest {
            protocol: EVAL_SPEC_PROTOCOL.into(),
            eval_id: Some(self.eval_id(round)),
            system: self.spec.system.clone(),
            program: self.spec.program.clone(),
            candidate_release: candidate,
            baseline_release: baseline,
            change_policy: self.spec.change_policy.clone(),
            cases: self.spec.cases.clone(),
            thresholds: self.spec.thresholds.clone(),
            use_baseline_cache: false,
            case_host: self.spec.case_host.clone(),
            case_continuation: self.spec.case_continuation,
            case_timeout_ms: None,
            approval_policy: Some(
                self.spec
                    .approval_policy
                    .unwrap_or(EvalApprovalPolicy::FailOnPause),
            ),
            idempotency_key: Some(format!("rsi-generation-{generation}")),
        }
    }
}

pub(super) struct EvolutionService {
    engine: EvalEngine,
    profiles: BTreeMap<String, Profile>,
}
impl EvolutionService {
    pub(super) fn new(engine: EvalEngine, profiles: Vec<EvolutionProfile>) -> Result<Self> {
        if profiles.len() > 64 {
            return Err(HostError::Invalid("too many evolution profiles".into()));
        }
        let mut map = BTreeMap::new();
        for profile in profiles {
            let profile = Profile::new(profile)?;
            engine
                .validate_case_host(profile.spec.case_host.as_deref(), &profile.spec.cases)
                .map_err(|e| e.into_host_error())?;
            engine
                .validate_case_host(profile.spec.case_host.as_deref(), &profile.spec.guard_cases)
                .map_err(|e| e.into_host_error())?;
            if let Some(budget) = profile.spec.campaign_budget {
                let host = profile.spec.case_host.as_deref().ok_or_else(|| {
                    HostError::Invalid("campaign budget requires an independent case Host".into())
                })?;
                let installed = engine
                    .native_case_budget(host)
                    .map_err(|e| e.into_host_error())?;
                if !budget.case_ceiling.covers(installed) {
                    return Err(HostError::Invalid(
                        "case provider ceiling exceeds approved campaign case ceiling".into(),
                    ));
                }
            }
            if map.insert(profile.spec.id.clone(), profile).is_some() {
                return Err(HostError::Invalid("duplicate evolution profile".into()));
            }
        }
        Ok(Self {
            engine,
            profiles: map,
        })
    }
    pub(super) fn validate_target(&self, target: &BuildTargetConfig) -> Result<()> {
        if let Some(id) = &target.evaluation_profile {
            let profile = self.profiles.get(id).ok_or_else(|| {
                forbidden(
                    "evolution_profile_unavailable",
                    "host evolution profile not found",
                )
            })?;
            if target
                .structure
                .as_ref()
                .is_some_and(|grant| grant.entry_program != profile.spec.program)
            {
                return Err(forbidden(
                    "evolution_structure_entry",
                    "trusted evolution program must match the structural entry grant",
                ));
            }
            if profile.spec.system != target.system {
                return Err(forbidden(
                    "evolution_profile_system",
                    "profile system does not match build target",
                ));
            }
        }
        Ok(())
    }
    pub(super) fn describe(&self, targets: &[BuildTargetConfig]) -> Vec<Value> {
        targets.iter().filter_map(|t|t.evaluation_profile.as_ref()).filter_map(|id|self.profiles.get(id)).map(|p|
            json!({"id":p.spec.id,"system":p.spec.system,"program":p.spec.program,"round_limit":p.spec.round_limit,"allow_promotion":p.spec.allow_promotion,
            "campaign":p.spec.campaign,"final_guard_one_shot":p.spec.campaign.is_some(),
            "case_continuation":p.spec.case_continuation,
            "campaign_budget":p.spec.campaign_budget,"campaign_budget_plan":p.budget_plan,
            "round_input":"eval_id must be a decimal round number within round_limit; omit all suite overrides and pass cases: []; inspect the returned eval_id"})).collect()
    }
    fn target<'a>(
        &'a self,
        targets: &'a [BuildTargetConfig],
        system: &str,
    ) -> Result<(&'a BuildTargetConfig, &'a Profile)> {
        for t in targets.iter().filter(|t| t.system == system) {
            if let Some(p) = t
                .evaluation_profile
                .as_ref()
                .and_then(|id| self.profiles.get(id))
            {
                return Ok((t, p));
            }
        }
        Err(forbidden(
            "evolution_profile_denied",
            "system is outside trusted evolution targets",
        ))
    }
    fn identify<'a>(
        &'a self,
        targets: &[BuildTargetConfig],
        id: &str,
        gate: bool,
    ) -> Result<(&'a Profile, u16)> {
        for p in targets
            .iter()
            .filter_map(|t| t.evaluation_profile.as_ref())
            .filter_map(|id| self.profiles.get(id))
        {
            if let Some(round) = p.round_for(id, gate) {
                return Ok((p, round));
            }
        }
        Err(forbidden(
            "evolution_receipt_denied",
            "evaluation/gate is outside the authorized campaign",
        ))
    }
    async fn baseline(ctx: &KernelContext, system: &str) -> Result<Option<(String, u64)>> {
        Ok(ctx.control().inspect().await?.and_then(|c| {
            c.data
                .active
                .get(system)
                .map(|a| (a.release.clone(), a.generation))
        }))
    }
    async fn load_eval(&self, p: &Profile, round: u16) -> Result<nofy_agent_eval::EvalRunRecord> {
        let rec = self
            .engine
            .store()
            .get_eval_run(&p.eval_id(round))
            .await
            .map_err(|e| e.into_host_error())?
            .ok_or(HostError::NotFound)?;
        let generation = eval_generation(&rec)?;
        p.validate_baseline(rec.baseline_release.as_deref(), generation)?;
        let expected = p.eval_request(
            round,
            rec.candidate_release.clone(),
            rec.baseline_release.clone(),
            generation,
        );
        if rec.request != expected {
            return Err(forbidden(
                "evolution_evidence_mismatch",
                "evaluation does not bind the trusted profile",
            ));
        }
        Ok(rec)
    }

    async fn check_continuation_rounds(&self, p: &Profile, required_through: u16) -> Result<()> {
        if p.spec.case_continuation.is_none() {
            return Ok(());
        }
        for round in 1..=p.spec.round_limit {
            let existing = self
                .engine
                .store()
                .get_eval_run(&p.eval_id(round))
                .await
                .map_err(|e| e.into_host_error())?;
            if existing.is_none() {
                if round <= required_through {
                    return Err(forbidden(
                        "evolution_prior_round_missing",
                        "strict campaign requires sequential rounds",
                    ));
                }
                continue;
            }
            let rec = self.load_eval(p, round).await?;
            if !matches!(rec.verdict.as_deref(), Some("passed" | "rejected")) {
                return Err(forbidden(
                    "evolution_campaign_continuation_blocked",
                    "an earlier or concurrent evaluation has not completed quality evaluation; retained authorities remain preserved",
                ));
            }
        }
        for round in p.gate_slots() {
            if let Some(gate) = self
                .engine
                .store()
                .get_gate(&p.gate_id(round))
                .await
                .map_err(|e| e.into_host_error())?
            {
                let gate = self.load_gate(p, &gate.gate_id).await?;
                let guard_quality_complete = gate.guard_diagnosis.as_ref().is_some_and(|d| {
                    d.case_continuation_block.is_none()
                        && matches!(d.verdict, EvalVerdict::Passed | EvalVerdict::Rejected)
                });
                if !guard_quality_complete
                    || !matches!(
                        gate.state,
                        nofy_agent_eval::PromotionGateState::Accepted
                            | nofy_agent_eval::PromotionGateState::Rejected
                            | nofy_agent_eval::PromotionGateState::RolledBack
                    )
                {
                    return Err(forbidden(
                        "evolution_campaign_continuation_blocked",
                        "a guard is incomplete or retained; no new trial or selection is authorized",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) async fn submit(
        &self,
        ctx: &KernelContext,
        targets: &[BuildTargetConfig],
        input: EvalRunInput,
        run: &RunContext,
    ) -> Result<Value> {
        ensure_root_run(run)?;
        let (target, p) = self.target(targets, &input.system)?;
        if input.program != p.spec.program
            || input
                .protocol
                .as_deref()
                .is_some_and(|v| v != EVAL_SPEC_PROTOCOL)
            || !input.cases.is_empty()
            || input.thresholds.is_some()
            || input.change_policy.is_some()
            || input.use_baseline_cache.is_some()
            || input.case_host.is_some()
            || input.case_timeout_ms.is_some()
            || input.approval_policy.is_some()
            || input.idempotency_key.is_some()
        {
            return Err(forbidden(
                "evolution_suite_override",
                "evaluation uses the host-owned profile; no supplied cases or thresholds",
            ));
        }
        let round = input
            .eval_id
            .as_deref()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|v| (1..=p.spec.round_limit).contains(v))
            .ok_or_else(|| {
                HostError::Invalid("eval_id must name a configured decimal round".into())
            })?;
        let _admission = if p.spec.case_continuation.is_some() {
            Some(p.admission.lock().await)
        } else {
            None
        };
        // Retry uses the original stored request, not the newly active generation.
        if self
            .engine
            .store()
            .get_eval_run(&p.eval_id(round))
            .await
            .map_err(|e| e.into_host_error())?
            .is_some()
        {
            let rec = self.load_eval(p, round).await?;
            if rec.candidate_release != input.candidate_release
                || input
                    .baseline_release
                    .as_ref()
                    .is_some_and(|b| Some(b) != rec.baseline_release.as_ref())
            {
                return Err(nofy_agent_host::extension::structured_error(
                    ErrorCode::Conflict,
                    "evolution round already bound to another candidate",
                    json!({"reason":"evolution_round_conflict"}),
                ));
            }
            return Ok(
                json!({"eval_id":rec.eval_id,"status":rec.status,"stage":rec.stage,
                "system":rec.system,"program":rec.program,"candidate_release":rec.candidate_release,
                "baseline_release":rec.baseline_release,"baseline_generation":eval_generation(&rec)?.to_string()}),
            );
        }
        self.check_continuation_rounds(p, round - 1).await?;
        // This admission check avoids starting new trials after final selection.
        // The single gate primary key, not this preflight, is the atomic
        // exclusion against a second holdout evaluation.
        if p.spec.campaign.is_some()
            && self
                .engine
                .store()
                .get_gate(&p.gate_id(round))
                .await
                .map_err(|e| e.into_host_error())?
                .is_some()
        {
            return Err(forbidden(
                "evolution_campaign_sealed",
                "final guard selection already exists",
            ));
        }
        // Require the immutable published release to match the authorized project snapshot.
        let bundle = super::candidate::prepare(
            ctx,
            targets,
            nofy_protocol::ReleaseSource {
                project_id: Some(target.project_id.clone()),
                ..Default::default()
            },
            Some(&target.system),
            run,
        )
        .await?;
        if bundle.digest != input.candidate_release {
            return Err(forbidden(
                "evolution_candidate_mismatch",
                "candidate must match the current checked and published project",
            ));
        }
        let published = ctx.control().export(&bundle.digest).await?;
        if p.spec.case_host.is_none() {
            reject_live_authoring(&published)?;
        }
        let active = Self::baseline(ctx, &input.system).await?;
        let generation = active.as_ref().map(|v| v.1).unwrap_or(0);
        let baseline = active.map(|v| v.0);
        p.validate_baseline(baseline.as_deref(), generation)?;
        if matches!(
            &p.spec.campaign,
            Some(EvolutionCampaign::Optimization { .. })
        ) && baseline.as_deref() == Some(bundle.digest.as_str())
        {
            return Err(forbidden(
                "evolution_unchanged_candidate",
                "optimization requires a different locked candidate",
            ));
        }
        if input
            .baseline_release
            .as_ref()
            .is_some_and(|b| Some(b) != baseline.as_ref())
        {
            return Err(forbidden(
                "evolution_baseline_mismatch",
                "baseline is no longer active",
            ));
        }
        if p.spec.case_host.is_none()
            && let Some(base) = &baseline
        {
            reject_live_authoring(&ctx.control().export(base).await?)?;
        }
        if p.budget_plan.is_some() {
            let host = p.spec.case_host.as_deref().ok_or_else(|| {
                HostError::Invalid("campaign budget requires an independent case Host".into())
            })?;
            self.engine
                .preflight_budgeted_case_bundle(host, &published)
                .map_err(|e| e.into_host_error())?;
            if let Some(base) = &baseline {
                let baseline_bundle = ctx.control().export(base).await?;
                self.engine
                    .preflight_budgeted_case_bundle(host, &baseline_bundle)
                    .map_err(|e| e.into_host_error())?;
            }
        }
        let request = p.eval_request(round, bundle.digest, baseline, generation);
        let (receipt, _) = if p.spec.campaign.is_some() {
            self.engine.submit_eval_exact_baseline(ctx, request).await
        } else {
            self.engine.submit_eval(ctx, request).await
        }
        .map_err(|e| e.into_host_error())?;
        // Explicit campaigns bind the stored baseline exactly. A competing
        // activation can only affect the later generation CAS, not create a
        // surprise comparison arm.
        p.validate_baseline(receipt.baseline_release.as_deref(), generation)?;
        let mut value = json!(receipt);
        value
            .as_object_mut()
            .ok_or_else(|| HostError::Invalid("evaluation receipt is not an object".into()))?
            .insert("baseline_generation".into(), json!(generation.to_string()));
        Ok(value)
    }
    pub(super) async fn inspect(
        &self,
        targets: &[BuildTargetConfig],
        input: EvalInspectInput,
        run: &RunContext,
    ) -> Result<Value> {
        ensure_root_run(run)?;
        let (p, round) = self.identify(targets, &input.eval_id, false)?;
        self.load_eval(p, round).await?;
        if input.include_cases.unwrap_or(false) || input.case_arm.is_some() {
            return Err(forbidden(
                "evolution_case_dump_denied",
                "use the compact trusted diagnosis",
            ));
        }
        let wait = input.wait_ms.unwrap_or(0);
        if wait > nofy_agent_eval::spec::MAX_WAIT_MS {
            return Err(HostError::Invalid(
                "wait_ms exceeds the evaluation limit".into(),
            ));
        }
        Ok(json!(
            self.engine
                .inspect_eval(&input.eval_id, wait)
                .await
                .map_err(|e| e.into_host_error())?
        ))
    }
    fn gate_request(
        p: &Profile,
        round: u16,
        record: &nofy_agent_eval::EvalRunRecord,
    ) -> Result<GatePromoteRequest> {
        let generation = eval_generation(record)?;
        Ok(GatePromoteRequest {
            protocol: EVAL_SPEC_PROTOCOL.into(),
            gate_id: Some(p.gate_id(round)),
            system: p.spec.system.clone(),
            candidate_release: record.candidate_release.clone(),
            baseline_release: record.baseline_release.clone(),
            expected_generation: None,
            expected_revision: Some(nofy_protocol::ExactU64::new(generation)),
            eval_id: Some(record.eval_id.clone()),
            eval: None,
            guard_cases: p.spec.guard_cases.clone(),
            guard_program: Some(p.spec.program.clone()),
            guard_thresholds: Some(p.spec.guard_thresholds.clone()),
            guard_before_activation: p.spec.guard_before_activation,
            idempotency_key: None,
        })
    }
    async fn load_gate(
        &self,
        p: &Profile,
        gate_id: &str,
    ) -> Result<nofy_agent_eval::PromotionGateRecord> {
        let g = self
            .engine
            .store()
            .get_gate(gate_id)
            .await
            .map_err(|e| e.into_host_error())?
            .ok_or(HostError::NotFound)?;
        // A shared final gate must be bound to the actual selected trial
        // recorded in the durable gate, not the first matching round number.
        let round = g
            .eval_id
            .as_deref()
            .and_then(|id| p.round_for(id, false))
            .ok_or_else(|| {
                forbidden(
                    "evolution_gate_mismatch",
                    "gate has no authorized selected trial",
                )
            })?;
        let rec = self.load_eval(p, round).await?;
        if g.gate_id != p.gate_id(round) || g.request != Self::gate_request(p, round, &rec)? {
            return Err(forbidden(
                "evolution_gate_mismatch",
                "gate is not the authorized profile gate",
            ));
        }
        Ok(g)
    }
    pub(super) async fn promote(
        &self,
        ctx: &KernelContext,
        targets: &[BuildTargetConfig],
        input: GatePromoteInput,
        run: &RunContext,
    ) -> Result<Value> {
        ensure_root_run(run)?;
        let eval_id = input
            .eval_id
            .as_deref()
            .ok_or_else(|| HostError::Invalid("gate requires trusted eval_id".into()))?;
        let (p, round) = self.identify(targets, eval_id, false)?;
        if !p.spec.allow_promotion
            || input.system != p.spec.system
            || input.eval.is_some()
            || input.guard_cases.is_some()
            || input.guard_program.is_some()
            || input.guard_thresholds.is_some()
            || input.guard_before_activation.is_some()
            || input.idempotency_key.is_some()
            || input
                .gate_id
                .as_ref()
                .is_some_and(|id| id != &p.gate_id(round))
            || input
                .protocol
                .as_deref()
                .is_some_and(|v| v != EVAL_SPEC_PROTOCOL)
        {
            return Err(forbidden(
                "evolution_gate_override",
                "promotion requires an authorized profile and fixed independent guard suite",
            ));
        }
        let _admission = if p.spec.case_continuation.is_some() {
            Some(p.admission.lock().await)
        } else {
            None
        };
        let rec = self.load_eval(p, round).await?;
        if rec.verdict.as_deref() != Some(EvalVerdict::Passed.as_str())
            || rec.candidate_release != input.candidate_release
            || input
                .baseline_release
                .as_ref()
                .is_some_and(|b| Some(b) != rec.baseline_release.as_ref())
            || input.expected_revision.map(|v| v.value()) != Some(eval_generation(&rec)?)
        {
            return Err(forbidden(
                "evolution_promotion_evidence",
                "candidate, passed evaluation and exact baseline generation must agree",
            ));
        }
        let request = Self::gate_request(p, round, &rec)?;
        if self
            .engine
            .store()
            .get_gate(&p.gate_id(round))
            .await
            .map_err(|e| e.into_host_error())?
            .is_some()
        {
            let g = self.load_gate(p, &p.gate_id(round)).await?;
            if g.request != request {
                return Err(nofy_agent_host::extension::structured_error(
                    ErrorCode::Conflict,
                    "final guard already bound to another trial",
                    json!({"reason":"evolution_final_selection_conflict"}),
                ));
            }
            return gate_projection(nofy_agent_eval::GateStatusView::from(&g));
        }
        self.check_continuation_rounds(p, round).await?;
        let active = Self::baseline(ctx, &input.system).await?;
        if active.as_ref().map(|a| &a.0) != rec.baseline_release.as_ref()
            || active.map(|a| a.1).unwrap_or(0) != eval_generation(&rec)?
        {
            return Err(nofy_agent_host::extension::structured_error(
                ErrorCode::Conflict,
                "active generation changed since evaluation",
                json!({"reason":"evolution_baseline_changed"}),
            ));
        }
        let (view, _) = self
            .engine
            .submit_gate(ctx, request)
            .await
            .map_err(|e| e.into_host_error())?;
        gate_projection(view)
    }
    pub(super) async fn status(
        &self,
        targets: &[BuildTargetConfig],
        input: GateStatusInput,
        run: &RunContext,
    ) -> Result<Value> {
        ensure_root_run(run)?;
        let (p, _) = self.identify(targets, &input.gate_id, true)?;
        self.load_gate(p, &input.gate_id).await?;
        if input.include_cases.unwrap_or(false) {
            return Err(forbidden(
                "evolution_guard_dump_denied",
                "guard case details are independent of the optimizer",
            ));
        }
        let wait = input.wait_ms.unwrap_or(0);
        if wait > nofy_agent_eval::spec::MAX_WAIT_MS {
            return Err(HostError::Invalid(
                "wait_ms exceeds the evaluation limit".into(),
            ));
        }
        gate_projection(
            self.engine
                .inspect_gate(&input.gate_id, wait)
                .await
                .map_err(|e| e.into_host_error())?,
        )
    }
    pub(super) async fn export_accepted(
        &self,
        ctx: &KernelContext,
        targets: &[BuildTargetConfig],
        input: nofy_protocol::ReleaseInspectInput,
        run: &RunContext,
    ) -> Result<Value> {
        ensure_root_run(run)?;
        if input.view != Some(nofy_protocol::ReleaseInspectView::Deployment) {
            return Err(forbidden(
                "evolution_export_view_denied",
                "use deployment view for the accepted artifact",
            ));
        }
        for profile in targets
            .iter()
            .filter_map(|t| t.evaluation_profile.as_ref())
            .filter_map(|id| self.profiles.get(id))
        {
            for round in profile.gate_slots() {
                let Some(gate) = self
                    .engine
                    .store()
                    .get_gate(&profile.gate_id(round))
                    .await
                    .map_err(|e| e.into_host_error())?
                else {
                    continue;
                };
                if gate.candidate_release != input.release
                    || gate.state != nofy_agent_eval::PromotionGateState::Accepted
                {
                    continue;
                }
                self.load_gate(profile, &gate.gate_id).await?;
                let bundle = ctx.control().export(&input.release).await?;
                let deployment = ctx.loader().export_sourced_deployment(bundle).await?;
                return serde_json::to_value(deployment)
                    .map_err(|e| HostError::Invalid(e.to_string()));
            }
        }
        Err(forbidden(
            "evolution_export_denied",
            "artifact has no accepted gate in an authorized campaign",
        ))
    }

    pub(super) async fn abort(
        &self,
        targets: &[BuildTargetConfig],
        input: GateAbortInput,
        run: &RunContext,
    ) -> Result<Value> {
        ensure_root_run(run)?;
        let (p, _) = self.identify(targets, &input.gate_id, true)?;
        self.load_gate(p, &input.gate_id).await?;
        let (view, _) = self
            .engine
            .abort_gate(
                &input.gate_id,
                GateAbortRequest {
                    reason: input.reason,
                },
            )
            .await
            .map_err(|e| e.into_host_error())?;
        gate_projection(view)
    }
}
fn eval_generation(rec: &nofy_agent_eval::EvalRunRecord) -> Result<u64> {
    rec.request
        .idempotency_key
        .as_deref()
        .and_then(|v| v.strip_prefix("rsi-generation-"))
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| {
            forbidden(
                "evolution_evidence_mismatch",
                "evaluation has no trusted generation identity",
            )
        })
}
fn gate_projection(view: nofy_agent_eval::GateStatusView) -> Result<Value> {
    let continuation_blocked = view
        .guard_diagnosis
        .as_ref()
        .is_some_and(|d| d.case_continuation_block.is_some());
    let mut v = serde_json::to_value(view).map_err(|e| HostError::Invalid(e.to_string()))?;
    if let Some(obj) = v.as_object_mut() {
        // Report the actual state and receipts, not withheld case inputs or verifier diagnostics.
        obj.remove("guard_diagnosis");
        obj.remove("error");
        if continuation_blocked {
            obj.insert("case_continuation_blocked".into(), Value::Bool(true));
        }
    }
    Ok(v)
}
/// Evaluation currently shares the execution Host; live authoring or Eval/gate
/// control inside candidate programs would bypass experimental isolation.
/// Runtime-only delegation and inspection remain available under their own fences.
fn reject_live_authoring(bundle: &SystemBundle) -> Result<()> {
    let mut stack: Vec<ModuleDefinition> = bundle.document.modules.clone();
    for program in bundle.document.programs.values() {
        if let ProgramDefinition::Workflow { document, .. } = program {
            stack.extend(document.modules.iter().cloned());
        }
    }
    let mut count = 0;
    while let Some(m) = stack.pop() {
        count += 1;
        if count > 4096 {
            return Err(HostError::Invalid(
                "evaluation module traversal exceeds limit".into(),
            ));
        }
        if m.factory == "tool.kernel_sdk" {
            let allowed = m
                .config
                .get("allow_operations")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    HostError::Invalid("invalid SDK config in evaluation target".into())
                })?;
            if allowed.iter().any(|op| {
                op.as_str().is_none_or(|op| {
                    op.starts_with("project.")
                        || op.starts_with("release.")
                        || op.starts_with("eval.")
                        || op.starts_with("gate.")
                        || op == "package.publish"
                        || op == "package.admin"
                })
            }) {
                return Err(forbidden(
                    "evaluation_live_control_denied",
                    "evaluation target carries live authoring or promotion capability; evaluate it in an isolated Host",
                ));
            }
        }
        if m.factory == "resource.workflow" {
            let children = m
                .config
                .get("document")
                .and_then(|d| d.get("modules"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            stack.extend(
                serde_json::from_value::<Vec<ModuleDefinition>>(children)
                    .map_err(|_| HostError::Invalid("invalid nested workflow modules".into()))?,
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod campaign_tests {
    use super::*;

    fn profile(campaign: Option<Value>) -> EvolutionProfile {
        let mut v = json!({
            "id":"campaign","system":"target","program":"main","round_limit":3,
            "cases":[{"id":"train","input":"a","assertions":{"output_equals":"a"}}],
            "thresholds":{"min_pass_rate":1.0},
            "change_policy":{},
            "guard_cases":[{"id":"guard","input":"b","assertions":{"output_equals":"b"}}],
            "guard_thresholds":{"min_pass_rate":1.0},
            "case_host":"independent","allow_promotion":true
        });
        if let Some(c) = campaign {
            v["campaign"] = c;
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn explicit_formation_has_no_comparator_and_one_final_gate() {
        let legacy = Profile::new(profile(None)).unwrap();
        assert_ne!(legacy.gate_id(1), legacy.gate_id(2));
        assert!(
            serde_json::to_value(&legacy.spec)
                .unwrap()
                .get("campaign")
                .is_none()
        );
        let form = Profile::new(profile(Some(json!({"mode":"formation"})))).unwrap();
        assert_ne!(form.eval_id(1), form.eval_id(2));
        assert_eq!(form.gate_id(1), form.gate_id(3));
        assert!(form.gate_id(1).ends_with("-0"));
        assert!(form.validate_baseline(None, 0).is_ok());
        assert!(form.validate_baseline(Some("active"), 1).is_err());
        let mut invalid = form.spec;
        invalid.thresholds.min_token_savings_if_equal_pass = Some(0.1);
        assert!(Profile::new(invalid).is_err());
    }

    #[test]
    fn campaign_budget_is_exact_static_checked_envelope() {
        let mut spec = profile(Some(json!({"mode":"formation"})));
        spec.case_continuation = Some(CaseContinuationPolicy::RequireObservedClosure);
        spec.guard_before_activation = Some(true);
        let ceiling = NativeCaseBudgetCeiling {
            max_model_calls: 4,
            max_total_tokens: 20000,
        };
        let budget = CampaignBudgetEnvelope {
            case_ceiling: ceiling,
            max_case_authorities: 4,
            max_model_calls: 16,
            max_total_tokens: 80000,
        };
        spec.campaign_budget = Some(budget);
        let bounded = Profile::new(spec.clone()).unwrap();
        assert_eq!(
            bounded.budget_plan,
            Some(CampaignBudgetPlan {
                case_authorities_upper_bound: 4,
                native_model_calls_upper_bound: 16,
                native_total_tokens_upper_bound: 80000
            })
        );
        let mut invalid = spec.clone();
        invalid.case_continuation = None;
        assert!(Profile::new(invalid).is_err());
        let mut invalid = spec.clone();
        invalid.guard_before_activation = None;
        assert!(Profile::new(invalid).is_err());
        for tighter in [
            CampaignBudgetEnvelope {
                max_case_authorities: 3,
                ..budget
            },
            CampaignBudgetEnvelope {
                max_model_calls: 15,
                ..budget
            },
            CampaignBudgetEnvelope {
                max_total_tokens: 79999,
                ..budget
            },
            CampaignBudgetEnvelope {
                case_ceiling: NativeCaseBudgetCeiling {
                    max_model_calls: u64::MAX,
                    max_total_tokens: 1,
                },
                ..budget
            },
        ] {
            let mut invalid = spec.clone();
            invalid.campaign_budget = Some(tighter);
            assert!(Profile::new(invalid).is_err());
        }
        spec.campaign = Some(EvolutionCampaign::Optimization {
            baseline_release: "a".repeat(64),
            baseline_generation: nofy_protocol::ExactU64::new(1),
        });
        spec.thresholds.forbid_any_regression = true;
        spec.thresholds.min_token_savings_if_equal_pass = Some(0.05);
        assert!(Profile::new(spec.clone()).is_err());
        spec.campaign_budget = Some(CampaignBudgetEnvelope {
            case_ceiling: ceiling,
            max_case_authorities: 7,
            max_model_calls: 28,
            max_total_tokens: 140000,
        });
        assert_eq!(
            Profile::new(spec)
                .unwrap()
                .budget_plan
                .unwrap()
                .case_authorities_upper_bound,
            7
        );
        assert!(ceiling.covers(NativeCaseBudgetCeiling {
            max_model_calls: 3,
            max_total_tokens: 20000
        }));
        assert!(!ceiling.covers(NativeCaseBudgetCeiling {
            max_model_calls: 5,
            max_total_tokens: 20000
        }));
    }

    #[tokio::test]
    async fn strict_trial_admission_uses_durable_prior_quality_not_empty_round_slots() {
        use nofy_agent_eval::{
            CaseBoundaryReason, CaseContinuationBlock, EvalDiagnosis, EvalStage, EvalSubject,
            FailureClass,
        };
        let mut spec = profile(Some(json!({"mode":"formation"})));
        let legacy = Profile::new(spec.clone()).unwrap();
        spec.case_continuation = Some(CaseContinuationPolicy::RequireObservedClosure);
        let p = Profile::new(spec.clone()).unwrap();
        assert_ne!(legacy.identity, p.identity);
        assert_eq!(
            p.eval_request(1, "a".repeat(64), None, 0).case_continuation,
            spec.case_continuation
        );
        let mut invalid = spec.clone();
        invalid.case_host = None;
        assert!(Profile::new(invalid).is_err());
        let root = tempfile::tempdir().unwrap();
        let service = EvolutionService {
            engine: EvalEngine::open(root.path()).unwrap(),
            profiles: BTreeMap::new(),
        };
        assert!(service.check_continuation_rounds(&p, 0).await.is_ok());
        assert!(service.check_continuation_rounds(&p, 1).await.is_err());
        let request = p.eval_request(1, "a".repeat(64), None, 0);
        let id = p.eval_id(1);
        let mut diag = EvalDiagnosis::pending(
            id.clone(),
            EvalStage::Queued,
            EvalSubject {
                system: request.system.clone(),
                program: request.program.clone(),
                candidate_release: request.candidate_release.clone(),
                baseline_release: None,
                changed_modules: Vec::new(),
            },
            request.cases.len(),
        );
        service
            .engine
            .store()
            .insert_eval_run(
                id.clone(),
                content_digest(&request).unwrap(),
                None,
                request,
                diag.clone(),
            )
            .await
            .unwrap();
        assert!(service.check_continuation_rounds(&p, 1).await.is_err());
        diag.stage = EvalStage::Completed;
        diag.verdict = EvalVerdict::Rejected;
        // An ordinary completed quality rejection permits another trial.
        service
            .engine
            .store()
            .complete_eval_run(&id, &diag, None)
            .await
            .unwrap();
        assert!(service.check_continuation_rounds(&p, 1).await.is_ok());
        let next = p.eval_request(2, "b".repeat(64), None, 0);
        let id2 = p.eval_id(2);
        let mut diag2 = EvalDiagnosis::pending(
            id2.clone(),
            EvalStage::Queued,
            EvalSubject {
                system: next.system.clone(),
                program: next.program.clone(),
                candidate_release: next.candidate_release.clone(),
                baseline_release: None,
                changed_modules: Vec::new(),
            },
            next.cases.len(),
        );
        service
            .engine
            .store()
            .insert_eval_run(
                id2.clone(),
                content_digest(&next).unwrap(),
                None,
                next,
                diag2.clone(),
            )
            .await
            .unwrap();
        // Even selection of round one is refused while round two is incomplete.
        assert!(service.check_continuation_rounds(&p, 1).await.is_err());
        diag2.stage = EvalStage::Completed;
        diag2.verdict = EvalVerdict::Error;
        diag2.primary_failure_class = Some(FailureClass::CaseContinuationBlocked);
        diag2.case_continuation_block = Some(CaseContinuationBlock {
            arm: "candidate".into(),
            case_id: "train".into(),
            authority: Some("c".repeat(64)),
            reason: CaseBoundaryReason::RetainedJob,
            quality_passed: true,
        });
        service
            .engine
            .store()
            .complete_eval_run(&id2, &diag2, None)
            .await
            .unwrap();
        let reopened = EvolutionService {
            engine: EvalEngine::open(root.path()).unwrap(),
            profiles: BTreeMap::new(),
        };
        assert!(reopened.check_continuation_rounds(&p, 1).await.is_err());
        assert!(reopened.check_continuation_rounds(&p, 2).await.is_err());

        let mut second = spec;
        second.id = "unclassified-guard-profile".into();
        let p = Profile::new(second).unwrap();
        let req = p.eval_request(1, "d".repeat(64), None, 0);
        let id = p.eval_id(1);
        let mut diag = EvalDiagnosis::pending(
            id.clone(),
            EvalStage::Queued,
            EvalSubject {
                system: req.system.clone(),
                program: req.program.clone(),
                candidate_release: req.candidate_release.clone(),
                baseline_release: None,
                changed_modules: Vec::new(),
            },
            req.cases.len(),
        );
        reopened
            .engine
            .store()
            .insert_eval_run(
                id.clone(),
                content_digest(&req).unwrap(),
                None,
                req,
                diag.clone(),
            )
            .await
            .unwrap();
        diag.stage = EvalStage::Completed;
        diag.verdict = EvalVerdict::Passed;
        reopened
            .engine
            .store()
            .complete_eval_run(&id, &diag, None)
            .await
            .unwrap();
        let eval = reopened.load_eval(&p, 1).await.unwrap();
        let gate = EvolutionService::gate_request(&p, 1, &eval).unwrap();
        reopened
            .engine
            .store()
            .insert_gate_with_inline_eval(
                p.gate_id(1),
                content_digest(&gate).unwrap(),
                None,
                None,
                id,
                nofy_agent_eval::PromotionGateState::Rejected,
                gate,
                None,
            )
            .await
            .unwrap();
        // A terminal gate state alone is not a completed guard. A fault
        // before case score or diagnosis cannot authorize another trial.
        assert!(reopened.check_continuation_rounds(&p, 1).await.is_err());
        let mut guard_diag = diag.clone();
        guard_diag.verdict = EvalVerdict::Error;
        guard_diag.primary_failure_class = Some(FailureClass::CaseContinuationBlocked);
        guard_diag.case_continuation_block = Some(CaseContinuationBlock {
            arm: "guard".into(),
            case_id: "private-guard".into(),
            authority: Some("e".repeat(64)),
            reason: CaseBoundaryReason::RetainedJob,
            quality_passed: true,
        });
        reopened
            .engine
            .store()
            .record_gate_guard_diagnosis(
                &p.gate_id(1),
                nofy_agent_eval::PromotionGateState::Rejected,
                &guard_diag,
                Some("private-guard diagnostic".into()),
            )
            .await
            .unwrap();
        let gate = reopened.load_gate(&p, &p.gate_id(1)).await.unwrap();
        let scoped = gate_projection(nofy_agent_eval::GateStatusView::from(&gate)).unwrap();
        assert_eq!(
            scoped.get("case_continuation_blocked"),
            Some(&Value::Bool(true))
        );
        assert!(scoped.get("guard_diagnosis").is_none());
        assert!(!scoped.to_string().contains("private-guard"));
    }

    #[test]
    fn explicit_optimization_requires_exact_baseline_and_strict_paired_gain() {
        let digest = "a".repeat(64);
        let mut spec = profile(Some(json!({"mode":"optimization",
            "baseline_release":digest,"baseline_generation":"7"})));
        assert!(Profile::new(spec.clone()).is_err());
        spec.thresholds.forbid_any_regression = true;
        spec.thresholds.min_token_savings_if_equal_pass = Some(0.05);
        let opt = Profile::new(spec.clone()).unwrap();
        assert_eq!(opt.gate_id(1), opt.gate_id(3));
        assert!(opt.validate_baseline(Some(&digest), 7).is_ok());
        assert!(opt.validate_baseline(Some(&digest), 8).is_err());
        assert!(opt.validate_baseline(None, 0).is_err());
        assert!(opt.validate_baseline(Some(&"b".repeat(64)), 7).is_err());
        spec.case_host = None;
        assert!(Profile::new(spec).is_err());
    }
}
