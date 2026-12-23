//! A storage-independent reader drives the actual Eval trace path.
use nofy_agent_eval::trace::extract_run_trace;
use nofy_agent_runtime::{
    CompletionInfo, Error,
    events::{EventEnvelope, EventHistoryReader, EventScope, RunEvent, RunStatus},
};

struct History(Vec<EventEnvelope>);
#[async_trait::async_trait]
impl EventHistoryReader for History {
    async fn read_page(
        &self,
        _: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<EventEnvelope>, Error> {
        Ok(self
            .0
            .iter()
            .filter(|e| e.cursor > after)
            .take(limit)
            .cloned()
            .collect())
    }
}

fn envelope(cursor: u64, event: RunEvent) -> EventEnvelope {
    EventEnvelope {
        version: 1,
        cursor,
        timestamp_ms: 100 + cursor,
        scope: EventScope {
            root_run_id: "run".into(),
            run_id: "run".into(),
            thread_id: "thread".into(),
            parent_run_id: None,
            node_id: None,
            agent: "main".into(),
        },
        event,
    }
}

#[tokio::test]
async fn eval_trace_uses_the_reader_contract_and_rejects_cross_root_evidence() {
    let events = vec![
        envelope(3, RunEvent::ModelStarted { step: 1 }),
        envelope(
            7,
            RunEvent::ModelUsage {
                input_tokens: 8,
                output_tokens: 4,
                info: CompletionInfo::default(),
            },
        ),
        envelope(
            10,
            RunEvent::Terminated {
                status: RunStatus::Completed,
                reason: None,
            },
        ),
    ];
    let trace = extract_run_trace(&History(events.clone()), "run", None, 100)
        .await
        .unwrap();
    assert_eq!(trace.metrics.total_confirmed_tokens, 12);
    let range = trace.cursor_range.unwrap();
    assert_eq!((range.start, range.end, range.count), (3, 10, 3));
    let mut foreign = events;
    foreign[1].scope.root_run_id = "other".into();
    assert!(
        extract_run_trace(&History(foreign), "run", None, 100)
            .await
            .is_err()
    );
}
