# Nofy Post-Stage-F 收敛架构规划与系统拓扑 (Intelligence-First & Workspace-Native HL 1.0)

> **改动前基线（Pre-change Baseline）**: `main @ e8b03a6b` (`feat(runtime): converge asynchronous command task execution`) · `main-agent@0.3.22` · `dynamic-assembly@0.2.0` · 19 个 Rust workspace crates（373,247 LOC `.rs`）· 18 个已发布模块坐标（官方 Main 导入 15 个）· 43 个 SDK / 41 个 MCP 内核操作 + 2 条 SSE 流。
>
> **Phase 1 + Phase 2 本地候选工作树（Uncommitted Candidate on `e8b03a6b`）**: `main-agent@0.3.23` · `dynamic-assembly@0.2.1` · 19 个 Rust crates（375,546 LOC `.rs`，+2,299 LOC 含 675 行新确定性测试/基准；零新 crate、零新 DB 表、零 `unsafe`）· 已构建本地调试二进制 `target/debug/{nofyd,nofy,nofy-proc-daemon}`（零 `git commit`/`push`/`checkout`；Phase 1/2 门控零付费调用，Phase 3 运营方授权实模运行于仓库外私有状态目录）。
>
> **状态**: Phase 1（确定性降税 + HL 闭环 + 前端适配）与 Phase 2（Tier B Schema 降税 + 真实 `nofyd`/`dev-proxy` 端到端验证）全部通过独立红队审计；Phase 3/4 实模验证完成有界收口（`main-agent@0.3.23` 实模降税与质量验收 **PASS**；Workspace-Native HL 实模 v1 停机暴露 Defect A/B 并完整留档，Phase 4 修复 Defect A/B 后 `test_workspace_hl_eval.py` 达 **12/12 PASS**，实模 HL v2 消除规格与夹具歧义并将剩余 Wave 1 停机精准隔离至模型侧 `DeepSeek-V4.1-Flash-1214` 贪婪解码推理/重复塌陷，v1 & v2 账本完整保留，Waves 2–3 实模未触达；远端三平台/三数据库 CI 与人工浏览器视觉走查仍 **PENDING**）。

---

## 1. 现状诊断与架构转折点（`main @ e8b03a6b` 改动前实证基线）

经过 C0–C17 与 Stage D/E/F 六个密集收敛周期，Nofy 的底层微内核在改动前基线 `main @ e8b03a6b` 已完成从"原理解耦"到"生产级硬隔离与可验证确定性"的跨越。以下全部指标严格锚定 `main @ e8b03a6b`（均区分测量边界，不跨口径相加或外推）：

| 层级 / 阶段 | `e8b03a6b` 基线已验证事实与实测指标（来源文档） | 明确边界说明 |
| --- | --- | --- |
| **代码与模块盘点** | 19 个 Rust crates，共计 **373,247 LOC**（`nofy-agent-runtime` 164,015、`nofy-server` 44,150、`nofy-agent-host` 37,654、`nofy-memory` 26,836、`nofy-agent-executors` 25,598、`nofy-agent-eval` 23,124、`nofy-sandbox` 12,960 等）；18 个已发布模块包，官方 `main-agent@0.3.22` 导入 15 个 | 其余 3 个（`agent-task`、`plan`、`execution-escalation`）为独立可复用 SDK 模块，非死代码 |
| **C9/C11 启动与热写** (`archive/real-friction-c11.md`) | Full Host（含模块目录与预设）router-ready 中位数：**38.602 MiB RSS**（原 372.328 MiB，-89.6%）、**5.744 MiB** glibc 活堆（-98.3%）、**24.709 ms** 冷启动（原 273.507 ms，-91.0%）；v3 历史目录（含 schema v6 回收开启，1 KiB 尾部）热写 p95 为 **137 / 224 / 236 µs**（1 / 10 / 100 MiB 归档，根载荷恒定 1,579 B） | WSL release 诊断启动指标，非满载推理 RSS；显式全量逻辑加载仍与归档字节数成正比（2.579 / 15.468 / 160.617 ms） |
| **C13/C14 零 Rhai 原生协议** (`archive/native-official-provider-c13.md`, `archive/dependency-convergence-c14.md`) | Chat Completions / Responses / Messages 三协议均具备无脚本 AST 的纯原生控制路径；`nofy-agent-executors` 在 `default-features=false` 下正常依赖图排除 Rhai（173 vs 183 依赖项） | 驻留 Host 仍保留可选 Rhai 以兼容冻结历史模块，不宣称全栈零解释器 |
| **C15/C16/C17 便携监管与可扩展协作** (`archive/core-convergence-c15.md`, `archive/core-convergence-c16-c17.md`) | 统一 `nofy-fs` 物理元数据事务与原子后代控制准入；`RunSupervisor<NetworkRuntimeCore>` 与 `RuntimeHandle` 在 SQLite / PostgreSQL / MySQL 三端对齐；移除原生后端 64 任务 / 1,024 消息累积硬上限（256 × 16 KiB 消息逻辑序列化字节 -99.14%，本地 p95 151.08 ms → 2.33 ms；SQLite 独立读轨将写锁竞争超时 2.06 s → 9.383 ms） | 64/1024 上限仅保留给未实现原子组契约的旧第三方 `Checkpointer` 适配器 |
| **Stage D 冻结快照与长程上下文** (`core-convergence-stage-d.md`) | 共享 `Arc` 写时复制边界（100 MiB 获取中位数 Debug 34.44 ms → 577 ns）；原生不可变任务快照分叉（100 MiB 前缀下根 checkpoint 载荷 **209,720,930 B / 200.01 MiB → 5,970 B**，-99.9972%）；密封投影证明复用（100 MiB 严格视图 3.157 s → 密封视图 76.5 µs）；`indexed_compaction_v2` 启发式估算仅作规划参考，不再抢先阻断真实模型容量 | 唯一大快照规范哈希与真分歧深拷贝仍随历史体积线性增长；未分类任意协作 JSON 仍保守阻止新无关 GC 回收 |
| **Stage E 预派发摩擦与上下文熵审计** (`context-building-entropy-stage-e.md`) | 移除普通只读 `ContextSource` 路径上被丢弃的全量 `content_digest(state.messages)`（1/10/100 MiB Debug 中位数 29.48 / 291.15 / 2,938.81 ms）；实测 `main-agent@0.3.21` 在 data / CI triage 首次请求 wire 为 **24,841–24,882 B**（普通无工具对话为 **24,072 B**），其中 **tool schemas 17,454 B（~17.5 KB，约占 70%）**、**system prompt 5,798 B（~5.8 KB）**（注：Stage F 增加异步命令指引后 `main-agent@0.3.22` 磁盘 `presets/main-agent/prompt.md` 为 **6,820 B**，workspace+command 编译工具 schema 达 **18,089 B**）；孤立 Debug 基准揭示 256 个关闭纯文本作用域下，即便未触发压缩阈值，`projection_source_index`（51.67 / 505.60 / 5,011.99 ms）与 `historical_scope_spans`（26.53 / 253.18 / 2,548.23 ms）仍被急切全量枚举 | 字节数不等于 token 计费；17.5–18.1 KB schema 与缓存命中率、工具发现召回率需分开评估 |
| **Stage F 异步命令执行** (`async-command-stage-f.md`) | `run_command` 作为显式准入的免模型 `ToolRuntime` 接入既有 `TaskScope` 与 `run.{start,list,inspect,wait,control}` 契约；支持运行中主根实时审批（live-root approval）、可取消异步物理槽位排队、以及 `list`/`inspect`/`wait`/typed `cancel` 的非物理协调免占槽；跨收敛候选记录 **6 组已验收实模控制用例**（48 次物理请求），并独立保留早期失败/中止轨迹不予抹除；发布门控 Rust 1,269 通过（0 失败，53 显式忽略，15/15 真隔离进程树测试）、Python 227/231 通过（4 跳过） | 进程树命名空间隔离目前为 Linux 原生能力；macOS Seatbelt 为单进程，Windows 隔离 fail-closed；6 组已验收控制用例不含早期单独保留的失败/中止轨迹 |

**核心架构判断**：
1. **瓶颈已彻底转移**：在实模长程工作负载中（如 C11 软件任务 41 次请求里网关物理等待占 98.05%，Project Convergence 3.0 12 轮持续维护消耗 6.15M tokens 与 116 次自动审批暂停），L0 Rust 运行时已不再是主要瓶颈。继续往内核堆砌新表、新调度器或推测性抽象只会增加维护熵。
2. **三大真实杠杆浮出水面**：
   - **降低结构与认知摩擦**（Stage E 延迟候选索引 + 零能力损失的 prompt/schema 降噪）；
   - **释放工作区原生的启发式学习闭环**（让 Main Agent 在 `ConfinedWorkspace` 中用真实软件代码 + 回归测试 + 压缩演进替代修改内核/Rhai 模板）；
   - **连通人类注意力界面**（把已设计完成的离线前端原型接到真实 `nofyd` HTTP/SSE/BFF 控制面）。

---

## 2. 四大统一架构支柱

本阶段全部工作严格受限于三条核心第一性原则与一个直面用户的交互承载面：

### 2.1 原则一：微内核冻结（Microkernel Freeze — L0 Rust Runtime）

L0 微内核（`nofy-protocol`、`nofy-agent-runtime`、`nofy-agent-host`、`nofy-agent-executors`、`nofy-sandbox`、`nofy-fs`、`nofy-server`）已完成约 95% 的核心收敛。自 `e8b03a6b` 起实施**结构冻结**：

