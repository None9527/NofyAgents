# Build and start CLI/MCP

[Home](../README.md) · [Handbook](manual/README.md) · [简体中文](getting-started.md)

Linux is the primary evaluation and sandboxing platform. Use the [pinned Rust toolchain](../rust-toolchain.toml). Supply model services and external dependencies separately. This developer preview contains no frontend.

## 1. Build the microkernel, sandbox daemon, and CLI

From the repository root, build all **3 binaries** (`nofy-proc-daemon`, `nofyd`, `nofy`):

```sh
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
./target/debug/nofy --help
```

## 2. Create private state and an access token

Use Bash. Enter at least 32 non-whitespace characters; input is hidden. This kernel access token is separate from the model API key.

```bash
umask 077
NOFY_STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/nofy"
mkdir -p "$NOFY_STATE_DIR"
read -rsp 'Kernel access token (at least 32 characters): ' NOFY_ACCESS_TOKEN
printf '\n'
export NOFY_ACCESS_TOKEN
printf '%s' "$NOFY_ACCESS_TOKEN" > "$NOFY_STATE_DIR/access-token"
printf '%s\n' '[{"token_env":"NOFY_ACCESS_TOKEN","scopes":["read","edit","publish","resources","execute"]}]' \
  > "$NOFY_STATE_DIR/access.json"
chmod 600 "$NOFY_STATE_DIR/access-token" "$NOFY_STATE_DIR/access.json"
```

The access configuration stores an environment reference. For an existing instance, use its connection configuration. Do not open the same state directory twice or replace a token file used by another instance.

## 3. Start the resident microkernel (`nofyd`)

In the same terminal, from the repository root:

```sh
./target/debug/nofyd \
  --state-dir "$NOFY_STATE_DIR/kernel" \
  --access-file "$NOFY_STATE_DIR/access.json" \
  --preset-dir "$PWD/presets" \
  --module-dir "nofy=$PWD/modules" \
  --listen 127.0.0.1:7331
```

Keep the terminal open. `Ctrl+C` stops the process while preserving state. Starting the kernel does not invoke a model. If you are running a standalone third-party agent without built-in presets or module repositories, you can omit `--preset-dir` and `--module-dir` entirely; see the [Standalone External Agent Example](../examples/external-agent/README.md).

## 4. Use CLI

Open another terminal in the repository root:

```sh
NOFY_STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/nofy"
./target/debug/nofy describe \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"

./target/debug/nofy --toolset build project create coder \
  --preset main-agent \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"
```

`nofy` defaults to `--toolset run`; pass `--toolset build` (or a combination like `--toolset run,build`) for project, release, and package commands. The example above creates a managed source project `coder` from the reference `main-agent` userland preset (omit `--preset main-agent` to create an empty incomplete project without fabricated defaults). Next, patch model/workspace settings with `project patch`, inject secrets via `nofy --toolset ops credential put`, then run `release check`, `release deploy`, and `session send`. See the [module guide](manual/modules.md) and [CLI reference](manual/cli.md). Use `nofy login` to save a [CLI profile](manual/cli.md) that stores only the endpoint and token source.

## 5. Connect Codex through MCP

If Codex is installed, register the stdio server from the repository root (`--toolset run` is the default at `13` tools / `9,139 B`; pass `--toolset run,build` if the client should also author and deploy projects):

```sh
codex mcp add nofy -- "$PWD/target/debug/nofy" mcp serve \
  --transport stdio \
  --toolset run \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"
```

Reload MCP configuration in the client, then discover tools and call `nofy_describe`. A registered configuration alone does not prove business execution; see the [MCP reference](manual/mcp.md) and [real sub-agent run](verification/mcp-sub-agent.md) for the acceptance scope. Other MCP clients use the same command. Streamable HTTP is documented in the [MCP reference](manual/mcp.md).

## 6. Models, isolation, and source delivery

- The registered [main-agent preset](../presets/main-agent/README.md) is the single default source baseline. Complete pi and other reference presets have not been released. For an independent agent with no built-in Agent dependencies, see the [Standalone External Agent Example](../examples/external-agent/README.md).
- Inject model credentials separately through the [private CLI credential interface](manual/cli.md) (`nofy --toolset ops credential put`). Declarations keep references only and secrets never enter MCP payloads.
- [System examples](../crates/nofy-agent-host/examples) and the [contract operation registry](../crates/nofy-protocol/src/operations.rs) (also exported via `nofy contract export`) document native declarations and `nofy.kernel` input/output contracts.
- Source archives contain source and ordinary dependency lists. Users install interpreters, compilers, and libraries; archives have no package-size quota.
- **Linux isolation & cgroup v2**: Linux namespace isolation (`process_namespace` / `resource.process_namespace_limits`, providing namespaces, Landlock, seccomp, per-process limits, and whole-tree exit cleanup) **does not require cgroup v2**. An explicit [cgroup v2 delegation environment](architecture/process-tree-contract.md) is only required for the optional `process_tree` (`resource.process_tree_limits`) aggregate-quota backend.

Access scopes cover the instance; multi-tenant isolation is not provided. This guide uses a loopback listener. The kernel speaks plain HTTP with Bearer tokens, so it refuses a non-loopback `--listen` unless `--allow-non-loopback` is passed; do that only behind TLS termination or a tunnel. Shared source must not contain kernel tokens or model keys.
