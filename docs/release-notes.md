# 当前发布范围

2026-12-11，开发者预览。CLI 包版本 `0.1.0`，统一单轨协议 `nofy.kernel`，契约修订 `1.0`。源码提交不表示已经发布二进制安装包或包管理器版本。

## 已可使用

- **18 个 Rust 包五层单向 DAG**与 **3 个单一二进制**：常驻微内核守护进程 `nofyd`（`nofy-server`）、独立 Linux 沙箱与持久 PTY 守护进程 `nofy-proc-daemon`（`nofy-sandbox`），以及内嵌 stdio / Streamable HTTP MCP 桥的统一 CLI `nofy`（`nofy-cli`）；工作区强制 fail-stop `panic = "abort"`。
- **单一 Code-First 系统调用面（`nofy.kernel` 修订 `1.0`）**：
  - **43 项 SDK 操作**、**41 个 MCP 工具**（另 2 项 CLI-only 凭据写入：`credential.put`、`credential.delete`，密钥正文永不进入 MCP 载荷）、**2 条 SSE 流**（`run.stream`、`workspace.changes`）、**45 条挂载路由**（另含基础设施探针 `/healthz`）、**21 个标准错误码**（HTTP 状态码与 CLI 退出码双向闭合），以及 **53 个受护工具 `input_schema`**（禁止 `required + nullable` 参数）；
  - 正交位掩码 `--toolset run|build|eval|ops|full` 控制 MCP 工具税（实测 `run`：`13` 工具 / `9,139 B`，`build`：`18` 工具 / `8,380 B`，`full`：`41` 工具 / `23,355 B`），统一响应信封单次发布于 `nofy://schemas/envelope`，支持 `nofy contract export` 离线导出；
  - 唯一进程内 SDK 工厂 `tool.kernel_sdk`，CLI / HTTP / MCP / 进程内调用 100% 同构。
- **持久化执行、崩溃无损隔离与 4 路对账（`reconciliation`）**：
  - 内部状态迁移、审批决策（`apr_*`）与人工门控（`hum_*`）通过 SQLite WAL、检查点、租约隔离与幂等键实现 **Exactly-once**；
  - 外部副作用不盲目重放，通过幂等键、`committed_unconfirmed`/`unknown` 回执分类与 4 路 `run.control --action reconcile`（`model` / `hook` / `root_tool` / `child`）实现 **Effectively-once**；
  - `nofy-proc-daemon` 托管 Linux namespace / Landlock / seccomp 与持久 PTY，强杀（`SIGKILL`）`nofyd` 后运行中的 PTY 不中断、0 僵尸进程。
- **声明式工程、会话与门禁自演进（`nofy-agent-eval`）**：
  - 源码工程三步单轨流（`project.create` → `project.patch` 7 项正交 `PatchOp` → `release.check` / `release.deploy`）与不可变版本化模块仓库（`package.*`）；
  - 5 项会话操作（`session.send` / `session.list` / `session.inspect` / `session.branch` / `session.mutate`）、`run.input`（`steer` / `follow_up` / `host_tool`）与并行 `attached` / `background` 子代理协作（零误差共享预算账本）；
  - `nofy-agent-eval` 提供隔离工作区 `SandboxVerifier`、字节级 SHA-256 `readonly_paths` 防篡改、`approval_policy`（`auto_approve_effects` / `fail_on_pause`）、`<= 8 KiB` `EvalDiagnosis`、配对 A/B `eval.run` 与原子 `gate.promote`（回归自动 `RolledBack`，在途会话 `Turn-Boundary Immutable Pinning`）。
- **参考用户态与零 Omni 独立外部 Agent**：
  - 默认参考用户态 `presets/main-agent`（`main-agent@0.3.3`，历史版本 `omni@0.1.0` 已退出活跃预设注册表）、16 包版本化模块仓库（`modules/module-repository.json`）与可选独立托管入口（`nofy_agent_runtime::managed::run`）；
  - [零 Omni 外部第三方 Agent 示例](../examples/external-agent/README.md)：完全脱离 `presets/main-agent` 与 `modules/main-agent`，启动 `nofyd` 不传 `--preset-dir` / `--module-dir`、零修改内核 Rust 代码即可接入全部 Agent-Native OS 原语。

