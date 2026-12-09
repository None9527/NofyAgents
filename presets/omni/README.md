# Omni Agent

With the Nofy preset registry configured, `nofy --toolset development project init PROJECT` selects Omni. For a local checkout, append `--preset-dir ./presets --offline`. Its program is `main`. Configure `connection` and `model` through the SDK development view or `nofy --toolset development agent configure main --project PROJECT --offline --settings @SETTINGS.json`. Build and publish through the development toolset, then activate through the operations toolset.

The model connection uses credential references (`header_credentials` or the Bearer shorthand `api_key_ref`, never raw secrets). Select the wire protocol with `model_protocol` (`chat_completions` by default, or `responses` / `messages`). Enable the optional `model_supply` layer (`model-supply@0.1.0`) for ordered `model.fallback` primary/backup failover (same-gateway `backup_model` or cross-provider `backup_connection`), `model.router` predicate/purpose routing (`vision_model` for image turns, `structured_model` for `json_schema` turns, dedicated `compaction_model` and `subagent_model` slots), and `image_fallback_enabled` / `context_fallback_enabled` wrappers. Omni mounts the `resilience` recipe (`stage.length` + `stage.repeat`) by default, exposing `tool_argument_coercion` (`safe` by default, or `strict`), `length_max_continues` (default `2`), and `malformed_tool_call_limit` (default `3`, `0` disables); per-protocol JSON resilience options (`tool_json_repair`, `malformed_tool_call_policy`, `strict_tools`) are configured inside `model_settings`. The root has coordination, bounded child assembly, and durable user questions. To enable workspace files, set `workspace_enabled`, `workspace`, and `workspace_environment` using the `resource.process_local` contract. Commands separately require `command_enabled`, `command_environment`, `workspace`, and either `process_tree` (`command_isolation: "process_tree"`, default) or `command_isolation: "namespace"` with optional `process_namespace` limits. Writes and commands use the existing approval policy.

Omni mounts `tool.sdk_authoring` by default. The model reads SDK operation contracts, generates module templates and queries the Host's module catalog in-process. A model connection is the only connection required for the authoring tools. MCP remains available to external clients.

Omni mounts `tool.sdk_work` for orchestration. An authorized deployment can set `background_targets` on the mounted module to grant specific Agent and Workflow programs in that release. `sdk_work_targets` discovers those programs. `sdk_work_start` registers independent work for the current session and returns the stable work ID. New turns can list the session's work, replay changes using a watermark, and inspect or control owned work. The CLI offers the same operations under `nofy work`, and the default MCP toolset exposes their corresponding `nofy_work_*` names. External callers select a session, root or work ID and authenticate with the operation's required scope.

`sdk_work_attached_targets` and `sdk_work_task` handle temporary work in the parent invocation. For persistent memory across sessions, mount the same authorized memory resource in each participant. Workflow Agent nodes need child memory grants, and separate projects can use separate resource namespaces.

The validation flow takes the model-authored candidate through `agent.module.add` in a separate source, `agent.build`, `system.publish` and `session.start`. Check the actual result before publishing the reusable package with `module.publish`. Attach its exact version with `agent.module.use`, publish the new release, apply it at the expected generation and start a fresh session. Use an explicitly authorized SDK client for these operations. The integration test exercises all these steps with a deterministic local model.

```sh
cargo build --locked -p nofy-server
cargo test --locked -p nofy-cli --test development omni
```

The checked-in source is reproducible with `cargo run --locked -p nofy-agent-project --example omni_preset -- OUTPUT`, where `OUTPUT` is a new directory.

## Context compaction

Omni uses the configured model to summarize earlier turns and keeps the current turn intact. The automatic threshold defaults to 75% of `context_window`, which defaults to 262,144 tokens. Set `context_window` to the limit advertised by your model. The policy (`context-compaction@0.2.2`) estimates tokens using a tiered UTF-8/CJK heuristic (ASCII bytes divided by 4, non-ASCII/CJK characters at ~1.5 tokens each), and `compaction_keep_turns` controls the number of earlier user turns kept intact during automatic compaction. Enter `/compact` at the start of a new user turn (with or without attachments) to request compaction explicitly.

Successful compaction persists the summary in session history and emits a `ModelUsage` event with `provider.purpose` set to `context_compaction`. The ignored `context_compaction_live` tests exercise explicit and automatic compaction against the endpoint selected by `NOFY_LIVE_MODEL_URL` and `NOFY_LIVE_MODEL`.
