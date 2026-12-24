# 只通过 MCP 装配与演进 Agent

版本：**`nofy.kernel` / 契约修订 `1.0`**。外部 Agent 与 MCP 客户端无需阅读框架 Rust 源码，也无需依赖任何内部预设：先调用 `nofy_describe` 核对服务端实时协议与可见工具集，再按 `nofy_schema` 返回的机器契约与引导步骤施工。所有接口统一为扁平原生 JSON（零 `*_json` 字符串载体、零 `target` 嵌套包装），响应信封单次发布在 `nofy://schemas/envelope`。

## 四种 `nofy_schema` 查询

`nofy_schema`（CLI：`nofy schema`）接收扁平 `SchemaInput` 对象，支持按操作、工厂、预设或模块包查询完整契约与装配指南：

```json
{"operation": "project.patch"}
```

```json
{"factory": "tool.http_connected", "config": {"path": "search", "method": "POST"}}
```

```json
{"preset": "main-agent", "config": {"version": "0.1.0"}}
```

```json
{"package": {"repository": "local", "name": "workspace-files", "version": "0.1.0"}}
```

- 查询 `operation: "project.patch"` 会展开全部 7 项 `PatchOp` 详细变体 Schema（而在 `tools/list` 中保持精简以压缩 MCP 上下文税）；
- 查询 `factory` 时可附带原生 JSON 对象 `config`（CLI 对应 `--factory-config '{...}'`）获取该配置派生的完整依赖槽；
- 查询 `preset` 返回公开 `settings_schema`、初始参数与配置说明，无需阅读预设实现文件；
- 查询 `package` 返回不可变摘要、公开参数/输入端口与导出名。

对应 CLI 命令：`nofy schema --operation project.patch`、`nofy schema --factory tool.http_connected --factory-config '{"path":"search","method":"POST"}'`、`nofy schema --preset main-agent`、`nofy schema --package '{"repository":"local","name":"workspace-files","version":"0.1.0"}'`。

## 标准三步单轨装配与闭环演进

推荐按需组合 `--toolset` 位掩码（例如装配阶段用 `--toolset run,build`，引入门禁评测演进时用 `--toolset run,build,eval`）：

1. **`nofy_describe`**：确认 `nofy.kernel` 修订 `1.0`、当前令牌作用域、已注册工厂与宿主隔离能力。
2. **`nofy_schema`**：查询目标预设、工厂或模块包的精确参数与环境前提。
3. **`nofy_project_create`**：从空声明、指定预设（如 `preset: "omni"`）或原生 `source` 创建受管源码工程。
4. **`nofy_project_patch`**：在单次原子 CAS 请求中批量提交 7 项正交 `PatchOp`（`configure`、`upsert_module`、`remove_module`、`upsert_program`、`remove_program`、`set_package`、`put_file`）。
5. **`nofy_project_inspect` / `nofy_release_check`**：核对 `missing_settings` 与 `missing_slots`，执行 `mode: "validate"` 校验与 `mode: "plan"` 变更预览。
6. **`nofy_release_deploy`**：发布不可变 `release`（`mode: "publish"`）或原子激活新 `generation`（`mode: "activate"`）；也可先 `publish` 再走配对 A/B `nofy_eval_run` → `nofy_gate_promote` 门禁晋升与回归自动回滚。
7. **`nofy_session_send` / `nofy_run_start` → `nofy_run_wait` → `nofy_run_inspect` → `nofy_run_control`**：驱动持久化会话或独立/子代理运行，在暂停点用短 ID 精确审批、答复或对账。

`nofy_project_patch` 原子配置与挂载模块示例（扁平顶层 `project_id` + `ops`，`expected_revision` 取自前序真实回执）：

