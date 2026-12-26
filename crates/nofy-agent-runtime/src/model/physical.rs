//! Durable, per-logical-attempt transport evidence. A physical send claim is
//! committed before transport IO. It is a fence, not a provider admission or
//! billing assertion. A later worker never obtains the same physical claim.
use crate::governance::{BudgetReceipt, ModelReconciliationTicket};
use crate::{Checkpoint, Checkpointer, Error, RunState};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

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

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalState {
    ticket: ModelReconciliationTicket,
    requests: Vec<PhysicalReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settlement: Option<BudgetReceipt>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_epoch: Option<crate::state::CheckpointEpoch>,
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

    async fn load(&self) -> Result<(Option<u64>, JournalState), Error> {
        match self.store.load(&self.key).await? {
            None => Ok((
                None,
                JournalState {
                    ticket: self.ticket.clone(),
                    requests: Vec::new(),
                    settlement: None,
                    closed: false,
                    owner_epoch: None,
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

    pub(crate) async fn claim_scoped(
        &self,
        ordinal: u64,
        route: String,
        request_digest: String,
        receipt_authority: Option<String>,
    ) -> Result<PhysicalRequest, Error> {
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
            state.owner_epoch = epoch;
        } else if state.owner_epoch != epoch {
            return Err(error("physical dispatch belongs to another owner epoch"));
        }
        let request = PhysicalRequest {
            id: self.physical_id(ordinal),
            ordinal,
            route,
            request_digest,
            receipt_authority,
        };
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
        {
            if input_tokens.checked_add(output_tokens).is_none() {
                return Err(error("authoritative usage overflow"));
            }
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

    /// Durable write-ahead of the native logical settlement, after collection
    /// and before BudgetStore commit. BudgetStore remains the single accounting
    /// authority; this is recovery evidence, not a second charge.
    pub(crate) async fn prepare_settlement(&self, settlement: BudgetReceipt) -> Result<(), Error> {
        let (revision, mut state) = self.load().await?;
        if state.requests.is_empty() {
            // Legacy SDK adapters using before_send have no physical proof.
            return Ok(());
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

    pub(crate) async fn unfinished_receipts(
        &self,
        authority: Option<&dyn ReceiptAuthority>,
    ) -> Result<Vec<PhysicalReceipt>, Error> {
        let (_, state) = self.load().await?;
        // An in-process callback can have classified usage while its
        // response is still being delivered. Only a strictly newer, same
        // storage/run lease fences that original worker. A standalone SDK
        // must use explicit reconciliation rather than guessing from clocks.
        let newer_owner = match (&state.owner_epoch, self.store.fencing_epoch()) {
            (Some(previous), Some(current)) => {
                previous.scope == current.scope && current.generation > previous.generation
            }
            _ => false,
        };
        if state.closed || !newer_owner {
            return Ok(Vec::new());
        }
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
