//! Actual external workspace-files package, Loader composition and isolated file effects.
use super::*;

fn add_module(
    modules: &mut Vec<Value>,
    refs: &mut BTreeMap<String, Value>,
    id: &str,
    factory: &str,
    config: Value,
    deps: &[(&str, &str)],
) -> Value {
    let mut dep_map = serde_json::Map::new();
    for (slot, target_id) in deps {
        dep_map.insert((*slot).into(), refs[*target_id].clone());
    }
    let mut body = json!({
        "id": id,
        "factory": factory,
        "config": config,
    });
    if !dep_map.is_empty() {
        body["dependencies"] = Value::Object(dep_map);
    }
    let version = nofy_agent_runtime::system::content_digest(&body).unwrap();
    let reference = json!({"id": id, "version": version});
    let mut module = body;
    module.as_object_mut().unwrap().remove("id");
    module["reference"] = reference.clone();
    refs.insert(id.into(), reference.clone());
    modules.push(module);
    reference
}

async fn packed(
    repository: &crate::dependencies::Repository,
    image: &RuntimeImage,
    project: &Path,
) -> Value {
    packed_from(
        repository,
        image,
        project,
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../modules/workspace/files"
        )),
    )
    .await
}

async fn packed_from(
    repository: &crate::dependencies::Repository,
    image: &RuntimeImage,
    project: &Path,
    files_root: &Path,
) -> Value {
    let requirement = repository.requirement(image);
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(files_root.join("manifest.json")).unwrap())
            .unwrap();
    let files_py = std::fs::read_to_string(files_root.join("files.py")).unwrap();
    let workspace_py = std::fs::read_to_string(files_root.join("workspace.py")).unwrap();
    let manifest_raw = std::fs::read_to_string(files_root.join("manifest.json")).unwrap();

    let mut modules = Vec::new();
    let mut refs = BTreeMap::new();

    add_module(
        &mut modules,
        &mut refs,
        "provider",
        "resource.model_connection",
        json!({
            "base_url": "http://127.0.0.1:9/v1/",
            "allow_insecure_http": true,
            "models": ["isolated-file-check"],
            "header_credentials": {}
        }),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "protocol-code",
        "resource.artifact",
        json!({
            "bundle": {
                "schema_version": 1,
                "files": {
                    "common.rhai": include_str!("../../../../../../modules/models/chat-completions/common.rhai"),
                    "chat_completions.rhai": include_str!("../../../../../../modules/models/chat-completions/chat_completions.rhai"),
                    "parameters.schema.json": include_str!("../../../../../../modules/models/chat-completions/parameters.schema.json")
                }
            }
        }),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "protocol",
        "resource.model_protocol",
        json!({
            "source": {
                "kind": "artifact",
                "entries": ["common.rhai", "chat_completions.rhai"],
                "settings_schema": "parameters.schema.json"
            },
            "capabilities": {"streaming": true, "image_input": true, "structured_output": true},
            "limits": {"max_requests": 8}
        }),
        &[("artifact", "protocol-code")],
    );
    add_module(
        &mut modules,
        &mut refs,
        "model",
        "model.programmed",
        json!({"model": "isolated-file-check"}),
        &[("connection", "provider"), ("protocol", "protocol")],
    );
    add_module(
        &mut modules,
        &mut refs,
        "prompt",
        "prompt.static",
        json!({"text": "Workspace file verification agent."}),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "project-read",
        "resource.directory",
        json!({"path": project, "access": "read_only"}),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "project-write",
        "resource.directory",
        json!({"path": project, "access": "read_write"}),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "runtime",
        "resource.process_locked",
        json!({"manifest": requirement["manifest"]}),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "files-code",
        "resource.artifact",
        json!({
            "bundle": {
                "schema_version": 1,
                "files": {
                    "files.py": files_py,
                    "workspace.py": workspace_py,
                    "manifest.json": manifest_raw
                }
            }
        }),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "approval",
        "policy.approval",
        json!({}),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "write-approval",
        "policy.on_tools",
        json!({"tools": ["write_file", "edit_file", "make_directory"]}),
        &[("policy", "approval")],
    );
    add_module(
        &mut modules,
        &mut refs,
        "floor",
        "policy.tool_scope",
        json!({"allowed": ["read_file", "write_file", "edit_file", "make_directory", "list_files", "search_files"]}),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "ledger",
        "resource.budget",
        json!({}),
        &[],
    );
    add_module(
        &mut modules,
        &mut refs,
        "quota",
        "governance.budget",
        json!({"limits": {"max_steps": 64}}),
        &[("budget", "ledger")],
    );
    add_module(
        &mut modules,
        &mut refs,
        "file-sandbox",
        "resource.process_sandbox",
        json!({"processes": "single"}),
        &[],
    );
    for (id, tool_name, workspace_id) in [
        ("file-read", "read_file", "project-read"),
        ("file-write", "write_file", "project-write"),
        ("file-edit", "edit_file", "project-write"),
        ("directory-create", "make_directory", "project-write"),
        ("file-list", "list_files", "project-read"),
        ("file-search", "search_files", "project-read"),
    ] {
        add_module(
            &mut modules,
            &mut refs,
            id,
            "tool.process",
            manifest["tools"][tool_name].clone(),
            &[
                ("environment", "runtime"),
                ("artifact", "files-code"),
                ("sandbox", "file-sandbox"),
                ("workspace", workspace_id),
            ],
        );
    }

    json!({
        "format": "nofy.deployment/v1",
        "runtime_sources": [requirement["source"]],
        "system": {
            "schema_version": 1,
            "name": "workspace-files",
            "required_policies": [refs["floor"], refs["write-approval"]],
            "required_governance": [refs["quota"]],
            "modules": modules,
            "programs": {
                "chat": {
                    "kind": "agent",
                    "definition": {
                        "schema_version": 1,
                        "name": "workspace-files",
                        "model": refs["model"],
                        "prompt": refs["prompt"],
                        "tool_packs": [
                            refs["file-read"],
                            refs["file-write"],
                            refs["file-edit"],
                            refs["directory-create"],
                            refs["file-list"],
                            refs["file-search"]
                        ]
                    }
                }
            }
        }
    })
}

