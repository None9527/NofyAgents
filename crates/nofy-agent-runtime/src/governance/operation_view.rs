//! Backend-neutral interpretation of the durable operation ledger. A dispatch
//! claim is not evidence of a physical provider request, and a settlement is
//! not necessarily confirmed provider usage. Preserve the original numeric
//! and transport fields for consumers that need those distinctions.
use super::*;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum LedgerOperationState {
    ReservedUnclaimed,
    ClaimedUnsettled,
    DeferredUnsettled,
    Settled,
}

pub(super) fn annotate_operation_view(
    op: &mut serde_json::Map<String, Value>,
) -> Result<(), Error> {
    let invalid = || Error::Checkpoint("invalid budget operation projection".into());
    let reserve: BudgetCost =
        serde_json::from_value(op.get("reserve").ok_or_else(invalid)?.clone())
            .map_err(|_| invalid())?;
    let activity: BudgetActivity =
        serde_json::from_value(op.get("activity").ok_or_else(invalid)?.clone())
            .map_err(|_| invalid())?;
    let claimed = op
        .get("dispatched")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    let settled = match op.get("used").ok_or_else(invalid)? {
        Value::Null => false,
        value => {
            let _: BudgetCost = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
            true
        }
    };
    let deferred = match op.get("deferred_digest").ok_or_else(invalid)? {
        Value::Null => false,
        Value::String(digest) if !digest.is_empty() => true,
        _ => return Err(invalid()),
    };
    let heartbeat = match op.get("local_heartbeat_until_ms").ok_or_else(invalid)? {
        Value::Null => false,
        value if value.as_u64().is_some() => true,
        _ => return Err(invalid()),
    };
    if deferred && (!claimed || activity != BudgetActivity::Operation || reserve.model_calls == 0)
        || heartbeat && (!claimed || settled || deferred || activity != BudgetActivity::Operation)
    {
        return Err(invalid());
    }
    let state = if settled {
        LedgerOperationState::Settled
    } else if deferred {
        LedgerOperationState::DeferredUnsettled
    } else if claimed {
        LedgerOperationState::ClaimedUnsettled
    } else {
        LedgerOperationState::ReservedUnclaimed
    };
    op.insert(
        "ledger_state".into(),
        serde_json::to_value(state).map_err(|_| invalid())?,
    );
    Ok(())
}
