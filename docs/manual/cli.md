# CLI 使用手册

版本：**`nofy.kernel` / 契约修订 `1.0`**。统一二进制 `nofy` 由 Rust CLI、契约驱动客户端（`nofy-agent-client`）与内嵌 stdio / Streamable HTTP MCP 桥（`crates/nofy-cli/src/mcp.rs`）构成；构建与启动方式见[总入口](README.md)与[启动指南](../getting-started.md)。

## 连接与通用选项

```text
nofy [--toolset <run|build|eval|ops|full>] [全局选项] <命令组> <子命令> [参数]
```

| 选项 | 语义 |
|---|---|
| `--toolset <mask>` | 正交能力位掩码：`run`（默认）、`build`、`eval`、`ops`、`full`，或逗号组合（如 `run,build`）；同时控制 CLI 可见命令树与 `nofy mcp serve` 暴露的工具集合 |
| `--endpoint <url>` | 常驻微内核 `nofyd` 地址（默认依次取 profile、`$NOFY_ENDPOINT`、`http://127.0.0.1:7331`） |
| `--token-env <name>` | 从指定环境变量读取访问令牌（默认依次取 profile、`$NOFY_TOKEN_ENV`、`NOFY_ACCESS_TOKEN`） |
| `--token-file <path>` | 读取显式私有（`0600`）令牌文件；与同层显式 `--token-env` 互斥 |
| `--config <path>`、`--profile <name>` | 客户端 TOML 配置路径（默认 `$NOFY_CONFIG` 或 XDG 配置路径）与 profile 名称（默认 `local`）；不保存令牌明文 |
| `--format json\|text` | 默认输出单一 `json` 协议信封；`text` 供人工阅读 |
| `--output <path>` | 原子写入结果信封或导出归档；默认拒绝覆盖已有文件，显式 `--replace-output` 才允许替换 |
| `--timeout <seconds>` | 本次连接/请求超时秒数（上限 `86400`，默认 `30`）；不改变任务自身预算或执行期限 |
| `--input <path\|->` | 从 JSON 文件或 stdin（`-`）读取该操作的完整原生 JSON 输入对象 |
| `--offline` | 在不连接内核的前提下执行支持离线的本地操作 |
| `--wait` | 等待启动的运行收敛（用于 `run start`、`session send`、`session branch`） |
| `--executable <path>`、`--no-executable` | 搭配 `--directory` 显式声明源码包内可执行文件相对路径（详见下文「可执行文件」） |
| `-h`/`--help`、`-V`/`--version` | 查看当前 `--toolset` 下可见命令层级、字段说明与退出码表 |

优先级为：显式命令参数 > 选定配置 profile > 约定环境变量 > 默认值。HTTP 客户端不向重定向后的其他主机转发访问令牌。

连接 profile 配置（也可用 `nofy login` / `nofy status` / `nofy logout` 管理）：

```toml
[profiles.local]
endpoint = "http://127.0.0.1:7331"
token_env = "NOFY_ACCESS_TOKEN"
format = "json"
```

契约发现与离线导出：

```sh
nofy describe --endpoint http://127.0.0.1:7331
nofy schema --operation project.patch
nofy schema --factory tool.http_connected
nofy contract export
```

`nofy describe` 报告实时协议版本（`nofy.kernel` 修订 `1.0`）、作用域、已安装工厂、扩展与当前 `--toolset` 可见操作；`nofy contract export` 无需运行 `nofyd` 即可离线导出全量 43 项操作契约与 MCP 工具税实测指标。

## 43 项操作与工具集分组

所有 **43 项 SDK 操作**（**41 个 MCP 工具** + 2 项 CLI-only 凭据写入）按 5 个能力分组映射为完全同构的 CLI、HTTP、MCP 与进程内 `tool.kernel_sdk` 接口（唯一事实源见 [operations.rs](../../crates/nofy-protocol/src/operations.rs)）：

| 工具集 | 包含命令 |
|---|---|
| `meta`（始终可见） | `describe`、`schema` |
| `run`（默认） | `session send/list/inspect/branch/mutate`、`run start/list/inspect/wait/input/control` |
| `build` | `project list/create/inspect/patch/export/delete`、`release check/deploy/list/inspect`、`package repos/repo-manage/list/inspect/init/publish` |
| `eval` | `eval run/inspect`、`gate promote/status/abort` |
| `ops` | `package admin`、`terminal op`、`resource inspect/apply`、`policy inspect/revoke`、`credential list` + CLI-only `credential put/delete` |
| 辅助命令 | `call <operation>`、`contract export`、`mcp serve`、`stream run/changes`、`login`、`logout`、`status` |

