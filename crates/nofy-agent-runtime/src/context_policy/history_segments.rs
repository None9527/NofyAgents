//! Physical checkpoint envelopes. Logical Checkpoint remains version 1.
//! A sealed transcript prefix has one small head; immutable segments live in
//! the same transactional checkpoint authority as the mutable tail.
use super::StoredContextSource;
use crate::{Checkpoint, Error, Message, RunState, identity, system};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MIN_SEAL_BYTES: usize = 64 * 1024;
fn invalid(s: &str) -> Error {
    Error::Checkpoint(format!("invalid history segment: {s}"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Head {
    end: usize,
    digest: String,
}
impl Head {
    pub(crate) fn key(&self, owner: &str, composition: &str) -> String {
        identity::key_hash(
            "history-segment-v1",
            &[owner, composition, &self.end.to_string(), &self.digest],
        )
    }
    fn valid(&self) -> bool {
        self.end > 0
            && self.digest.len() == 64
            && self.digest.bytes().all(|b| b.is_ascii_hexdigit())
    }
}
/// Receipt of an actual fenced native commit, not an external append assertion.
/// Constructed only after the storage transaction has verified a prefix.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct NativeHistorySeal {
    owner: String,
    composition: String,
    revision: u64,
    epoch: crate::state::CheckpointEpoch,
    physical_root_digest: String,
    head: super::history_catalog::Head,
    end: usize,
    proofs: BTreeSet<ProofKey>,
}
impl NativeHistorySeal {
    pub(crate) fn end(&self) -> usize {
        self.end
    }
    pub(crate) fn certifies_projection(&self, projection: &super::ActiveContextProjection) -> bool {
        projection.end <= self.end
            && self.proofs.contains(&(
                projection.start,
                projection.end,
                projection.source_digest.clone(),
            ))
    }
    pub(crate) fn catalog_head(&self) -> &super::history_catalog::Head {
        &self.head
    }
    pub(crate) fn validate_binding(
        &self,
        owner: &str,
        revision: Option<u64>,
        composition: &str,
        epoch: &crate::state::CheckpointEpoch,
    ) -> Result<(), Error> {
        if self.owner != owner
            || Some(self.revision) != revision
            || self.composition != composition
            || &self.epoch != epoch
            || u64::try_from(self.end).ok() != Some(self.head.visible_end())
        {
            return Err(invalid("native history seal authority changed"));
        }
        Ok(())
    }
    pub(crate) fn validate_root(&self, root: &Root, revision: u64) -> Result<(), Error> {
        if revision != self.revision
            || root.checkpoint.revision != revision
            || root.checkpoint.composition != self.composition
            || root.history_catalog_head.as_ref() != Some(&self.head)
        {
            return Err(invalid("native history seal head changed"));
        }
        Ok(())
    }
}

/// A lease-bound request to publish an independent immutable task snapshot
/// from the exact, already committed native history root. No public
/// constructor exposes an arbitrary source/checkpoint reference.
#[doc(hidden)]
#[derive(Debug)]
pub struct FrozenSnapshotWrite {
    pub(crate) source: NativeHistorySeal,
    pub(crate) key: String,
    pub(crate) composition: String,
}
impl FrozenSnapshotWrite {
    pub(crate) fn source_binding(&self) -> (&str, u64, &str) {
        (
            &self.source.owner,
            self.source.revision,
            &self.source.composition,
        )
    }
    pub(crate) fn validate_source(
        &self,
        root: &Root,
        payload: &str,
        revision: u64,
        epoch: &crate::state::CheckpointEpoch,
    ) -> Result<(), Error> {
        let (key, expected, composition) = self.source_binding();
        if self.key == key || self.key.is_empty() || self.key.starts_with("history-segment-v1:") {
            return Err(invalid("invalid frozen snapshot destination"));
        }
        self.source
            .validate_binding(key, Some(expected), composition, epoch)?;
        self.source.validate_root(root, revision)?;
        if system::digest_bytes(payload.as_bytes()) != self.source.physical_root_digest {
            return Err(invalid("frozen source root payload changed"));
        }
        Ok(())
    }
    pub(crate) fn plan(
        &self,
        mut root: Root,
        head: super::history_catalog::Head,
    ) -> Result<CatalogPlan, Error> {
        if head.visible_end() != self.source.head.visible_end()
            || head.prefix != self.source.head.prefix
            || head.lineage == self.source.head.lineage
        {
            return Err(invalid("frozen snapshot fork changed source range"));
        }
        root.checkpoint.revision = 1;
        root.checkpoint.composition = self.composition.clone();
        root.history_catalog_head = Some(head);
        Ok(CatalogPlan {
            root,
            chunks: Vec::new(),
            proofs: self.source.proofs.clone(),
            sealed_end: self.source.head.visible_end(),
        })
    }
}

/// Opaque internal checkpoint request. Third-party Checkpointer implementations
/// inherit the full-write behavior; only a native live-state owner constructs a delta.
#[doc(hidden)]
pub struct NativeHistoryWrite(WriteMode);
pub(crate) enum WriteMode {
    Full(Box<Checkpoint>),
    Delta {
        seal: NativeHistorySeal,
        plan: Box<CatalogPlan>,
    },
}
impl NativeHistoryWrite {
    pub(crate) fn full(checkpoint: Checkpoint) -> Self {
        Self(WriteMode::Full(Box::new(checkpoint)))
    }
    #[cfg(test)]
    pub(crate) fn is_incremental(&self) -> bool {
        matches!(&self.0, WriteMode::Delta { .. })
    }
    pub(crate) fn into_mode(self) -> WriteMode {
        self.0
    }
    pub(crate) fn delta(
        seal: NativeHistorySeal,
        live: &RunState,
        tail: Checkpoint,
    ) -> Result<Self, Error> {
        if tail.version != 1
            || tail.composition != seal.composition
            || seal.revision.checked_add(1) != Some(tail.revision)
            || live.messages.get(seal.end()..) != Some(tail.state.messages.as_slice())
        {
            return Err(invalid("native history tail does not match live append"));
        }
        validate_projections(live, &seal.proofs)?;
        let start = seal.end();
        let seal_count = if should_seal(&tail.state, &tail.state.messages)? {
            tail.state.messages.len()
        } else {
            0
        };
        let proofs = verified_active_proofs(
            live,
            start
                .checked_add(seal_count)
                .ok_or_else(|| invalid("catalog end overflow"))?,
        );
        let plan = catalog_plan_tail(tail, Some(seal.head.clone()), seal_count, proofs)?;
        Ok(Self(WriteMode::Delta {
            seal,
            plan: Box::new(plan),
        }))
    }
}

#[derive(Serialize)]
pub(crate) struct Root {
    #[serde(flatten)]
    pub(crate) checkpoint: Checkpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) history_head: Option<Head>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) history_catalog_head: Option<super::history_catalog::Head>,
}
// Flattening on deserialize routes the nested state through Serde's generic
// content buffer, which does not preserve JSON numeric map-key decoding (e.g.
// mailbox delivery/capture sequence IDs). Decode the same wire shape directly.
impl<'de> Deserialize<'de> for Root {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            version: u32,
            revision: u64,
            composition: String,
            state: RunState,
            #[serde(default)]
            history_head: Option<Head>,
            #[serde(default)]
            history_catalog_head: Option<super::history_catalog::Head>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            checkpoint: Checkpoint {
                version: wire.version,
                revision: wire.revision,
                composition: wire.composition,
                state: wire.state,
            },
            history_head: wire.history_head,
            history_catalog_head: wire.history_catalog_head,
        })
    }
}
impl Root {
    pub(crate) fn parse(payload: &str) -> Result<Self, Error> {
        let root: Self =
            serde_json::from_str(payload).map_err(|_| invalid("malformed checkpoint envelope"))?;
        match (
            root.checkpoint.version,
            root.history_head.as_ref(),
            root.history_catalog_head.as_ref(),
        ) {
            (1, None, None) => Ok(root),
            (2, Some(h), None)
                if h.valid()
                    && root.checkpoint.revision > 0
                    && root
                        .checkpoint
                        .state
                        .context_progress
                        .stored_context_sources
                        .is_empty() =>
            {
                Ok(root)
            }
            (3, None, Some(head))
                if root.checkpoint.revision > 0
                    && root
                        .checkpoint
                        .state
                        .context_progress
                        .stored_context_sources
                        .is_empty() =>
            {
                head.validate()?;
                Ok(root)
            }
            _ => Err(invalid("unsupported or inconsistent storage version")),
        }
    }
    /// Full public recovery only. The native catalog reader has already
    /// checked the actual checkpoint owner/revision/composition and root head,
    /// and materialized every authorized immutable chunk. Recompute projection
    /// digests on this cold path instead of trusting a mutable envelope.
    pub(crate) fn restore_catalog(
        mut self,
        mut messages: Vec<Message>,
    ) -> Result<Checkpoint, Error> {
        if self.checkpoint.version != 3 || self.history_head.is_some() {
            return Err(invalid("expected catalog root"));
        }
        let head = self
            .history_catalog_head
            .take()
            .ok_or_else(|| invalid("missing catalog root"))?;
        if u64::try_from(messages.len()).ok() != Some(head.visible_end()) {
            return Err(invalid("catalog prefix length differs from head"));
        }
        messages.append(&mut self.checkpoint.state.messages);
        self.checkpoint.state.messages = messages;
        self.checkpoint.version = 1;
        validate_projections(&self.checkpoint.state, &BTreeSet::new())?;
        Ok(self.checkpoint)
    }
    pub(crate) fn restore(mut self, prefix: VerifiedPrefix) -> Result<Checkpoint, Error> {
        let head = self
            .history_head
            .take()
            .ok_or_else(|| invalid("missing segmented root"))?;
        if prefix.head != head || prefix.messages.len() != head.end {
            return Err(invalid("prefix length differs from head"));
        }
        let mut messages = prefix.messages;
        messages.append(&mut self.checkpoint.state.messages);
        self.checkpoint.state.messages = messages;
        self.checkpoint.version = 1;
        validate_projections(&self.checkpoint.state, &prefix.proofs)?;
        Ok(self.checkpoint)
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    kind: String,
    owner: String,
    start: usize,
    previous: Option<Head>,
    // These exact subranges were verified against the raw messages at sealing.
    // The physical segment digest binds this certificate to its payload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    proofs: Vec<StoredContextSource>,
}
fn owner_digest(owner: &str) -> String {
    identity::key_hash_hex("history-segment-owner", &[owner])
}
type ProofKey = (usize, usize, String);

fn source_key(p: &StoredContextSource) -> ProofKey {
    (p.start, p.end, p.source_digest.clone())
}

fn validate_projections(state: &RunState, proofs: &BTreeSet<ProofKey>) -> Result<(), Error> {
    if !state.context_progress.stored_context_sources.is_empty() {
        return Err(invalid(
            "segmented checkpoint contains legacy storage references",
        ));
    }
    let mut end = 0;
    for p in &state.context_progress.active_projections {
        if p.start < end || p.end <= p.start {
            return Err(invalid("overlapping active projections"));
        }
        end = p.end;
        if proofs.contains(&(p.start, p.end, p.source_digest.clone())) {
            p.validate_shape(state)?;
        } else {
            p.validate(state)?;
        }
    }
    Ok(())
}

/// The only way to construct this is by digest-verifying the complete
/// contiguous segment chain in the calling storage transaction.
pub(crate) struct VerifiedPrefix {
    head: Head,
    pub(crate) messages: Vec<Message>,
    proofs: BTreeSet<ProofKey>,
}
pub(crate) struct Chain {
    head: Head,
    next: Option<Head>,
    chunks: Vec<Vec<Message>>,
    proofs: BTreeSet<ProofKey>,
}
impl Chain {
    pub(crate) fn new(head: Head) -> Self {
        Self {
            next: Some(head.clone()),
            head,
            chunks: Vec::new(),
            proofs: BTreeSet::new(),
        }
    }
    pub(crate) fn next(&self) -> Option<&Head> {
        self.next.as_ref()
    }
    pub(crate) fn accept(
        &mut self,
        owner: &str,
        composition: &str,
        revision: u64,
        payload: &str,
    ) -> Result<(), Error> {
        let head = self
            .next
            .take()
            .ok_or_else(|| invalid("unexpected segment"))?;
        // Hash physical bytes directly. This verifies the actual immutable
        // database record without building and re-encoding a canonical tree.
        if revision != 1 || system::digest_bytes(payload.as_bytes()) != head.digest {
            return Err(invalid("segment payload or revision changed"));
        }
        let mut record: Checkpoint =
            serde_json::from_str(payload).map_err(|_| invalid("malformed segment"))?;
        let meta: Meta = serde_json::from_value(std::mem::take(&mut record.state.data))
            .map_err(|_| invalid("malformed segment metadata"))?;
        let messages = std::mem::take(&mut record.state.messages);
        let count = messages.len();
        if record.version != 1
            || record.revision != 1
            || record.composition != composition
            || meta.kind != "history-segment-v1"
            || meta.owner != owner_digest(owner)
            || !head.valid()
            || count == 0
            || meta.start.checked_add(count) != Some(head.end)
            || meta
                .previous
                .as_ref()
                .map_or(meta.start != 0, |p| !p.valid() || p.end != meta.start)
            || serde_json::to_value(&record.state)
                .map_err(|_| invalid("malformed segment state"))?
                != serde_json::to_value(RunState::default())
                    .map_err(|_| invalid("malformed segment state"))?
        {
            return Err(invalid("identity, scope or contiguous range changed"));
        }
        let mut previous_end = meta.start;
        for proof in &meta.proofs {
            if proof.start < previous_end
                || proof.end <= proof.start
                || proof.end > head.end
                || proof.source_digest.len() != 64
                || !proof.source_digest.bytes().all(|b| b.is_ascii_hexdigit())
                || !self.proofs.insert(source_key(proof))
            {
                return Err(invalid("segment projection certificate out of bounds"));
            }
            previous_end = proof.end;
        }
        self.chunks.push(messages);
        self.next = meta.previous;
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<VerifiedPrefix, Error> {
        if self.next.is_some() {
            return Err(invalid("incomplete history chain"));
        }
        Ok(VerifiedPrefix {
            head: self.head,
            messages: self.chunks.into_iter().rev().flatten().collect(),
            proofs: self.proofs,
        })
    }
}
#[cfg(test)]
pub(crate) struct Plan {
    pub(crate) root: Root,
    pub(crate) segment: Option<(String, Checkpoint, String)>,
}
/// Explicit historical fixture writer only; production never creates v2.
#[cfg(test)]
pub(crate) fn plan(
    owner: &str,
    cp: Checkpoint,
    _previous: Option<(Head, VerifiedPrefix)>,
) -> Result<Plan, Error> {
    if cp.version != 1 || !cp.state.context_progress.stored_context_sources.is_empty() {
        return Err(invalid("logical write contains storage-only data"));
    }
    let seal = should_seal(&cp.state, &cp.state.messages)?;
    if seal {
        validate_projections(&cp.state, &BTreeSet::new())?;
    }
    plan_tail(owner, cp, seal)
}
/// A new write plans exactly one canonical v3 history root; legacy v2 is
/// only read for verified migration. The backend appends and replaces the head
/// inside its fenced checkpoint transaction before publishing a receipt.
pub(crate) struct CatalogPlan {
    pub(crate) root: Root,
    pub(crate) chunks: Vec<Vec<Message>>,
    proofs: BTreeSet<ProofKey>,
    sealed_end: u64,
}
impl CatalogPlan {
    pub(crate) fn chunk_proofs(
        &self,
        start: u64,
        len: usize,
    ) -> Result<Vec<StoredContextSource>, Error> {
        let start = usize::try_from(start).map_err(|_| invalid("catalog start out of bounds"))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| invalid("catalog end overflow"))?;
        Ok(self
            .proofs
            .iter()
            .filter(|(a, b, _)| *a >= start && *b <= end)
            .map(|(a, b, digest)| StoredContextSource {
                start: *a,
                end: *b,
                source_digest: digest.clone(),
            })
            .collect())
    }
    pub(crate) fn finish(&mut self, head: super::history_catalog::Head) -> Result<(), Error> {
        head.validate()?;
        if head.visible_end() == 0
            || head.visible_end() != self.sealed_end
            || self
                .root
                .history_catalog_head
                .as_ref()
                .is_none_or(|initial| initial.lineage != head.lineage)
        {
            return Err(invalid("catalog root differs from planned sealed range"));
        }
        self.root.history_catalog_head = Some(head);
        Ok(())
    }
    pub(crate) fn seal(
        &self,
        owner: &str,
        epoch: crate::state::CheckpointEpoch,
        payload: &str,
    ) -> Option<NativeHistorySeal> {
        let head = self.root.history_catalog_head.clone()?;
        let end = usize::try_from(head.visible_end()).ok()?;
        Some(NativeHistorySeal {
            owner: owner.into(),
            composition: self.root.checkpoint.composition.clone(),
            revision: self.root.checkpoint.revision,
            epoch,
            physical_root_digest: system::digest_bytes(payload.as_bytes()),
            head,
            end,
            proofs: self.proofs.clone(),
        })
    }
}
fn verified_active_proofs(state: &RunState, end: usize) -> BTreeSet<ProofKey> {
    state
        .context_progress
        .active_projections
        .iter()
        .filter(|p| p.end <= end)
        .map(|p| (p.start, p.end, p.source_digest.clone()))
        .collect()
}
pub(crate) fn plan_catalog(
    owner: &str,
    mut cp: Checkpoint,
    previous: Option<(Option<super::history_catalog::Head>, Vec<Message>)>,
) -> Result<CatalogPlan, Error> {
    if cp.version != 1 || !cp.state.context_progress.stored_context_sources.is_empty() {
        return Err(invalid("logical write contains storage-only data"));
    }
    let mut prior = None;
    let mut preserved = 0;
    if let Some((head, messages)) = previous
        && cp.state.messages.get(..messages.len()) == Some(messages.as_slice())
    {
        preserved = messages.len();
        prior = head;
    }
    let tail = cp
        .state
        .messages
        .get(preserved..)
        .ok_or_else(|| invalid("history prefix out of bounds"))?;
    let seal_end = if should_seal(&cp.state, tail)? {
        cp.state.messages.len()
    } else {
        preserved
    };
    if seal_end == 0 {
        return catalog_plan_tail(cp, None, 0, BTreeSet::new());
    }
    validate_projections(&cp.state, &BTreeSet::new())?;
    let proofs = verified_active_proofs(&cp.state, seal_end);
    let head = match prior {
        Some(head) => head,
        None => super::history_catalog::Head::empty(super::history_catalog::lineage_id(
            owner,
            cp.revision,
            "checkpoint",
        ))?,
    };
    let start =
        usize::try_from(head.visible_end()).map_err(|_| invalid("catalog prefix out of bounds"))?;
    if start > seal_end {
        return Err(invalid("catalog prefix exceeds verified history"));
    }
    if start != 0 {
        cp.state.messages = cp.state.messages.split_off(start);
    }
    catalog_plan_tail(cp, Some(head), seal_end - start, proofs)
}

fn catalog_plan_tail(
    mut cp: Checkpoint,
    head: Option<super::history_catalog::Head>,
    seal_count: usize,
    proofs: BTreeSet<ProofKey>,
) -> Result<CatalogPlan, Error> {
    if head.is_none() && seal_count != 0 {
        return Err(invalid("catalog append without lineage"));
    }
    let sealed_end = head
        .as_ref()
        .map_or(0, |h| h.visible_end())
        .checked_add(
            u64::try_from(seal_count).map_err(|_| invalid("catalog seal count out of bounds"))?,
        )
        .ok_or_else(|| invalid("catalog seal end overflow"))?;
    let mut chunks = Vec::new();
    if seal_count != 0 {
        if seal_count > cp.state.messages.len() {
            return Err(invalid("catalog seal range exceeds tail"));
        }
        let tail = cp.state.messages.split_off(seal_count);
        let prefix = std::mem::replace(&mut cp.state.messages, tail);
        // Storage partition target, not a model or message size limit. An
        // oversized atomic message stays whole and byte exact.
        const CHUNK_TARGET: usize = 256 * 1024;
        let mut chunk = Vec::new();
        let mut size = 0usize;
        for message in prefix {
            let bytes = serialized_len(&message)?;
            if !chunk.is_empty() && size.saturating_add(bytes) > CHUNK_TARGET {
                chunks.push(std::mem::take(&mut chunk));
                size = 0;
            }
            size = size.saturating_add(bytes);
            chunk.push(message);
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
    }
    if head.is_some() {
        cp.version = 3;
    }
    Ok(CatalogPlan {
        root: Root {
            checkpoint: cp,
            history_head: None,
            history_catalog_head: head,
        },
        chunks,
        proofs,
        sealed_end,
    })
}
fn serialized_len(value: &(impl Serialize + ?Sized)) -> Result<usize, Error> {
    #[derive(Default)]
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("history byte count overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count::default();
    serde_json::to_writer(&mut count, value)
        .map_err(|_| invalid("history serialization failed"))?;
    Ok(count.0)
}
fn should_seal(state: &RunState, tail: &[Message]) -> Result<bool, Error> {
    Ok(!tail.is_empty()
        && state.complete
        && !state.has_pending_work()
        && serialized_len(tail)? >= MIN_SEAL_BYTES)
}
#[cfg(test)]
fn plan_tail(owner: &str, mut cp: Checkpoint, seal: bool) -> Result<Plan, Error> {
    let start = 0usize;
    if !seal {
        return Ok(Plan {
            root: Root {
                checkpoint: cp,
                history_head: None,
                history_catalog_head: None,
            },
            segment: None,
        });
    }
    let sealed = std::mem::take(&mut cp.state.messages);
    let end = start
        .checked_add(sealed.len())
        .ok_or_else(|| invalid("history length overflow"))?;
    let mut certified: Vec<_> = cp
        .state
        .context_progress
        .active_projections
        .iter()
        .filter(|p| p.start >= start && p.end <= end)
        .map(|p| StoredContextSource {
            start: p.start,
            end: p.end,
            source_digest: p.source_digest.clone(),
        })
        .collect();
    certified.sort_by_key(|p| p.start);
    if certified.windows(2).any(|w| {
        w.first()
            .zip(w.get(1))
            .is_some_and(|(a, b)| a.end > b.start)
    }) {
        return Err(invalid("overlapping projection certification"));
    }
    let meta = Meta {
        kind: "history-segment-v1".into(),
        owner: owner_digest(owner),
        start,
        previous: None,
        proofs: certified,
    };
    let record = Checkpoint {
        version: 1,
        revision: 1,
        composition: cp.composition.clone(),
        state: RunState {
            messages: sealed,
            data: serde_json::to_value(meta)
                .map_err(|_| invalid("segment metadata serialization failed"))?,
            ..Default::default()
        },
    };
    let payload =
        serde_json::to_string(&record).map_err(|_| invalid("segment serialization failed"))?;
    let head = Head {
        end,
        digest: system::digest_bytes(payload.as_bytes()),
    };
    let segment = Some((head.key(owner, &cp.composition), record, payload));
    cp.version = 2;
    Ok(Plan {
        root: Root {
            checkpoint: cp,
            history_head: Some(head),
            history_catalog_head: None,
        },
        segment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Checkpointer;

    fn first() -> Checkpoint {
        Checkpoint {
            version: 1,
            revision: 1,
            composition: "segmented-composition".into(),
            state: RunState {
                complete: true,
                messages: vec![
                    Message::User {
                        content: "question".into(),
                    },
                    Message::Assistant {
                        content: "evidence".repeat(12000),
                        tool_calls: vec![],
                    },
                ],
                ..Default::default()
            },
        }
    }
    #[test]
    fn root_preserves_numeric_mailbox_delivery_keys() {
        let mut cp = first();
        cp.state
            .input_progress
            .delivered
            .insert(42, "receipt".into());
        cp.state.input_progress.capture.insert(
            0,
            Message::User {
                content: "original user steer".into(),
            },
        );
        let legacy = serde_json::to_string(&cp).unwrap();
        let restored = Root::parse(&legacy).unwrap().checkpoint;
        assert_eq!(
            restored.state.input_progress.delivered,
            cp.state.input_progress.delivered
        );
        assert_eq!(
            restored.state.input_progress.capture,
            cp.state.input_progress.capture
        );
        let plan = plan("owner", cp.clone(), None).unwrap();
        let encoded = serde_json::to_string(&plan.root).unwrap();
        let physical = Root::parse(&encoded).unwrap();
        assert_eq!(
            physical.checkpoint.state.input_progress.delivered,
            cp.state.input_progress.delivered
        );
        assert_eq!(
            physical.checkpoint.state.input_progress.capture,
            cp.state.input_progress.capture
        );
    }
    async fn exercise(store: &dyn Checkpointer, key: &str) -> Checkpoint {
        let mut cp = first();
        store.save(key, None, cp.clone()).await.unwrap();
        let saved = store.load(key).await.unwrap().unwrap();
        assert_eq!(
            system::content_digest(&saved).unwrap(),
            system::content_digest(&cp).unwrap()
        );
        cp.state.complete = false;
        cp.state.messages.push(Message::User {
            content: "next input".into(),
        });
        cp.revision = 2;
        cp.state.pending_model = Some(crate::model::PendingModel {
            operation_id: "pending".into(),
            request: crate::ModelRequest {
                messages: cp.state.messages.clone(),
                tools: vec![],
                settings: serde_json::json!({"stream":true}),
            },
            context_revisions: vec![],
        });
        store.save(key, Some(1), cp.clone()).await.unwrap();
        assert!(store.save(key, Some(1), cp.clone()).await.is_err());
        assert_eq!(
            system::content_digest(&store.load(key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );
        cp.state.complete = true;
        cp.state.pending_model = None;
        cp.state.messages.push(Message::Assistant {
            content: "second evidence".repeat(9000),
            tool_calls: vec![],
        });
        cp.revision = 3;
        store.save(key, Some(2), cp.clone()).await.unwrap();
        assert_eq!(
            system::content_digest(&store.load(key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );
        cp
    }
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_catalog_reuses_prefix_cas_reopens_and_fails_closed() {
        use crate::durable::SqliteStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let key = "segmented-thread";
        let store = SqliteStore::open(&path).unwrap();
        let cp = exercise(&store, key).await;
        let db = rusqlite::Connection::open(&path).unwrap();
        let payload: String = db
            .query_row(
                "SELECT payload FROM agent_runtime_checkpoints WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .unwrap();
        let root = Root::parse(&payload).unwrap();
        assert_eq!(root.checkpoint.version, 3);
        assert!(root.checkpoint.state.messages.is_empty());
        assert!(payload.len() < 4096);
        let count: u64 = db
            .query_row(
                "SELECT count(*) FROM agent_runtime_history_nodes_v1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(
            system::content_digest(&store.load(key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );
        // A copied runtime snapshot includes all immutable segments.
        let copy = dir.path().join("copied.sqlite");
        let snapshot = crate::durable::transport::inspect_snapshot(&path).unwrap();
        crate::durable::transport::copy_snapshot(&path, &copy, &snapshot).unwrap();
        let copied = SqliteStore::open(&copy).unwrap();
        assert_eq!(
            system::content_digest(&copied.load(key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );
        // Head is scoped to owner and composition, not an arbitrary row id.
        let foreign = Root::parse(&payload).unwrap();
        db.execute(
            "INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES(?1,3,?2)",
            rusqlite::params!["foreign-thread", payload],
        )
        .unwrap();
        assert!(store.load("foreign-thread").await.is_err());
        db.execute(
            "DELETE FROM agent_runtime_checkpoints WHERE key='foreign-thread'",
            [],
        )
        .unwrap();
        let mut changed = foreign;
        changed.checkpoint.composition = "wrong-composition".into();
        let wrong = serde_json::to_string(&changed).unwrap();
        db.execute(
            "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key=?2",
            rusqlite::params![wrong, key],
        )
        .unwrap();
        assert!(store.load(key).await.is_err());
        db.execute(
            "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key=?2",
            rusqlite::params![payload, key],
        )
        .unwrap();
        // An administrator bypassing immutability must still face exact
        // byte verification when the selected chunk is read.
        let head = root.history_catalog_head.as_ref().unwrap();
        let node_id = &head.prefix.as_ref().unwrap().node;
        let (digest,saved):(String,String) = db.query_row(
            "SELECT b.digest,b.payload FROM agent_runtime_history_nodes_v1 n JOIN agent_runtime_history_blobs_v1 b ON b.digest=n.blob_digest WHERE n.node_id=?1",
            [node_id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert!(
            db.execute(
                "UPDATE agent_runtime_history_blobs_v1 SET payload=payload WHERE digest=?1",
                [&digest]
            )
            .is_err()
        );
        db.execute_batch("DROP TRIGGER agent_runtime_history_blob_immutable_v1")
            .unwrap();
        db.execute(
            "UPDATE agent_runtime_history_blobs_v1 SET payload=?1 WHERE digest=?2",
            rusqlite::params![format!("{saved} "), digest],
        )
        .unwrap();
        assert!(store.load(key).await.is_err());
        db.execute(
            "UPDATE agent_runtime_history_blobs_v1 SET payload=?1 WHERE digest=?2",
            rusqlite::params![saved, digest],
        )
        .unwrap();
        db.execute_batch("CREATE TRIGGER agent_runtime_history_blob_immutable_v1\nBEFORE UPDATE ON agent_runtime_history_blobs_v1\nBEGIN SELECT RAISE(ABORT,'immutable history blob'); END;").unwrap();
        // A general public replacement is not treated as append-only; rebuild
        // or fall back to a full checkpoint, retaining the modified history.
        let mut replaced = cp.clone();
        replaced.revision = 4;
        replaced.state.complete = false;
        *replaced.state.messages.first_mut().unwrap() = Message::User {
            content: "replacement".into(),
        };
        store.save(key, Some(3), replaced.clone()).await.unwrap();
        assert_eq!(
            system::content_digest(&store.load(key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&replaced).unwrap()
        );
        let refs: u64 = db
            .query_row(
                "SELECT count(*) FROM agent_runtime_history_roots_v1 WHERE checkpoint_key=?1",
                [key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            refs, 0,
            "arbitrary replacement removed old relational authority atomically"
        );
        // The old chunks remain immutable evidence, not an active root.
    }
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_v2_fixture_migrates_verified_history_to_v3_without_changing_legacy_bytes() {
        use crate::durable::SqliteStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let key = "legacy-v2";
        let store = SqliteStore::open(&path).unwrap();
        let cp = first();
        let fixture = plan(key, cp.clone(), None).unwrap();
        let payload = serde_json::to_string(&fixture.root).unwrap();
        let (segment_key, _, segment_payload) = fixture.segment.unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute(
            "INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES(?1,1,?2)",
            rusqlite::params![key, payload],
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES(?1,1,?2)",
            rusqlite::params![segment_key, segment_payload],
        )
        .unwrap();
        assert_eq!(
            system::content_digest(&store.load(key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );
        let mut next = cp;
        next.revision = 2;
        next.composition = "new-release".into();
        next.state.complete = false;
        next.state.messages.push(Message::User {
            content: "after migration".into(),
        });
        store.save(key, Some(1), next.clone()).await.unwrap();
        let raw: String = db
            .query_row(
                "SELECT payload FROM agent_runtime_checkpoints WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(Root::parse(&raw).unwrap().checkpoint.version, 3);
        let old: String = db
            .query_row(
                "SELECT payload FROM agent_runtime_checkpoints WHERE key=?1",
                [segment_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, segment_payload);
        drop(store);
        let reopened = SqliteStore::open(&path).unwrap();
        assert_eq!(
            system::content_digest(&reopened.load(key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&next).unwrap()
        );
    }
    #[cfg(feature = "network-storage")]
    async fn network_roundtrip(url: &str) {
        use crate::network_storage::NetworkRuntimeCore;
        let key = format!("history-segment-test-{}", uuid::Uuid::new_v4());
        let store = NetworkRuntimeCore::connect(url).await.unwrap();
        let cp = exercise(&store, &key).await;
        drop(store);
        let store = NetworkRuntimeCore::connect(url).await.unwrap();
        assert_eq!(
            system::content_digest(&store.load(&key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );
    }
    #[cfg(feature = "network-storage")]
    #[tokio::test]
    #[ignore = "requires dedicated PostgreSQL test database"]
    async fn postgres_segmented_checkpoint_roundtrip() {
        network_roundtrip(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }
    #[cfg(feature = "network-storage")]
    #[tokio::test]
    #[ignore = "requires dedicated MySQL test database"]
    async fn mysql_segmented_checkpoint_roundtrip() {
        network_roundtrip(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }
}
