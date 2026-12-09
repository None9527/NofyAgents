# Nofy — 让 Agent 开发 Agent

**以声明组合模型、工具、工作流、记忆、权限与会话的 Agent 开发框架。**

给编程 Agent 一个目标，让它通过 CLI 或 MCP 创建声明、组合模块、评测发布并运行验证，再把源码与依赖清单交给你。不同用途的 Agent 共用 Rust 微内核、Loader、执行路径与持久状态。

[开始使用](docs/getting-started.md) · [CLI／MCP 手册](docs/manual/README.md) · [当前版本范围](docs/release-notes.md) · [English](README.md)

> 当前为可使用的开发者预览。工作区收敛至 **18 个 Rust 包五层单向 DAG** 与 **3 个单一二进制**——常驻服务（`nofyd`）、Linux 沙箱守护（`nofy-proc-daemon`）、内置入站 MCP 桥的统一 CLI（`nofy`），并配套纯微内核库（`nofy-agent-host`）、声明式评测晋升门控引擎（`nofy-agent-eval`）及冻结的 L1–L4 基准套件（`benchmarks/`）。

## 已经可以做什么

- **单一 Code-First 契约（`nofy.kernel/v2`，修订 `2.0`）。** 全系统唯一的 **43 项 SDK 操作**（**41 个 MCP 工具** + 2 项 CLI-only 凭据写入：`credential.put`、`credential.delete`）、**2 条 SSE 流**、**45 条挂载路由**与 **21 个错误码**统一定义在 `crates/nofy-protocol`，可离线执行 `nofy contract export` 导出。
- **极简三步构建发布。** `project.create` → `project.patch`（7 个正交 `PatchOp`）→ `release.deploy`（`mode: "activate"`），随后通过 `session.send` 与有界 `run.inspect` / `run.wait` / `run.control`（含短 ID 原子审批续跑）驱动运行。
- **唯一进程内 SDK（`tool.kernel_sdk`）。** 默认 [omni 预设](presets/omni/README.md) 仅挂载单一契约驱动的 `tool.kernel_sdk` 模块，与 CLI/MCP 共享完全同构的工具定义与原生 JSON 参数。
- **声明式评测晋升门控与 L1–L4 冻结基准体系。** `nofy-agent-eval`（`eval.run`、`eval.inspect`、`gate.promote`、`gate.status`、`gate.abort`）支撑版本化 [L1–L4 基准套件](benchmarks/文件说明.md)，配合真实 `nofy-proc-daemon` 沙盒验证器、PR 确定性 Replay 门禁（`scripts/run-benchmarks.py --mode replay`）、Top-N 摩擦根因聚类与客观实测基线（[`benchmarks/baselines/omni.json`](benchmarks/baselines/omni.json)）。
- **超低上下文税 MCP（`nofy mcp`）。** 正交位掩码 `--toolset run|build|eval|ops|full`（默认 `run` 仅 `13` 工具 / `9,139 B`，`build` `18` 工具 / `8,380 B`，`full` `41` 工具 / `22,996 B`，MCP 工具税较 v1 压缩 **91.5%–98.3%**），统一响应信封单次发布在 `nofy://schemas/envelope`，彻底消除 `*_json` 双重字符串载体。
- **全仓零 panic 生产基线。** Workspace 启用 `panic = "abort"`，严格保持 `0/0/0/0/0` 棘轮（`panic` / `unsafe` / `indexing_slicing` / `into_inner` / `allow_bypass`）与 SQLite journal `0/0`。

## 核心概念：目标（Goal）与递归自我改进（RSI）

本框架的递归自我改进不是运行时改写内核，而是一个受控的声明式闭环：

1. **目标驱动。** 给 Agent 一个目标后，内核通过持久化会话（`session.*`）、运行（`run.*`）、预算、检查点与有界子任务跨轮跟踪执行。
2. **声明式改进。** Agent 通过 `nofy.kernel/v2` 操作契约把改进落成数据——工程补丁（`project.patch`）、校验计划（`release.check`）、基线对比评测（`eval.run` / `gate.promote`）、发布激活（`release.deploy`）与导出源码（`project.export`）；常规能力更改不修改内核 Rust，每次调用由内核重新校验授权。
3. **递归结构。** 被开发的 Agent 与开发它们的 Agent 走同一 Loader 与执行路径；[omni 预设](presets/omni/文件说明.md) 本身就是框架上的可编辑声明。

## 快速开始

主要体验环境为 Linux。准备 [Rust 工具链](rust-toolchain.toml)，在仓库根目录编译：

```sh
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
./target/debug/nofy --help
```

启动常驻内核服务 `nofyd` 并探测 `nofy.kernel/v2` 协议：

