use super::*;
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ModelRetryPolicy {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}
impl Default for ModelRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 1,
            base_delay_ms: 100,
            max_delay_ms: 30_000,
        }
    }
}
/// V2 recovery episode: starts only on the first retryable loss, never
/// imposes a deadline on an individual accepted model's reasoning.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ModelRecoveryWindow {
    pub max_elapsed_ms: u64,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}
impl Default for ModelRecoveryWindow {
    fn default() -> Self {
        Self {
            max_elapsed_ms: 300_000,
            base_delay_ms: 500,
            max_delay_ms: 30_000,
        }
    }
}
impl ModelRecoveryWindow {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.max_elapsed_ms == 0
            || self.max_elapsed_ms > 86_400_000
            || self.base_delay_ms == 0
            || self.base_delay_ms > self.max_delay_ms
            || self.max_delay_ms > 60_000
        {
            return Err(Error::Composition("invalid model recovery window".into()));
        }
        Ok(())
    }
    pub(super) fn intersect(&self, other: &Self) -> Self {
        let max_delay_ms = self.max_delay_ms.min(other.max_delay_ms);
        Self {
            max_elapsed_ms: self.max_elapsed_ms.min(other.max_elapsed_ms),
            base_delay_ms: self
                .base_delay_ms
                .max(other.base_delay_ms)
                .min(max_delay_ms),
            max_delay_ms,
        }
    }
}
pub struct InstalledBudget {
    pub(super) store: Arc<dyn BudgetStore>,
    pub(super) ceilings: BudgetLimits,
    pub(super) identity: String,
    pub(super) max_attempts: u32,
    pub(super) recovery_window: Option<ModelRecoveryWindow>,
}
impl InstalledBudget {
    /// Trusted host authority names a portable ledger resource. Its physical
    /// store remains intact and is still checked against the root supervisor.
    /// Unlike `install`, this explicit contract does not hash a local DB path.
    pub fn install_named(
        store: Arc<dyn BudgetStore>,
        ceilings: BudgetLimits,
        authority: &str,
        revision: &str,
        max_attempts: u32,
    ) -> Result<Self, Error> {
        if authority.trim().is_empty()
            || authority.len() > 4096
            || revision.trim().is_empty()
            || !(1..=5).contains(&max_attempts)
        {
            return Err(Error::Composition(
                "named budget requires bounded authority, revision and max_attempts 1..=5".into(),
            ));
        }
        let identity = digest(
            &serde_json::to_value((
                "named-budget-v1",
                authority,
                revision,
                &ceilings,
                max_attempts,
                store.is_durable(),
            ))
            .map_err(|e| Error::Composition(e.to_string()))?,
        )?;
        Ok(Self {
            store,
            ceilings,
            identity,
            max_attempts,
            recovery_window: None,
        })
    }
    /// Separate versioned native resource authority. No legacy attempt
    /// ceiling is widened, and a legacy resource cannot create this profile.
    pub fn install_named_window(
        store: Arc<dyn BudgetStore>,
        ceilings: BudgetLimits,
        authority: &str,
        revision: &str,
        window: ModelRecoveryWindow,
    ) -> Result<Self, Error> {
        window.validate()?;
        if authority.trim().is_empty() || authority.len() > 4096 || revision.trim().is_empty() {
            return Err(Error::Composition(
                "invalid windowed budget authority".into(),
            ));
        }
        let identity = digest(
            &serde_json::to_value((
                "named-budget-window-v2",
                authority,
                revision,
                &ceilings,
                &window,
                store.is_durable(),
            ))
            .map_err(|e| Error::Composition(e.to_string()))?,
        )?;
        Ok(Self {
            store,
            ceilings,
            identity,
            max_attempts: 0,
            recovery_window: Some(window),
        })
    }
    pub fn install(
        store: Arc<dyn BudgetStore>,
        ceilings: BudgetLimits,
        revision: &str,
        max_attempts: u32,
    ) -> Result<Self, Error> {
        if revision.trim().is_empty() || !(1..=5).contains(&max_attempts) {
            return Err(Error::Composition(
                "budget resource requires revision and max_attempts 1..=5".into(),
            ));
        }
        let identity = digest(
            &serde_json::to_value((
                revision,
                &ceilings,
                max_attempts,
                store.is_durable(),
                store.storage_identity(),
            ))
            .map_err(|e| Error::Composition(e.to_string()))?,
        )?;
        Ok(Self {
            store,
            ceilings,
            identity,
            max_attempts,
            recovery_window: None,
        })
    }
}
#[derive(Clone)]
pub struct GovernanceProfile {
    pub(super) resource: Arc<InstalledBudget>,
    pub(super) limits: BudgetLimits,
    pub(super) retry: ModelRetryPolicy,
    pub(super) recovery_window: Option<ModelRecoveryWindow>,
    pub(super) identity: String,
    pub(super) ledger_identity: String,
    pub(super) profile_aliases: std::collections::BTreeSet<String>,
}
impl GovernanceProfile {
    pub fn new(
        resource: Arc<InstalledBudget>,
        limits: BudgetLimits,
        retry: ModelRetryPolicy,
    ) -> Result<Self, Error> {
        if retry.max_attempts == 0
            || retry.max_attempts > resource.max_attempts
            || retry.max_delay_ms > 60_000
            || retry.base_delay_ms > retry.max_delay_ms
        {
            return Err(Error::Composition(
                "model retry policy exceeds the installed ceiling".into(),
            ));
        }
        let limits = super::effective_limits(&limits, &resource.ceilings)?;
        let identity = digest(
            &serde_json::to_value((&resource.identity, &limits, &retry))
                .map_err(|e| Error::Composition(e.to_string()))?,
        )?;
        Ok(Self {
            resource,
            limits,
            retry,
            recovery_window: None,
            ledger_identity: identity.clone(),
            profile_aliases: [identity.clone()].into(),
            identity,
        })
    }
    /// Window policy is installed at the resource authority; an explicit
    /// legacy cap remains a further restriction, not a new entitlement.
    pub fn new_windowed(
        resource: Arc<InstalledBudget>,
        limits: BudgetLimits,
        explicit_cap: Option<ModelRetryPolicy>,
    ) -> Result<Self, Error> {
        let window = resource.recovery_window.clone().ok_or_else(|| {
            Error::Composition("windowed profile requires windowed budget resource".into())
        })?;
        let mut retry = ModelRetryPolicy {
            max_attempts: u32::MAX,
            base_delay_ms: window.base_delay_ms,
            max_delay_ms: window.max_delay_ms,
        };
        if let Some(cap) = explicit_cap.as_ref() {
            if !(1..=5).contains(&cap.max_attempts)
                || cap.max_delay_ms > 60_000
                || cap.base_delay_ms > cap.max_delay_ms
            {
                return Err(Error::Composition("invalid explicit retry cap".into()));
            }
            retry.max_attempts = cap.max_attempts;
            retry.max_delay_ms = retry.max_delay_ms.min(cap.max_delay_ms);
            retry.base_delay_ms = retry
                .base_delay_ms
                .max(cap.base_delay_ms)
                .min(retry.max_delay_ms);
        }
        let limits = super::effective_limits(&limits, &resource.ceilings)?;
        let identity = digest(
            &serde_json::to_value((
                "budget-profile-window-v2",
                &resource.identity,
                &limits,
                &window,
                &explicit_cap,
            ))
            .map_err(|e| Error::Composition(e.to_string()))?,
        )?;
        Ok(Self {
            resource,
            limits,
            retry,
            recovery_window: Some(window),
            ledger_identity: identity.clone(),
            profile_aliases: [identity.clone()].into(),
            identity,
        })
    }
    pub fn limits(&self) -> &BudgetLimits {
        &self.limits
    }
    pub fn identity(&self) -> &str {
        &self.identity
    }
    pub(crate) fn storage_identity(&self) -> Option<String> {
        self.resource.store.storage_identity()
    }
    pub fn is_durable(&self) -> bool {
        self.resource.store.is_durable()
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn ceilings(&self) -> &BudgetLimits {
        &self.resource.ceilings
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn ledger_identity(&self) -> &str {
        &self.ledger_identity
    }
}
pub(super) fn digest(value: &Value) -> Result<String, Error> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).map_err(|e| Error::Composition(e.to_string()))?)
    ))
}
