use super::*;
use crate::loader::test_links::file_symlink;
use crate::loader::{admission::LoaderAdmission, factories::*};
use nofy_agent_runtime::{admission::CommitAdmission, registry::*};
use nofy_test_support::canonical_tempdir;
use serde_json::{Value, json};

fn declaration(program: &Path, root: &Path) -> Value {
    json!({"executable":program,"paths":[{"path":root,"execute":true}]})
}

#[test]
fn local_environment_build_is_pure_for_both_execution_factories() {
    let private = canonical_tempdir().unwrap();
    let loader = Loader::open(private.path()).unwrap();
    let public = canonical_tempdir().unwrap();
    let helper = public.path().join("helper");
    std::fs::write(&helper, b"unused helper fixture").unwrap();
    loader.set_helper(&helper).unwrap();
    let absent = public.path().join("not-installed");
    let value = declaration(&absent.join("bin").join("runtime"), &absent);
    let environment = LocalEnvironmentFactory(loader.clone())
        .build(&value, &Default::default())
        .unwrap();
    let artifact = nofy_agent_runtime::artifact::ArtifactFactory
        .build(
            &json!({"bundle":{"schema_version":1,"files":{"main.py":"print('{}')"}}}),
            &Default::default(),
        )
        .unwrap();
    let single_sandbox = process_tree::Factory
        .build(&json!({"processes":"single"}), &Default::default())
        .unwrap();
    let single_deps: std::collections::BTreeMap<_, _> = [
        ("environment".into(), environment.clone()),
        ("artifact".into(), artifact.clone()),
        ("sandbox".into(), single_sandbox),
    ]
    .into();
    let tool = json!({"contract":{"name":"compute"},"entrypoint":"main.py"});
    assert!(matches!(
        ProcessToolFactory.build(&tool, &single_deps).unwrap(),
        ModuleInstance::ToolPack(_)
    ));
    let tree_sandbox = process_tree::Factory
        .build(
            &json!({"backend":"cgroup","cgroup_root":"/sys/fs/cgroup/not-installed/jobs"}),
            &Default::default(),
        )
        .unwrap();
    let tree_deps: std::collections::BTreeMap<_, _> = [
        ("environment".into(), environment),
        ("artifact".into(), artifact),
        ("sandbox".into(), tree_sandbox),
    ]
    .into();
    assert!(matches!(
        ProcessToolFactory.build(&tool, &tree_deps).unwrap(),
        ModuleInstance::ToolPack(_)
    ));
    for path in ["scratch", "images/trees", "artifacts/trees"] {
        assert_eq!(
            std::fs::read_dir(private.path().join("loader").join(path))
                .unwrap()
                .count(),
            0
        );
    }
    assert!(
        config(&value, private.path())
            .unwrap()
            .preflight(private.path())
            .is_err()
    );
}

#[test]
fn normalized_paths_and_explicit_execution_are_required_not_versions_or_hashes() {
    let private = canonical_tempdir().unwrap();
    let public = canonical_tempdir().unwrap();
    let program = public.path().join("runtime");
    std::fs::write(&program, b"runtime fixture").unwrap();
    let base = declaration(&program, public.path());
    config(&base, private.path())
        .unwrap()
        .preflight(private.path())
        .unwrap();
    for path in [
        "/",
        "/tmp",
        "/nofy/x",
        "/proc/self",
        "/sys",
        "/dev/null",
        "/run",
        "/usr/../lib",
        "/usr//lib",
        "relative",
    ] {
        let mut value = base.clone();
        value["paths"][0]["path"] = json!(path);
        assert!(config(&value, private.path()).is_err(), "{path}");
    }
    for extra in [
        json!({"path":public.path()}),
        json!({"path":public.path().join("lib")}),
    ] {
        let mut value = base.clone();
        value["paths"].as_array_mut().unwrap().push(extra);
        assert!(config(&value, private.path()).is_err());
    }
    let mut noexec = base.clone();
    noexec["paths"][0]["execute"] = json!(false);
    assert!(config(&noexec, private.path()).is_err());
    for field in ["version", "digest", "install"] {
        let mut value = base.clone();
        value[field] = json!("not-a-contract-field");
        assert!(config(&value, private.path()).is_err());
    }
    for env in [
        json!({"NOFY_DIRECTORY_PROJECT":"override"}),
        json!({"BAD=NAME":"value"}),
        json!({"9NAME":"value"}),
        json!({"NAME":"value\u{0}"}),
    ] {
        let mut value = base.clone();
        value["env"] = env;
        assert!(config(&value, private.path()).is_err());
    }
}

