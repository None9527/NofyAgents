use super::*;

/// Ephemeral provenance from the real registry resolution. It is not part of
/// any serialized snapshot and cannot be asserted by a ModuleDefinition.
#[derive(Clone)]
pub(crate) struct ResolvedGovernanceBinding {
    reference: crate::registry::ModuleRef,
    module_digest: String,
    profile_index: usize,
    required: bool,
}

impl Agent {
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn governance_profiles(&self) -> &[Arc<crate::governance::GovernanceProfile>] {
        &self.governance
    }
    pub fn with_governance(mut self, profile: Arc<crate::governance::GovernanceProfile>) -> Self {
        self.composition = crate::identity::extend(
            self.settings.scope_identity,
            crate::identity::key_hash(
                "composition-governance",
                &[&self.composition, profile.identity()],
            ),
        );
        self.governance.push(profile);
        self
    }
    pub(crate) fn with_resolved_governance(
        mut self,
        resolved: &crate::registry::ResolvedModule,
        profile: Arc<crate::governance::GovernanceProfile>,
        required: bool,
    ) -> Result<Self, Error> {
        let binding = ResolvedGovernanceBinding {
            reference: resolved.definition.reference.clone(),
            module_digest: crate::system::content_digest(resolved)?,
            profile_index: self.governance.len(),
            required,
        };
        self = self.with_governance(profile);
        self.resolved_governance.push(binding);
        Ok(self)
    }

    /// Read-only proof of a required, actually installed native floor. The
    /// expected store is independently supplied by the Host, never the model.
    pub(crate) fn prove_required_budget_floor(
        &self,
        modules: &[crate::registry::ResolvedModule],
        required: &[crate::registry::ModuleRef],
        authority: &dyn crate::governance::BudgetStore,
        max_model_calls: u64,
        max_total_tokens: u64,
    ) -> Result<crate::program::NativeBudgetFloorEvidence, Error> {
        let expected = authority
            .storage_identity()
            .filter(|_| authority.is_durable())
            .ok_or_else(|| {
                Error::Composition(
                    "native case requires a durable authoritative budget store".into(),
                )
            })?;
        for binding in self.resolved_governance.iter().filter(|b| b.required) {
            if !required.contains(&binding.reference) {
                continue;
            }
            let module = modules
                .iter()
                .find(|m| m.definition.reference == binding.reference)
                .ok_or_else(|| {
                    Error::Composition("required native budget resolved module missing".into())
                })?;
            if crate::system::content_digest(module)? != binding.module_digest {
                return Err(Error::Composition(
                    "required native budget snapshot differs from assembled profile".into(),
                ));
            }
            let profile = self.governance.get(binding.profile_index).ok_or_else(|| {
                Error::Composition("required native budget profile missing".into())
            })?;
            let limits = profile.limits();
            if profile.is_durable()
                && profile.storage_identity().as_deref() == Some(expected.as_str())
                && limits.max_model_calls.is_some_and(|v| v <= max_model_calls)
                && limits
                    .max_total_tokens
                    .is_some_and(|v| v <= max_total_tokens)
            {
                return Ok(crate::program::NativeBudgetFloorEvidence {
                    contract_version: 1,
                    reference: binding.reference.clone(),
                    implementation_digest: binding.module_digest.clone(),
                    profile_identity: profile.identity().into(),
                    authority_digest: crate::system::content_digest(&expected)?,
                    effective_limits: limits.clone(),
                });
            }
        }
        Err(Error::Composition("assembled required native governance does not enforce the independent budget ceiling on the original authority".into()))
    }

    pub(super) async fn governance_outcome(
        &self,
        result: &mut Result<RunOutcome, Error>,
        context: &RunContext,
    ) {
        if let Ok(RunOutcome::Cancelled { state }) = result {
            if matches!(
                crate::governance::cancellation_error(context),
                Error::BudgetExceeded
            ) {
                *result = Ok(RunOutcome::BudgetExceeded {
                    state: state.clone(),
                });
            }
            return;
        }
        let reason = match result {
            Err(Error::Cancelled) => None,
            Err(Error::BudgetExceeded) => None,
            Err(Error::GovernancePaused(reason)) => Some(reason.clone()),
            _ => return,
        };
        let state = if let Some(store) = &self.checkpoint {
            match store.load(&self.checkpoint_key(&context.thread_id)).await {
                Ok(Some(checkpoint))
                    if checkpoint.composition == self.composition
                        && checkpoint
                            .state
                            .execution_run_id
                            .as_ref()
                            .is_some_and(|id| id == &context.run_id) =>
                {
                    checkpoint.state
                }
                Ok(_) => RunState::default(),
                Err(_) => return,
            }
        } else {
            RunState::default()
        };
        *result = Ok(if let Some(reason) = reason {
            RunOutcome::Paused { reason, state }
        } else if matches!(result, Err(Error::BudgetExceeded))
            || matches!(
                crate::governance::cancellation_error(context),
                Error::BudgetExceeded
            )
        {
            RunOutcome::BudgetExceeded { state }
        } else {
            RunOutcome::Cancelled { state }
        });
    }
}
