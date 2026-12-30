//! Versioned execution observation. A durable sink is independent of a live
//! client, while the live channel applies backpressure instead of dropping.
use crate::{Error, RunContext, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

// Kernel-only status on accepted steering before a selected local plan is
// committed. An adapter cannot impersonate this boundary.
pub(crate) const MODEL_RESPONSE_SUPERSEDED_STATUS: &str = "nofy_model_response_superseded_v1";

/// Workspace invalidation counters for sessions and runs (quiet during token streams).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct WorkspaceChanges {
    pub sessions: u64,
    pub runs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Completed,
    Refused,
    Truncated,
    Paused,
    Cancelled,
    BudgetExceeded,
    Failed,
}
impl RunStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Refused => "refused",
            Self::Truncated => "truncated",
            Self::Paused => "paused",
            Self::Cancelled => "cancelled",
            Self::BudgetExceeded => "budget_exceeded",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunLineage {
    pub root_run_id: String,
    pub parent_run_id: Option<String>,
    pub node_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventScope {
    pub root_run_id: String,
    pub run_id: String,
    pub thread_id: String,
    pub parent_run_id: Option<String>,
    pub node_id: Option<String>,
    pub agent: String,
}
impl EventScope {
    pub fn new(agent: impl Into<String>, context: &RunContext) -> Self {
        let lineage = context.capabilities.get::<RunLineage>();
        Self {
            root_run_id: lineage.as_ref().map_or_else(
                || context.run_id.clone(),
                |lineage| lineage.root_run_id.clone(),
            ),
            run_id: context.run_id.clone(),
            thread_id: context.thread_id.clone(),
            parent_run_id: lineage
                .as_ref()
                .and_then(|lineage| lineage.parent_run_id.clone()),
            node_id: lineage.as_ref().and_then(|lineage| lineage.node_id.clone()),
            agent: agent.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub version: u32,
    pub cursor: u64,
    pub timestamp_ms: u64,
    pub scope: EventScope,
    pub event: RunEvent,
}

/// Read committed execution evidence independently of any storage engine.
/// The caller must already be authorized to observe this root. Cursors are
/// opaque monotonic positions; gaps are legal (other roots may share a ledger)
/// but ordering and the root identity must not change across pages.
#[async_trait::async_trait]
pub trait EventHistoryReader: Send + Sync {
    async fn read_page(
        &self,
        root_run_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<EventEnvelope>, Error>;
}

/// Validate every page at the consumer boundary, so a backend cannot silently
/// substitute another root, advance backwards, or return a duplicate cursor.
/// An invalid page is rejected rather than treated as end-of-history.
pub async fn read_history_page(
    reader: &dyn EventHistoryReader,
    root_run_id: &str,
    after: u64,
    limit: usize,
) -> Result<Vec<EventEnvelope>, Error> {
    if !(1..=1000).contains(&limit) {
        return Err(Error::Composition(
            "event page limit must be 1..=1000".into(),
        ));
    }
    let page = reader.read_page(root_run_id, after, limit).await?;
    if page.len() > limit {
        return Err(Error::Checkpoint(
            "event page exceeded requested bound".into(),
        ));
    }
    let mut previous = after;
    for event in &page {
        if event.version != 1 || event.scope.root_run_id != root_run_id || event.cursor <= previous
        {
            return Err(Error::Checkpoint(
                "invalid event history lineage, version or cursor".into(),
            ));
        }
        previous = event.cursor;
    }
    Ok(page)
}

#[async_trait::async_trait]
pub trait EventSink: Send + Sync {
    async fn record(&self, scope: EventScope, event: RunEvent) -> Result<(), Error>;
    /// Stable producer key for checkpointed outboxes. Backends may deduplicate
    /// atomically; the default preserves existing sinks and may redeliver.
    async fn record_once(
        &self,
        scope: EventScope,
        event: RunEvent,
        _key: &str,
    ) -> Result<(), Error> {
        self.record(scope, event).await
    }
    /// Flush any buffered streaming events to durable storage before a barrier
    /// (stream end, checkpoint, cancellation, or run finish).
    async fn flush(&self) -> Result<(), Error> {
        Ok(())
    }
}
#[derive(Clone)]
pub struct EventSinkBinding(pub Arc<dyn EventSink>);

pub(crate) async fn flush_event_sink(context: &RunContext) -> Result<(), Error> {
    if let Some(sink) = context
        .capabilities
        .get::<crate::events::EventSinkBinding>()
    {
        sink.0.flush().await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunEvent {
    #[cfg(feature = "workflow")]
    Workflow {
        reference: crate::registry::ModuleRef,
        operation_id: String,
        name: String,
        node_id: Option<String>,
        payload: Value,
    },
    Input {
        input_id: String,
        sequence: u64,
        kind: crate::mailbox::InputKind,
        status: crate::mailbox::InputStatus,
        reason: Option<String>,
    },
    RunStarted {
        resume: bool,
    },
    Hook {
        event_id: String,
        event_name: String,
        hook: String,
        status: String,
        detail: Option<String>,
    },
    ModelStarted {
        step: usize,
    },
    ModelCompleted {
        output: String,
    },
    ModelDelta {
        delta: crate::ModelDelta,
    },
    ContextProjection {
        policy: String,
        diagnostic: Value,
    },
    ModelUsage {
        input_tokens: u64,
        output_tokens: u64,
        info: crate::CompletionInfo,
    },
    ToolStarted {
        call: ToolCall,
    },
    ToolResumed {
        call: ToolCall,
    },
    ToolProgress {
        call_id: String,
        progress: nofy_tool::runtime::ToolProgress,
    },
    ToolCompleted {
        call_id: String,
        result: Value,
        is_error: bool,
    },
    Finished,
    Terminated {
        status: crate::events::RunStatus,
        reason: Option<Value>,
    },
}

pub(crate) async fn publish_event(
    name: &str,
    middleware: &[Arc<dyn crate::agent::Middleware>],
    context: &RunContext,
    live: Option<&tokio::sync::mpsc::Sender<RunEvent>>,
    event: RunEvent,
) -> Result<(), Error> {
    if let Some(sink) = context
        .capabilities
        .get::<crate::events::EventSinkBinding>()
    {
        sink.0
            .record(EventScope::new(name, context), event.clone())
            .await?;
    }
    for middleware in middleware {
        middleware.observe(&event, context).await;
    }
    if let Some(live) = live {
        if context.cancel.is_cancelled() {
            let _ = live.try_send(event);
        } else {
            tokio::select! {_=context.cancel.cancelled()=>{},_=live.send(event)=>{}}
        }
    }
    Ok(())
}

#[cfg(test)]
mod history_contract_tests {
    use super::*;

    struct Page(Vec<EventEnvelope>);
    #[async_trait::async_trait]
    impl EventHistoryReader for Page {
        async fn read_page(&self, _: &str, _: u64, _: usize) -> Result<Vec<EventEnvelope>, Error> {
            Ok(self.0.clone())
        }
    }

    fn event(root: &str, cursor: u64, version: u32) -> EventEnvelope {
        EventEnvelope {
            version,
            cursor,
            timestamp_ms: 1,
            scope: EventScope {
                root_run_id: root.into(),
                run_id: root.into(),
                thread_id: "thread".into(),
                parent_run_id: None,
                node_id: None,
                agent: "agent".into(),
            },
            event: RunEvent::RunStarted { resume: false },
        }
    }

    #[tokio::test]
    async fn history_validates_scope_version_order_and_limit_without_requiring_contiguous_ids() {
        let good = Page(vec![event("root", 4, 1), event("root", 8, 1)]);
        let page = read_history_page(&good, "root", 2, 2).await.unwrap();
        assert_eq!(page.iter().map(|e| e.cursor).collect::<Vec<_>>(), [4, 8]);
        for bad in [
            Page(vec![event("other", 4, 1)]),
            Page(vec![event("root", 4, 2)]),
            Page(vec![event("root", 2, 1)]),
            Page(vec![event("root", 4, 1), event("root", 4, 1)]),
            Page(vec![event("root", 8, 1), event("root", 4, 1)]),
        ] {
            assert!(read_history_page(&bad, "root", 2, 2).await.is_err());
        }
        assert!(read_history_page(&good, "root", 2, 1).await.is_err());
        assert!(read_history_page(&good, "root", 2, 0).await.is_err());
        assert!(
            read_history_page(&Page(vec![]), "root", 8, 2)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
