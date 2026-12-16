use super::*;
use serde_json::json;

fn event(run: &str, node: Option<&str>, event: Value) -> Value {
    json!({"version":1,"timestamp_ms":1,"cursor":0,"scope":{
        "root_run_id":"root","run_id":run,"thread_id":run,"parent_run_id":node.map(|_| "root"),"node_id":node,"agent":run
    },"event":event})
}

fn receipt(
    events: &mut Vec<Value>,
    run: &str,
    node: Option<&str>,
    call: &str,
    name: &str,
    args: Value,
    value: Value,
) {
    events.push(event(
        run,
        node,
        json!({"type":"tool_started","call":{"id":call,"name":name,"arguments":args}}),
    ));
    events.push(event(run,node,json!({"type":"tool_completed","call_id":call,"is_error":false,"result":{"tool_id":name,"value":value}})));
}

fn example() -> (AttachedExchange, Vec<Value>) {
    let spec: AttachedExchange = serde_json::from_value(
        json!({"children":{"a":"msg-a","b":"msg-b"},"merge_message_id":"merged"}),
    )
    .unwrap();
    let mut events = vec![event(
        "root",
        None,
        json!({"type":"model_started","step":1}),
    )];
    let mut board = Vec::new();
    for (task, msg) in &spec.children {
        let launch = format!("start-{task}");
        let child = format!("child-{task}");
        receipt(
            &mut events,
            "root",
            None,
            &launch,
            "nofy_run_start",
            json!({"run_id":task,"scope":"attached","tool":"task","arguments":{"skill":"delegate","args":"summarize"}}),
            json!({"scope":"attached","task_id":task,"run_id":task,"tool":"task","status":"running"}),
        );
        let message = json!({"sender":child,"message_id":msg,"to":"*","body":{"summary":task}});
        receipt(
            &mut events,
            &child,
            Some(&launch),
            "same-local-id",
            "agent_messages",
            json!({"action":"send","message_id":msg,"to":"*","body":message["body"]}),
            message.clone(),
        );
        board.push(message);
        for tool in ["nofy_run_wait", "nofy_run_inspect"] {
            receipt(
                &mut events,
                "root",
                None,
                &format!("{tool}-{task}"),
                tool,
                json!({"run_id":task}),
                json!({"task_id":task,"status":"completed","result":{"success":true}}),
            );
        }
    }
    receipt(
        &mut events,
        "root",
        None,
        "read",
        "agent_messages",
        json!({"action":"read"}),
        json!({"messages":board}),
    );
    receipt(
        &mut events,
        "root",
        None,
        "merge",
        "agent_messages",
        json!({"action":"send","to":"*","message_id":"merged","body":"joined"}),
        json!({"sender":"root","to":"*","message_id":"merged","body":"joined"}),
    );
    (spec, events)
}

fn errors(events: &[Value], spec: &AttachedExchange) -> Vec<String> {
    let mut exchange = Exchange::default();
    for (index, value) in events.iter().enumerate() {
        let mut envelope: EventEnvelope = serde_json::from_value(value.clone()).unwrap();
        envelope.cursor = index as u64 + 1;
        exchange.observe(&envelope, "root", spec);
    }
    exchange.errors(spec)
}

#[test]
fn coordinator_accepts_either_guarded_write_and_rejects_unrelated_receipts() {
    let (mut spec, original) = example();
    let path = "pipeline/ingestor.py";
    spec.coordinator_write_paths.insert(path.into());
    let old = "a".repeat(64);
    let new = "b".repeat(64);
    for tool in ["edit_file", "write_file"] {
        let mut events = original.clone();
        receipt(
            &mut events,
            "root",
            None,
            "read",
            "read_file",
            json!({"path":path}),
            json!({"ok":true,"result":{"path":path,"sha256":old}}),
        );
        let read = events.clone();
        for (actor, target, changed, ok, before, accepted) in [
            ("root", path, true, true, &old, true),
            ("worker", path, true, true, &old, false),
            ("root", "test.py", true, true, &old, false),
            ("root", path, false, true, &old, false),
            ("root", path, true, false, &old, false),
            ("root", path, true, true, &new, false),
        ] {
            let mut events = read.clone();
            receipt(
                &mut events,
                actor,
                (actor != "root").then_some("start-a"),
                "write",
                tool,
                json!({"path":target,"expected_sha256":before}),
                json!({"ok":ok,"result":{"path":target,"previous_sha256":before,"sha256":new,"changed":changed}}),
            );
            assert_eq!(errors(&events, &spec).is_empty(), accepted);
            if accepted {
                // A read received after the write started could not supply its version.
                events.swap(read.len() - 1, read.len());
                assert!(!errors(&events, &spec).is_empty());
            }
        }
    }
}

