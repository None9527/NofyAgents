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
#[derive(Debug)]
pub struct NativeHistorySeal {
    owner: String,
    composition: String,
    revision: u64,
    epoch: crate::state::CheckpointEpoch,
    head: Head,
    proofs: BTreeSet<ProofKey>,
    chain: Vec<Head>,
}
impl NativeHistorySeal {
    pub(crate) fn end(&self) -> usize {
        self.head.end
    }
    pub(crate) fn segment_keys(&self) -> impl Iterator<Item = String> + '_ {
        self.chain
            .iter()
            .map(|head| head.key(&self.owner, &self.composition))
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
            || self.chain.last() != Some(&self.head)
        {
            return Err(invalid("native history seal authority changed"));
        }
        Ok(())
    }
    pub(crate) fn validate_root(&self, root: &Root, revision: u64) -> Result<(), Error> {
        if revision != self.revision
            || root.checkpoint.revision != revision
            || root.checkpoint.composition != self.composition
            || root.history_head.as_ref() != Some(&self.head)
        {
            return Err(invalid("native history seal head changed"));
        }
        Ok(())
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
        plan: Box<Plan>,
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
        let should_seal = should_seal(&tail.state, &tail.state.messages)?;
        let plan = plan_tail(
            &seal.owner,
            tail,
            Some(seal.head.clone()),
            seal.proofs.clone(),
            seal.chain.clone(),
            should_seal,
        )?;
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
    messages: Vec<Message>,
    proofs: BTreeSet<ProofKey>,
    chain: Vec<Head>,
}
pub(crate) struct Chain {
    head: Head,
    next: Option<Head>,
    chunks: Vec<Vec<Message>>,
    proofs: BTreeSet<ProofKey>,
    chain: Vec<Head>,
}
impl Chain {
    pub(crate) fn new(head: Head) -> Self {
        Self {
            next: Some(head.clone()),
            head,
            chunks: Vec::new(),
            proofs: BTreeSet::new(),
            chain: Vec::new(),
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
        self.chain.push(head);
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
            chain: self.chain.into_iter().rev().collect(),
        })
    }
}
pub(crate) struct Plan {
    pub(crate) root: Root,
    pub(crate) segment: Option<(String, Checkpoint, String)>,
    proofs: BTreeSet<ProofKey>,
    chain: Vec<Head>,
}
impl Plan {
    pub(crate) fn seal(
        &self,
        owner: &str,
        epoch: crate::state::CheckpointEpoch,
    ) -> Option<NativeHistorySeal> {
        let head = self.root.history_head.clone()?;
        Some(NativeHistorySeal {
            owner: owner.into(),
            composition: self.root.checkpoint.composition.clone(),
            revision: self.root.checkpoint.revision,
            epoch,
            head,
            proofs: self.proofs.clone(),
            chain: self.chain.clone(),
        })
    }
}
/// Keep existing verified prefix only if the caller's exact logical history
/// matches. Public arbitrary Checkpointer writes are never assumed append-only.
/// Only closed terminal turns may extend the sealed chain.
pub(crate) fn plan(
    owner: &str,
    mut cp: Checkpoint,
    previous: Option<(Head, VerifiedPrefix)>,
) -> Result<Plan, Error> {
    if cp.version != 1 || !cp.state.context_progress.stored_context_sources.is_empty() {
        return Err(invalid("logical write contains storage-only data"));
    }
    let verified = previous.and_then(|(head, prefix)| {
        (prefix.head == head
            && prefix.messages.len() == head.end
            && cp.state.messages.get(..head.end) == Some(prefix.messages.as_slice()))
        .then_some((head, prefix.proofs, prefix.chain))
    });
    let (prior, proofs, chain) = match verified {
        Some((head, proofs, chain)) => (Some(head), proofs, chain),
        None => (None, BTreeSet::new(), Vec::new()),
    };
    let start = prior.as_ref().map_or(0, |h| h.end);
    let tail = cp
        .state
        .messages
        .get(start..)
        .ok_or_else(|| invalid("history prefix out of bounds"))?;
    let seal = should_seal(&cp.state, tail)?;
    if prior.is_some() || seal {
        validate_projections(&cp.state, &proofs)?;
    }
    if start != 0 {
        cp.state.messages = cp.state.messages.split_off(start);
    }
    plan_tail(owner, cp, prior, proofs, chain, seal)
}
fn should_seal(state: &RunState, tail: &[Message]) -> Result<bool, Error> {
    Ok(!tail.is_empty()
        && state.complete
        && !state.has_pending_work()
        && serde_json::to_vec(tail)
            .map_err(|_| invalid("history serialization failed"))?
            .len()
            >= MIN_SEAL_BYTES)
}
fn plan_tail(
    owner: &str,
    mut cp: Checkpoint,
    prior: Option<Head>,
    mut proofs: BTreeSet<ProofKey>,
    mut chain: Vec<Head>,
    seal: bool,
) -> Result<Plan, Error> {
    let start = prior.as_ref().map_or(0, |h| h.end);
    if prior.is_none() && !seal {
        return Ok(Plan {
            root: Root {
                checkpoint: cp,
                history_head: None,
                history_catalog_head: None,
            },
            segment: None,
            proofs,
            chain,
        });
    }
    let mut segment = None;
    let head = if seal {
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
        proofs.extend(certified.iter().map(source_key));
        let meta = Meta {
            kind: "history-segment-v1".into(),
            owner: owner_digest(owner),
            start,
            previous: prior,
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
        segment = Some((head.key(owner, &cp.composition), record, payload));
        chain.push(head.clone());
        head
    } else {
        prior.ok_or_else(|| invalid("missing reusable prefix"))?
    };
    cp.version = 2;
    Ok(Plan {
        root: Root {
            checkpoint: cp,
            history_head: Some(head),
            history_catalog_head: None,
        },
        segment,
        proofs,
        chain,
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
    async fn sqlite_segments_reuse_prefix_cas_reopen_and_fail_closed() {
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
        assert_eq!(root.checkpoint.version, 2);
        assert!(root.checkpoint.state.messages.is_empty());
        assert!(payload.len() < 4096);
        let count:u64=db.query_row("SELECT count(*) FROM agent_runtime_checkpoints WHERE key LIKE 'history-segment-v1:%'",[],|r|r.get(0)).unwrap();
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
        // Exact bytes, including metadata, are the physical record identity.
        let sk = root
            .history_head
            .as_ref()
            .unwrap()
            .key(key, &cp.composition);
        let saved: String = db
            .query_row(
                "SELECT payload FROM agent_runtime_checkpoints WHERE key=?1",
                [&sk],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key=?2",
            rusqlite::params![format!("{saved} "), sk],
        )
        .unwrap();
        assert!(store.load(key).await.is_err());
        db.execute(
            "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key=?2",
            rusqlite::params![saved, sk],
        )
        .unwrap();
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
        // Restore original sealed root for corruption fixture only.
        db.execute(
            "UPDATE agent_runtime_checkpoints SET revision=3,payload=?1 WHERE key=?2",
            rusqlite::params![payload, key],
        )
        .unwrap();
        db.execute(
            "DELETE FROM agent_runtime_checkpoints WHERE key=?1",
            [root.history_head.unwrap().key(key, &cp.composition)],
        )
        .unwrap();
        assert!(store.load(key).await.is_err());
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