#[tokio::test]
async fn external_workspace_source_update_keeps_resource_versions_and_applies_and_rolls_back_without_kernel_restart()
 {
    let _serial = IMAGE_RUNS.lock().await;
    let image = image().await;
    let project = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let (kernel, server) = hosted(private.path()).await;
    let repository = crate::dependencies::Repository::new(kernel.loader()).await;
    let edited_source = tempfile::tempdir().unwrap();
    let original = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../modules/workspace/files"
    ));
    for name in ["files.py", "workspace.py", "manifest.json"] {
        std::fs::copy(original.join(name), edited_source.path().join(name)).unwrap();
    }
    std::fs::write(project.path().join("read.txt"), "unchanged project state").unwrap();
    let mut first = packed(&repository, &image, project.path()).await;
    let code = edited_source.path().join("files.py");
    let old = std::fs::read_to_string(&code).unwrap();
    let changed = old.replacen(
        "return {'path': args['path'], 'sha256':",
        "return {'edition': 'two', 'path': args['path'], 'sha256':",
        1,
    );
    assert_ne!(changed, old);
    std::fs::write(code, changed).unwrap();
    let mut next = packed_from(&repository, &image, project.path(), edited_source.path()).await;
    for id in [
        "project-read",
        "project-write",
        "ledger",
        "quota",
        "approval",
        "write-approval",
        "provider",
        "model",
    ] {
        assert_eq!(
            module(&first["system"], id),
            module(&next["system"], id),
            "unexpected version churn: {id}"
        );
    }
    for id in ["files-code", "file-read", "file-write"] {
        assert_ne!(
            module(&first["system"], id)["reference"],
            module(&next["system"], id)["reference"],
            "missing dependency version: {id}"
        );
    }
    add_file_entries(&mut first["system"]);
    add_file_entries(&mut next["system"]);
    let one = publish_doc(&server, first).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    let two = publish_doc(&server, next).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(one, two);
    let activate = json!({"mode":"activate","idempotency_key":"files-first","system":"workspace-files","source":{"release":one}});
    let receipt = post(&server, "/api/v1/releases/deploy", activate.clone()).await;
    assert_eq!(
        post(&server, "/api/v1/releases/deploy", activate).await,
        receipt
    );
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let worker_kernel = kernel.clone();
    let worker = tokio::spawn(async move { worker_kernel.run_worker(signal, 2).await.unwrap() });
    assert!(
        successful(
            &file_run(
                &server,
                &one,
                "files-release-one",
                "read_file",
                json!({"path":"read.txt"})
            )
            .await
        )["edition"]
            .is_null()
    );
    let diff = post(
        &server,
        "/api/v1/releases/check",
        json!({"mode":"plan","system":"workspace-files","source":{"release":two}}),
    )
    .await;
    assert!(
        !diff["diff"]["changes"].as_array().unwrap().is_empty(),
        "{diff}"
    );
    post(
        &server,
        "/api/v1/releases/deploy",
        json!({"mode":"activate","idempotency_key":"files-next","system":"workspace-files","source":{"release":two},"expected_revision":"1"}),
    )
    .await;
    assert_eq!(
        successful(
            &file_run(
                &server,
                &two,
                "files-release-two",
                "read_file",
                json!({"path":"read.txt"})
            )
            .await
        )["edition"],
        "two"
    );
    post(
        &server,
        "/api/v1/releases/deploy",
        json!({"mode":"activate","rollback":true,"idempotency_key":"files-rollback","system":"workspace-files","source":{"release":one},"expected_revision":"2"}),
    )
    .await;
    let active = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/releases?system=workspace-files",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(active.0, 200, "{}", active.1);
    assert_eq!(active.1["active"]["release"], one);
    assert_eq!(active.1["active"]["generation"], 3);
    assert!(
        successful(
            &file_run(
                &server,
                &one,
                "files-rolled-back",
                "read_file",
                json!({"path":"read.txt"})
            )
            .await
        )["edition"]
            .is_null()
    );
    assert_eq!(
        std::fs::read(project.path().join("read.txt")).unwrap(),
        b"unchanged project state"
    );
    stop.cancel();
    worker.await.unwrap();
}

