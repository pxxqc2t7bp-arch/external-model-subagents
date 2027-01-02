# External Model Subagents（v3.2 — 受控堆内存的 Rust 多模型子代理与 Swarm 调度中心）

[English](./README.md) | 简体中文

超轻量级原生**纯 `std` Rust MCP Server 与 CLI 调度中枢**（`≤ 5 MiB` Release 二进制、`~2 MB` 空闲 RSS、`0.0%` 空闲 CPU），用于在 Antigravity 中统一编排外部 AI 编程 CLI（**OpenAI Codex**、**Claude Code**、**Trae**、**ZCode**、**DeepSeek**、**Kimi** 及自定义 CLI）与零密钥暴露的 **HTTP SSE 模型通道**（**Pi**、**OpenRouter**、自定义网关）。

## v3.2 核心能力

- **结构化多模型 Swarm 协作模式（`swarm`）**：
  - **`panel`（评审团）**：多模型并行审查/分析，基于置信度加权的 `SWARM_VOTE` 共识裁决，容忍单节点局部失败。
  - **`pipeline`（流水线）**：多阶段串行工作流（`analyze -> refine -> verify`），支持单遍有界模板变量展开（`{task}`、`{prev_output}`、`{context.<stage>}`）与输出校验器（`non_empty`、`json_valid`、`contains`、`min_chars`）。
  - **`debate`（对抗辩论）**：多轮 `proposer`（正方）与 `challenger`（反方）交叉质询，最后由独立 `judge`（裁判）模型给出裁决。
  - **`dag`（有向无环图）**：1–8 节点依赖图并发调度，多写节点自动隔离 Worktree，父边输出 `1 KiB` 有界蒸馏摘要并按分支精准剪枝失败后代。
  - **`orchestrator`（三级双模型编排）**：回合内闭环状态机——第 1 级只读 `planner` 探路（纯问答/审查通过 `ORCHESTRATOR_DIRECT_ANSWER:` 零成本短路，编码任务生成结构化计划并单调收窄 `allowed_paths`）↔ 第 2 级隔离 Worktree `executor` 编码与 0-Token `verify_profile` 门禁验收 ↔ 可选第 3 级 Unix 只读即弃 `leaf` 原子子任务委派（支持 `leaf.mcps` 仅在末级挂载窄 MCP）；遇摩擦或验收失败时仅携带五要素有界证据卡 `DistilledReceipt` 自动回退重规划（`max_replans` `0..=3`，支持 `carry_patch`）。
- **丰富的 CLI + 零凭据泄露 HTTP 生态**：
  - 内置 `codex`、`claude`、`trae`、`zcode`、`deepseek`（CLI + R1 推理 HTTP 回退）、`kimi`（CLI + Moonshot HTTP 回退）及 `pi`（HTTP SSE）适配器。
  - 支持声明式扩展 `harnesses.json`（自定义 CLI）与 `http-harnesses.json`（`openai_sse` / `anthropic_sse`，通过 `curl -K -` 标准输入传递鉴权头——进程 `argv` 与子进程环境变量中零 API Key 暴露）。
- **三条 100% 正交解耦的控制轴**：
  1. **Headless Guard（无头防护）**：自动剥离 GUI 弹窗、TTY 钩子、远端 OAuth 插件阻塞以及自递归 MCP 死循环。
  2. **`project_rules`（`smart` | `on` | `off`）**：独立控制 `AGENTS.md` / `CLAUDE.md` 项目规则，绝不误伤 MCP 与本地 Skills。
  3. **`capabilities`（`code` | `full`）与 `mcps: [...]`**：默认零外部 MCP 秒级启动，支持按名称精准切片挂载 MCP 或开启全量插件能力。
