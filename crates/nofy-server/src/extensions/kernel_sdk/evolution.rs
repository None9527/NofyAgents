//! Trusted experiment profiles are supplied by the Host, never by a candidate.
use super::{candidate::BuildTargetConfig, ensure_root_run, forbidden, validate_target_token};
use nofy_agent_eval::{
    ChangePolicy, EVAL_SPEC_PROTOCOL, EvalApprovalPolicy, EvalCaseSpec, EvalEngine, EvalRunRequest,
    EvalThresholds, EvalVerdict, GateAbortRequest, GatePromoteRequest,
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

/// One host-authorized campaign. Immutable profile content forms its identity.
/// Independent training and guard cases are never accepted from the optimizing model.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvolutionProfile {
    pub id: String,
    pub system: String,
    pub program: String,
    pub round_limit: u16,
    pub cases: Vec<EvalCaseSpec>,
    pub thresholds: EvalThresholds,
    pub change_policy: ChangePolicy,
    pub guard_cases: Vec<EvalCaseSpec>,
    pub guard_thresholds: EvalThresholds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<EvalApprovalPolicy>,
    #[serde(default)]
    pub allow_promotion: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_host: Option<String>,
}
impl EvolutionProfile {
    /// Exact immutable round identity usable by trusted independent case assertions.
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
        let identity = content_digest(&spec)?;
        Ok(Self { spec, identity })
    }
    fn eval_id(&self, round: u16) -> String {
        format!("rsi-{}-{round}", self.identity)
    }
    fn gate_id(&self, round: u16) -> String {
        format!("rsi-gate-{}-{round}", self.identity)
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
        let expected = p.eval_request(
            round,
            rec.candidate_release.clone(),
            rec.baseline_release.clone(),
            eval_generation(&rec)?,
        );
        if rec.request != expected {
            return Err(forbidden(
                "evolution_evidence_mismatch",
                "evaluation does not bind the trusted profile",
            ));
        }
        Ok(rec)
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
        let request = p.eval_request(round, bundle.digest, baseline, generation);
        let (receipt, _) = self
            .engine
            .submit_eval(ctx, request)
            .await
            .map_err(|e| e.into_host_error())?;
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
        if input.include_cases.unwrap_or(false) {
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
            idempotency_key: None,
        })
    }
    async fn load_gate(
        &self,
        p: &Profile,
        round: u16,
    ) -> Result<nofy_agent_eval::PromotionGateRecord> {
        let g = self
            .engine
            .store()
            .get_gate(&p.gate_id(round))
            .await
            .map_err(|e| e.into_host_error())?
            .ok_or(HostError::NotFound)?;
        let rec = self.load_eval(p, round).await?;
        if g.request != Self::gate_request(p, round, &rec)? {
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
            let g = self.load_gate(p, round).await?;
            return gate_projection(nofy_agent_eval::GateStatusView::from(&g));
        }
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
        let (p, round) = self.identify(targets, &input.gate_id, true)?;
        self.load_gate(p, round).await?;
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
            for round in 1..=profile.spec.round_limit {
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
                self.load_gate(profile, round).await?;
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
        let (p, round) = self.identify(targets, &input.gate_id, true)?;
        self.load_gate(p, round).await?;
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
    let mut v = serde_json::to_value(view).map_err(|e| HostError::Invalid(e.to_string()))?;
    if let Some(obj) = v.as_object_mut() {
        // Report the actual state and receipts, not withheld case inputs or verifier diagnostics.
        obj.remove("guard_diagnosis");
        obj.remove("error");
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
