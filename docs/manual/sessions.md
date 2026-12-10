# Session 会话与策略手册

版本：**`nofy.kernel` / 契约修订 `1.0`**。`SessionPolicy`、Agent v2 声明、HTTP/SSE、CLI、MCP 与进程内 `tool.kernel_sdk` 全部收敛为 **5 项原生会话操作**并共享同一持久化内核会话实现。历史专项验证见 [Session 实现记录](../verification/session-modularization.md)与 [CLI/MCP 实现记录](../verification/agent-development-cli-mcp.md)。

## 对象与职责

| 对象 | 用途 |
|---|---|
| Agent 声明 | 定义模型、工具、Prompt、会话策略（`session_policy`）及其他能力 |
| `SessionPolicy` 模块 | 决定会话命名、接纳、路由与归档建议，本身不保存活会话状态 |
| Session 实例 | 组织同一线程的连续轮次，保留起点、`session_revision` 与共享预算根 |
| Run | 一次受管执行；通过内核接纳与交接种子串接连续轮次 |
| MCP 传输会话 | 外部客户端到 `nofy mcp serve` 的协议连接；断连不会销毁内核 Session |

内核持续强约束身份、FIFO 排队、权限地板（`PolicyFloor`）、预算账本、检查点、命令幂等与崩溃恢复。会话存储复用 `resource.runtime_store`，上下文整理交由 `context_policy`，跨会话记忆由独立记忆资源/工具提供。

## 给 Agent 挂载会话策略（`project.patch`）

原生模块种类为 `session_policy`，Agent v2 的规范字段为 `session_policy`（`project.patch` 的 `slot` 可填 `session` 或 `session_policy`）。

### 1. 规则策略：`session_policy.rules`

将以下补丁保存为 `session-policy.ops.json`，通过 `project patch` 原子挂载到受管工程 `coder`：

```json
[
  {
    "op": "upsert_module",
    "module_id": "session-default",
    "factory": "session_policy.rules",
    "config": {
      "naming": { "prefix": "coder" },
      "admission": { "when_busy": "queue" },
      "routing": { "mode": "labels", "keys": ["project", "workspace"] },
      "history": { "archive_after_idle_seconds": null }
    },
    "dependencies": {},
    "agent": "main",
    "slot": "session",
    "replace_slot": true
  }
]
```

```sh
nofy --toolset build project patch coder --expected-revision 0 --ops @session-policy.ops.json
nofy --toolset build release deploy --mode activate --source '{"project_id":"coder"}'
```

| 规则字段 | 语义 |
|---|---|
| `naming.prefix` | 展示名称前缀；不改变 `session_id` |
| `admission.when_busy` | `queue` 进入 FIFO 队列；`reject` 返回忙碌拒绝（不开放同线程并发） |
| `routing.mode=explicit` | 使用显式 `session_id`；`keys` 必须为空数组 |
| `routing.mode=labels` | 按 `keys` 全部标签精确匹配；缺值不匹配，多候选时要求调用方显式指定 |
| `history.archive_after_idle_seconds` | `null` 保持展示状态；正整数秒数仅给出归档建议，绝不物理删除历史 |

### 2. 编程策略：`session_policy.programmed`

`session_policy.programmed` 运行在隔离纯 JSON/Rhai 沙箱中（无模型、文件、网络、时钟或凭据读取权限），ABI 固定为 `nofy.session-policy/v1`（阶段：`create` / `admit_turn` / `route` / `retention`）：

```json
[
  {
    "op": "upsert_module",
    "module_id": "session-explicit",
    "factory": "session_policy.programmed",
    "config": {
      "source": "#{decision: \"allow\", reason: \"explicit request\", session_id: args.request.session_id, display_name: (), archive: false}",
      "parameters": {}
    },
    "dependencies": {},
    "agent": "main",
    "slot": "session",
    "replace_slot": true
  }
]
```

模块输出仅具建议权：最终接纳、身份校验与并发不变量始终由内核裁决；缺失输出、非法 ID 或脚本超时一律返回 `policy_invalid`，绝不放行。