```sh
./target/debug/nofy describe \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"
```

单轨开发闭环：

```mermaid
flowchart LR
  A[project.create] --> B[project.patch]
  B --> C[release.check / eval.run]
  C --> D[release.deploy / gate.promote]
  D --> E[session.send / run.wait]
  E --> B
  E --> F[project.export]
```

## CLI 使用方法

完整命令、参数与退出码见 [CLI 手册](docs/manual/cli.md)。`nofy` 通过 HTTP 连接 `nofyd`；CLI、HTTP、MCP 与进程内 `tool.kernel_sdk` 共用同一事实源：

```sh
nofy --endpoint http://127.0.0.1:7331 \
     --token-env NOFY_ACCESS_TOKEN <命令组> <子命令>
```

| 常用全局选项 | 语义 |
|---|---|
| `--toolset <profiles>` | 逗号组合位掩码：`run`、`build`、`eval`、`ops`、`full`；默认 `run`（13 项：`meta` + `session.*` + `run.*`） |
| `--token-env` / `--token-file` | 访问令牌来源，互斥二选一 |
| `--config PATH` / `--profile NAME` | 选择客户端连接 profile，不保存令牌正文 |
| `--format json\|text` | 默认 JSON；`text` 供人工阅读 |
| `--input PATH` / `--output PATH` | 从文件或 stdin 读取完整输入对象；输出默认拒绝覆盖已有文件 |
| `nofy contract export` | 离线导出机器可读的 `nofy.kernel/v2` 契约 JSON 与 MCP 字节指标 |

三步构建、发布并运行会话：

```sh
nofy --toolset build project create coder --preset omni
nofy --toolset build project patch coder --ops @ops.json
nofy --toolset build release check --mode plan --source '{"project_id":"coder"}'
nofy --toolset build release deploy --mode activate --source '{"project_id":"coder"}'

nofy --toolset run session send --system coder --program main --text "你好"
nofy --toolset run run wait "$RUN_ID" --mode settled
nofy --toolset run run inspect "$RUN_ID" --view recovery
nofy --toolset run run control "$RUN_ID" --action approve --approval-id "$APPROVAL_ID"
```

凭据正文仅走 CLI-only 的 `nofy --toolset ops credential put` / `credential delete` 入口，永不进入 MCP 或命令行日志。

## MCP 接入方法

完整协议说明见 [MCP 手册](docs/manual/mcp.md)。入站 MCP 桥已直接并入 `nofy`（`crates/nofy-cli/src/mcp.rs`）。`tools/list` 按 `--toolset` 位掩码暴露工具（默认 `run`；`full` 为 41 个 MCP 工具）；统一响应信封 Schema 单次发布在 `nofy://schemas/envelope`。

stdio（Codex 等本地客户端）：

```sh
nofy mcp serve --transport stdio \
  --toolset run \
  --endpoint http://127.0.0.1:7331 \
  --token-env NOFY_ACCESS_TOKEN
```

Streamable HTTP（调用方自带 Bearer 身份）：

```sh
nofy mcp serve --transport http --listen 127.0.0.1:7332 \
  --toolset run,build \
  --endpoint http://127.0.0.1:7331
# MCP 地址：http://127.0.0.1:7332/mcp
```

## 开发与检查

```sh
bash scripts/check-release.sh
NOFY_REQUIRE_SANDBOX=1 python3 scripts/run-benchmarks.py --mode replay
```

`check-release.sh` 集中检查格式、v2 契约双向闭环与 MCP 字节预算（`scripts/verify-contract.py`）、模块仓库同步（`scripts/verify-module-sync.py`）、18 包五层依赖边界（`scripts/verify-framework-boundaries.py`）、`0/0/0/0/0` 零 panic/indexing 棘轮（`scripts/verify-lint-ratchets.py`）、SQLite journal 与平台边界、强杀重启冒烟（`scripts/smoke-kernel.sh`）、全套单测/集成测试以及 L1–L4 确定性 Replay 真实沙盒基准门禁（`scripts/run-benchmarks.py --mode replay`）。

- [冻结基准套件（L1–L4）](benchmarks/文件说明.md)：`nofy.eval/v1` 套件、夹具、PR 确定性重放门禁、实模运行器与客观基线。
- [模块接入](docs/manual/modules.md)：工厂、插槽、依赖与外部实现。
- [Session](docs/manual/sessions.md)：策略、分支与生命周期。
- [MCP](docs/manual/mcp.md)：stdio、Streamable HTTP、位掩码工具集与载荷预算。
- [源码文件说明](文件说明.md)：18 个工作区包与目录职责。

## 许可证

[Apache License 2.0](LICENSE)。第三方代码保留原许可证与署名，见 [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES)。
