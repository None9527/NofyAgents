# 模块仓库与声明组合

版本：**`nofy.kernel` / 契约修订 `1.0`**。模块仓库保存不可变的可复用源码包，受管工程通过 `project.patch` 的 `set_package` 保存 `repository/name/version/digest`、别名、参数与依赖接线；构建时仍生成原生模块并使用统一 Loader。包版本严格不可变，更新必须发布新版本并显式切换导入。

## 从空目录开始：`package.init`

无需手写样板文件。`package.init`（CLI：`nofy --toolset build package init`，MCP：`nofy_package_init`）生成一个**可直接发布**的最小模块包源码（`module.json` 与 `source-files.json`，默认 `--kind tool` 生成 Rhai 工具，`--kind prompt` 生成静态提示词），不修改内核状态：

```sh
# 1. 生成最小包目录（目标目录必须尚不存在，不覆盖已有文件）
nofy --toolset build package init double --directory ./double

# 2. 登记托管仓库（origin 省略时默认为 {"kind":"managed"}）
nofy --toolset build package repo-manage local --action add

# 3. 收集并发布该包为不可变版本
nofy --toolset build package publish local --directory ./double
```

MCP 客户端调用 `nofy_package_init` 获取 `data.source` 后，按需修改文件内容再直接作为原生对象传给 `nofy_package_publish`。`source-files.json` 是**显式白名单**：仅列在其中的相对文件会进入不可变包；包内包含可执行脚本时，用 `source-executables.json` 声明，见下文「可执行文件」。

## 完整 CLI 工作流（`--toolset build` / `ops`）

### 1. 发布、列举与检查模块包

```sh
nofy --toolset build package repo-manage local --action add
nofy --toolset build package publish local --directory ./modules/workspace/files
nofy --toolset build package list --repository local
nofy --toolset build package inspect local workspace-files --version 0.1.0
nofy --toolset build package inspect local workspace-files --version 0.1.0 --include-source=true
```

发布前，内核会先用真实注册工厂校验整包，任一问题不通过则整包拒绝发布：

- 每个模块的 `factory` 必须已注册；
- 模块 `config` 符合工厂配置 Schema（一次性列出全部问题）；
- 工厂依赖槽均绑定到种类相符的包内模块或声明输入，多余或错名绑定亦会报错；
- 无外部依赖的独立模块会预构建校验（例如编译错误会在发布阶段直接拦截）。

`$parameter`、`$setting`、`$input`、`$when` 等占位符在包被具体工程实例化前保持未定态，不误报错误；占位符之外的静态错误照常通过 `error.details.issues` 返回。发布校验不安装外部依赖、不执行业务脚本，也不限制包体大小。

### 2. 在工程中引用、升级与移除包（`project.patch` `set_package`）

假设受管工程 `coder` 已定义运行环境资源 `runtime`，将以下补丁保存为 `use-files.ops.json`：

```json
[
  {
    "op": "set_package",
    "alias": "files",
    "repository": "local",
    "name": "workspace-files",
    "version": "0.1.0",
    "parameters": {
      "workspace": "/absolute/workspace"
    },
    "bindings": {
      "environment": { "$module": "runtime" }
    },
    "agent": "main",
    "slot": "tool_packs",
    "export": "read"
  }
]
```

提交补丁、校验、发布激活并导出离线归档：

```sh
nofy --toolset build project patch coder --expected-revision 0 --ops @use-files.ops.json
nofy --toolset build project inspect coder
nofy --toolset build release check --mode plan --source '{"project_id":"coder"}'
nofy --toolset build release deploy --mode activate --source '{"project_id":"coder"}'
nofy --toolset build project export coder --export-format archive --output coder.tar.gz
```

两个工程或两个 Agent 可按摘要共享同一模块包实现，各自传入不同的 `parameters` 与 `bindings`，别名（`alias`）负责隔离包内模块 ID。升级版本只需提交新的 `set_package`（保持同一 `alias` 并更新 `version`）；移除包导入时在 `set_package` 中传 `"remove": true`（须先解除其他模块对其导出的引用）。已发布的旧 `release` 与运行中的 `generation` 不会因新包发布被改写。

### 3. 包下架与孤儿对象回收（`--toolset ops`）

```sh
# 下架/恢复指定包版本（不破坏已引用的历史 release）
nofy --toolset ops package admin \
  --action yank \
  --repository local \
  --name workspace-files \
  --version 0.1.0 \
  --yanked=true \
  --expected-revision "$REPO_REV"

# 干跑或执行孤儿内容对象垃圾回收
nofy --toolset ops package admin --action gc --dry-run=true
nofy --toolset ops package admin --action gc --dry-run=false
```

## 目录与 Git 仓库来源（`package.repo_manage`）

`package repo-manage` 通过原生 JSON 对象 `--origin` 支持三种来源类型（`kind`：`managed`、`directory`、`git`）：

