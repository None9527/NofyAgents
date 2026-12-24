# Nofy — Agent-Native OS 的最小种子

**用 Rust 构建的持久化用户态微内核、Linux 沙盒守护进程与受控自演进运行时，面向自主 AI Agent 操作系统底座。**

Nofy 既不是替代 Linux 的裸机内核，也不是把运行态塞进脚本内存的传统 Agent 开发框架。它是面向 **Agent-Native 操作系统（Agent-Native OS）的用户态微内核种子**：底部由最小不可变 Rust 微内核负责持久化执行、崩溃无损进程/PTY 隔离、权限地板、Token 预算账本与统一系统调用面（`nofy.kernel`），顶部由声明式用户态通过确定性评测、晋升与自动回滚门禁持续生长。

[快速上手](docs/getting-started.md) · [CLI / MCP 手册](docs/manual/README.md) · [基准与真机评测](benchmarks/文件说明.md) · [版本范围](docs/release-notes.md) · [English](README.md)

---

## 为什么是 Agent-Native OS 的种子（Seed）？

大多数 AI Agent 框架把循环、工具调用、记忆与重试直接耦合在易逝的应用进程里：进程一崩，交互式 PTY 中断、审批重复执行副作用、子代理逃逸预算、自我修改无法安全回滚。

Nofy 将问题彻底切分为**不可变微内核（Immutable Microkernel）**与**可生长用户态（Mutable Userland）**：

| 维度 | 传统 AI Agent 框架 | Nofy（Agent-Native OS Seed） |
| :--- | :--- | :--- |
| **执行与崩溃恢复** | 内存循环，进程重启即丢状态 | **内部状态迁移与审批决策 Exactly-once**（SQLite WAL、检查点、租约隔离、`apr_*`/`hum_*` 幂等键）+ **外部副作用 Effectively-once**（幂等键、`committed_unconfirmed`/`unknown` 回执分类与 4 路 `run.control --action reconcile`：`model` / `hook` / `root_tool` / `child`） |
| **进程与沙盒隔离** | 子进程直挂宿主进程，崩溃连带全断 | 独立 `nofy-proc-daemon`（Linux namespace / Landlock / seccomp）；**强杀 `nofyd` 后持久 PTY 仍存活**且 0 僵尸 |
| **权限边界与账本** | 靠提示词软约束或零散拦截 | 不可被子代理绕过的根 `PolicyFloor`、文件乐观 CAS 防覆写、父子共享预算账本（`budget_accounting_error = 0`） |
| **工具面与 MCP 上下文税** | 多端胶水重复、工具定义动辄数万字节 | 单一 Code-First 系统调用面（`nofy.kernel`）：CLI / HTTP / MCP / 进程内 `tool.kernel_sdk` 100% 同构；位掩码 `--toolset` 在 `run` 模式下仅暴露 `13` 个工具（`9,139 B`），`full` 模式为 `41` 个工具（`23,355 B`） |
| **并发与人机协作** | 单轮阻塞执行 | 多会话并发、轮内 `steer` / `follow_up`、`session.branch` 分支树、`attached` / `background` 并行子代理 |
| **受控自演进（RSI）** | 无门禁直接改提示词或热补丁 | 声明式用户态补丁经独立 `SandboxVerifier`、配对 A/B `eval.run`、原子 `gate.promote` 与自动回滚门禁演进，在途会话零中断 |

---

## 架构总览：内核守边界，用户态靠门禁生长

Nofy 在代码与依赖层面强制隔离**不可变 Rust 微内核**（`crates/*/src/` 零 `omni` 硬编码、零宏耦合）与**声明式用户态**（[`presets/main-agent`](presets/main-agent/README.md) 只是挂载在微内核之上的默认参考用户态）。如需直观验证“内核不依赖官方 Agent、不改一行 Rust 内核代码即可接入独立 Agent”，请参阅完全脱离 `presets/main-agent` 与 `modules/main-agent`、且不传 `--preset-dir`/`--module-dir` 的[独立外部第三方 Agent 示例](examples/external-agent/README.md)。