```json
{
  "project_id": "coder",
  "expected_revision": "0",
  "ops": [
    {
      "op": "configure",
      "settings": {
        "workspace": "/absolute/workspace",
        "terminal_enabled": false
      },
      "set": {
        "/model_settings/max_output_tokens": 1024
      }
    },
    {
      "op": "set_package",
      "alias": "files",
      "repository": "local",
      "name": "workspace-files",
      "version": "0.1.0",
      "parameters": { "workspace": "/absolute/workspace" },
      "bindings": { "environment": { "$module": "runtime" } },
      "agent": "main",
      "slot": "tool_packs",
      "export": "read"
    }
  ]
}
```

## 环境探测、有界视图与故障恢复

- **宿主隔离探测**：`nofy_describe` 报告 `process_isolation`、`worker_isolation`（每项逐项实测为 `enforced` / `partial` / `unavailable`）与 `command_execution`。Linux 上 `resource.process_namespace_limits`（namespace + Landlock + seccomp）**无需 cgroup v2**；cgroup v2 委派子目录仅在启用可选 `resource.process_tree_limits` 整树聚合配额时需要。
- **有界观测与防上下文膨胀**：
  - `nofy_run_inspect` 仅开放严格有界视图：`view: "status"`（默认，返回状态、精确 `live_revision` 与有界输出预览）、`view: "result"`（终态结果）与 `view: "recovery"`（短 ID 审批 `apr_*`、人工提问 `hum_*`、重试票据 `ticket_id` 与 4 路对账目标）；无界 `full` 视图已永久退役。
  - `nofy_project_create` / `nofy_project_patch` 默认返回摘要与 `refs`，不反复回灌完整源码字节；需要原字节时显式调用 `nofy_project_export`。
- **结果判读与崩溃对账**：
  - `accepted` / `queued` 不代表已完成，`completed` 也不替代检查工具业务返回中的 `is_error`、`ok` 与 `exit_code`（进程工具返回 `125` 表示隔离/启动失败）。
  - 审批与人工暂停通过 `nofy_run_inspect(view="recovery")` 读取精确 ID 后，调用 `nofy_run_control(action="approve", approval_id="apr_...", allow=true)`（默认 `continue_run: true` 原子续跑）或 `nofy_run_control(action="human", gate_id="hum_...", value=...)`；详见[问询与升级](human-and-escalation.md)。
  - 崩溃或写入结果未确认（`result_unconfirmed` / `committed_unconfirmed` / `unknown`）时，绝不更换新 `idempotency_key` 盲目重放外部副作用，而是按 `view="recovery"` 暴露的对账目标经 `nofy_run_control(action="reconcile", reconcile_kind="model"|"hook"|"root_tool"|"child", receipt={...})` 提交外部真实回执恢复。
  - 新增工具不会自动放宽系统级 `required_policies`（`PolicyFloor`），须同步配置 `policy.tool_scope` 允许名单；子代理始终继承根策略与共享预算。

## 参考用户态（`presets/main-agent`）与零 Omni 独立接入

- **参考用户态 `main-agent@0.2.0`**：位于 `presets/main-agent`，开发态直接从 `modules/module-repository.json` 解析 `module_imports`。它挂载唯一统一进程内 SDK 工厂 **`tool.kernel_sdk`**（取代已退役的零散 SDK 工厂）、受限动态装配工具 `tool.dynamic_assembly`（`assemble`）、根内子代理消息板 `tool.agent_messages`、上下文压缩、持久人工门控及工作区/命令隔离模块。详见 [Nofy Agent 手册](../../presets/main-agent/README.md)与[独立交付包](main-agent-distribution.md)。
- **零 Omni 第三方独立 Agent**：内核与 `presets/main-agent` 零耦合。外部开发者可完全不传 `--preset-dir` 与 `--module-dir` 启动 `nofyd`，直接通过 `release.deploy`（`source: {"document": ...}`）或 `project.*` 装配任意独立第三方 Agent 并获得全部 OS 能力，详见[零 Omni 外部第三方 Agent 示例](../../examples/external-agent/README.md)。
