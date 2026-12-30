use super::*;
use crate::tasks::journal::{
    NativeJournal, codec, decode, decode_immutable, page_bounds, required,
};

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    count: u64,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    cursor: u64,
    sender: String,
    id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetHead {
    target: String,
    count: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetPointer {
    target: String,
    ordinal: u64,
    cursor: u64,
    sender: String,
}

pub(super) struct NativeBoard {
    journal: NativeJournal,
    header: Header,
    // Non-consuming watermark for negative scans only; never persists a delivery ACK.
    empty_scans: std::collections::BTreeMap<String, (u64, u64)>,
}
impl NativeBoard {
    pub async fn open(
        store: Arc<dyn Checkpointer>,
        key: String,
        composition: String,
    ) -> Result<Self, Error> {
        let (journal, header, legacy) =
            NativeJournal::open::<Header, Messages>(store, key, composition, "messages-v2").await?;
        let mut board = Self {
            journal,
            header,
            empty_scans: Default::default(),
        };
        if let Some(legacy) = legacy {
            let mut writes = Vec::new();
            let mut ids = std::collections::BTreeSet::new();
            let mut count = 0u64;
            let mut targets = std::collections::BTreeMap::<String, u64>::new();
            for entry in legacy.entries {
                count = count
                    .checked_add(1)
                    .ok_or_else(|| codec("message cursor exhausted"))?;
                if entry.cursor != count
                    || !ids.insert((entry.sender.clone(), entry.message_id.clone()))
                {
                    return Err(codec("legacy message identity changed"));
                }
                writes.extend(board.insert_writes(&entry)?);
                let ordinal = targets.entry(entry.to.clone()).or_default();
                *ordinal = ordinal
                    .checked_add(1)
                    .ok_or_else(|| codec("target cursor exhausted"))?;
                writes.push(board.target_pointer_write(&entry, *ordinal)?);
            }
            for (target, count) in targets {
                writes.push(board.journal.write(
                    board.target_head_key(&target),
                    None,
                    &TargetHead {
                        target: target.clone(),
                        count,
                    },
                )?);
            }
            let header = Header { count };
            board
                .journal
                .commit(&header, writes, &Notify::new())
                .await?;
            board.header = header;
        }
        Ok(board)
    }
    fn entry_key(&self, cursor: u64) -> String {
        self.journal.key("message", &cursor.to_string())
    }
    fn id_key(&self, sender: &str, id: &str) -> String {
        let identity = crate::identity::key_hash("message-identity-v2", &[sender, id]);
        self.journal.key("message-id", &identity)
    }
    fn insert_writes(&self, entry: &Entry) -> Result<Vec<crate::state::CheckpointWrite>, Error> {
        Ok(vec![
            self.journal
                .write(self.entry_key(entry.cursor), None, entry)?,
            self.journal.write(
                self.id_key(&entry.sender, &entry.message_id),
                None,
                &Lookup {
                    cursor: entry.cursor,
                    sender: entry.sender.clone(),
                    id: entry.message_id.clone(),
                },
            )?,
        ])
    }
    fn target_head_key(&self, target: &str) -> String {
        self.journal.key("target-head", target)
    }
    fn target_pointer_key(&self, target: &str, ordinal: u64) -> String {
        let index = crate::identity::key_hash("message-target-v2", &[target, &ordinal.to_string()]);
        self.journal.key("target-pointer", &index)
    }
    fn target_pointer_write(
        &self,
        entry: &Entry,
        ordinal: u64,
    ) -> Result<crate::state::CheckpointWrite, Error> {
        self.journal.write(
            self.target_pointer_key(&entry.to, ordinal),
            None,
            &TargetPointer {
                target: entry.to.clone(),
                ordinal,
                cursor: entry.cursor,
                sender: entry.sender.clone(),
            },
        )
    }
    async fn target_head(&self, target: &str) -> Result<(u64, Option<u64>), Error> {
        let Some(cp) = self.journal.load(&self.target_head_key(target)).await? else {
            return Ok((0, None));
        };
        let rev = cp.revision;
        let head: TargetHead = decode(cp)?;
        if head.target != target || head.count == 0 || head.count > self.header.count {
            return Err(codec("message target head changed"));
        }
        Ok((head.count, Some(rev)))
    }
    fn decode_pointer(
        &self,
        target: &str,
        ordinal: u64,
        cp: Option<crate::Checkpoint>,
    ) -> Result<TargetPointer, Error> {
        let p: TargetPointer = decode_immutable(required(cp)?)?;
        if p.target != target
            || p.ordinal != ordinal
            || p.cursor == 0
            || p.cursor > self.header.count
        {
            return Err(codec("message target pointer changed"));
        }
        Ok(p)
    }
    async fn pointer(&self, target: &str, ordinal: u64) -> Result<TargetPointer, Error> {
        self.decode_pointer(
            target,
            ordinal,
            self.journal
                .load(&self.target_pointer_key(target, ordinal))
                .await?,
        )
    }
    async fn target_scan(
        &self,
        target: &str,
        recipient: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<TargetPointer>, Error> {
        let (count, _) = self.target_head(target).await?;
        if count == 0 {
            return Ok(Vec::new());
        }
        // Find the first target-local pointer strictly after the global consumer
        // cursor. No scan of unrelated target or prior deliveries.
        let mut low = 0u64;
        let mut high = count;
        while low < high {
            let mid = low + (high - low) / 2;
            if self.pointer(target, mid + 1).await?.cursor <= after {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        let mut result = Vec::new();
        let mut previous = after;
        while low < count {
            let ordinals = page_bounds(low, count, limit)?.collect::<Vec<_>>();
            let keys = ordinals
                .iter()
                .map(|ord| self.target_pointer_key(target, *ord))
                .collect::<Vec<_>>();
            let rows = self.journal.load_batch(&keys).await?;
            for (ordinal, cp) in ordinals.into_iter().zip(rows) {
                let p = self.decode_pointer(target, ordinal, cp)?;
                if p.cursor <= previous {
                    return Err(codec("message target order changed"));
                }
                previous = p.cursor;
                low = p.ordinal;
                if p.sender != recipient {
                    result.push(p);
                    if result.len() == limit {
                        return Ok(result);
                    }
                }
            }
        }
        Ok(result)
    }
    async fn entry(&self, cursor: u64) -> Result<Entry, Error> {
        let entry: Entry =
            decode_immutable(required(self.journal.load(&self.entry_key(cursor)).await?)?)?;
        if entry.cursor != cursor {
            return Err(codec("message cursor identity changed"));
        }
        Ok(entry)
    }
    pub async fn send(
        &mut self,
        context: &RunContext,
        id: &str,
        to: &str,
        body: Value,
        notify: &Notify,
    ) -> Result<Value, Error> {
        self.journal.check()?;
        if let Some(cp) = self.journal.load(&self.id_key(&context.run_id, id)).await? {
            let lookup: Lookup = decode_immutable(cp)?;
            if lookup.sender != context.run_id
                || lookup.id != id
                || lookup.cursor == 0
                || lookup.cursor > self.header.count
            {
                return Err(codec("message lookup identity changed"));
            }
            let entry = self.entry(lookup.cursor).await?;
            if entry.sender != context.run_id || entry.message_id != id {
                return Err(codec("message lookup content changed"));
            }
            if entry.to != to || entry.body != body {
                return Err(Error::Tool(
                    "message_id already names different content".into(),
                ));
            }
            return Ok(json!(entry));
        }
        let cursor = self
            .header
            .count
            .checked_add(1)
            .ok_or_else(|| codec("message cursor exhausted"))?;
        let entry = Entry {
            cursor,
            message_id: id.into(),
            sender: context.run_id.clone(),
            to: to.into(),
            body,
        };
        let mut writes = self.insert_writes(&entry)?;
        let (count, revision) = self.target_head(to).await?;
        let count = count
            .checked_add(1)
            .ok_or_else(|| codec("message target cursor exhausted"))?;
        writes.push(self.target_pointer_write(&entry, count)?);
        writes.push(self.journal.write(
            self.target_head_key(to),
            revision,
            &TargetHead {
                target: to.into(),
                count,
            },
        )?);
        let header = Header { count: cursor };
        self.journal.commit(&header, writes, notify).await?;
        self.header = header;
        Ok(json!(entry))
    }
    async fn page(&self, after: u64, limit: usize) -> Result<Vec<Entry>, Error> {
        let cursors = page_bounds(after, self.header.count, limit)?.collect::<Vec<_>>();
        if cursors.is_empty() {
            self.journal.check()?;
            return Ok(Vec::new());
        }
        let keys = cursors
            .iter()
            .map(|cursor| self.entry_key(*cursor))
            .collect::<Vec<_>>();
        self.journal
            .load_batch(&keys)
            .await?
            .into_iter()
            .zip(cursors)
            .map(|(cp, cursor)| {
                let entry: Entry = decode_immutable(required(cp)?)?;
                if entry.cursor != cursor {
                    return Err(codec("message cursor identity changed"));
                }
                Ok(entry)
            })
            .collect()
    }
    pub async fn incoming(
        &mut self,
        context: &RunContext,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, Value)>, Error> {
        let effective = self
            .empty_scans
            .get(&context.run_id)
            .filter(|(base, _)| *base == after)
            .map_or(after, |(_, scan)| *scan);
        let mut pointers = self
            .target_scan(&context.run_id, &context.run_id, effective, limit)
            .await?;
        if context.run_id != "*" {
            pointers.extend(
                self.target_scan("*", &context.run_id, effective, limit)
                    .await?,
            );
        }
        pointers.sort_unstable_by_key(|p| p.cursor);
        pointers.truncate(limit);
        if pointers.is_empty() {
            self.journal.check()?;
            // Bound only the optional read cache, never message admission/history.
            if self.empty_scans.len() >= 256 {
                self.empty_scans.clear();
            }
            self.empty_scans.insert(
                context.run_id.clone(),
                (after, self.header.count.max(effective)),
            );
            return Ok(Vec::new());
        }
        let keys = pointers
            .iter()
            .map(|p| self.entry_key(p.cursor))
            .collect::<Vec<_>>();
        let rows = self.journal.load_batch(&keys).await?;
        pointers
            .into_iter()
            .zip(rows)
            .map(|(p, cp)| {
                let entry: Entry = decode_immutable(required(cp)?)?;
                if entry.cursor != p.cursor || entry.to != p.target || entry.sender != p.sender {
                    return Err(codec("message target content changed"));
                }
                Ok((entry.cursor, json!(entry)))
            })
            .collect()
    }
    pub fn count(&self) -> u64 {
        self.header.count
    }
    pub async fn visible(
        &self,
        context: &RunContext,
        after: u64,
        limit: Option<usize>,
    ) -> Result<(Vec<Value>, u64), Error> {
        let mut result = Vec::new();
        let mut cursor = after.min(self.header.count);
        let page_limit = limit.unwrap_or(256);
        // For manual pagination next_cursor covers the scanned ordinal page
        // (including invisible entries), never unread visible messages.
        loop {
            let page = self.page(cursor, page_limit).await?;
            if page.is_empty() {
                break;
            }
            for entry in page {
                cursor = entry.cursor;
                if entry.to == "*" || entry.to == context.run_id || entry.sender == context.run_id {
                    result.push(json!(entry));
                }
            }
            if limit.is_some() || cursor == self.header.count {
                break;
            }
        }
        self.journal.check()?;
        Ok((result, cursor))
    }
}