## 静态门禁与实测验证体系

| 验证层级 | 入口 / 记录 | 已验证范围 |
|---|---|---|
| **生产零容忍静态棘轮** | `scripts/verify-lint-ratchets.py`、`scripts/verify-sqlite-journal.py` | 生产代码保持 **`0 / 0 / 0 / 0 / 0`**（`panic` / `unsafe` / `indexing_slicing` / `into_inner` / `allow_bypass`）与 SQLite journal `0/0` |
| **架构与契约 6 门禁** | `scripts/verify-framework-boundaries.py`、`scripts/verify-contract.py` | 18 包五层依赖闭包、零 `omni` 内核耦合、43/41/45/21 契约闭合、MCP 字节预算、53 个 `input_schema` 护栏及活跃文档契约一致性与零断链（Gate 6） |
| **L1–L4 确定性 Replay 门禁** | [`benchmarks/文件说明.md`](../benchmarks/文件说明.md) | 冻结 L1–L4 `nofy.eval/v1` 套件与 [`benchmarks/baselines/omni.json`](../benchmarks/baselines/omni.json)，真实 `nofy-proc-daemon` `SandboxVerifier`、零预算误差 |
| **S1–S8 真机 LLM 评测** | [`benchmarks/live/文件说明.md`](../benchmarks/live/文件说明.md) | 8 维度真机 LLM 评测：流式工具、L1 沙盒与防篡改、L2 压缩/`steer`/`branch`、L3 并行子代理、L4 RSI 晋升与自动回滚、`SIGKILL` PTY 存活与 4 路对账、跨会话记忆与全接口同构、安全探针 |
| **零 Omni 外部 Agent 实证** | [`examples/external-agent/README.md`](../examples/external-agent/README.md) | 离线确定性模式与真实 LLM 模式双轨实证零 Omni 启动、`PolicyFloor`、`SIGKILL` 恢复、预算账本、`eval.run`/`gate.promote` 与 MCP 互通 |
| **历史专题验收档案** | [CLI／MCP](verification/agent-development-cli-mcp.md) · [Session](verification/session-modularization.md) · [MCP 自主装配](verification/mcp-sub-agent.md) · [内核缺口补齐](verification/kernel-gaps-2026-11-05.md) | 保留历史专项实测记录（每份仅证明其列明范围，不合并伪装为全量通过） |

完整发布门禁由 [scripts/check-release.sh](../scripts/check-release.sh) 驱动，早期专项检查记录保留于[发布检查记录](verification/source-publication.md)。

## 当前边界

- **开发者预览（Seed 定位）**：当前预览不包含已发布的前端 Web/桌面控制台，主要通过 CLI、MCP（stdio / Streamable HTTP）、HTTP/SSE API 与嵌入式 Rust SDK 使用；`nofyd dev-proxy` 仅作开发态反向代理，工作区本地 `web/` 不纳入本预览发布。
- **Linux 优先隔离**：派生进程工具在 Linux 上默认通过 `resource.process_namespace_limits`（user/PID/mount/network namespace + Landlock + seccomp）隔离，**无需 cgroup v2**；cgroup v2 委派仅用于可选的 `resource.process_tree_limits` 整树聚合配额后端。跨平台底座（`nofy-fs`、`nofy-isolation` 等）覆盖 Linux/macOS/Windows 控制面，但 macOS/Windows 的原生工作进程隔离与持久 PTY 尚未实现，按 fail-closed 明确拒绝（见[平台矩阵](architecture/platforms.md)）。
- **单机常驻微内核**：定位为基于 SQLite WAL 的单机高可靠常驻守护进程，不提供多节点分布式集群调度或多租户权限隔离（访问令牌作用域覆盖整个实例）。
- **有限内置预设**：`presets/main-agent` 是当前唯一登记的默认参考用户态；pi、Codex、OpenCode 等完整行为复现预设尚未发布。源码归档只交付声明与普通依赖清单，运行环境（Python、GCC、外部库等）与模型服务由使用者自行准备。

[启动指南](getting-started.md) · [开发手册](manual/README.md) · [零 Omni 外部示例](../examples/external-agent/README.md) · [文件说明](../文件说明.md)
