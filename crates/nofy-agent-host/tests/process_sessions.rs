//! Real namespace processes, terminal IO, durable inputs and stdio MCP.
#![cfg(target_os = "linux")]
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
    credentials::FileCredentials,
    native,
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
const TOKEN: &str = "process-session-test-administrator-000000000001";
fn daemon_bin() -> std::path::PathBuf {
    nofy_sandbox::locate_daemon_binary().expect("nofy-proc-daemon")
}
#[path = "process_sessions/network.rs"]
mod network;
#[path = "process_sessions/permissions.rs"]
mod permissions;
fn r(id: &str) -> Value {
    json!({"id":id,"version":"1"})
}
async fn host(path: &Path) -> KernelHost {
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let credentials =
        Arc::new(FileCredentials::open(path.join("credentials.json"), "sessions", None).unwrap());
    KernelHost::builder(
        path,
        Authorizer::new(vec![(
            TOKEN.into(),
            [
                Scope::Read,
                Scope::Edit,
                Scope::Publish,
                Scope::Resources,
                Scope::Execute,
            ]
            .into(),
        )])
        .unwrap(),
    )
    .with_registry(native::registry(credentials).unwrap())
    .with_loader_helper(daemon_bin())
    .build()
    .await
    .unwrap()
}
fn source(code: &str, terminal: bool) -> Value {
    json!({"schema_version":1,"name":"process-sessions","modules":[
        {"reference":r("environment"),"factory":"resource.process_local","config":{"executable":"/usr/bin/python3","prefix_args":["-s","-B","-u"],"env":{"PATH":"/usr/bin:/bin","LANG":"C.UTF-8"},"paths":[{"path":"/usr","execute":true},{"path":"/lib","execute":true},{"path":"/lib64","execute":true}]}},
        {"reference":r("artifact"),"factory":"resource.artifact","config":{"bundle":{"schema_version":1,"files":{"entry.py":code}}}},
        {"reference":r("limits"),"factory":"resource.process_sandbox","config":{"cpu_seconds":10}},
        {"reference":r("session"),"factory":"resource.process_session","config":{"entrypoint":"entry.py","terminal":terminal,"timeout_ms":30000},"dependencies":{"environment":r("environment"),"artifact":r("artifact"),"sandbox":r("limits")}},
        {"reference":r("terminal"),"factory":"tool.terminal","config":{},"dependencies":{"session":r("session")}}
    ],"programs":{"terminal":{"kind":"tool","definition":{"name":"terminal","tool_packs":[r("terminal")]},"call":{"id":"start","name":"terminal","arguments":{"op":"start","start_id":"model-start"}}}}})
}
async fn serve(host: &KernelHost) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = host.router();
    (
        url,
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    )
}
async fn request(url: &str, method: reqwest::Method, path: &str, body: Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .request(method, format!("{url}/api/v1{path}"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.bytes().await.unwrap();
    (
        status,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}
async fn post(url: &str, path: &str, body: Value) -> Value {
    let (status, value) = request(url, reqwest::Method::POST, path, body).await;
    assert!((200..300).contains(&status), "{status}: {value}");
    value
}
async fn publish_doc(url: &str, doc: Value) -> Value {
    let published = post(
        url,
        "/releases/deploy",
        json!({
            "mode": "publish",
            "source": {
                "document": {
                    "format": "nofy.deployment/v1",
                    "system": doc,
                    "runtime_sources": []
                }
            }
        }),
    )
    .await;
    published["release"].clone()
}
async fn terminal(url: &str, release: &Value, mut action: Value) -> Value {
    let obj = action.as_object_mut().unwrap();
    obj.insert("release".into(), release.clone());
    obj.insert("module_ref".into(), r("session"));
    obj.insert("owner".into(), json!("operator-test"));
    post(url, "/terminal", action).await
}
async fn until(url: &str, release: &Value, id: &Value, needle: &str) -> Value {
    let mut last = Value::Null;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let view = terminal(
                url,
                release,
                json!({"op":"poll","session_id":id,"wait_ms":100}),
            )
            .await;
            last = view.clone();
            if view["stdout"]["text"]
                .as_str()
                .unwrap_or("")
                .contains(needle)
            {
                return view;
            }
            assert_ne!(view["eof"], true, "missing {needle}: {view}");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {needle}; last terminal view: {last}"))
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn pty_receipts_resize_tree_close_and_restart_use_real_processes() {
    let state = tempfile::tempdir().unwrap();
    let kernel = host(state.path()).await;
    let (url, server) = serve(&kernel).await;
    let code = "import os,sys,json,fcntl,termios,struct,time\nprint(json.dumps({'tty':all(os.isatty(fd) for fd in [0,1,2])}))\nfor line in sys.stdin:\n if line.strip()=='size':\n  print('size='+str(struct.unpack('HHHH',fcntl.ioctl(0,termios.TIOCGWINSZ,b'\\0'*8))[:2]))\n else: print('received='+line.strip())\n";
    let release = publish_doc(&url, source(code, true)).await;
    let start = terminal(&url, &release, json!({"op":"start","command_id":"once"})).await;
    let id = start["session_id"].clone();
    let again = terminal(&url, &release, json!({"op":"start","command_id":"once"})).await;
    assert_eq!(again["session_id"], id);
    let ready = until(&url, &release, &id, "\"tty\": true").await;
    assert_eq!(ready["terminal"], true);
    let input = json!({"op":"write","session_id":id,"command_id":"one-input","input":"one\n"});
    let first = terminal(&url, &release, input.clone()).await;
    let repeated = terminal(&url, &release, input).await;
    assert_eq!(first["receipt"], repeated["receipt"]);
    assert_eq!(first["receipt"]["state"], "committed");
    let conflicting = json!({"release":release,"module_ref":r("session"),"owner":"operator-test","op":"write","session_id":id,"command_id":"one-input","input":"different\n"});
    assert_eq!(
        request(&url, reqwest::Method::POST, "/terminal", conflicting)
            .await
            .0,
        409
    );
    let printed = until(&url, &release, &id, "received=one").await;
    assert_eq!(
        printed["stdout"]["text"]
            .as_str()
            .unwrap()
            .matches("received=one")
            .count(),
        1
    );
    terminal(
        &url,
        &release,
        json!({"op":"resize","session_id":id,"rows":31,"cols":101}),
    )
    .await;
    terminal(
        &url,
        &release,
        json!({"op":"write","session_id":id,"command_id":"size-input","input":"size\n"}),
    )
    .await;
    until(&url, &release, &id, "size=(31, 101)").await;
    let closed = terminal(&url, &release, json!({"op":"close","session_id":id})).await;
    assert_eq!(closed["eof"], true);
    assert_eq!(closed["state"], "closed");
    kernel.shutdown();
    kernel.loader().process_sessions.drain().await.unwrap();
    server.abort();
    drop(kernel);
    let reopened = host(state.path()).await;
    let (url, server) = serve(&reopened).await;
    let recovered = terminal(&url, &release, json!({"op":"poll","session_id":id})).await;
    assert_eq!(recovered["inputs"]["one-input"]["state"], "committed");
    assert_eq!(recovered["state"], "closed");
    reopened.shutdown();
    reopened.loader().process_sessions.drain().await.unwrap();
    server.abort();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn namespace_command_and_stdio_catalog_run_on_original_tool_runtime() {
    let state = tempfile::tempdir().unwrap();
    let kernel = host(state.path()).await;
    let (url, server) = serve(&kernel).await;
    let code = r#"import sys,json
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 method=m['method']
 if method=='initialize': result={'protocolVersion':'2025-11-25','capabilities':{'tools':{}},'serverInfo':{'name':'actual-python-server','version':'1'}}
 elif method=='tools/list': result={'tools':[{'name':'echo','description':'Return supplied JSON','inputSchema':{'type':'object','required':['value'],'properties':{'value':{'type':'integer'}}}}]}
 elif method=='tools/call': result={'content':[{'type':'text','text':'actual-result='+str(m['params']['arguments']['value'])}]}
 else: result={}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#;
    let mut document = source(code, false);
    document["modules"].as_array_mut().unwrap().extend([
        json!({"reference":r("connection"),"factory":"resource.mcp_stdio","config":{},"dependencies":{"session":r("session")}}),
        json!({"reference":r("tools"),"factory":"tool_source.mcp","config":{"namespace":"local","allowed_tools":["echo"]},"dependencies":{"connection":r("connection")}}),
        json!({"reference":r("command-source"),"factory":"resource.artifact","config":{"bundle":{"schema_version":1,"files":{"entry.py":"import sys,json,os\nargs=json.load(sys.stdin)\npid=os.fork()\nif pid==0: os._exit(0)\nos.waitpid(pid,0)\nprint(json.dumps({'value':args['value'],'fork':True}))\n"}}}}),
        json!({"reference":r("command"),"factory":"tool.process","config":{"contract":{"name":"command"},"entrypoint":"entry.py"},"dependencies":{"environment":r("environment"),"artifact":r("command-source"),"sandbox":r("limits")}})
    ]);
    document["programs"]["mcp"] = json!({"kind":"tool","definition":{"name":"stdio-mcp","tool_sources":[r("tools")]},"call":{"id":"original-call","name":"local_echo","arguments":{"value":37}}});
    document["programs"]["command"] = json!({"kind":"tool","definition":{"name":"namespace-command","tool_packs":[r("command")]},"call":{"id":"original-command","name":"command","arguments":{"value":41}}});
    let release = publish_doc(&url, document).await;
    let stop = CancellationToken::new();
    let worker_kernel = kernel.clone();
    let worker_stop = stop.clone();
    let worker =
        tokio::spawn(async move { worker_kernel.run_worker(worker_stop, 2).await.unwrap() });
    for (program, needle) in [("mcp", "actual-result=37"), ("command", "41")] {
        post(&url,"/runs",json!({"run_id":program,"thread_id":program,"system":"process-sessions","release":release,"program":program})).await;
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let (status, value) = request(
                    &url,
                    reqwest::Method::GET,
                    &format!("/runs/{program}?view=result"),
                    Value::Null,
                )
                .await;
                assert_eq!(status, 200);
                if !value["status"].is_null() && value["status"] != "running" {
                    break value;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result["status"], "completed", "{result}");
        assert!(result.to_string().contains(needle), "{result}");
    }
    stop.cancel();
    worker.await.unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn surviving_pty_outlives_host_restart_and_reattaches_without_abandonment() {
    let state = tempfile::tempdir().unwrap();
    let kernel = host(state.path()).await;
    let (url, server) = serve(&kernel).await;
    let code = r#"import os,sys,time,threading
print('BOOT-READY', flush=True)
def ticker():
    i = 0
    while True:
        time.sleep(0.12)
        i += 1
        print(f'TICK-{i}', flush=True)
for line in sys.stdin:
    text = line.strip()
    if text == 'START_TICK':
        threading.Thread(target=ticker, daemon=True).start()
    print(f'ECHO:{text}', flush=True)
    if text == 'QUIT':
        break
"#;
    let mut doc = source(code, true);
    doc["modules"][3]["config"]["survive_host_restart"] = json!(true);
    let release = publish_doc(&url, doc).await;

    // Start a surviving PTY (`survive_host_restart: true`) AND an ephemeral PTY
    // (`survive_host_restart: false`) on the same Host before simulating a crash.
    let started = terminal(
        &url,
        &release,
        json!({"op":"start","command_id":"survive-restart"}),
    )
    .await;
    let id = started["session_id"].clone();
    until(&url, &release, &id, "BOOT-READY").await;

    let ephemeral = terminal(
        &url,
        &release,
        json!({"op":"start","command_id":"ephemeral-crash","survive_host_restart":false}),
    )
    .await;
    let ephemeral_id = ephemeral["session_id"].clone();
    until(&url, &release, &ephemeral_id, "BOOT-READY").await;

    let write_res = terminal(
        &url,
        &release,
        json!({"op":"write","session_id":id,"command_id":"cmd-before","input":"START_TICK\n"}),
    )
    .await;
    assert_eq!(write_res["receipt"]["state"], "committed");
    let before = until(&url, &release, &id, "ECHO:START_TICK").await;
    let cursor = before["stdout"]["next_cursor"].as_u64().unwrap();

    // Simulate an ungraceful Host crash/restart by dropping KernelHost and HTTP
    // server WITHOUT calling shutdown() or drain().
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    drop(kernel);

    // Observe the resident daemon while the Host is absent. A fixed TICK-1
    // may already have arrived in the acknowledgement snapshot on a slow CI
    // runner. Prove fresh downtime output by measuring cursor advancement
    // instead, then require the reopened Host to replay those exact bytes.
    let daemon = nofy_sandbox::DaemonClient::open_for_state_dir(state.path()).unwrap();
    let session_id = id.as_str().unwrap();
    let daemon_cursor = || {
        let live = daemon
            .session_list_if_running_sync()
            .unwrap()
            .expect("surviving PTY daemon disappeared");
        let surviving = live
            .iter()
            .find(|entry| entry.session_id == session_id)
            .expect("surviving PTY disappeared");
        assert_eq!(surviving.state, "running");
        surviving.stdout_cursor
    };
    let absent_cursor = daemon_cursor();
    tokio::time::timeout(Duration::from_secs(10), async {
        // Include more than a complete tick even if the first read splits a line.
        while daemon_cursor() < absent_cursor.saturating_add(24) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("surviving PTY did not emit output while Host was absent");
    let downtime = daemon
        .session_attach(session_id, cursor, 0, 65536, 0)
        .await
        .unwrap();
    assert_eq!(downtime.state, "running");
    assert_eq!(downtime.stdout.cursor, cursor);
    assert!(downtime.stdout.next_cursor > absent_cursor);
    let expected_end = downtime.stdout.next_cursor;
    let expected = String::from_utf8(downtime.stdout.data).unwrap();
    assert!(expected.contains("TICK-"), "downtime={expected:?}");
    drop(daemon);

    // Recreate a brand-new KernelHost on the exact same state directory.
    let reopened = host(state.path()).await;
    let (url2, server2) = serve(&reopened).await;

    // Ephemeral session must be marked abandoned AND cleaned up in nofy-proc-daemon
    // immediately on reopen so no orphan process or daemon slot leaks.
    let ephemeral_after = terminal(
        &url2,
        &release,
        json!({"op":"poll","session_id":ephemeral_id}),
    )
    .await;
    assert_eq!(ephemeral_after["state"], "abandoned", "{ephemeral_after}");
    assert_eq!(ephemeral_after["eof"], true, "{ephemeral_after}");
    let daemon_check = nofy_sandbox::DaemonClient::open_for_state_dir(state.path()).unwrap();
    let live_sessions = daemon_check
        .session_list_if_running_sync()
        .unwrap()
        .expect("daemon should still be alive for surviving PTY");
    assert!(
        !live_sessions.iter().any(|s| !s.survive_host_restart),
        "ephemeral session leaked in daemon after Host crash restart: {live_sessions:?}"
    );
    assert!(
        live_sessions
            .iter()
            .any(|s| s.session_id == id.as_str().unwrap() && s.survive_host_restart),
        "surviving PTY missing from daemon after restart: {live_sessions:?}"
    );

    // Reattach from the saved cursor: must still be "running" (never "abandoned")
    // and deliver output emitted during Host downtime.
    let mut gathered = String::new();
    let mut next_cursor = cursor;
    let mut final_view = Value::Null;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let view = terminal(
                &url2,
                &release,
                json!({"op":"poll","session_id":id,"after":next_cursor,"wait_ms":300}),
            )
            .await;
            assert_eq!(
                view["state"], "running",
                "surviving PTY was unexpectedly marked non-running after Host restart: {view}"
            );
            assert_eq!(view["eof"], false, "{view}");
            assert_eq!(view["stdout"]["cursor"], next_cursor, "{view}");
            let text = view["stdout"]["text"].as_str().unwrap();
            gathered.push_str(text);
            let reported_cursor = view["stdout"]["next_cursor"].as_u64().unwrap();
            assert_eq!(reported_cursor, next_cursor + text.len() as u64);
            next_cursor = reported_cursor;
            final_view = view;
            if next_cursor >= expected_end {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missed downtime ticks; gathered={gathered:?}, last={final_view}"));
    assert!(
        gathered.starts_with(&expected),
        "downtime={expected:?}, gathered={gathered:?}"
    );
    assert_eq!(final_view["inputs"]["cmd-before"]["state"], "committed");

    // Continue writing interactive commands to the reattached PTY after restart.
    let after_write = terminal(
        &url2,
        &release,
        json!({"op":"write","session_id":id,"command_id":"cmd-after","input":"ALIVE_AFTER_RESTART\n"}),
    )
    .await;
    assert_eq!(after_write["receipt"]["state"], "committed");
    until(&url2, &release, &id, "ECHO:ALIVE_AFTER_RESTART").await;

    // Cleanly close and verify terminal state.
    let closed = terminal(&url2, &release, json!({"op":"close","session_id":id})).await;
    assert_eq!(closed["state"], "closed");
    assert_eq!(closed["eof"], true);

    reopened.shutdown();
    reopened.loader().process_sessions.drain().await.unwrap();
    server2.abort();
}
