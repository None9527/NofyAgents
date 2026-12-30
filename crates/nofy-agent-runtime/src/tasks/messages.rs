use super::{journal::Journal, valid_id};
mod native;
#[cfg(test)]
mod tests;
use crate::{Checkpointer, Error, RunContext};
use native::NativeBoard;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};

#[derive(Clone, Default, Serialize, Deserialize)]
struct Messages {
    entries: Vec<Entry>,
    // A failed/uncertain save poisons this live board until it is reopened.
    // Neither readers nor automatic delivery may observe speculative entries.
    #[serde(skip)]
    failure: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    cursor: u64,
    message_id: String,
    sender: String,
    to: String,
    body: Value,
}
enum Storage {
    Legacy(Journal<Messages>),
    Native(NativeBoard),
}
pub(crate) struct Board {
    root: String,
    journal: Mutex<Storage>,
    notify: Notify,
}
impl Board {
    pub async fn open(
        context: &RunContext,
        store: Option<Arc<dyn Checkpointer>>,
        composition: &str,
    ) -> Result<Self, Error> {
        let root = context
            .capabilities
            .get::<crate::events::RunLineage>()
            .map_or_else(|| context.run_id.clone(), |r| r.root_run_id.clone());
        let key = crate::identity::key_hash("agent-messages/v1", &[&root]);
        let journal = match store {
            Some(store) if store.supports_atomic_batch() => {
                Storage::Native(NativeBoard::open(store, key, composition.into()).await?)
            }
            Some(store) => {
                Storage::Legacy(Journal::open(Some(store), key, composition.into()).await?)
            }
            None => Storage::Native(
                NativeBoard::open(
                    Arc::new(crate::InMemoryCheckpointer::default()),
                    key,
                    composition.into(),
                )
                .await?,
            ),
        };
        Ok(Self {
            root,
            journal: Mutex::new(journal),
            notify: Notify::new(),
        })
    }
    pub async fn send(
        &self,
        context: &RunContext,
        id: &str,
        to: &str,
        body: Value,
    ) -> Result<Value, Error> {
        valid_id(id)?;
        valid_id(to)?;
        if serde_json::to_vec(&body)
            .map_err(|e| Error::Tool(e.to_string()))?
            .len()
            > 65536
        {
            return Err(Error::Tool("message body exceeds 64 KiB".into()));
        }
        let mut storage = self.journal.lock().await;
        let journal = match &mut *storage {
            Storage::Native(board) => return board.send(context, id, to, body, &self.notify).await,
            Storage::Legacy(journal) => journal,
        };
        journal.value.check()?;
        if let Some(entry) = journal
            .value
            .entries
            .iter()
            .find(|e| e.message_id == id && e.sender == context.run_id)
        {
            if entry.to != to || entry.body != body {
                return Err(Error::Tool(
                    "message_id already names different content".into(),
                ));
            }
            return Ok(json!(entry));
        }
        if journal.value.entries.len() >= 1024 {
            return Err(Error::Tool(
                "message limit (1024 per run tree) reached".into(),
            ));
        }
        let entry = Entry {
            cursor: journal.value.entries.len() as u64 + 1,
            message_id: id.into(),
            sender: context.run_id.clone(),
            to: to.into(),
            body,
        };
        journal.value.entries.push(entry.clone());
        // Poison before the await, not only on Err: cancelling a child can
        // drop this future while the parent still owns the shared board.
        journal.value.failure =
            Some("message persistence interrupted before acknowledgement".into());
        if let Err(error) = journal.commit().await {
            journal.value.failure = Some(error.to_string());
            self.notify.notify_waiters();
            return Err(error);
        }
        journal.value.failure = None;
        self.notify.notify_waiters();
        Ok(json!(entry))
    }
    pub async fn read(
        &self,
        context: &RunContext,
        after: u64,
        wait_ms: u64,
    ) -> Result<Value, Error> {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let result = self.peek(context, after).await?;
        if wait_ms > 0
            && result
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
        {
            tokio::select! { _ = notified => {}, _ = tokio::time::sleep(std::time::Duration::from_millis(wait_ms.min(60000))) => {}, _ = context.cancel.cancelled() => return Err(Error::Cancelled) }
            return self.peek(context, after).await;
        }
        Ok(result)
    }
    /// Manual bounded observation; next_cursor is last scanned ordinal,
    /// including invisible entries. No receiver delivery cursor is changed.
    pub async fn read_page(
        &self,
        context: &RunContext,
        after: u64,
        limit: usize,
        wait_ms: u64,
    ) -> Result<Value, Error> {
        if !(1..=256).contains(&limit) {
            return Err(Error::Tool("message page limit must be 1..256".into()));
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let result = self.peek_page(context, after, limit).await?;
        // Empty filtered pages can still have a continuation; never wait or
        // jump over unread pages simply because this page has no visible data.
        if wait_ms == 0
            || result.get("has_more").and_then(Value::as_bool) == Some(true)
            || result
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|messages| !messages.is_empty())
        {
            return Ok(result);
        }
        let next = result
            .get("next_cursor")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::Checkpoint("message page cursor missing".into()))?;
        tokio::select! {
            _ = notified => {},
            _ = tokio::time::sleep(std::time::Duration::from_millis(wait_ms.min(60000))) => {},
            _ = context.cancel.cancelled() => return Err(Error::Cancelled),
        }
        self.peek_page(context, next, limit).await
    }
    async fn peek_page(
        &self,
        context: &RunContext,
        after: u64,
        limit: usize,
    ) -> Result<Value, Error> {
        let storage = self.journal.lock().await;
        let (entries, next, count) = match &*storage {
            Storage::Native(board) => {
                let (entries, next) = board.visible(context, after, Some(limit)).await?;
                (entries, next, board.count())
            }
            Storage::Legacy(journal) => {
                journal.value.check()?;
                let count = journal.value.entries.last().map_or(0, |e| e.cursor);
                let range = super::journal::page_bounds(after, count, limit)?;
                let next = range.clone().last().unwrap_or(after.min(count));
                let entries = journal
                    .value
                    .entries
                    .iter()
                    .filter(|e| {
                        range.contains(&e.cursor)
                            && (e.to == "*" || e.to == context.run_id || e.sender == context.run_id)
                    })
                    .map(|entry| json!(entry))
                    .collect::<Vec<_>>();
                (entries, next, count)
            }
        };
        Ok(
            json!({"root_run_id":self.root,"run_id":context.run_id,"messages":entries,"next_cursor":next,"has_more":next<count}),
        )
    }
    /// Delivery cursor is owned by the receiving agent checkpoint, not by the
    /// board. Manual reads and sends never acknowledge automatic delivery.
    #[cfg(test)]
    pub async fn incoming(
        &self,
        context: &RunContext,
        after: u64,
        wait_ms: u64,
    ) -> Result<Option<(u64, Value)>, Error> {
        Ok(self
            .incoming_batch(context, after, wait_ms, 1)
            .await?
            .into_iter()
            .next())
    }
    pub async fn incoming_batch(
        &self,
        context: &RunContext,
        after: u64,
        wait_ms: u64,
        limit: usize,
    ) -> Result<Vec<(u64, Value)>, Error> {
        if !(1..=256).contains(&limit) {
            return Err(Error::Tool("message page limit must be 1..256".into()));
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let result = self.next_incoming(context, after, limit).await?;
        if !result.is_empty() || wait_ms == 0 {
            return Ok(result);
        }
        tokio::select! {
            _ = notified => {},
            _ = tokio::time::sleep(std::time::Duration::from_millis(wait_ms.min(100))) => {},
            _ = context.cancel.cancelled() => return Err(crate::governance::cancellation_error(context)),
        }
        self.next_incoming(context, after, limit).await
    }
    async fn next_incoming(
        &self,
        context: &RunContext,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, Value)>, Error> {
        let mut storage = self.journal.lock().await;
        let journal = match &mut *storage {
            Storage::Native(board) => return board.incoming(context, after, limit).await,
            Storage::Legacy(journal) => journal,
        };
        journal.value.check()?;
        Ok(journal
            .value
            .entries
            .iter()
            .filter(|entry| {
                entry.cursor > after
                    && entry.sender != context.run_id
                    && (entry.to == "*" || entry.to == context.run_id)
            })
            .take(limit)
            .map(|entry| (entry.cursor, json!(entry)))
            .collect())
    }

    async fn peek(&self, context: &RunContext, after: u64) -> Result<Value, Error> {
        let storage = self.journal.lock().await;
        let journal = match &*storage {
            Storage::Native(board) => {
                let (entries, cursor) = board.visible(context, after, None).await?;
                return Ok(
                    json!({"root_run_id":self.root,"run_id":context.run_id,"messages":entries,"next_cursor":cursor}),
                );
            }
            Storage::Legacy(journal) => journal,
        };
        journal.value.check()?;
        let entries = journal
            .value
            .entries
            .iter()
            .filter(|e| {
                e.cursor > after
                    && (e.to == "*" || e.to == context.run_id || e.sender == context.run_id)
            })
            .collect::<Vec<_>>();
        Ok(
            json!({"root_run_id":self.root,"run_id":context.run_id,"messages":entries,"next_cursor":journal.value.entries.last().map_or(0, |e| e.cursor)}),
        )
    }
}

impl Messages {
    fn check(&self) -> Result<(), Error> {
        match &self.failure {
            Some(error) => Err(Error::Checkpoint(format!(
                "message board requires recovery after failed save: {error}"
            ))),
            None => Ok(()),
        }
    }
}
