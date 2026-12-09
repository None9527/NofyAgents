use super::*;
use nofy_agent_project::Source;

pub(crate) fn preset_guide(id: &str, source: &Source) -> Result<Value> {
    let project = source.json("project.json")?;
    let schema_path = project
        .get("settings_schema")
        .and_then(Value::as_str)
        .unwrap_or("settings.schema.json");
    let settings_schema = if source.files.contains_key(schema_path) {
        source.json(schema_path)?
    } else {
        json!({"type":"object"})
    };
    let settings_path = project
        .get("settings")
        .and_then(Value::as_str)
        .unwrap_or("settings.json");
    let settings = if let Some(text) = &source.settings_json {
        serde_json::from_str(text)?
    } else if source.files.contains_key(settings_path) {
        source.json(settings_path)?
    } else {
        json!({})
    };
    let mut guide = base(
        "preset",
        id,
        "Instantiate a declared preset, configure its public settings, then inspect, compose modules, build and run. No framework implementation source is needed.",
    );
    set_field(
        &mut guide,
        "availability",
        json!({"status":"installed","reason":"The current template registry supplied this source preset."}),
    );
    set_field(
        &mut guide,
        "bindings",
        bootstrap().get("bindings").cloned().unwrap_or(Value::Null),
    );
    set_field(
        &mut guide,
        "required_parameters",
        settings_schema
            .get("required")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    set_field(
        &mut guide,
        "prerequisites",
        json!([{"id":"credentials","status":"user_provisioned","rule":"Use credential references in the connection. Inject actual values through the private credential CLI."},{"id":"runtime","status":"requires_configuration","rule":"Select actual runtime paths and execution capabilities; query factory guides. A preset default is not proof the Host can execute it."}]),
    );
    let target = json!({"kind":"project","project_id":{"$input":"agent"}});
    set_field(
        &mut guide,
        "steps",
        json!([
            step(
                "create",
                "agent.create",
                json!({"agent":{"$input":"agent"},"preset":id,"preset_version":{"$input":"preset_version"}}),
                "Create the managed source and capture refs.source_revision."
            ),
            step(
                "configure",
                "agent.configure",
                json!({"agent":{"$input":"agent"},"target":{"kind":"project","project_id":{"$input":"agent"},"expected_revision":{"$result":"create","pointer":"/refs/source_revision"}},"settings":{"$input":"settings"}}),
                "Supply required settings and explicit environment configuration; retain returned revision."
            ),
            step(
                "inspect",
                "agent.inspect",
                json!({"agent":{"$input":"agent"},"target":target}),
                "Resolve missing slots and inspect issues. Read data.inspection.status."
            ),
            step(
                "build",
                "agent.build",
                json!({"agent":{"$input":"agent"},"target":target}),
                "Capture data.system and data.programs. deployment_json is rendered data, not proof of execution."
            ),
            step(
                "plan",
                "agent.plan",
                json!({"agent":{"$input":"agent"},"target":target}),
                "Read candidate changes and expected_generation before activation."
            ),
            step(
                "apply",
                "agent.apply",
                json!({"agent":{"$input":"agent"},"target":target,"system":{"$result":"build","pointer":"/data/system"},"expected_generation":{"$result":"plan","pointer":"/data/expected_generation"},"command_id":{"$input":"unique_command_id"}}),
                "Capture refs.release and refs.generation after all completed stages."
            ),
            json!({"id":"run","operation":"run.start","tool":"nofy_run_start","native_json_field":"request_json","native_json_body":{"run_id":{"$input":"new_run_id"},"thread_id":{"$input":"thread_id"},"system":{"$result":"build","pointer":"/data/system"},"release":{"$result":"apply","pointer":"/refs/release"},"program":{"$result":"build","pointer":"/data/programs/0"},"input":{"text":{"$input":"task"},"attachments":[]}},"expected_outcome":"Serialize the resolved native body into request_json and submit it once."}),
            step(
                "result",
                "run.inspect",
                json!({"run_id":{"$input":"new_run_id"}}),
                "While queued, execution may be null. Wait for the actual terminal execution status."
            ),
            step(
                "effects",
                "run.events",
                json!({"run_id":{"$input":"new_run_id"},"limit":256}),
                "Verify tool_completed events and actual file/output effects; save the original IDs for recovery."
            )
        ]),
    );
    if id == "omni" {
        set_field(
            &mut guide,
            "summary",
            json!(
                "Composable Omni Agent with selectable Chat Completions/Responses/Messages protocols, optional multi-model supply, collaboration, dynamic assembly, SDK authoring/work tools, context compaction, and optional workspace file and confined command tools."
            ),
        );
        set_field(
            &mut guide,
            "examples",
            json!([{"title":"Omni Agent with Chat Completions model connection (workspace tools disabled by default)","settings":{"system_name":{"$input":"agent"},"model":{"$input":"requested_model"},"model_protocol":"chat_completions","connection":{"base_url":{"$input":"model_base_url"},"models":[{"$input":"requested_model"}],"header_credentials":{"authorization":{"reference":{"$input":"credential_reference"},"prefix":"Bearer "}},"allow_insecure_http":{"$input":"allow_insecure_http"}},"model_settings":{"stream":true,"max_output_tokens":1024}},"note":"Set workspace_enabled:true (with workspace and workspace_environment) to mount file tools, or command_enabled:true (with command_environment and process_tree or command_isolation:'namespace') to mount run_command. Query resource.process_local before choosing host runtime paths."}]),
        );
        set_field(
            &mut guide,
            "pitfalls",
            json!([
                "connection and model are required before building. Select model_protocol explicitly when using Responses or Messages endpoints.",
                "workspace_enabled and command_enabled default to false. Enabling them requires explicit workspace and resource.process_local environment configuration (and process_tree unless command_isolation is 'namespace').",
                "Adding a ToolPack does not widen required_policies. Update allowed_tools explicitly when mounting new tools; descendants inherit the root policy floor and shared budget.",
                "When paused for approval, read run.approvals, preserve its exact request in run.decide, then resume the original root using run.control. This does not grant additional filesystem or network resources."
            ]),
        );
    }
    Ok(
        json!({"preset":id,"source_digest":source.digest()?,"settings_schema":settings_schema,"settings":settings,"guide":guide}),
    )
}
