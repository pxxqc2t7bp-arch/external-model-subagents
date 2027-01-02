# 子代理实时监控接入

本目录是可独立使用的 Rust 库。宿主掌握任务权限、执行、取消和结果收取，库只接受宿主提供的事件。运行 `cargo run --locked --offline --manifest-path monitor/Cargo.toml --example replay > replay.html` 可查看六次调用的合成回放。时间、任务和工具数按回归样例展示，步骤、会话 ID 和正文均为模拟内容。

## 新执行器怎么接

1. 在可信派发回执到达时创建 `Scope { owner, dispatch_ref, group_id }` 和 `Batch::new`。作用域只用于核对归属，不能替代身份认证。每个已接受的目标调用一次 `register`，如实填写 `Source`、`persistent`、`label`。重复加载同一回执可复用原批次。独立重发即使参数完全相同也要使用新批次。不要用提示词或会话 ID 关联。
2. 一个插件子调用有独立回执时，用 `Registration.parent` 指向同一批中已登记的父节点，以 `resumed_from` 记录已证实的续跑。其他 MCP 进程必须由上游提供经过授权的父子回执才可关联。运行时没有这层证据时，面板不会跨进程猜测。独立运行的客户端任务不纳入本机自动面板。
3. 每次向 `ingest(&scope, call_id, &event)` 传入一个事件。每条流的 `seq` 从 1 开始递增，`t` 为毫秒，重试用 `attempt` 从 1 开始区分。根节点缺省为 `root`。原生节点上报 `type=node`、`node_id`、`parent_node_id`、`public_label`。后续消息、工具、结束事件携带同一节点 ID。未能确认父链的节点暂不展示。缺页、容量不足或无法确认归属时，显示记录不完整。根任务结束时，缺乏终态证据的子节点显示为未确认。
4. 工具调用上报 `tool_call`、`id`、`public_title`，结果上报 `tool_result`、相同 `id`、`ok` 和 `public_text`。只向公开字段写入脱敏后的内容。正文用 `message`，确认有输出用 `report_received`，执行状态用 `status`、`state`、`duration_ms`。是否满足任务要求由主控核验。持久化会话用 `session`，临时任务不生成恢复链接。
5. 用 `snapshot` 取得按父子顺序排列的行，按 `cursors` 分流续读。示例见 `examples/replay.rs` 和 `tests/batch.rs`。Broker 权限改变后丢弃原投影。仅从上游授权映射调用 `bind_native`。原生线程结束不代表 Broker 任务结束。

## MCP 宿主

只有主控已有后台跟踪和结果收取能力时，在 initialize 的 capabilities.experimental 中声明以下字段。

```json
{"subagentMonitor":{"tracksToCompletion":true,"collectsResults":true}}
```

本地任务的显式 `background` 优先。任一能力缺失时默认同步。选择后台的主控负责保存每个回执，维持 MCP 连接，按原通道跟踪并使用 `manage_run result` 取回各目标结果。监控本身不重复派发、代答问题或消费结果。本版本基于 3.2.2，不包括另一工作区尚未合入的 A2A 服务。

