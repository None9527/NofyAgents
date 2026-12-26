# Runtime Resilience 2.0 — 长推理与故障恢复设计评审稿

状态：设计评审，尚未实现。基线：main d080cc77；C5 候选 60a4a3b6。
目标：模型能力优先、低摩擦、可信执行、异构可替换，不新增第二主 Agent 或第二套 Runtime/账本。
本阶段暂停 C5 真实模型评测；不重新发出两个未知物理请求。之前的实验数据保持原样。

## 1. 根因和证据等级

C5 首轮 HTTP 500（120.24s，无单位用量回执），原请求未知。续跑是独立 authority；
5 次 HTTP 200 完成（83,878 input + 2,751 output），第 6 次 HTTP 200 在 119.97s
下游 BrokenPipeError，无终止标记或用量。与连接 timeout_ms=120000 一致，
不能判断上游如果继续执行的结果或收费。不是业务评分。续跑里已发生 22 次本地工具调用，
不能从对话头重新开始。两次未知回执不得修改、丢弃或默认零收费。

参考源码固定版本（非推断专有产品内部）：

| 项目 | 可确认事实 | 借鉴与边界 |
|---|---|---|
| Codex ba057e4 | model-provider-info/src/lib.rs：HTTP 4 次重试配置、stream 5 次重试配置、idle 300s、WS connect 15s。core/src/responses_retry.rs：错误决定、退避、Retry-After、WS→HTTPS，特定断连可持续等待。sse/responses.rs：等待下一事件的 idle timer | 分离连接、采样重试、流恢复；重新采样不等于恢复已接受的原流。 |
| DeepSeek Harness fcc0ad46 | llm-deepseek/src/adapter.ts + defaults.ts：300s idle watchdog，在流读期间刷新活动；llm/src/retry-policy.ts：normal 5 次、always 可持续等待；llm-retry/src/index.ts：先记 retry 事件、再 cancellable backoff | route 拥有策略，Runtime 执行。不要照搬不区分实际副作用的 always。 |
| Pi 0c5b7ee | coding-agent/src/core/settings-defaults.ts：Agent 3 次，2s base；ai/src/utils/provider-retry.ts：SDK 内置重试关闭，显式可取消退避、Retry-After | 不能叠加 SDK、gateway、Runtime 等多层重试造成乘法放大。 |
| Comma 66ab3dc | systems/gateway/comma-station-gateway/src/api.rs：明确未发送与已经送达但结果未知的错误区分 | 工具执行应区分传输失败与外部效果未知。该文件是 station 工具协议，不是其 LLM 推理实现。 |

结论：成熟框架通常把传输存活和思考总时长分开；Nofy 已拥有更严格的持久化证据与物理发送权威，
但默认的时间策略过窄，且未知计费与未知外部效果耦合。二者均须修复，不能用弱化证据来获得可用性。

## 2. 现有调用链和影响矩阵

Main Agent / 自定义 Agent / compaction / child / workflow
 -> shared sample_model / ModelRequest + pending_model
 -> governance (scope / reservation / fingerprint / generation / attempt)
 -> model.supply / image_fallback / context_fallback
 -> model executor / protocol Native Codec 或 Rhai adapter
 -> HTTP/连接池/stream
 -> ModelChunk.Completed -> 已确认模型响应持久化 -> 本地工具执行
 -> Host/SSE/CLI 读事件与 run 控制（不是模型物理发送者）。

