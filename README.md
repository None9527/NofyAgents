# Nofy — The Seed of an Agent-Native OS

**A minimal, durable Rust microkernel, Linux sandbox daemon, and gated self-evolution runtime for autonomous AI agents.**

Nofy is neither a bare-metal kernel replacing Linux nor another prompt-chaining agent framework. It is a **user-space microkernel seed for an Agent-Native Operating System**: an immutable Rust core owns durable execution, crash-resilient process/PTY isolation, capability floors, token accounting, and one unified syscall ABI (`nofy.kernel`), while a declarative, model-editable userland grows on top through deterministic evaluation, promotion, and automatic rollback gates.

[Get started](docs/getting-started.en.md) · [CLI & MCP Handbook](docs/manual/README.md) · [Live & Replay Benchmarks](benchmarks/文件说明.md) · [Release Scope](docs/release-notes.md) · [简体中文](README.zh-CN.md)

---

## Why an Agent-Native OS Seed?

Most AI agent frameworks run agent loops, tool execution, memory, and retries inside an ephemeral application process. When the process crashes, PTYs die, approvals duplicate side effects, subagents escape budgets, and self-modification becomes unsafe.

Nofy splits the problem cleanly into **an immutable kernel** and **a mutable, gated userland**:

| Dimension | Traditional Agent Frameworks | Nofy (Agent-Native OS Seed) |
| :--- | :--- | :--- |
| **Execution & Crash Recovery** | In-memory loops lost on crash or restart | **Exactly-once** internal state transitions & approval decisions (SQLite WAL, checkpoints, lease isolation, `apr_*`/`hum_*` idempotency keys) + **Effectively-once** external side effects via idempotency keys, `committed_unconfirmed`/`unknown` receipt classification, and 4-way `run.control --action reconcile` (`model` / `hook` / `root_tool` / `child`) |
| **Process & Sandbox Isolation** | Subprocesses coupled to the host process | Independent `nofy-proc-daemon` (Linux namespaces, Landlock, seccomp); **PTYs survive `SIGKILL` of `nofyd`** with `0` zombies |
| **Permissions & Budgets** | Prompt instructions or ad-hoc wrappers | Unbypassable root `PolicyFloor`, CAS file safety (`write_file`/`edit_file`), shared parent-child budget ledger (`0` accounting error) |
| **Tooling & MCP Context Tax** | Bloated per-client schemas and duplicated glue | Single Code-First syscall ABI (`nofy.kernel`): CLI, HTTP, MCP, and in-process `tool.kernel_sdk` are 100% isomorphic; bitmask `--toolset` exposes as few as `13` tools (`9,139 B`) in `run` mode vs `41` tools (`23,355 B`) in `full` mode |
| **Concurrency & Interaction** | Single-turn blocking runs | Concurrent sessions, mid-turn `steer` / `follow_up`, `session.branch` trees, and parallel `attached` / `background` subagents |
| **Self-Evolution (RSI)** | Unchecked runtime code/prompt edits | Declarative userland patches gated by isolated `SandboxVerifier`, paired A/B `eval.run`, atomic `gate.promote`, and automatic rollback with zero interruption to in-flight runs |

---

## Architecture at a Glance

Nofy enforces a strict separation between the **immutable Rust microkernel** (zero preset/business coupling, zero macros binding userland) and the **declarative userland** (`presets/main-agent` is simply the reference userland system running on top of the kernel). To see a standalone third-party agent running on `nofyd` with **no built-in Agent dependencies** (no `--preset-dir`, no `--module-dir`, zero kernel Rust changes), see the [Standalone External Agent Example](examples/external-agent/README.md).