fn module(source: &Value, id: &str) -> Value {
    source["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["reference"]["id"] == id)
        .unwrap()
        .clone()
}

fn add_file_entries(source: &mut Value) {
    for (name, id) in [
        ("read_file", "file-read"),
        ("write_file", "file-write"),
        ("edit_file", "file-edit"),
        ("make_directory", "directory-create"),
        ("list_files", "file-list"),
        ("search_files", "file-search"),
    ] {
        let reference = module(source, id)["reference"].clone();
        source["programs"][name] = json!({"kind":"tool",
            "definition":{"name":name,"tool_packs":[reference]},
            "call":{"id":name,"name":name,"arguments":{"path":"unused"}}});
    }
}

async fn file_run(server: &Serving, release: &str, id: &str, tool: &str, input: Value) -> Value {
    post(
        server,
        "/api/v1/runs",
        json!({"run_id":id,"thread_id":id,
        "system":"workspace-files","release":release,"program":tool,"parameters":input}),
    )
    .await;
    settled(server, id).await
}

async fn approve(server: &Serving, id: &str) -> Value {
    let (status, recovery) = request(
        server,
        reqwest::Method::GET,
        &format!("/api/v1/runs/{id}?view=recovery"),
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{recovery}");
    let approvals = recovery["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1, "{recovery}");
    let approval_id = approvals[0]["approval_id"].as_str().unwrap();
    assert_eq!(
        request(
            server,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{id}/control"),
            ADMIN,
            json!({"action": "approve", "approval_id": "apr_0000000000000000", "allow": true})
        )
        .await
        .0,
        404
    );
    post(
        server,
        &format!("/api/v1/runs/{id}/control"),
        json!({"action": "approve", "approval_id": approval_id, "allow": true, "continue_run": false}),
    )
    .await;
    let command = format!("resume-{id}");
    post(
        server,
        &format!("/api/v1/runs/{id}/control"),
        json!({"action": "resume", "idempotency_key": command}),
    )
    .await;
    let receipt = action_result(server, id, &command).await;
    assert!(receipt["error"].is_null(), "{receipt}");
    settled(server, id).await
}

fn successful(record: &Value) -> Value {
    assert_eq!(record["status"], "completed", "{record}");
    let value = output(record);
    assert_eq!(value["ok"], true, "{value}");
    value["result"].clone()
}

#[tokio::test]
async fn external_workspace_files_package_loads_and_runs_all_file_tools_with_durable_exact_approval()
 {
    let _serial = IMAGE_RUNS.lock().await;
    let image = image().await;
    let project = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let (kernel, server) = hosted(private.path()).await;
    let repository = crate::dependencies::Repository::new(kernel.loader()).await;
    std::fs::write(project.path().join("original.txt"), "原文\r\n").unwrap();
    let mut deployment = packed(&repository, &image, project.path()).await;
    assert_eq!(deployment["format"], "nofy.deployment/v1");
    assert!(deployment.get("runtime_images").is_none());
    assert_eq!(deployment["runtime_sources"].as_array().unwrap().len(), 1);
    assert_eq!(
        repository.requests(),
        0,
        "packing must not prepare dependencies"
    );
    let image_digest = image.manifest.digest().unwrap();
    assert!(matches!(
        kernel.loader().images.get(&image_digest),
        Err(nofy_agent_host::HostError::NotFound)
    ));
    assert_eq!(
        deployment["system"]["programs"].as_object().unwrap().len(),
        1
    );
    assert_eq!(deployment["system"]["programs"]["chat"]["kind"], "agent");
    // These diagnostic entry points reuse the exact packed modules/floor, not a
    // second preset or a separate filesystem implementation.
    add_file_entries(&mut deployment["system"]);
    let (status, preview) = validate_as(&server, VIEW, deployment.clone()).await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(
        repository.requests(),
        0,
        "preview must not prepare dependencies"
    );
    assert!(matches!(
        kernel.loader().images.get(&image_digest),
        Err(nofy_agent_host::HostError::NotFound)
    ));
    assert!(!project.path().join("created.txt").exists());
    let imported = publish_doc(&server, deployment.clone()).await;
    assert_eq!(
        repository.requests(),
        1,
        "import must rebuild an empty target cache from the locked origin"
    );
    assert_eq!(
        serde_json::to_value(kernel.loader().images.get(&image_digest).unwrap().manifest).unwrap(),
        serde_json::to_value(&image.manifest).unwrap()
    );
    let release = imported["release"].as_str().unwrap().to_owned();
    assert_eq!(publish_doc(&server, deployment).await["release"], release);
    assert_eq!(
        repository.requests(),
        1,
        "exact re-import must reuse the verified acquisition"
    );
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let worker_kernel = kernel.clone();
    let worker = tokio::spawn(async move { worker_kernel.run_worker(signal, 2).await.unwrap() });
    let original = file_run(
        &server,
        &release,
        "files-read",
        "read_file",
        json!({"path":"original.txt"}),
    )
    .await;
    assert_eq!(successful(&original)["text"], "原文\r\n");
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/files-read?view=recovery",
            VIEW,
            Value::Null
        )
        .await
        .1["approvals"],
        json!([])
    );
    let paused = file_run(
        &server,
        &release,
        "files-create",
        "write_file",
        json!({"path":"created.txt","content":"first\r\n"}),
    )
    .await;
    assert_eq!(paused["status"], "paused", "{paused}");
    assert!(!project.path().join("created.txt").exists());
    stop.cancel();
    worker.await.unwrap();
    drop(server);
    drop(kernel);
    let (kernel, server) = hosted(private.path()).await;
    let restored = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/runs/files-create?view=result",
        VIEW,
        Value::Null,
    )
    .await
    .1;
    assert_eq!(restored, paused);
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let worker_kernel = kernel.clone();
    let worker = tokio::spawn(async move { worker_kernel.run_worker(signal, 2).await.unwrap() });
    let created = successful(&approve(&server, "files-create").await);
    assert_eq!(
        std::fs::read(project.path().join("created.txt")).unwrap(),
        b"first\r\n"
    );
    let edited = file_run(
        &server,
        &release,
        "files-edit",
        "edit_file",
        json!({
        "path":"created.txt","expected_sha256":created["sha256"],
        "edits":[{"old_text":"first","new_text":"second","expected_count":1}]}),
    )
    .await;
    assert_eq!(edited["status"], "paused");
    successful(&approve(&server, "files-edit").await);
    assert_eq!(
        std::fs::read(project.path().join("created.txt")).unwrap(),
        b"second\r\n"
    );
    file_run(
        &server,
        &release,
        "files-stale",
        "write_file",
        json!({
        "path":"created.txt","expected_sha256":created["sha256"],"content":"must not overwrite"}),
    )
    .await;
    let conflict = output(&approve(&server, "files-stale").await);
    assert_eq!(conflict["ok"], false);
    assert_eq!(conflict["error"]["code"], "conflict");
    assert_eq!(conflict["error"]["effect"], "none");
    assert_eq!(
        std::fs::read(project.path().join("created.txt")).unwrap(),
        b"second\r\n"
    );
    let existing_create = file_run(
        &server,
        &release,
        "files-create-existing",
        "write_file",
        json!({"path":"created.txt","content":"must not overwrite existing without expected_sha256"}),
    )
    .await;
    assert_eq!(existing_create["status"], "paused", "{existing_create}");
    let create_conflict = output(&approve(&server, "files-create-existing").await);
    assert_eq!(create_conflict["ok"], false, "{create_conflict}");
    assert_eq!(
        create_conflict["error"]["code"], "conflict",
        "{create_conflict}"
    );
    assert_eq!(
        create_conflict["error"]["effect"], "none",
        "{create_conflict}"
    );
    assert_eq!(
        std::fs::read(project.path().join("created.txt")).unwrap(),
        b"second\r\n"
    );
    let directory = file_run(
        &server,
        &release,
        "files-mkdir",
        "make_directory",
        json!({"path":"nested/deeper"}),
    )
    .await;
    assert_eq!(directory["status"], "paused");
    successful(&approve(&server, "files-mkdir").await);
    assert!(project.path().join("nested/deeper").is_dir());
    let listed = file_run(
        &server,
        &release,
        "files-list",
        "list_files",
        json!({"path":"."}),
    )
    .await;
    assert!(
        successful(&listed)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "created.txt")
    );
    let searched = file_run(
        &server,
        &release,
        "files-search",
        "search_files",
        json!({"path":".","query":"second","file_glob":"*.txt"}),
    )
    .await;
    assert_eq!(successful(&searched)["items"][0]["path"], "created.txt");
    std::os::unix::fs::symlink(
        project.path().join("original.txt"),
        project.path().join("alias"),
    )
    .unwrap();
    let linked = file_run(
        &server,
        &release,
        "files-no-link",
        "read_file",
        json!({"path":"alias"}),
    )
    .await;
    assert_eq!(output(&linked)["ok"], false);
    assert_eq!(
        std::fs::read(project.path().join("original.txt")).unwrap(),
        "原文\r\n".as_bytes()
    );
    assert!(std::fs::read_dir(project.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".nofy-atomic-")
    }));
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/files-create?view=result",
            VIEW,
            Value::Null
        )
        .await
        .1["status"],
        "completed"
    );
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn cancelled_l2_edit_preserves_file_and_exactly_one_matching_budget_receipt() {
    use sha2::{Digest, Sha256};
    let _serial = IMAGE_RUNS.lock().await;
    let image = image().await;
    let private = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let package = tempfile::tempdir().unwrap();
    let original = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules/workspace/files");
    for name in ["workspace.py", "manifest.json"] {
        std::fs::copy(original.join(name), package.path().join(name)).unwrap();
    }
    // Two deterministic interruption points around the unmodified edit_file implementation.
    // A worker paused after publication never writes its usual stdout response.
    let script = std::fs::read_to_string(original.join("files.py")).unwrap();
    let (library, _) = script.rsplit_once("if __name__ == '__main__':").unwrap();
    let barrier = r#"
if __name__ == '__main__':
    import time
    edit = OPERATIONS['edit_file']
    def interrupted(ws, args, schema):
        root = Path(os.environ['NOFY_DIRECTORY_WORKSPACE'])
        after = (root / 'after').exists()
        if after:
            result = edit(ws, args, schema)
        (root / 'ready').touch()
        time.sleep(20)
        return result if after else edit(ws, args, schema)
    OPERATIONS['edit_file'] = interrupted
    main()
"#;
    std::fs::write(
        package.path().join("files.py"),
        format!("{library}{barrier}"),
    )
    .unwrap();
    let (kernel, server) = hosted(private.path()).await;
    let repository = crate::dependencies::Repository::new(kernel.loader()).await;
    let mut deployment = packed_from(&repository, &image, project.path(), package.path()).await;
    add_file_entries(&mut deployment["system"]);
    deployment["system"]["required_policies"]
        .as_array_mut()
        .unwrap()
        .retain(|p| p["id"] != "write-approval");
    let release = publish_doc(&server, deployment).await["release"].clone();
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let worker_kernel = kernel.clone();
    let worker = tokio::spawn(async move { worker_kernel.run_worker(signal, 2).await.unwrap() });
    let suite: Value = serde_json::from_str(include_str!(
        "../../../../../../benchmarks/suites/l2-long-horizon-coding.eval.json"
    ))
    .unwrap();
    let args: Value =
        serde_json::from_str(include_str!("../../../fixtures/l2-metrics-edit.json")).unwrap();
    let old = suite["cases"][0]["workspace"]["files"]["pkg/metrics.py"]
        .as_str()
        .unwrap();
    let before = args["expected_sha256"].as_str().unwrap();
    let after = "8c8d8f8fa68389efa48beb370b60d082324d99c721e8922acd4865811106dba1";
    assert_eq!(format!("{:x}", Sha256::digest(old)), before);
    std::fs::create_dir(project.path().join("pkg")).unwrap();
    let target = project.path().join("pkg/metrics.py");
    let db = rusqlite::Connection::open_with_flags(
        private.path().join("runtime.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    for (id, published) in [("edit-before", false), ("edit-after", true)] {
        std::fs::write(&target, old).unwrap();
        if published {
            std::fs::write(project.path().join("after"), b"").unwrap();
        }
        post(
            &server,
            "/api/v1/runs",
            json!({"run_id":id,"thread_id":id,"system":"workspace-files",
            "release":release,"program":"edit_file","parameters":args}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(20), async {
            while !project.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("isolated file worker reached its interruption point");
        let control = json!({"action":"cancel","idempotency_key":format!("cancel-{id}")});
        post(
            &server,
            &format!("/api/v1/runs/{id}/control"),
            control.clone(),
        )
        .await;
        assert_eq!(settled(&server, id).await["status"], "cancelled");
        post(&server, &format!("/api/v1/runs/{id}/control"), control).await;
        let digest = format!("{:x}", Sha256::digest(std::fs::read(&target).unwrap()));
        assert_eq!(digest, if published { after } else { before });
        let summary = kernel
            .store()
            .unwrap()
            .budget_page("", 64)
            .await
            .unwrap()
            .ledgers
            .into_iter()
            .find(|s| s.spec.scope.root_run_id == id)
            .unwrap();
        assert_eq!(summary.used.tool_calls, 1);
        assert_eq!(summary.reserved.tool_calls, 0);
        assert_eq!(summary.active_operations, 0);
        let (payload, settlements): (String, u32) = db.query_row(
            "SELECT o.payload,(SELECT count(*) FROM agent_runtime_budget_events e WHERE e.root_key=o.root_key
             AND json_extract(e.payload,'$.operation_id')=o.operation_key AND json_extract(e.payload,'$.kind')='settled')
             FROM agent_runtime_budget_operations o JOIN agent_runtime_budget_roots r ON r.key=o.root_key
             WHERE json_extract(r.payload,'$.spec.scope.root_run_id')=?1 AND json_extract(o.payload,'$.request.reserve.tool_calls')=1",
            [id], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
        let op: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(settlements, 1);
        assert_eq!(op["receipt"]["used"]["input_tokens"], 0);
        assert_eq!(op["receipt"]["used"]["output_tokens"], 0);
        let value = &op["receipt"]["value"];
        if published {
            assert_eq!(
                value.pointer("/Ok/value/result/previous_sha256").unwrap(),
                before
            );
            assert_eq!(
                value.pointer("/Ok/value/result/sha256").unwrap(),
                digest.as_str()
            );
        } else {
            assert_eq!(
                value.pointer("/Err/details/code").unwrap(),
                "cancelled_before_publish"
            );
        }
        std::fs::remove_file(project.path().join("ready")).unwrap();
    }
    stop.cancel();
    worker.await.unwrap();
}
