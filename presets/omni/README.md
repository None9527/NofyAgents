# Omni Agent

With the Nofy preset registry configured, `nofy --toolset build project create PROJECT --preset omni` initializes an Omni project. Its entry program is `main`. Configure `connection` and `model` via `nofy --toolset build project patch PROJECT --ops ...`, validate or plan with `release.check`, and publish + activate in one call via `release.deploy` (`mode: "activate"`, `source: {"project_id": "PROJECT"}`).

The model connection uses credential references (`header_credentials` or the Bearer shorthand `api_key_ref`, never raw secrets). Select the wire protocol with `model_protocol` (`chat_completions` by default, or `responses` / `messages`). Enable the optional `model_supply` layer (`model-supply@0.1.0`) for ordered `model.fallback` primary/backup failover (same-gateway `backup_model` or cross-provider `backup_connection`), `model.router` predicate/purpose routing (`vision_model` for image turns, `structured_model` for `json_schema` turns, dedicated `compaction_model` and `subagent_model` slots), and `image_fallback_enabled` / `context_fallback_enabled` wrappers. Omni mounts the `resilience` recipe (`stage.length` + `stage.repeat`) by default, exposing `tool_argument_coercion` (`safe` by default, or `strict`), `length_max_continues` (default `2`), and `malformed_tool_call_limit` (default `3`, `0` disables); per-protocol JSON resilience options (`tool_json_repair`, `malformed_tool_call_policy`, `strict_tools`) are configured inside `model_settings`. The root has message-board coordination (`tool.agent_messages`), bounded delegation (`delegate`), bounded child assembly (`assemble`), and durable user questions (`ask_user`). To enable workspace files, set `workspace_enabled`, `workspace`, and `workspace_environment` using the `resource.process_local` contract. Commands separately require `command_enabled`, `command_environment`, `workspace`, and either `process_tree` (`command_isolation: "process_tree"`, default) or `command_isolation: "namespace"` with optional `process_namespace` limits. Writes and commands use the existing approval policy.

Omni mounts the single unified contract-driven SDK module `tool.kernel_sdk` by default (`allow_operations`: `schema`, `run.list`, `run.inspect`, `run.start`, `run.wait`, `run.input`, `run.control`, `package.list`, `package.init`; `attached_targets`: `["task", "assemble"]`). An authorized deployment can also set `background_targets` on `tool.kernel_sdk` to grant specific Agent and Workflow programs in that release for background runs (`run.start` with `scope: "background"`). All in-process tool definitions and schemas share the exact `nofy.kernel/v2` contract used by CLI (`nofy`) and MCP (`nofy mcp`).

For persistent memory across sessions, mount the same authorized memory resource in each participant and inspect or apply memory via `resource.inspect` / `resource.apply` (`kind: "memory"`).

The validation flow takes a model-authored package candidate through `project.patch` (`upsert_module` / `set_package`), `release.check`, `release.deploy`, and `session.send`. Verify the actual result before publishing the reusable package with `package.publish`, pin it with `set_package`, deploy at `expected_revision`, and exercise it in a fresh session.

```sh
cargo build --locked --offline -p nofy-server -p nofy-cli
cargo test --locked --offline -p nofy-agent-project
```

The checked-in source is reproducible with `cargo run --locked --offline -p nofy-agent-project --example omni_preset -- OUTPUT`, where `OUTPUT` is a new directory.

## Context compaction

Omni uses the configured model to summarize earlier turns and keeps the current turn intact. The automatic threshold defaults to 75% of `context_window`, which defaults to 262,144 tokens. Set `context_window` to the limit advertised by your model. The policy (`context-compaction@0.2.2`) estimates tokens using a tiered UTF-8/CJK heuristic (ASCII bytes divided by 4, non-ASCII/CJK characters at ~1.5 tokens each), and `compaction_keep_turns` controls the number of earlier user turns kept intact during automatic compaction. Enter `/compact` at the start of a new user turn (with or without attachments) to request compaction explicitly.

Successful compaction persists the summary in session history and emits a `ModelUsage` event with `provider.purpose` set to `context_compaction`. The ignored `context_compaction_live` tests exercise explicit and automatic compaction against the endpoint selected by `NOFY_LIVE_MODEL_URL` and `NOFY_LIVE_MODEL`.