## 5 项会话操作总览（`--toolset run`）

在 `nofy.kernel` 修订 `1.0` 中，全部会话能力收敛为 **5 项扁平原生 JSON 操作**（无 `*_json` 载体、无旧版 20 项冗余接口），CLI、MCP 与 HTTP 路由 1:1 同构（完整 DTO 定义见 [dto.rs](../../crates/nofy-protocol/src/dto.rs)）：

| 操作 | CLI 命令 | MCP 工具 | HTTP 路由 | 核心能力 |
|---|---|---|---|---|
| `session.send` | `nofy --toolset run session send` | `nofy_session_send` | `POST /api/v1/sessions/send` | 创建新会话并启动首轮，或向已有会话追加下一轮（支持 `text`、`attachments`、`parameters`、`labels`、`approval_mode`、`expected_revision`、`idempotency_key`） |
| `session.list` | `nofy --toolset run session list` | `nofy_session_list` | `GET /api/v1/sessions` | 分页列举持久会话（`after`、`limit`、`include_archived`） |
| `session.inspect` | `nofy --toolset run session inspect` | `nofy_session_inspect` | `GET /api/v1/sessions/{id}` | 按 `--view` 查询：`summary`（默认）、`turns`、`tree`、`policy`、`binding`、`command` |
| `session.branch` | `nofy --toolset run session branch` | `nofy_session_branch` | `POST /api/v1/sessions/branch` | 从已关闭会话轮次按前缀分叉（fork / rewind）出独立新会话，**不重放历史外部副作用** |
| `session.mutate` | `nofy --toolset run session mutate` | `nofy_session_mutate` | `POST /api/v1/sessions/{id}/mutate` | 通过 `--action` 执行：`metadata`、`close`、`reopen`、`archive`、`unarchive`、`reconfigure`、`pin_release`（支持 `--dry-run=true` 只读预演） |

## 常用 CLI 与 MCP 工作流

### 1. 发起会话、追加续轮与观察

```sh
# 发起新会话并等待首轮收敛
nofy --toolset run session send \
  --system coder --program main \
  --text "检查当前仓库状态" \
  --wait

# 向既有会话追加续轮（携带 ExactU64 字符串 revision 与幂等键）
nofy --toolset run session send "$SESSION_ID" \
  --text "继续补齐单元测试" \
  --expected-revision "$SESSION_REV" \
  --idempotency-key "turn-02" \
  --wait

# 列出与检查不同视图
nofy --toolset run session list --limit 20
nofy --toolset run session inspect "$SESSION_ID" --view summary
nofy --toolset run session inspect "$SESSION_ID" --view turns --limit 50
nofy --toolset run session inspect "$SESSION_ID" --view tree
nofy --toolset run session inspect "$SESSION_ID" --view policy
nofy --toolset run session inspect "$SESSION_ID" --view binding --run-id "$RUN_ID"
nofy --toolset run session inspect "$SESSION_ID" --view command --command-id "$CMD_ID"
```

等价的 MCP `nofy_session_send` 调用参数为扁平原生 JSON 对象：

```json
{
  "session_id": "s-coder-01",
  "text": "继续补齐单元测试",
  "expected_revision": "1",
  "idempotency_key": "turn-02"
}
```

### 2. 会话分支（`session.branch`）

从已关闭的来源轮次复制完整或前 `N` 条消息前缀创建独立新会话（支持 `through_message` 精确截断；历史工具副作用绝不会重放）：

```sh
nofy --toolset run session branch "$SOURCE_SESSION_ID" \
  --source-run-id "$SOURCE_RUN_ID" \
  --through-message 6 \
  --text "从第 6 条消息切出替代实现路线" \
  --wait
```

### 3. 元数据、生命周期、策略切换与代际钉住（`session.mutate`）

