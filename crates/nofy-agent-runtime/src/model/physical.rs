//! Durable, per-logical-attempt transport evidence. A physical send claim is
//! committed before transport IO. It is a fence, not a provider admission or
//! billing assertion. A later worker never obtains the same physical claim.
use crate::governance::{
    BudgetReceipt, BudgetRequest, BudgetReservation, BudgetScope, ModelDeferral,
    ModelReconciliationTicket,
};
use crate::{Checkpoint, Checkpointer, Error, RunState};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalRequest {
    pub id: String,
    pub ordinal: u64,
    /// Opaque route and credential authority identity, never credentials.
    pub route: String,
    pub request_digest: String,
    /// Set only by the installed lookup authority for the exact route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_authority: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PhysicalObservation {
    /// The transport response was validated, with positive classified usage.
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    /// Validated protocol completion without positive known usage.
    CompletedWithoutUsage,
    /// Observed HTTP status is not proof of absent upstream effects or usage.
    HttpStatus { status: u16 },
    /// Local transport fence closed before the request was handed to IO.
    Unsent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalReceipt {
    pub request: PhysicalRequest,
    pub observation: Option<PhysicalObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoritative: Option<AuthoritativeReceipt>,
}

/// A provider/gateway-specific lookup contract installed by trusted host code.
/// Absence, expired identity, timeout and an ordinary HTTP 404 must return
/// None, never NoEffect. The source owns authentication and provider semantics.
#[async_trait::async_trait]
pub trait ReceiptAuthority: Send + Sync {
    fn identity_for_route(&self, route: &str) -> Option<String>;
    async fn lookup(
        &self,
        request: &PhysicalRequest,
    ) -> Result<Option<AuthoritativeReceipt>, Error>;
}

#[derive(Clone)]
pub struct ReceiptAuthorityBinding(pub Arc<dyn ReceiptAuthority>);

/// Trusted deployment-installed effect classifier, independent of billing.
/// The classifier must know the exact route (including credential scope and
/// protocol revision) and inspect the actual outbound wire body. Return None
/// for unknown routes, hosted actions, stored responses or uncertain semantics.
/// A positive classification permits only a fresh generation; it never proves
/// the original request was unbilled or was not executed.
pub trait GenerationEffectAuthority: Send + Sync {
    fn certify_generation_only(&self, route: &str, wire_body: &[u8]) -> Option<String>;
}

#[derive(Clone)]
pub struct GenerationEffectAuthorityBinding(pub Arc<dyn GenerationEffectAuthority>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoritativeReceipt {
    pub request: PhysicalRequest,
    pub authority: String,
    /// Opaque provider-side receipt identity, not a credential or raw payload.
    pub receipt_id: String,
    pub outcome: AuthoritativeOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthoritativeOutcome {
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    /// The original receipt authority proved no admission/effect. A gateway
    /// response, missing row or a different account is not such proof.
    NoEffect,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UsageSummary {
    pub known_input: u64,
    pub known_output: u64,
    pub known_requests: u64,
    pub unsent: u64,
    pub no_effect: u64,
    pub unknown: u64,
    pub ambiguous_transport: bool,
}
pub(crate) fn summarize(receipts: &[PhysicalReceipt]) -> Result<UsageSummary, Error> {
    let mut summary = UsageSummary::default();
    for receipt in receipts {
        if let Some(authoritative) = &receipt.authoritative {
            match authoritative.outcome {
                AuthoritativeOutcome::Usage {
                    input_tokens,
                    output_tokens,
                } => {
                    summary.known_input = summary
                        .known_input
                        .checked_add(input_tokens)
                        .ok_or_else(|| error("physical input usage overflow"))?;
                    summary.known_output = summary
                        .known_output
                        .checked_add(output_tokens)
                        .ok_or_else(|| error("physical output usage overflow"))?;
                    summary.known_requests += 1;
                }
                AuthoritativeOutcome::NoEffect => summary.no_effect += 1,
            }
            continue;
        }
        match receipt.observation {
            Some(PhysicalObservation::Usage {
                input_tokens,
                output_tokens,
            }) => {
                summary.known_input = summary
                    .known_input
                    .checked_add(input_tokens)
                    .ok_or_else(|| error("physical input usage overflow"))?;
                summary.known_output = summary
                    .known_output
                    .checked_add(output_tokens)
                    .ok_or_else(|| error("physical output usage overflow"))?;
                summary.known_requests += 1;
            }
            Some(PhysicalObservation::Unsent) => summary.unsent += 1,
            Some(PhysicalObservation::HttpStatus { status }) => {
                summary.unknown += 1;
                // A generic gateway 5xx can be a lost upstream response.
                summary.ambiguous_transport |= status >= 500;
            }
            Some(PhysicalObservation::CompletedWithoutUsage) => summary.unknown += 1,
            None => {
                summary.unknown += 1;
                summary.ambiguous_transport = true;
            }
        }
    }
    Ok(summary)
}

/// The successor is a different logical attempt, under the same request and
/// generation. It is a decision, not a new dispatch token or budget receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SuccessorPermit {
    pub attempt: u32,
    pub retry_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_deadline_ms: Option<u64>,
}

/// Native admission is sealed atomically with the first physical claim;
/// recovery can therefore retire the original debt even after a policy change
/// or its deadline expired, without admitting any new request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OriginalAdmission {
    pub floors: Vec<(BudgetScope, BudgetRequest)>,
    pub store_identity: Option<String>,
    pub unmetered: bool,
}
impl OriginalAdmission {
    pub(crate) fn metered(
        reservations: &[BudgetReservation],
        store_identity: Option<String>,
    ) -> Self {
        Self {
            floors: reservations
                .iter()
                .map(|r| (r.scope().clone(), r.request().clone()))
                .collect(),
            store_identity,
            unmetered: false,
        }
    }
    pub(crate) fn unmetered() -> Self {
        Self {
            floors: Vec::new(),
            store_identity: None,
            unmetered: true,
        }
    }
    fn validate(&self, ticket: &ModelReconciliationTicket) -> Result<(), Error> {
        validate_original_floors(&self.floors, self.unmetered, ticket)?;
        if self.unmetered && self.store_identity.is_some()
            || self
                .store_identity
                .as_ref()
                .is_some_and(|id| id.is_empty() || id.len() > 8192)
        {
            return Err(error("invalid original budget authority identity"));
        }
        Ok(())
    }
}

fn operation_id(ticket: &ModelReconciliationTicket) -> Result<String, Error> {
    let r = &ticket.request;
    if r.generation == 0 {
        serde_json::to_string(&(&r.operation_id, ticket.attempt))
    } else {
        serde_json::to_string(&(&r.operation_id, ticket.attempt, r.generation))
    }
    .map_err(error)
}

fn validate_original_floors(
    floors: &[(BudgetScope, BudgetRequest)],
    unmetered: bool,
    ticket: &ModelReconciliationTicket,
) -> Result<(), Error> {
    let operation_id = operation_id(ticket)?;
    if floors.is_empty() != unmetered
        || floors.len() > 256
        || floors
            .windows(2)
            .any(|pair| matches!(pair,[a,b] if a.0>=b.0))
        || floors.iter().any(|(_, request)| {
            request.operation_id != operation_id
                || request.fingerprint != ticket.request.request_fingerprint
                || request.activity != crate::governance::BudgetActivity::Operation
                || request.reserve.model_calls == 0
                || request.reserve.tool_calls != 0
                || request.reserve.child_calls != 0
        })
    {
        return Err(error("invalid original model admission"));
    }
    Ok(())
}

fn generation_only_or_unsent(
    receipts: &[PhysicalReceipt],
    authorities: &BTreeMap<u64, String>,
) -> bool {
    !receipts.is_empty()
        && receipts.iter().all(|receipt| {
            matches!(receipt.observation, Some(PhysicalObservation::Unsent))
                || receipt
                    .authoritative
                    .as_ref()
                    .is_some_and(|proof| proof.outcome == AuthoritativeOutcome::NoEffect)
                || authorities.contains_key(&receipt.request.ordinal)
        })
}

/// Immutable snapshot of the possible-send claims and original budget floors
/// when the local candidate was retired. Later observations may fill missing
/// fields, but never rewrite this snapshot or authorize an old result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeferralIntent {
    floors: Vec<(BudgetScope, BudgetRequest)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store_identity: Option<String>,
    original_receipts: Vec<PhysicalReceipt>,
    local_dispatch_count: u64,
    // Immutable classification for the exact ordinal/body/route in original_receipts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    generation_only: BTreeMap<u64, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    successor: Option<SuccessorPermit>,
    /// Validated semantic completion/failure/cancellation, independent of
    /// unresolved original billing. Never replaced by late accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed_outcome: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unmetered: bool,
}
impl DeferralIntent {
    fn proof(&self, ticket: &ModelReconciliationTicket) -> Result<ModelDeferral, Error> {
        let r = &ticket.request;
        let operation_id = operation_id(ticket)?;
        OriginalAdmission {
            floors: self.floors.clone(),
            store_identity: self.store_identity.clone(),
            unmetered: self.unmetered,
        }
        .validate(ticket)?;
        let scopes = self
            .floors
            .iter()
            .map(|(scope, _)| scope.clone())
            .collect::<Vec<_>>();
        if self.original_receipts.is_empty()
            || self.original_receipts.len() as u64 != self.local_dispatch_count
            || self.generation_only.iter().any(|(ordinal, identity)| {
                *ordinal == 0
                    || *ordinal > self.local_dispatch_count
                    || !validate_identity(identity)
            })
            || self.successor.is_some_and(|next| {
                ticket.attempt.checked_add(1) != Some(next.attempt)
                    || next
                        .recovery_deadline_ms
                        .is_some_and(|deadline| next.retry_at_ms >= deadline)
                    || !self.regeneration_authorized()
            })
            || self.sealed_outcome.as_ref().is_some_and(|value| {
                self.successor.is_some()
                    || !matches!(
                        value.get("outcome").and_then(serde_json::Value::as_str),
                        Some("completed" | "failed" | "stopped")
                    )
            })
            || summarize(&self.original_receipts)?.unknown == 0
        {
            return Err(error("invalid original model deferral intent"));
        }
        Ok(ModelDeferral {
            operation_id,
            fingerprint: r.request_fingerprint.clone(),
            scopes,
            evidence_digest: crate::system::content_digest(&(ticket, self))?,
        })
    }
    fn regeneration_authorized(&self) -> bool {
        generation_only_or_unsent(&self.original_receipts, &self.generation_only)
    }
    fn check_current(&self, current: &[PhysicalReceipt]) -> Result<(), Error> {
        if self.original_receipts.len() != current.len()
            || self
                .original_receipts
                .iter()
                .zip(current)
                .any(|(old, new)| {
                    old.request != new.request
                        || old
                            .observation
                            .is_some_and(|observation| new.observation != Some(observation))
                        || old
                            .authoritative
                            .as_ref()
                            .is_some_and(|proof| new.authoritative.as_ref() != Some(proof))
                })
        {
            return Err(error("original deferred physical evidence changed"));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalState {
    ticket: ModelReconciliationTicket,
    requests: Vec<PhysicalReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission: Option<OriginalAdmission>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    generation_only: BTreeMap<u64, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settlement: Option<BudgetReceipt>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_epoch: Option<crate::state::CheckpointEpoch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deferral: Option<DeferralIntent>,
}

/// Read-only, verified snapshot for the trusted accounting path. It deliberately
/// contains no Model, dispatch token, or authority to change the agent outcome.
pub(crate) struct RetiredAccountingIntent {
    pub proof: ModelDeferral,
    pub floors: Vec<(BudgetScope, BudgetRequest)>,
    pub successor: Option<SuccessorPermit>,
    pub sealed_outcome: Option<serde_json::Value>,
    pub unmetered: bool,
    pub store_identity: Option<String>,
}

pub(crate) struct Journal {
    store: Arc<dyn Checkpointer>,
    composition: String,
    key: String,
    ticket: ModelReconciliationTicket,
}

fn error(e: impl std::fmt::Display) -> Error {
    Error::Checkpoint(e.to_string())
}

impl Journal {
    pub(crate) fn new(
        store: Arc<dyn Checkpointer>,
        composition: &str,
        ticket: ModelReconciliationTicket,
    ) -> Result<Self, Error> {
        ticket.validate()?;
        let r = &ticket.request;
        // The lookup deliberately excludes changing request/route fingerprints.
        // Reusing a logical attempt with different data cannot create a new key.
        let identity = serde_json::to_string(&(
            &r.thread_id,
            &r.run_id,
            &r.operation_id,
            &r.operation_scope,
            r.generation,
            ticket.attempt,
        ))
        .map_err(error)?;
        let key = crate::identity::key_hash("model-physical-attempt-v1", &[composition, &identity]);
        Ok(Self {
            store,
            composition: composition.into(),
            key,
            ticket,
        })
    }

    pub(crate) fn ticket(&self) -> &ModelReconciliationTicket {
        &self.ticket
    }

    async fn load(&self) -> Result<(Option<u64>, JournalState), Error> {
        match self.store.load(&self.key).await? {
            None => Ok((
                None,
                JournalState {
                    ticket: self.ticket.clone(),
                    requests: Vec::new(),
                    admission: None,
                    generation_only: BTreeMap::new(),
                    settlement: None,
                    closed: false,
                    owner_epoch: None,
                    deferral: None,
                },
            )),
            Some(cp) if cp.version == 1 && cp.composition == self.composition => {
                let state: JournalState = serde_json::from_value(cp.state.data).map_err(error)?;
                if state.ticket != self.ticket {
                    return Err(error("physical model attempt identity changed"));
                }
                for (index, receipt) in state.requests.iter().enumerate() {
                    let ordinal = index as u64 + 1;
                    if receipt.request.ordinal != ordinal
                        || receipt.request.id != self.physical_id(ordinal)
                        || !validate_identity(&receipt.request.route)
                        || !validate_identity(&receipt.request.request_digest)
                        || receipt
                            .request
                            .receipt_authority
                            .as_ref()
                            .is_some_and(|id| !validate_identity(id))
                        || receipt.authoritative.as_ref().is_some_and(|proof| {
                            proof.request != receipt.request
                                || receipt.request.receipt_authority.as_deref()
                                    != Some(&proof.authority)
                                || !validate_identity(&proof.receipt_id)
                        })
                    {
                        return Err(error("invalid physical model request journal"));
                    }
                    if let Some(observation) = receipt.observation {
                        validate_observation(observation)?;
                        if let Some(proof) = &receipt.authoritative {
                            check_compatible(observation, proof.outcome)?;
                        }
                    }
                }
                if state.generation_only.iter().any(|(ordinal, identity)| {
                    *ordinal == 0
                        || *ordinal > state.requests.len() as u64
                        || !validate_identity(identity)
                }) {
                    return Err(error("invalid physical effect authority evidence"));
                }
                if let Some(admission) = &state.admission {
                    admission.validate(&state.ticket)?;
                    if state.requests.is_empty() {
                        return Err(error("admission without a physical claim"));
                    }
                }
                if let Some(intent) = &state.deferral {
                    if state.admission.as_ref().is_some_and(|a| {
                        a.floors != intent.floors
                            || a.unmetered != intent.unmetered
                            || a.store_identity != intent.store_identity
                    }) {
                        return Err(error("retirement changed original admission"));
                    }
                    if intent.generation_only != state.generation_only {
                        return Err(error("deferred physical effect evidence changed"));
                    }
                    intent.proof(&state.ticket)?;
                    intent.check_current(&state.requests)?;
                    if !state.closed {
                        return Err(error("deferred physical attempt reopened"));
                    }
                }
                Ok((Some(cp.revision), state))
            }
            Some(_) => Err(error("physical model journal composition/version changed")),
        }
    }

    fn physical_id(&self, ordinal: u64) -> String {
        crate::identity::key_hash(
            "model-physical-request-v1",
            &[&self.key, &ordinal.to_string()],
        )
    }

    async fn save(&self, revision: Option<u64>, state: JournalState) -> Result<(), Error> {
        let data = serde_json::to_value(state).map_err(error)?;
        self.store
            .save(
                &self.key,
                revision,
                Checkpoint {
                    version: 1,
                    revision: revision
                        .unwrap_or(0)
                        .checked_add(1)
                        .ok_or_else(|| error("physical journal revision exhausted"))?,
                    composition: self.composition.clone(),
                    state: RunState {
                        data,
                        ..Default::default()
                    },
                },
            )
            .await
    }

    #[cfg(test)]
    pub(crate) async fn claim(
        &self,
        ordinal: u64,
        route: String,
        request_digest: String,
    ) -> Result<PhysicalRequest, Error> {
        self.claim_scoped(ordinal, route, request_digest, None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn claim_scoped(
        &self,
        ordinal: u64,
        route: String,
        request_digest: String,
        receipt_authority: Option<String>,
    ) -> Result<PhysicalRequest, Error> {
        self.claim_with_effect(
            ordinal,
            route,
            request_digest,
            receipt_authority,
            None,
            None,
        )
        .await
    }

    pub(crate) async fn claim_with_effect(
        &self,
        ordinal: u64,
        route: String,
        request_digest: String,
        receipt_authority: Option<String>,
        generation_only: Option<String>,
        admission: Option<&OriginalAdmission>,
    ) -> Result<PhysicalRequest, Error> {
        if generation_only
            .as_ref()
            .is_some_and(|id| !validate_identity(id))
        {
            return Err(error("invalid generation-only authority identity"));
        }
        if !validate_identity(&route) || !validate_identity(&request_digest) {
            return Err(error("invalid physical model route/request digest"));
        }
        if receipt_authority
            .as_ref()
            .is_some_and(|id| !validate_identity(id))
        {
            return Err(error("invalid receipt authority identity"));
        }
        let (revision, mut state) = self.load().await?;
        // Only a first creation of the exact next ordinal may send. Even a
        // match on route and body does not authorize an ambiguous replay.
        if state.closed || state.settlement.is_some() || ordinal != state.requests.len() as u64 + 1
        {
            return Err(error(
                "physical model request already claimed; reconcile original attempt",
            ));
        }
        if state
            .requests
            .last()
            .is_some_and(|r| r.authoritative.is_none() && (r.observation.is_none()
                || matches!(r.observation, Some(PhysicalObservation::HttpStatus { status }) if status >= 500)))
        {
            return Err(error(
                "previous physical model request has no terminal observation",
            ));
        }
        let epoch = self.store.fencing_epoch();
        if state.requests.is_empty() {
            if let Some(admission) = admission {
                admission.validate(&self.ticket)?;
            }
            state.admission = admission.cloned();
            state.owner_epoch = epoch;
        } else if state.owner_epoch != epoch {
            return Err(error("physical dispatch belongs to another owner epoch"));
        }
        if state.admission.as_ref() != admission {
            return Err(error("physical dispatch original admission changed"));
        }
        let request = PhysicalRequest {
            id: self.physical_id(ordinal),
            ordinal,
            route,
            request_digest,
            receipt_authority,
        };
        if let Some(authority) = generation_only {
            state.generation_only.insert(ordinal, authority);
        }
        state.requests.push(PhysicalReceipt {
            request: request.clone(),
            observation: None,
            authoritative: None,
        });
        self.save(revision, state).await?;
        Ok(request)
    }

    pub(crate) async fn observe(
        &self,
        request: &PhysicalRequest,
        observation: PhysicalObservation,
    ) -> Result<(), Error> {
        validate_observation(observation)?;
        // Allow an exact duplicate after a lost ACK. A conflicting value or
        // receipt for another account/route/attempt is never a replacement.
        let (revision, mut state) = self.load().await?;
        let receipt = request
            .ordinal
            .checked_sub(1)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|i| state.requests.get_mut(i))
            .filter(|r| &r.request == request)
            .ok_or_else(|| error("physical receipt has wrong attempt or route"))?;
        if let Some(authoritative) = &receipt.authoritative {
            check_compatible(observation, authoritative.outcome)?;
        }
        match receipt.observation {
            Some(old) if old == observation => return Ok(()),
            Some(_) => return Err(error("conflicting physical model observation")),
            None => receipt.observation = Some(observation),
        }
        match self.save(revision, state).await {
            Ok(()) => Ok(()),
            Err(original) => {
                // Never re-send transport. Only acknowledge a reread of this
                // exact receipt if the previous write actually committed.
                let (_, saved) = self.load().await?;
                if saved
                    .requests
                    .iter()
                    .any(|r| r.request == *request && r.observation == Some(observation))
                {
                    Ok(())
                } else {
                    Err(original)
                }
            }
        }
    }

    /// Receipt identity is unique across logical attempts using the same
    /// external authority. A lost acknowledgement can finish the same entry,
    /// but one provider receipt cannot be attributed to a second task.
    async fn bind_authoritative_identity(
        &self,
        receipt: &AuthoritativeReceipt,
    ) -> Result<(), Error> {
        let key = crate::identity::key_hash(
            "model-provider-receipt-v1",
            &[&receipt.authority, &receipt.receipt_id],
        );
        let expected = serde_json::to_value(receipt).map_err(error)?;
        let verify = |cp: Checkpoint| {
            if cp.version != 1
                || cp.composition != "model-provider-receipt-v1"
                || cp.state.data != expected
            {
                return Err(error(
                    "provider receipt identity reused for another physical request",
                ));
            }
            Ok(())
        };
        if let Some(cp) = self.store.load(&key).await? {
            return verify(cp);
        }
        let cp = Checkpoint {
            version: 1,
            revision: 1,
            composition: "model-provider-receipt-v1".into(),
            state: RunState {
                data: expected.clone(),
                ..Default::default()
            },
        };
        match self.store.save(&key, None, cp).await {
            Ok(()) => Ok(()),
            Err(original) => match self.store.load(&key).await? {
                Some(cp) => verify(cp),
                None => Err(original),
            },
        }
    }
    async fn accept_authority(
        &self,
        receipt: AuthoritativeReceipt,
        source: &dyn ReceiptAuthority,
    ) -> Result<(), Error> {
        // The trusted source must declare the original route's exact authority,
        // not simply whatever model/account is currently selected.
        if receipt.request.receipt_authority.as_deref() != Some(&receipt.authority)
            || source.identity_for_route(&receipt.request.route).as_deref()
                != Some(&receipt.authority)
            || !validate_identity(&receipt.authority)
            || !validate_identity(&receipt.receipt_id)
        {
            return Err(error("foreign physical receipt authority"));
        }
        if let AuthoritativeOutcome::Usage {
            input_tokens,
            output_tokens,
        } = receipt.outcome
            && input_tokens.checked_add(output_tokens).is_none()
        {
            return Err(error("authoritative usage overflow"));
        }
        let (revision, mut state) = self.load().await?;
        let entry = receipt
            .request
            .ordinal
            .checked_sub(1)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|i| state.requests.get_mut(i))
            .filter(|r| r.request == receipt.request)
            .ok_or_else(|| error("authoritative receipt targets another physical attempt"))?;
        if let Some(observation) = entry.observation {
            check_compatible(observation, receipt.outcome)?;
        }
        if let Some(old) = &entry.authoritative {
            return if old == &receipt {
                Ok(())
            } else {
                Err(error("conflicting authoritative receipt"))
            };
        }
        self.bind_authoritative_identity(&receipt).await?;
        entry.authoritative = Some(receipt.clone());
        match self.save(revision, state).await {
            Ok(()) => Ok(()),
            Err(original) => {
                if self
                    .receipts()
                    .await?
                    .iter()
                    .any(|r| r.authoritative.as_ref() == Some(&receipt))
                {
                    Ok(())
                } else {
                    Err(original)
                }
            }
        }
    }

    /// Query only a previously bound authority, never a newly preferred route.
    /// Lookup errors and absent records cannot authorize another send.
    pub(crate) async fn resolve(
        &self,
        source: &dyn ReceiptAuthority,
    ) -> Result<Vec<PhysicalReceipt>, Error> {
        for entry in self.receipts().await? {
            if entry.authoritative.is_some()
                || matches!(
                    entry.observation,
                    Some(PhysicalObservation::Usage { .. } | PhysicalObservation::Unsent)
                )
            {
                continue;
            }
            let Some(authority) = &entry.request.receipt_authority else {
                continue;
            };
            if source.identity_for_route(&entry.request.route).as_ref() != Some(authority) {
                continue;
            }
            if let Ok(Ok(Some(receipt))) = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                source.lookup(&entry.request),
            )
            .await
            {
                if receipt.request != entry.request {
                    return Err(error("lookup receipt targets another physical request"));
                }
                self.accept_authority(receipt, source).await?;
            }
        }
        self.receipts().await
    }

    /// Write ahead of the single native budget deferral transaction. This
    /// does not settle billing, provide effect proof, or permit another send.
    /// Call only after the dispatch's in-process fence has closed.
    pub(crate) async fn prepare_deferral(
        &self,
        reservations: &[BudgetReservation],
        local_dispatch_count: u64,
        original_receipts: &[PhysicalReceipt],
        successor: Option<SuccessorPermit>,
    ) -> Result<ModelDeferral, Error> {
        self.prepare_deferral_kind(
            reservations
                .iter()
                .map(|r| (r.scope().clone(), r.request().clone()))
                .collect(),
            local_dispatch_count,
            original_receipts,
            false,
            successor,
            false,
            None,
        )
        .await
    }
    pub(crate) async fn prepare_unmetered_deferral(
        &self,
        local_dispatch_count: u64,
        original_receipts: &[PhysicalReceipt],
        successor: Option<SuccessorPermit>,
    ) -> Result<ModelDeferral, Error> {
        self.prepare_deferral_kind(
            Vec::new(),
            local_dispatch_count,
            original_receipts,
            true,
            successor,
            false,
            None,
        )
        .await
    }
    pub(crate) async fn prepare_orphan_deferral(
        &self,
        admission: &OriginalAdmission,
        original_receipts: &[PhysicalReceipt],
        successor: Option<SuccessorPermit>,
    ) -> Result<ModelDeferral, Error> {
        self.prepare_deferral_kind(
            admission.floors.clone(),
            original_receipts.len() as u64,
            original_receipts,
            admission.unmetered,
            successor,
            true,
            None,
        )
        .await
    }

    pub(crate) async fn prepare_semantic_deferral(
        &self,
        reservations: &[BudgetReservation],
        local_dispatch_count: u64,
        receipts: &[PhysicalReceipt],
        unmetered: bool,
        sealed_outcome: Option<serde_json::Value>,
    ) -> Result<ModelDeferral, Error> {
        self.prepare_deferral_kind(
            reservations
                .iter()
                .map(|r| (r.scope().clone(), r.request().clone()))
                .collect(),
            local_dispatch_count,
            receipts,
            unmetered,
            None,
            false,
            sealed_outcome,
        )
        .await
    }

    async fn prepare_deferral_kind(
        &self,
        floors: Vec<(BudgetScope, BudgetRequest)>,
        local_dispatch_count: u64,
        original_receipts: &[PhysicalReceipt],
        unmetered: bool,
        successor: Option<SuccessorPermit>,
        orphaned: bool,
        sealed_outcome: Option<serde_json::Value>,
    ) -> Result<ModelDeferral, Error> {
        let (revision, mut state) = self.load().await?;
        if let Some(intent) = &state.deferral {
            if intent.floors != floors
                || intent.local_dispatch_count != local_dispatch_count
                || intent.unmetered != unmetered
                || intent.sealed_outcome != sealed_outcome
            {
                return Err(error("model deferral replay changed original admission"));
            }
            return intent.proof(&self.ticket);
        }
        if state.closed || state.settlement.is_some() {
            return Err(error("physical attempt already closed for another reason"));
        }
        if state
            .admission
            .as_ref()
            .is_some_and(|a| a.floors != floors || a.unmetered != unmetered)
            || orphaned && (state.admission.is_none() || !self.newer_owner(&state))
        {
            return Err(error(
                "retirement lacks the original admission or fenced owner",
            ));
        }
        let mut intent = DeferralIntent {
            floors,
            store_identity: state
                .admission
                .as_ref()
                .and_then(|a| a.store_identity.clone()),
            original_receipts: original_receipts.to_vec(),
            local_dispatch_count,
            generation_only: state.generation_only.clone(),
            successor: None,
            sealed_outcome,
            unmetered,
        };
        intent.check_current(&state.requests)?;
        if intent.sealed_outcome.is_none() && intent.regeneration_authorized() {
            intent.successor = successor;
        }
        let proof = intent.proof(&self.ticket)?;
        state.closed = true;
        state.deferral = Some(intent);
        match self.save(revision, state).await {
            Ok(()) => Ok(proof),
            Err(original) => {
                // Lost ACK can only acknowledge the exact immutable intent.
                if self
                    .deferred_proof()
                    .await?
                    .is_some_and(|saved| saved.evidence_digest == proof.evidence_digest)
                {
                    Ok(proof)
                } else {
                    Err(original)
                }
            }
        }
    }

    pub(crate) async fn deferred_proof(&self) -> Result<Option<ModelDeferral>, Error> {
        let (_, state) = self.load().await?;
        state
            .deferral
            .as_ref()
            .map(|intent| intent.proof(&self.ticket))
            .transpose()
    }

    pub(crate) async fn retired_accounting_intent(
        &self,
    ) -> Result<Option<RetiredAccountingIntent>, Error> {
        let (_, state) = self.load().await?;
        state
            .deferral
            .as_ref()
            .map(|intent| {
                Ok(RetiredAccountingIntent {
                    proof: intent.proof(&self.ticket)?,
                    floors: intent.floors.clone(),
                    successor: intent.successor,
                    sealed_outcome: intent.sealed_outcome.clone(),
                    unmetered: intent.unmetered,
                    store_identity: intent.store_identity.clone(),
                })
            })
            .transpose()
    }

    pub(crate) async fn sealed_outcome(&self) -> Result<Option<serde_json::Value>, Error> {
        let (_, state) = self.load().await?;
        Ok(state.deferral.and_then(|intent| intent.sealed_outcome))
    }

    pub(crate) async fn deferred_successor(&self) -> Result<Option<SuccessorPermit>, Error> {
        let (_, state) = self.load().await?;
        Ok(state.deferral.and_then(|intent| intent.successor))
    }

    pub(crate) async fn regeneration_authorized(&self) -> Result<bool, Error> {
        let (_, state) = self.load().await?;
        Ok(state
            .deferral
            .as_ref()
            .is_some_and(DeferralIntent::regeneration_authorized))
    }

    /// Durable write-ahead of the native logical settlement, after collection
    /// and before BudgetStore commit. BudgetStore remains the single accounting
    /// authority; this is recovery evidence, not a second charge.
    pub(crate) async fn prepare_settlement(&self, settlement: BudgetReceipt) -> Result<(), Error> {
        let (revision, mut state) = self.load().await?;
        if state.requests.is_empty() {
            // Legacy SDK adapters using before_send have no physical proof.
            return Ok(());
        }
        if let Some(intent) = &state.deferral {
            if let Some(sealed) = &intent.sealed_outcome {
                let mut semantic = settlement.value.clone();
                let fields = semantic
                    .as_object_mut()
                    .ok_or_else(|| error("sealed settlement is not an outcome"))?;
                fields.remove("physical_receipts");
                fields.remove("transport_dispatches");
                if &semantic != sealed {
                    return Err(error("late accounting changed sealed model outcome"));
                }
            } else if settlement
                .value
                .get("outcome")
                .and_then(serde_json::Value::as_str)
                != Some("failed")
            {
                return Err(error(
                    "deferred attempt may settle only as its sealed outcome or retired failure",
                ));
            }
        }
        if let Some(old) = &state.settlement {
            if old == &settlement {
                return Ok(());
            }
            return Err(error("physical model settlement changed"));
        }
        state.settlement = Some(settlement);
        state.closed = true;
        self.save(revision, state).await
    }

    fn newer_owner(&self, state: &JournalState) -> bool {
        match (&state.owner_epoch, self.store.fencing_epoch()) {
            (Some(previous), Some(current)) => {
                previous.scope == current.scope && current.generation > previous.generation
            }
            _ => false,
        }
    }
    pub(crate) async fn orphaned_admission(&self) -> Result<Option<OriginalAdmission>, Error> {
        let (_, state) = self.load().await?;
        if state.closed
            || state.settlement.is_some()
            || state.requests.is_empty()
            || !self.newer_owner(&state)
        {
            return Ok(None);
        }
        Ok(state.admission)
    }
    pub(crate) async fn recovery_regeneration_authorized(&self) -> Result<bool, Error> {
        let (_, state) = self.load().await?;
        Ok(self.newer_owner(&state)
            && generation_only_or_unsent(&state.requests, &state.generation_only))
    }

    pub(crate) async fn unfinished_receipts(
        &self,
        authority: Option<&dyn ReceiptAuthority>,
    ) -> Result<Vec<PhysicalReceipt>, Error> {
        let (_, state) = self.load().await?;
        // An in-process callback can have classified usage while its
        // response is still being delivered. Only a strictly newer, same
        // storage/run lease fences that original worker. A standalone SDK
        // must use explicit reconciliation rather than guessing from clocks.
        let newer_owner = self.newer_owner(&state);
        if state.deferral.is_none() && (state.closed || !newer_owner) {
            return Ok(Vec::new());
        }
        // A durably retired deferred candidate can only recover accounting
        // observations, never its semantic output or a physical send token.
        if let Some(authority) = authority {
            return self.resolve(authority).await;
        }
        Ok(state.requests)
    }

    pub(crate) async fn settlement(&self) -> Result<Option<BudgetReceipt>, Error> {
        Ok(self.load().await?.1.settlement)
    }

    /// The authoritative budget receipt is committed. Keep the physical
    /// observations, but avoid retaining a second copy of a potentially large
    /// model result. This is best-effort compaction, not a recovery decision.
    pub(crate) async fn clear_settlement(&self) -> Result<(), Error> {
        let (revision, mut state) = self.load().await?;
        if state.settlement.take().is_some() {
            self.save(revision, state).await?;
        }
        Ok(())
    }

    /// The unmetered semantic journal has committed its original native
    /// attempt. A closed local receipt set may corroborate an explicitly
    /// stored length-discard outcome; deferred/legacy admissions cannot.
    pub(crate) async fn settled_unmetered_receipts(
        &self,
    ) -> Result<Option<Vec<PhysicalReceipt>>, Error> {
        let (_, state) = self.load().await?;
        Ok((state.closed
            && state.deferral.is_none()
            && state.admission.as_ref().is_some_and(|a| a.unmetered))
        .then_some(state.requests))
    }

    /// Original local terminal receipts for proof projection only. A retired
    /// or reconstructed attempt requires independent reconciliation instead.
    pub(crate) async fn settled_local_receipts(
        &self,
    ) -> Result<Option<Vec<PhysicalReceipt>>, Error> {
        let (_, state) = self.load().await?;
        Ok(
            (state.closed && state.deferral.is_none() && state.admission.is_some())
                .then_some(state.requests),
        )
    }

    pub(crate) async fn receipts(&self) -> Result<Vec<PhysicalReceipt>, Error> {
        Ok(self.load().await?.1.requests)
    }
}

fn check_compatible(
    observation: PhysicalObservation,
    outcome: AuthoritativeOutcome,
) -> Result<(), Error> {
    match (observation, outcome) {
        (
            PhysicalObservation::Usage {
                input_tokens: i,
                output_tokens: o,
            },
            AuthoritativeOutcome::Usage {
                input_tokens,
                output_tokens,
            },
        ) if i == input_tokens && o == output_tokens => Ok(()),
        (PhysicalObservation::Usage { .. } | PhysicalObservation::Unsent, _) => Err(error(
            "authoritative receipt conflicts with the local physical observation",
        )),
        (PhysicalObservation::CompletedWithoutUsage, AuthoritativeOutcome::NoEffect) => Err(error(
            "no-effect receipt conflicts with a completed response",
        )),
        _ => Ok(()),
    }
}

impl crate::Agent {
    /// Read or reconcile original provider-side accounting evidence. This
    /// never launches the Agent, transfers results to another request, or
    /// rewrites an already settled conservative budget receipt.
    pub async fn model_physical_receipts(
        &self,
        ticket: &ModelReconciliationTicket,
        authority: Option<&dyn ReceiptAuthority>,
    ) -> Result<Vec<PhysicalReceipt>, Error> {
        let store = self
            .checkpoint_store()
            .ok_or_else(|| error("model physical receipt lookup requires a checkpointer"))?;
        let journal = Journal::new(store, self.composition_identity(), ticket.clone())?;
        match authority {
            Some(authority) => journal.resolve(authority).await,
            None => journal.receipts().await,
        }
    }
}

pub(crate) fn validate_identity(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn validate_observation(observation: PhysicalObservation) -> Result<(), Error> {
    match observation {
        PhysicalObservation::Usage {
            input_tokens,
            output_tokens,
        } if input_tokens
            .checked_add(output_tokens)
            .is_some_and(|n| n > 0) =>
        {
            Ok(())
        }
        PhysicalObservation::HttpStatus { status } if (300..=599).contains(&status) => Ok(()),
        PhysicalObservation::Unsent | PhysicalObservation::CompletedWithoutUsage => Ok(()),
        _ => Err(error("invalid physical model observation")),
    }
}

// Native transport authority tests use independent clients to the same
// checkpoint and real CAS semantics, not a single process-local mutex.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::governance::ModelRetryTicket;

    fn ticket(operation: &str) -> ModelReconciliationTicket {
        ModelReconciliationTicket {
            request: ModelRetryTicket {
                thread_id: "thread".into(),
                run_id: "run".into(),
                operation_id: operation.into(),
                operation_scope: None,
                request_fingerprint: "a".repeat(64),
                generation: 0,
            },
            attempt: 0,
        }
    }
    #[tokio::test]
    async fn generation_effect_authority_is_bound_to_actual_wire_and_durable_retirement() {
        struct Authority;
        impl GenerationEffectAuthority for Authority {
            fn certify_generation_only(&self, route: &str, wire: &[u8]) -> Option<String> {
                (route == "b".repeat(64) && wire == b"pure generation").then(|| "c".repeat(64))
            }
        }
        use sha2::{Digest, Sha256};
        let store = Arc::new(crate::InMemoryCheckpointer::default());
        for (operation, route, body, expected) in [
            ("pure", "b".repeat(64), b"pure generation".as_slice(), true),
            (
                "hosted",
                "b".repeat(64),
                b"hosted side effect".as_slice(),
                false,
            ),
            (
                "foreign",
                "f".repeat(64),
                b"pure generation".as_slice(),
                false,
            ),
        ] {
            let t = ticket(operation);
            let journal = Journal::new(store.clone(), "composition", t.clone()).unwrap();
            let dispatch = crate::model::ModelDispatch::journaled(Some(journal))
                .with_effect_authority(Some(Arc::new(GenerationEffectAuthorityBinding(Arc::new(
                    Authority,
                )))));
            let physical = dispatch
                .before_physical_send_with_body(route, body)
                .await
                .unwrap();
            assert_eq!(
                physical.request().request_digest,
                format!("{:x}", Sha256::digest(body))
            );
            let (count, _) = dispatch.close_attempt().unwrap();
            let receipts = dispatch.physical_receipts().await.unwrap();
            let reopened = Journal::new(store.clone(), "composition", t.clone()).unwrap();
            assert!(!reopened.regeneration_authorized().await.unwrap());
            let proof = reopened
                .prepare_unmetered_deferral(
                    count,
                    &receipts,
                    Some(SuccessorPermit {
                        attempt: 1,
                        retry_at_ms: 123,
                        recovery_deadline_ms: None,
                    }),
                )
                .await
                .unwrap();
            assert_eq!(reopened.regeneration_authorized().await.unwrap(), expected);
            assert_eq!(
                reopened.deferred_successor().await.unwrap(),
                expected.then_some(SuccessorPermit {
                    attempt: 1,
                    retry_at_ms: 123,
                    recovery_deadline_ms: None
                })
            );
            // A late billed result cannot mutate the original authority or permit replay.
            physical
                .observe(PhysicalObservation::Usage {
                    input_tokens: 10,
                    output_tokens: 2,
                })
                .await
                .unwrap();
            assert_eq!(
                reopened
                    .deferred_proof()
                    .await
                    .unwrap()
                    .unwrap()
                    .evidence_digest,
                proof.evidence_digest
            );
            assert_eq!(reopened.regeneration_authorized().await.unwrap(), expected);
            assert!(
                reopened
                    .claim(2, "b".repeat(64), "d".repeat(64))
                    .await
                    .is_err()
            );
        }
        // A digest-only legacy adapter cannot reuse an authority's decision.
        let t = ticket("legacy");
        let journal = Journal::new(store.clone(), "composition", t.clone()).unwrap();
        let dispatch =
            crate::model::ModelDispatch::journaled(Some(journal)).with_effect_authority(Some(
                Arc::new(GenerationEffectAuthorityBinding(Arc::new(Authority))),
            ));
        dispatch
            .before_physical_send(
                "b".repeat(64),
                format!("{:x}", Sha256::digest(b"pure generation")),
            )
            .await
            .unwrap();
        let (count, _) = dispatch.close_attempt().unwrap();
        let journal = Journal::new(store, "composition", t).unwrap();
        journal
            .prepare_unmetered_deferral(
                count,
                &dispatch.physical_receipts().await.unwrap(),
                Some(SuccessorPermit {
                    attempt: 1,
                    retry_at_ms: 123,
                    recovery_deadline_ms: None,
                }),
            )
            .await
            .unwrap();
        assert!(!journal.regeneration_authorized().await.unwrap());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn deferred_physical_intent_survives_crash_before_ledger_commit() {
        use crate::durable::SqliteStore;
        use crate::governance::{
            BudgetActivity, BudgetCost, BudgetGroupDecision, BudgetLimits, BudgetSpec, BudgetStore,
        };
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("runtime.db");
        let store = SqliteStore::open(&db).unwrap();
        let ticket = ticket("deferred");
        let spec = BudgetSpec {
            scope: BudgetScope {
                root_run_id: "run".into(),
                identity: "budget".into(),
            },
            limits: BudgetLimits {
                max_concurrent_operations: Some(1),
                max_model_calls: Some(2),
                ..Default::default()
            },
        };
        let req = BudgetRequest {
            operation_id: serde_json::to_string(&("deferred", 0)).unwrap(),
            fingerprint: ticket.request.request_fingerprint.clone(),
            reserve: BudgetCost {
                model_calls: 1,
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
            depth: 0,
            activity: BudgetActivity::Operation,
            unbounded_tokens: false,
        };
        let BudgetGroupDecision::Ready(held) = store
            .admit_group(std::slice::from_ref(&spec), &req, false)
            .await
            .unwrap()
        else {
            panic!("admission")
        };
        let journal = Journal::new(Arc::new(store.clone()), "composition", ticket.clone()).unwrap();
        let physical = journal
            .claim(1, "b".repeat(64), "c".repeat(64))
            .await
            .unwrap();
        let original = journal.receipts().await.unwrap();
        let proof = journal
            .prepare_deferral(&held, 1, &original, None)
            .await
            .unwrap();
        // Simulate crash after writing intent, before releasing the durable budget occupancy.
        drop(journal);
        drop(store);
        let store = SqliteStore::open(&db).unwrap();
        let journal = Journal::new(Arc::new(store.clone()), "composition", ticket).unwrap();
        assert_eq!(
            store
                .inspect(&spec.scope)
                .await
                .unwrap()
                .unwrap()
                .active_operations,
            1
        );
        assert!(
            journal
                .claim(2, "b".repeat(64), "c".repeat(64))
                .await
                .is_err()
        );
        let persisted = journal.deferred_proof().await.unwrap().unwrap();
        assert_eq!(proof.evidence_digest, persisted.evidence_digest);
        store.defer_model_group(&held, &persisted).await.unwrap();
        store.defer_model_group(&held, &persisted).await.unwrap();
        assert_eq!(
            store
                .inspect(&spec.scope)
                .await
                .unwrap()
                .unwrap()
                .active_operations,
            0
        );
        journal
            .observe(
                &physical,
                PhysicalObservation::Usage {
                    input_tokens: 4,
                    output_tokens: 2,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            journal
                .deferred_proof()
                .await
                .unwrap()
                .unwrap()
                .evidence_digest,
            proof.evidence_digest
        );
        assert_eq!(
            summarize(&journal.unfinished_receipts(None).await.unwrap())
                .unwrap()
                .known_input,
            4
        );
        assert!(
            journal
                .prepare_settlement(BudgetReceipt {
                    used: req.reserve,
                    value: json!({"outcome":"completed","response":"late old answer"})
                })
                .await
                .is_err()
        );
        let late = BudgetReceipt {
            used: BudgetCost {
                model_calls: 1,
                input_tokens: 4,
                output_tokens: 2,
                ..Default::default()
            },
            value: json!({"outcome":"failed","accounting":"original_only"}),
        };
        journal.prepare_settlement(late.clone()).await.unwrap();
        store.settle_group(&held, late.clone()).await.unwrap();
        journal.clear_settlement().await.unwrap();
        let summary = store.inspect(&spec.scope).await.unwrap().unwrap();
        assert_eq!(summary.used, late.used);
        assert_eq!(summary.reserved, BudgetCost::default());
        assert_eq!(summary.active_operations, 0);
        assert_eq!(
            journal
                .deferred_proof()
                .await
                .unwrap()
                .unwrap()
                .evidence_digest,
            proof.evidence_digest
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn gateway_failover_fences_original_send_and_accepts_only_bound_late_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("runtime.db");
        let a = Journal::new(
            Arc::new(crate::durable::SqliteStore::open(&db).unwrap()),
            "composition",
            ticket("same"),
        )
        .unwrap();
        let b = Journal::new(
            Arc::new(crate::durable::SqliteStore::open(&db).unwrap()),
            "composition",
            ticket("same"),
        )
        .unwrap();
        let winner = a.claim(1, "b".repeat(64), "c".repeat(64)).await.unwrap();
        // Stub admission after durable possible-send claim.
        let creates = std::sync::atomic::AtomicUsize::new(1);
        drop(a);
        assert!(b.claim(1, "d".repeat(64), "c".repeat(64)).await.is_err());
        assert!(b.claim(2, "d".repeat(64), "c".repeat(64)).await.is_err());
        assert_eq!(b.receipts().await.unwrap().len(), 1);
        let mut foreign = winner.clone();
        foreign.route = "d".repeat(64);
        let usage = PhysicalObservation::Usage {
            input_tokens: 8,
            output_tokens: 3,
        };
        assert!(b.observe(&foreign, usage).await.is_err());
        b.observe(&winner, usage).await.unwrap();
        // ACK lost; exact replay does not change the metering record.
        b.observe(&winner, usage).await.unwrap();
        assert!(
            b.observe(
                &winner,
                PhysicalObservation::Usage {
                    input_tokens: 9,
                    output_tokens: 3
                }
            )
            .await
            .is_err()
        );
        assert_eq!(
            summarize(&b.receipts().await.unwrap()).unwrap().known_input,
            8
        );
        assert_eq!(creates.load(std::sync::atomic::Ordering::SeqCst), 1);
        let fresh = Journal::new(
            Arc::new(crate::durable::SqliteStore::open(&db).unwrap()),
            "composition",
            ticket("different"),
        )
        .unwrap();
        let request = fresh
            .claim(1, "d".repeat(64), "c".repeat(64))
            .await
            .unwrap();
        creates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_ne!(winner.id, request.id);
        assert_eq!(creates.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn known_partial_and_ambiguous_attempt_never_become_a_zero_usage_claim() {
        let journal = Journal::new(
            Arc::new(crate::InMemoryCheckpointer::default()),
            "composition",
            ticket("partial"),
        )
        .unwrap();
        let first = journal
            .claim(1, "b".repeat(64), "c".repeat(64))
            .await
            .unwrap();
        journal
            .observe(
                &first,
                PhysicalObservation::Usage {
                    input_tokens: 4,
                    output_tokens: 2,
                },
            )
            .await
            .unwrap();
        let second = journal
            .claim(2, "b".repeat(64), "e".repeat(64))
            .await
            .unwrap();
        let summary = summarize(&journal.receipts().await.unwrap()).unwrap();
        assert_eq!(
            (
                summary.known_input,
                summary.known_output,
                summary.known_requests,
                summary.unknown
            ),
            (4, 2, 1, 1)
        );
        assert!(summary.ambiguous_transport);
        assert!(
            journal
                .claim(3, "d".repeat(64), "f".repeat(64))
                .await
                .is_err()
        );
        journal
            .observe(&second, PhysicalObservation::Unsent)
            .await
            .unwrap();
        assert_eq!(
            summarize(&journal.receipts().await.unwrap())
                .unwrap()
                .unsent,
            1
        );
        let third = journal
            .claim(3, "d".repeat(64), "f".repeat(64))
            .await
            .unwrap();
        assert_ne!(second.id, third.id);
        journal
            .observe(&third, PhysicalObservation::HttpStatus { status: 503 })
            .await
            .unwrap();
        let summary = summarize(&journal.receipts().await.unwrap()).unwrap();
        assert_eq!(summary.unknown, 1);
        assert!(summary.ambiguous_transport);
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod authority_tests {
    use super::*;
    use crate::governance::ModelRetryTicket;
    use crate::lease::LeaseAuthority;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    struct Authority {
        route: String,
        identity: String,
        receipt: std::sync::Mutex<Option<AuthoritativeReceipt>>,
        lookups: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl ReceiptAuthority for Authority {
        fn identity_for_route(&self, route: &str) -> Option<String> {
            (route == self.route).then(|| self.identity.clone())
        }
        async fn lookup(&self, _: &PhysicalRequest) -> Result<Option<AuthoritativeReceipt>, Error> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Ok(self.receipt.lock().unwrap().clone())
        }
    }
    fn ticket() -> ModelReconciliationTicket {
        ModelReconciliationTicket {
            request: ModelRetryTicket {
                thread_id: "thread".into(),
                run_id: "run".into(),
                operation_id: "task".into(),
                operation_scope: None,
                request_fingerprint: "a".repeat(64),
                generation: 0,
            },
            attempt: 0,
        }
    }

    #[tokio::test]
    async fn only_new_fenced_owner_can_recover_and_only_original_authority_can_classify() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::durable::SqliteStore::open(&tmp.path().join("runtime.db")).unwrap();
        let lease_a = store
            .acquire_lease(
                "run-fence".into(),
                "gateway-a".into(),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        let a = Journal::new(
            Arc::new(store.fenced_state(&lease_a).unwrap()),
            "composition",
            ticket(),
        )
        .unwrap();
        let route = "b".repeat(64);
        let authority = "c".repeat(64);
        let request = a
            .claim_scoped(1, route.clone(), "d".repeat(64), Some(authority.clone()))
            .await
            .unwrap();
        let source = Authority {
            route: route.clone(),
            identity: authority.clone(),
            receipt: std::sync::Mutex::new(None),
            lookups: AtomicUsize::new(0),
        };
        assert!(
            a.unfinished_receipts(Some(&source))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(source.lookups.load(Ordering::SeqCst), 0);
        // The original generation is fenced before the next owner recovers.
        store.release_lease(&lease_a).await.unwrap();
        let lease_b = store
            .acquire_lease(
                "run-fence".into(),
                "gateway-b".into(),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert!(lease_b.fence() > lease_a.fence());
        assert!(
            a.observe(
                &request,
                PhysicalObservation::Usage {
                    input_tokens: 5,
                    output_tokens: 2
                }
            )
            .await
            .is_err()
        );
        let b = Journal::new(
            Arc::new(store.fenced_state(&lease_b).unwrap()),
            "composition",
            ticket(),
        )
        .unwrap();
        let foreign = Authority {
            route,
            identity: "f".repeat(64),
            receipt: std::sync::Mutex::new(None),
            lookups: AtomicUsize::new(0),
        };
        let before = b.unfinished_receipts(Some(&foreign)).await.unwrap();
        assert_eq!(foreign.lookups.load(Ordering::SeqCst), 0);
        assert_eq!(summarize(&before).unwrap().unknown, 1);
        let missing = b.unfinished_receipts(Some(&source)).await.unwrap();
        assert_eq!(summarize(&missing).unwrap().unknown, 1);
        let mut wrong_request = request.clone();
        wrong_request.route = "f".repeat(64);
        *source.receipt.lock().unwrap() = Some(AuthoritativeReceipt {
            request: wrong_request,
            authority: authority.clone(),
            receipt_id: "e".repeat(64),
            outcome: AuthoritativeOutcome::NoEffect,
        });
        assert!(b.unfinished_receipts(Some(&source)).await.is_err());
        // A real authority's fenced no-effect receipt, not a missing row.
        *source.receipt.lock().unwrap() = Some(AuthoritativeReceipt {
            request: request.clone(),
            authority,
            receipt_id: "e".repeat(64),
            outcome: AuthoritativeOutcome::NoEffect,
        });
        let resolved = b.unfinished_receipts(Some(&source)).await.unwrap();
        assert_eq!(summarize(&resolved).unwrap().no_effect, 1);
        assert_eq!(summarize(&resolved).unwrap().unknown, 0);
        let calls = source.lookups.load(Ordering::SeqCst);
        assert_eq!(
            b.unfinished_receipts(Some(&source)).await.unwrap(),
            resolved
        );
        assert_eq!(source.lookups.load(Ordering::SeqCst), calls);
        // This receipt allows the SDK to settle the original and start a new
        // admitted logical attempt. It never lets a different epoch append
        // another physical dispatch to the old attempt.
        assert!(b.claim(2, "f".repeat(64), "d".repeat(64)).await.is_err());
        // A receipt ID bound to A's original request cannot settle a
        // different logical task, even if a buggy source relabels it.
        let mut other_ticket = ticket();
        other_ticket.request.operation_id = "another-task".into();
        let other = Journal::new(
            Arc::new(store.fenced_state(&lease_b).unwrap()),
            "composition",
            other_ticket,
        )
        .unwrap();
        let other_request = other
            .claim_scoped(
                1,
                request.route.clone(),
                "d".repeat(64),
                request.receipt_authority.clone(),
            )
            .await
            .unwrap();
        *source.receipt.lock().unwrap() = Some(AuthoritativeReceipt {
            request: other_request,
            authority: source.identity.clone(),
            receipt_id: "e".repeat(64),
            outcome: AuthoritativeOutcome::NoEffect,
        });
        assert!(other.resolve(&source).await.is_err());
        assert_eq!(
            summarize(&other.receipts().await.unwrap()).unwrap().unknown,
            1
        );
        store.release_lease(&lease_b).await.unwrap();
    }
}