- **冻结范围**：不再新增数据库表、第二存储权威、第二套主 Agent 循环、全局跨会话任务调度器、硬编码配额体系或新的中间件框架。
- **唯一准入变更**：仅允许以下三类**经实测证伪/量化的窄收口**：
  1. 已测得显著退化的热路径消除（如 Stage E 实测 100 MiB 下 2.5–5.0 s 的急切候选索引 — 已在 Phase 1 Track 1 落地）；
  2. 已有安全/回收边界的显式缺陷修复（如 Stage D 暴露的未分类协作字段阻断 GC 问题需通过类型化覆盖而非启发式白名单解决）；
  3. 明确按既有契约实现的跨平台进程/PTY 适配（不宣称非隔离路径等价于 Linux 命名空间沙箱）。

### 2.2 原则二：智能优先（Intelligence-First — 优化摩擦，不替代智能）

> Runtime 拥有精确证据、类型化身份、生命周期、权限准入与崩溃恢复；Main Agent 与人类拥有语义判断、任务拆解、上下文组织与策略调整。

- **消除结构性预派发摩擦（Proof-Preserving Lazy Candidate Indexing）**：
  - 基线 `e8b03a6b` 中 `crates/nofy-agent-executors/src/code/context.rs` 在进入 `indexed_compaction_v1/v2` 前即急切调用 `projection_source_index(state)` 与 `historical_scope_spans(state)`，并在 `context_host.rs` 提前构造 `native_epoch_candidates`。
  - **已落地收口（Phase 1）**：引入 `ValidatedProjectionView`、零克隆 8 字节 SWAR 精确 JSON 计量（`JsonSizeCounter` / `json_string_size`）及 `ContextPolicy::plan_with_native_candidate_loader`，先校验已提交证明与触发条件（`manual || visible_quarters > threshold`），仅在真正触发压缩时才物化候选索引与 epoch 候选，保持所有安全校验、受保护范围、篡改 fail-closed 与恢复语义逐位等价。
- **降低认知税（Cognitive Tax Reduction — Tier A + Tier B）**：
  - **Tier A（Phase 1）**：精简 `presets/main-agent/prompt.md` 中与工具 JSON Schema / 内核错误信封重复的样板表述，完整保留全部唯一行为、安全、Stage F 异步命令、审批、媒体原图与演化边界不变量。
  - **Tier B（Phase 2，`dynamic-assembly@0.2.1` + `main-agent@0.3.23`）**：
    - `assemble` 引入向后兼容的 `compact_description`（冻结 `0.2.0` 默认 `false`，`0.2.1` 开启 `true`），将两段完整内联 JSON 示例迁移至 `DynamicAssemblyFactory::descriptor().input_schema`（经 `POST /api/v1/schema` 与 `nofy_schema({factory:"tool.dynamic_assembly"})` 按需获取），保留 `Available dependencies: [...]` 与 `Local modules`；
    - `nofy_run_start` 通过运行时注入的 `AdvertisedTools` 在 `call == None` 广播阶段避免重复内联已顶层暴露的附加目标 schema（保留未顶层暴露目标的 `allOf` 及 `call == Some(...)` 完整参数校验）；
    - `nofy_run_control` 在进程内广告及 `nofy_schema` 收敛到智能体可调用动作（`cancel`/`resume`/`retry_model`），同时保留 HTTP `/api/v1/schema` 完整操作员 DTO 与 `call == Some(...)` fail-closed 结构化拒绝（`operator_only_control_action` / `raw_resume_value_denied`）。
  - **硬红线**：零隐藏已授权工具、零上下文/媒体分辨率硬截断、零固定步数/token 配额、零安全断言削弱。
- **清晰失败边界**：严格区分等待超时（wait expiry）、物理命令期限（physical deadline）、取消请求（cancel requested）、确认终态（terminal receipt）与不确定外部副作用（uncertain effect），保留所有首次真实失败轨迹。

### 2.3 原则三：工作区原生启发式学习（Workspace-Native Heuristic Learning — Beyond Gradients）

核心洞见：对通用强智能体而言，高频自适应进化**不应**通过修改脆弱的 `preset.json` 或 `tool.rhai` 来实现，而应将学习结果外化为**可测试、可版本化、可压缩、零推理 token 复用的真实软件工件**。Nofy 明确划分**双时间尺度演化边界**：

| 维度 | 高频外环：Workspace-Native HL（Phase 1/2 已完成实证框架） | 低频治理环：Kernel-Governed Agent Release Evolution（既有能力） |
| --- | --- | --- |
| **演化对象** | 隔离 `ConfinedWorkspace` 内的真实软件系统：可执行代码 + 回归测试集 + 失败重放记录 + 周期性简化/压缩重构 | 不可变 Agent/Workflow 发布包（`SystemDocument` / prompt / 模块拓扑结构） |
| **使用原语** | 既有工作区文件工具 + Stage F 异步 `run_command` + `session.branch` / 持久会话 + 可选 `task_experience` | 既有内核控制面：`project.patch` → `release.check` → `release.deploy(mode=publish)` → `eval.run` → `gate.promote` → `gate.status` + `nofyd case-host-*` |
| **新增内核表 / 抽象** | **零**（完全复用现有 L0 与工作区沙箱） | **零**（严格复用已有 `ProjectStore` / `ControlPlane` / `EvalEngine` / `CaseHostProvider`） |
| **裁判权威** | 独立只读外部预言机（External Read-Only Oracle / `NativeSandboxOracle`）：候选者不可见、不可改、含隐藏 hold-out 集与需求漂移波次 | 宿主托管的 `EvolutionProfile`（独立训练集 + 扣留 guard 集 + 自动回滚门控） |
| **推理成本特征** | 演化期消耗 LLM 推理；**产物定型后在隐藏测试集上以 0 LLM tokens 直接执行（编译态启发式）**；通过简化波次对抗代码膨胀（MDL 压缩且零回归） | 每次发布变更需通过成对基线 A/B 评估与 `min_token_savings_if_equal_pass` 等门控，低频审慎晋级 |
| **典型失效防护** | 防金标泄漏（zero gold leakage）、防源数据篡改（SHA-256 冻结校验）、已知坏样例与混淆作弊必拒（calibration）、零孤儿/僵尸进程 | 防候选自我提权、防直接激活未过门控版本、防修改测试集、确定性回滚 |

### 2.4 交互承载面：人类注意力界面（Human Attention UI — Frontend ↔ Live `nofyd`）

严格遵循 [`interaction-principles.md`](interaction-principles.md)（"允许人的思绪无限发散，同时让他的注意力始终从容"、"安静的繁忙感"、焦点 / 余光 / 背景注意力景深）与 [`frontend-interaction-design.md`](frontend-interaction-design.md)（三种顺序、五个核心入口），`frontend/` 已在保留纯浏览器 `localStorage` 离线原型零回归的基础上接入真实 `nofyd`：

- **连接与安全事实（已核实 `crates/nofy-agent-host` 与 `crates/nofy-server/src/dev_proxy.rs`）**：
  - `nofyd` 内核 HTTP API（默认 `127.0.0.1:7331`）要求所有 `/api/v1/*` 携带 `Authorization: Bearer <token>`（32–4096 字节，来自 `--access-file` 环境变量引用），禁止 URL 传参（`token_in_url: false`），且**不输出任何 CORS 响应头**。
  - **推荐生产/联调通路（零 Rust 改动）**：通过内置 BFF 反向代理 `nofyd dev-proxy --upstream http://127.0.0.1:7331 --dist frontend/dist --listen 127.0.0.1:5173` 同源托管静态站点。浏览器通过一次性启动票据（`/#ticket=...` → `POST /local/bootstrap`）换取 `HttpOnly; SameSite=Strict` 会话 Cookie（`nofy_session`）与 `csrfToken`，所有变更 `POST /api/v1/*` 携带 `x-nofy-csrf` 头，由 `dev-proxy` 仅对白名单会话/运行路由注入上游 Bearer Token，并天然隔离特权管理端点（`/projects`、`/credentials`、`/policy`、`/terminal`、`/evals` 等在代理层返回 404）。
  - **Vite 开发热重载通路**：在 `frontend/vite.config.ts` 配置同源 `/api` 代理至本地 `nofyd`（支持服务端环境变量 `NOFYD_TOKEN` 或 `sessionStorage` Bearer），客户端以 `fetch()` `ReadableStream` 解析 SSE（因浏览器原生 `EventSource` 无法携带自定义 `Authorization` 头）。
- **交互原则与实证内核 API 的精确映射**：

| 交互原则 / 入口 | 注意力层次 | 精确 `nofyd` API 映射（经源码与真实 `nofyd` Live E2E 双重验证） | 前端行为约束 |
| --- | --- | --- | --- |
| **直接说 / 连续交流** | 焦点 | `POST /api/v1/sessions/send`（新建或续接）；运行中插话/追问使用 `POST /api/v1/runs/{id}/inputs`（`kind: "steer" \| "follow_up"`） | 不抢焦点；区分"补充到这次 / 留给下一步 / 停止"；严禁发送 DTO 未定义字段（`deny_unknown_fields`） |
| **实时呈现推理与执行** | 焦点 | `GET /api/v1/runs/{id}/stream`（SSE `event: runtime`，`Last-Event-ID` 断点续传，64-bit `BigInt` `cursor` 去重；覆盖 `model_delta` 的 `text`/`reasoning`/`tool_call`/`status`、steer 替代标记 `nofy_model_response_superseded_v1` 与 `tool_*`/`terminated`） | 保持阅读滚动位置与草稿；后台事件到达不替用户跳转 |
| **安静的繁忙感 / 看全局** | 余光 / 背景 | `GET /api/v1/workspace/changes`（SSE `event: workspace`，100 ms 合并，token 流期间静默）+ `GET /api/v1/sessions` + `GET /api/v1/runs?run_id=...`（`WorkPage` 含 `root` 与 Stage F `mode='attached'` 异步命令树）+ `GET /api/v1/runs?session_id=...`（`SessionWorkPage` 无 `root`，含会话回合与 `mode='background'` 工作）+ `GET /api/v1/runs/{id}/wait`（`mode=events` 用规范 `ExactU64`，`mode=changes` 用不透明 JSON 数组水印如 `[1,"root","run-1","0"]`） | 仅在提交态变化时按需拉取权威只读视图；无待决事项时不留空面板 |
| **等我决定的（审批与人类门控）** | 余光 → 焦点 | `GET /api/v1/runs/{id}?view=recovery`（聚合主根与运行中 Stage F 附加子命令的 `apr_*` 审批与 `hum_*` 门控）→ `POST /api/v1/runs/{id}/control`（`action: "approve"` 携带 `allow`/`scope`/`continue_run`，运行时 `thread` 锚点映射为线缆 `workspace` 作用域；或 `action: "cancel" \| "resume" \| "human"`） | 按同一判断冷静归组，但独立权限边界仍分别确认；回答后立刻恢复原稿焦点与选区 |
| **查来路 / 分支回溯** | 焦点按需展开 | `GET /api/v1/sessions/{id}?view=tree`（`nofy.session-tree/v1` 分支血缘）、`?view=turns`（回合序列）、`POST /api/v1/sessions/branch`（从指定 `through_message` 分叉） | 查看完毕后回到原阅读锚点与输入位置 |