```mermaid
flowchart TB
  subgraph Surfaces["统一入口面 (100% 同构)"]
    CLI["nofy CLI"]
    MCP["nofy mcp (stdio / Streamable HTTP)"]
    HTTP["HTTP & SSE 客户端"]
    INPROC["进程内 tool.kernel_sdk"]
  end

  ABI["nofy.kernel 系统调用面 (43 ops / 41 MCP 工具 / 2 SSE 流 / 21 错误码)"]

  subgraph Kernel["不可变 Rust 微内核 (nofyd + nofy-agent-host)"]
    RT["持久化运行时 (SQLite WAL / 检查点 / Steer / Branch / 子代理树)"]
    GOV["权限地板与账本 (PolicyFloor / effect-approval / 共享预算)"]
    EVAL["演化门禁引擎 (nofy-agent-eval: SandboxVerifier / 配对 A/B / Gate)"]
  end

  subgraph Isolation["宿主 OS 隔离边界"]
    PROC["nofy-proc-daemon (Linux Namespaces / Landlock / seccomp / 持久 PTY)"]
    NET["GuardedResolver 网络边界 (SSRF 与 DNS 重绑定防护)"]
  end

  subgraph Userland["可生长声明式用户态 (经 patch -> eval -> promote 演进)"]
    MAIN_AGENT["参考用户态 (presets/main-agent)"]
    MODS["声明式模块包 (workspace-files / workspace-command / memory / compaction)"]
    MODELS["多协议模型接入 (OpenAI Chat & Responses / Anthropic / 本地 Qwen, vLLM, sglang)"]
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
  Kernel -. "加载与治理" .-> Userland
  MAIN_AGENT -. "通过系统调用自演进" .-> ABI
```

---

## 核心操作系统原语

1. **单一 Code-First 系统调用面（`nofy.kernel`）与超低上下文税 MCP**
   - 全系统唯一的 **43 项 SDK 操作**（**41 个 MCP 工具** + 2 项 CLI-only 凭据写入：`credential.put`、`credential.delete`）、**2 条 SSE 流**、**45 条路由**与 **21 个错误码**统一定义在 [`crates/nofy-protocol`](crates/nofy-protocol/Cargo.toml)，支持 `nofy contract export` 离线导出。
   - `nofy mcp serve` 通过正交位掩码 `--toolset run|build|eval|ops|full` 按需裁剪工具面（默认 `run` 仅 `13` 工具 / `9,139 B`、`build` `18` 工具 / `8,380 B`、`full` `41` 工具 / `23,355 B`），统一响应信封单次发布在 `nofy://schemas/envelope`，彻底消除 `*_json` 双重编码载体。
2. **崩溃无损的进程与沙盒隔离（`nofy-proc-daemon`）**
   - 独立双 fork 守护进程负责 Linux namespace、Landlock、seccomp 隔离与持久 PTY 托管；`GuardedResolver` 默认阻断 SSRF 与私网越界（显式开启 `allow_insecure_http` / `allow_private_networks` 方可连接本地或内网模型）。
   - 对 `nofyd` 执行 `SIGKILL` 强杀并冷重启后，运行中的持久 PTY 不中断、0 僵尸进程；内核通过 SQLite WAL、检查点、租约隔离与 `apr_*`/`hum_*` 幂等键保证**内部状态迁移与审批决策 Exactly-once**。对于崩溃瞬间结果未确认的外部副作用，内核绝不盲目重放，而是通过幂等键、`committed_unconfirmed`/`unknown` 回执分类与 4 路 `run.control --action reconcile`（`model` / `hook` / `root_tool` / `child`）实现 **Effectively-once** 对账恢复。
3. **持久化执行、流式微批量落盘与多代理并发**
   - `DurableEventSink` 对连续流式 `ModelDelta` 执行单事务微批量刷盘（高吞吐流式 SQLite 写事务缩减 **~97%**，同时保持首字低延迟与严格单调游标）。
   - 原生支持多会话并发、轮内 `steer` / `follow_up`、`session.branch` 隔离分支、推理模型友好型上下文压缩（`context-compaction`），以及基于 `tool.kernel_sdk` + `tool.agent_messages` 的 `attached` / `background` 并行子代理协作与零误差父子账本汇总。