#[test]
fn dependency_files_may_change_and_need_no_installer_or_content_lock() {
    let private = canonical_tempdir().unwrap();
    let public = canonical_tempdir().unwrap();
    let dependency = public.path().join("user-package.py");
    std::fs::write(&dependency, b"first user-installed version").unwrap();
    let installed = canonical_tempdir().unwrap();
    let program = installed.path().join("runtime");
    std::fs::write(&program, b"runtime fixture").unwrap();
    let mut value = declaration(&program, installed.path());
    value["paths"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path":dependency}));
    let config = config(&value, private.path()).unwrap();
    config.preflight(private.path()).unwrap();
    let identity = nofy_agent_runtime::system::content_digest(&config).unwrap();
    std::fs::write(
        &dependency,
        b"updated independently by the user, no re-lock",
    )
    .unwrap();
    config.preflight(private.path()).unwrap();
    assert_eq!(
        identity,
        nofy_agent_runtime::system::content_digest(&config).unwrap()
    );
    std::fs::remove_file(&dependency).unwrap();
    assert!(config.preflight(private.path()).is_err());
}

#[test]
fn missing_environment_blocks_new_authority_not_receipts_and_inheritance_is_exact() {
    let private = canonical_tempdir().unwrap();
    let loader = Loader::open(private.path()).unwrap();
    let public = canonical_tempdir().unwrap();
    let absent = public.path().join("not-installed");
    let value = declaration(&absent.join("bin").join("runtime"), &absent);
    let mut module: ModuleDefinition = serde_json::from_value(json!({
        "reference":{"id":"local","version":"1"},"factory":FACTORY,"config":value}))
    .unwrap();
    let admission = LoaderAdmission::from_loader(&loader);
    let permit = admission.enter().unwrap();
    for kind in ["publication", "job"] {
        assert!(permit.validate(kind, &[&module]).is_err());
    }
    for kind in ["draft", "checkpoint", "child"] {
        permit.validate(kind, &[&module]).unwrap();
    }
    assert!(
        admission
            .permits_inherited(&[&module], "child", &[&module])
            .unwrap()
    );
    let parent = module.clone();
    module.config["prefix_args"] = json!(["a different environment"]);
    assert!(
        !admission
            .permits_inherited(&[&parent], "child", &[&module])
            .unwrap()
    );
}

#[test]
fn an_executable_symlink_cannot_escape_its_execution_roots() {
    let private = canonical_tempdir().unwrap();
    let public = canonical_tempdir().unwrap();
    let other = canonical_tempdir().unwrap();
    let program = public.path().join("program");
    let external = other.path().join("external");
    std::fs::write(&external, b"external runtime").unwrap();
    std::fs::write(&program, b"local runtime").unwrap();
    let value = declaration(&program, public.path());
    let config = config(&value, private.path()).unwrap();
    config.preflight(private.path()).unwrap();
    std::fs::remove_file(&program).unwrap();
    if !file_symlink(&external, &program) {
        return;
    }
    assert!(matches!(
        config.preflight(private.path()),
        Err(HostError::Invalid(ref message)) if message.contains("resolves outside its execution grants")
    ));
    std::fs::remove_file(&program).unwrap();
    let secret = private.path().join("secret");
    std::fs::write(&secret, b"not a runtime").unwrap();
    assert!(file_symlink(&secret, &program));
    assert!(config.preflight(private.path()).is_err());
}
