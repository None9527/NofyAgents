//! Native history v3: exact content bytes, immutable ordered manifest metadata,
//! and root-scoped range plans. These are not public execution capabilities.
use super::StoredContextSource;
use crate::{Error, Message, identity, system};
use serde::{Deserialize, Serialize};

fn invalid(reason: &str) -> Error {
    Error::Checkpoint(format!("invalid history catalog: {reason}"))
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn index(value: u64) -> Result<usize, Error> {
    if value > i64::MAX as u64 {
        return Err(invalid("logical index exceeds storage range"));
    }
    usize::try_from(value).map_err(|_| invalid("logical index exceeds native range"))
}

/// A lineage is only an index namespace. The native root and lease authorize
/// access to a particular head; possessing a lineage identifier grants nothing.
pub(crate) fn lineage_id(owner: &str, revision: u64, origin: &str) -> String {
    identity::key_hash_hex(
        "history-lineage-v3",
        &[owner, &revision.to_string(), origin],
    )
}

const CHUNK_KIND: &str = "history-chunk-v1";
const NODE_KIND: &str = "history-manifest-node-v1";

#[derive(Serialize)]
struct ChunkRef<'a> {
    kind: &'static str,
    messages: &'a [Message],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChunkWire {
    kind: String,
    messages: Vec<Message>,
}