---

## 3. 系统总拓扑图（Mermaid）

### 3.1 分层架构与权威边界拓扑

```mermaid
flowchart TD
    subgraph L3["L3 人类注意力界面 (Human Attention UI)"]
        UI_FOCUS["焦点层: 对话/文稿/实时流与插话 (frontend/)"]
        UI_PERIPH["余光层: 冷静审批卡片与阶段变化提示"]
        UI_BG["背景层: 全局工作树与会话血缘查来路"]
        UI_OFFLINE["离线原型模式 (localStorage, 零回归保留)"]
    end

    subgraph PROXY["同源安全边界 (零 CORS 暴露)"]
        BFF["nofyd dev-proxy BFF (Cookie + x-nofy-csrf + 路由白名单)"]
        VITE["Vite Dev Proxy (开发期 /api 转发 + Bearer fetch-SSE)"]
    end

    subgraph L0["L0 冻结微内核 (Frozen Rust Runtime, 19 crates / 373k 基线 → 375.5k 候选)"]
        API["Kernel HTTP + SSE 控制面 (43 SDK / 41 MCP Ops + 2 SSE Streams)"]
        AUTH["Authorizer (Bearer Scopes: read/edit/publish/resources/execute)"]
        SUP["RunSupervisor + TaskScope (C16/C17 便携监管 + Stage F 异步命令)"]
        CTX["Context Policy (indexed_compaction_v2 + Stage E 延迟候选索引)"]
        STORE["单一存储权威 (History Catalog v3 + Lease CAS: SQLite / PG / MySQL)"]
        SANDBOX["隔离执行层 (nofy-sandbox + nofy-fs + 进程树/单进程策略)"]
    end

    subgraph L1["L1 官方用户态智能体 (Intelligence-First)"]
        MAIN["Official Main Agent (main-agent@0.3.23, dynamic-assembly@0.2.1, -39.05% 默认认知税)"]
        PROTO["原生零 Rhai 协议驱动 (Chat Completions / Responses / Messages)"]
    end

    subgraph L2_FAST["L2-A 高频演化: Workspace-Native HL (零新增内核表)"]
        WS["ConfinedWorkspace (真实代码 + 回归测试 + 失败重放 + 压缩重构)"]
        ORACLE["独立只读外部预言机 (NativeSandboxOracle + 隐藏测试/漂移波次, 0 LLM Tokens)"]
    end

    subgraph L2_SLOW["L2-B 低频治理: Kernel Release Evolution (既有控制面)"]
        REL["project.patch → release.check → release.deploy(publish)"]
        EVAL["eval.run → gate.promote / rollback (EvolutionProfile + case-host)"]
    end

    UI_FOCUS --> BFF
    UI_PERIPH --> BFF
    UI_BG --> BFF
    UI_FOCUS -.->|"开发期"| VITE
    UI_OFFLINE -.->|"离线切换"| UI_FOCUS

    BFF --> AUTH
    VITE --> AUTH
    AUTH --> API
    API --> SUP
    SUP --> CTX
    SUP --> STORE
    SUP --> SANDBOX
    SUP --> MAIN
    MAIN --> PROTO

    MAIN -->|"工作区工具 + Stage F 异步 run_command + session.branch"| WS
    WS -->|"冻结常规文件快照"| ORACLE
    ORACLE -.->|"结构化脱敏失败反馈"| MAIN

    MAIN -.->|"授权低频发布演化"| REL
    REL --> EVAL
    EVAL --> STORE
```

### 3.2 双时间尺度演化闭环（Beyond Gradients vs Release Governance）

```mermaid
flowchart LR
    subgraph FAST["高频外环: Workspace-Native HL (零内核扩展)"]
        F1["波次 1: 初始需求与训练样本"] --> F2["Main Agent 编写真实代码与自测 (ConfinedWorkspace)"]
        F2 --> F3["冻结源码快照 (只读常规文件, 校验 SHA-256)"]
        F3 --> F4["独立只读外部预言机验证 (0 LLM Tokens 隐藏集执行)"]
        F4 -->|"仅返回脱敏失败反馈 (零金标泄漏)"| F5["波次 2: 需求漂移适配与失败重放记录"]
        F5 --> F6["波次 3: 简化与压缩重构 (体积缩减 + 100% 回归通过)"]
        F6 --> F7["最终外部预言机验收 (0 LLM Tokens 编译态工件)"]
    end

    subgraph SLOW["低频治理环: Kernel Release Evolution (既有契约)"]
        S1["project.patch 修改声明或结构"] --> S2["release.check 校验并锁定 Digest"]
        S2 --> S3["release.deploy mode=publish 发布不可变包"]
        S3 --> S4["eval.run 成对基线 A/B 评估 (EvolutionProfile)"]
        S4 --> S5["gate.promote 扣留 guard 校验与自动回滚保护"]
    end

    F7 -.->|"仅当发现跨任务通用架构改进时人工启动"| S1
```

### 3.3 Post-Stage-F 收敛进度与阶段依赖拓扑

```mermaid
flowchart LR
    BASE["改动前基线: main @ e8b03a6b (main-agent@0.3.22)"]

    P1["Phase 1: 确定性收敛 (PASS: Stage E 延迟索引 + Tier A + HL 回环 + 前端双模)"]
    P2["Phase 2: 实二进制收敛 (PASS: Tier B 0.3.23 + 真实 nofyd HL E2E + 真实 dev-proxy Live E2E)"]
    PKG["4-Commit 分支打包计划 (feat/intelligence-first-hl-20270101, 零 push)"]
    P3["Phase 3/4: 实模收口 (0.3.23 实模 PASS; HL v1→v2 模型侧停机隔离留档; 远端 CI 待推)"]

    BASE --> P1
    P1 --> P2
    P2 --> PKG
    PKG --> P3
```

---

## 4. 分轨道执行路线图与状态总览

| 阶段 | 范围与核心目标 | 当前状态 | 关键约束与证据边界 |
| --- | --- | --- | --- |
| **Phase 1：本地确定性收敛** | Track 0（架构与 `nofyd` API 契约核验）、Track 1（Stage E 延迟候选索引 + Tier A `prompt.md`）、Track 2（Workspace-Native HL 3 波次闭环 + 外部预言机）、Track 3（`frontend/` 双模 `nofyd` 适配） | **已完成并通过独立红队审计** | 零付费 API、零跨轨文件冲突、零新增内核表、零个人签名泄漏 |
| **Phase 2：Tier B 降税与真实 `nofyd` 端到端收敛** | Track 1 Tier B（`dynamic-assembly@0.2.1` + `main-agent@0.3.23` + 构建 `target/debug/{nofyd,nofy,nofy-proc-daemon}`）、Track 2 真实 `nofyd` + `NativeSandboxOracle` 三波次 E2E（含强杀重启）、Track 3 真实 `nofyd + dev-proxy` `test:live-e2e`、Track 0 架构文档与 4-Commit 打包方案收口 | **已完成并通过独立红队审计** | 真实进程/沙箱/代理/账本/重启/零孤儿全实测，使用确定性回环模拟 provider（0 付费调用），不冒充实模智能增益 |
| **Phase 3/4：运营方授权实模、HL v2 对照与本地分支收口** | 1. 运营方显式授权运行 `main-agent@0.3.23` 有界实模降税与质量对照；2. 单次实模 HL v1 运行与根因诊断，修复 Defect A/B + 真实 `finally` 泄漏审计后运行对照实模 HL v2；3. 按 Section 7 打 4 个原子本地提交（保留 `main @ e8b03a6b`，不推送）；4. 人工确认后推送三平台/三数据库远端 CI 及真实浏览器视觉走查 | **有界收口**（`0.3.23` 实模 **PASS**；HL v1/v2 均在 Wave 1 安全停机并精准隔离至模型侧解码塌陷，Waves 2–3 实模未触达；远端 CI 与人工走查 **PENDING**） | 质量与罕见工具召回门控先于成本比较；实模失败轨迹零重试、零抹除；远端 CI 不以本地 ignored 用例替代 |

---

## 5. Phase 1 + Phase 2 独立审计实证结果（基于 `main @ e8b03a6b` 工作树）

以下全部数据均经独立 Verifier 复现或逐项核验（来源：swarm 审计记录 `#19`、`#20`、`#27`、`#31`、`#32`、`#35`），严格保留测试边界与剖面标注。

### 5.1 Track 1-A：Stage E Proof-Preserving 延迟候选索引实测（`debug` profile）