- **可观测性、指标与时间旅行调试**：
  - 监控的分栏详情和总览分别显示任务输入、输出和合计 Token。优先采用任务实际用量，续跑时扣除已知的历史基线。缺失的项按本地可见文本估算并标注 `≈`，缺少任一项时合计显示 `—`。上下文占用单独显示，只有实测用量和窗口上限齐全时才展示百分比。
  - 缺少模型请求数据时，监控以“本地轮次”标注从本轮开始到首段公开输出的延迟以及后续文本的估算速率，可能包含工具等待。缺少流式时间点时不推算速率。同一条引导在原位置更新送达状态。
  - `dispatch` / `run` 的内联响应头和 `debug <call_id>` 展示 token 数、TTFT、TPOT、TPS 及调用耗时。
  - `ext-models-mcp status --metrics`（或 MCP `status` 传入 `include_metrics: true`）实时输出无锁 `AtomicU64` 派单/Swarm 计数、5 档延迟直方图以及 `#[global_allocator]` 堆内存水位，并通过 `usage_history` 汇总历史用量与耗时。
  - `ext-models-mcp stats [-H H] [-m M] [--since 24h|7d|all] [-n N] [--json]` 按执行器和模型汇总调用记录。
  - `ext-models-mcp debug <call_id>` 与 `ext-models-mcp replay <call_id>` 支持查看调用产物并安全重放（自动拦截含已脱敏密钥的调用）。

## 项目架构

`ext-models-mcp` 采用纯 `std` Rust（仅依赖 `serde_json` 与 Unix `libc`，零异步运行时与重型网络库膨胀）构建为严格的**四层单向依赖架构**：

```mermaid
flowchart TD
    Host["主代理 (Master Orchestrator) / CLI 用户"] -->|"stdio JSON-RPC (dispatch, status) / CLI 参数"| Entry["1. 入口与协议层 (main.rs, mcp_server.rs, protocol.rs)"]
    Entry -->|"边界一次性校验请求 + cancel / deadline"| Orch["2. 编排、Swarm 与路由层 (harness/mod.rs, harness/catalog.rs, swarm/*, delegation.rs)"]
    Orch -->|"Panel / Pipeline / Debate / DAG / Orchestrator"| Orch
    Orch -->|"四阶段正交流水线"| Adapters["3. 适配器层 (codex, claude, trae, zcode, deepseek, kimi, pi, custom, http_client)"]
    Adapters -->|"CommandSpec (argv, stdin, env_remove, temp_files)"| Infra["4. 沙箱、流控与内存底座 (sandbox.rs, stream.rs, alloc_cap.rs, error.rs, metrics.rs, observability.rs)"]
```

### 分层职责明细

| 层级 | 核心模块 | 关键职责 |
| :--- | :--- | :--- |
| **1. 入口与协议层** | `src/main.rs`, `src/mcp_server.rs`, `src/protocol.rs`, `src/debug_cli.rs` | 解析 CLI 参数与有界 JSON-RPC 2.0 请求帧（`<= 512 KiB`），严格只暴露 `dispatch` 与 `status` 两个 MCP 工具；通过 `Condvar` 管理可即时唤醒回收的 `5s` 进度心跳线程，并在收到 `notifications/cancelled` 或 `stdin` EOF 时终止全部在途子进程组。 |
| **2. 编排、Swarm 与路由层** | `src/harness/mod.rs`, `src/harness/catalog.rs`, `src/swarm/*`, `src/delegation.rs` | 在入口处一次性完成入参校验（`SwarmSpec`、`DispatchEnv`）；执行严格保版本的 `(harness, provider, model)` 路由（拒绝静默降级模型版本）；编排进程内 `panel`、`pipeline`、`debate`、`dag` 与 `orchestrator`（规划/执行双模型状态机、跨层结构化蒸馏与 Unix 受控只读叶子委派）。 |
| **3. 正交适配器层** | `src/harness/{codex,claude,trae,zcode,deepseek,kimi,pi,custom,http_client}.rs` | 所有 CLI 与 HTTP SSE 通道统一实现四阶段 `CommandSpec` 流水线：`build_base` → `apply_headless_guard`（剔除钩子、弹窗与自递归 MCP）→ `apply_project_rules`（`smart` \| `on` \| `off`）→ `apply_capabilities`（`code` \| `mcps` \| `full`），并按行有界解析流式输出。 |
| **4. 沙箱、流控与内存底座** | `src/sandbox.rs`, `src/stream.rs`, `src/alloc_cap.rs`, `src/error.rs`, `src/metrics.rs`, `src/usage.rs`, `src/observability.rs` | 强制执行 `#[global_allocator]` 硬堆内存上限（`EXT_MODELS_MAX_HEAP_MB`，常驻按 `4 MiB` 门禁测试）、`JobPermit` 并发信号量、`-SIGTERM -> -SIGKILL` 进程组看门狗（`ChildGuard`）、不触碰原仓库 `.git/index` 的脏工作区感知 `WorktreeSession` 与 `O(1)` 流式 `.patch` 导出、`0o600` + `O_NOFOLLOW` 安全文件写入、扁平 `RichError`（6 种错误类型）及无锁指标统计。 |