4. **不可绕过的权限地板与乐观 CAS 文件安全**
   - 根 `PolicyFloor`（`policy.tool_scope` + `effect-approval`）无法被子代理或提示词注入绕过；密钥正文仅允许通过 CLI-only 凭据命令写入，永不进入 MCP 载荷或日志。
   - `workspace-files` 强制原子乐观锁（`write_file` 省略 `expected_sha256` 仅允许新建不存在的文件，对已存在文件仍严报 `conflict` 拒绝静默覆写；`edit_file` 要求精确 SHA-256 与精确替换次数）。
5. **门禁驱动的受控自演进（RSI）**
   - 常规演进不修改内核 Rust 代码。`nofy-agent-eval` 为每条评测用例自动重绑隔离工作区、启用字节级 SHA-256 `readonly_paths` 防篡改校验与受控 `approval_policy`（`auto_approve_effects` / `fail_on_pause`）。
   - `EvalDiagnosis (<= 8 KiB)` → `project.patch` → `release.deploy` → 配对 A/B `eval.run` → 原子 `gate.promote`（正向晋升 `Accepted` / 回归自动 `RolledBack`），同时通过 `Turn-Boundary Immutable Pinning` 保证在途旧代会话零打断完成。
6. **模型与推理后端无关（云端与本地大模型全兼容）**
   - 原生内置 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 协议模块，支持主备容灾（`model.fallback`）、场景路由（`model.router`）与有界可重试退避（`model_retry`），已在本地 RTX 5090 `qwen4-35b-a3b` 等 OpenAI 兼容本地推理服务（sglang / vLLM / ninfer / Ollama）与云端网关完成端到端验证。

---

## 3 分钟快速开始

主要运行与沙盒验证平台为 Linux。准备 [Rust 工具链](rust-toolchain.toml)，编译全仓 **3 个二进制**（`nofyd`、`nofy-proc-daemon`、`nofy`）：

```sh
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
./target/debug/nofy --help
```

### 1. 启动常驻微内核服务（`nofyd`）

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

探测连接与实时 `nofy.kernel` 协议：

```sh
./target/debug/nofy describe \
  --endpoint http://127.0.0.1:7331 \
  --token-env NOFY_ACCESS_TOKEN
```

### 2. 三步构建、发布并运行用户态 Agent

```sh
# 基于官方 Nofy Agent 创建声明式工程、打补丁并发布激活
nofy --toolset build project create coder --preset main-agent
nofy --toolset build project patch coder --ops @ops.json
nofy --toolset build release check --mode plan --source '{"project_id":"coder"}'
nofy --toolset build release deploy --mode activate --source '{"project_id":"coder"}'

# 驱动持久化会话与审批续跑
nofy --toolset run session send --system coder --program main --text "检查工作区并给出摘要"
nofy --toolset run run wait "$RUN_ID" --mode settled
nofy --toolset run run inspect "$RUN_ID" --view recovery
nofy --toolset run run control "$RUN_ID" --action approve --approval-id "$APPROVAL_ID"
```

### 3. 以低上下文税 MCP 服务器接入（`nofy mcp serve`）

直接接入 Codex、Claude Code、Cursor 或任意标准 MCP 客户端：

```sh
# stdio 传输（本地客户端）
nofy mcp serve --transport stdio \
  --toolset run \
  --endpoint http://127.0.0.1:7331 \
  --token-env NOFY_ACCESS_TOKEN

# Streamable HTTP 传输（http://127.0.0.1:7332/mcp；调用方自带 Bearer 令牌）
nofy mcp serve --transport http --listen 127.0.0.1:7332 \
  --toolset run,build \
  --endpoint http://127.0.0.1:7331
```

---

## 工程门禁与真实 LLM 实测验证

Nofy 的每一条原语都有静态棘轮、确定性沙盒回放基准与 8 维度真机 LLM 评测套件背书：

