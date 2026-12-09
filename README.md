# Nofy — Let Agents Build Agents

**A declarative framework for composing models, tools, workflows, memory, permissions, and sessions.**

Give a coding agent a goal, let it create and test an agent through CLI or MCP, and keep the resulting source and dependency list. Specialized agents share the Rust microkernel, Loader, execution path, and persistent state.

[Get started](docs/getting-started.en.md) · [CLI/MCP handbook](docs/manual/README.md) · [Release scope](docs/release-notes.md) · [简体中文](README.zh-CN.md)

> Usable developer preview. The **18-crate five-layer unidirectional DAG** ships exactly **3 binaries** — resident server (`nofyd`), Linux sandbox daemon (`nofy-proc-daemon`), and unified CLI + inbound MCP bridge (`nofy`) — alongside the pure microkernel library (`nofy-agent-host`), declarative evaluation/gate engine (`nofy-agent-eval`), and frozen L1–L4 benchmark suite (`benchmarks/`).

## Available today

- **Single Code-First contract (`nofy.kernel/v2`, revision `2.0`).** All **43 SDK operations** (**41 MCP tools** + 2 CLI-only secret writes: `credential.put`, `credential.delete`), **2 SSE streams**, **45 mounted routes**, and **21 error codes** are defined once in `crates/nofy-protocol` and exported offline via `nofy contract export`.
- **Three-step authoring and deployment.** `project.create` → `project.patch` (7 orthogonal patch ops) → `release.deploy` (`mode: "activate"`), followed by `session.send` and bounded `run.inspect` / `run.wait` / `run.control`.
- **Unified in-process SDK (`tool.kernel_sdk`).** The default [omni preset](presets/omni/README.md) mounts a single contract-driven `tool.kernel_sdk` module sharing the exact `nofy.kernel/v2` schemas used by CLI and MCP.
- **Declarative evaluation, promotion gates, and frozen L1–L4 benchmarks.** `nofy-agent-eval` (`eval.run`, `eval.inspect`, `gate.promote`, `gate.status`, `gate.abort`) backs the versioned [L1–L4 benchmark suites](benchmarks/文件说明.md) with real `nofy-proc-daemon` `SandboxVerifier` execution, PR deterministic replay gate (`scripts/run-benchmarks.py --mode replay`), Top-N friction root-cause clustering, and objective baselines ([`benchmarks/baselines/omni.json`](benchmarks/baselines/omni.json)).
- **Low-tax MCP (`nofy mcp`).** Orthogonal bitmask `--toolset run|build|eval|ops|full` (comma-combinable, defaults to `run` at `13` tools / `9,139 B`; `build` `18` tools / `8,380 B`; `full` `41` tools / `22,996 B`, cutting MCP tool tax by **91.5%–98.3%** vs v1), shared envelope resource (`nofy://schemas/envelope`), flat native JSON parameters, and zero `*_json` string carriers.
- **Zero-panic production baseline.** Workspace-wide `panic = "abort"` enforced by `0/0/0/0/0` lint ratchets (`panic`, `unsafe`, `indexing_slicing`, `into_inner`, `allow_bypass`) and `0/0` SQLite journal checks.

## Core concept: goals and recursive self-improvement (RSI)

Recursive self-improvement in this framework does not rewrite the kernel at runtime. It is a controlled, declarative loop:

1. **Goal-driven.** Once an agent is given a goal, the kernel tracks execution across turns through durable sessions (`session.*`), runs (`run.*`), budgets, checkpoints, and bounded child orchestration.
2. **Declarative improvement.** Agents turn improvements into data through the `nofy.kernel/v2` contract — patching projects (`project.patch`), checking diffs (`release.check`), evaluating candidates (`eval.run` / `gate.promote`), and activating releases (`release.deploy`). Ordinary capability changes never touch kernel Rust, and every call is re-authorized by the kernel.
3. **Recursive structure.** Agents under development and the agents developing them run on the same Loader and execution path. The [omni preset](presets/omni/README.md) is itself an editable declaration on this framework.

## Get started

Linux is the primary evaluation platform. Install the [Rust toolchain](rust-toolchain.toml), then build from the repository root:

```sh
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
./target/debug/nofy --help
```

Start the resident server (`nofyd`) and inspect the `nofy.kernel/v2` protocol:

```sh
./target/debug/nofy describe \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"
```

The single-track development cycle:

