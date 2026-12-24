//! Unit tests for unified `resource.process_sandbox` validation, admission
//! inheritance, and malformed cgroup journal handling via `nofy-proc-daemon`.
use super::*;
use serde_json::json;
use std::fs;

#[test]
fn resource_validation_and_inherited_authority_are_pure_and_exact() {
    use nofy_agent_runtime::admission::CommitAdmission;
    let directory = tempfile::tempdir().unwrap();
    let loader = Loader::open(directory.path()).unwrap();
    let factory = Factory;

    // Unified single-process, namespace, and cgroup forms all validate purely.
    for ok_cfg in [
        json!({"processes": "single"}),
        json!({"backend": "namespace", "cpu_seconds": 60}),
        json!({"backend": "auto"}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/absent-delegation/jobs"}),
    ] {
        assert!(
            factory.build(&ok_cfg, &Default::default()).is_ok(),
            "{ok_cfg}"
        );
    }

    let valid = json!({
        "backend": "cgroup",
        "cgroup_root": "/sys/fs/cgroup/absent-delegation/jobs"
    });
    let ModuleInstance::Resource(resource) = factory.build(&valid, &Default::default()).unwrap()
    else {
        panic!("resource")
    };
    let config = resource.get::<ProcessSandboxConfig>().unwrap();
    assert_eq!(config.resolved_backend(), ResolvedBackend::Cgroup);
    assert_eq!(config.cgroup_config().unwrap().limits, Limits::default());
    assert!(config.preflight().is_err());

    for value in [
        json!({"backend": "cgroup"}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup"}),
        json!({"backend": "cgroup", "cgroup_root": "/tmp/not-a-cgroup"}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a/../jobs"}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a//jobs"}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a/", "unknown": 1}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a", "limits": {"max_processes": 3}}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a", "limits": {"max_memory_bytes": 1}}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a", "limits": {"cpu_percent": 801}}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a", "limits": {"max_processes": true}}),
        json!({"backend": "cgroup", "cgroup_root": "/sys/fs/cgroup/a", "limits": {"unknown": 1}}),
        json!({"processes": "single", "cgroup_root": "/sys/fs/cgroup/a/jobs"}),
        json!({"backend": "namespace", "cgroup_root": "/sys/fs/cgroup/a/jobs"}),
    ] {
        assert!(
            factory.build(&value, &Default::default()).is_err(),
            "{value}"
        );
    }

    let module = ModuleDefinition {
        reference: ModuleRef::new("sandbox", "1"),
        factory: FACTORY.into(),
        config: valid,
        dependencies: Default::default(),
    };
    let admission = admission::LoaderAdmission::from_loader(&loader);
    assert!(
        admission
            .permits_inherited(&[&module], "child", &[&module])
            .unwrap()
    );
    let mut upgrade = module.clone();
    upgrade.config["limits"] = json!({"max_processes": 64});
    assert!(
        !admission
            .permits_inherited(&[&module], "child", &[&upgrade])
            .unwrap()
    );
    let permit = admission.enter().unwrap();
    assert!(permit.validate("publication", &[&module]).is_err());
    assert!(permit.validate("job", &[&module]).is_err());
    assert!(permit.validate("owner", &[&module]).is_ok());
    assert!(permit.validate("checkpoint", &[&module]).is_ok());
}

#[cfg(unix)]
#[test]
fn malformed_active_lock_is_not_treated_as_a_live_owner_and_missing_intent_is_recoverable() {
    if !nofy_sandbox::platform_supported() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let private = directory.path().join("journal");
    let manager = Manager::open(&private).unwrap();
    let unfinished = private.join("job-unfinished");
    fs::create_dir(&unfinished).unwrap();
    manager.recover().unwrap();
    assert!(!unfinished.exists());
    let malformed = private.join("job-invalid");
    fs::create_dir(&malformed).unwrap();
    let user_file = directory.path().join("untouched");
    fs::write(&user_file, b"preserve").unwrap();
    std::os::unix::fs::symlink(&user_file, malformed.join("active.lock")).unwrap();
    assert!(manager.recover().is_err());
    assert_eq!(fs::read(&user_file).unwrap(), b"preserve");
    assert_eq!(manager.pending().unwrap(), 1);
    assert_eq!(Manager::open(&private).unwrap().pending().unwrap(), 1);
}
