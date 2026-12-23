//! Bounded budget query projection.
use crate::governance::BudgetSummary;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct BudgetPage {
    pub protocol: &'static str,
    pub ledgers: Vec<BudgetSummary>,
    pub next: Option<String>,
}