```mermaid
flowchart TB
  subgraph Surfaces["Unified Entry Surfaces (100% Isomorphic)"]
    CLI["nofy CLI"]
    MCP["nofy mcp (stdio / Streamable HTTP)"]
    HTTP["HTTP & SSE Clients"]
    INPROC["In-Process tool.kernel_sdk"]
  end

  ABI["nofy.kernel Syscall ABI (43 ops / 41 MCP tools / 2 SSE streams / 21 error codes)"]

  subgraph Kernel["Immutable Rust Microkernel (nofyd + nofy-agent-host)"]
    RT["Durable Runtime (SQLite WAL / Checkpoints / Steer / Branch / Subagents)"]
    GOV["Capabilities & PolicyFloor (tool_scope / effect-approval / shared budget)"]
    EVAL["Gated Evolution Engine (nofy-agent-eval: SandboxVerifier / A/B / Gate)"]
  end

  subgraph Isolation["OS Isolation Boundary"]
    PROC["nofy-proc-daemon (Linux Namespaces / Landlock / seccomp / Persistent PTY)"]
    NET["GuardedResolver Network Policy (SSRF & DNS-Rebinding Guard)"]
  end

  subgraph Userland["Mutable Declarative Userland (Grows via patch -> eval -> promote)"]
    MAIN_AGENT["Reference Userland (presets/main-agent)"]
    MODS["Declarative Modules (workspace-files / workspace-command / memory / compaction)"]
    MODELS["Provider-Agnostic Models (OpenAI Chat & Responses / Anthropic / Local Qwen, vLLM, sglang)"]
  end

  CLI --> ABI
  MCP --> ABI
  HTTP --> ABI
  INPROC --> ABI
  ABI --> RT
  ABI --> GOV
  ABI --> EVAL
  RT --> PROC
  RT --> NET
  EVAL --> PROC
  Kernel -. "loads & governs" .-> Userland
  MAIN_AGENT -. "self-evolves through" .-> ABI
```

---

## Core OS Primitives

1. **Single Code-First Syscall ABI (`nofy.kernel`) & Ultra-Low-Tax MCP**
   - All **43 SDK operations** (**41 MCP tools** + 2 CLI-only secret writes: `credential.put`, `credential.delete`), **2 SSE streams**, **45 HTTP routes**, and **21 error codes** live in one source of truth ([`crates/nofy-protocol`](crates/nofy-protocol/Cargo.toml)) and export offline via `nofy contract export`.
   - `nofy mcp serve` exposes orthogonal `--toolset` bitmasks (`run`, `build`, `eval`, `ops`, `full`; default `run` is `13` tools / `9,139 B`, `build` is `18` tools / `8,380 B`, `full` is `41` tools / `23,355 B`) with a single shared envelope resource (`nofy://schemas/envelope`) and zero `*_json` string carriers.
2. **Crash-Resilient Process & Sandbox Isolation (`nofy-proc-daemon`)**
   - Double-forking daemon isolates command execution and interactive PTYs under Linux namespaces, Landlock, and seccomp while `GuardedResolver` blocks SSRF and private-network leakage by default (explicit opt-in via `allow_insecure_http` / `allow_private_networks`).
   - Hard-killing (`SIGKILL`) `nofyd` does not drop running persistent PTYs or leak zombie processes; on cold restart, `nofyd` reattaches PTYs and enforces **Exactly-once** internal state transitions and approval/human decisions (SQLite WAL, checkpoints, lease isolation, `apr_*` / `hum_*` idempotency keys). For in-flight external side effects whose outcome cannot be proven locally after a crash, Nofy never blindly replays them; instead, it achieves **Effectively-once** semantics through idempotency keys, explicit `committed_unconfirmed`/`unknown` receipt classification, and 4-way `run.control --action reconcile` (`model` / `hook` / `root_tool` / `child`).
3. **Durable Execution, Streaming Backpressure Control & Multi-Agent Concurrency**
   - Micro-batched SQLite WAL event persistence reduces streaming write transactions by **~97%** while keeping leading-edge TTFT and strict monotonic cursors.
   - Supports concurrent sessions, mid-turn `steer` and `follow_up`, `session.branch` isolation, `context-compaction` (reasoning-model ready), and parallel `attached` / `background` subagent trees with `tool.agent_messages` and zero-error parent-child token rollup.
4. **Unbypassable Security Floor & Optimistic File Safety**
   - Root `PolicyFloor` (`policy.tool_scope` + `effect-approval`) cannot be bypassed by child agents or prompt injection; secret values enter exclusively through CLI-only credential commands and never appear in MCP payloads or logs.
   - `workspace-files` enforces atomic optimistic-CAS writes (`write_file` omits `expected_sha256` for create-only and still rejects existing-file overwrites with `conflict`; `edit_file` requires exact SHA-256 and exact replacement counts).