| 验证维度 | 命令 / 来源 | 已验证工程保证 |
| :--- | :--- | :--- |
| **工作区与二进制边界** | `scripts/verify-framework-boundaries.py` | **18 个 Rust 包**五层单向 DAG、**3 个二进制**（`nofyd` / `nofy-proc-daemon` / `nofy`）；`crates/*/src/` 零 `omni` 耦合 |
| **零 panic 生产棘轮** | `scripts/verify-lint-ratchets.py` | 全仓 `panic = "abort"`，静态锁死 **`0 / 0 / 0 / 0 / 0`**（`panic` / `unsafe` / `indexing_slicing` / `into_inner` / `allow_bypass`）与 SQLite journal `0/0` |
| **契约与工具 Schema 门禁** | `scripts/verify-contract.py` | 43 SDK / 41 MCP / 45 路由 / 21 错误码双向闭合、MCP 字节预算棘轮、**53 个**工具 `input_schema` 严禁 `required+nullable`（根绝 XML 工具解析死锁），以及活跃文档契约一致性与零断链门禁（Gate 6） |
| **独立外部 Agent 实证** | [`examples/external-agent/README.md`](examples/external-agent/README.md) | 零修改内核 Rust、启动 `nofyd` 不传 `--preset-dir`/`--module-dir` 接入独立第三方 Agent，端到端实证 `PolicyFloor`、`SIGKILL` 恢复、共享预算、`eval.run`/`gate.promote` 与 MCP 互通 |
| **PR 确定性沙盒门禁（L1–L4）** | `NOFY_REQUIRE_SANDBOX=1 python3 scripts/run-benchmarks.py --mode replay` | 冻结 L1–L4 套件与夹具（[`benchmarks/baselines/omni.json`](benchmarks/baselines/omni.json)），真实 `nofy-proc-daemon` 沙盒验证、零预算误差、`<= 8 KiB` 诊断 |
| **8 维度真机 LLM 评测（S1–S8）** | `python3 scripts/run-live-eval.py --base-url ... --model ... --suites all` | 8 维度真机评测体系（[`benchmarks/live/文件说明.md`](benchmarks/live/文件说明.md)）：流式/工具、L1 沙盒与 `readonly_paths` 防篡改、L2 压缩/`steer`/`branch`、L3 多代理并行、L4 RSI 配对 A/B 晋升与自动回滚、真 `SIGKILL` PTY 存活 + 审批幂等恢复与不确定副作用 4 路对账、跨会话记忆与 CLI/MCP/HTTP/SSE 同构、Prompt Injection / SSRF / Rhai / MiniJinja 安全探针 |

本地复跑全量发布门禁与真机 LLM 评测：

```sh
# 全量静态门禁、单测/集成测试、真实沙盒 process_tree、强杀冒烟与 L1-L4 回放门禁
CARGO_NET_OFFLINE=true NOFY_REQUIRE_SANDBOX=1 bash scripts/check-release.sh

# 接通任意本地或云端 OpenAI 兼容模型实跑 S1-S8 全量 8 维度评测
python3 scripts/run-live-eval.py \
  --base-url http://127.0.0.1:30000/v1 \
  --model qwen4-35b-a3b \
  --allow-private \
  --suites all \
  --out-dir /tmp/nofy-live-eval
```

---

## 当前边界与阶段定位

Nofy 处于可用的**开发者预览阶段**，刻意保持 **Seed（最小种子）** 的克制与可审计性：

- **Linux 优先隔离**：完整 namespace + Landlock + seccomp 沙盒隔离面向 Linux；macOS/Windows 处于降级隔离模式。
- **单机常驻微内核**：定位为基于 SQLite WAL 的单机高可靠常驻内核，而非多节点分布式集群调度器。
- **内核极简不膨胀**：桌面/Web UI、垂直领域 Agent 与业务工具包均作为内核之外的声明式用户态或 `nofy.kernel` 客户端存在。

---

## 文档导航

- [快速上手（中文）](docs/getting-started.md) · [Getting Started (English)](docs/getting-started.en.md)
- [CLI / MCP 总手册](docs/manual/README.md) · [CLI 参考](docs/manual/cli.md) · [MCP 接入指南](docs/manual/mcp.md)
- [模块接入](docs/manual/modules.md) · [会话与分支](docs/manual/sessions.md) · [参考用户态（`presets/main-agent`）](presets/main-agent/README.md) · [独立外部第三方 Agent 示例](examples/external-agent/README.md)
- [冻结 L1–L4 基准套件](benchmarks/文件说明.md) · [真机 LLM S1–S8 评测集](benchmarks/live/文件说明.md)
- [源码与目录说明](文件说明.md) · [当前版本范围](docs/release-notes.md)

## 许可证

[Apache License 2.0](LICENSE)。第三方代码保留原许可证与署名，见 [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES)。
