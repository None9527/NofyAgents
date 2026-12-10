# 模块、工具与声明手册

版本：**`nofy.kernel` / 契约修订 `1.0`**。模块类型、CLI / MCP / 进程内 `tool.kernel_sdk` 声明编辑与 `SessionPolicy` 全部共用同一 Runtime、Loader 与源码引擎。

## 一个模块包含什么

原生 `ModuleDefinition` 由四部分组成：

| 字段 | 内容 |
|---|---|
| `reference` | 系统依赖图内的 `id` 与 `version` |
| `factory` | 内核或扩展注册的通用装载工厂名 |
| `config` | 符合该工厂 JSON Schema 的原生配置对象（无 `*_json` 双重字符串载体） |
| `dependencies` | 从工厂依赖槽名称到其他 `ModuleRef`（或 `$module`）的显式连接 |

Agent 声明再将模块挂到 `model`、`prompt`、`tools`、`context`、`policy`、`session_policy` 等插槽。**定义模块、连接模块依赖、将模块挂到 Agent 是三个不同动作**；`project.patch` 的 `upsert_module` 可在单次原子补丁中同时声明并挂载，但内核绝不会把任意 `resource` 当成可调用工具。

JSON 声明描述接入方式；真实执行可由不可变 Rust 内核的通用能力、隔离 Rhai 脚本、外部进程/脚本、HTTP 服务或出站 MCP 服务提供。接入自定义外部模块**不需要修改一行内核 Rust 代码**（完整零 Omni 外部第三方示例见 [`examples/external-agent/README.md`](../../examples/external-agent/README.md)）。

## 模块种类与插槽

| 原生种类 | Agent 插槽 / 用途 | 接线要求 |
|---|---|---|
| `model` | `model` | Agent 单值模型插槽，依赖模型连接与协议配置 |
| `prompt` | `prompt` | Agent 单值 Prompt；源码可由配置或 `$file` 提供 |
| `tool_pack` | `tools` / `tool_packs` | 挂入工具包集合，一个包可暴露多个工具 |
| `tool_source` | `tools` / `tool_sources` | 挂入动态工具目录集合，执行时按快照解析 |
| `context_source` | `context` / `context_sources` | 追加上下文来源 |
| `context_policy` | `context_policies` | 上下文压缩与整理策略 |
| `policy` | `policies` | Agent 策略；系统级 `required_policies` 形成不可绕过的 `PolicyFloor` |
| `governance` | `governance` | 预算与治理；系统级 `required_governance` 同时覆盖所有子运行 |
| `recipe` | `recipe` | 单值运行配方 |
| `stage`、`stage_source` | `recipe` 的依赖 | 阶段及阶段来源，通过配方连接 |
| `middleware` | `middleware` | 声明式中间件集合 |
| `checkpointer` | `checkpointer` | 显式检查点能力 |
| `binding` | `bindings` | 工作目录、能力或其他上下文绑定 |
| `hook` | `hooks` | 订阅 Agent 生命周期事件 |
| `hook_handler` | `hook` 的依赖 | handler 本身不作为事件订阅直接挂载 |
| `event_producer` | Event 程序的依赖 | 通过 Event 程序装配 |
| `session_policy` | `session` / `session_policy` | Agent v2 会话策略单值插槽 |
| `resource` | 其他模块的依赖 | 模型连接、目录、制品、隔离环境、记忆或运行存储等 |

“记忆模块”通常是 `resource`、`context_source`/`context_policy` 与工具包的组合，而非某个硬编码的单一枚举。内核内置的进程内 SDK 工厂也已统一收敛为唯一 **`tool.kernel_sdk`**（配合 `ToolsetMask` 控制可见能力位）。

## 发现工厂 Schema 与依赖

```sh
# 发现服务端已注册的全部工厂与协议能力
nofy describe

# 查询工厂配置 Schema 及给定配置派生的依赖槽（原生 JSON 对象，非字符串）
nofy schema --factory tool.http_connected
nofy schema --factory tool.http_connected --factory-config '{"path":"search","method":"POST"}'

# 检查受管工程当前模块与缺项
nofy --toolset build project inspect coder
```

不要仅凭工厂名称猜测参数或依赖槽；始终以 `nofy schema --factory ...` 的实时返回为准。若工厂缺失，内核会明确报告缺失能力，不会隐式安装依赖或生成 Rust 代码。

### SessionPolicy 工厂

会话模块化提供 `session_policy` 种类及 Agent v2 的 `session_policy` 单值插槽（补丁 `slot` 可写 `session` 或 `session_policy`）：`session_policy.rules`（声明式规则）与 `session_policy.programmed`（隔离 Rhai 纯程序）。实例生命周期仍由内核 Session 子系统保证，详见 [Session 手册](sessions.md)与[架构说明](../architecture/session-modularization.md)。

