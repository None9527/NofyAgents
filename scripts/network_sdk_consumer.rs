//! Compiled and executed by verify-native-sdk.py from an independent
//! downstream Cargo package with *only* network-storage and workflow.
use nofy_agent_runtime::{
    Error, Model, ModelRequest, ModelResponse, RunContext, RunInput, RunOutcome, StaticPrompt,
    compile::compile_agent,
    history::ExecutionHistoryReader,
    managed,
    network_storage::NetworkRuntimeCore,
    program::CompiledProgram,
    registry::{InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry},
    runtime_contract::{RuntimeAuthority, RuntimeHandle},
    supervisor::RunSupervisor,
};
use serde_json::json;
use std::{collections::BTreeMap, process::ExitCode, sync::Arc};

struct Respond;
#[async_trait::async_trait]
impl Model for Respond {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        Ok(ModelResponse {
            output: "downstream-native-network".into(),
            ..Default::default()
        })
    }
}

fn assemble() -> (ModuleRegistry, CompiledProgram) {
    let mut registry = ModuleRegistry::default();
    for (id, factory, instance) in [
        (
            "model",
            "downstream.model",
            ModuleInstance::Model(Arc::new(Respond)),
        ),
        (
            "prompt",
            "downstream.prompt",
            ModuleInstance::Prompt(Arc::new(StaticPrompt("system".into()))),
        ),
    ] {
        registry
            .register_factory(Arc::new(InstanceFactory::new(factory, "1", instance)))
            .unwrap();
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new(id, "1"),
                factory: factory.into(),
                config: json!({}),
                dependencies: BTreeMap::new(),
            })
            .unwrap();
    }
    let agent = compile_agent(serde_json::from_value(json!({"name":"downstream-network","model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"}})).unwrap(), &registry).unwrap();
    let program = CompiledProgram::for_agent(&agent).unwrap();
    (registry, program)
}

#[test]
fn downstream_assembles_agent_and_exposes_both_supervisor_types() {
    let (_, program) = assemble();
    assert_eq!(program.agent.name(), "downstream-network");
    fn accepts<A: RuntimeAuthority>(_: fn(A) -> RunSupervisor<A>) {}
    accepts::<NetworkRuntimeCore>(RunSupervisor::new);
    accepts::<RuntimeHandle>(RunSupervisor::new);
}

async fn execute<A: RuntimeAuthority>(authority: A, program: &CompiledProgram, prefix: &str) {
    let supervisor = RunSupervisor::new(authority);
    let out = supervisor
        .execute_program(
            program,
            RunInput::new("execute"),
            RunContext::new(format!("{prefix}-thread"), format!("{prefix}-run")),
        )
        .await
        .unwrap();
    let RunOutcome::Completed { output, .. } = out else {
        panic!("expected completed Agent")
    };
    assert_eq!(output, "downstream-native-network");
}

async fn real_backend(var: &str) {
    let url = std::env::var(var).expect("dedicated native runtime database URL");
    let core = NetworkRuntimeCore::connect(&url).await.unwrap();
    let (_, program) = assemble();
    let prefix = format!("downstream-{}", uuid::Uuid::new_v4());
    execute(core.clone(), &program, &format!("{prefix}-typed")).await;
    execute(
        RuntimeHandle::erase(core.clone()),
        &program,
        &format!("{prefix}-erased"),
    )
    .await;
    let reader = NetworkRuntimeCore::connect(&url).await.unwrap();
    for kind in ["typed", "erased"] {
        let record = reader
            .execution_record(&format!("{prefix}-{kind}-run"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, "completed");
        assert!(
            serde_json::to_string(&record)
                .unwrap()
                .contains("downstream-native-network")
        );
    }
}

// An independent Cargo package does not inherit the repository's test
// thread stack configuration. Exercise the two documented hosting modes
// directly; do not modify RUST_MIN_STACK, Tokio globals or production limits.
fn managed_backend(var: &'static str) {
    let code = managed::run(move || async move {
        assert_eq!(std::thread::current().name(), Some("nofy-sdk-main"));
        real_backend(var).await;
        ExitCode::SUCCESS
    });
    assert_eq!(code, ExitCode::SUCCESS);
}

fn embedded_backend(var: &'static str) {
    std::thread::Builder::new()
        .name("downstream-embedded".into())
        .stack_size(managed::STACK_BYTES)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move { real_backend(var).await });
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[ignore = "requires dedicated PostgreSQL native runtime database"]
fn postgres_downstream_supervisor() {
    managed_backend("NOFY_TEST_RUNTIME_POSTGRES_URL");
}

#[test]
#[ignore = "requires dedicated MySQL native runtime database"]
fn mysql_downstream_supervisor() {
    managed_backend("NOFY_TEST_RUNTIME_MYSQL_URL");
}

#[test]
#[ignore = "requires dedicated PostgreSQL native runtime database"]
fn postgres_embedded_supervisor() {
    embedded_backend("NOFY_TEST_RUNTIME_POSTGRES_URL");
}

#[test]
#[ignore = "requires dedicated MySQL native runtime database"]
fn mysql_embedded_supervisor() {
    embedded_backend("NOFY_TEST_RUNTIME_MYSQL_URL");
}
