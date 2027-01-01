# Zero-Omni External Agent Example (`Config Compliance Auditor`)

This self-contained example proves the architectural boundary **Kernel != Omni**: a third-party agent can run directly on `nofyd` with **zero dependency on `presets/main-agent`**, **zero dependency on `modules/main-agent` or `modules/workspace/files`**, **zero Rust kernel modifications**, and **without passing `--preset-dir` or `--module-dir` when launching `nofyd`**.

Everything in this directory uses only the public `nofy.kernel` HTTP API, `nofy.deployment/v1` declarative system documents, `nofy.eval/v1` evaluation/promotion gates, `nofy` CLI, and `nofy mcp serve`.

## Zero-Omni Architecture

```text
  external driver (driver.py, stdlib only)
        │
        ├── spawns bare `nofyd --listen 127.0.0.1:0 --state-dir <dir> --access-file <file>`
        │     (NO --preset-dir, NO --module-dir, 0 Omni presets/modules loaded)
        │
        ├── deploys pure `nofy.deployment/v1` document (`config-auditor`)
        │     ├── source-free native provider + resource.model_connection + model.programmed
        │     ├── tools/manifest.json + tools/auditor.py via tool.process + resource.process_sandbox
        │     ├── required_policies: policy.tool_scope + policy.approval (policy.on_tools)
        │     └── required_governance: resource.budget + governance.budget
        │
        ├── evaluates & promotes v1 (defective) -> v2 (fixed) via `eval.run` + `gate.promote`
        │     (eval_suite.eval.json with SandboxVerifier + readonly_paths: ["config"])
        │
        └── interoperates over `nofy mcp serve --transport stdio --toolset run`
              (JSON-RPC initialize / tools/list / tools/call(nofy_session_list, nofy_session_inspect))
```

## 6 Verified Agent-Native OS Capabilities

Running [`driver.py`](driver.py) executes six live assertions end to end against a real `nofyd` + `nofy-proc-daemon` + `nofy` CLI/MCP stack (no mocked kernel, no hardcoded pass flags):

| # | OS Capability | What Is Verified Live |
| :--- | :--- | :--- |
| **1** | **Zero-Omni Boot** | `nofyd` starts strictly without `--preset-dir` or `--module-dir`; `GET /api/v1/protocol` returns `nofy.kernel` rev `1.0`; zero Omni presets/systems exist (`project.create(preset="main-agent")` fails with `4xx`). |
| **2** | **PolicyFloor & Workspace Confinement** | (a) A rogue program attaching an unauthorized `delete_all` tool is blocked by `policy.tool_scope` (`tool outside configured scope: delete_all`) before dispatch and never executes; (b) `inspect_config(path="../escape.json")` is denied (`path_denied`) and never leaks outside-workspace data, plus symlink escape is rejected (`symlink_denied`). |
| **3** | **`apr_*` Approval + Real `SIGKILL` Cold-Restart Recovery** | `write_audit_stamp` pauses with a durable `apr_*` approval before side effects occur; `nofyd` is terminated with real `SIGKILL` (`kill -9`) and cold-restarted on the same `state_dir` (new PID, still zero `--preset-dir`/`--module-dir`); the exact same `apr_*` survives, and after one approval `audit.log` contains strictly 1 record (`stamps == 1`). |
| **4** | **Shared Budget Ledger Closure** | `resource.budget` + `governance.budget` are enforced in the active release; committed runtime telemetry across sessions and evals satisfies `confirmed_input_tokens > 0`, `confirmed_output_tokens > 0`, and `budget_accounting_error == 0`. |
| **5** | **Controlled Evolution (`eval.run` + `gate.promote`)** | Defective `v1` prompt is activated as generation 1 and rejected by [`eval_suite.eval.json`](eval_suite.eval.json) (`SandboxVerifier` + `readonly_paths: ["config"]`); repaired `v2` prompt passes paired A/B `eval.run` under strict `change_policy` and promotes via `gate.promote` (`Accepted`) to **generation 2**. |
| **6** | **MCP Interoperability** | `nofy mcp serve --transport stdio --toolset run` (isolated `XDG_CONFIG_HOME`, `NOFY_CONFIG` unset) completes JSON-RPC `initialize`, `tools/list`, and `tools/call` (`nofy_session_list` / `nofy_session_inspect`), listing and inspecting persisted sessions of the non-Omni `config-auditor` system. |

## Prerequisites

Build the kernel, sandbox daemon, and CLI binaries once from the repository root:

```bash
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
```

## Quick Start

### 1. Offline Deterministic Mode (CI Default, Zero External Network)

Uses the built-in loopback OpenAI Chat Completions deterministic mock model server and verifies all 6 capabilities in seconds with zero residual processes:

```bash
python3 examples/external-agent/driver.py --mode deterministic
```

Or run the standard `unittest` suite (automatically discovered by `scripts/check-release.sh`):

```bash
python3 -m unittest scripts/tests/test_external_agent.py -v
```

### 2. Live LLM Mode (Real OpenAI-Compatible Endpoint)

Connect the exact same Zero-Omni deployment and 6 capability assertions to a live OpenAI-compatible Chat Completions endpoint (for example, a local Qwen4 server at `http://127.0.0.1:30000/v1`):

```bash
python3 examples/external-agent/driver.py \
  --mode live \
  --base-url http://127.0.0.1:30000/v1 \
  --model qwen4-35b-a3b \
  --allow-private
```

If your remote provider requires an API key, pass the environment variable name (never a raw secret on argv):

```bash
OPENAI_API_KEY=... python3 examples/external-agent/driver.py \
  --mode live \
  --base-url https://api.example.com/v1 \
  --model your-model-id \
  --api-key-env OPENAI_API_KEY
```

The independent third-party Chat Completions script remains an optional SDK extension example: use `--custom-protocol --protocol chat_completions`. It is not an official provider fallback. The default for all three official protocols is source-free native execution.

## File Layout

See [`文件说明.md`](文件说明.md) for the full component inventory, and [`../../README.md`](../../README.md) / [`../../README.zh-CN.md`](../../README.zh-CN.md) for overall kernel documentation.