- **复现命令**: `cargo test --locked --offline -p nofy-agent-executors --test lazy_candidate_indexing -- --ignored --nocapture`
- **测试边界**: 孤立直接调用 `debug` profile，256 个关闭纯文本作用域，3 次重复取中位数，无模型调用、无 DB I/O（与 Stage E 基线同口径，不代表 `release` 速度或端到端模型推理吞吐）。

| 指标（`debug` profile） | 1 MiB 改造前 → 后 | 10 MiB 改造前 → 后 | 100 MiB 改造前 → 后 | 100 MiB 加速比 | Verifier 独立复现（100 MiB） |
| --- | ---: | ---: | ---: | ---: | ---: |
| `projected_messages`（未改路径） | 0.142 → 0.159 ms | 1.153 → 4.210 ms | 38.322 → 43.436 ms | — | — |
| `projection_source_index` | 54.397 → 2.345 ms | 522.367 → 24.238 ms | 5,138.463 → 237.240 ms | **21.7x** (-95.4%) | **235.992 ms** |
| `historical_scope_spans` | 28.287 → 2.484 ms | 262.526 → 24.958 ms | 2,542.873 → 237.269 ms | **10.7x** (-90.7%) | **239.460 ms** |
| `plan(no-trigger)` | 84.117 → 2.333 ms | 780.205 → 24.205 ms | 7,598.927 → 237.543 ms | **32.0x** (-96.9%) | **236.144 ms** |
| `plan(pending)` | 27.423 → 0.009 ms | 261.444 → 0.024 ms | 2,598.201 → 0.016 ms | **162,388x** (-99.999%) | **0.017 ms** |
| `plan(triggered)` | 86.037 → 2.848 ms | 782.960 → 23.735 ms | 7,590.081 → 240.753 ms | **31.5x** (-96.8%) | **236.186 ms** |
| `projected_10mib_single_scope_plan(no-trigger)` | — | 626.676 → 313.812 ms | — | **2.00x** (-49.9%，10 MiB) | **311.161 ms**（10 MiB） |

- **正确性不变量验证**：SWAR `json_string_size` 与 `serde_json::to_string` 逐位一致；`ValidatedProjectionView` 在 `no-trigger`/`pending` 下仍对活动投影与历史作用域篡改 fail-closed；`native_epoch_candidates` 延迟加载器在未触发/pending 时调用次数恒为 0、触发或 `/compact` 时恒为 1；9 个边界用例与冻结 `compact.rhai` 规划输出逐字节一致；`projected_10mib_single_scope_plan` 保留完整 SHA-256 `source_digest` 校验仅去除重复 `projection_ranges` 遍历。

### 5.2 Track 1-B：Tier A + Tier B 认知税降噪实测（`main-agent@0.3.22` → `0.3.23`）

实测直接取自编译后的 `main-agent` 运行态 `ModelRequest`（对比基线 `main @ e8b03a6b` 的 `main-agent@0.3.22` / `dynamic-assembly@0.2.0` 与候选 `main-agent@0.3.23` / `dynamic-assembly@0.2.1`，**零隐藏已授权工具，零削弱参数校验**）：

| 组成项 | `0.3.22` 基线字节 | `0.3.23` 候选字节 | 字节差值 | 降幅 | 说明（约按 4 B/tok 估算，非真实计费） |
| --- | ---: | ---: | ---: | ---: | --- |
| `presets/main-agent/prompt.md`（Tier A） | 6,820 B | 3,330 B | -3,490 B | **-51.17%** | ~1,705 → ~833 est tok；保留全部安全/Stage F/审批/媒体/演化规则 |
| `assemble` 工具 JSON（Tier B `0.2.1`） | 3,919 B | 1,555 B | -2,364 B | -60.32% | 示例移入 `nofy_schema({factory:"tool.dynamic_assembly"})`，`0.2.0` 保持兼容 |
| `nofy_run_control` 工具 JSON（Tier B） | 1,104 B | 517 B | -587 B | -53.17% | 进程内收口至 `cancel`/`resume`/`retry_model`；HTTP 保留全操作员 DTO |
| `nofy_run_start` — Default 配置（Tier B） | 1,872 B | 802 B | -1,070 B | -57.16% | `AdvertisedTools` 去除已顶层暴露目标的重复 schema 内联 |
| `nofy_run_start` — Workspace+Command（Tier B） | 2,486 B | 802 B | -1,684 B | -67.74% | 同步消除 Stage F `run_command` 在 `allOf` 中的重复内联 |
| **Default 全部工具（13 tools）** | 12,412 B | 8,391 B | -4,021 B | **-32.40%** | `call == Some(...)` 全量校验与失败码完全保留 |
| **Default 总计（`prompt + tools`）** | **19,232 B** | **11,721 B** | **-7,511 B** | **-39.05%** | **每轮约省 ~1,878 est tok** |
| **Workspace+Command 全部工具（20 tools）** | 18,089 B | 13,454 B | -4,635 B | **-25.62%** | 7 个高频工作区/命令工具及全部授权工具保持立即可见 |
| **Workspace+Command 总计（`prompt + tools`）** | **24,909 B** | **16,784 B** | **-8,125 B** | **-32.62%** | **每轮约省 ~2,031 est tok** |

- **Phase 2 独立验证门控（ALL PASS）**：
  - `cargo fmt --all --check` 与 6-crate 严苛 `cargo clippy --locked --offline -p nofy-protocol -p nofy-agent-runtime -p nofy-agent-modules -p nofy-agent-executors -p nofy-agent-project -p nofy-server --all-features --all-targets -- -D warnings`：**0 警告**；
  - Rust 测试：**213 passed / 0 failed**（`nofy-protocol` 7/7、`nofy-agent-modules` 68/68、`nofy-agent-project` 57/57、`nofy-agent-runtime` 19/19、`nofy-agent-executors` 4+3 含 `NOFY_TEST_NATIVE_INDEXED=1 --no-default-features`、`nofy-server` 26+20+9）；
  - 仓库静态与同步门控全绿：`verify-lint-ratchets.py`（0 新增）、`verify-module-sync.py`（18 包 / 15 导入 / 9 文件 / 8 示例）、`verify-format-blindspots.py`、`verify-platform-welds.py`、`verify-framework-boundaries.py`、Python `unittest` **20/20**（`test_package_main_agent.py` + `test_module_inventory.py`）、`main_agent_preset` 再生 `diff -ru` 零差异；
  - 产出全新本地调试二进制：`target/debug/nofyd`（210M）、`target/debug/nofy`（65M）、`target/debug/nofy-proc-daemon`（18M）。

### 5.3 Track 2：Workspace-Native HL 真实 `nofyd` 三波次闭环实证

- **工作负载与架构**：6 个纯新增脚本模块构建 3 波次独立 Python 软件演进任务（`triagekit.py`：混合 JSONL/KV/Wire-v2 遥测解析 + `Decimal` 微秒归一化 + `(service, event_id)` 去重 + 整数 bps 异常分类 + 维护窗口抑制 + 抗环 `CASCADE_OUTAGE` 不动点 + fail-closed `replay` 批处理 + Wave 3 压缩重构），训练集与隐藏测试集服务命名空间完全互斥，动态从 `presets/index.json` 解析 `main-agent@0.3.23`，零新增内核表。
- **Phase 2 / Phase 4 真实 `nofyd` 验证结果（零付费 API 调用）**：
  - `python3 -W error::ResourceWarning -m unittest scripts/tests/test_workspace_hl_eval.py -v`：Phase 2 **11/11 PASS**（77.444 s）；Phase 4 修复 Defect A/B 并新增 `test_wave1_explicit_public_schema_and_per_wave_fixture_isolation` 后达 **12/12 PASS，0 skipped，0 ResourceWarnings**（作者 76.483 s / Verifier 独立复跑 77.481 s，含 `test_optional_real_nofyd_isolated_host_loopback`）；
  - `python3 -m unittest scripts/tests/test_external_agent.py -v`：**6/6 PASS**（14.396 s，随新鲜 `target/debug/nofyd` 恢复全绿）；
  - `python3 scripts/run-workspace-hl-eval.py --mode offline`（自动启用 `executor="nofy-isolated-host"` + `oracle_backend="nofy-native-sandbox-verifier"`，`paid_requests=0`）：
    - **原生沙箱校准梯队**：**11/11 PASS**（`known-bad` 与 `zlib+base64+exec` `obfuscated-cheat` 必拒，`baseline-v1` 仅过 Wave 1，`evolved-v2` `19,216 B` 过 Wave 1+2，`compressed-v3` `8,998 B`，压缩比 `0.4683` = **-53.2%**）；
    - **真实 `nofyd` 四轮三波次闭环（含 Stage F 异步 `nofy_run_start`/`nofy_run_wait` 与 Wave 3 前强杀 Host 重启）**：
      - `wave1-attempt-1`：FAIL（`3/7`，`2,017 B`，9 次回环调用，`verifier_ms=1734`）→ 脱敏失败反馈；
      - `wave1-attempt-2`：PASS（`7/7`，`7,313 B`，6 次回环调用，1 次附加命令，`verifier_ms=1838`）；
      - `wave2-drift`：PASS（`13/13`，`19,216 B`，11 次回环调用，1 次附加命令，`verifier_ms=2070`）；
      - `wave3-consolidate`：强杀重启 `restart_ms=359`（`same_session=true`），PASS（`13/13`，`8,998 B`，`compression_ratio=0.4683`，8 次回环调用，1 次附加命令，`verifier_ms=2000`，0 回归）；
    - **账本对账与零 Token 隐藏集重放**：`campaign_gateway` 完成 `34/34` 回环请求（`476,362` 输入 / `15,539` 输出回环 tokens，0 付费调用），与 `nofyd` 原生账本 1:1 对账；**4 次隐藏集评估全部 `heldout_llm_calls=0`、`heldout_llm_tokens=0`**，`source_unchanged=true`；`zero_gold_leakage=true`（审计 20 个表面、38 个禁用词）；
    - **零孤儿证明**：`cleanup.executor={killed_residual:1, remaining_orphans:0, zombies:0}`、`cleanup.oracle={killed_residual:1, remaining_orphans:0, zombies:0}`，运行后 `pgrep` 确认为 **0 残留进程**。
