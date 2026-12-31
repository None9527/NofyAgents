use nofy_agent_project::*;
use nofy_protocol::{FileEncodingDto, JsonAny, JsonObject, PatchOp};
use serde_json::{Value, json};
use std::collections::BTreeMap;
fn no_pkg(_: &str, _: &str, _: &str) -> Result<repository::PackageView> {
    Err(Error::new("not_found", "no packages"))
}
fn kinds() -> FactoryKinds {
    [
        ("model.example".into(), "model".into()),
        ("prompt.static".into(), "prompt".into()),
        ("tool.rhai".into(), "tool_pack".into()),
        ("session_policy.rules".into(), "session_policy".into()),
    ]
    .into()
}
fn add(s: &mut Source, id: &str, factory: &str, slot: Option<&str>, config: Value) {
    let cfg = config.as_object().cloned().unwrap_or_default();
    patch(
        s,
        &[PatchOp::UpsertModule {
            module_id: id.into(),
            factory: factory.into(),
            config: Some(JsonObject(cfg)),
            dependencies: None,
            agent: Some("coder".into()),
            slot: slot.map(str::to_owned),
            replace_slot: None,
            when: None,
        }],
        &kinds(),
        no_pkg,
    )
    .unwrap();
}
fn complete_source() -> Source {
    let mut s = Source::empty("coder", "coder").unwrap();
    add(&mut s, "model", "model.example", Some("model"), json!({}));
    add(
        &mut s,
        "prompt",
        "prompt.static",
        Some("prompt"),
        json!({"text":"hello"}),
    );
    s
}
#[test]
fn edits_preserve_literal_data_and_recompute_dependency_versions() {
    let mut source = complete_source();
    let literal = json!({"$file":"/must/not/be/read"});
    let mut deps = BTreeMap::new();
    deps.insert("prompt".into(), JsonAny(json!("prompt")));
    let worker_cfg = json!({"source":"args","literal":literal,"huge":18446744073709551615u64})
        .as_object()
        .cloned()
        .unwrap();
    patch(
        &mut source,
        &[PatchOp::UpsertModule {
            module_id: "worker".into(),
            factory: "tool.rhai".into(),
            config: Some(JsonObject(worker_cfg)),
            dependencies: Some(deps),
            agent: Some("coder".into()),
            slot: Some("tools".into()),
            replace_slot: None,
            when: None,
        }],
        &kinds(),
        no_pkg,
    )
    .unwrap();
    let first = build(&source, &kinds()).unwrap()["document"].clone();
    let worker = first["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["reference"]["id"] == "worker")
        .unwrap();
    assert_eq!(worker["config"]["literal"], literal);
    assert_eq!(worker["config"]["huge"], json!(u64::MAX));
    let old = worker["reference"].clone();
    patch(
        &mut source,
        &[PatchOp::UpsertModule {
            module_id: "prompt".into(),
            factory: "prompt.static".into(),
            config: Some(JsonObject(
                json!({"text":"updated"}).as_object().cloned().unwrap(),
            )),
            dependencies: None,
            agent: None,
            slot: None,
            replace_slot: None,
            when: None,
        }],
        &kinds(),
        no_pkg,
    )
    .unwrap();
    let second = build(&source, &kinds()).unwrap()["document"].clone();
    let worker = second["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["reference"]["id"] == "worker")
        .unwrap();
    assert_ne!(worker["reference"], old);
    assert!(
        second["programs"]["coder"]["definition"]["tool_packs"]
            .as_array()
            .unwrap()
            .contains(&worker["reference"])
    );
    let before = source.digest().unwrap();
    assert_eq!(
        patch(
            &mut source,
            &[PatchOp::RemoveModule {
                module_id: "prompt".into(),
                agent: None,
                detach_only: None,
            }],
            &kinds(),
            no_pkg,
        )
        .unwrap_err()
        .code,
        "conflict"
    );
    assert_eq!(source.digest().unwrap(), before);
}
#[test]
fn source_binding_and_session_slot_are_explicit_and_pack_does_not_require_a_model() {
    let mut source = Source::empty("coder", "coder").unwrap();
    let cfg = json!({"$configure": {"base": {"$literal": {}}, "set": {}, "source_bindings": {"/source": "modules/policy.rhai"}}})
        .as_object()
        .cloned()
        .unwrap();
    patch(
        &mut source,
        &[
            PatchOp::PutFile {
                path: "modules/policy.rhai".into(),
                content: Some("#{decision: \"allow\"}".into()),
                encoding: Some(FileEncodingDto::Utf8),
                executable: None,
            },
            PatchOp::UpsertModule {
                module_id: "session".into(),
                factory: "session_policy.rules".into(),
                config: Some(JsonObject(cfg)),
                dependencies: None,
                agent: Some("coder".into()),
                slot: Some("session".into()),
                replace_slot: None,
                when: None,
            },
        ],
        &kinds(),
        no_pkg,
    )
    .unwrap();
    let doc = source.json("preset.json").unwrap();
    assert_eq!(
        doc["system"]["programs"]["coder"]["definition"]["schema_version"],
        2
    );
    assert_eq!(build(&source, &kinds()).unwrap_err().code, "incomplete");
    source
        .files
        .insert("binary.dat".into(), File::bytes(&[0, 255, 1, 2], true));
    source.refresh_manifest().unwrap();
    let bytes = pack(&source).unwrap();
    let reader = flate2::read::GzDecoder::new(bytes.as_slice());
    let mut archive = tar::Archive::new(reader);
    let mut files = BTreeMap::new();
    for entry in archive.entries().unwrap() {
        use std::io::Read;
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = vec![];
        entry.read_to_end(&mut bytes).unwrap();
        files.insert(name, (bytes, entry.header().mode().unwrap()));
    }
    assert_eq!(files["binary.dat"], (vec![0, 255, 1, 2], 0o755));
    assert!(!files.contains_key(".nofy-source.lock"));
    assert_eq!(pack(&source).unwrap(), bytes);
}
#[test]
fn local_compare_before_write_preserves_unlisted_files_and_rejects_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project");
    let source = Source::empty("coder", "coder").unwrap();
    write_directory(&path, &source, None).unwrap();
    std::fs::write(path.join("user.env"), b"unlisted").unwrap();
    let before = load_directory(&path).unwrap();
    let digest = before.digest().unwrap();
    let mut updated = before.clone();
    updated.files.insert("new.txt".into(), File::text("new"));
    updated.refresh_manifest().unwrap();
    write_directory(&path, &updated, Some(&digest)).unwrap();
    assert_eq!(std::fs::read(path.join("user.env")).unwrap(), b"unlisted");
    assert_eq!(
        write_directory(&path, &before, Some(&digest))
            .unwrap_err()
            .code,
        "conflict"
    );
    assert_eq!(
        load_directory(&path).unwrap().digest().unwrap(),
        updated.digest().unwrap()
    );
    #[cfg(unix)]
    {
        std::fs::remove_file(path.join("new.txt")).unwrap();
        std::os::unix::fs::symlink(path.join("user.env"), path.join("new.txt")).unwrap();
        assert!(load_directory(&path).is_err());
    }
    let mut bad = source.clone();
    bad.files.insert("../escape".into(), File::text("bad"));
    assert!(pack(&bad).is_err());
}
#[test]
fn managed_projects_lock_compare_and_reopen_without_replacing_conflicting_writers() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProjectStore::open(dir.path()).unwrap();
    let source = Source::empty("coder", "coder").unwrap();
    let initial = store.put("coder", None, source.clone()).unwrap();
    assert_eq!(initial.revision, "0");
    let a = store.clone();
    let b = store.clone();
    let change = |text: &str| {
        let mut source = source.clone();
        source.files.insert("notes.txt".into(), File::text(text));
        source.refresh_manifest().unwrap();
        source
    };
    let left = change("left");
    let right = change("right");
    let x = std::thread::spawn(move || a.put("coder", Some("0"), left));
    let y = std::thread::spawn(move || b.put("coder", Some("0"), right));
    let results = [x.join().unwrap(), y.join().unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let store = ProjectStore::open(dir.path()).unwrap();
    assert_eq!(store.get("coder").unwrap().revision, "1");
    assert!(store.put("coder", None, source).is_err());
}

#[test]
fn source_paths_cannot_overwrite_transaction_files_or_form_file_directory_collisions() {
    let source = Source::empty("coder", "coder").unwrap();
    for path in [".nofy-source.lock", ".nofy-source-transaction/before.json"] {
        let mut bad = source.clone();
        bad.files
            .insert(path.into(), File::text("cannot overwrite"));
        assert!(bad.validate().is_err());
    }
    let mut bad = source.clone();
    bad.files.insert("parent".into(), File::text("file"));
    bad.files.insert("parent/child".into(), File::text("child"));
    assert!(pack(&bad).is_err());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project");
    write_directory(&path, &source, None).unwrap();
    let journal = path.join(".nofy-source-transaction");
    std::fs::create_dir(&journal).unwrap();
    std::fs::write(
        journal.join("before.json"),
        serde_json::to_vec(&source).unwrap(),
    )
    .unwrap();
    assert_eq!(
        load_directory(&path).unwrap().digest().unwrap(),
        source.digest().unwrap()
    );
    assert!(!journal.exists());
}

#[test]
fn immutable_template_reads_do_not_create_writable_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("template");
    let source = Source::empty("coder", "coder").unwrap();
    write_directory(&path, &source, None).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let loaded = load_directory(&path).unwrap();
    assert_eq!(loaded.digest().unwrap(), source.digest().unwrap());
    assert!(!path.join(".nofy-source.lock").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn source_archive_preserves_invalid_module_json_and_non_utf8_program_bytes() {
    let mut source = Source::empty("coder", "coder").unwrap();
    source
        .files
        .insert("module.py".into(), File::bytes(&[255, 254, 0, 42], false));
    source
        .files
        .insert("module.json".into(), File::text("{broken module JSON"));
    source
        .files
        .insert("settings.json".into(), File::text("{unfinished settings"));
    let mut declaration = source.json("preset.json").unwrap();
    declaration["system"]["modules"] = json!([
        {"reference":{"$module":"code"},"factory":"resource.artifact","config":{"source":{"$file":"module.py"},"data":{"$json":{"path":"module.json"}}}}
    ]);
    source.put_json("preset.json", &declaration).unwrap();
    source.refresh_manifest().unwrap();
    let bytes = pack(&source).unwrap();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
    let mut found = std::collections::BTreeMap::new();
    for entry in archive.entries().unwrap() {
        use std::io::Read;
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = vec![];
        entry.read_to_end(&mut bytes).unwrap();
        found.insert(path, bytes);
    }
    assert_eq!(found["module.py"], vec![255, 254, 0, 42]);
    assert_eq!(found["module.json"], b"{broken module JSON");
    assert_eq!(found["settings.json"], b"{unfinished settings");
}
#[test]
fn omni_template_renders_in_rust_from_modules_repository_without_checked_in_frozen_blobs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../presets")
        .canonicalize()
        .unwrap();
    assert!(
        !root.join("coding").exists(),
        "legacy presets/coding directory must not exist"
    );
    assert!(
        !root.join("main-agent/.nofy-module-packages").exists(),
        "dev repo presets/main-agent must not check in frozen .nofy-module-packages blobs"
    );
    let registry = TemplateRegistry::open(&root).unwrap();
    assert!(!root.join("omni").exists());
    let index = registry.list().unwrap();
    assert_eq!(index["presets"].as_array().unwrap().len(), 1);
    assert_eq!(
        index["default"],
        json!({"id":"main-agent","version":"0.3.23"})
    );
    assert!(registry.get("omni", Some("0.1.0"), None).is_err());
    assert!(registry.get("main-agent", Some("0.2.0"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.0"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.12"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.13"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.14"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.16"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.17"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.18"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.19"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.20"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.21"), None).is_err());
    assert!(registry.get("main-agent", Some("0.3.22"), None).is_err());
    let canonical = registry.get("main-agent", Some("0.3.23"), None).unwrap();
    let declaration = canonical.json(&canonical.declaration).unwrap();
    assert_eq!(
        declaration["system"]["programs"]["main"]["definition"]["settings"]["recover_confirmed_length"],
        true
    );
    assert_eq!(
        declaration["system"]["programs"]["main"]["definition"]["settings"]["attached_tool_programs"],
        json!(["run_command"])
    );
    assert_eq!(
        declaration["system"]["programs"].as_object().unwrap().len(),
        1
    );
    assert_eq!(
        declaration["system"]["programs"]["main"]["definition"]["name"],
        "main-agent"
    );
    let mut source = registry
        .get("main-agent", Some("0.3.23"), Some("assistant"))
        .unwrap();
    nofy_agent_project::repository::verify_package_sources(&source).unwrap();
    source.settings_json = Some(
        json!({
            "model": "configured-model",
            "connection": {
                "base_url": "http://127.0.0.1:9000/v1/",
                "models": ["configured-model"],
                "header_credentials": {"authorization": {"reference": "MODEL_KEY", "prefix": "Bearer "}},
                "allow_insecure_http": true
            },
            "workspace_enabled": false,
            "command_enabled": false
        })
        .to_string(),
    );
    let value = build(&source, &FactoryKinds::new()).unwrap()["document"].clone();
    assert_eq!(
        value["programs"]["assistant"]["definition"]["name"],
        "assistant"
    );
    assert!(
        !value["modules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["reference"]["id"] == "command.command")
    );
    assert_eq!(
        value["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["reference"]["id"] == "provider.connection")
            .unwrap()["config"]["header_credentials"]["authorization"]["reference"],
        "MODEL_KEY"
    );
    assert!(pack(&source).is_ok());
    // Each enabled official provider resolves a native codec with a schema-only
    // artifact. A frozen package must not accidentally bundle script execution.
    for (profile, prefix, codec) in [
        ("chat_completions", "provider", "chat_completions_v2"),
        ("responses", "provider-responses", "responses_v2"),
        ("messages", "provider-messages", "messages_v3"),
    ] {
        let mut configured = source.clone();
        let mut settings: serde_json::Value =
            serde_json::from_str(configured.settings_json.as_ref().unwrap()).unwrap();
        settings["model_protocol"] = json!(profile);
        configured.settings_json = Some(settings.to_string());
        let document = build(&configured, &FactoryKinds::new()).unwrap()["document"].clone();
        let modules = document["modules"].as_array().unwrap();
        let context = modules
            .iter()
            .find(|m| m["reference"]["id"] == "compaction.policy")
            .unwrap();
        assert_eq!(context["config"]["native_policy"], "indexed_compaction_v2");
        assert!(context["config"].get("source").is_none());
        let protocol = modules
            .iter()
            .find(|m| m["reference"]["id"] == format!("{prefix}.protocol"))
            .unwrap();
        assert_eq!(protocol["config"]["source"]["kind"], "native");
        assert_eq!(protocol["config"]["native_codec"], codec);
        assert!(protocol["config"]["source"].get("entries").is_none());
        let artifact = modules
            .iter()
            .find(|m| m["reference"]["id"] == format!("{prefix}.artifact"))
            .unwrap();
        let files = artifact["config"]["bundle"]["files"].as_object().unwrap();
        assert_eq!(files.len(), 1);
        assert!(files.contains_key("parameters.schema.json"));
    }
}

#[test]
fn template_registry_rejects_drifted_module_digest_when_hydrating_from_modules_dir() {
    let dir = tempfile::tempdir().unwrap();
    let presets_dir = dir.path().join("presets");
    let modules_dir = dir.path().join("modules");
    std::fs::create_dir_all(presets_dir.join("sample")).unwrap();
    std::fs::create_dir_all(modules_dir.join("pkg")).unwrap();

    let pkg_module = json!({
        "format": "nofy.module-package/v1",
        "name": "demo-pkg",
        "version": "0.1.0",
        "parameters_schema": {"type": "object", "additionalProperties": false},
        "inputs": {},
        "modules": [{
            "reference": {"$module": "prompt"},
            "factory": "prompt.static",
            "config": {"text": "v1"}
        }],
        "exports": {"prompt": "prompt"}
    });
    std::fs::write(
        modules_dir.join("module-repository.json"),
        serde_json::to_vec_pretty(
            &json!({"format": "nofy.module-repository/v1", "packages": ["pkg"]}),
        )
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        modules_dir.join("pkg/module.json"),
        serde_json::to_vec_pretty(&pkg_module).unwrap(),
    )
    .unwrap();
    std::fs::write(
        modules_dir.join("pkg/source-files.json"),
        serde_json::to_vec_pretty(&json!(["module.json", "source-files.json"])).unwrap(),
    )
    .unwrap();
    let pkg_source = repository::load_package_directory(&modules_dir.join("pkg")).unwrap();
    let expected_digest = pkg_source.digest().unwrap();

    std::fs::write(
        presets_dir.join("index.json"),
        serde_json::to_vec_pretty(&json!({
            "format": "nofy.preset-registry/v1",
            "default": {"id": "sample", "version": "0.1.0"},
            "presets": [{"id": "sample", "version": "0.1.0", "path": "sample", "status": "source-template"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let preset_files = [
        "preset.json",
        "project.json",
        "settings.json",
        "source-files.json",
    ];
    std::fs::write(
        presets_dir.join("sample/project.json"),
        serde_json::to_vec_pretty(&json!({
            "format": "nofy.project/v1",
            "declaration": "preset.json",
            "settings": "settings.json"
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(presets_dir.join("sample/settings.json"), "{}\n").unwrap();
    std::fs::write(
        presets_dir.join("sample/source-files.json"),
        serde_json::to_vec_pretty(&json!(preset_files)).unwrap(),
    )
    .unwrap();
    std::fs::write(
        presets_dir.join("sample/preset.json"),
        serde_json::to_vec_pretty(&json!({
            "format": "nofy.preset/v1",
            "system": {
                "schema_version": 1,
                "name": "sample",
                "module_imports": {
                    "p": {
                        "repository": "nofy",
                        "name": "demo-pkg",
                        "version": "0.1.0",
                        "digest": expected_digest,
                        "parameters": {},
                        "bindings": {},
                        "exports": {"prompt": "prompt"},
                        "factories": {"prompt": "prompt.static"}
                    }
                },
                "modules": [],
                "programs": {}
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Matching digest resolves cleanly from sibling modules/.
    let registry = TemplateRegistry::open(&presets_dir).unwrap();
    let resolved = registry.get("sample", Some("0.1.0"), None).unwrap();
    repository::verify_package_sources(&resolved).unwrap();

    // Mutating modules/pkg without updating preset pin fails closed with digest mismatch.
    let mut drifted = pkg_module;
    drifted["modules"][0]["config"]["text"] = json!("v2-drifted");
    std::fs::write(
        modules_dir.join("pkg/module.json"),
        serde_json::to_vec_pretty(&drifted).unwrap(),
    )
    .unwrap();
    let err = registry.get("sample", Some("0.1.0"), None).unwrap_err();
    assert_eq!(err.code, "local_input");
    assert!(
        err.message.contains("expected preset pin"),
        "unexpected error: {}",
        err.message
    );
}

fn fresh_omni_preset() -> Source {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../presets")
        .canonicalize()
        .unwrap();
    TemplateRegistry::open(&root)
        .unwrap()
        .get("main-agent", Some("0.3.23"), Some("assistant"))
        .unwrap()
}
fn missing_paths(source: &Source) -> Vec<String> {
    inspect(source, &FactoryKinds::new()).unwrap()["missing_settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_fresh_preset_reports_every_setting_it_needs_at_once_not_the_first() {
    let source = fresh_omni_preset();
    let report = inspect(&source, &FactoryKinds::new()).unwrap();
    // The renderer still stops at the first gap, as it always did...
    assert_eq!(report["issue"]["message"], "missing setting /connection");
    // ...and the report carries the whole closure behind it, with what each is.
    let paths = missing_paths(&source);
    for needed in ["/connection", "/model"] {
        assert!(
            paths.iter().any(|p| p == needed),
            "{needed} not in {paths:?}"
        );
    }
    let connection = report["missing_settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["path"] == "/connection")
        .unwrap();
    assert_eq!(connection["type"], "object");
    assert!(!connection["description"].as_str().unwrap().is_empty());
}

#[test]
fn supplying_exactly_what_was_listed_completes_the_declaration() {
    let mut source = fresh_omni_preset();
    source.settings_json = Some(
        json!({
            "model": "m",
            "connection": {
                "base_url": "http://127.0.0.1:9000/v1/",
                "models": ["m"],
                "header_credentials": {"authorization": {"prefix": "Bearer ", "reference": "K"}}
            }
        })
        .to_string(),
    );
    let report = inspect(&source, &FactoryKinds::new()).unwrap();
    assert_eq!(report["status"], "complete", "{report}");
    assert!(report["missing_settings"].as_array().unwrap().is_empty());
}

#[test]
fn a_setting_only_a_switched_off_branch_reads_is_not_asked_for() {
    let mut source = fresh_omni_preset();
    // With command_enabled=false (default), /process_tree is not requested.
    let paths = missing_paths(&source);
    assert!(!paths.iter().any(|p| p == "/process_tree"), "{paths:?}");
    assert!(paths.iter().any(|p| p == "/connection"), "{paths:?}");
    // Enabling command_enabled (with default process_tree isolation) asks for /process_tree.
    source.settings_json = Some(json!({"command_enabled": true}).to_string());
    let enabled_paths = missing_paths(&source);
    assert!(
        enabled_paths.iter().any(|p| p == "/process_tree"),
        "{enabled_paths:?}"
    );
}

#[test]
fn a_complete_source_reports_no_missing_settings() {
    let report = inspect(&complete_source(), &kinds()).unwrap();
    assert_eq!(report["missing_settings"], json!([]));
}

#[test]
fn alternatives_that_are_all_missing_are_reported_as_any_of_not_as_two_demands() {
    let mut source = Source {
        files: BTreeMap::new(),
        declaration: "preset.json".into(),
        settings_json: None,
    };
    source
        .put_json(
            "preset.json",
            &json!({"format": "nofy.preset/v1", "system": {
                "name": "x", "schema_version": 1, "modules": [], "programs": {},
                "marker": {"$coalesce": [{"$setting": "/first"}, {"$setting": "/second"}]}
            }}),
        )
        .unwrap();
    source.refresh_manifest().unwrap();
    let report = inspect(&source, &FactoryKinds::new()).unwrap();
    let missing = report["missing_settings"].as_array().unwrap();
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert_eq!(missing[0]["any_of"], json!(["/first", "/second"]));
    // Supplying either one is enough.
    source.settings_json = Some(json!({"second": 1}).to_string());
    let after = inspect(&source, &FactoryKinds::new()).unwrap();
    assert!(
        after["missing_settings"].as_array().unwrap().is_empty(),
        "{after}"
    );
}

#[test]
fn the_report_says_whether_its_list_is_the_whole_closure() {
    // A fresh preset: the walk reaches a render that works, so the list is whole.
    let report = inspect(&fresh_omni_preset(), &FactoryKinds::new()).unwrap();
    assert_eq!(report["missing_settings_complete"], true, "{report}");
    // A complete source has nothing missing, trivially whole.
    assert_eq!(
        inspect(&complete_source(), &kinds()).unwrap()["missing_settings_complete"],
        true
    );
}

#[test]
fn omni_compaction_model_settings_defaults_inherits_compatible_fields_and_respects_overrides() {
    let render_compaction_settings = |extra: Value| -> Value {
        let mut source = fresh_omni_preset();
        let mut settings = json!({
            "model": "qwen4-35b-a3b",
            "connection": {
                "base_url": "http://127.0.0.1:30000/v1/",
                "models": ["qwen4-35b-a3b"],
                "header_credentials": {},
                "allow_insecure_http": true
            }
        });
        for (k, v) in extra.as_object().unwrap() {
            settings[k] = v.clone();
        }
        source.settings_json = Some(settings.to_string());
        let doc = build(&source, &FactoryKinds::new()).unwrap()["document"].clone();
        doc["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["reference"]["id"] == "compaction.policy")
            .expect("compaction.policy module")["config"]["parameters"]["model_settings"]
            .clone()
    };

    // 1. Out-of-the-box default uses context-compaction's 4096 cap (never 1024).
    let default_ms = render_compaction_settings(json!({}));
    assert_eq!(
        default_ms,
        json!({"max_output_tokens": 4096, "stream": true})
    );

    // 2. Inherits compatible main model_settings while filtering out tool/schema-only fields.
    let inherited_ms = render_compaction_settings(json!({
        "model_settings": {
            "max_output_tokens": 16384,
            "reasoning_effort": "low",
            "temperature": 0,
            "top_p": 0.9,
            "stream": false,
            "json_schema": {"type": "object"},
            "tool_choice": "required",
            "hosted_tools": [{"type": "web_search"}],
            "structured_output_retries": 2
        }
    }));
    assert_eq!(
        inherited_ms,
        json!({
            "max_output_tokens": 16384,
            "reasoning_effort": "low",
            "temperature": 0,
            "top_p": 0.9,
            "stream": false
        })
    );

    // 3. Explicit null in main model_settings preserves default 4096 instead of erasing it.
    let null_main_cap = render_compaction_settings(json!({
        "model_settings": {"max_output_tokens": null}
    }));
    assert_eq!(
        null_main_cap,
        json!({"max_output_tokens": 4096, "stream": true})
    );

    // 4. Explicit compaction_model_settings overrides inherited main model_settings.
    let overridden_ms = render_compaction_settings(json!({
        "model_settings": {
            "max_output_tokens": 16384,
            "reasoning_effort": "high",
            "temperature": 0.2
        },
        "compaction_model_settings": {
            "max_output_tokens": 6144,
            "reasoning_effort": null
        }
    }));
    assert_eq!(
        overridden_ms,
        json!({
            "max_output_tokens": 6144,
            "reasoning_effort": null,
            "temperature": 0.2,
            "stream": true
        })
    );
}

#[test]
fn omni_connection_allow_private_networks_defaults_off_and_passes_through_explicit_opt_in() {
    let schema = fresh_omni_preset().json("settings.schema.json").unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();

    let render_doc = |settings: Value| -> Value {
        assert!(
            validator.is_valid(&settings),
            "settings failed omni settings.schema.json: {:?}",
            validator
                .iter_errors(&settings)
                .map(|e| format!("{}: {e}", e.instance_path()))
                .collect::<Vec<_>>()
        );
        let mut source = fresh_omni_preset();
        source.settings_json = Some(settings.to_string());
        build(&source, &FactoryKinds::new()).unwrap()["document"].clone()
    };
    let find_module = |doc: &Value, id: &str| -> Value {
        doc["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["reference"]["id"] == id)
            .unwrap_or_else(|| panic!("missing module {id}"))
            .clone()
    };

    // 1. Omitted by default: preserves strict SSRF default without injecting the field.
    let default_doc = render_doc(json!({
        "model": "m",
        "connection": {
            "base_url": "https://api.example.invalid/v1/",
            "models": ["m"],
            "header_credentials": {}
        }
    }));
    let default_conn = find_module(&default_doc, "provider.connection");
    assert_eq!(default_conn["factory"], "resource.model_connection_v2");
    for field in [
        "timeout_ms",
        "headers_timeout_ms",
        "first_body_timeout_ms",
        "idle_timeout_ms",
        "connect_timeout_ms",
    ] {
        assert!(
            default_conn["config"].get(field).is_none(),
            "kernel owns the omitted defaults: {field}"
        );
    }
    assert!(
        default_conn["config"]
            .get("allow_private_networks")
            .is_none(),
        "unset allow_private_networks must remain absent: {}",
        default_conn["config"]
    );

    // 2. Explicit false validates and passes through cleanly.
    let explicit_false_doc = render_doc(json!({
        "model": "m",
        "connection": {
            "base_url": "https://api.example.invalid/v1/",
            "models": ["m"],
            "header_credentials": {},
            "allow_private_networks": false
        }
    }));
    assert_eq!(
        find_module(&explicit_false_doc, "provider.connection")["config"]["allow_private_networks"],
        json!(false)
    );

    // 3. Explicit true passes through for every wire protocol package.
    for (protocol, module_id) in [
        ("chat_completions", "provider.connection"),
        ("responses", "provider-responses.connection"),
        ("messages", "provider-messages.connection"),
    ] {
        let doc = render_doc(json!({
            "model_protocol": protocol,
            "model": "lan-model",
            "connection": {
                "base_url": "http://192.168.1.50:8000/v1/",
                "models": ["lan-model"],
                "header_credentials": {},
                "allow_insecure_http": true,
                "allow_private_networks": true,
                "timeout_ms": 900000,
                "connect_timeout_ms": 25000,
                "headers_timeout_ms": 420000,
                "first_body_timeout_ms": 420000,
                "idle_timeout_ms": 300000
            }
        }));
        let conn = find_module(&doc, module_id);
        assert_eq!(conn["config"]["timeout_ms"], json!(900000));
        assert_eq!(conn["config"]["connect_timeout_ms"], json!(25000));
        assert_eq!(conn["config"]["headers_timeout_ms"], json!(420000));
        assert_eq!(conn["config"]["first_body_timeout_ms"], json!(420000));
        assert_eq!(conn["config"]["idle_timeout_ms"], json!(300000));
        assert_eq!(conn["factory"], "resource.model_connection_v2");
        assert_eq!(conn["config"]["allow_private_networks"], json!(true));
        assert_eq!(conn["config"]["base_url"], "http://192.168.1.50:8000/v1/");
    }

    // 4. Explicit true passes through for model_supply.backup_connection as well.
    let supply_doc = render_doc(json!({
        "model": "primary-model",
        "connection": {
            "base_url": "https://api.example.invalid/v1/",
            "models": ["primary-model"],
            "header_credentials": {}
        },
        "model_supply": {
            "enabled": true,
            "backup_enabled": true,
            "backup_model": "lan-backup",
            "backup_connection_enabled": true,
            "backup_connection": {
                "base_url": "http://10.0.0.8:8000/v1/",
                "models": ["lan-backup"],
                "header_credentials": {},
                "allow_insecure_http": true,
                "allow_private_networks": true
            }
        }
    }));
    let backup_conn = find_module(&supply_doc, "supply.backup-connection");
    assert_eq!(backup_conn["factory"], "resource.model_connection_v2");
    assert_eq!(backup_conn["config"]["allow_private_networks"], json!(true));

    // 5. Invalid non-boolean type is rejected by both settings.schema.json and package validation.
    let invalid = json!({
        "model": "m",
        "connection": {
            "base_url": "http://192.168.1.50:8000/v1/",
            "models": ["m"],
            "allow_insecure_http": true,
            "allow_private_networks": "true"
        }
    });
    assert!(!validator.is_valid(&invalid));
    let mut bad_source = fresh_omni_preset();
    bad_source.settings_json = Some(invalid.to_string());
    assert!(build(&bad_source, &FactoryKinds::new()).is_err());
}

#[test]
fn main_agent_meters_by_default_and_preserves_explicit_budget_and_retry_limits() {
    let schema = fresh_omni_preset().json("settings.schema.json").unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();

    let render_quota_config = |extra: Value| -> Value {
        let mut settings = json!({
            "model": "m",
            "connection": {
                "base_url": "http://127.0.0.1:9000/v1/",
                "models": ["m"],
                "header_credentials": {},
                "allow_insecure_http": true
            }
        });
        for (k, v) in extra.as_object().unwrap() {
            settings[k] = v.clone();
        }
        assert!(
            validator.is_valid(&settings),
            "settings failed omni settings.schema.json: {:?}",
            validator
                .iter_errors(&settings)
                .map(|e| format!("{}: {e}", e.instance_path()))
                .collect::<Vec<_>>()
        );
        let mut source = fresh_omni_preset();
        source.settings_json = Some(settings.to_string());
        let doc = build(&source, &FactoryKinds::new()).unwrap()["document"].clone();
        doc["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["reference"]["id"] == "guardrails.quota")
            .expect("guardrails.quota module")["config"]
            .clone()
    };

    // 1. Technical transport retries stay bounded, but the default product only meters usage.
    let default_quota = render_quota_config(json!({}));
    assert_eq!(default_quota["legacy_retry_cap"], Value::Null);
    assert!(default_quota.get("legacy_retry_cap").is_some());
    assert_eq!(default_quota["limits"], json!({}));
    let explicit = render_quota_config(json!({
        "budget": {"max_model_calls": 64, "max_tool_calls": 128}
    }));
    assert_eq!(
        explicit["limits"],
        json!({"max_model_calls": 64, "max_tool_calls": 128})
    );
    let json_source_with_step_limit = |key: &str, value: Value| {
        let mut settings = json!({"model":"m", "connection":{"base_url":"https://example.invalid/v1","models":["m"],"header_credentials":{}}});
        settings[key] = value;
        settings
    };
    for key in ["max_steps", "child_max_steps", "assembly_max_steps"] {
        assert_eq!(schema["properties"][key]["default"], Value::Null);
        assert!(validator.is_valid(&json_source_with_step_limit(key, json!(8))));
        assert!(validator.is_valid(&json_source_with_step_limit(key, Value::Null)));
        assert!(!validator.is_valid(&json_source_with_step_limit(key, json!(0))));
    }

    // 2. A partial explicit cap remains explicit; the installed factory resolves defaults.
    let disabled_retry = render_quota_config(json!({
        "model_retry": {"max_attempts": 1}
    }));
    assert_eq!(
        disabled_retry["legacy_retry_cap"],
        json!({"max_attempts": 1})
    );

    // 3. Full custom override across allowed governance.budget bounds (0..=60000, 1..=5).
    let custom_retry = render_quota_config(json!({
        "model_retry": {
            "max_attempts": 5,
            "base_delay_ms": 0,
            "max_delay_ms": 60000
        }
    }));
    assert_eq!(
        custom_retry["legacy_retry_cap"],
        json!({
            "max_attempts": 5,
            "base_delay_ms": 0,
            "max_delay_ms": 60000
        })
    );

    // 4. Out-of-bounds or unknown fields fail both Omni schema and guardrails package schema.
    for invalid_retry in [
        json!({"max_attempts": 0}),
        json!({"max_attempts": 6}),
        json!({"base_delay_ms": 60001}),
        json!({"max_delay_ms": 60001}),
        json!({"unknown_field": true}),
    ] {
        let settings = json!({
            "model": "m",
            "connection": {
                "base_url": "http://127.0.0.1:9000/v1/",
                "models": ["m"],
                "header_credentials": {},
                "allow_insecure_http": true
            },
            "model_retry": invalid_retry
        });
        assert!(
            !validator.is_valid(&settings),
            "expected invalid retry to fail schema: {settings}"
        );
        let mut source = fresh_omni_preset();
        source.settings_json = Some(settings.to_string());
        assert!(
            build(&source, &FactoryKinds::new()).is_err(),
            "expected invalid retry to fail guardrails package validation: {settings}"
        );
    }

    // 5. Standalone main-agent/guardrails package exposes matching retry default schema.
    let guardrails_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/main-agent/guardrails");
    let pkg = repository::load_package_directory(&guardrails_dir).unwrap();
    let manifest = repository::PackageManifest::from_source(&pkg).unwrap();
    assert_eq!(
        manifest.parameters_schema["properties"]["retry"]["default"],
        Value::Null
    );
}
