use crate::{error::Result, spec::AttachedExchange};
use nofy_agent_runtime::{
    ToolCall,
    events::{EventEnvelope, EventHistoryReader, RunEvent, read_history_page},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests;

#[derive(Default)]
struct Exchange {
    turn: usize,
    pending: BTreeMap<(String, String), (ToolCall, usize, u64)>,
    launches: BTreeMap<String, (String, usize, u64)>,
    waits: BTreeMap<String, u64>,
    inspections: BTreeMap<String, u64>,
    // Keys are (sender run, message id). A read must contain the same body as the send.
    sends: BTreeMap<(String, String), (String, u64, Value)>,
    reads: BTreeMap<(String, String), Vec<(u64, Value)>>,
    merge: u64,
    read_versions: BTreeMap<(String, String), u64>,
    written_paths: BTreeSet<String>,
}

impl Exchange {
    fn observe(&mut self, env: &EventEnvelope, root: &str, spec: &AttachedExchange) {
        let scope = &env.scope;
        let parent = scope.run_id == root;
        if scope.root_run_id != root || !(parent || scope.parent_run_id.as_deref() == Some(root)) {
            return;
        }
        let (id, result) = match &env.event {
            RunEvent::ModelStarted { step } if parent => {
                self.turn = *step;
                return;
            }
            RunEvent::ToolStarted { call } | RunEvent::ToolResumed { call } => {
                if (parent
                    && matches!(
                        call.name.as_str(),
                        "nofy_run_start" | "nofy_run_wait" | "nofy_run_inspect"
                    ))
                    || call.name == "agent_messages"
                    || (parent
                        && matches!(call.name.as_str(), "read_file" | "edit_file" | "write_file")
                        && call
                            .arguments
                            .get("path")
                            .and_then(Value::as_str)
                            .is_some_and(|path| spec.coordinator_write_paths.contains(path)))
                {
                    self.pending.insert(
                        (scope.run_id.clone(), call.id.clone()),
                        (call.clone(), self.turn, env.cursor),
                    );
                }
                return;
            }
            RunEvent::ToolCompleted {
                call_id,
                result,
                is_error,
            } => {
                let key = (scope.run_id.clone(), call_id.clone());
                let Some(call) = self.pending.remove(&key) else {
                    return;
                };
                if *is_error || result["tool_id"].as_str() != Some(&call.0.name) {
                    return;
                }
                (call, &result["value"])
            }
            _ => return,
        };
        let (call, turn, started) = id;
        let args = &call.arguments;
        if matches!(call.name.as_str(), "read_file" | "edit_file" | "write_file") {
            let path = args["path"].as_str().unwrap_or_default();
            let file = &result["result"];
            if result["ok"] == true
                && file["path"] == path
                && let Some(sha) = file["sha256"].as_str()
                && sha.len() == 64
                && sha.bytes().all(|c| c.is_ascii_hexdigit())
            {
                if call.name == "read_file" {
                    self.read_versions
                        .entry((path.into(), sha.into()))
                        .or_insert(env.cursor);
                } else if let Some(before) = args["expected_sha256"].as_str()
                    && self
                        .read_versions
                        .get(&(path.into(), before.into()))
                        .is_some_and(|&read| read < started)
                    && file["previous_sha256"].as_str() == Some(before)
                    && file["changed"] == true
                    && sha != before
                {
                    self.written_paths.insert(path.into());
                }
            }
            return;
        }
        let task = if call.name == "nofy_run_start" {
            args["run_id"]
                .as_str()
                .or(args["idempotency_key"].as_str())
                .unwrap_or(&call.id)
        } else {
            args["run_id"].as_str().unwrap_or("")
        };
        let msg = result["message_id"].as_str().unwrap_or("");
        let terminal = result["task_id"] == task
            && result["status"] == "completed"
            && result
                .get("result")
                .is_some_and(|v| !v.is_null() && v.get("success") != Some(&Value::Bool(false)));
        match call.name.as_str() {
            "nofy_run_start"
                if spec.children.contains_key(task)
                    && args["scope"] == "attached"
                    && result["scope"] == "attached"
                    && result["task_id"] == task
                    && result["run_id"] == task
                    && args["tool"].is_string()
                    && result["tool"] == args["tool"]
                    && matches!(result["status"].as_str(), Some("running" | "completed")) =>
            {
                self.launches
                    .entry(task.into())
                    .or_insert((call.id, turn, env.cursor));
            }
            "nofy_run_wait" if terminal => {
                self.waits.entry(task.into()).or_insert(env.cursor);
            }
            "nofy_run_inspect" if terminal => {
                self.inspections.entry(task.into()).or_insert(env.cursor);
            }
            "agent_messages"
                if args["action"] == "send"
                    && args["message_id"] == msg
                    && result["sender"] == scope.run_id
                    && result["to"] == "*"
                    && args["to"] == "*"
                    && !result["body"].is_null()
                    && result["body"] == args["body"] =>
            {
                if parent && msg == spec.merge_message_id {
                    self.merge = env.cursor;
                } else if !parent
                    && spec.children.values().any(|id| id == msg)
                    && let Some(node) = &scope.node_id
                {
                    self.sends
                        .entry((scope.run_id.clone(), msg.into()))
                        .or_insert_with(|| (node.clone(), env.cursor, result["body"].clone()));
                }
            }
            "agent_messages" if parent && args["action"] == "read" => {
                for message in result["messages"].as_array().into_iter().flatten() {
                    if let (Some(sender), Some(msg)) =
                        (message["sender"].as_str(), message["message_id"].as_str())
                        && spec.children.values().any(|id| id == msg)
                        && message["to"] == "*"
                        && !message["body"].is_null()
                    {
                        self.reads
                            .entry((sender.into(), msg.into()))
                            .or_default()
                            .push((env.cursor, message["body"].clone()));
                    }
                }
            }
            _ => {}
        }
    }

    fn errors(&self, spec: &AttachedExchange) -> Vec<String> {
        let mut errors = Vec::new();
        for path in spec.coordinator_write_paths.difference(&self.written_paths) {
            errors.push(format!(
                "{path}: missing coordinator version-checked write receipt"
            ));
        }
        let mut turns = BTreeSet::new();
        let mut launch_ids = BTreeSet::new();
        let mut senders = BTreeSet::new();
        for (task, msg) in &spec.children {
            let Some((call, turn, launched)) = self.launches.get(task) else {
                errors.push(format!("{task}: missing successful attached launch"));
                continue;
            };
            turns.insert(turn);
            if !launch_ids.insert(call) {
                errors.push(format!("{task}: duplicate coordinator launch call"));
            }
            if !self
                .waits
                .get(task)
                .is_some_and(|cursor| launched < cursor && *cursor < self.merge)
            {
                errors.push(format!("{task}: missing terminal wait before merge"));
            }
            if !self
                .inspections
                .get(task)
                .is_some_and(|cursor| launched < cursor && *cursor < self.merge)
            {
                errors.push(format!("{task}: missing terminal inspection before merge"));
            }
            let delivered = self.sends.iter().find(|(key, (node, sent, body))| {
                node == call
                    && &key.1 == msg
                    && self.reads.get(key).is_some_and(|reads| {
                        reads.iter().any(|(read, received)| {
                            sent < read && *read < self.merge && received == body
                        })
                    })
            });
            if let Some(((sender, _), _)) = delivered {
                if !senders.insert(sender) {
                    errors.push(format!("{task}: another launch used the same child run"));
                }
            } else {
                errors.push(format!(
                    "{task}: missing correlated child send and parent read of {msg}"
                ));
            }
        }
        if turns.len() > 1 || turns.contains(&0) {
            errors.push("expected launches in a single model turn".into());
        }
        if self.merge == 0 {
            errors.push(format!(
                "missing coordinator broadcast {}",
                spec.merge_message_id
            ));
        }
        errors
    }
}

pub(super) async fn verify(
    store: &dyn EventHistoryReader,
    root: &str,
    spec: &AttachedExchange,
) -> Result<Vec<String>> {
    let mut exchange = Exchange::default();
    let mut after = 0;
    loop {
        let page = read_history_page(store, root, after, 1000).await?;
        for env in &page {
            exchange.observe(env, root, spec);
            after = env.cursor;
        }
        if page.len() < 1000 {
            return Ok(exchange.errors(spec));
        }
    }
}