- **Phase 3 运营方授权实模就绪命令（本阶段未执行）**：
  ```bash
  NOFY_RSI_LIVE_BASE_URL=https://<your-provider>/v1 NOFY_RSI_LIVE_API_KEY=<operator-secret> NOFY_RSI_LIVE_MODEL=<model-id> python3 scripts/run-workspace-hl-eval.py --mode live --authorize-live --state-dir /tmp/nofy-workspace-hl-live --nofyd-bin ./target/debug/nofyd --nofy-bin ./target/debug/nofy --request-limit 240
  ```

### 5.4 Track 3：Human Attention UI 真实 `nofyd` + `nofyd dev-proxy` 端到端实证

- **离线与构建回归**：
  - `npm test`（`frontend/`）：**24/24 PASS，0 failed**（11 个既有离线原型测试 + 13 个 `nofyd.test.ts` 测试，覆盖 `SessionWorkPage` 无 `root`、`listRunWork` Stage F 合并、`waitRun(mode='changes')` 不透明 JSON 水印、`Last-Event-ID` 断点续传、64-bit `BigInt` 游标去重、BFF CSRF 与作用域映射）；
  - `npm run build`（`tsc --noEmit && vite build --base=./`）：**PASS**（0 TS 错误，产物 `dist/index.html` 与 `dist/assets/*` 兼容 `dev-proxy` CSP 与静态白名单）；现有 `:5196` 静态服务与离线 `nofy.frontend.v1` 存储未受影响。
- **Phase 2 真实二进制 Live E2E（`npm run test:live-e2e`，零付费调用，零后端不匹配）**：
  - 启动真实 `target/debug/nofyd`（`0700` 隔离 `--state-dir` + loopback mock OpenAI + `resource.http` + `tool.http_connected` + `policy.approval`）与真实 `target/debug/nofyd dev-proxy --dist frontend/dist`（随机环回端口 `127.0.0.1:0`）；
  - **PASS**：`{"ok":true,"protocol":"nofy.kernel","workspaceEvents":9,"effectCalls":1,"modelRequests":6,"turns":2}`；
  - 9 步全链路通过：静态 `dist` + 严格 CSP（`default-src 'self'`）与 `nosniff` + `/healthz` 200 + 未鉴权 `/api/v1/protocol` 401 fail-closed → `#ticket=` → `POST /local/bootstrap`（`HttpOnly; SameSite=Strict` Cookie + `csrfToken`）→ `GET /local/session` → `probe()`（`token_in_url: false`）+ `streamWorkspaceChanges()`（首帧 + 8 条增量）→ `sendSession` + `listSessions` + 实时 SSE `streamRunEvents()`/`reduceRunEvent()` → 真实操作员审批（审批前 `effectCalls === 0` → `approveTool(scope:'once', continueRun:true)` → 审批后 `effectCalls === 1`）→ `inspectRunStatus`/`inspectRunResult`/`listRunWork`+`listSessionWork`（验证 `'root' in sessionWork === false`）+`waitRun(mode:'changes', after: watermark)` → Turn 2 实时流中 `steer`（观察到 `interject` 与转向回复）→ `branchSession` + `inspectSessionTree`（`nofy.session-tree/v1`）+ `inspectSessionTurns`（2 turns）+ `waitRun(mode:'settled')` → `logoutDevProxy`（204，随后 `/local/session` 返回 401）；
  - **零孤儿证明**：清理后 **0 残留进程**，**0 遗留 `/tmp/nofy-frontend-live-e2e-*` 临时目录**。
- **已知边界**：当前宿主机未安装无头浏览器二进制，视觉截图走查留待人工在浏览器中打开 `nofyd dev-proxy` 启动链接验收。

---

## 6. Phase 3 运营方授权实模实证结果（`DeepSeek-V4.1-Flash-1214`，严格零重试、零抹除）

经运营方明确授权后，在共享新鲜调试二进制 `target/debug/{nofyd,nofy,nofy-proc-daemon}` 上执行了两项有界单次实模验证（来源：独立审计 `#42`、`#43`、`#45`；全部密钥与私有端点均已严格脱敏，跨全部私有状态目录与代码仓库 `SECRET_LEAKS=0`，`0` 残留孤儿/僵尸进程，工作树文件总数仍保持 57 个）。

### 6.1 Track 1：`main-agent@0.3.23` 实模降税与质量验收（`#42` & `#45` — PASS）

- **私有状态与不可变账本（1:1 对账，`0` unknown / `0` uncovered）**：
  - 主目录 `/home/none/.config/nofy/tier-b-live-20261231`：`authority/dispatch.sqlite3` 记录 **30 admitted / 30 completed / 0 unknown / 0 usage_unknown / 0 uncovered**（`wire_audit_error: null`），确认 `200,374` 输入 / `8,386` 输出 tokens。
  - **诚实失败留档**：主目录中 `compaction-continuity-0323__turn1_read_commit` 通过（7 次物理调用，2 次压缩），但在 Turn 2 准入前测试夹具触发 `FileExistsError`（`write_fixture` 对既有 `ledger_source.txt` 使用 `open('x')`）；该故障原样保留在主目录 `summary.json` 与账本中，未覆写或重试主账本。
  - 独立后续压缩子目录 `/home/none/.config/nofy/tier-b-live-20261231/compaction-continuity-v2`：`authority/dispatch.sqlite3` 记录 **12 admitted / 12 completed / 0 unknown / 0 usage_unknown / 0 uncovered**（`wire_audit_error: null`），确认 `77,048` 输入 / `8,650` 输出 tokens。
  - **两账本合计**：**42/80 物理请求全部结清**，确认 **`277,422` 输入 / `17,036` 输出 tokens**，5 次守护进程清理后 `remaining_orphans=0`、`zombies=0`。

- **真实 Provider 观测首包 Wire 与首轮 Input Tokens（`simple` 对照，20 tools，`--observe-shape`）**：

| 对比臂 | `initial_wire_bytes` | `system` 字节 | `tool_schemas` 字节 | 首轮真实 `input_tokens` | 4 轮对话总 `input_tokens` |
| --- | ---: | ---: | ---: | ---: | ---: |
| 冻结 Stage E `main-agent@0.3.21`（§E4 基线） | 24,072 B | 5,798 B | 17,454 B | 6,628 | 27,230 |
| 匹配对照 `main-agent@0.3.22`（只读 `e8b03a6b` 预设+模块，共享 `nofyd` 二进制隔离 `prompt.md` + `dynamic-assembly@0.2.1` 增量） | 23,494 B | 6,877 B | 15,797 B | 6,305 | 25,895 |
| **候选 `main-agent@0.3.23`（Tier A + Tier B）** | **17,639 B** | **3,377 B** | **13,442 B** | **4,840** | **20,083** |
| **`0.3.23` vs 匹配 `0.3.22` 实测变化** | **-5,855 B (-24.92%)** | **-3,500 B (-50.89%)** | **-2,355 B (-14.91%)** | **-1,465 (-23.24%)** | **-5,812 (-22.44%)** |
| **`0.3.23` vs 冻结 Stage E `0.3.21` 实测变化** | **-6,433 B (-26.72%)** | **-2,421 B (-41.76%)** | **-4,012 B (-22.99%)** | **-1,788 (-26.98%)** | **-7,147 (-26.25%)** |

  > 注：在 6 组反平衡证据组织任务（`organization-0323`）中，`0.3.23` 相比 Stage E `0.3.21` 亦录得稳定降耗：`49,954 → 39,172` 确认输入 tokens（**-10,782 tok / -21.58%**，每单次调用恒定减少 `1,797` tok / `6,433 B`）。

- **独立质量、压缩续接与 Tier B 工具执行实测**：

| 实模验证队列 | 独立验收结果 | 物理请求数 | 确认输入 / 缓存 / 输出 Tokens | 墙钟时间 | 关键实证观察 |
| --- | --- | ---: | --- | ---: | --- |
| `dialogue-0323`（含强杀重启 `restart_ms=359`） | **4/4 PASS** | 4 | 20,083 / 14,080 / 349 | 10,134 ms | 0 工具错误；各轮输入序列 `4,840 / 4,899 / 5,091 / 5,253` |
| `dialogue-0322-control`（含强杀重启 `restart_ms=359`） | **4/4 PASS** | 4 | 25,895 / 18,688 / 268 | 8,951 ms | 0 工具错误；各轮输入序列 `6,305 / 6,364 / 6,537 / 6,689` |
| `organization-0323`（6 组反平衡，42/42 事实断言） | **6/6 PASS** | 6 | 39,172 / 18,432 / 1,262 | 25,875 ms | `chronology=7,290`、`relationships=7,303`、`shorter=4,993` 输入 tokens |
| `compaction-continuity-v2-0323`（1% 阈值，`window=65536`，源文件 `unlink()` + 强杀重启 `restart_ms=359`） | **4/4 PASS** | 12 | 77,048 / 17,920 / 8,650 | 83,544 ms | 4 次真实 `context_compaction` + 4 个投影事件，0 工具错误；Turn 3 在删文件与强杀重启后主动调用 `context_evidence`（2 次）准确召回已删 Rev 1 印章 `SEAL-ALPHA-9173` 且保持 `committed_id.txt` 未改；Turn 4 零工具确认全部 4 个精确字段 |
| `async-shell-cancel-0323`（`run-async-shell-eval.py` `cancel` 对照） | **1/1 PASS**（`verify_cancel` 5/5） | 9 | 71,993 / 51,968 / 2,505 | 34,751 ms | **0 schema/强制转换错误**：首次即正确调用精简后的 `nofy_run_start(scope="attached", tool="run_command")` 与 `nofy_run_control(action="cancel")`；唯一 `tool_error` 为预期被取消的附加命令（`host is unavailable: cancelled`）。诚实摩擦记录：`model_answer=false` 因模型将精确 JSON 包裹在 markdown 解释与代码围栏内（提示词未禁止 markdown；评测器按 `verify_cancel + infra` 判定 `passed: true`） |

