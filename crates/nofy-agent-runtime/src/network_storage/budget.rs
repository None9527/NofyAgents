//! Fenced managed budget amendments over the same native authority and
//! original session ledger root. All selected floors commit or roll back.
use super::*;
use crate::{
    governance::{BudgetLimits, BudgetScope},
    runtime_contract::{BudgetAmendment, BudgetLifecycle, RunCommand},
};
use std::collections::BTreeMap;
#[async_trait::async_trait]
impl BudgetLifecycle for NetworkRuntimeCore {
    async fn amend_managed_budget(
        &self,
        proof: &Lease,
        amendment: BudgetAmendment,
    ) -> Result<(), Error> {
        if amendment.targets.is_empty()
            || amendment.targets.len() > 256
            || amendment.targets.iter().any(|t| {
                t.authority_identity != self.authority_identity()
                    || amendment
                        .profile_identity
                        .as_ref()
                        .is_some_and(|p| p != &t.profile_identity)
            })
        {
            return Err(Error::Composition(
                "budget amendment target authority or profile changed".into(),
            ));
        }
        let mut floors: BTreeMap<String, BudgetLimits> = BTreeMap::new();
        for target in amendment.targets {
            if let Some(old) = floors.insert(target.ledger_identity, target.ceilings.clone())
                && old != target.ceilings
            {
                return Err(Error::Composition(
                    "budget amendment floor has conflicting ceilings".into(),
                ));
            }
        }
        let mut tx = self.begin().await?;
        let ledger_root = self
            .budget_root_in_tx(&mut tx, proof, &amendment.run_id)
            .await?;
        let current = self
            .read_action(&mut tx, &amendment.command_id, true)
            .await?
            .ok_or_else(|| invalid("budget amendment command missing"))?;
        if current.finished
            || current.action.run_id != amendment.run_id
            || !matches!(&current.action.command,RunCommand::AmendBudget{limits,profile_identity} if limits==&amendment.requested_limits&&profile_identity==&amendment.profile_identity)
        {
            return Err(invalid("budget amendment original command changed"));
        }
        let now = u64::try_from(self.now(&mut tx).await?)
            .map_err(|_| invalid("negative database time"))?;
        // Sorting by original scope identity is deterministic across pools.
        for (identity, ceilings) in floors {
            let scope = BudgetScope {
                root_run_id: ledger_root.clone(),
                identity,
            };
            crate::governance::network::amend_in_tx(
                self,
                &mut tx,
                &scope,
                &ceilings,
                &amendment.requested_limits,
                &amendment.command_id,
                now,
            )
            .await?;
        }
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
}
