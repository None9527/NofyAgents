# Agent 开发手册

版本：**`nofy.kernel`**，契约修订 **`1.0`**（43 项 SDK 操作 / 41 个 MCP 工具 / 2 条 SSE 流 / 45 条挂载路由 / 21 个错误码；位掩码 `--toolset` 在 `run` 模式下仅暴露 `13` 工具 / `9,139 B`，`full` 模式为 `41` 工具 / `23,355 B`）。工作区收敛至 **19 个 Rust 包五层单向 DAG**与 **3 个单一二进制**：常驻守护 `nofyd`（`nofy-server`）、Linux 沙箱守护 `nofy-proc-daemon`（`nofy-sandbox`）、内嵌 MCP 桥的统一 CLI `nofy`（`nofy-cli`），配合纯微内核库 `nofy-agent-host`、评测门控 `nofy-agent-eval` 及冻结 L1–L4 基准体系 `benchmarks/`。离线查看机器契约可运行 `nofy contract export`。

| 入口 | 内容 |
|---|---|
| [Nofy Agent](../../presets/main-agent/README.md) | 唯一默认 `main-agent@0.3.5` 预设配置、唯一进程内 `tool.kernel_sdk`、模型供给与上下文压缩（单一事实源） |
| [Nofy Agent 预设说明与提示词](../../presets/main-agent/文件说明.md) | `presets/main-agent/` 目录清单与主提示词（[presets/main-agent/prompt.md](../../presets/main-agent/prompt.md)） |
| [Nofy Agent 源码分发](main-agent-distribution.md) | `scripts/package-main-agent.py` 离线白名单打包、清单与完整性校验 |
| [MCP 装配指南](assembly.md) | 无须框架源码的创建、补丁、部署、运行与排错 |
| [交互进程与网络](process-sessions.md) | PTY、终端回执、stdio MCP 与受控代理 |
| [权限](permissions.md) | 规则、命令分析、审批记忆与撤销（`policy.inspect` / `policy.revoke`） |
| [会话分支](session-branches.md) | `session.branch` 与历史效果边界 |
| [子任务与通信](agent-collaboration.md) | 父运行树内异步子任务（`run.start(scope="attached")`）与根内消息（`tool.agent_messages`） |
| [问询与升级](human-and-escalation.md) | 短 ID `gate_id` 人工答复与 `ticket_id` 模型重试恢复 |
| [输入队列](input-queues.md) | `run.input`（`steer` / `follow_up` / `host_tool`） |
| [模型策略](model-resilience.md) | hosted tools、图片/上下文回退、压缩与重试阶段 |
| [清理](cleanup.md) | `project.delete`、`package.admin(yank\|gc)` 与缓存回收 |
| [CLI](cli.md) | 全局选项、`--toolset` 位掩码、43 项命令、退出码与排错 |
| [模块](modules.md) | 类型、插槽、依赖、源码绑定与外部执行前提 |
| [模块仓库](repositories.md) | 仓库登记、不可变版本、`package.*` 与离线导出 |
| [Session](sessions.md) | SessionPolicy、5 项会话操作（`session.send/list/inspect/branch/mutate`）与生命周期 |
| [MCP](mcp.md) | `nofy mcp` stdio / Streamable HTTP、`--toolset` 位掩码与载荷预算 |
| [Web 客户端协议](client-protocol.md) | `nofy.kernel` HTTP/SSE、游标续读、`ExactU64` 与短 ID 恢复 |
| [协议](protocol.md) | 结果信封、`ExactU64`、`expected_revision`、`idempotency_key` 与错误码 |
| [冻结基准（L1–L4）](../../benchmarks/文件说明.md) | `nofy.eval/v1` 套件、冻结夹具、PR 确定性 Replay 沙盒门禁（`scripts/run-benchmarks.py`）与客观基线 |
| [契约源码](../../crates/nofy-protocol/src/operations.rs) | 单一 Code-First 操作目录与 SSE 流定义（`nofy-protocol`） |
| [文件说明](文件说明.md) | 手册文件职责及证据范围 |

## 安装与连接

```sh
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
./target/debug/nofy --help
./target/debug/nofy contract export
./target/debug/nofy describe \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_ACCESS_TOKEN_FILE"
```

`NOFY_ACCESS_TOKEN_FILE` 指向实际私有令牌文件（Unix 权限 `0600`），也可用 `--token-env NOFY_ACCESS_TOKEN`。启动常驻服务 `nofyd` 时，`access.json` 仅保存令牌环境变量引用与作用域：

```json
[{"token_env":"NOFY_KERNEL_ACCESS","scopes":["read","edit","publish","resources","execute"]}]
```

```sh
./target/debug/nofyd \
  --state-dir "$NOFY_STATE_DIR" \
  --access-file "$NOFY_ACCESS_FILE" \
  --preset-dir "$PWD/presets" \
  --module-dir "nofy=$PWD/modules" \
  --listen 127.0.0.1:7331
```

## 三步单轨开发路径

```mermaid
flowchart LR
  C[project.create] --> P[project.patch]
  P --> V[release.check / eval.run]
  V --> D[release.deploy / gate.promote]
  D --> S[session.send / run.wait]
  S --> R[run.inspect / run.control]
```

源码事实位于 `preset.json` 与显式文件集合；CLI、HTTP、MCP 与进程内 `tool.kernel_sdk` 全部遵循 `crates/nofy-protocol` 的唯一 `nofy.kernel` 契约，并由 `scripts/verify-contract.py` 在 CI 中强制检验零孤立路由与 MCP 字节预算。