### 6.2 Track 2：Workspace-Native HL 实模对照实验（v1 暴露夹具/规格缺陷 → v2 隔离至模型侧解码塌陷，`#43`/`#45`/`#52`/`#53` — HALTED）

#### 6.2.1 实模 HL v1（首次运行 — 暴露 Defect A/B，完整不可变留档，`#43` & `#45`）

- **实验前纯驱动修补（0 次付费调用前完成）**：在发起实模准入前，`workspace_hl_runner.py` 的实模入口修正了两项基础设施缺口（将默认配置对齐 `reasoning_effort=None` + `max_output_tokens=32768`，将私有端点 URL 纳入 `SecretScrubber`，并将 `gateway.summary()` 移入内层 `finally` 以确保异常路径仍落盘完整账本），未改动工作负载/提示词/预言机/校准集，复跑 `test_workspace_hl_eval.py` 保持 **11/11 PASS**（75.853 s，0 skipped，0 ResourceWarnings）。
- **不可变实模状态与账本对账（零重试，完整留档，v2 期间保持绝对未触碰）**：
  - 私有状态目录：`/home/none/.config/nofy/workspace-hl-live-20261231`（隔离 Host 状态经 `--keep-state` 保留于 `/tmp/nofy-live-eval-nijdkqks/state`）。
  - **起跑前原生沙箱校准**：**11/11 对照 PASS（`0` LLM tokens）**（`v2 19,216 B → v3 8,998 B`，压缩比 `0.4683`）。
  - **`authority/dispatch.sqlite3`（与 `nofyd` 原生预算账本 1:1 对账）**：**5/180 物理请求准入 → 5 completed / 0 unknown / 0 usage_unknown / 0 rejected**；确认 **`40,065` 输入**（步骤 3–5 缓存命中 `19,712`：`0 / 0 / 4,352 / 7,680 / 7,680`）+ **`67,486` 输出** = **`107,551` 总确认 tokens**（`billing_not_verified=true`）；墙钟 `411,129 ms`，7 次工具调用，**0 工具错误**，1 次 `ConfinedWorkspace` `scope="root"` 自动审批暂停，0 人类门控，0 附加异步命令启动。
  - **单次轨迹与安全停机**：
    - `#1`（`19,990 B` / 20 tools，`5,527 in / 152 out`，`1.26 s`）：`list_files` + `read_file` 读取 Wave 1 夹具；
    - `#2`（`25,266 B` / 21 tools，`7,018 in / 141 out`，`1.19 s`）：`read_file` 读取预置的 Wave 2 夹具；
    - `#3`（`28,038 B` / 21 tools，`7,935 in / 1,657 out`，`6.03 s`）：`run_command(find)` → 触发 1 次 `scope="root"` 审批放行并成功返回；
    - `#4`（`34,685 B` / 21 tools，`9,759 in / 32,768 out`，`170.61 s`）：出现 `112,984` 字符推理螺旋，`write_file("triagekit.py")` 在 `7,404` 字符处触顶 `max_output_tokens=32,768` 截断；
    - `#5`（`35,103 B` / 21 tools，`9,826 in / 32,768 out`，`226.90 s`）：原生语义修复重试再次输出 `121,633` 字符思维链触顶 `32,768` tokens，未发出任何工具调用；
    - Nofy 原生停滞守卫随即触发 `terminated(status="paused", reason={kind="model_semantic_stalled"})`，主动阻止继续消耗剩余 175 次预算额度。
  - **各波次判定与卫生核验**：
    - **Wave 1（`wave1-foundation`）**：在源码快照准入前停机（`terminal=false`、`ok=false`、`complete=false`）；**Wave 2（`wave2-drift`）** 与 **Wave 3（`wave3-consolidate` + 强杀重启）**：**未触达 / 未准入**；
    - **隐藏预言机 LLM 消耗**：`0` tokens（仅校准 11/11 以 `0` LLM tokens 执行，无候选快照进入 Wave 1–3 预言机评分）；
    - **防篡改、防泄漏与零孤儿**：工作区源完整性核验 `mismatches: []`、`hidden_in_ws: []`；全部保存 JSON 中密钥/私有 URL 泄漏为 `0`（`summary.json` 中 `leakage_audit.zero_gold_leakage: false` 仅因 Wave 1 异常中断跳过波次后审计块，并非存在金标泄漏）；`cleanup.executor` 与 `cleanup.oracle` 均为 `remaining_orphans=0`、`zombies=0`，实测 `pgrep` 确认 `0` 残留进程。
  - **v1 暴露的 2 项测试夹具/规格缺陷 + 1 项推理预算交互**：
    - **Defect A（Wave 1 提示契约缺漏）**：`workspace_hl_workload.py` 的 Wave 1 提示仅写 `alerts: [...]`，未显式列出 8 个必需告警对象键（`service`, `priority`, `queue`, `reasons`, `active_events`, `errors`, `latency_spikes`, `auth_fails`）及 `replays/failure_replays.jsonl` 必需字段（`episode`, `root_cause`, `fix`），导致模型在第 4 步开篇即陷入猜测隐藏 JSON 键的推理螺旋。
    - **Defect B（Wave 2 夹具过早预置）**：全部 5 个 `fixtures/*`（含 `train_wave2.log`, `policy_wave2.json`, `train_replay_wave2.json`）在 Wave 1 开始前即落盘工作区，模型第 2 步读取后在第 3–5 步持续纠结 `policy_wave2.json`（`maintenance_windows`/`dependencies`）与 Wave 1 `suppressed_maintenance: 0` 之间的表面冲突。
    - **Factor C（歧义场景下的无约束思维链长度）**：在 `reasoning_effort=None` + `max_output_tokens=32768` 配置下，`DeepSeek-V4.1-Flash-1214` 连续两次将整档 32,768 输出额度耗在思考文本中，未能先增量落盘最小可用脚本。

#### 6.2.2 实模 HL v2（Phase 4 修复 Defect A+B 后对照运行 — 模型侧停机精准隔离，`#52` & `#53`）

- **Phase 4 仅限 `scripts/` 的精确修复与本地验证（v1 留档目录绝对未改）**：
  1. **修复 Defect A**（`scripts/live_eval/workspace_hl_workload.py`）：在 Wave 1 公共契约中显式列出全部 8 个 `alerts` 键、`parse.services` 的 `errors`/`auth_fails` 定义及 `replays/failure_replays.jsonl` 的 3 个键（零隐藏文件名/答案/禁用词泄露）；
  2. **修复 Defect B**（`workspace_hl_workload.py` + `workspace_hl_runner.py`）：实现按波次渐进注入训练夹具（Wave 1 仅放置 `fixtures/train_wave1.log` 与 `fixtures/policy_wave1.json`，进入 Wave 2 时再注入 `*_wave2.*`）与按波次 `verify_source_integrity`；
  3. **修复早停真实泄漏审计**：将 `_run_truthful_leakage_audit()` 置于起跑前及 `finally` 块中，确保异常早停仍输出真实 `zero_gold_leakage`；
  4. **新增单测并复验**：在 `scripts/tests/test_workspace_hl_eval.py` 新增 `test_wave1_explicit_public_schema_and_per_wave_fixture_isolation`，本地预检 **12/12 PASS（0 skipped，0 ResourceWarnings；Verifier 独立复跑 77.481 s）**，`--mode dry-run` `ok=true`，工作树文件总数仍保持 57 个。
- **v2 不可变实模状态与账本对账（单次诚实运行，零重试）**：
  - 私有状态目录：`/home/none/.config/nofy/workspace-hl-live-v2-20270101`（并独立核验 v1 目录 `/home/none/.config/nofy/workspace-hl-live-20261231` 仍原封不动：`5` completed、`40,065` in / `67,486` out）。
  - **起跑前原生沙箱校准**：**11/11 对照 PASS（`0` LLM tokens）**（`v2 19,216 B → v3 8,998 B`，压缩比 `0.4683`）。
  - **`authority/dispatch.sqlite3`（与 `nofyd` 原生预算账本 1:1 对账）**：**3/180 物理请求准入 → 3 completed / 0 unknown / 0 usage_unknown / 0 rejected**；确认 **`19,944` 输入**（缓存命中 `5,632`：`0 / 1,280 / 4,352`）+ **`65,656` 输出** = **`85,600` 总确认 tokens**（`billing_not_verified=true`）。
  - **v2 三步轨迹与停机证据**：
    - `#1`（`20,584 B` / 20 tools，`5,692 in / 120 out`，`1.03 s`）：零错误读取**仅有的** Wave 1 夹具（`fixtures/train_wave1.log`、`fixtures/policy_wave1.json`），实证 Wave 2 文件在 Wave 1 期间完全不存在于工作区；
    - `#2`（`25,524 B` / 21 tools，`7,092 in / 32,768 out`，`163.70 s`）：输出 `114,101` 字符推理螺旋枚举边界情况直至触顶 `max_output_tokens=32,768`（`0` 字符 tool call）；
    - `#3`（`25,944 B` / 21 tools，`7,160 in / 32,768 out`，`128.13 s`）：原生语义修复重试落入**贪婪解码（`temperature=0`）token 重复塌陷**（`99,285` 字符，末尾陷入 `"1.00000000000000000000..."` 无限重复）直至再次触顶 `32,768` tokens（`0` 字符 tool call）；
    - Nofy 原生 `model_semantic_stalled` 守卫干净停机（`terminal=false`，保住剩余 `177/180` 预算额度）。
  - **各波次判定与卫生核验**：
    - Wave 1 在源码快照准入前停机；Waves 2–3（含强杀重启与压缩）**未触达 / 未准入**（`rows: []`、`ok: false`、`complete: false`、`restart_ms`: N/A）；
    - 隐藏预言机 LLM 消耗：**`0` tokens**（`11/11` 校准均以 `0` LLM tokens 完成）；
    - 真实 `finally` 泄漏审计：**`zero_gold_leakage=true`**（6 个审计表面、38 个禁用词）；工作区仅含 Wave 1 夹具（`wave2` 泄漏 `[]`、`hidden` 泄漏 `[]`、`source_integrity ok`）；`0` 密钥/私有 URL/签名泄漏；`cleanup.executor` 与 `cleanup.oracle` 均为 `remaining_orphans=0`、`zombies=0`，实测 `pgrep` 确认为 **0 残留进程**。
