#![allow(clippy::disallowed_methods)] // test fixture processes are killed or waited on by the test that spawns them
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
fn command(view: &Value, id: &str) -> Value {
    json!({
        "kind": "loader",
        "action": "collect",
        "payload": {
            "command_id": id,
            "expected_revision": view["revision"],
            "fingerprint": view["plan"]["fingerprint"],
            "after": view["plan"]["after"],
            "limit": view["plan"]["limit"]
        }
    })
}
async fn plan(server: &Serving) -> Value {
    let (status, value) = request(
        server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        json!({"kind": "loader", "action": "cache"}),
    )
    .await;
    assert_eq!(status, 200, "{value}");
    value
}
#[tokio::test]
async fn live_original_process_blocks_eviction_but_not_queries_or_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let (kernel, server, installed) = setup(&state).await;
    let view = plan(&server).await;
    let source = process::sleeping(&installed, 60000);
    let artifact_digest = serde_json::from_value::<nofy_agent_runtime::artifact::ArtifactBundle>(
        source["modules"][0]["config"]["bundle"].clone(),
    )
    .unwrap()
    .digest()
    .unwrap();
    let imported = publish_doc(&server, source).await;
    let worker_host = kernel.clone();
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(signal, 1).await.unwrap() });
    post(
        &server,
        "/api/v1/runs",
        run(imported["release"].as_str().unwrap(), "protected"),
    )
    .await;
    let pid = process::process_pid(&state).await;
    assert!(std::fs::metadata(format!("/proc/{pid}")).is_ok());
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            json!({"kind": "unload", "action": "plan", "params": {"objects": [{"kind": "artifact", "digest": artifact_digest}]}})
        )
        .await
        .0,
        503
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            json!({"kind": "loader", "action": "cache"})
        )
        .await
        .0,
        503
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/apply",
            ADMIN,
            command(&view, "while-running")
        )
        .await
        .0,
        503
    );
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            request(
                &server,
                reqwest::Method::GET,
                "/api/v1/runs/protected",
                VIEW,
                Value::Null
            )
        )
        .await
        .unwrap()
        .0,
        200
    );
    tokio::time::timeout(
        Duration::from_secs(2),
        post(
            &server,
            "/api/v1/runs/protected/control",
            json!({"action": "cancel", "idempotency_key": "cancel-during-gc"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(outcome(&server, "protected").await["status"], "cancelled");
    let after = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let result = request(
                &server,
                reqwest::Method::POST,
                "/api/v1/resources/inspect",
                VIEW,
                json!({"kind": "loader", "action": "cache"}),
            )
            .await;
            if result.0 == 200 {
                break result.1;
            }
            assert_eq!(result.0, 503, "{}", result.1);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/apply",
            command(&after, "after-cancel")
        )
        .await["state"],
        "complete"
    );
    stop.cancel();
    worker.await.unwrap();
}
#[tokio::test]
async fn cache_eviction_preserves_persistent_dependencies_releases_and_successful_effects() {
    let image = tokio::task::spawn_blocking(sources::image).await.unwrap();
    let digest = image.manifest.digest().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let kernel = host(&state, Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let bundle = json!({"schema_version":1,"files":{"main.sh":"IFS= read -r line || :\nn=${line#'{\"n\":'}\nn=${n%'}'}\nprintf '{\"result\":%s,\"pid\":%s}' \"$((n*2))\" \"$$\"\n"}});
    let artifact = post(
        &server,
        "/api/v1/resources/apply",
        json!({"kind": "artifacts", "payload": bundle.clone()}),
    )
    .await;
    let mut source = document(&Value::Null, json!({"digest":artifact["digest"]}));
    source["modules"][1]["factory"] = json!("resource.process_locked");
    source["modules"][1]["config"] = json!({"image":digest});
    source["modules"][2]["config"]["entrypoint"] = json!("main.sh");
    post(
        &server,
        "/api/v1/resources/apply",
        json!({"kind": "images", "payload": &image}),
    )
    .await;
    let publication = publish_doc(&server, deployment_doc(source)).await;
    let release = publication["release"].as_str().unwrap();
    let worker_host = kernel.clone();
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(signal, 1).await.unwrap() });
    post(&server, "/api/v1/runs", run(release, "before-gc")).await;
    let before = outcome(&server, "before-gc").await;
    assert_eq!(output(&before)["result"], 14, "{before}");
    let view = plan(&server).await;
    assert_eq!(view["plan"]["entries"].as_array().unwrap().len(), 2);
    let page = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        json!({"kind": "loader", "action": "cache", "limit": 1}),
    )
    .await
    .1;
    assert!(page["plan"]["next"].is_string());
    let next = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        json!({"kind": "loader", "action": "cache", "limit": 1, "after": page["plan"]["next"]}),
    )
    .await
    .1;
    assert_ne!(
        page["plan"]["entries"][0]["kind"],
        next["plan"]["entries"][0]["kind"]
    );
    let request_body = command(&view, "evict");
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/apply",
            VIEW,
            request_body.clone()
        )
        .await
        .0,
        403
    );
    let mut wrong = request_body.clone();
    wrong["payload"]["fingerprint"] = json!("0".repeat(64));
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/apply",
            ADMIN,
            wrong
        )
        .await
        .0,
        409
    );
    let receipt = post(&server, "/api/v1/resources/apply", request_body.clone()).await;
    assert_eq!(receipt["state"], "complete");
    assert!(
        plan(&server).await["plan"]["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        kernel
            .loader()
            .artifacts
            .get(artifact["digest"].as_str().unwrap())
            .unwrap()
            .files,
        serde_json::from_value::<nofy_agent_runtime::artifact::ArtifactBundle>(bundle)
            .unwrap()
            .files
    );
    assert_eq!(
        kernel
            .loader()
            .images
            .get(&digest)
            .unwrap()
            .manifest
            .digest()
            .unwrap(),
        digest
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            &format!("/api/v1/releases/{release}?view=bundle"),
            VIEW,
            Value::Null
        )
        .await
        .1,
        publication["bundle"]
    );
    post(&server, "/api/v1/runs", run(release, "before-gc")).await;
    assert_eq!(
        outcome(&server, "before-gc").await["outcome"],
        before["outcome"]
    );
    assert!(
        plan(&server).await["plan"]["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    post(&server, "/api/v1/runs", run(release, "after-gc")).await;
    assert_eq!(output(&outcome(&server, "after-gc").await)["result"], 14);
    assert_eq!(
        plan(&server).await["plan"]["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        post(&server, "/api/v1/resources/apply", request_body).await,
        receipt
    );
    assert_eq!(
        plan(&server).await["plan"]["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            json!({"kind": "loader", "action": "cache", "id": "1"})
        )
        .await
        .1,
        receipt
    );
    stop.cancel();
    worker.await.unwrap();
}

#[cfg(target_arch = "x86_64")]
#[tokio::test]
async fn real_helper_cannot_release_its_own_lease_and_preserves_it_across_second_exec() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let kernel = host(&state, Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let scratch = tempfile::tempdir_in(state.join("loader/scratch")).unwrap();
    let mut runtime_roots = ["/usr/lib", "/usr/local/lib", "/lib", "/lib64"]
        .into_iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect::<Vec<_>>();
    let python = std::fs::canonicalize("/usr/bin/python3").unwrap();
    runtime_roots.push(python.clone());
    let read_only = ["/etc/ld.so.cache"]
        .into_iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect::<Vec<_>>();
    let profile = json!({"scratch":scratch.path(),"scratch_files":[],"read_only":read_only,"runtime_roots":runtime_roots,"private_root":&state,"parent_pid":std::process::id(),"cpu_seconds":10,
        "cache_lease":state.join("loader/lifecycle/lease.lock")});
    let script = r#"import os,sys,ctypes,errno,json
libc=ctypes.CDLL(None,use_errno=True)
descriptors=[]
for fd in range(3,64):
    try: os.fstat(fd); descriptors.append(fd)
    except OSError: pass
lease=[fd for fd in descriptors if (os.fstat(fd).st_dev,os.fstat(fd).st_ino)==(int(sys.argv[1]),int(sys.argv[2]))]
assert len(lease)==1,descriptors
fd=lease[0]
def denied(number,*args):
    ctypes.set_errno(0)
    result=libc.syscall(ctypes.c_long(number),*(ctypes.c_long(a) for a in args))
    assert result==-1 and ctypes.get_errno()==errno.EPERM,(number,result,ctypes.get_errno())
for high in [0,1<<32]:
    denied(3,fd|high)
    denied(32,fd|high)
    denied(33,fd|high,60)
    denied(292,fd|high,60,0)
    denied(33,0,fd|high)
    denied(292,0,fd|high,0)
    denied(73,fd|high,8)
    denied(72,fd|high,2,1)
    denied(16,fd|high,0x5451,0)
    denied(190,fd|high,0,0,0,0)
    denied(199,fd|high,0)
denied(436,fd,fd,0)
for number in [188,189,197,198,452,463,466]:
    denied(number,0,0,0,0,0,0)
os.execv('/usr/bin/python3',['python3','-I','-c',f'import os,sys,json;os.fstat({fd});print(json.dumps({{"lease_fd":{fd}}}),flush=True);sys.stdin.read(1)'])
"#;
    let before = plan(&server).await;
    // No parent-side shared lease exists here. Only the actual confined helper
    // holds it, so an early unlock would make maintenance incorrectly succeed.
    let mut std_command =
        std::process::Command::new(nofy_sandbox::locate_daemon_binary().expect("nofy-proc-daemon"));
    let profile_arg = nofy_sandbox::isolation::attach_profile_fd(
        &mut std_command,
        profile.to_string().as_bytes(),
    )
    .unwrap();
    std_command
        .arg(nofy_sandbox::isolation::WORKER_ARG)
        .arg(profile_arg)
        .arg(&python)
        .args(["-I", "-S", "-c", script])
        .arg({
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(state.join("loader/lifecycle/lease.lock"))
                .unwrap()
                .dev()
                .to_string()
        })
        .arg({
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(state.join("loader/lifecycle/lease.lock"))
                .unwrap()
                .ino()
                .to_string()
        });
    let mut child = tokio::process::Command::from(std_command)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let line = tokio::time::timeout(Duration::from_secs(15), lines.next_line())
        .await
        .unwrap()
        .unwrap();
    if line.is_none() {
        use tokio::io::AsyncReadExt;
        let mut error = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut error)
            .await
            .unwrap();
        panic!("helper exited before lease assertion: {error}");
    }
    let ready: Value = serde_json::from_str(&line.unwrap()).unwrap();
    assert!(ready["lease_fd"].as_u64().unwrap() >= 3);
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            json!({"kind": "loader", "action": "cache"})
        )
        .await
        .0,
        503
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/apply",
            ADMIN,
            command(&before, "during-helper")
        )
        .await
        .0,
        503
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/releases?view=publications",
            VIEW,
            Value::Null
        )
        .await
        .0,
        200
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            json!({"kind": "loader", "action": "cache", "id": "1"})
        )
        .await
        .0,
        404
    );
    child.stdin.as_mut().unwrap().write_all(b"x").await.unwrap();
    assert!(child.wait().await.unwrap().success());
    let view = plan(&server).await;
    let receipt = post(
        &server,
        "/api/v1/resources/apply",
        command(&view, "after-helper"),
    )
    .await;
    assert_eq!(receipt["state"], "complete");
    assert!(!scratch.path().exists());
}