## 工程创建、原子补丁与导出（`--toolset build`）

```sh
# 基于默认参考用户态 omni 创建受管源码工程（省略 --preset 则创建允许缺项的空工程）
nofy --toolset build project create coder --preset main-agent

# 或从本地工程目录上传初始化
nofy --toolset build project create coder --directory ./coder

nofy --toolset build project list
nofy --toolset build project inspect coder
```

所有工程编辑统一通过 **`project patch`** 以单次原子批量操作完成（支持 7 项正交 `PatchOp`：`configure`、`upsert_module`、`remove_module`、`upsert_program`、`remove_program`、`set_package`、`put_file`），并支持 `--expected-revision` 乐观锁（CAS）与 `--idempotency-key`：

```sh
nofy --toolset build project patch coder \
  --expected-revision 0 \
  --ops @ops.json
```

`ops.json` 示例（原生 JSON 数组，无任何 `*_json` 字符串载体）：

```json
[
  {
    "op": "configure",
    "settings": {
      "workspace": "/absolute/workspace",
      "terminal_enabled": false
    }
  },
  {
    "op": "upsert_module",
    "module_id": "search",
    "factory": "tool.http_connected",
    "config": {
      "contract": {
        "name": "search",
        "description": "Search the declared service"
      },
      "path": "search",
      "method": "POST"
    },
    "dependencies": {
      "connection": { "$module": "service" }
    },
    "agent": "main",
    "slot": "tools"
  }
]
```

查看全部 7 项 `PatchOp` 的完整字段 Schema 可运行 `nofy schema --operation project.patch`。导出或删除工程：

```sh
nofy --toolset build project export coder --export-format archive --output coder-source.tar.gz
nofy --toolset build project delete coder --expected-revision "$REV"
```

## 校验、发布、激活与回滚（`--toolset build`）

`release check` 与 `release deploy` 接受统一原生 `--source` 选择器（三选一：`{"project_id":"..."}`、`{"document":{...}}` 或 `{"release":"..."}`）：

```sh
# 1. 只读校验或对比与当前激活版本的差异计划
nofy --toolset build release check --mode validate --source '{"project_id":"coder"}'
nofy --toolset build release check --mode plan --source '{"project_id":"coder"}'

# 2. 发布不可变 release，或发布并原子激活新 generation
nofy --toolset build release deploy --mode publish --source '{"project_id":"coder"}'
nofy --toolset build release deploy --mode activate --source '{"project_id":"coder"}'

# 3. 查询激活版本、发布历史与锁定部署
nofy --toolset build release list --system coder --view active
nofy --toolset build release list --system coder --view history
nofy --toolset build release inspect "$RELEASE" --view bundle --output system.bundle.json
```

回滚到历史不可变 `release`（产生新的递增 `generation`，绝不倒退 `generation`，也不撤销已发生的外部副作用）：

```sh
nofy --toolset build release deploy \
  --mode activate \
  --system coder \
  --source "{\"release\":\"$OLD_RELEASE\"}" \
  --rollback=true \
  --expected-revision "$GENERATION" \
  --idempotency-key "$ROLLBACK_KEY"
```

## 会话、运行、插话与短 ID 控制（`--toolset run`）

```sh
# 发起新会话或追加续轮（--wait 等待收敛）
nofy --toolset run session send --system coder --program main --text "检查工作区并给出摘要" --wait
nofy --toolset run session list
nofy --toolset run session inspect "$SESSION_ID" --view turns
nofy --toolset run session branch "$SESSION_ID" --text "基于历史前缀探索替代方案"
nofy --toolset run session mutate "$SESSION_ID" --action close --expected-revision "$SESSION_REV"
```

直接启动、观察、插话与控制受管运行（支持 `standalone`、`attached` 子代理与 `background` 后台运行）：

```sh
nofy --toolset run run start --system coder --program main --text "执行单次任务"
nofy --toolset run run list --session-id "$SESSION_ID"
nofy --toolset run run wait "$RUN_ID" --mode settled
nofy --toolset run run inspect "$RUN_ID" --view status
nofy --toolset run run inspect "$RUN_ID" --view result
nofy --toolset run run inspect "$RUN_ID" --view recovery
```