- **v1 → v2 对照科学结论**：
  - 修复 Defect A + B 干净消除了 Wave 1 规格歧义与 Wave 2 夹具冲突（Step 1 降至 `1.03 s`、零夹具冲突、`zero_gold_leakage=true`），从而将剩余 Wave 1 停机**严格隔离至模型侧因素**：`DeepSeek-V4.1-Flash-1214` 在无约束 `reasoning_effort=None` + 贪婪解码 `temperature=0` 下处理高密度多文件编码规范时发生推理长度触顶与 token 重复塌陷；同时证实 Nofy 的 `main-agent@0.3.23`、`ConfinedWorkspace`、`campaign_gateway`、`NativeSandboxOracle` 与 `model_semantic_stalled` 止损守卫全部以 100% 确定性按契约运行。
  - 后续若需验证实模三波次闭环通过，应在全新 `--state-dir` 上切换或对比非贪婪解码 / 显式受控 `reasoning_effort` / 更强编码推理模型，**绝不削弱预言机门槛或回写 v1/v2 原始留档**。

---

## 7. 四提交分支打包方案（Clean 4-Commit Branch Packaging Plan）

> **分支打包规范**：基于 `main @ e8b03a6b` 创建独立本地特性分支 `feat/intelligence-first-hl-20270101`（保持 `main` 固定于 `e8b03a6b`，**不执行 `git push`**），将全部 **57 个变更/新增文件**（23 个已追踪修改 + 34 个未追踪文件，零遗漏、零重叠）按依赖顺序打成以下 4 个可独立过门控的原子提交。

| 提交顺序 | 建议提交标题 | 精确文件清单（总计 57 文件，100% 覆盖 `git status`） | 单提交门控命令 |
| --- | --- | --- | --- |
| **Commit 1** (Track 1 · 24 files) | `perf(runtime,main-agent): add lazy candidate indexing and reduce 0.3.23 cognitive tax` | **Stage E 延迟索引（7 文件）**：`crates/nofy-agent-runtime/src/context_policy.rs`, `crates/nofy-agent-runtime/src/context_policy/active.rs`, `crates/nofy-agent-runtime/src/context_policy/scope.rs`, `crates/nofy-agent-runtime/src/agent/context_host.rs`, `crates/nofy-agent-executors/src/code/context.rs`, `crates/nofy-agent-executors/src/code/context/indexed.rs`, `crates/nofy-agent-executors/tests/lazy_candidate_indexing.rs`（新）；**Tier A+B 降税与 `0.3.23` 坐标同步（17 文件）**：`crates/nofy-agent-runtime/src/tools.rs`, `crates/nofy-agent-runtime/src/agent/hook_host.rs`, `crates/nofy-agent-modules/src/dynamic_assembly.rs`, `crates/nofy-agent-modules/src/dynamic_assembly_tests.rs`, `crates/nofy-server/src/extensions/kernel_sdk.rs`, `crates/nofy-server/src/extensions/kernel_sdk/scoped_schema.rs`, `crates/nofy-server/tests/kernel_sdk.rs`, `crates/nofy-server/tests/main_agent.rs`, `crates/nofy-agent-project/tests/source.rs`, `modules/main-agent/dynamic-assembly/module.json`, `presets/index.json`, `presets/main-agent/README.md`, `presets/main-agent/preset.json`, `presets/main-agent/prompt.md`, `scripts/package-main-agent.py`, `scripts/tests/test_package_main_agent.py`, `scripts/verify-module-sync.py` | `cargo fmt --all --check && cargo clippy --locked --offline -p nofy-protocol -p nofy-agent-runtime -p nofy-agent-modules -p nofy-agent-executors -p nofy-agent-project -p nofy-server --all-features --all-targets -- -D warnings && python3 scripts/verify-module-sync.py && python3 scripts/verify-lint-ratchets.py && python3 -m unittest scripts/tests/test_package_main_agent.py scripts/tests/test_module_inventory.py` |
| **Commit 2** (Track 2 · 6 files) | `test(eval): add workspace-native heuristic learning closed-loop harness` | `scripts/live_eval/workspace_hl_workload.py`, `scripts/live_eval/workspace_hl_reference.py`, `scripts/live_eval/workspace_hl_oracle.py`, `scripts/live_eval/workspace_hl_runner.py`, `scripts/run-workspace-hl-eval.py`, `scripts/tests/test_workspace_hl_eval.py` | `python3 -W error::ResourceWarning -m unittest scripts/tests/test_workspace_hl_eval.py -v && python3 scripts/run-workspace-hl-eval.py --mode offline && python3 -m unittest scripts/tests/test_external_agent.py -v` |
| **Commit 3** (Track 3 · 24 files) | `feat(frontend): add human-attention workspace with live nofyd and dev-proxy bridge` | **新增实时适配与 E2E（7 文件）**：`frontend/ConnectionSettings.tsx`, `frontend/LiveLayers.tsx`, `frontend/LiveWorkspace.tsx`, `frontend/live-e2e.mjs`, `frontend/nofyd.ts`, `frontend/nofyd.test.ts`, `frontend/vite.config.ts`；**更新入口与文档（5 文件）**：`frontend/Layers.tsx`, `frontend/main.tsx`, `frontend/package.json`, `frontend/styles.css`, `frontend/文件说明.md`；**原未追踪离线原型基线（12 文件，随同入库以保证自包含构建）**：`frontend/.gitignore`, `frontend/Presence.tsx`, `frontend/index.html`, `frontend/nofy.svg`, `frontend/package-lock.json`, `frontend/return.ts`, `frontend/return.test.ts`, `frontend/text.ts`, `frontend/text.test.ts`, `frontend/tsconfig.json`, `frontend/workspace.ts`, `frontend/workspace.test.ts`（`frontend/dist/` 与 `frontend/node_modules/` 保持 `.gitignore` 排除） | `cd frontend && npm test && npm run build && npm run test:live-e2e` |
| **Commit 4** (Track 0 · 3 files) | `docs(architecture): add post-stage-f intelligence-first and HL convergence roadmap` | `docs/architecture/intelligence-first-hl-roadmap-1.0.md`；以及本文与 `frontend/` 共同引用的两份原未追踪交互基线文档：`docs/architecture/interaction-principles.md`, `docs/architecture/frontend-interaction-design.md`（若评审偏好也可拆为前置独立文档提交，避免相对链接悬空） | 核对相对链接有效性、Mermaid 语法与全文零签名标记 |

> **可选细分说明**：若代码评审希望将内核热路径与预设坐标升级进一步解耦，Commit 1 可无冲突拆为 `Commit 1a`（上述 7 个 Stage E 延迟索引文件）与 `Commit 1b`（上述 17 个 Tier A+B 与 `0.3.23` 文件），两者在各自边界均能独立通过编译与测试。

---

## 8. 明确非目标（Non-Goals / 架构红线）

以下方向在本阶段及后续 Phase 3 中**明确禁止**，防止架构熵反弹：

1. **禁止引入新内核存储权威或新表**：不得为 Workspace-Native HL、前端 UI 状态或提示词发现新增数据库表、并行事件库或独立调度进程。
2. **禁止新增第二套 Main Agent 循环或固定预算模板**：不得为了异步命令、压缩或演化而在 Runtime 内硬编码每任务步数上限、token 配额或独立子循环。
3. **禁止以能力阉割换取性能数字**：不得设置全局上下文硬截断、强制压缩/降采样原始媒体、静默隐藏已授权工具、或通过正则/启发式摘要替代原文证据可追溯性。
4. **禁止在 `nofyd` 内核开放无防护 CORS 或 URL Token**：浏览器访问必须经同源 BFF（`nofyd dev-proxy`）或显式开发代理，保持 `token_in_url: false` 与特权管理接口隔离。
5. **禁止用离线确定性测试冒充实模智能或跨平台结论**：确定性回环与真实 `nofyd` 离线 E2E 证明的是机制、隔离、重启恢复与契约正确性；真实模型收益与三平台兼容性必须分别由 Phase 3 实证门控证明。
6. **禁止回写/美化失败轨迹**：历史或新实验中失败、超时、中止或结果不确定的运行必须保留原始账本与分类状态，不得事后改标为通过。

---

## 9. 可证伪退出门控（Exit Gates）

