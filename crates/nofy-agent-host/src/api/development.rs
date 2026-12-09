use super::*;

/// Public capability facts only. User paths, credential values and arbitrary
/// endpoints are never probed by discovery.
pub(super) fn capabilities(host: &KernelHost) -> Value {
    let abi = nofy_sandbox::landlock_abi();
    let platform_supported = nofy_sandbox::platform_supported();
    let has_authoring = host.has_extension("authoring");
    json!({
        "protocol": nofy_protocol::DEVELOPMENT_CAPABILITIES_PROTOCOL_V1,
        "contract_revision": nofy_protocol::CONTRACT_REVISION,
        "platform":{"os":std::env::consts::OS,"arch":std::env::consts::ARCH},
        "source_projects": has_authoring,
        "module_repositories": has_authoring,
        "worker_isolation":nofy_sandbox::worker_isolation_report(),
        "process_isolation":{"helper_configured":host.loader.helper_ready(),"landlock_abi":abi,
            "platform_supported":platform_supported,"landlock_requirement":3,
            "execution_ready":"requires_explicit_resource_configuration","direct_network":"denied"},
        "command_execution":{"factory":"tool.process","platform_supported":platform_supported,
            "sandbox_resource":"resource.process_sandbox",
            "backends":[
                {"backend":"cgroup","guarantees":"cgroup aggregate quotas and PID namespace teardown","prerequisite":"delegated cgroup v2 child root"},
                {"backend":"namespace","guarantees":"per-process CPU/address-space limits and PID namespace teardown","prerequisite":"user/PID/mount/network namespaces"}
            ],
            "cgroup_v2_mounted":nofy_sandbox::cgroup_v2_mounted(),
            "delegation":"requires_explicit_configuration","check":"Configure resource.process_sandbox with backend auto|cgroup|namespace; activation checks availability."},
        "input":{"interject":true,"steering":true,"follow_up":true,"user_tool":true,"delivery":"durable_safe_boundary","modes":["all","one_at_a_time"],"configuration":"Agent.settings.input_delivery"},
        "terminal":{"resource":"resource.process_session","tool":"tool.terminal","pty":platform_supported,"durable_input_receipts":true,"output":"bounded byte cursors","os_process_restart":"survives_when_enabled_else_abandoned"},
        "outbound_mcp":{"transports":["streamable_http","stdio"],"stdio_resource":"resource.mcp_stdio","source":"tool_source.mcp"},
        "process_network":{"default":"denied","namespace_proxy":platform_supported,"configuration":"resource.process_sandbox.network_proxy","enforcement":"isolated loopback namespace and checked daemon broker"},
        "session_branches":{"fork":true,"rewind":true,"tree":true,"effects":"preserved","budget":"independent operator-created root"},
        "child_agents":{"factory":"tool.skills","durable_child_recovery":true,"asynchronous":{"resource":"resource.agent_tasks","binding":"binding.agent_tasks","tool":"tool.agent_tasks","ownership":"parent invocation"},"messages":"tool.agent_messages"},
        "model_resilience":{"retry":"governance.budget.retry","length":"stage.length","repeat":"stage.repeat","recipe":"runtime.recipe","image_fallback":"model.image_fallback","fallback":"model.fallback","router":"model.router","hosted_tools":"explicit provider protocol settings.hosted_tools"},
        "context":{"factory":"context.programmed","persistent_sampling":true,"manual":"context-compaction package /compact input","overflow":"model.context_fallback"},
        "credentials":{"injection":"private_cli","values_exposed":false},
        "authorization":"Each operation is authorized by the kernel. Registered factory does not imply configured resources are ready."
    })
}