> `run inspect` 仅支持严格有界视图 `status`（默认）、`result` 与 `recovery`（旧版无界 `full` 视图已永久退役）。实时流式事件与工作区变更推送通过 SSE 命令订阅：
>
> ```sh
> nofy stream run "$RUN_ID" --after "$CURSOR"
> nofy stream changes --topics sessions,runs
> ```

轮内插话与宿主工具回填（`steer` / `follow_up` / `host_tool`）：

```sh
nofy --toolset run run input "$RUN_ID" --kind steer --text "先只读检查，不要修改文件"
```

运行控制统一收敛至 **`run control`** 的 8 项规范动作（`cancel`、`resume`、`approve`、`human`、`retry_model`、`reconcile`、`amend_budget`、`abandon`）：

```sh
# 短 ID 审批（apr_*）与人工答复（hum_*）
nofy --toolset run run control "$RUN_ID" --action approve --approval-id "$APR_ID" --allow=true
nofy --toolset run run control "$RUN_ID" --action human --gate-id "$HUM_ID" --value '{"answer":"confirmed"}'

# 模型重试票据恢复与取消
nofy --toolset run run control "$RUN_ID" --action retry_model --ticket-id "$TICKET_ID"
nofy --toolset run run control "$RUN_ID" --action cancel --idempotency-key "$CANCEL_KEY"

# 外部不确定副作用 4 路对账（--reconcile-kind: model | hook | root_tool | child）
nofy --toolset run run control "$RUN_ID" \
  --action reconcile \
  --reconcile-kind root_tool \
  --receipt @receipt.json \
  --idempotency-key "$RECONCILE_KEY"
```

`run.control --action approve` 默认 `continue_run=true` 原子批准并续跑；对于崩溃后无法在本地确认结果的外部副作用，先用 `run inspect "$RUN_ID" --view recovery` 读取待对账目标，再提交真实外部回执，严禁凭超时猜测或盲目重放。

模型对账按操作号、尝试、代次和请求指纹匹配回执。请求准入时，`reserve` 占用输入与输出上界。接受成功回执后，`used` 按回执的两项 token 用量结算，释放该笔全部预留。超出预留的用量照实入账并触发预算阻断。取消后收到成功回执也按实结算，运行保持取消，响应不交付。已派发且缺少用量的失败记为 `reserved_upper_bound`，确认未发送的请求记为 `not_dispatched`，token 实扣为零。

## 评测与晋升门控（`--toolset eval`）

```sh
nofy --toolset eval eval run --input eval-suite.json
nofy --toolset eval eval inspect "$EVAL_ID" --wait-ms 30000
nofy --toolset eval eval inspect "$EVAL_ID" --include-cases

nofy --toolset eval gate promote --input gate-promote.json
nofy --toolset eval gate status "$GATE_ID" --wait-ms 30000
nofy --toolset eval gate status "$GATE_ID" --include-cases
nofy --toolset eval gate abort "$GATE_ID" --reason "manual abort"
```

默认诊断最多 8192 字节。`--include-cases` 返回持久化的逐例成绩，包含实际 `run_id`、通过状态、成本和 verifier 执行回执。评测查询返回候选用例，晋升查询返回守卫用例。

已有活动版本时，晋升绑定该版本和代际，复用的 eval 必须使用同一基线。晋升的候选通过率默认必须达到 100%，可在评测的 `thresholds.min_pass_rate` 中显式指定。首次激活先运行守卫；后续晋升的守卫失败时按激活回执恢复前一活动版本。

## 运维、策略与 CLI-only 凭据（`--toolset ops`）

```sh
# 审批记忆查询、命令静态分析与撤销
nofy --toolset ops policy inspect --mode grants
nofy --toolset ops policy inspect --mode analyze_command --command '"rm -rf /tmp/demo"'
nofy --toolset ops policy revoke "$GRANT_ID" --expected-revision "$REV"

# 资源查询与维护（artifacts/images/storage/budgets/memory 等）
nofy --toolset ops resource inspect budgets
nofy --toolset ops resource apply memory --input memory-op.json

# 包仓库运维（下架 / 孤儿对象回收）与交互终端资源
nofy --toolset ops package admin --action gc --dry-run=true
nofy --toolset ops terminal op --input terminal-op.json

# 凭据管理：credential.put / credential.delete 严格为 CLI-only，永不暴露给 MCP
nofy --toolset ops credential list
nofy --toolset ops credential put MODEL_KEY --value-stdin < "$PRIVATE_MODEL_KEY_FILE"
nofy --toolset ops credential put MODEL_KEY --value-file /private/model-key
nofy --toolset ops credential delete MODEL_KEY --expected-revision "$REV"
```