- 每次派发使用真实回执中的 `turn_id` 或 `call_id` 绑定卡片。对参数完全相同的并行派发，旧参数匹配会拒绝歧义。通过 `run_events` 的 `call_id` 与 `after` 读取进度。主控代为派发下级时，将父调用的真实 ID 放入 tools/call 的 `params._meta.parentCallId`。只有同一 MCP 连接中已经登记且仍保留的父调用才可关联。该字段仅用于展示，不改变执行路由或权限。主控负责判断是否需要派发，插件不会自动执行模型回复中的指令。
- 卡片绘制首批进度后，随下一次可见的 run_events 请求上报 presented=true。确认只影响是否打开备用面板。已协商卡片的宿主等 1.8 秒，未确认且任务仍在运行时触发一次备用入口。无卡片能力时直接降级。面板每 900 毫秒读取一次当前批次的有界快照，同一个 MCP 进程在 5 秒内复用最近活跃的窗口。关闭面板不影响任务。
- `EXT_MODELS_MONITOR=auto` 为默认值。macOS 或有显示器的 Linux 桌面使用系统打开本地只读面板。SSH 和 CI 默认输出跟踪提示。`link` 只在标准错误输出本机地址，供调试与自动化测试使用，勿转发该地址。`off` 关闭自动面板和内存批次登记，保留原有派发与日志。已安装的旧二进制不会因源码修改而更新。
- 本机只读服务按连接生成随机路径，最多保留 8 个批次，达到上限先淘汰已结束的批次。满载时提示使用原有跟踪入口。每批新增展示内容的计费上限为 192 KiB，单节点正文最多 8 KiB，工具最多 256 个。页面不会调用全局列表、文件下载、控制接口或 Broker。
- Claude 使用 Agent / Task、parent_tool_use_id 与工具结果，Codex 使用明确的协作线程事件。Freehand 支持会话定位、正文和工具流。缺少原生下级事件时只能确认上游已暴露的层级。会话入口、恢复命令和实时跟随需分别验收。不能通过修改客户端会话文件让任务出现在原生列表。

## 离线验证

在仓库根目录用 `cargo build --offline --locked` 构建。运行 `cargo test --offline --locked --no-fail-fast` 和 `cargo test --offline --locked --manifest-path monitor/Cargo.toml`。设置 Chrome 的 `CHROME_BIN` 和可解析 playwright-core 的 `NODE_PATH`，运行 `node monitor/tests/live.cjs` 及 `tests/` 中的三个浏览器脚本。端到端用例使用本机替身和 link 模式，不会调用真实模型或启动系统默认浏览器。

真实客户端验收需分别记录宿主版本、执行器版本、项目和持久化模式，记录派发、首屏、第二次更新、终态和报告收取时间。还要确认不可见卡片降级、断线重连、同参任务隔离及临时任务无恢复入口。

## 让执行器自行调用下级

在 Unix 本地 stdio 插件的单目标新任务（或 `swarm.type="orchestrator"` 的 `executor` 阶段）中选择一种方式。父级任务现已支持 `codex`、`claude`、`freehand` 三种执行器，并支持 `mode="plan" | "write"`（可同时搭配 `worktree: true`、`allowed_paths`、`verify_profile` 交付门禁）及 `capabilities="code"`。显式指定 `mode="plan"`、`capabilities="code"` 且未传路由时，插件优先读取宿主 `capabilities.experimental.subagentMonitor.crossProcessDelegation`；未声明时参考跟踪与收取能力或已识别的客户端名，自动路由仅在本机已安装的 Claude 与 Freehand 之间交替。显式 `delegate_to` 支持 `codex`、`claude` 和 `freehand`。未知宿主且没有能力声明时不自动开启，可用 `EXT_MODELS_DELEGATION=off` 关闭自动路由；显式 `delegate_to` 路由和 `native_reader` 优先。

所有经受控 Unix Socket 派生的子代理均由插件强制锁定为只读 `mode="plan"`（其中 `codex` 与 `claude` 子节点自动强制 `keep_session=false` 即弃会话，不污染本地历史会话列表）。若配置了 `leaf_mcps`（如浏览器调试、网页抓取或文档检索 MCP，禁止递归传入 `ext-models-mcp` 或 `hub`），外部窄 MCP **仅挂载在末级叶子节点**，中间层与编码父节点保持零外部 MCP；叶子输出优先提取 `LEAF_SUMMARY:` 并经首尾有界蒸馏（附带 `[leaf_id=... | artifact=...]` 指针）后再回传父级，避免冗长 DOM / Fetch 流撑爆父级上下文。只要 Claude 流中出现明确的 Agent 或 Task 事件，插件就会跟踪；异步启动回执只表示已启动，实际结束以关联的 task_notification 为准。