所有会话变更统一走 `session mutate`，需要静止边界的操作（`close`、`archive`、`reconfigure`）在存在活动或排队运行时会返回 `session_busy`，绝不隐式取消在途任务：

```sh
# 更新展示名与标签（先用 --dry-run=true 只读预演）
nofy --toolset run session mutate "$SESSION_ID" \
  --action metadata \
  --display-name "当前开发会话" \
  --labels '{"project":"nofy-build","workspace":"main"}' \
  --expected-revision "$SESSION_REV" \
  --dry-run=true

# 生命周期流转（每步消费上一步返回的精确 session_revision）
nofy --toolset run session mutate "$SESSION_ID" --action close --expected-revision "$REV_1"
nofy --toolset run session mutate "$SESSION_ID" --action archive --expected-revision "$REV_2"
nofy --toolset run session list --include-archived=true
nofy --toolset run session mutate "$SESSION_ID" --action unarchive --expected-revision "$REV_3"
nofy --toolset run session mutate "$SESSION_ID" --action reopen --expected-revision "$REV_4"
```

静止轮次间切换 `SessionPolicy`（`reconfigure`）或切换代际钉住模式（`pin_release`，配合 `Turn-Boundary Immutable Pinning` 保证发布升级或回滚时在途旧代会话零打断）：

```sh
# 切换会话策略模块（仅在轮次间静止边界生效，保留原历史与预算根）
nofy --toolset run session mutate "$SESSION_ID" \
  --action reconfigure \
  --source-run-id "$LAST_RUN_ID" \
  --policy '{"release":"'"$RELEASE"'","module":{"id":"session-explicit","version":"1"}}' \
  --expected-revision "$SESSION_REV"

# 钉住固定 release 或跟随系统当前激活版本
nofy --toolset run session mutate "$SESSION_ID" \
  --action pin_release \
  --pin-mode '{"mode":"pinned","release":"'"$RELEASE"'"}' \
  --expected-revision "$SESSION_REV"

nofy --toolset run session mutate "$SESSION_ID" \
  --action pin_release \
  --pin-mode '{"mode":"follow_active"}' \
  --expected-revision "$NEXT_REV"
```

## 精度、幂等、权限与排错

- **无损整数与幂等键**：`expected_revision` 与游标均使用 `ExactU64` 十进制字符串。客户端在发送写操作前固定 `idempotency_key`（SDK 自动签发 UUIDv7）；网络抖动或 `result_unconfirmed` 时，按原 `session_id` 与 `command_id` 经 `session inspect --view command` 核查回执，严禁更换新 ID 重放。MCP JSON-RPC `id` 不是业务幂等键。
- **权限映射**：`session.list` / `session.inspect` 需要 `read` 作用域；`session.send` / `session.branch` / `session.mutate` 需要 `execute` 作用域（`reconfigure` 额外校验对目标发布的 `read` 权限）。
- **常见错误码**：`session_closed`、`session_archived`、`session_busy`（HTTP `409` / CLI 退出码 `4`）；`policy_invalid`、`policy_rejected`（HTTP `422` / CLI 退出码 `2`）。

| 现象 | 处理方式 |
|---|---|
| `conflict`（revision 冲突） | 运行 `session inspect "$SESSION_ID" --view summary` 读取最新 `session_revision` 后重新决策提交 |
| `session_busy` | 等待当前活动或排队 run 收敛（`run wait`），或显式使用 `run control --action cancel` 终止后再操作 |
| `session_closed` / `session_archived` | 使用 `session mutate --action reopen` 或 `--action unarchive` 显式恢复，保留原历史与预算 |
| `policy_invalid` / `policy_rejected` | 检查策略模块输出或输入条件；修复并发布新 release 后经 `reconfigure` 切换 |
| 写请求失联（退出码 `6`） | 保留原 `idempotency_key` / `command_id`，通过 `session inspect --view command` 或 `binding` 核实结果后再决定 |

完整协议信封与错误码映射见 [协议手册](protocol.md)与 [operations.rs](../../crates/nofy-protocol/src/operations.rs)。
