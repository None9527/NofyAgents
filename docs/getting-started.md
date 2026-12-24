# 从源码启动 CLI 与 MCP

[返回首页](../README.zh-CN.md) · [完整手册](manual/README.md) · [English](getting-started.en.md)

主要体验与沙盒验证环境为 Linux。Rust 工具链见 [rust-toolchain.toml](../rust-toolchain.toml)。模型服务和外部业务模块的依赖自行准备。当前开发者预览不包含前端界面。

## 1. 编译微内核、沙箱守护进程与 CLI

在仓库根目录编译全部 **3 个二进制**（`nofy-proc-daemon`、`nofyd`、`nofy`）：

```sh
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
./target/debug/nofy --help
```

## 2. 准备私有状态与访问令牌

以下 Bash 命令使用固定私有状态目录。输入至少 32 个非空白字符，输入不会回显。这是本地内核访问令牌，与模型 API key 分开。

```bash
umask 077
NOFY_STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/nofy"
mkdir -p "$NOFY_STATE_DIR"
read -rsp '内核访问令牌（至少32字符）: ' NOFY_ACCESS_TOKEN
printf '\n'
export NOFY_ACCESS_TOKEN
printf '%s' "$NOFY_ACCESS_TOKEN" > "$NOFY_STATE_DIR/access-token"
printf '%s\n' '[{"token_env":"NOFY_ACCESS_TOKEN","scopes":["read","edit","publish","resources","execute"]}]' \
  > "$NOFY_STATE_DIR/access.json"
chmod 600 "$NOFY_STATE_DIR/access-token" "$NOFY_STATE_DIR/access.json"
```

`access.json` 只保存环境变量引用；`access-token` 为私有文件。已有实例应复用自己的连接配置，不要同时打开同一状态目录或改写正在使用的令牌文件。

## 3. 启动常驻微内核（`nofyd`）

继续在同一终端、仓库根目录运行：

```sh
./target/debug/nofyd \
  --state-dir "$NOFY_STATE_DIR/kernel" \
  --access-file "$NOFY_STATE_DIR/access.json" \
  --preset-dir "$PWD/presets" \
  --module-dir "nofy=$PWD/modules" \
  --listen 127.0.0.1:7331
```

保持该终端运行。`Ctrl+C` 停止内核，状态仍保存在私有目录。启动本身不连接模型，也不会产生模型调用。若仅接入完全独立的第三方 Agent（不依赖内置预设与模块仓），也可以省略 `--preset-dir` 与 `--module-dir`，详见[独立外部第三方 Agent 示例](../examples/external-agent/README.md)。

## 4. 使用 CLI

另开终端，在同一仓库根目录执行：

```sh
NOFY_STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/nofy"
./target/debug/nofy describe \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"

./target/debug/nofy --toolset build project create coder \
  --preset main-agent \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"
```

`nofy` 默认只暴露 `run` 工具集；涉及工程、发布与包管理时传 `--toolset build`（或组合如 `--toolset run,build`）。上例基于官方预设 `main-agent` 创建受管源码工程 `coder`（省略 `--preset main-agent` 则创建允许缺项的空工程，不会虚构默认模型或凭据）。随后按[模块手册](manual/modules.md)和 [CLI 手册](manual/cli.md)通过 `project patch` 配置模型/工作区、经 `credential put` 注入密钥，再执行 `release check`、`release deploy` 与 `session send`。

重复使用时可以运行 `nofy login` 设置 [CLI profile](manual/cli.md#连接与通用选项)，只保存端点和令牌来源。

## 5. 接入 Codex MCP

已安装 Codex 时，在仓库根目录登记标准 stdio Server（默认 `--toolset run` 仅暴露 `13` 个工具 / `9,139 B`；需要同时创建或修改工程时改为 `--toolset run,build`）：

```sh
codex mcp add nofy -- "$PWD/target/debug/nofy" mcp serve \
  --transport stdio \
  --toolset run \
  --endpoint http://127.0.0.1:7331 \
  --token-file "$NOFY_STATE_DIR/access-token"
```

在重新加载 MCP 配置后的 Codex 会话中，先调用 `nofy_describe` 核对连接与可见工具集，再按[MCP 手册](manual/mcp.md)与[真实 sub 验收范围](verification/mcp-sub-agent.md)执行完整流程。登记配置与业务验收是两个步骤。

其他 MCP 客户端使用相同命令；Streamable HTTP 配置见 [MCP 手册](manual/mcp.md)。

## 6. 模型、隔离与交付前提

- [Nofy Agent 预设](../presets/main-agent/文件说明.md)是唯一登记的默认源码预设模板；pi 等完整复现预设尚未发布。不依赖官方 Agent 的第三方独立接入见[独立外部第三方 Agent 示例](../examples/external-agent/README.md)。
- 模型 API key 仅通过 [CLI 私有凭据入口](manual/cli.md)（`nofy --toolset ops credential put`）单独注入，声明只引用凭据名称，永不进入 MCP 载荷或源码包。
- [完整系统示例](../crates/nofy-agent-host/examples)展示原生 `nofy.deployment/v1` 声明；[契约操作源码](../crates/nofy-protocol/src/operations.rs)（及 `nofy contract export`）提供唯一 `nofy.kernel` 输入／输出契约。
- 源码归档只交付源码和普通依赖清单，不安装或打包 Python、GCC、库，也不设置包体配额。
- **Linux 进程隔离与 cgroup v2 说明**：Linux namespace 隔离（`process_namespace` / `resource.process_namespace_limits`，提供 namespace、Landlock、seccomp、每进程资源限制与整树退出回收）**无需 cgroup v2**；显式 [cgroup v2 委派环境](architecture/process-tree-contract.md)仅用于可选的 `process_tree`（`resource.process_tree_limits`）整树聚合配额后端。
- 内核 API 是明文 HTTP 并携带 Bearer 令牌，因此 `--listen` 为非回环地址时默认拒绝启动，需显式传 `--allow-non-loopback`；仅应在 TLS 终结代理或隧道之后这样做。

访问作用域覆盖整个实例，当前没有多租户隔离。此指南使用本机监听；配置分享不包含访问令牌或模型密钥。