```mermaid
flowchart LR
  A[project.create] --> B[project.patch]
  B --> C[release.check / eval.run]
  C --> D[release.deploy / gate.promote]
  D --> E[session.send / run.wait]
  E --> B
  E --> F[project.export]
```

## CLI usage

Full commands, options, and exit codes are in the [CLI handbook](docs/manual/cli.md). `nofy` connects to `nofyd` over HTTP; CLI, HTTP, MCP, and in-process `tool.kernel_sdk` operate on the exact same contract:

```sh
nofy --endpoint http://127.0.0.1:7331 \
     --token-env NOFY_ACCESS_TOKEN <command group> <subcommand>
```

| Common global options | Meaning |
|---|---|
| `--toolset <profiles>` | Comma-separated bitmask of `run`, `build`, `eval`, `ops`, `full`; defaults to `run` (13 ops: `meta` + `session.*` + `run.*`) |
| `--token-env` / `--token-file` | Access token source; mutually exclusive |
| `--config PATH` / `--profile NAME` | Select a client connection profile; token values are never stored in it |
| `--format json\|text` | JSON by default; `text` is for human reading |
| `--input PATH` / `--output PATH` | Read full input object from file/stdin; refuse overwriting existing outputs by default |
| `nofy contract export` | Export the machine-readable `nofy.kernel/v2` contract JSON offline |

Three-step build, deploy, and session execution:

```sh
nofy --toolset build project create coder --preset omni
nofy --toolset build project patch coder --ops @ops.json
nofy --toolset build release check --mode plan --source '{"project_id":"coder"}'
nofy --toolset build release deploy --mode activate --source '{"project_id":"coder"}'

nofy --toolset run session send --system coder --program main --text "Hello"
nofy --toolset run run wait "$RUN_ID" --mode settled
nofy --toolset run run inspect "$RUN_ID" --view recovery
nofy --toolset run run control "$RUN_ID" --action approve --approval-id "$APPROVAL_ID"
```

Secret values enter only through the CLI-only `nofy --toolset ops credential put` / `credential delete` commands (never exposed in MCP).

## MCP integration

Full protocol details are in the [MCP handbook](docs/manual/mcp.md). The inbound MCP bridge is built directly into `nofy` (`crates/nofy-cli/src/mcp.rs`). `tools/list` exposes the active `--toolset` bitmask (`run` by default; `full` exposes 41 MCP tools). The unified response envelope schema is published once at `nofy://schemas/envelope`.

stdio (local clients such as Codex):

```sh
nofy mcp serve --transport stdio \
  --toolset run \
  --endpoint http://127.0.0.1:7331 \
  --token-env NOFY_ACCESS_TOKEN
```

Streamable HTTP (callers bring their own Bearer identity):

```sh
nofy mcp serve --transport http --listen 127.0.0.1:7332 \
  --toolset run,build \
  --endpoint http://127.0.0.1:7331
# MCP endpoint: http://127.0.0.1:7332/mcp
```

## Development checks

```sh
bash scripts/check-release.sh
NOFY_REQUIRE_SANDBOX=1 python3 scripts/run-benchmarks.py --mode replay
```

`check-release.sh` runs formatting, contract bijection & MCP budget verification (`scripts/verify-contract.py`), module sync (`scripts/verify-module-sync.py`), 18-crate 5-layer DAG dependency boundaries (`scripts/verify-framework-boundaries.py`), `0/0/0/0/0` zero-panic/zero-indexing lint ratchets (`scripts/verify-lint-ratchets.py`), SQLite journal and platform weld checks, smoke testing (`scripts/smoke-kernel.sh`), unit/integration suites, and the L1–L4 deterministic replay + real sandbox benchmark gate (`scripts/run-benchmarks.py --mode replay`).

- [Benchmarks (L1–L4)](benchmarks/文件说明.md): frozen `nofy.eval/v1` suites, fixtures, replay PR gate, live runner, and objective baseline.
- [Module integration](docs/manual/modules.md): factories, slots, dependencies, and external implementations.
- [Sessions](docs/manual/sessions.md): policies, branches, and lifecycle.
- [MCP](docs/manual/mcp.md): stdio, Streamable HTTP, toolset bitmasks, and payload budgets.
- [File guide](文件说明.md): 18 workspace crates and directory responsibilities.

## License

[Apache License 2.0](LICENSE). Third-party code retains its licenses and attribution; see [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES).