任意当前 `--toolset` 可见操作也可用标准入口 `nofy --toolset full call <operation> --input request.json` 调用（`operation` 必须存在于 `nofy.kernel` 操作目录中）。

## 可执行文件声明与 `--directory`

源码文件的 `executable` 标志参与包摘要计算，因此必须来自源码声明而非宿主文件权限位。支持 `--directory` 收集目录的命令（`project create --directory`、`package publish --directory`）按统一规则决定可执行位：

1. 若目录存在 `source-executables.json`（列在 `source-files.json` 内的 POSIX 相对路径 JSON 数组，格式见[模块仓库手册](repositories.md)），**仅按该声明决定**，跨 Linux / macOS / Windows 摘要完全一致。
2. 命令行显式传入 `--executable <PATH>`（可重复）或 `--no-executable` 时，覆盖目录声明并随提交固化。
3. 二者皆缺省时，Unix 回退至文件执行位，Windows 全记为不可执行，并在 stderr 发出主机相关提示。

```sh
nofy --toolset build package publish local \
  --directory ./pkg \
  --executable bin/run.sh \
  --executable tools/setup.py

nofy --toolset build project create coder \
  --directory ./coder \
  --no-executable
```

## 输出、退出码与排错

默认 stdout 输出单一 `nofy.kernel` 协议信封（`{protocol, operation, status, data, error?, refs, next_cursor?}`），进度提示写往 stderr。机器消费者须同时检查信封 `status`、运行状态与外部工具业务结果，不能仅看进程退出码。

错误码与退出码的双向映射唯一定义于 [errors.rs](../../crates/nofy-protocol/src/errors.rs) 的 `ERROR_CODES`（21 个错误码），并与 `nofy --help` 保持一致：

| 退出码 | 含义与对应错误码 |
|---:|---|
| `0` | 操作成功或明确已接纳，检查 `data` 中的实际业务状态 |
| `2` | 输入或策略无效：`invalid`、`incomplete`、`policy_invalid`、`policy_rejected`、`local_input` |
| `3` | 未认证或权限不足：`unauthorized`、`forbidden` |
| `4` | 状态或版本冲突：`conflict`、`runtime_conflict`、`session_closed`、`session_archived`、`session_busy` |
| `5` | 目标不存在：`not_found` |
| `6` | 连接失败、内核繁忙、存储故障或写入结果未确认：`busy`、`unavailable`、`storage_fault`、`result_unconfirmed`、`http_error` |
| `7` | 其他内核错误，或 `--wait` 等到 `failed` / `cancelled` / 预算耗尽 |
| `8` | `--wait` 停在需要人工/外部介入的状态（审批 `apr_*`、人工提问 `hum_*` 或 4 路对账） |
| `9` | 本地文件或归档 I/O 错误：`local_io` |
| `10` | 不支持的协议版本或操作：`unsupported_protocol`、`unsupported_operation` |
| `130` | 用户中断本次等待或 SSE 订阅：`cancelled`（不自动取消内核中的运行） |

| 常见现象 | 处理方式 |
|---|---|
| 子命令提示不存在（如 `project` / `release` / `eval`） | 默认 `--toolset` 为 `run`；按需传 `--toolset build`、`--toolset eval`、`--toolset ops` 或 `--toolset full` |
| `401` / `403` | 检查 `--endpoint`、profile、令牌来源与 `access.json` 作用域；切勿把模型 API key 当内核访问令牌 |
| `incomplete` 缺项 | 查看 `project inspect` 或 `release check` 返回的 `missing_settings` / `missing_slots`，用 `project patch` 补齐后再部署 |
| `409` 版本冲突 | 重新读取最新 `revision` / `generation` 核对变更，再显式提交，不盲目覆盖 |
| 退出码 `6`（`result_unconfirmed`） | 保留原 `idempotency_key` / `run_id` 查询状态与回执（`run inspect --view recovery` / `session inspect --view command`），切勿换新 ID 重复发送 |
| 根任务 `completed` 但业务失败 | 核对工具返回中的 `is_error`、`ok`、`exit_code` 与外部真实产物；根任务状态不代替业务效果证明 |

模块装配、模块仓库、会话与 MCP 桥接细节见[模块手册](modules.md)、[模块仓库手册](repositories.md)、[Session 专册](sessions.md)与[MCP 手册](mcp.md)。