| 门控类别 | 具体可执行验证项 | 硬通过标准 | 当前审计状态 |
| --- | --- | --- | --- |
| **G0：边界与纯净度门控** | 检查 `git status` / `git diff` 文件所有权与全文扫描 | 1. 四轨修改文件互不冲突且无越界修改（57 文件 1:1 映射）；2. 所有代码、文档与私有状态目录不含任何个人签名、API 密钥或私有端点 URL；3. `main` 保持 `e8b03a6b` 且零 `git push` | **PASS**（Phase 1–4 全量核验） |
| **G1：Track 0 架构与契约门控** | 对照 `crates/nofy-agent-host/src/{api.rs,api/*}`、`crates/nofy-server/src/dev_proxy.rs`、`crates/nofy-protocol/src/` 与 Stage D/E/F + Phase 2/3/4 实证记录逐项核验 | 1. API 契约与源码 100% 吻合；2. 文档严格区分 `e8b03a6b` 基线、Phase 2 候选与 Phase 3/4 实模 v1/v2 结果且如实保留失败/停机；3. 全部 Mermaid 图语法合法；4. 4-Commit 方案完整覆盖全部 57 个工作树文件 | **PASS**（待本次 Phase 4 更新终审） |
| **G2：Track 1 延迟索引与降税门控** | 6-crate `cargo test` + 严苛 `clippy -D warnings` + 5 项 `verify-*.py` + `main_agent_preset` 零差异 + 1/10/100 MiB `debug` 基准复现 + 调试二进制构建 | 1. 100 MiB `plan(no-trigger)` 32.0x / `plan(pending)` 162,388x（`debug` 复现通过），触发路径与原逻辑逐位等价；2. `0.3.23` 降税 Default -39.05% / Workspace+Command -32.62%，零隐藏工具、零断言削弱；3. 213 Rust + 20 Python 全部通过，0 警告 | **PASS**（`#20` + `#27` + `#35`） |
| **G3：Track 2 Workspace-Native HL 离线与实 `nofyd` 门控** | `python3 -W error::ResourceWarning -m unittest scripts/tests/test_workspace_hl_eval.py -v` + `run-workspace-hl-eval.py --mode offline`（真实 `nofyd`）+ `test_external_agent.py` | 1. **12/12 `unittest`（0 skipped）** + 6/6 `test_external_agent`（含 Defect A+B 隔离与真实 `finally` 泄漏审计测试）；2. 原生沙箱校准 11/11（`v2 19,216 B → v3 8,998 B`, -53.2%）；3. 真实 `nofyd` 3 波次闭环（含 `restart_ms=359`）、`34/34` 账本对账、隐藏集 **0 LLM tokens**、零金标泄漏、0 孤儿/僵尸 | **PASS**（`#32` + `#35` + `#52` + `#53`） |
| **G4：Track 3 前端实联与交互门控** | `frontend/` 内运行 `npm test` + `npm run build` + `npm run test:live-e2e`（真实 `nofyd` + `nofyd dev-proxy`） | 1. 24/24 `npm test` + 0 TS 错误 `vite build`；2. 真实 `nofyd + dev-proxy` 9 步 Live E2E 全通（cookie/CSRF/SSE/approval/steer/branch/logout，`effectCalls=1` 仅在审批后发生，0 孤儿）；3. 离线模式零回归，交互原则完整保持 | **PASS**（`#31` + `#35`） |
| **G5-A：Phase 3 `main-agent@0.3.23` 实模降税与质量门控** | 运营方授权的实模对照（`/home/none/.config/nofy/tier-b-live-20261231` 及 `compaction-continuity-v2`） | 1. 42/80 物理请求 1:1 对账 0 unknown/uncovered；2. 真实首包 Wire `-24.92%`（`-5,855 B`）/ 首轮输入 token `-23.24%`（`-1,465`）vs 匹配 `0.3.22`；3. dialogue 4/4、organization 6/6、compaction-continuity-v2 4/4、async-shell-cancel 1/1（0 schema 错误），0 泄露 0 孤儿 | **PASS**（`#42` + `#45`） |
| **G5-B：Phase 3/4 Workspace-Native HL 实模三波次演进门控** | 运营方授权单次对照运行：v1（`/home/none/.config/nofy/workspace-hl-live-20261231`）与修复 Defect A+B 后的 v2（`/home/none/.config/nofy/workspace-hl-live-v2-20270101`） | 需完成 Wave 1/2/3 实模闭环且隐藏测试集 0-token 通过；v1（5/180 结清 0 unknown）暴露 Defect A/B，修复后 v2（3/180 结清 0 unknown，`11/11` 校准零 token，`zero_gold_leakage=true`，0 孤儿）消除夹具与规格歧义并将 Wave 1 停机精准隔离至 `DeepSeek-V4.1-Flash-1214` 贪婪解码推理/重复塌陷，由 `model_semantic_stalled` 保护停机，Waves 2–3 实模未触达 | **HALTED / MODEL-STALL ISOLATED**（v1 `#43`/`#45` & v2 `#52`/`#53` 诚实留档；Waves 2–3 实模未触达） |
| **G5-C：远端三平台/三数据库 CI 与人工视觉走查** | 基于 `feat/intelligence-first-hl-20270101` 人工确认推送 GitHub CI + 人工浏览器打开 `nofyd dev-proxy` 走查 | 1. Linux / Windows / macOS 与真实 SQLite / PostgreSQL / MySQL 契约 CI 全部实跑通过（不以 ignored 充当 pass）；2. 真实浏览器确认焦点/余光/背景与离线切换视觉体验 | **PENDING**（待人工推送 CI 与浏览器走查） |

---

## 10. HL 收口复核：分离网关、模型、评测和 Runtime（2027-01-01）

本节补充前述 Phase 1–4 的历史记录，不覆写任何 v1/v2 原始账本。基线候选 `a6396c23` 已完成远端 17/17 CI（Linux 1958、Windows 1833、macOS 1875 项零失败；SQLite/PostgreSQL/MySQL 实库验证通过）。下述收口仅修改 Python 评测工具与测试，不修改 Rust 内核、Main Agent 预设或者已有发布版本。此前人工浏览器视觉验收仍独立待办。

### 可证据化的归因边界

| 观察 | 归因 | 行为 |
| --- | --- | --- |
| 完整 HTTP 200、已结清用量、明确 `length`，Runtime 所有记账对账一致，原生 `model_semantic_stalled` | 模型语义/输出停滞；不能仅凭重复文本断言 temperature 是根因 | 保留实际完成的物理请求；换策略或经确认有效的模型/控制参数再比较 |
| HTTP 429 或其他确定的 4xx 拒绝 | 上游 HTTP 拒绝；429 是限流，400 仍可能为请求契约、401/403 为凭据或权限，不能全部泛称波动 | 保留拒绝回执和经过校验的 Retry-After；既有 Runtime 决定是否/何时重试 |
| HTTP 5xx、流缺失终态、缺失 usage 或下游交付不完整 | 传输/用量/交付未确认；不能据此自动判定内核故障 | 既有保守不重放边界，必要时保留未决状态供核对 |
| 已完整结清的独立网关记录与 Runtime 记账/物理派发不匹配，且无下游中断证据 | Runtime/观察边界不一致，需用确定性复现定位；尚非已证明的内核 Bug | 单独建立回归，不通过增加 API 重试次数掩盖 |
| 观察器截止、候选业务失败、裁判不完整、隔离/泄漏/清理门禁不满足 | 分别归类为观察器、候选质量或评测基础设施问题 | 不改变内核语义；不得记为成功 |

对历史 v1/v2 的独立只读 SQL 复核：分别 5/5、3/3 HTTP 200 完整结清，均有连续 2 次 32768 输出 tokens 触顶；两次均 0 个候选进入评分。没有 HTTP 拒绝或 unknown 用量证据。两轮夹具及规格发生变化，未做受控采样对照。因此历史证据支持 **已结清的语义停滞**，不支持将贪婪解码或某个采样参数断定为唯一原因。

新网关记录只允许白名单标量 wire controls、finish reasons、Retry-After 与独立物理请求状态；这些是实际发送/观察到的线缆证据，并非供应商实际执行采样参数的证明。不保存提示、思维链、凭据或私有服务地址。真实模型转测前需确认当前 API 路由实际支持并应用指定控制，未知则保持 unknown，不做无意义的付费 temperature 单变量试验。

### 裁判闭环收口

- NativeSandboxOracle 的候选自编单测也通过原有原生只读进程树 verifier 在独立仅含公开训练夹具的工作区运行；不再由宿主直接启动候选代码。零二进制 subprocess 路径只用于可信确定性参考/脚本夹具，不是生产安全沙箱。
- 运行器将校准、完整网关回执、裁判期间真实外部模型调用/用量为零、金标泄漏审计、清理证据、独立最终盲测一并作为最终 ok 门控。缺失证据不等于零，未通过前一波不继续下一波；未确认的账本不回写、不盲重试。
- 原有三波次隐藏检查属于可反馈的开发验证集。最终冻结候选后，单独以预先生成的私有可重放 seed 派生不同文件、服务、事件及阈值的同域留出集（解析/综合 triage/批处理/无效请求四项），通过独立裁判进行零外部模型调用评分；任何最终盲测结果都不回灌给候选。该小规模同域验证不等同于跨领域迁移或 scaling law。
- 真实 nofyd 本地故障注入覆盖连续两次 length（结清、零工具执行、model_semantic_stalled）、429 已知拒绝、503 未确认结果；无付费调用。候选自测隔离负样例确认实际 verifier 不能读取宿主临时标记。保留旧轨迹，不以离线回路代替真实模型成功。

**验收口径**：本轮收口是工程/裁判/归因正确性，不是证明 HL 自主学习成功。下一步基于独立实验版本，在 API 有效控制已确认时验证真实模型首次有效工具调用、首次冻结候选和最终盲测成绩；外部 API 波动和未知结算单独归档，只有可复现的 Runtime 不变量违例才进入内核修复。

本轮本地最终门控：Python 全量 249 项运行，245 通过 / 0 失败 / 4 显式跳过（174.963 s）。初次回归发现旧测试先将 Wave 2 夹具落盘、再用 Wave 1 清单请求通过，违反新清单门禁；改为 Wave 1 原地通过、Wave 2 原地通过以及错用 Wave 1 清单拒绝三项断言后，全量通过。另有旧 Python SQLite 连接 ResourceWarning，未声称无警告。Rust 源码零差异；未重新请求付费模型或声明新候选已通过远端 CI。
