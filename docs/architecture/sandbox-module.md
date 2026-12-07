# 沙箱模块化：接口、后端与跨平台能力模型

目标：将进程隔离从 Host 业务装配层解耦为可替换模块，使各平台后端可以独立演进与测试，而不改动请求隔离的一侧代码。各平台优先使用原生隔离机制，不引入虚拟机层。

## 接缝设计

Linux 现有隔离覆盖单进程助手（`loader/isolation.rs`：Landlock、seccomp、rlimit、`PDEATHSIG`）与进程树隔离（`loader/process_tree`：命名空间、cgroup v2、`pivot_root`、网络代理）。抽象接缝固定在启动期包装层：由后端先根据策略校验本机能力，再对目标命令施加约束。

## 平台无关接口：`nofy-isolation`

`nofy-isolation` 不包含平台特定代码，定义以下核心契约：

| 类型 | 作用 |
|---|---|
| `Confinement` | 声明命令必须满足的约束：文件范围、强制保护路径、网络策略、进程派生控制、资源上限与随父进程退出语义 |
| `Capability`、`Level` | 后端能够强制执行的能力项及其等级：`Unavailable < Partial < Enforced` |
| `Probe` | 在目标机器上实测得出的能力报告，不以平台名称做静态推断 |
| `Backend` | 平台后端接口：`probe()` 与 `confine(command, policy)` |
| `launch_plan` | 获取受限命令的统一入口，先执行准入判定再交由后端包装 |
| `Registry` | 后端注册表，按名称或当前平台选择后端，无静默降级 |
| `Unsupported` | 无可用后端平台使用的兜底实现，仅放行不要求隔离能力的命令 |

核心不变量：

1. **失败关闭**：后端无法满足声明的能力等级时直接拒绝并返回 `isolation_unavailable`，明确列出缺失能力、需求等级、当前实测等级与原因，绝不静默降级放行。
2. **显式接受部分强制**：`Partial` 仅在策略 `accept_partial` 显式点名对应能力时放行，且永不放行 `Unavailable`。
3. **准入不可绕过**：`launch_plan` 与后端 `confine` 均执行能力准入检查。
4. **实测优先**：能力判定基于本机探针，而非编译期 OS 名称。

## 架构原则

1. **宿主视图与私有挂载分层**：`Filesystem` 区分 `read_only`、`read_write`、`executable`、`protected`（宿主路径视图，跨平台通用）与 `private_mounts`（Linux 命名空间专有能力）。
2. **策略编译与施加分离**：将 `Confinement` 编译为平台策略文本或执行计划的逻辑保持为纯函数，便于跨平台单测；实际隔离施加与对抗测试在目标平台运行器上验证。
3. **跨平台公共层上移**：强制保护路径（`.git/hooks`、`.git/config`、shell 启动脚本、编辑器配置）、出站代理域名白名单、环境清洗、探针与准入由平台无关层统一提供。
4. **声明式能力可见性**：`development.capabilities` 直接报告本机探针结果，使调用方在发布或启动前明确获知当前主机可支撑的隔离级别。

## 平台能力矩阵（须以目标平台实测探针为准）

| 能力 | Linux | macOS（Seatbelt） | Windows（令牌 / 作业对象） |
|---|---|---|---|
| 文件读写范围 | Landlock / 挂载视图 | 计划强制（SBPL） | T1 仅限写；T2 提权后可限读写 |
| 强制保护路径 | 挂载/规则保护 | 计划强制 | 依赖目录 ACL |
| 私有挂载 | 用户/挂载命名空间 | 不支持（`Unavailable`） | 不支持（`Unavailable`） |
| 网络隔离 / 回环代理 | 网络命名空间 + 主机代理 | 计划强制（代理白名单） | T1 不强制；T2 依赖 WFP 过滤 |
| 禁止派生进程 | seccomp | 计划强制 | 子进程作业限制 |
| 随父进程退出 / 整树终止 | `PDEATHSIG` / cgroup v2 | `Partial`（进程组） | Job Object (`KILL_ON_JOB_CLOSE`) |

## 阶段规划

| 阶段 | 内容 | 状态 |
|---|---|---|
| S2a | `nofy-isolation` 契约、探针、准入、保护路径清单与注册表 | 已完成 |
| S2b | Linux 单进程助手接入 `loader/confine.rs` 与 `launch_plan` | 进行中（单进程助手已接入，进程树待统一） |
| S2c | 非 Linux 平台编译隔离与 `Unsupported` 注册 | 已完成 |
| S4a / S4b | macOS Seatbelt 与 Windows 原生隔离后端及对抗测试 | 规划中 |