## 完整自定义计算工具（`tool.rhai` + `project.patch`）

下面示例使用默认已注册的隔离计算工厂 `tool.rhai` 实现一个纯只读工具 `calculate`（返回输入整数的两倍，不依赖模型、网络或外部进程）。

将补丁数组保存为 `add-calculate.ops.json`（使用 `put_file` 写入源码文件，再用 `upsert_module` 定义模块并挂入 `tools` 插槽）：

```json
[
  {
    "op": "put_file",
    "path": "modules/calculate.rhai",
    "content": "#{result: args.value * 2}\n"
  },
  {
    "op": "upsert_module",
    "module_id": "calculate",
    "factory": "tool.rhai",
    "config": {
      "contract": {
        "name": "calculate",
        "description": "Return twice the supplied integer.",
        "effect": "read_only",
        "input_schema": {
          "type": "object",
          "required": ["value"],
          "additionalProperties": false,
          "properties": {
            "value": { "type": "integer" }
          }
        },
        "output_schema": {
          "type": "object",
          "required": ["result"],
          "additionalProperties": false,
          "properties": {
            "result": { "type": "integer" }
          }
        }
      },
      "source": { "$file": "modules/calculate.rhai" }
    },
    "dependencies": {},
    "agent": "main",
    "slot": "tools"
  }
]
```

通过 `project patch` 原子提交并验证：

```sh
nofy --toolset build project patch coder --expected-revision 0 --ops @add-calculate.ops.json
nofy --toolset build release check --mode validate --source '{"project_id":"coder"}'
```

> **工具 `input_schema` 硬约束（Gate 5）**：任何暴露给模型的工具参数都**严禁同时标记为 `required` 且允许 `null`**（例如 `type: ["string","null"]` 或 `anyOf` 含 `{"type":"null"}`）；可选字段一律从 `required` 移除并保持非空类型。

移除或仅解绑模块同样通过 `project.patch` 的 `remove_module` 完成（`detach_only: true` 仅从 Agent 插槽解绑，省略或 `false` 则删除未被引用的模块定义）。

## 外部脚本与隔离进程工具

外部脚本或可执行程序通过 `tool.process`、`tool.process_artifact` 或 `tool.process_tree_artifact` 接入，需显式声明：

1. 清晰的 `ToolContract`（含 `effect` 分类与严格 `input_schema` / `output_schema`）；
2. `resource.artifact` 代码制品（或工作区路径）与明确 `entrypoint`；
3. `resource.process_local` 用户自备运行环境（或锁定镜像）；
4. 显式目录资源（`resource.directory`）及隔离后端：
   - **`resource.process_namespace_limits`（推荐默认）**：基于 Linux user/PID/mount/network namespace + Landlock + seccomp，**无需 cgroup v2**，提供每进程限制与整树退出回收；
   - **`resource.process_tree_limits`（可选）**：需要显式 cgroup v2 委派子目录，提供整树聚合配额。

工具按明确 `argv` / JSON stdin 通信；未声明的宿主二进制、目录或环境变量默认不可见。

## HTTP 与出站 MCP 工具

- **HTTP 工具**：使用 `resource.http` + `tool.http_connected`（`connection` 依赖槽绑定连接资源）。`GuardedResolver` 默认阻断 SSRF、明文 HTTP 与私网地址，仅在显式声明 `allow_insecure_http` / `allow_private_networks` 时放行；凭据仅通过名称引用（`credential_ref`），密钥值经 CLI-only `credential put` 独立注入。
- **出站 MCP 工具源**：使用 `resource.mcp_http` + `tool_source.mcp`（或 stdio MCP 适配），详见[出站 MCP 契约](../architecture/mcp-http-tools.md)。这是 Agent 调用外部工具的出站通道，与供外部客户端操控内核的[入站 MCP Server](mcp.md) 职责分离。远端 `readOnlyHint` 等注解只作参考，绝不自动授予权限。

## 组合、版本冻结与检查清单

- **多工具包组合**：多个工具包挂到同一输入端口时使用 `tool.compose`（`config.packs` 列出依赖槽位，重名工具明确拒绝），保持原始 dispatch 与恢复身份。
- **版本不可变**：`release.deploy` 生成的 `release` 会冻结完整声明与依赖；后续对受管工程的 `project.patch` 不会改写既有 `release` 或正在执行的旧代会话。
- **依赖修改与排错**：`upsert_module` 提交完整的 `dependencies` 映射；若接线错误，编译校验会直接列出工厂期望与实际端口，对照 `nofy schema --factory <name> --factory-config '{...}'` 即可修正。
- **可复用模块包**：跨工程复用版本化源码包与 `project.patch` 的 `set_package` 操作见[模块仓库手册](repositories.md)。