| 现有位置 | 事实 | 调整方向 |
|---|---|---|
| executors/models/connection.rs + driver.rs + errors.rs | 120s 默认，HTTP client 和外层 tokio deadline 叠加；流读 idle 默认 30s（评测覆盖 60s）；HTTP client 无隐式重试 | 有效时间策略只解析一次；分离 connect、first activity、read idle、可选绝对期限。有限协议步骤、输出内存/资源上限独立保留。 |
| executors/models/declarative/schema.rs；3 个 modules/models/*/module.json；supply/module.json；main-agent settings.schema.json/preset.json | timeout 与 idle 的正整数及 600000 上限分布在多级公开 schema；主备连接亦复制 | 在生成源上统一版本化连接契约，旧发布固定语义（v1 的显式 120s 不悄悄重释），新发布缺省 no total deadline；generated preset 与 schema 同步。 |
| runtime/model.rs::*ModelFailure, ModelDelta, ModelChunk | retryable bool 与 status/code；Status delta 不算 substantive；has_hosted_tools 只检查请求声明 | 输出和故障事实与策略建议分开；适配器声明 capabilities，宿主验证权限，不把 bool 当成重放许可。 |
| runtime/model/supply.rs::FallbackModel；image_fallback.rs | 未交付 substantive chunk 才可切换，ambiguous transport 阻断，hosted tools 默认禁止自动 fallback；历史兼容检查；预留多路物理上界 | 不删这些边界。所有新物理发送共享 admission；降低不必要的多路预留须另外证明逐次准入正确。修改有效上下文的回退是新逻辑采样，不能伪装原请求。 |
| governance/{profile,declarative,runtime,model}.rs + InstalledBudget | max_attempts 1..=5 进入安装权威、声明、治理身份（digest）和组合 min；sample_model 按 attempts 循环、保存 retry_at、支持取消 | 不是把 max 改大即可。保留既有冻结 Identity 与账本别名；把 route 退避/选择与硬累计预算解耦，重试仍在同一账本，必须使用新物理身份。 |
| model/physical.rs；governance/recovery.rs / evidence.rs / model/evidence.rs | pre-IO claim、物理序列、request digest、ReceiptAuthority、已准备结算、重放保护。retry ticket 只给已结算失败；证据 ticket attempt<5、证据大小有界 | 复用 journal，不引入第二权威。新 attempt 变更需版本化并更新 ticket、索引、校验、回收；禁止用大数字或伪造 receipt 绕过。 |
| governance/model/unmetered.rs / recovery/unmetered.rs | durable unmetered 也有 journal；已有不同分支，异常路径语义非完全一致 | 同一失败、效果、重试和证据契约适用于 metered/unmetered，测试二者；无 token ceiling ≠ 无账本。 |
| governance/{engine,runtime,capacity,sqlite,network,memory}.rs | active_operations 增于 reserve，减于 settle；worker liveness 是观察，不能释放 durable usage；未知预留可使其他工作继续等待/阻断 | 必须拆分物理本地槽、远端可能在途状态与计费预留；不可仅在 timeout 后减少 active 计数。远端实际容量不可由本地断线假定释放。 |
| runtime/agent/model_host.rs, state.rs, context_policy, supervisor/*, network_storage/* | pending_model 持久化原请求和 context revisions，压缩封段要求完整交换；已完成工具进入消息历史；子恢复、对账、对象保留都引用原 journal | 失败代次原文/事件保留、只提交一个完整胜者；续传与新采样严格区分；跨模型/配置版本必须经已有兼容及 fenced transition。 |
| Host api/runs.rs、client、CLI | Host wait 15s 默认、SSE lifetime 1h，CLI 已明确等待超时不停止 run；控制可查询 root 和 child retry/reconciliation tickets | 保留观测与执行隔离；不用 browser/CLI timer 杀后台。统一状态投影、可从 cursor 重连。 |
| Eval spec.rs + case_host / engine；scripts/live_eval/main_agent.py、campaign_gateway.py、C5 | native case timeout 最大 600s；评测 helper 120s/60s，gateway 上游 socket 150s；campaign unknown 阻断全队列 | Eval 的评分观察窗口、单用例取消策略、外层轮询与生产请求时间都独立。继续试验须显式定义 admission guard；未知成本不能被当作零，也无需把未相关的其他独立目标判失败。 |

## 3. 三条正交状态，不增加并行执行体系

每个逻辑 model operation 由已存在 thread/run/operation_id + request fingerprint 识别。
generation 是新的采样结果候选；attempt 是该代执行尝试；physical request id 是一次实际
可能发出的请求。重连同一 provider response ID 不是重新采样；新请求必须有新物理 ID。
route、credential authority、发布身份、context/native exchange lineage 绑定，不上传私有凭据。

A. **执行进度**：intent persisted → admitted → claimed → streaming → completed/failed/cancelled；
   transport interrupted 并不等价于远端失败。claim 是本地 fence，不是远端已接收证明。
B. **效果状态**：没有可能的外部效果 / 有权威 no-effect 证明 / 已确认效果 / 可能有作用而未确认。
   前两类允许在策略和预算允许时新采样；最后一类禁止重复提交相同影响。
   纯推理必须由受信任安装的 route/adapter contract 和冻结请求共同证明；未知第三方 adapter
   或 gateway 隐式 hosted tools 默认保守。仅检查 hosted_tools 为空不足以对任意第三方做保证。
C. **计费状态**：已知用量、明确未发、权威 no-admission、已知部分+未知余量、未知待查。
   HTTP status、socket cancel、无响应、missing usage、404 查询不能证明零用量或无效果。
   用户允许成本不是允许未确认外部动作重复。

状态组合通过现有 physical journal、model journal、budget scope 投影导出，不能持久化
三个相互矛盾的独立真值库。设计中 evidence、policy decision、chosen action 必须有明确区分；
所有决策的输入、outcome、复核权威可追溯。只要没有可证明的副作用阻断、真实硬预算或权限阻断，
工作应继续而不要求用户参与传输事故处理。

### 3.1 不确定计费的合法后续

定义新版本的原子 transition『封闭原执行候选、保留原未知账务并解除本地执行占用』。
这是设计要求，不是当前 settle 能力。原 physical receipt 原样保留；补充迟到用量在同一账本
以原 attempt ID 追加一次不可变 settlement amendment，绝不覆盖初始事实。
若最大 token/总次数/金额是硬授权边界，必须保留该次已知最坏上界和实际已确认用量，
在剩余额度内新 admission；没有可信上界时不能承诺硬额度。明确短路的无发送不能被错误计费。
无硬 token 限制场景无需冻结无限 token 预留，但要报告未知请求数量与计费风险，仍守并发、权限、
运营者明确物理请求上限/期限；计费结算后不能双加。未知账务保留对账索引直到权威确证或明确
归档未决，查询超时不会创建零费。不能因另一个模型成功就冲销原请求。
请求声明/响应头都不能由模型自证真实；对外模块的副作用能力按可信安装的声明校验。

必要的存储变更：在现有 BudgetStore 的同一 versioned operation/receipt namespace 内引入
可证明的历史待对账状态和本地占用 release。保留原预算保留和可追溯 attempt/source。
原事务 fence 内同时更新操作状态、执行占用、预留、reconciliation 索引、可选新代 admission；
实际每次物理发送 claim 仍先于 IO。失败中途 crash 恢复可精确重放 transition，迟到 receipt
按 ID 幂等补充，只更新账务不替换已获胜答案或执行旧工具。SQLite/PG/MySQL 和 in-memory
行为一致；不允许因为 adapter 恢复时变更 bound 而扩大旧授权。
从现有 reserved/active/liveness 推导新权威的迁移方案要先通过崩溃测试再确定具体数据形状；
若不能原子交接，不能启用自动 unknown 续跑。

### 3.2 流式响应、模型切换与本地工具

原生 resume（provider 确认支持同一 response/sequence）可续收，保留 native request ID、
cursor、去重并校验顺序与缺口。若服务无可靠续传能力，标记旧 stream interrupted，
新 generation 独立呈现；不能把两个模型的 reasoning/tool fragments 拼成一个完成响应。
UI 事件允许展示临时文本，但必须 generation/attempt 隔离，明确 superseded/committed，
历史只把验证完成候选作为权威助手消息；保留旧事件供查证。迟到旧代 delta 不得更新当前对话。
Tool call 只来自完整验证、已持久化的获胜 exchange；partial JSON 绝不能提前触发本地工具。
已完成的本地工具回执及工作区状态沿原 run 恢复，不从头重做。Hosted tools 有独立外部效果，
只有 provider 可信的幂等/状态查询/无效果证明可解除重放门禁。
native opaque/refusal/structured output、compaction/child 等仍走现有兼容与证据链。
模型不受固定思维模板限制；需要换协议时可用已有无损历史/可验证投影重新构建新的采样请求。

## 4. 策略归属与合理默认

| 时间/资源 | 归属 | 缺省/语义 |
|---|---|---|
| connect/TLS | Transport | 15–30s 起始建议，具体路由可调整，仅建连。 |
| 首响应/首语义活动 | Provider Adapter/Transport | 以 5min 为保守起点，模型能力/队列特征可覆盖；没有 header、只有 header 或仅心跳分别观察。 |
| stream idle | Transport | 以 5min 为保守起点；只在等待网络 IO 时计时，避免把本地解码/队列背压误判远端 idle。 |
| semantic progress | route health + Main | reasoning delta、tool fragments、状态/原始 byte activity 的证据分别记录。heartbeat 不是完成进展；长无语义活动提示/诊断，不仅因此硬杀健康推理。 |
| optional attempt absolute deadline | deployment/operator authority | 新版默认无；明确用户/服务约束时使用。无期限仍可取消、仍有资源/内存保护。 |
| task deadline | task-tree authority | 默认无总时间限制；显式 deadline 跨重启保持，不能重置，子继承。 |
| backoff / recovery | route policy + Runtime | 尊重有效 Retry-After、指数退避和 jitter、取消、路由冷却。默认快速恢复几次后转入低频冷却/备用路由/暂停等待，不无上限热循环。 |
| tool / subprocess / verifier | 各执行器契约 | 独立期限与取消、进程树回收和效果验证。不能随 LLM timeout 放开工具超时。 |
| Host lease / API / SSE | Host | lease 表示本地 ownership 与 fencing；观测会话超时仅重连。资源槽释放不推定远端无效果。 |
| Eval observer | Eval | 观察限额和明确实际取消应分别定义；标记 outcome unknown/incomplete，不把测试超时当业务错误。 |

模型决策与 route 基础设施之间：可确定的瞬时网络故障由运行时自动重试，不额外消耗模型调用；
在 verified semantic boundary 将恢复摘要/可用 routes 提供给 Main，允许它选下一步、拆分独立任务、
修改策略、调度子 Agent/workflow、请求切换复杂模型。不可执行未知副作用的门禁不能被推理覆盖。
已有治理的 retry attempt 上限 v1 仍按冻结配置执行；新版本采用选择性策略：默认有限的连续重试
到达后进入冷却或 provider 有明确恢复信号才继续，用户有授权总限额时必须守住；不必要求普通用户
填十几个时间/次数参数，供部署者按 route/能力配置即可。新的 policy 不得重新开户；
安装权威、profile digest、alias/live transition 必须提供迁移/旧版兼容策略。

## 5. 故障决策表（预期行为）

| 证据/场景 | 动作 |
|---|---|
| 本地验证失败、明确未发送、凭据无效/不支持参数 | 先修配置；明确临时未发送可重试；永久错误不盲试。 |
| 429、可辨识 503 或明确暂时性拒绝 | 按服务建议退避；仍保留该次物理观察。5xx 不自动证明 no-effect。 |
| 持续有效流超过 120s/600s | 不因任意总时长截断；显式硬限额/取消仍生效。 |
| 一段 SSE lost、usage 尚未知、provider 可可靠重接 | 恢复原响应；若不能重接不假装有续传。 |
| 纯推理断流/500（路线可信且无外部效果），账务未知 | 封闭旧执行候选，保留债务；按明确授权/真实预算新采样或备用路由，生成新物理 ID，经同一恢复权威。 |
| native result 完整但 usage 缺失 | 保留合法业务结果和账务未知，若无硬额度约束可继续；不要为补账重复模型/工具。 |
| Hosted tools 或工具请求可能已影响外部状态 | 先查询确切执行回执/目标状态，未确认不重放；仅互不依赖且不冲突的工作可继续。 |
| 取消/新 steer | 取消当前执行、阻止后续发送/副作用，保留已观察事实；新 steer 创建正确请求并绑定上下文版本。 |
| Host crash/lease lost | 旧 worker fence，查询原 provider receipt；重新获权后不覆盖原物理记录；恢复正当新 generation。 |
| provider unavailable 长时间 | 释放本地 slots/等候，不自旋、不毫无必要每次唤醒 Main；可用 route 或其它任务继续。 |
| 账目存在硬约束且未知预留不够 | 只暂停受该预算影响的工作；不能把额度当无限、不能另开户绕过。 |
| stale response/model event/工具回执 | 根据 operation/generation/lease/version 归档或拒绝；不会改变已经提交的胜者。 |

## 6. 施工顺序：一个完整阶段，三个有依赖的验收门

M1 **长流生命周期闭环**。先修 duplicated timeout source/transport policy/route schemas；
control plane 的观察超时不取消任务；冻结 v1 release 可重放，官方新版本 3 协议 Native 与 Rhai
fallback、model-supply、Eval 兼容。用可控 loopback 做 15min+ 真实持续流、慢首包、大上下文、
idle、backpressure、取消对照（短缩时故障注入也保留，不能替代真实长流）。
不修改 unknown 结算，阶段性保持旧门禁，直到 M2 验收。

M2 **单权威恢复与账务分离**。新增 versioned transition/补充对账先做 offline contract；固定
三轴状态机/route 效果契约；复用 model journal、BudgetStore、ReceiptAuthority、现有 supervisor action、
child/compaction。统一 metered/unmetered、fencing、late result、physical idempotency、
已完成工具不重跑，明确 status 与正文提交区别。验证本地槽释放不等于账务释放、预留的硬限额不越权。
同步 profile/retry ticket、安装资源、公共 SDK 兼容、SQLite/PG/MySQL。先实证哪些既有组件可直接复用，
不可提前承诺所有改动都只涉及 Python。

M3 **产品自主恢复与实际任务**。Main 只接收失败摘要及有关候选，不被强制使用固定路由，
控制面支持 retry/backoff/wait/reconciled/superseded 投影和 Host restart/reconnect；
实际远端无结果回执能力的 route 明确降级。无人工参与的连续多工具、多会话、子 Agent、workflow、
跨模型、改需求恢复；对照原始 C5 成功目标与剩余未入场任务，在新冻结 manifest 记录独立实验。
原两个 unknown 收据独立，未跑与业务失败不混淆。不为刷通过率更换任务评分。
M1/M2/M3是同一个阶段的依赖门，不另开平行 feature branch，不堆无证据特性。
验收后一次性候选三端/三数据库回归，报告再决定合并 main。

## 7. 验收矩阵（阻断门）

| 类别 | 注入/实验 | 强制证据 |
|---|---|---|
| 时间与存活 | 首响应慢，持续流15min+，only heartbeat/idle，大 stream 与本地背压，3 codec + 外部适配 | 活跃流完成，idle 信号准确，阈值相互不覆盖，取消/资源回收。 |
| HTTP 及可取消退避 | DNS/建连、未送达；429 Retry-After；500 未知；401/400；WS转HTTP（如能力支持） | 不隐藏重试、真实发送次数、服务器等待建议、无越权或无限热重试。 |
| 流恢复 | 终止标志前断流、有/无 resend cursor、late old frames、乱序重复、首包已返回 | 一个权威完成结果；新旧代隔离；部分 tool JSON 无副作用。 |
| 账务 | 未发、未知、部分用量、完成无用量、迟到 usage；硬与无硬限额 | 保留风险、原始收据、迟补幂等；已知/未知分别统计，本地 slots 恢复，硬额度不超。 |
| crash / concurrency | claim 前后、原结果/receipt 持久化之间、defer/re-admit、late settlement、双 worker、root/child | 事务 CAS fence，无重复 admission/settlement、原证据不被替换。 |
| 作用安全 | hosted tool、未知效果工具、受信任纯推理 adapter、无声明 adapter | 未知效果阻断重放；有 no-effect proof 才解除；独立任务可进展。 |
| 状态与历史 | compaction、跨模型 opaque 历史、同 session steer、中断后重启、旧 release | 可验证完整原文、上下文版本、已执行 tool IDs 和结果一致；未提交片段不污染语义记忆。 |
| 部署边界 | Win/Linux/macOS，SQLite/PG/MySQL，公共 SDK v1/base + 新版 release | 旧 schema、已存 checkpoint、旧 recovery tickets 兼容，新增契约生成/校验闭环。 |
| 真任务/Eval | 5–10 个含真实代码修改/CI/文档/工具故障的长程目标，真实模型 A/B | correctness 优先；人介入、重复工具、请求、时长、成功率、未知计费单列。成功不依赖手写特例，长流不被误杀。 |

退出前，不把“reqwest 改成 600 秒”“测试过一个 timeout”或“HTTP 200”视为系统成熟。
先验收正常流、再明确未知恢复、最后完整业务效果。结果必须保留失败和未知样本。

## 8. 非目标与关键未决项

- 不改 Agent Loop 固化控制，不强行统一第三方模型或业务 Schema，不做第二 Main Agent，不做 UI。
- 不全面取消安全/内存/工具边界，不把成本优化替代智能。不为了支持较长流就永久保留整个内存流；
  复用事件流与增量存储，必要时 profile 证明瓶颈再改变存储。
- 同一个 operation 的新采样与同一次 provider stream resume 是不同动作。绝不承诺所有 API 都能 resume。
- 不按网络心跳假定模型生成成功；真正的首响应/idle 参数初始建议须经大 context/慢本地模型真实实测。
- 未知账务的原子 defer/reconcile 如何编码、是否需要 v2 store API，以及哪些 adapter 能以可信方式证明
  无外部效果，必须在 M2 的设计实现评审前给出具体事务/迁移证明。
  已发现两个重要冗余：metered/unmetered 分支、各层重试/fallback 嵌套，先收敛共享语义，
  不为了删除代码而破坏可替换工厂。没有已证明的权威链就保持原有保守暂停。
- 本文不授权新 paid admission；恢复 C5 之前需完成相关门禁并保留全部历史 ledger。

## 9. 真实协议语义补充（设计门禁，尚未实现）

本次复核不增加 provider 接入范围；仅明确 M1/M2 的既有承诺如何验收。

- **排队不等于失活。** DeepSeek 官方说明请求在开始推理前可以持续发 SSE 注释或 JSON 空行，
  等待开始的服务端上限为十分钟：[Request Keep-Alive](https://api-docs.deepseek.com/quick_start/rate_limit/)。
  所以 5min 不能作为跨路由的首次语义 token 强制上限；需要独立观察 header、有效网络字节、
  provider queue 状态（若有）、语义进展、终态。心跳仅刷新传输活动，不能推进语义 cursor，
  不能宣布请求完成。全局总期限仍仅来自显式授权。M1 加入超过 5min 只有合法心跳后正常完成的
  流、真实连接静默、一直只有心跳的诊断/可取消等待三组对照，不通过固定首 token 限制伪造通过。
- **HTTP 200 并非推理成功。** [DeepSeek Messages](https://api-docs.deepseek.com/guides/anthropic_api/)
  文档明确描述等待开始超时后，可能推送不带事件名或 type 字段的 error JSON 帧并关闭。
  当前 transport/sse.rs 未命名事件的 event 是空字符串；
  models/native/messages.rs 和 modules/models/messages/messages.rhai 都先从 type 或 event 判定 kind，
  因此该帧可能落入普通 status 分支，随后被 driver.rs 归类为 truncated_stream，丢失明确 provider 失败语义。
  这是源码路径风险，未做动态复现。加入相同原始 wire fixture，对 Native 和 Rhai 降级均检查
  错误类型、终态未提交、原始失败证据（受脱敏约束）、用量缺失仍未知、无自动重放副作用。
  对 completed/incomplete/failed/取消、截断以及 usage 缺失分别验收，不把合法协议终态、完整工具参数和
  已达成业务目标混同；已返回的合法部分用量也不能丢弃或推断全量。
- **连接恢复和重新推理的请求性质不同。** [OpenAI Background Responses](https://developers.openai.com/api/docs/guides/background)
  提供可选的同 response_id 恢复能力，但 keepalive 的序号不属于已存响应事件；
  按已持久化、已应用的语义事件 cursor 恢复。单纯持久化一个收到的序号而未原子保存相应候选输出
  会在崩溃时跳过内容。必须以同事务推进 staged output 与 cursor，或从更早位置幂等重播并证明一致。
  原 response 的状态查询/重接属于带原 response 身份的传输操作（仍有真实 HTTP 调用与限流），
  不另计为新模型 generation；新采样独立 admission。并非所有 OpenAI-compatible 网关都支持该特性。
  [Claude Streaming](https://platform.claude.com/docs/en/build-with-claude/streaming) 的普通文本续写是重新请求，
  而 [Resumable Messages](https://platform.claude.com/docs/en/build-with-claude/resumption) 是另一个受能力契约约束、
  有 replay block 标记的机制，不能混用。M2 注入高序号 keepalive、收到而未持久化即崩溃、重复或乱序事件，
  同 response/不同 response 的迟到结果；精确复原内容且不重复发送、无旧代 tool 执行。
- **模型层也可能执行外部操作。** [Remote MCP](https://developers.openai.com/api/docs/guides/tools-connectors-mcp)
  和 [Claude Server Tools](https://platform.claude.com/docs/en/agents-and-tools/tool-use/server-tools)
  展示 provider 自行执行工具的路径。不能仅凭无本地 tool receipt 判断纯生成。
  对支持的 effectful hosted capability，模拟 provider 写入成功后丢流（可能连 hosted tool delta 都没收到），
  恢复必须阻止重新生成造成重复写；若未支持该能力，则显式安装及 admission 门禁应拒绝它。
  迟到的原物理账务证据只允许给原 attempt 对账，即便已换路成功也不改胜者。
  没有可信费用上界时，不宣称能保证硬金额限制；已明确的硬额度必须维持未知预留。

这些是既有架构的精化，而非增加独立状态引擎。按 M1 → M2 → M3 的原阶段推进；
provider 恢复能力全部以可信 route 声明及实际协议验证为准，不按供应商品牌名猜测。

## M1 施工记录（2026-12-27）

首次实施：保留原 resource.model_connection、ConnectionConfig 和 V1 路由摘要的冻结语义；
同一 ConnectionFactory/driver 实现新增版本化 resource.model_connection_v2，主线新版本
main-agent@0.3.11、模型协议和 supply 包切到 V2。V2 默认无绝对期限；连接、响应 header（含发送）、
首 body 和流 idle 分开，显式 timeout_ms 仍作为绝对 operation deadline。连接默认 15s，
header 与 stream idle 默认 300s，首 body 默认同 stream idle。正常网络心跳可保持传输，
不产生语义事件；不改变旧 SDK ConnectionConfig 的 Rust struct literal。
已载入的 V1 发布继续使用原 120s/30s 默认与原账本身份。

Messages 未命名 error 的 Native/Rhai 路径由新精确控制源 MessagesV2 修复；
V1 仍使用旧的精确源码 hash 和原行为。版本化控制源校验不是可忽略的测试。
Eval 显式 case timeout 范围扩大到 24h，仍是明确取消策略；API wait/轮询不是 case deadline。
真实 Eval helper 不再默认写入 120s/60s，总请求期限不与评测 observer 绑死；
campaign gateway socket idle 提升至 300s，尚需按真实 provider 路径进一步验证。

迄今 executor 37 unit + 37 model profiles + 12 model transport = 86 通过，1 个长墙钟测试
单独在 WSL user service 中运行（950s 合法 SSE 心跳后完成，无外部 API 请求）。
项目生成源与 module sync 通过。完整 Host、Eval、SDK/Python 仍在运行，不提前宣布 M1 完成。
首次 Python 测试 1 个失败来自未导出共享 CARGO_TARGET_DIR 的执行环境，不视作代码失败，
完整门禁在同一构建目录重新运行。M2 尚未启用未知账务续跑。

### M1 本地验收结果（2026-12-27 01:36 CST）

独立 loopback transport 长队列真实墙钟 950.22s，通过 1/1；一直心跳到合法完成，
仅一个物理请求，不等同于远端模型能力基准。86 个 executor 测试和 13 个独立 Host model_program
测试通过，包含直接在 Host 装配 V2 连接而非 Main Agent：三协议 Native/Rhai、状态/取消、历史和大流。
Project/Eval 123 项通过、Python 193/199 通过（6 个既有条件跳过）、SDK/路由/Schema contract、
模块生成同步、依赖边界与 lint ratchets 通过。首次 source.rs 失败来自新工厂名与仍期待 V1 的断言；
修正为精确 V2，并新增主备配置默认不注入总期限与显式各时间参数的真实装配验证。
另补已收到 HTTP 429 却持续滴流的诊断路径：保留 HTTP 状态和 Retry-After，诊断正文独立设
短上限，不把终止拒绝当成无限活跃推理。Lint 拒绝新 expect/indexing，经正常结构化校验修复。
尚未运行候选三端 CI，待整个阶段最终验证；main 不动。

层次确认：时间生命周期是 executor / Runtime 的版本化公共能力，Host 注册并承载，
Main Agent 只通过声明选择工厂，完全不处理底层重试和 deadline。第三方 Agent 用同一工厂。
M2 不在 Main Agent 中构造任何专属恢复状态。

## M2 事务设计审查与第一层施工（2026-12-27）

经源码追踪，真实关键耦合在 BudgetStore 的 Operation—not 在 Main Agent：
claim 后 active_operations 一直占用，直到 settle 才同时释放 reserved 并增加 used。
当前 metered 遇到 ambiguous_transport 直接暂停，而 durable unmetered 分支会把部分未知失败
作为普通失败并清掉 pending；不能扩大重试次数掩盖这两个问题。

### 先证明账本的不可分割事务

现存 Scope/Operation/Receipt/Events 是唯一预算权威，保留原表，不新增账本。
新增 typed ModelDeferral（非反序列化，不由模型/模块配置构造）将原 operation_id、fingerprint、
全体有序 floors 与 durable physical intent 摘要绑定。defer_model_group 是所有 floors 的同一事务，
默认 custom store 拒绝不支持的原子操作；原收据仍为空，dispatched fence 保留。事务仅：
- 释放一份原本地运行占用 active_operations，并停止相应 liveness，不代表远端槽已释放；
- 原 reserved 完全保留，不虚构 used=0；原 PhysicalReceipt 仍保存已知与未知的真实证据；
- 原 Operation 加不可变 deferred_digest，budget root schema 升至 v2。旧引擎的 v1-only
  事务校验因此拒绝更改该账本，绝不悄悄降级；正常未进入 deferral 的账本仍是 v1。
- 已关闭候选不能再次 claim；相同 deferral 可幂等重试，伪造 digest、已结算或不一致 floor 拒绝。
- 后续原 receipt 使用原有 settle_group：减少原 reserved、结算原实际用量，但不重复扣
  active_operations（尤其另一个执行候选已经占用该槽时）。

这不是启用自动续跑。下一步必须让 physical journal 产生这份 typed proof，不能直接用错误码构造。
本地、SQLite、PG、MySQL 共用纯状态转移，同一原生事务存所有 floors；FencedRuntimeState
及通用 Runtime authority wrapper 都转发新能力。当前内存与 SQLite 重启、过期 owner fence、
双 floor 失配回滚、旧请求拒绝、新活动与迟到原结算、显式 hard cap 均已有测试。
专用真实 PG/MySQL fixture 已加入原 storage CI；本机未运行该数据库服务。

### 下一门：物理 attempt 的写前意图与临界区

复用 model/physical.rs 现有 CAS journal，新增不可变 deferral intent（不再引入独立状态库）：
绑定原 ticket、原 physical receipt snapshot、scope 及完整 BudgetRequest 列表、错误原因和可信
effect classification。原始未知的 snapshot 不能被迟到观察冲掉。必要顺序如下：
1. 检查 route 的受信任纯推理能力与冻结实际请求；关闭 ModelDispatch 的发送门，
   对未知 hosted 外部效果默认不续跑。BudgetStore 本地容量不是 provider remote concurrency 保证，
   实际 Executor/route 槽仍用自身真实 liveness 控制。
2. CAS 持久化原 attempt 的关闭 + deferral intent，原物理 claim 从此不可再出发。
   现有 prepare_settlement 已经是类似写前日志，但其 closed 会阻止 unfinished_receipts；
   必须区分 closed-for-send 与 settled，已有 deferred 的 journal 仍允许原授权的账务 lookup。
3. 执行 group transaction，再持久化/读取原 logical attempt 已退出的权威决策。任何 crash 区间，
   都先按原 intent 重做幂等 deferral—not 重发旧 request。只有完成该事务且另一次 admission
   成功之后，才有新的采样权。不得通过伪造 BudgetReceipt 把未结算伪装成 Replay 成功。
4. 同一 logical operation 的新代次跨重启可继续。旧候选已失去提交业务结果的权限；
   provider receipt 到达只对原 floors 对账：通过原 journal/authority 验证，保留原未知证据，
   写入独立的原账务最终结算而不是替换获胜上下文或执行旧 tool。唯一可信主提交
   仍使用既有 pending_model/context revision 机制。
5. 为避免旧任务完成后原未知费用失联，deferral intent 必须保存全部原 floor identity 与
   reservation/fingerprint，并与现有 reconciliation pending/index/retention 同步；不让
   finish_model_attempt/clear_settlement 删除未决账务。只有原账务确认后清 pending。
6. 确认未发送、确定拒绝、明确已完成响应但缺账务等分别走各自状态；有已完成合法业务回复时
   不因缺失用量而重新采样。metered/unmetered 落地共享的事实分类与语义候选关闭规则，
   仅计费提交路径随存储能力不同；未知的未计量请求也绝不能被默认零费用。

截至此提交仅已实现第一个账本事务层，生产调用链仍未启用 deferral，需完成物理意图和可信路由、
可重试的 generation/attempt 调度、崩溃与迟到账务验收才启用。Main Agent 无任何新增专属状态，
SDK 自定义 Agent 与 workflow/child/compaction 同样可使用。未消除旧有 unknown-transport 暂停，
也没有恢复 paid C5。

### M2 物理写前意图的保守闭环（2026-12-27 02:01 CST）

基于 db67e67a，新增 native physical journal 的不可变 DeferralIntent。它保存原请求的
完整 floor scope/BudgetRequest、原始物理观察快照、local dispatch count，以及是否无预算账本。
只有原 transport fence 关闭且 physical claims 与本地计数完整匹配，才可以 CAS 关闭原候选。
迟到的观察只填补原记录未知字段，不改变初始快照与 proof digest。
预算层使用该 proof 完成原组事务；重启在 intent 持久化但账本未提交的窗口，可按原 proof
幂等完成事务，不重新执行原采样。已有 deferred journal 仍可从原 ReceiptAuthority 核对用量，
但拒绝以操作员的新回答替换已退出候选。未计量与计量执行（仅新版受控适配器）共享对
ambiguous retryable transport failure 的分类，并保留原 pending evidence。
V1 和未明确支持新物理语义的自定义适配器/预算 store 仍保持原保守路径。
各路径共享同一个 Runtime/model journal，而不是 Main Agent 的特殊逻辑。

重要：**仍未授权自动发出新模型采样**。旧候选在账务未知时仍暂停；新候选需可信 route effect
contract、实际发出的 wire request 查验、独立 generation/admission、可恢复的调度与原账务独立核对。
当前退役后的已知账务仅作为 retired failure 提交，不允许旧内容触发工具或覆盖获胜上下文。
后续需将 effect proof 和 billing outcome 明确分离，扩展 generation/attempt 政策时保留 V1
预算 identity，处理明确拒绝及成功缺用量，不依赖上层 Main Agent 兜底，拒绝无事实的自动重放。
全量真实数据库、真实付费 C5 待 M2/M3 门禁。

### 后续独立阶段：多模态 Context 2.1（用户提出）

静态审查候选 db67e67a：indexed compaction 的 code/context.rs 对当前/源 goal 过滤
UserParts 非文本块，active.rs 拒绝非文本 tool evidence 并只投影模型可见输出；scope.rs 对含
图片用户输入的历史整段判不可压缩（已有断言测试），estimate_model_request_text 明确只估文本；
普通字符串/JSON 里的大文件、媒体和 Base64 缺少通用预处理。当前 InputPart 仅 Text/Image，
不存在原生视频输入的完整类型与区间读取。不是简单将原来的媒体删除。
独立于本次 M2，先做 architecture + offline/real Eval，不能混入恢复账本事务。

参考源码：[Codex image preparation](https://github.com/openai/codex/blob/ba057e4/codex-rs/core/src/image_preparation.rs)
在进入历史前按模型 detail 缩放、可用附件 store 转 file ID；[Codex retained media](https://github.com/openai/codex/blob/ba057e4/codex-rs/core/src/compact_remote_v2_media.rs)
对图像/音频分别计价，原子保留或移除媒体块及边界标签。[DeepSeek image offload](https://github.com/deepseek-ai/deepseek-harness/blob/fcc0ad46/packages/compaction/compaction-image-offload/README.zh.md)
通过持久化 image/offload 事件把旧图片投影为引用及路径，跨重启/路由保持决定，但由路由拒绝驱动。
[Pi](https://github.com/earendil-works/pi/blob/0c5b7ee/packages/coding-agent/src/core/compaction/utils.ts)
纯文本摘要，工具正文固定长度，读文件分页；[Gemini CLI](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/context/chatCompressionService.ts)
在摘要之前按工具正文和 inlineData 预算预截断，超大文本保存到文件，若原始历史估算仍适配则仍送原始数据；
[OpenCode V2](https://opencode.ai/docs/compaction/) 近期附件描述化；
[Gemini agentic video](https://ai.google.dev/gemini-api/docs/video-understanding#agentic-video-understanding)
提供动态按目标读取时间轴的帧/音频能力。文件 ID 只是传输引用，并不意味着零模型输入成本。

设计目标：原始内容对象身份与权限隔离、内容寻址与元数据、模型按需读取页/行/时间/区域/分辨率；
区分输运字节、进程内存、实际媒体 token、语义上下文。摘要输入先构造可回溯的紧凑投影，
不是将整个原始媒体序列化到文本；同时允许主动视觉推理、原始内容再次按需取回。
旧媒体不可一直成为不可压缩障碍；当前尚未观察的用户输入或工具结果必须保留，不能提前遗漏。
不用固定帧率/缩图尺寸/字符数卡死智能，也不默认把所有原始大型对象送到第二个模型。
验收包括真实混合图片/视频/大 PDF/日志，任意文本或 JSON 嵌入 Base64/附件，不同路由 file ID 命名空间、
已观察与未观察媒体、权限边界、故障重启与原件恢复；对照无预处理、只做纯文本摘要、智能可逆投影，
量化正确率、重复读取次数、总 token、序列化/内存、任务耗时和人工介入。先解决真实任务约束，
不把压缩比作为单一目标。


### M2：执行效果与账务分离的原始证据

GenerationEffectAuthorityBinding 是部署时可信能力，不是模型提示、网关错误码或账务回执。
V2 Executor 提供真正编码的 wire body，Runtime 自行计算该 body 的 SHA-256；只有精确 route 与
body 经安装的可信分类器确认纯生成，才把该 authority identity 和物理序号原子写入原始 journal。
未知路由、含 provider-hosted 操作和存储行为的 body、只提供 digest 的 SDK 旧适配器均无自动许可信号。
Deferral 原始快照包含该证据，原账未决不会被视作零。迟到回执不能改变分类或重新打开原物理 ID。
V2 的 retryable HTTP 状态（包括 429）不自动证明没有效果及账单；V1 保持冻结语义。
现阶段仅持久化证据及报告 effect_regeneration_proven，还没有授权下一次物理调用。
后续需把明确的 successor permit、重试延时、原账独立对账与新候选语义提交整合到同一执行状态机，不能用此布尔结果直接绕过 admission。


### M2：持久化 successor 与自动续接

在原物理退役 journal 同一次 CAS 中记录 successor ordinal 及 retry_not_before，只有原发送的全部
效果都由可信分类/明确未发送证据覆盖，且现行 retry policy 允许才产生 permit。
Metered 路径先完成原账原子 defer，释放本地占用，再经过退避进入独立预算 admission。
Unmetered 路径沿用逐 attempt durable invocation receipt，同样只有持久化 permit 才进入后继。
原始未决账款不清除、不复制；后继结果不替换原始回执；若迟到 usage 随后到账只结算原物理请求，
重放后继已提交结果不产生新请求。SDK 旧路径不改变，现阶段遵守既有 profile 的尝试次数
ceiling（无 meter 时可由可信部署插入 ModelRetryPolicy），之后做 V2 恢复窗口语义及 Host 安装能力，
不是要求用户设置子 Agent 或上下文的限额。


### M2：原账终态独立对账

Host 的可信 Supervisor 通过历史 ExecutionRecord + 已记录 child lineage 定位精确原 ticket，
读取 closed physical journal 的原始 floors 和退役 proof；不依赖当前对话 checkpoint 仍属于这次 run，
不会获取发送/重试权限，也不需要重新执行 Agent。native BudgetStore 原有 defer 和 settle_group
事务负责原始账务，独立对账与采样恢复复用一份确定性失败回执构造；Unknown 保持待结算。
原账债务查询与旧的语义 reconciliation 查询分离，任务完成/新 turn/故障重开仍可查询。
账务完成不能改写已完成 run、job、下一轮 checkpoint 或物理请求 identity。未决原账证据
必须仍受 retention 保护；已完成原账保留真实 receipt 和审计记录。此能力是底层可信 SDK/Host
接口，不是 Agent tool 或用户每轮操作。

### Context 2.1 生命周期边界（用户 2026-12-27 确认）

原始 Artifact 身份独立于会话和临时网关句柄；Runtime 控制持久引用、权限、可达性和回收。
Agent 负责语义何时读取或省略；上下文构建不拥有原件删除权。派生预览/模型适配缓存可按策略淘汰，
但来源版本、任务证据和原始内容仍须可恢复；未观察的活跃输入不能预先丢弃。跨会话/派生任务/
分支/版本发布只继承显式授权的引用，不因 hash 相同扩大访问权限。GC 采用原子引用可达性和
租约/正在使用保护，不以 TTL 或网关 file ID 到期推断原始对象可删除。普通路径不能引入额外
模型轮次；真实评估从端到端精度、摩擦、耗时、传输和内存综合比较。M2/M3 稳定收口之后单独实现。


### M2：硬退出后的原始 admission 与 lease 边界

V2 Native 的第一次 possible-send claim 同一 CAS 保存 OriginalAdmission（全部原预算 floor、
原 store identity 与原 BudgetRequest），不是新增一轮持久化或模型调用。后续物理请求只能沿用该身份。
原 worker 在保存 claim 后退出时，只有严格同 scope 新 fence epoch 可以取得 orphan admission，
将可能发送的原物理请求封存为退役并释放原 ledger concurrency；保留最坏账务 reservation。
此步骤直接针对原 admission，不借助新预算 admission，后继请求仍须独立满足所有当前硬限额。
无上述证明的旧版、不同 scope、当前活跃 owner、陌生效果不能自动续接。新 CAS 退役证明绑定
原 store identity，已完全分类的 V2 usage 仍不能仅凭未声明 hosted tools 推断无外部副作用。
SQLite 真实租约丢失/重开测试覆盖同 epoch 不重发、异 scope 不接管、严格新 epoch 退役、
纯生成允许新物理 id、未知效果仅释放占用而保持暂停。


### M2：真实 Native Executor / Host 可信效果安装

Kernel 不认厂商专用名，也不相信 HTTP status 或模型自报。经过 source digest 验证的 NativeCodec
在真实 dispatch 前检查所选 route、实际渲染的 body、声明为本地执行的 tools 以及 store/background
等外部效果语义；默认只接受已知官方 canonical API route 及受控连接。Responses 要求 store:false，
只接受普通 function tools 与允许的历史块；Messages 的 server hosted tool 或未知类型拒绝；
Chat Completions store:true / 非 function tool 拒绝。陌生字段、代理、特殊 TLS、非受控 headers
不能自行获得纯生成证明。检查已编码前的真实 Value，绑定原 wire slice 及 route；Runtime 单次
计算实际 body digest，不需要重解析大上下文，也不增加模型轮次。

默认 Host native::registry 使用该策略；自定义可信网关必须由部署管理者经
native::registry_with_generation_routes 或 nofyd --generation-route-policy-file 安装精确
base_url/model/codec/credential_reference grant。它不是 Release 参数、提示词或普通用户选项，
不能由 Main Agent 派生模块自行声明；默认未知 route 继续保守。连接身份及冻结模块版本不变，
原物理 journal 的分类记录绑定具体 credential authority、route、body 和 policy identity。
该能力仅允许原效果安全的后继候选，仍须完整 ledger admission，且不等于原账无消费。


Context 2.1 的 GC 必须补充一个端到端竞态：物理 generation 1 删除成功但 ACK 丢失，
同内容 digest 重新被写入 generation 2，且新 checkpoint/branch/export 已持有 generation 2。
generation 1 的迟到重试删除不能误删除 generation 2。先核对 C3 已有 fence 是否可用；
外部对象存储必须用不复用物理 locator 或带 incarnation / generation 的条件删除，不能仅靠
事务外 metadata recheck 或内容 hash。防止 GC 的 lease/hold 与授权访问的能力严格独立。


### M2：已确认语义结果与未确认原始账务分离

Native V2 完整物理 claim 覆盖且仍有 unknown usage 时，成功、停止、非 retryable failure
的真实语义结果封存在同一物理退役 intent（不创建第二个私有 Main Agent 账本），禁止 successor。
结果回放直接使用已封存 outcome；原账保持真实 unknown、worst-case reserve，释放本地并发；
模型返回的 token 数仅列已确认部分，明确 coverage 和 unknown_requests，不把预留金额伪造为实耗。
晚到的原始权威回执仅更新原账实际 usage，不能覆盖封存结果或生成新 retry ticket。
取消不等待账务完成，不重放外部请求。无完整物理覆盖的 V2 情况保守暂停，不假造支出。
原已提供 retryable failure 的 successor 路径不变，V1 冻结。普通已分类成功不增加写入路径。


### M2：V2 recovery episode，不是模型/任务轮次数上限

保留旧 resource.budget / governance.budget 及 ModelRetryPolicy 的冻结 identity 和显式限制。
新 Host 安装 windowed budget resource/profile，默认 recovery episode 在第一次真实重试失败才启动，
窗口 300s，500ms 有界指数退避到 30s，稳定 jitter；正常模型思考的耗时、任务步数与子 Agent
不属于这个窗口。无计量模式的 V2 同样使用窗口或已有显式旧策略，不设用户新参数。
独立 operation/generation 的 recovery episode 通过 CAS 记录实际开始时间、截止时间及 last_seen，
重启不续期。Successor permit 绑定该截止与 not-before；provider Retry-After 超出截止则不发新请求；
已发送并留下凭证的候选可重放或恢复，不能因时间过期丢弃已确认结果。
所有后继物理调用必须重新进入同 task-tree 账本；旧 profile 或可选显式 retry cap 取交集，
不能绕过任何预算/权限/效果证据，legacy V1 固定次数仍原样。旧 ticket 物理 attempt 不再使用固定 5
作为存储格式约束；V1 执行权限仍有上限，V2 由恢复窗口约束，u32 只是身份表示极限。

定向示例：连续七次纯生成失败后第八次成功，原七笔 unknown 独立保留；硬请求上限 6 精确拒绝第七次；
Retry-After 超过整个窗口只产生首个物理请求；重开窗口保持相同截止且回拨拒绝。
新 Main Agent 包的默认选择需要在单独 package/version gate 中完成，不能改写原 Release。

### M2 主线装配及独立暂停边界

main-agent@0.3.12 / guardrails@0.2.1 默认安装恢复窗口，不要求用户设置重试次数；旧 Release 及显式旧配置仍可重现。并发容量排队后、实际候选 dispatch 前再次检查绝对恢复窗口，过期未发候选按未发送结算，不扩大原始 unknown reservation。容量等待本身可以继续等待独立健康工作释放 slot；这不是新物理发送的许可。

真实 Host 的两个 attached 请求暂停/取消回归揭示了独立阻塞条件：父 Agent 因不同工具效果审批暂停时，对其中一个 child 的明确模型回执登记不能恢复整棵树、抢占另一 child 的原请求语义。审批决定可能已经经 HTTP 持久化，而负责恢复的 FIFO command 尚待执行。因此必须根据原 root 已持久化的 approval 暂停 outcome，仅登记回执并结算该管理命令，由独立审批 command 执行恢复。真实测试覆盖先入队两个回执并重复提交、再审批继续，以及 root 取消后两笔对账；两个 child 各一次物理请求，严格保留原审批与账务断言。模拟父响应明确提供正数用量，避免把无有效用量证明的零误视为已结算。

### M3：候选流观察与已提交历史分离

V2 Runtime 以 `ModelDelta::Status("nofy_model_attempt_v1")` 发布 operation、request fingerprint、generation、attempt；阶段为 started / stream_completed / stream_interrupted / selected。消息是观察而非附加真值库；started 在发出候选前 flush，stream 关闭标记在原 delta flush 后，selected 由已结算或已封存的最终可用语义结果产生（包括精确 replay），不是用户会话已提交。Agent 原先 checkpoint 之后的 ModelCompleted 仍是规范历史提交事件。相同 operation 下新 attempt 独立展示，不能合并旧文本或部分工具参数。适配器自称同名状态一律降格为保留原数据的 adapter_status。status 不计入首 token / 首有效推理延迟。
真实 Native HTTP/SSE 回归覆盖 500、实际流返回文字和半个工具参数后连接断裂、未知与受信部署路线四种组合：仅已获纯生成证明的路线产生新候选，旧预览不进入历史或触发工具，ModelCompleted 仅出现于最终合法候选；metered 和 unmetered 测试仍保留旧原始账、先丢 retry ACK 再恢复及最终选中回执回放不增物理请求。

OpenAI 官方 Background Responses 支持显式创建 background + stream 后按 response ID 和 starting_after cursor 重连（https://developers.openai.com/api/docs/guides/background）；服务端暂留数据，不能把现有默认前台/不存储请求自动改成 background。当前 DeepSeek 自定义网关及普通 Chat Completions SSE 未验证这一契约，故不伪造 same-response resume。后续可由受信任 provider adapter 明确声明并独立验证原响应连续性。