- Claude 原生只读示例 `{"harness":"claude","mode":"plan","capabilities":"code","native_reader":true,"prompt":"请让 reader 读取 README.md 第一段并总结。"}`。Claude 可用 Agent 和 Read，专用 reader 只配置 Read。
- 跨进程与写模式父级委派示例 `{"harness":"codex","mode":"write","worktree":true,"allowed_paths":["src"],"delegate_to":["claude","codex"],"leaf_mcps":["chrome-devtools"],"timeout_ms":180000,"prompt":"先派只读子代理核对接口与页面状态，再在当前隔离工作树内完成最小修复。"}`。调用方只发一次 dispatch；`delegate_to` 列表指定每跳允许的执行器顺序，实际是否委派取决于模型。Claude 通过专用 MCP 工具 `mcp__subagents__delegate` 请求下级，Codex 与 Freehand 通过 Bash 调用 `"$EXT_MODELS_CHILD_BIN" delegate --batch` 启动下级。末级未挂载 `leaf_mcps` 的 Claude 限定 Read；Freehand 子节点沿用其 `plan` 模式和原有沙箱。

## 动态调度

Claude 的 `delegate` MCP 工具接受单个任务字符串或字符串数组；Codex 与 Freehand 可用 `"$EXT_MODELS_CHILD_BIN" delegate --batch "任务一" "任务二"` 并行派发只读子批次。同一父节点可根据上批蒸馏结果再次调用。批内结果按提交顺序返回，任一子任务失败会标记该批失败。所有分支共享整树预算，申请一批时一次扣除全部名额，失败不退回。

| 环境变量 | 默认 | 作用 |
|---|---|---|
| `EXT_MODELS_MAX_JOBS` | 16 | 单个服务进程的执行名额上限，最大 128 |
| `EXT_MODELS_MIN_JOBS` | 3 | 资源降载下限，受最大执行名额约束 |
| `EXT_MODELS_MAX_PROCESSES` | 执行名额 + 8 | 包含等待父节点的受管进程上限，最大 160 |
| `EXT_MODELS_MAX_QUEUED_DISPATCHES` | 外部准入 16，内部准入 256 | 统计在途及排队请求，显式设置时两种准入使用相同总量阈值，最大 512 |
| `EXT_MODELS_MAX_DEPTH` | 委派路由 8 跳 | 路由最多 32 跳，扣除已继承深度。单独启动嵌套 CLI 的原有默认限制不变 |
| `EXT_MODELS_FANOUT` | 8 | 每批最多 64 个任务，单条 8192 字节，整批编码不超过 64 KiB |
| `EXT_MODELS_MAX_BATCHES` | 4 | 单个父节点最多 64 批 |
| `EXT_MODELS_TREE_NODES` | 256 | 含根节点，最大 4096，不含执行器内部原生 Agent |
| `EXT_MODELS_TREE_TOKENS` | 未设置 | 按已完成子调用的报告或估算值限制后续批次 |
| `EXT_MODELS_TREE_USD` | 未设置 | 按已完成子调用的已报美元费用限制后续批次，启用后如缺失费用则拒绝下一批 |

受管进程在启动前按先进先出顺序等候。等待下级时让出执行名额，返回结果前重新获取。没有空余进程可供下级运行时拒绝该批，避免所有名额都被等待者占用。超过准入阈值返回忙碌。父任务取消或超过截止时间会向下传播。未指定截止时间时，委派通道保留 180 秒。预算无法预知未结束调用的费用，不提供硬性账单上限。上述配置上限不代表机器已通过相应规模的压测。各 stdio 服务独立计数。

调度时最多每两秒采样一次系统负载和内存压力。压力高时目标减半，默认最低 3。确认限流后目标可降至 1。冷却 10 秒后每次健康采样增加 1。设置 `EXT_MODELS_ADAPTIVE=off` 可关闭资源采样，限流保护仍生效。调低目标不终止在途工作。

父进程在私有目录创建临时 Unix 套接字，子进程只提交任务文本。插件保留父 ID、目录和路由，重新执行派发准入，父任务取消或结束时关闭通道。通道是持有即可调用的本地能力，只向可信执行器开放。独立启动的客户端和未接入通道的进程不会自动关联。

宿主卡片通过 run_events 的 descendants 获取下级深度、执行器、状态、最近动作和工具次数，最多展示 4096 个节点，区分排队、执行和等待下级。独立面板可查看工具结果和正文。原生客户端是否显示会话取决于客户端自身。