5. **Gated Self-Evolution / Controlled Recursive Self-Improvement (RSI)**
   - Agents never mutate kernel Rust at runtime. Instead, `nofy-agent-eval` runs candidate releases inside automatically rebound isolated workspaces with strict SHA-256 `readonly_paths` tamper rejection and controlled `approval_policy` (`auto_approve_effects` or `fail_on_pause`).
   - Paired A/B `eval.run` + `gate.promote` atomically promotes verified improvements (`Accepted`) or rolls back regressions (`RolledBack`) while in-flight sessions stay pinned at turn boundaries (`Turn-Boundary Immutable Pinning`).
6. **Provider-Agnostic Model Support (Cloud & Local LLMs)**
   - Built-in wire modules for OpenAI Chat Completions, OpenAI Responses, and Anthropic Messages, plus fallback/router/retry policies (`model_retry`) verified on both cloud APIs and local OpenAI-compatible inference servers (sglang, vLLM, ninfer, Qwen, Ollama).

---

## 3-Minute Quickstart

Linux is the primary target platform. Install the [Rust toolchain](rust-toolchain.toml) and build the **3 binaries** (`nofyd`, `nofy-proc-daemon`, `nofy`):

```sh
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
./target/debug/nofy --help
```

### 1. Start the resident microkernel daemon (`nofyd`)

```sh
mkdir -p -m 700 /tmp/nofy-state
export NOFY_ACCESS_TOKEN="replace-with-a-long-random-token"
cat <<'EOF' > /tmp/nofy-access.json
[{"token_env":"NOFY_ACCESS_TOKEN","scopes":["read","edit","publish","resources","execute"]}]
EOF
chmod 600 /tmp/nofy-access.json

./target/debug/nofyd \
  --state-dir /tmp/nofy-state \
  --access-file /tmp/nofy-access.json \
  --listen 127.0.0.1:7331 \
  --preset-dir "$PWD/presets" \
  --module-dir "nofy=$PWD/modules"
```

Verify connectivity and inspect the live `nofy.kernel` contract:

```sh
./target/debug/nofy describe \
  --endpoint http://127.0.0.1:7331 \
  --token-env NOFY_ACCESS_TOKEN
```

### 2. Build, deploy, and run a userland agent in 3 steps

```sh
# Create a declarative project from the official Nofy Agent userland preset, patch settings, and activate
nofy --toolset build project create coder --preset main-agent
nofy --toolset build project patch coder --ops @ops.json
nofy --toolset build release check --mode plan --source '{"project_id":"coder"}'
nofy --toolset build release deploy --mode activate --source '{"project_id":"coder"}'

# Drive a durable session and inspect/approve runs
nofy --toolset run session send --system coder --program main --text "Inspect the workspace and summarize"
nofy --toolset run run wait "$RUN_ID" --mode settled
nofy --toolset run run inspect "$RUN_ID" --view recovery
nofy --toolset run run control "$RUN_ID" --action approve --approval-id "$APPROVAL_ID"
```

### 3. Connect via MCP (`nofy mcp serve`)

Use `nofy` directly as a low-context-tax MCP server for Codex, Claude Code, Cursor, or custom clients:

```sh
# stdio transport (local MCP clients)
nofy mcp serve --transport stdio \
  --toolset run \
  --endpoint http://127.0.0.1:7331 \
  --token-env NOFY_ACCESS_TOKEN

# Streamable HTTP transport (http://127.0.0.1:7332/mcp; callers pass Bearer tokens)
nofy mcp serve --transport http --listen 127.0.0.1:7332 \
  --toolset run,build \
  --endpoint http://127.0.0.1:7331
```

---

## Verified Engineering & Real-LLM Benchmarks

Nofy is gated by static architectural ratchets, deterministic sandbox replay benchmarks, and an 8-dimension real-LLM evaluation harness:

| Verification Layer | Command / Source | Verified Guarantee |
| :--- | :--- | :--- |
| **Workspace & Binary Topology** | `scripts/verify-framework-boundaries.py` | **19 crates** in a 5-layer unidirectional DAG; **3 binaries** (`nofyd`, `nofy-proc-daemon`, `nofy`); zero `omni` coupling in `crates/*/src/` |
| **Zero-Panic Static Ratchets** | `scripts/verify-lint-ratchets.py` | `panic = "abort"` enforced at **`0 / 0 / 0 / 0 / 0`** (`panic`, `unsafe`, `indexing_slicing`, `into_inner`, `allow_bypass`) and `0/0` SQLite journal hygiene |
| **Contract & Schema Gates** | `scripts/verify-contract.py` | 43 SDK ops / 41 MCP tools / 45 routes / 21 error codes bijection, MCP byte budgets, **53** tool `input_schema`s guarded against `required+nullable` XML-parser deadlocks, and active-docs contract/link consistency (Gate 6) |
| **Standalone External Agent Proof** | [`examples/external-agent/README.md`](examples/external-agent/README.md) | Standalone third-party agent booting `nofyd` without `--preset-dir`/`--module-dir` and zero kernel Rust changes: proves `PolicyFloor`, `SIGKILL` recovery, budget rollup, `eval.run`/`gate.promote`, and MCP interoperability independent of `presets/main-agent` |
| **PR Replay Sandbox Gate (L1–L4)** | `NOFY_REQUIRE_SANDBOX=1 python3 scripts/run-benchmarks.py --mode replay` | Frozen L1–L4 suites & fixtures ([`benchmarks/baselines/omni.json`](benchmarks/baselines/omni.json)), real `nofy-proc-daemon` `SandboxVerifier`, `0` budget error, `<= 8 KiB` `EvalDiagnosis` |
| **Live-LLM Eval Suite (S1–S8)** | `python3 scripts/run-live-eval.py --base-url ... --model ... --suites all` | 8-dimension real-LLM evaluation ([`benchmarks/live/文件说明.md`](benchmarks/live/文件说明.md)): streaming/tools, L1 sandbox + `readonly_paths` tamper, L2 compaction/`steer`/`branch`, L3 parallel subagents, L4 RSI A/B promote & auto-rollback, `SIGKILL` PTY survival + idempotent approval & 4-way uncertain-effect reconciliation, cross-session memory + CLI/MCP/HTTP/SSE parity, and prompt-injection/SSRF/Rhai/MiniJinja security probes |

Run the full release gate locally:

```sh
# Complete static gates, unit/integration tests, real sandbox process_tree, smoke-kernel, and L1-L4 replay gate
CARGO_NET_OFFLINE=true NOFY_REQUIRE_SANDBOX=1 bash scripts/check-release.sh

# Run the 8-dimension live-LLM evaluation against any OpenAI-compatible local or cloud model
python3 scripts/run-live-eval.py \
  --base-url http://127.0.0.1:30000/v1 \
  --model qwen4-35b-a3b \
  --allow-private \
  --suites all \
  --out-dir /tmp/nofy-live-eval
```

---

## Current Scope & Honest Boundaries

Nofy is an active **developer preview** intentionally kept small as a **Seed**:

- **Linux-first confinement**: Full namespace + Landlock + seccomp isolation targets Linux; macOS/Windows run with reduced OS confinement.
- **Single-node resident kernel**: Designed as a durable single-host daemon backed by SQLite WAL, not a multi-node distributed cluster scheduler.
- **Minimal core by design**: UI layers, domain-specific agents, and custom tool packs live outside the Rust microkernel as declarative userland packages or external clients over `nofy.kernel`.

---

## Documentation

- [Getting Started (English)](docs/getting-started.en.md) / [开始使用（中文）](docs/getting-started.md)
- [CLI & MCP Handbook](docs/manual/README.md) · [CLI Reference](docs/manual/cli.md) · [MCP Server Guide](docs/manual/mcp.md)
- [Module Integration](docs/manual/modules.md) · [Sessions & Branching](docs/manual/sessions.md) · [Reference Userland (`presets/main-agent`)](presets/main-agent/README.md) · [Standalone External Agent Example](examples/external-agent/README.md)
- [Frozen L1–L4 Benchmarks](benchmarks/文件说明.md) · [Live-LLM S1–S8 Eval Pack](benchmarks/live/文件说明.md)
- [Crate & Directory Guide](文件说明.md) · [Release Scope](docs/release-notes.md)

## License

[Apache License 2.0](LICENSE). Third-party code retains its original licenses and attribution in [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES).
