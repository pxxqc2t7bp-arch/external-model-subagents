# Changelog

## [3.2.2] - 2026-12-25

### 更新内容

- 修复 Codex 中子代理卡片因显示模式不兼容而初始化超时。
- 根据宿主支持情况提供全屏显示。

### Highlights

- Fix subagent card initialization timeouts in Codex caused by an unsupported display mode.
- Offer fullscreen when supported by the host.

## [3.2.1] - 2026-12-24

### 更新内容

- 新增 FreeHand 原生调度、会话恢复和用量统计。
- 改进子代理工具调用策略，并在监控中区分请求和实际返回的模型及推理强度。

### Highlights

- Add native FreeHand dispatch, session resume and usage reporting.
- Improve subagent tool policy and display requested and reported model and effort in the monitor.

## [3.2.0] - 2026-12-21

### 更新内容

- Subagent Monitor 将原会话的多次执行合并到一张卡片。切换模型后可查看历次执行、累计执行时间和 Token 用量。取消和引导只作用于当前执行。
- 区分上下文占用、任务 Token 和本地估算值，合并同一条引导指令的投递回执。

### Highlights

- Follow a resumed session on one monitor card across model changes. Inspect past runs, cumulative execution time and token usage. Cancellation and guidance target the active run.
- Separate task tokens from context occupancy, label local estimates and consolidate guidance receipts.

## [3.1.0] - 2026-12-14

### 更新内容

- Antigravity 主代理可跟踪后台子代理，补充指令、取消单个任务并读取结果。侧边栏展示实时进度和补丁。
- 符合条件的只读 Codex 任务空闲超时后可在原会话续接，最多两次。保留原模型、推理强度和速度设置。会话默认持久化，可用 `--ephemeral` 创建临时会话。
- 新增工作树交付检查、补丁预览、DAG 任务编排、调用预算和配额冷却。
- 提供三平台预编译插件和 SHA-256 校验值。macOS 版适用于 Apple 芯片，使用临时签名，未经 Apple 公证。Windows 的跨进程侧边栏监控为只读。
- 为满足 1 MiB 体积限制，Linux 和 Windows 的 x64 精简版在发生 Rust panic 时会退出整个 MCP 进程。

### Highlights

- Inspect, steer, cancel and read background workers from Antigravity. Monitor progress and patches in the sidecar.
- Continue eligible idle Codex sessions up to twice with the original settings. Sessions persist by default. Use `--ephemeral` for a temporary session.
- Preview worktree patches, verify delivery, orchestrate DAGs, set dispatch budgets and respect provider cooldowns.
- Install prebuilt plugins with SHA-256 checksums. The Apple Silicon binary is ad hoc signed and unnotarized. Windows sidecar monitoring of other processes is read-only.
- To fit the 1 MiB limit, the compact Linux and Windows x64 builds exit the entire MCP process on a Rust panic.

## [3.0.0] - 2026-11-28

### Added
- **In-Process Swarm Modes (`dispatch.swarm` / `--swarm`)**:
  - `panel`: `256 KiB`-stack scoped parallel execution with weighted `SWARM_VOTE` consensus (`Approve` / `Reject` / `NeedsChanges` / `Abstain`) and partial-failure resilience.
  - `pipeline`: Sequential multi-stage execution with single-pass `{task}`, `{prev_output}`, and `{context.<stage>}` template expansion plus built-in output validation (`non_empty`, `json_valid`, `contains`, `min_chars`).
  - `debate`: Multi-round `proposer` vs `challenger` rebuttal loop adjudicated by an independent `judge` (`DEBATE_VERDICT`).
- **Declarative HTTP Framework & New Harnesses**:
  - `HttpHarnessAdapter` (`http-harnesses.json`) streaming `openai_sse` (including `<reasoning>` extraction) and `anthropic_sse` via `curl -K -` stdin config with zero `argv`/env credential exposure and automatic output secret redaction.
  - Built-in `deepseek`, `kimi`, and `pi` adapters with seamless CLI-first / HTTP-fallback discovery.
- **Observability, Metrics & Diagnostics**:
  - Opt-in structured event logging (`EXT_MODELS_LOG_FILE`, `EXT_MODELS_LOG_LEVEL`, `EXT_MODELS_LOG_FORMAT`).
  - Zero-allocation `AtomicU64` metrics and 5-bucket latency histogram (`status --metrics` / `include_metrics: true`).
  - Semantic 5-second MCP `notifications/progress` updates (`ProgressState`).
  - `ext-models-mcp debug|trace|replay <call_id>` CLI commands backed by secret-scrubbed `<call_id>-meta.json`.
- **Foundation & Cross-Platform Hardening**:
  - Conditional `#[cfg(unix)]` / `#[cfg(not(unix))]` platform layer + GitHub Actions Linux/macOS/Windows CI matrix.
  - RAII `Drop` cleanup guard on `WorktreeSession` preventing leaked worktrees on worker panic, plus lazy `EXT_MODELS_ARTIFACT_TTL_DAYS` artifact sweep.
  - `RichError` actionable diagnostics and `<call_id>-panic.log` persistence.

### Fixed
- Scoped version-mismatch checks to the requested `provider` and separated OpenAI `models_cache.json` from custom gateway providers in `catalog.rs`.
- Suppressed Codex `[plugins.*]` remote OAuth MCP workers in headless `Code` and `Selective` capability modes, and removed empty `model_catalog_json=""` override that triggered `os error 21`.
- Switched Claude adapter to `--output-format stream-json --verbose` to prevent `idle_timeout` during long multi-turn tool executions.

## [2.0.0] - 2026-11-27
- Initial heap-bounded pure-`std` Rust MCP server & CLI hub (`codex`, `claude`, `trae`, `zcode`, custom CLIs, 3-axis orthogonal controls, dirty-aware Git worktrees, zero-copy handoff).