#[test]
fn launch_identity_uses_the_sdk_fallback_and_reports_only_observed_turns() {
    let (spec, mut events) = example();
    for row in &mut events {
        if row["event"]["call"]["name"] == "nofy_run_start" {
            let args = row["event"]["call"]["arguments"].as_object_mut().unwrap();
            let id = args.remove("run_id").unwrap();
            args.insert("idempotency_key".into(), id);
        }
    }
    assert!(errors(&events, &spec).is_empty());

    for row in &mut events {
        let event = &mut row["event"];
        if event["call"]["name"] == "nofy_run_start" {
            let call = &mut event["call"];
            call["arguments"]
                .as_object_mut()
                .unwrap()
                .remove("idempotency_key");
        } else if event["result"]["tool_id"] == "nofy_run_start" {
            let id = event["call_id"].clone();
            event["result"]["value"]["task_id"] = id.clone();
            event["result"]["value"]["run_id"] = id;
        }
    }
    let wrong_names = errors(&events, &spec);
    assert_eq!(wrong_names.len(), 2);
    assert!(
        wrong_names
            .iter()
            .all(|e| e.contains("successful attached launch"))
    );
    let by_call_id: AttachedExchange = serde_json::from_value(
        json!({"children":{"start-a":"msg-a","start-b":"msg-b"},"merge_message_id":"merged"}),
    )
    .unwrap();
    assert!(
        !errors(&events, &by_call_id)
            .iter()
            .any(|e| e.contains("successful attached launch"))
    );
}

#[test]
fn exchange_needs_scoped_launch_delivery_and_terminal_receipts() {
    let (spec, events) = example();
    assert!(errors(&events, &spec).is_empty());
    for (call, path, replacement, missing) in [
        (
            "start-a",
            "/event/is_error",
            json!(true),
            "successful attached launch",
        ),
        (
            "start-b",
            "/event/result/value/task_id",
            json!("a"),
            "successful attached launch",
        ),
        (
            "start-b",
            "/event/result/tool_id",
            json!("task"),
            "successful attached launch",
        ),
        (
            "nofy_run_wait-a",
            "/event/result/value/status",
            json!("running"),
            "terminal wait",
        ),
        (
            "nofy_run_inspect-b",
            "/event/result/value/result/success",
            json!(false),
            "terminal inspection",
        ),
        (
            "same-local-id",
            "/scope/run_id",
            json!("child-b"),
            "correlated child send",
        ),
        (
            "same-local-id",
            "/scope/node_id",
            json!("start-b"),
            "correlated child send",
        ),
        (
            "read",
            "/event/result/value/messages/0/sender",
            json!("child-b"),
            "parent read",
        ),
        (
            "read",
            "/event/result/value/messages/0/body",
            json!("different content"),
            "parent read",
        ),
        (
            "merge",
            "/event/is_error",
            json!(true),
            "coordinator broadcast",
        ),
    ] {
        let mut changed = events.clone();
        let target = changed
            .iter_mut()
            .find(|v| v["event"]["call_id"] == call)
            .unwrap();
        *target.pointer_mut(path).unwrap() = replacement;
        assert!(
            errors(&changed, &spec).iter().any(|e| e.contains(missing)),
            "{call} {path}"
        );
    }
    let mut serial = events;
    let second = serial
        .iter()
        .position(|v| v["event"]["call"]["id"] == "start-b")
        .unwrap();
    serial.insert(
        second,
        event("root", None, json!({"type":"model_started","step":2})),
    );
    assert!(
        errors(&serial, &spec)
            .iter()
            .any(|e| e.contains("single model turn"))
    );
}
