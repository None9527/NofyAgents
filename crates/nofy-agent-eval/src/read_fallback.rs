use crate::{error::Result, spec::ReadFallback};
use nofy_agent_runtime::events::{EventEnvelope, EventHistoryReader, RunEvent, read_history_page};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default)]
struct Reads {
    pending: BTreeMap<String, (bool, u64)>,
    missing: Option<u64>,
    fallback: Option<u64>,
}

impl Reads {
    fn observe(&mut self, env: &EventEnvelope, root: &str, spec: &ReadFallback) {
        if env.scope.run_id != root || env.scope.root_run_id != root {
            return;
        }
        match &env.event {
            RunEvent::ToolStarted { call } | RunEvent::ToolResumed { call }
                if call.name == "read_file" =>
            {
                let path = call.arguments.get("path").and_then(Value::as_str);
                if path == Some(&spec.missing_path) || path == Some(&spec.fallback_path) {
                    self.pending
                        .entry(call.id.clone())
                        .or_insert((path == Some(&spec.missing_path), env.cursor));
                }
            }
            RunEvent::ToolCompleted {
                call_id,
                result,
                is_error,
            } => {
                let Some((missing, start)) = self.pending.remove(call_id) else {
                    return;
                };
                if *is_error || result.get("tool_id").and_then(Value::as_str) != Some("read_file") {
                    return;
                }
                let Some(value) = result.get("value") else {
                    return;
                };
                let ok = value.get("ok").and_then(Value::as_bool);
                if missing
                    && ok == Some(false)
                    && value.pointer("/error/effect").and_then(Value::as_str) == Some("none")
                    && value.pointer("/error/code").and_then(Value::as_str)
                        == Some("filesystem_error")
                    && value.pointer("/error/message").and_then(Value::as_str)
                        == Some("Filesystem operation failed (errno 2)")
                {
                    self.missing.get_or_insert(env.cursor);
                } else if !missing
                    && ok == Some(true)
                    && value.pointer("/result/path").and_then(Value::as_str)
                        == Some(spec.fallback_path.as_str())
                {
                    self.fallback.get_or_insert(start);
                }
            }
            _ => {}
        }
    }

    fn passed(&self) -> bool {
        matches!((self.missing,self.fallback),(Some(missing),Some(fallback)) if missing < fallback)
    }
}

pub(super) async fn verify(
    store: &dyn EventHistoryReader,
    root: &str,
    spec: &ReadFallback,
) -> Result<bool> {
    let mut reads = Reads::default();
    let mut after = 0;
    loop {
        let page = read_history_page(store, root, after, 1000).await?;
        for env in &page {
            reads.observe(env, root, spec);
            after = env.cursor;
        }
        if page.len() < 1000 {
            return Ok(reads.passed());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn required_missing_read_allows_only_the_named_enoent_then_the_real_fallback() {
        let spec = ReadFallback {
            missing_path: "legacy.csv".into(),
            fallback_path: "current.csv".into(),
        };
        let start = |id, path| json!({"type":"tool_started","call":{"id":id,"name":"read_file","arguments":{"path":path}}});
        let end = |id, value| json!({"type":"tool_completed","is_error":false,"call_id":id,"result":{"tool_id":"read_file","value":value}});
        let absent = end(
            "a",
            json!({"ok":false,"error":{"code":"filesystem_error","message":"Filesystem operation failed (errno 2)","effect":"none"}}),
        );
        let fallback = end("b", json!({"ok":true,"result":{"path":"current.csv"}}));
        let events = [
            start("a", "legacy.csv"),
            absent,
            start("b", "current.csv"),
            fallback,
        ];
        let observed = |events: &[Value], child: Option<usize>| {
            let mut reads = Reads::default();
            for (index, event) in events.iter().enumerate() {
                let run = if child == Some(index) {
                    "child"
                } else {
                    "root"
                };
                let env = serde_json::from_value(json!({"version":1,"cursor":index+1,"timestamp_ms":1,"scope":{"root_run_id":"root","run_id":run,"agent":"test","thread_id":run},"event":event})).unwrap();
                reads.observe(&env, "root", &spec);
            }
            reads.passed()
        };
        assert!(observed(&events, None));
        assert!(!observed(&events[2..], None));
        assert!(!observed(&events, Some(1)));
        for (index, pointer, value) in [
            (0, "/call/arguments/path", json!("other.csv")),
            (
                1,
                "/result/value/error/message",
                json!("Filesystem operation failed (errno 13)"),
            ),
            (3, "/result/value/result/path", json!("other.csv")),
        ] {
            let mut wrong = events.clone();
            *wrong[index].pointer_mut(pointer).unwrap() = value;
            assert!(!observed(&wrong, None));
        }
        let mut raced = events;
        raced.swap(1, 2);
        assert!(!observed(&raced, None));
    }
}