```sh
# 1. Host 目录仓库（需 resources 权限；目录必须为私有状态目录之外的规范绝对路径）
nofy --toolset build package repo-manage workspace-modules \
  --action add \
  --origin '{"kind":"directory","host_path":"/absolute/host/modules"}'

nofy --toolset build package repo-manage workspace-modules \
  --action sync \
  --expected-revision 0

# 2. Git 仓库来源（仅读取提交对象，不 checkout、不执行客户端 Hook 或脚本）
nofy --toolset build package repo-manage upstream \
  --action add \
  --origin '{"kind":"git","url":"https://example.org/team/modules.git","reference":"main","subdirectory":"modules"}'

nofy --toolset build package repo-manage upstream \
  --action sync \
  --expected-revision 0

# 3. 查看仓库与当前 revision，显式带版本移除
nofy --toolset build package repos --repository upstream
nofy --toolset build package repo-manage upstream \
  --action remove \
  --expected-revision 1
```

> 启动 `nofyd` 时若传入 `--module-dir "nofy=$PWD/modules"`，守护进程会自动将该目录挂载为只读目录型模块源。`sync` 与 `remove` 在 CLI 与 MCP 下均强制要求显式 `--expected-revision`；`sync` 是唯一的目录/Git 采集动作，整批验证通过才原子更新目录，构建与部署阶段绝不暗中拉取远端 Git。移除仓库仅解除来源登记，既有引用与已发布 `release` 仍可解析。

## 包清单格式

仓库根目录的 `module-repository.json`：

```json
{
  "format": "nofy.module-repository/v1",
  "packages": ["prompts", "tools"]
}
```

每个包目录包含 `module.json` 与 `source-files.json`（或 `module-files.json`）。清单仅收录显式声明的相对路径（含清单自身），严格拒绝绝对路径、父级逃逸、符号链接与特殊文件。

```json
{
  "format": "nofy.module-package/v1",
  "name": "review-prompt",
  "version": "1.0.0",
  "parameters_schema": {
    "type": "object",
    "properties": {
      "text": { "type": "string", "default": "Review the code." }
    }
  },
  "inputs": {},
  "modules": [
    {
      "reference": { "$module": "prompt" },
      "factory": "prompt.static",
      "config": { "text": { "$parameter": "/text" } }
    }
  ],
  "exports": { "main": "prompt" }
}
```

内部模块用 `$module`，外部输入用 `{"$input": "environment"}`，`inputs` 声明期望 `ModuleKind`。参考实现见 [workspace-files](../../modules/workspace/files/module.json)（含 `read_file` / `write_file` / `edit_file` / `make_directory` / `list_files` / `search_files` 六个工具；Python 与外部依赖由使用者自行提供）。

## MCP 工具映射与离线导出

仓库与包相关的 7 项操作全部具备同构 MCP 工具：

- `--toolset build`：`nofy_package_repos`、`nofy_package_repo_manage`、`nofy_package_list`、`nofy_package_inspect`、`nofy_package_init`、`nofy_package_publish`（结合 `nofy_project_patch` 的 `set_package` 在工程中引用/移除包）；
- `--toolset ops`：`nofy_package_admin`（`yank` / `gc`）。

通过 `nofy --toolset build project export <id> --export-format archive --output coder.tar.gz` 导出离线归档时，内核会在归档副本的 `.nofy-module-packages/<digest>.json` 中物化所引用的完整包字节，不含访问令牌、模型密钥或外部解释器。权限要求：`repos`/`list`/`inspect`/`init` 需要 `read`；托管仓库 `add`/`remove` 需要 `edit`；目录/Git 登记与 `sync` 另需 `resources`；`publish` 与 `package.admin` 需要 `publish`。验收记录见[模块仓库记录](../verification/module-repositories.md)。

## 可执行文件：包内声明，不依赖宿主权限

每个源码文件的 `executable` 标志参与包摘要计算（线格式 `{"encoding","content","executable"}`）。为消除 Unix 可执行位与 Windows 无执行位导致的摘要分歧，包内使用普通文件 `source-executables.json`（列在 `source-files.json` 内的 POSIX 相对路径 JSON 数组）显式声明可执行集合：

```json
["bin/run.sh", "tools/setup.py"]
```

核心规则：

- **有声明则仅看声明**：通过 `package publish --directory`、目录仓库或 Git 仓库采集时，仅按 `source-executables.json`（或命令行 `--executable` / `--no-executable`）决定 `executable` 标志，忽略宿主权限位与 Git `100755`，确保 Linux / macOS / Windows 生成完全一致的摘要。
- **声明与清单一致**：声明不存在的文件、重复路径、不安全路径或声明自身均返回 `local_input` 拒绝。
- **缺省兼容与行尾固定**：无声明时 Unix 按文件执行位回退、Windows 记为不可执行（CLI 在 stderr 发出提示）；跨平台 Git 检出建议使用 `.gitattributes` 固定 LF 行尾以免字节摘要漂移。