### 三大核心工程不变量
- **边界解析一次，内部信任类型**：所有非授信 JSON 参数、CLI 选项和配置文件均在入口边界一次性完成校验与裁剪；内部模块（`swarm/*`、各适配器辅助函数）直接操作强类型 Rust 结构，杜绝层层重复判空与过度防御性代码。
- **零凭据泄露**：目录扫描器仅读取 provider/模型名称元数据；HTTP 适配器通过 `curl -K -` 标准输入传入鉴权头并从子进程环境剔除密钥变量；Claude MCP 配置采用 `0o600` 临时私有文件代替命令行内联参数；标准输出与 `debug`/`replay` 元数据自动脱敏环境密钥。
- **严格受控的资源开销**：`256 KiB` 工作线程栈、`64 KiB` 有界行读取器、保留前序诊断上下文的 `TailBuffer` 环形尾缓冲，以及 `≤ 5 MiB` 的 LTO Strip Release 二进制体积。

## 快速安装

在 [GitHub Releases](https://github.com/pxxqc2t7bp-arch/external-model-subagents/releases/latest) 下载对应平台的压缩包和 `SHA256SUMS`。将下表中的 `<压缩包>` 换成下载的文件名，运行校验命令，与 `SHA256SUMS` 中对应的值比对。确认一致后解压，在解压后的目录运行安装命令。

| 平台 | 文件名后缀 | 校验命令 | 安装命令 |
| --- | --- | --- | --- |
| macOS，Apple 芯片 | `macos-arm64.tar.gz` | `shasum -a 256 <压缩包>` | `./install.sh` |
| Linux，x86-64，glibc | `linux-x64.tar.gz` | `sha256sum <压缩包>` | `./install.sh` |
| Windows，x64 | `windows-x64.zip` | `Get-FileHash <压缩包> -Algorithm SHA256` | 在 PowerShell 中运行 `.\install.ps1` |

插件安装到 `~/.gemini/config/plugins/external-model-subagents`，重启 Antigravity 即可加载。预编译包无需 Rust。外部模型的 CLI 和账号需单独配置。Windows 侧边栏对其他进程的任务仅支持只读监控。macOS 可执行文件使用临时签名，未经 Apple 公证。

### 从源码构建并安装

```bash
./scripts/install.sh
```

安装脚本通过 rustup 按需安装 `nightly-2026-11-25` 和 `rust-src`，仅用于构建精简发布包。打包时，二进制文件超过 1 MiB 会触发警告，超过 5 MiB 则打包失败。Linux 和 Windows 的 x64 精简版在发生 Rust panic 时会退出整个 MCP 进程。

## 原生 Subagents 对话面板

调用 `dispatch` 即可启动任务。协商了 MCP Apps 能力的客户端直接在 `dispatch` 上显示实时面板；面板通过专用工具连接任务、读取事件、引导、取消和继续执行。模型仍只看到 `dispatch` 和 `status`。命令行任务用 `ext-models-mcp run` 启动，stderr 输出会话 ID 和实时进度。`status({view:"turn", turn_id:"t…"})` 返回结构化只读快照。

用 `ext-models-mcp ui [--port N]` 启动仅监听本机的 Sidecar（宿主也可通过 `ANTIGRAVITY_SIDECAR_WEB_PORT` 指定端口），用 `ext-models-mcp watch <call_id>` 在终端跟踪单个 worker。非 Unix 平台的 Sidecar 仅读取磁盘事件日志，不提供控制操作。子进程不继承 `ANTIGRAVITY_*` 和 `AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP`；默认禁止递归派发，可用 `EXT_MODELS_MAX_DEPTH` 显式放开有限层数。

并行目标用 `--targets <json|file>`，评审团、流水线、辩论、DAG 或三级编排（`orchestrator`）用 `--swarm <json|file>`。通过 **+ → Subagents** 可重开最新会话，`status({view:"turns", cwd:"/项目路径"})` 可查看该工作区最近八次会话。`t…` 标识整次会话，`c…` 用于单个 worker 的产物和交接。

DAG 示例：`{"type":"dag","nodes":[{"id":"design","harness":"codex"},{"id":"review","depends_on":["design"],"agent":{"harness":"claude"},"prompt":"评审 {task}"}]}`。支持 1–8 个节点，ID 须匹配 `[a-z0-9_-]{1,32}`。仅就绪节点参与调度，并发受 `EXT_MODELS_MAX_JOBS` 限制。执行、`output_validation` 或交付门禁失败只剪枝后代，独立分支继续。节点可覆盖 `mode`、`worktree`、`allowed_paths`、`scope_mode`、`verify_profile`；多节点图中的 write/full 节点使用隔离工作树。每个直接父节点仅提供最多 1 KiB 的蒸馏正文、截断的 diff stat、交付状态和供查询产物的 call ID。`{context.ID}`、`{prev_output}` 引用摘要，不展开完整产物；**上游补丁尚未自动合入当前工作区**。

Orchestrator 示例：`{"type":"orchestrator","planner":{"harness":"claude","role":"architect"},"executor":{"harness":"codex","role":"implementer"},"leaf":{"route":["claude","codex"],"mcps":["chrome-devtools"]},"max_replans":2,"carry_patch":false}`。Phase 1 由只读 `planner` 探路（纯问答以 `ORCHESTRATOR_DIRECT_ANSWER:` 直接返回且不启动 `executor`；编码任务输出 `ORCHESTRATOR_PLAN:` JSON，并对 `allowed_paths` 执行相对父策略的单调收窄校验）；Phase 2 由 `executor` 在隔离 Worktree（`mode="write", worktree=true`）中执行并运行 `verify_profile` 门禁；若发生摩擦或门禁拦截，Phase 3 仅将有界五要素证据卡 `DistilledReceipt`（产物指针、改动统计、0-Token 验收摘要、`ORCHESTRATOR_STATUS` 与蒸馏结论）喂回 `planner` 重规划（最多 `max_replans` 次，范围 `0..=3`；`carry_patch: true` 时自动向下一轮移交上轮补丁）。

在 Unix 下，单目标任务（支持 `mode="plan" | "write"`，含 `worktree: true`、`allowed_paths`、`verify_profile`）及 `orchestrator` 的 `executor` 可通过 `delegate_to`（支持 `codex`、`claude`、`freehand`）经受控 Unix Socket 派生子代理：所有派生子节点强制锁定为只读 `mode="plan"`（Codex 与 Claude 自动启用 `keep_session=false` 临时会话），并可通过 `leaf_mcps` 仅在末级叶子按需挂载浏览器或文档检索等窄 MCP（禁止递归挂载 `ext-models-mcp` / `hub`），子输出经 `LEAF_SUMMARY:` 与首尾有界蒸馏后再返回父级，防止冗长 DOM/Fetch 垃圾流污染父级上下文。

### 主代理引导与失败续接

单个任务或并行任务可在 `dispatch` 中设置 `background: true`，并保持 MCP 连接。收到回执代表任务已登记。先检查 `rejected`，再保存每个目标的 `runs[].call_id`。后续每次调用 `dispatch` 只传 `manage_run`。Swarm 仍用同步调用。

```json
{"manage_run":{"action":"steer","call_id":"c1234_1","text":"先检查已有日志，再判断还需运行哪些测试。"}}
```

用 `list` 查看活跃任务，用 `inspect` 看进度。引导指令返回 `queued` 后，把回执的 `seq` 作为 `after`，配合最长 15000 毫秒的 `wait_ms` 查询是否已送达（`live` 或 `next_turn`）。`cancel` 取消单个目标，`result` 读取最终报告。命令行直接传内层对象，例如 `ext-models-mcp manage '{"action":"inspect","call_id":"c1234_1"}'`。

默认保留会话。Codex 和 Claude 可用 `--ephemeral` 或 `keep_session: false` 开启临时会话。默认不限总时长，空闲超时为 600000 毫秒。用 `timeout_ms` 和 `idle_timeout_ms` 分别设置，设为 0 可关闭对应限制。

空闲超时后，符合条件的只读 Codex 任务（`plan`、`code`）可在原会话自动续接，最多两次。设 `max_auto_resumes: 0` 可关闭。评审、工作树、Swarm 和带预算的任务不自动续接。最终报告显示 `can_resume: true` 时，可调用一次 `resume` 或点击面板的 **继续执行**，随后跟踪新返回的任务 ID。其他失败请先检查已有结果和操作影响，再决定是否重试。

## 工作树交付

在 `run -w` 中用 `--allowed-paths '["src"]'` 检查导出的改动。路径匹配其自身及后代；默认 `enforce` 拒绝越界改动，`--scope-mode warn` 仅告警。这是交付检查，不限制进程的文件访问。`--handoff ID` 附带私有补丁路径与统计；显式增加 `--handoff-include-patch` 才会在提示词预算内附带 diff。

`--verify-profile check` 从本机 `~/.gemini/config/plugins/external-model-subagents/verify-profiles.json` 选择配置（可用 `EXT_MODELS_VERIFY_PROFILES_FILE` 覆盖）。示例：`{"profiles":{"check":{"allowed_repo_roots":["/absolute/trusted/repo"],"argv":["cargo","test","--locked"]}}}`。仅授权可信仓库与命令：即使固定测试命令也可能执行仓库代码。执行状态与交付状态分开报告；被拒绝的补丁仍可供检查。

`ext-models-mcp preview <call_id> [--target <ref> | --against-working-tree] [--json]` 默认对 `HEAD`（或指定提交）检查私有补丁，**不会应用补丁**。即使按提交检查，`working_tree_dirty` 也如实报告本地改动。显式传 `--against-working-tree` 才会检查已跟踪文件的临时快照：包含已暂存的新增文件和未暂存的修改，不包含未跟踪文件。`target_oid` 指明实际检查的提交或快照树；仓库索引、HEAD、refs 和工作区文件不变。

退出码：`0` 可应用（含空补丁），`1` 有冲突，`2` 无法判定或参数错误。JSON 包含补丁的实际 SHA-256、交付状态、有界冲突路径和诊断；无法获知的字段为 `null`。可应用不代表交付已获批准。预检只接受本地调用 ID，不接受补丁路径。

## 快速示例

```bash
# 1. 查看已安装的 CLI 通道、模型列表、实时堆水位与累计运行指标
ext-models-mcp status --metrics

# 2. 运行 3 模型 Panel Swarm 并执行加权共识投票
ext-models-mcp run --swarm '{"type":"panel","consensus_threshold":0.66,"agents":[{"harness":"codex","role":"security"},{"harness":"claude","role":"architecture"},{"harness":"deepseek","role":"reasoning"}]}' "Audit src/sandbox.rs for race conditions"

# 3. 诊断或重放历史派单
ext-models-mcp debug c12345_1
ext-models-mcp replay c12345_1
```

`examples/swarm/review.json`（并行评审）和 `examples/swarm/fan-in.json`（两路分析汇入一个综合节点）都是完整的 `dispatch` 参数。配方可离线解析；执行时需要对应的 harness。`budget.max_starts` 硬性限制可预留的 worker 数；一旦已完成调用的 token 达到 `budget.soft_total_tokens`，只阻止后续启动。报告列出总用量与估算占比，不中断在途调用，也不承诺 token 或费用硬上限。

## 安全边界与扩展配置说明

当显式开启 `capabilities="full"` 时，子代理可调用用户已配置的外部 MCP 服务与插件（携带各自的凭据与外部副作用权限，可能读写 Git worktree 之外的资源），因此仅应在受信任的配置与任务下启用；默认 `capabilities="code"` 不挂载任何外部 MCP。`codex`、`claude` 和 Trae Next 会自动屏蔽本中枢自身的递归 MCP 与桌面控制类 MCP。Trae Next 通过 `project_doc_max_bytes=0` 实现 `project_rules="off"`，旧版 Trae（`coco`）则通过提示词传达该设置。

| 配置文件 | 支持字段契约 |
| :--- | :--- |
| `harnesses.json` | 每个 CLI 条目必填 `id` 与 `binary`；可选 `strengths`、`args`、`resume_args`（提供会话 ID 时替代 `args`）、`plan_flags`、`write_flags`、`full_flags`、`prompt_via_stdin`、`json_result_field`。模板单遍展开 `{cwd}`、`{model}`、`{effort}`、`{session_id}`、`{prompt}`。`{?effort:--effort}` 展开为两个参数；`{?model:--model={model}}` 展开为一个参数。值为空或缺失时整项省略，参见 `harnesses.example.json`。 |
| `http-harnesses.json` | 每个条目必填 `id`、`endpoint`、`api_key_env` 与 `default_model`；可选字段为 `strengths`、`models`、`extra_headers` 与 `response_format`（别名 `format`，支持 `openai_sse` 或 `anthropic_sse`）。 对于 `openai_sse` 端点，可设置 `"include_usage": true` 请求流式用量数据。 |
| `models.json` | 顶层按 harness 名称映射为 `{provider名称: [模型ID数组]}`。 |

上述两类 harness 配置文件均支持顶层数组或包含 `harnesses` 数组的对象，并兼容 `$schema` 字段；可通过 `EXT_MODELS_HARNESSES_FILE`、`EXT_MODELS_HTTP_HARNESSES_FILE` 或 `EXT_MODELS_CATALOG_FILE` 指定自定义路径。

## 环境变量

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `EXT_MODELS_MAX_HEAP_MB` | `16` | Rust 进程硬堆内存上限（MiB，范围 `4..=256`） |
| `EXT_MODELS_COOLDOWN_SECS` | `300` | 确认 429 或结构化配额错误后，自动路由跳过该 harness/provider；设为 `0` 可关闭。`status` 显示剩余秒数；显式路由不受影响。 |
| `EXT_MODELS_MAX_JOBS` | `16` | 每个服务进程的执行名额（1–128），随负载、内存压力和模型限流调整 |
| `EXT_MODELS_MAX_PROCESSES` | 执行名额 + 8 | 含等待下级的受管进程上限（1–160），详见[调度说明](monitor/README.md) |
| `EXT_MODELS_TREE_NODES` | `256` | 含根任务的跨进程调用总量，每个父节点默认可派发 4 批，每批 8 个 |
| `EXT_MODELS_ARTIFACT_TTL_DAYS` | `7` | 自动清理 `/tmp/ext-models` 过期产物的天数（`0` = 禁用） |
| `EXT_MODELS_DEFAULT_RULES` | `smart` | 默认 `project_rules` 策略（`smart` \| `on` \| `off`） |
| `EXT_MODELS_DEFAULT_CAPS` | `code` | 默认 `capabilities` 能力档位（`code` \| `full`） |
| `EXT_MODELS_USAGE_FILE` | `~/.gemini/config/plugins/external-model-subagents/usage.jsonl` | 用量记录文件，达到 `1 MiB` 时自动压缩。设为 `off` 可禁用。 |
| `EXT_MODELS_LOG_FILE` | *(未设置)* | 可选的结构化事件日志文件路径（Unix 下强制 `0o600`） |
| `EXT_MODELS_LOG_LEVEL` | `info` | 日志级别（`error` \| `warn` \| `info` \| `debug`） |
| `EXT_MODELS_LOG_FORMAT` | `human` | 日志编码格式（`human` \| `json`） |

## 相关文档
- [架构设计指南](./ARCHITECTURE.md)
- [工程与反膨胀契约](./AGENTS.md)
- [贡献指南](./CONTRIBUTING.md)
- [变更日志](./CHANGELOG.md)

## 开源协议

MIT

Subagent Monitor 将近期记录中能关联到原会话的续接执行合为一张卡片。展开模型历史可查看各次执行。卡片累计各次执行时间和任务 Token，扣除两次执行之间的空档。缺少会话标识的旧版取消记录仍单独显示。
