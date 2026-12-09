# 内核控制 MCP 使用手册（`nofy.kernel/v2`）

版本：**`nofy.kernel/v2` / 契约 `2.0`**。入站 MCP 桥使用官方 `rmcp 3.6.0`，已直接并入 `crates/nofy-cli/src/mcp.rs`（`nofy mcp`），复用 `crates/nofy-protocol` 的单一 Code-First 契约源与 `crates/nofy-agent-client`；与 Agent 调用外部服务的出站 MCP 工具源分别管理。

## 正交位掩码工具集与工具税预算

`nofy mcp`、CLI 和客户端 `Engine` 共用 `ToolsetMask` 正交位掩码，通过 `--toolset <profile[,profile...]>` 任意组合，默认 **`run`**：

| Profile | 能力位 | 包含操作 | MCP 工具税门禁预算 |
|---|---|---|---|
| `run`（默认） | `meta + run` | `describe`, `schema`, `session.*` (5), `run.*` (6) | `<= 15` 工具 / `<= 16 KB` |
| `build` | `meta + build` | `describe`, `schema`, `project.*` (6), `release.*` (4), `package.*` (6) | `<= 20` 工具 / `<= 24 KB` |
| `eval` | `meta + eval` | `describe`, `schema`, `eval.*` (2), `gate.*` (3) | 按需组合 |
| `ops` | `meta + ops` | `describe`, `schema`, `package.admin`, `terminal.op`, `resource.*`, `policy.*`, `credential.list` | 按需组合 |
| `full` | 全部 4 位 | 全部 **41 个 MCP 工具**（`credential.put` 与 `credential.delete` 严格为 CLI-only，永不进入 MCP） | `<= 42` 工具 / `<= 48 KB` |

组合示例：`--toolset run,build` 或 `--toolset run,eval`。

## 载荷瘦身 4 条硬规则

1. **禁止逐工具内联 `outputSchema`**：统一响应信封 Schema 仅在 MCP Resource `nofy://schemas/envelope` 发布一次，并在 `ServerInfo.instructions` 简洁声明。
2. **零重复描述尾巴**：每个工具的 `description` 直接取自 `OperationSpec::summary` 的精炼单句。
3. **禁止内联整棵 `Source` 树**：源码与批量 `PatchOp` 细粒度 Schema 通过 `nofy_schema` 按需查询。
4. **扁平原生 JSON 参数**：无 `target: {kind, ...}` 包装，无 `*_json` 双重字符串载体，`readOnlyHint` / `idempotentHint` 直接由 `OperationSpec` 派生。

## 启动 stdio Server

```sh
nofy mcp serve --transport stdio \
  --toolset run \
  --endpoint http://127.0.0.1:7331 \
  --token-env NOFY_ACCESS_TOKEN
```

Codex 配置示例（不会自动写入用户环境）：

```toml
[mcp_servers.nofy]
command = "nofy"
args = ["mcp", "serve", "--transport", "stdio", "--toolset", "run", "--endpoint", "http://127.0.0.1:7331", "--token-env", "NOFY_ACCESS_TOKEN"]
env_vars = ["NOFY_ACCESS_TOKEN"]
```

## 启动 Streamable HTTP Server

```sh
nofy mcp serve --transport http \
  --listen 127.0.0.1:7332 \
  --toolset run,build \
  --endpoint http://127.0.0.1:7331
# MCP 地址：http://127.0.0.1:7332/mcp
```

调用方携带自己的 Bearer 令牌，桥接器透传同一身份访问 `nofyd`。

## MCP 资源与典型调用流

- `nofy://schemas/envelope`：统一 `Envelope` 响应 Schema（单次声明）。
- 三步构建部署（`--toolset build`）：`nofy_project_create` → `nofy_project_patch` → `nofy_release_deploy(mode="activate")`。
- 会话与短 ID 控制（`--toolset run`）：`nofy_session_send` → `nofy_run_wait` → `nofy_run_inspect(view="recovery")` → `nofy_run_control(action="approve", approval_id="apr_...")`（默认 `continue_run: true` 原子续跑）。
- 评测与晋升门控（`--toolset eval`）：`nofy_eval_run` → `nofy_eval_inspect` → `nofy_gate_promote` → `nofy_gate_status`。

实测工具数与序列化字节数由 `nofy contract export` 输出并由 `python3 scripts/verify-contract.py` 门禁强制检验。
