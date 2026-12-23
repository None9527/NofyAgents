//! Bounded budget query projection.
use crate::governance::BudgetSummary;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct BudgetPage {
    pub protocol: &'static str,
    pub ledgers: Vec<BudgetSummary>,
    pub next: Option<String>,
}

#[derive(Clone, Debug)]
pub struct BudgetAmendTarget {
    pub profile_identity: String,
    pub ledger_identity: String,
    pub authority_identity: String,
    pub ceilings: crate::governance::BudgetLimits,
}
#[derive(Clone, Debug)]
pub struct BudgetAmendment {
    pub run_id: String,
    pub command_id: String,
    pub profile_identity: Option<String>,
    pub requested_limits: crate::governance::BudgetLimits,
    pub targets: Vec<BudgetAmendTarget>,
}
#[async_trait::async_trait]
pub trait BudgetLifecycle: crate::lease::LeaseAuthority {
    async fn amend_managed_budget(
        &self,
        proof: &Self::Proof,
        amendment: BudgetAmendment,
    ) -> Result<(), crate::Error>;
}