/// Typed physical record. Indexed count and length are checked against bytes,
/// not accepted as independent claims by the database caller.
pub(crate) struct Blob {
    pub(crate) id: String,
    pub(crate) bytes: String,
    pub(crate) count: u64,
}
impl Blob {
    pub(crate) fn encode(messages: &[Message]) -> Result<Self, Error> {
        if messages.is_empty() {
            return Err(invalid("empty chunk"));
        }
        let count = u64::try_from(messages.len()).map_err(|_| invalid("chunk count overflow"))?;
        index(count)?;
        let bytes = serde_json::to_string(&ChunkRef {
            kind: CHUNK_KIND,
            messages,
        })
        .map_err(|_| invalid("chunk encoding failed"))?;
        Ok(Self {
            id: system::digest_bytes(bytes.as_bytes()),
            bytes,
            count,
        })
    }
    pub(crate) fn decode(&self) -> Result<Vec<Message>, Error> {
        if !valid_id(&self.id) || system::digest_bytes(self.bytes.as_bytes()) != self.id {
            return Err(invalid("chunk bytes changed"));
        }
        let wire: ChunkWire =
            serde_json::from_str(&self.bytes).map_err(|_| invalid("chunk decoding failed"))?;
        if wire.kind != CHUNK_KIND
            || wire.messages.is_empty()
            || wire.messages.len() != index(self.count)?
        {
            return Err(invalid("chunk kind or count changed"));
        }
        Ok(wire.messages)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Link {
    pub(crate) node: String,
    pub(crate) visible_end: u64,
}
impl Link {
    fn validate(&self) -> Result<(), Error> {
        if !valid_id(&self.node) || self.visible_end == 0 {
            return Err(invalid("invalid predecessor link"));
        }
        index(self.visible_end)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Head {
    pub(crate) lineage: String,
    pub(crate) prefix: Option<Link>,
}
impl Head {
    pub(crate) fn empty(lineage: String) -> Result<Self, Error> {
        let head = Self {
            lineage,
            prefix: None,
        };
        head.validate()?;
        Ok(head)
    }
    pub(crate) fn visible_end(&self) -> u64 {
        self.prefix.as_ref().map_or(0, |p| p.visible_end)
    }
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !valid_id(&self.lineage) {
            return Err(invalid("invalid lineage identity"));
        }
        if let Some(link) = &self.prefix {
            link.validate()?;
        }
        Ok(())
    }
    pub(crate) fn verify_node(&self, previous: Option<&Node>) -> Result<(), Error> {
        self.validate()?;
        match (&self.prefix, previous) {
            (None, None) => Ok(()),
            (Some(link), Some(node))
                if link.node == node.id
                    && link.visible_end <= node.end()
                    && (self.lineage != node.lineage() || link.visible_end == node.end()) =>
            {
                Ok(())
            }
            _ => Err(invalid("root does not authorize the supplied head")),
        }
    }
    /// The caller must first authorize the original fork/root in the existing
    /// branch transaction. This checks interval shape, not user permissions.
    #[cfg(test)]
    pub(crate) fn fork(
        &self,
        source: Option<&Node>,
        lineage: String,
        through: u64,
    ) -> Result<Self, Error> {
        self.verify_node(source)?;
        if through > self.visible_end()
            || lineage == self.lineage
            || source.is_some_and(|n| n.lineage() == lineage)
        {
            return Err(invalid("invalid fork range or lineage"));
        }
        let prefix = if through == 0 {
            None
        } else {
            Some(Link {
                node: source
                    .ok_or_else(|| invalid("fork source missing"))?
                    .id
                    .clone(),
                visible_end: through,
            })
        };
        let head = Head { lineage, prefix };
        head.validate()?;
        Ok(head)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeWire {
    kind: String,
    lineage: String,
    start: u64,
    end: u64,
    previous: Option<Link>,
    blob: String,
    proofs: Vec<StoredContextSource>,
}
impl NodeWire {
    fn validate(&self) -> Result<(), Error> {
        if self.kind != NODE_KIND
            || !valid_id(&self.lineage)
            || !valid_id(&self.blob)
            || self.start >= self.end
        {
            return Err(invalid("invalid node interval or identity"));
        }
        index(self.start)?;
        index(self.end)?;
        match &self.previous {
            None if self.start == 0 => {}
            Some(link) if link.visible_end == self.start => link.validate()?,
            _ => return Err(invalid("noncontiguous predecessor bound")),
        }
        let mut last = index(self.start)?;
        for proof in &self.proofs {
            if proof.start < last
                || proof.end <= proof.start
                || proof.end > index(self.end)?
                || !valid_id(&proof.source_digest)
            {
                return Err(invalid("invalid source-range certificate"));
            }
            last = proof.end;
        }
        Ok(())
    }
}

/// Node is constructed from verified serialized metadata. SQL index values
/// must match these getters exactly before a record is admitted or read.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub(crate) id: String,
    pub(crate) bytes: String,
    wire: NodeWire,
}
impl Node {
    fn encode(wire: NodeWire) -> Result<Self, Error> {
        wire.validate()?;
        let bytes = serde_json::to_string(&wire).map_err(|_| invalid("node encoding failed"))?;
        Ok(Self {
            id: system::digest_bytes(bytes.as_bytes()),
            bytes,
            wire,
        })
    }
    pub(crate) fn decode(id: String, bytes: String) -> Result<Self, Error> {
        if !valid_id(&id) || system::digest_bytes(bytes.as_bytes()) != id {
            return Err(invalid("node bytes changed"));
        }
        let wire: NodeWire =
            serde_json::from_str(&bytes).map_err(|_| invalid("node decoding failed"))?;
        wire.validate()?;
        Ok(Self { id, bytes, wire })
    }
    pub(crate) fn lineage(&self) -> &str {
        &self.wire.lineage
    }
    pub(crate) fn start(&self) -> u64 {
        self.wire.start
    }
    pub(crate) fn end(&self) -> u64 {
        self.wire.end
    }
    pub(crate) fn previous(&self) -> Option<&Link> {
        self.wire.previous.as_ref()
    }
    pub(crate) fn blob(&self) -> &str {
        &self.wire.blob
    }
    pub(crate) fn verify_predecessor(&self, previous: Option<&Node>) -> Result<(), Error> {
        match (self.previous(), previous) {
            (None, None) if self.start() == 0 => Ok(()),
            (Some(link), Some(node))
                if link.node == node.id
                    && link.visible_end == self.start()
                    && link.visible_end <= node.end()
                    && (self.lineage() != node.lineage() || link.visible_end == node.end()) =>
            {
                Ok(())
            }
            _ => Err(invalid("predecessor identity or range changed")),
        }
    }
    pub(crate) fn verify_blob(&self, blob: &Blob) -> Result<Vec<Message>, Error> {
        if blob.id != self.blob() || blob.count != self.end() - self.start() {
            return Err(invalid("node chunk identity or interval changed"));
        }
        let messages = blob.decode()?;
        let start = index(self.start())?;
        for proof in &self.wire.proofs {
            let source = messages
                .get(proof.start - start..proof.end - start)
                .ok_or_else(|| invalid("certificate source outside chunk"))?;
            if system::content_digest(&source)? != proof.source_digest {
                return Err(invalid("source-range certificate disagrees with chunk"));
            }
        }
        Ok(messages)
    }
}

/// Append from an already authorized exact root; this function cannot grant a
/// root or forge an execution receipt. The caller persists in the same CAS.
pub(crate) fn append(
    head: &Head,
    predecessor: Option<&Node>,
    messages: &[Message],
    proofs: Vec<StoredContextSource>,
) -> Result<(Blob, Node, Head), Error> {
    head.verify_node(predecessor)?;
    let blob = Blob::encode(messages)?;
    let start = head.visible_end();
    let end = start
        .checked_add(blob.count)
        .ok_or_else(|| invalid("history range overflow"))?;
    let node = Node::encode(NodeWire {
        kind: NODE_KIND.into(),
        lineage: head.lineage.clone(),
        start,
        end,
        previous: head.prefix.clone(),
        blob: blob.id.clone(),
        proofs,
    })?;
    node.verify_predecessor(predecessor)?;
    for proof in &node.wire.proofs {
        let base = index(start)?;
        let source = messages
            .get(proof.start - base..proof.end - base)
            .ok_or_else(|| invalid("certificate source outside append"))?;
        if system::content_digest(&source)? != proof.source_digest {
            return Err(invalid("source-range certificate was not verified"));
        }
    }
    let next = Head {
        lineage: head.lineage.clone(),
        prefix: Some(Link {
            node: node.id.clone(),
            visible_end: end,
        }),
    };
    Ok((blob, node, next))
}

/// The catalog reader resolves one lineage at a time using the current
/// completely verified node and the first node of that linear index.
pub(crate) struct RangeWalk {
    expected: u64,
    spans: Vec<Vec<Message>>,
    stats: ReadStats,
    start: u64,
    end: u64,
    next: Option<Link>,
    prior_lineage: Option<String>,
}
#[derive(Default, Debug)]
pub(crate) struct ReadStats {
    pub(crate) metadata_queries: u64,
    pub(crate) nodes: u64,
    pub(crate) chunks: u64,
    pub(crate) payload_bytes: u64,
}

#[derive(Debug)]
pub(crate) struct SlicePlan {
    pub(crate) lineage: String,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) head_end: u64,
}
impl RangeWalk {
    pub(crate) fn new(
        head: &Head,
        node: Option<&Node>,
        start: u64,
        end: u64,
    ) -> Result<Self, Error> {
        head.verify_node(node)?;
        if start > end || end > head.visible_end() {
            return Err(invalid("range exceeds authorized head"));
        }
        Ok(Self {
            expected: end - start,
            spans: Vec::new(),
            stats: ReadStats {
                metadata_queries: u64::from(node.is_some()),
                ..Default::default()
            },
            start,
            end,
            next: if start < end {
                head.prefix.clone()
            } else {
                None
            },
            prior_lineage: None,
        })
    }
    pub(crate) fn next(&self) -> Option<&Link> {
        self.next.as_ref()
    }
    pub(crate) fn descend(
        &mut self,
        node: &Node,
        first: &Node,
    ) -> Result<Option<SlicePlan>, Error> {
        self.stats.metadata_queries += 2;
        let link = self
            .next
            .take()
            .ok_or_else(|| invalid("range walk already completed"))?;
        if node.id != link.node
            || link.visible_end > node.end()
            || self.end > link.visible_end
            || first.lineage() != node.lineage()
            || first.start() > node.start()
            || first.end() > node.end()
            || self.prior_lineage.as_deref() == Some(node.lineage())
        {
            return Err(invalid("lineage index does not match authorized head"));
        }
        // The first node of a lineage cannot point back into itself.
        let plan = if self.end > first.start() {
            Some(SlicePlan {
                lineage: node.lineage().into(),
                start: self.start.max(first.start()),
                end: self.end,
                head_end: node.end(),
            })
        } else {
            None
        };
        self.end = self.end.min(first.start());
        if self.start < self.end {
            let parent = first
                .previous()
                .ok_or_else(|| invalid("range predecessor missing"))?;
            if parent.visible_end != first.start() {
                return Err(invalid("range fork bound changed"));
            }
            self.prior_lineage = Some(node.lineage().into());
            self.next = Some(parent.clone());
        }
        Ok(plan)
    }
    pub(crate) fn begin_span(&mut self, nodes: usize) {
        self.stats.metadata_queries += 2;
        self.stats.nodes += nodes as u64;
        self.spans.push(Vec::new());
    }
    pub(crate) fn read_blob(
        &mut self,
        plan: &SlicePlan,
        node: &Node,
        blob: &Blob,
    ) -> Result<(), Error> {
        let span = self
            .spans
            .last_mut()
            .ok_or_else(|| invalid("range span missing"))?;
        self.stats.chunks += 1;
        self.stats.payload_bytes +=
            u64::try_from(blob.bytes.len()).map_err(|_| invalid("read byte count overflow"))?;
        span.extend(plan.select(node, blob)?);
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<(Vec<Message>, ReadStats), Error> {
        let messages: Vec<_> = self.spans.into_iter().rev().flatten().collect();
        if self.next.is_some() || u64::try_from(messages.len()).ok() != Some(self.expected) {
            return Err(invalid("range coverage differs"));
        }
        Ok((messages, self.stats))
    }
}
impl SlicePlan {
    /// Indexed rows are positively referenced and admitted as one linear
    /// lineage by the native catalog. Verify exact intersecting coverage and
    /// adjacent node identities, in addition to each row's verified bytes.
    pub(crate) fn verify_nodes(&self, nodes: &[Node]) -> Result<(), Error> {
        let Some(first) = nodes.first() else {
            return Err(invalid("requested range missing"));
        };
        if self.start >= self.end || first.start() > self.start || first.end() <= self.start {
            return Err(invalid("range start missing"));
        }
        let mut previous = None;
        for node in nodes {
            if node.lineage() != self.lineage
                || node.end() > self.head_end
                || node.start() >= self.end
                || node.end() <= self.start
            {
                return Err(invalid("range index returned an unauthorized node"));
            }
            if let Some(p) = previous {
                node.verify_predecessor(Some(p))?;
            }
            previous = Some(node);
        }
        if previous.is_none_or(|last| last.end() < self.end) {
            return Err(invalid("range end missing"));
        }
        Ok(())
    }
    pub(crate) fn select(&self, node: &Node, blob: &Blob) -> Result<Vec<Message>, Error> {
        if node.lineage() != self.lineage
            || node.end() > self.head_end
            || node.start() >= self.end
            || node.end() <= self.start
        {
            return Err(invalid("range selection outside authorized node"));
        }
        let messages = node.verify_blob(blob)?;
        let lo = index(self.start.max(node.start()) - node.start())?;
        let hi = index(self.end.min(node.end()) - node.start())?;
        Ok(messages
            .get(lo..hi)
            .ok_or_else(|| invalid("requested slice outside chunk"))?
            .to_vec())
    }
}
