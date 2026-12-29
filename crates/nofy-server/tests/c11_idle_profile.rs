//! C11 isolated startup attribution. Not a production allocator policy.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use nofy_agent_host::{
    auth::{Authorizer, Scope},
    native,
};
use nofy_agent_runtime::credentials::EnvironmentCredentials;
use nofy_server::{ServerBuilder, WORKER_STACK_BYTES};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Instant};

fn snapshot(stage: &str, started: Instant) {
    // SAFETY: glibc provides a thread-safe read-only allocator diagnostic.
    // These counters are implementation-specific; do not treat them as
    // a complete inventory of all mapped or live memory.
    let heap = unsafe { libc::mallinfo2() };
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let resident: std::collections::BTreeMap<_, _> = status
        .lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            matches!(
                key,
                "VmRSS" | "VmHWM" | "VmSize" | "RssAnon" | "RssFile" | "RssShmem"
            )
            .then(|| {
                (
                    key,
                    rest.split_whitespace()
                        .next()
                        .unwrap()
                        .parse::<u64>()
                        .unwrap()
                        * 1024,
                )
            })
        })
        .collect();
    println!(
        "c11_idle {}",
        json!({
            "stage":stage,"elapsed_us":started.elapsed().as_micros() as u64,
            "resident_bytes":resident,
            "glibc_reported":{"arena":heap.arena,"allocated":heap.uordblks,
                "free_blocks":heap.fordblks,"mapped":heap.hblkhd}
        })
    );
}

#[test]
#[ignore = "manual isolated startup allocation profile; never applies allocator tuning to production"]
fn c11_idle_host_attribution() {
    let mode = std::env::var("NOFY_C11_IDLE_MODE").unwrap_or_else(|_| "full".into());
    assert!(matches!(
        mode.as_str(),
        "bare" | "presets" | "modules" | "full"
    ));
    std::thread::Builder::new()
        .name("c11-idle".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || {
            let begin = Instant::now();
            snapshot("before_runtime", begin);
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(nofy_tty_utils::runtime::capped_worker_threads().get())
                .thread_stack_size(WORKER_STACK_BYTES)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                snapshot("runtime_ready", begin);
                let dir = tempfile::tempdir().unwrap();
                let provider = Arc::new(
                    EnvironmentCredentials::new("c11-idle", "NOFY_C11_IDLE_FIXTURE_").unwrap(),
                );
                let registry = native::registry(provider.clone()).unwrap();
                snapshot("native_registry_ready", begin);
                let auth = Authorizer::new(vec![(
                    "c11-idle-fixture-000000000000000001".into(),
                    [Scope::Read].into(),
                )])
                .unwrap();
                let mut builder = ServerBuilder::new(dir.path().join("state"), auth)
                    .with_registry(registry)
                    .with_credential_provider(provider);
                let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
                if mode == "full" || mode == "presets" {
                    builder = builder.with_templates(root.join("presets"));
                }
                if mode == "full" || mode == "modules" {
                    builder = builder.with_module_directory("nofy", root.join("modules"));
                }
                let host = builder.build().await.unwrap();
                snapshot("host_built", begin);
                let _router = host.router();
                snapshot("router_ready", begin);
                // This is a diagnostic, not a proposed runtime trim call.
                // The allocator can only return unused pages; all Host and
                // router objects remain alive through the next snapshot.
                // SAFETY: glibc's process-global malloc_trim is thread-safe.
                let _ = unsafe { libc::malloc_trim(0) };
                snapshot("after_diagnostic_trim", begin);
                assert!(host.state_dir().is_dir());
                host.shutdown();
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[ignore = "manual validator retained-allocation attribution"]
fn c11_schema_validator_retention() {
    let begin = Instant::now();
    let mode = std::env::var("NOFY_C11_SCHEMA_MODE").unwrap_or_else(|_| "minimal".into());
    assert!(matches!(mode.as_str(), "minimal" | "native"));
    snapshot("schema_before", begin);
    let descriptors = if mode == "native" {
        let provider = Arc::new(
            EnvironmentCredentials::new("c11-schema", "NOFY_C11_SCHEMA_FIXTURE_").unwrap(),
        );
        let registry = native::registry(provider).unwrap();
        registry.descriptors()
    } else {
        Vec::new()
    };
    snapshot("schema_baseline", begin);
    let schemas: Vec<_> = if mode == "native" {
        let mut schemas = std::collections::BTreeMap::new();
        for descriptor in descriptors {
            for schema in [
                Some(descriptor.config_schema),
                descriptor.input_schema,
                descriptor.output_schema,
            ]
            .into_iter()
            .flatten()
            {
                schemas
                    .entry(serde_json::to_string(&schema).unwrap())
                    .or_insert(schema);
            }
        }
        schemas.into_values().take(32).collect()
    } else {
        (0..32)
            .map(|i| {
                json!({"type":"object","properties":{"value":{"type":"integer","minimum":i}},
                "required":["value"],"additionalProperties":false})
            })
            .collect()
    };
    assert!(!schemas.is_empty());
    let mut validators = Vec::new();
    for (i, schema) in schemas.iter().enumerate() {
        let validator = jsonschema::validator_for(schema).unwrap();
        if mode == "minimal" {
            assert!(validator.is_valid(&json!({"value":i})));
            assert!(!validator.is_valid(&json!({"value":"wrong"})));
        }
        validators.push(validator);
        if matches!(i + 1, 1 | 8 | 16 | 32) || i + 1 == schemas.len() {
            snapshot(&format!("validators_retained_{}", i + 1), begin);
        }
    }
    std::hint::black_box(&validators);
    drop(validators);
    snapshot("validators_dropped", begin);
    // SAFETY: diagnostic in independent Linux/GNU test process; no live
    // Host uses this as an allocator policy.
    let _ = unsafe { libc::malloc_trim(0) };
    snapshot("validators_dropped_trim", begin);
}
