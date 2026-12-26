# External Model Subagents (v3.2 — Heap-Bounded Rust Swarm & Harness Hub)

English | [简体中文](./README.zh-CN.md)

Ultra-lightweight native **pure-`std` Rust MCP Server & CLI Hub** (`≤ 5 MiB` binary, `~2 MB` idle RSS, `0.0%` idle CPU) for orchestrating external AI coding CLIs (**OpenAI Codex**, **Claude Code**, **Trae**, **ZCode**, **DeepSeek**, **Kimi**, plus custom CLIs) and zero-exposure **HTTP SSE harnesses** (**Pi**, **OpenRouter**, custom gateways) from Antigravity.

## FreeHand

Install and configure the FreeHand CLI first. The native adapter uses the JSON stream from `freehand -p - --json` (tested with 0.1.6). Set `FREEHAND_BIN` to override discovery. `status` checks the executable and local settings without calling a model. Use `"harness": "freehand"` in an MCP dispatch or a parallel target.

```sh
ext-models run -H freehand --mode plan --effort high "Review the current changes."
ext-models run -H freehand --session "<full-session-id>" "Summarize the top risk."
```

- Omit the provider to use the current FreeHand connection. Supported provider IDs are `openai-responses`, `anthropic`, `copilot` and a preconfigured `openai-chat` connection. The adapter preserves slash-qualified model IDs. Effort accepts `none`, `low`, `medium`, `high`, `xhigh` and `max` subject to model support.
- The report distinguishes requested effort from the initial saved session setting. Neither confirms what the upstream service applied. Token counts and cost are cumulative for the session. Resume in the original directory with its existing provider. Queued instructions start the next turn.
- On macOS, restricted runs use `/usr/bin/sandbox-exec`. On Linux they require `/usr/bin/bwrap` and user namespaces. Both modes allow FreeHand state writes in `FREEHAND_HOME` (default `~/.freehand`), which must be separate from the workspace. `write` also allows workspace writes. `full` skips this filesystem restriction. Network access remains available.
- FreeHand controls trusted project instructions. The adapter rejects temporary sessions, `project_rules=off`, selective MCPs and Codex speed tiers. If FreeHand has configured MCP servers, code-only runs fail before launch. Use a separate MCP-free FreeHand profile or explicitly authorize full capabilities.

## Key Capabilities in v3.2

- **Structured Multi-Model Swarm Modes (`swarm`)**:
  - **`panel`**: Parallel multi-model review/analysis with confidence-weighted `SWARM_VOTE` consensus and partial-failure tolerance.
  - **`pipeline`**: Multi-stage sequential workflows (`analyze -> refine -> verify`) with single-pass template variables (`{task}`, `{prev_output}`, `{context.<stage>}`) and output validation (`non_empty`, `json_valid`, `contains`, `min_chars`).
  - **`debate`**: Multi-round `proposer` vs `challenger` adversarial critique judged by an independent `judge` model.
- **Expanded CLI + Zero-Leakage HTTP Ecosystem**:
  - Built-in adapters for `codex`, `claude`, `trae`, `zcode`, `deepseek` (CLI + R1 reasoning HTTP fallback), `kimi` (CLI + Moonshot HTTP fallback), and `pi` (HTTP SSE).
  - Declarative `harnesses.json` (custom CLIs) and `http-harnesses.json` (`openai_sse` / `anthropic_sse` via `curl -K -` stdin config — zero API keys in process `argv` or child env).
- **Three 100% Orthogonal Control Axes**:
  1. **Headless Guard**: Strips GUI popups, TTY hooks, remote OAuth plugin MCP stalls, and recursive MCP loops.
  2. **`project_rules` (`smart` | `on` | `off`)**: Controls `AGENTS.md` / `CLAUDE.md` independently of MCPs and skills.
  3. **`capabilities` (`code` | `full`) & `mcps: [...]`**: Instant zero-MCP default, selective MCP slicing, or full plugin access.
- **Observability, Metrics & Time-Travel Debugging**:
  - Inline `dispatch` / `run` headers and `debug <call_id>` show token counts, TTFT, TPOT, TPS, and call timing.
  - `ext-models-mcp status --metrics` (or MCP `status` with `include_metrics: true`) reports `AtomicU64` dispatch/swarm counters, 5-bucket latency histograms, and live `#[global_allocator]` heap stats and a `usage_history` summary.
  - `ext-models-mcp stats [-H H] [-m M] [--since 24h|7d|all] [-n N] [--json]` summarizes recorded calls by harness and model.
  - `ext-models-mcp debug <call_id>` & `ext-models-mcp replay <call_id>` inspect timelines/artifacts and safely replay calls.

## Architecture

`ext-models-mcp` is structured as a strict **four-layer, one-way dependency graph** in pure `std` Rust (`serde_json` + `#[cfg(unix)] libc` only; zero async runtime or TLS crate bloat):

```mermaid
flowchart TD
    Host["Master Orchestrator / CLI User"] -->|"stdio JSON-RPC (dispatch, status) / CLI flags"| Entry["1. Entrypoint & Protocol Layer (main.rs, mcp_server.rs, protocol.rs)"]
    Entry -->|"Boundary-validated request + cancel/deadline"| Orch["2. Orchestration & Routing Layer (harness/mod.rs, harness/catalog.rs, swarm/*)"]
    Orch -->|"Panel / Pipeline / Debate"| Orch
    Orch -->|"4-Stage Orthogonal Pipeline"| Adapters["3. Adapter Layer (codex, claude, trae, zcode, deepseek, kimi, pi, custom, http_client)"]
    Adapters -->|"CommandSpec (argv, stdin, env_remove, temp_files)"| Infra["4. Sandbox & Streaming Primitives (sandbox.rs, stream.rs, alloc_cap.rs, error.rs, metrics.rs, observability.rs)"]
```

### Layer Breakdown

| Layer | Modules | Core Responsibilities |
| :--- | :--- | :--- |
| **1. Entrypoint & Protocol** | `src/main.rs`, `src/mcp_server.rs`, `src/protocol.rs`, `src/debug_cli.rs` | Parses CLI flags and bounded JSON-RPC 2.0 frames (`<= 512 KiB`), exposes exactly two MCP tools (`dispatch` and `status`), manages `Condvar`-synchronized `5s` progress heartbeats, and aborts active requests on `notifications/cancelled` or `stdin` EOF. |
| **2. Orchestration, Swarm & Router** | `src/harness/mod.rs`, `src/harness/catalog.rs`, `src/swarm/*` | Validates untrusted inputs once at ingress (`SwarmSpec`, `DispatchEnv`); resolves `(harness, provider, model)` with strict version preservation; coordinates in-process `panel` (`thread::scope` + weighted `SWARM_VOTE` consensus), `pipeline` (bounded `128 KiB` single-pass templates + output validators), and `debate` (`proposer` vs `challenger` + `judge`). |
| **3. Orthogonal Harness Adapters** | `src/harness/{codex,claude,trae,zcode,deepseek,kimi,pi,custom,http_client}.rs` | Every CLI and HTTP SSE harness implements the same 4-stage `CommandSpec` pipeline: `build_base` -> `apply_headless_guard` (strips hooks, GUI popups, and recursive MCPs) -> `apply_project_rules` (`smart` \| `on` \| `off`) -> `apply_capabilities` (`code` \| `mcps` \| `full`), plus bounded line-by-line stdout parsing. |
| **4. Sandbox, Stream & Memory Primitives** | `src/sandbox.rs`, `src/stream.rs`, `src/alloc_cap.rs`, `src/error.rs`, `src/metrics.rs`, `src/usage.rs`, `src/observability.rs` | Enforces `#[global_allocator]` hard heap ceiling (`EXT_MODELS_MAX_HEAP_MB`, tested at `4 MiB`), `JobPermit` concurrency semaphore, `-SIGTERM -> -SIGKILL` process-group supervision (`ChildGuard`), dirty-aware Git `WorktreeSession` with `O(1)` streaming `.patch` export, `0o600` + `O_NOFOLLOW` artifacts/logs, flat `RichError`, and lock-free `AtomicU64` metrics. |

### Core Engineering Invariants
- **Parse Once at Boundaries, Trust Internally**: Untrusted JSON arguments, CLI flags, and config files are validated and clamped once at ingress; internal `swarm/*` and adapter helpers operate on typed Rust structs without speculative re-checks.
- **Zero Credential Leakage**: Scanners inspect only provider/model metadata; HTTP SSE adapters pass auth headers via `curl -K -` stdin while stripping `api_key_env` from child environments; Claude MCP configs use ephemeral `0o600` files instead of `argv`; outputs and `debug`/`replay` metadata automatically redact live secrets.
- **Bounded Resource Footprint**: `256 KiB` worker thread stacks, `64 KiB` bounded line readers, `TailBuffer` ring diagnostics, and `≤ 5 MiB` stripped LTO release binary.

## Quick Install

Download the archive for your platform and `SHA256SUMS` from [GitHub Releases](https://github.com/pxxqc2t7bp-arch/external-model-subagents/releases/latest). Compare the SHA-256 hash with the entry for the downloaded file. Extract the archive and run the installer from the extracted folder.

| Platform | Archive suffix | Check the archive | Install |
| --- | --- | --- | --- |
| macOS, Apple Silicon | `macos-arm64.tar.gz` | `shasum -a 256 <archive>` | `./install.sh` |
| Linux, x86-64 with glibc | `linux-x64.tar.gz` | `sha256sum <archive>` | `./install.sh` |
| Windows, x64 | `windows-x64.zip` | `Get-FileHash <archive> -Algorithm SHA256` | `.\install.ps1` in PowerShell |

The installer copies the plugin to `~/.gemini/config/plugins/external-model-subagents`. Restart Antigravity to load it. No Rust installation is needed. Configure external model CLIs and accounts separately. Windows has read-only sidecar monitoring for workers in other processes. The macOS executable is ad hoc signed and has no Apple notarization.

### Build and install from source

```bash
./scripts/install.sh
```

The installer uses rustup to add `nightly-2026-11-25` with `rust-src` if needed. Only the compact release build uses this toolchain. Packaging warns above 1 MiB and fails above 5 MiB. The compact Linux and Windows x64 builds exit the entire MCP process on a Rust panic.

## Live Subagents panel

Call `dispatch` to run a job. Clients that negotiate MCP Apps open the live run view directly on `dispatch`; the panel uses app-only controls to attach, follow events, steer, cancel and resume. The model still sees just `dispatch` and `status`. For a CLI job, `ext-models-mcp run` prints the turn ID and live progress to stderr. `status({view:"turn", turn_id:"t…"})` returns a structured, read-only snapshot.

Run `ext-models-mcp ui [--port N]` to open the loopback sidecar server (the host can supply `ANTIGRAVITY_SIDECAR_WEB_PORT`), or `ext-models-mcp watch <call_id>` to follow one worker in a terminal. Non-Unix sidecars read the disk journal without live controls. Worker processes do not inherit `ANTIGRAVITY_*` or `AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP`. Nested dispatch is blocked by default; set `EXT_MODELS_MAX_DEPTH` to explicitly permit a bounded number of nested levels.

Use `--targets <json|file>` for parallel workers or `--swarm <json|file>` for a panel, pipeline, debate or DAG. **+ → Subagents** opens the latest conversation. `status({view:"turns", cwd:"/path/to/project"})` lists the eight most recent turns for that workspace. Use the `c…` call ID, not the `t…` turn ID, for artifacts and handoff.

`{"type":"dag","nodes":[{"id":"design","harness":"codex"},{"id":"review","depends_on":["design"],"agent":{"harness":"claude"},"prompt":"Review {task}"}]}` runs a dependency graph of 1–8 nodes. IDs must match `[a-z0-9_-]{1,32}`. Only ready nodes run, up to `EXT_MODELS_MAX_JOBS`. Execution, `output_validation` or delivery failure prunes descendants, not independent branches. Nodes accept `mode`, `worktree`, `allowed_paths`, `scope_mode` and `verify_profile`; write/full nodes in multi-node graphs use isolated worktrees. Each direct parent contributes at most 1 KiB of reply, a bounded diff stat, delivery state and a call ID for artifact lookup. `{context.ID}` and `{prev_output}` refer to these summaries, not full artifacts. Upstream patches are **not** merged automatically.

### Guide a worker and resume interrupted tasks

For a single worker or parallel targets, call `dispatch` with `background: true` and keep the MCP connection open. Check `rejected` and save each `runs[].call_id`. The receipt confirms registration. Use a separate `dispatch` call with only `manage_run` for each action. Swarms remain synchronous.

```json
{"manage_run":{"action":"steer","call_id":"c1234_1","text":"Check the existing logs before running more tests."}}
```

Use `list` to find active IDs and `inspect` to check progress. After a queued steer, pass its `seq` as `after` with `wait_ms` up to 15000 and check for `live` or `next_turn` delivery. Use `cancel` for one target and `result` for its final report. The CLI takes the inner object, e.g. `ext-models-mcp manage '{"action":"inspect","call_id":"c1234_1"}'`.

Sessions persist by default. Use `--ephemeral` or `keep_session: false` for temporary Codex or Claude runs. There is no default total deadline. The idle limit is 600000 ms. Set `timeout_ms` or `idle_timeout_ms` to change them. Zero disables the corresponding limit.

After an idle timeout, a confirmed read-only Codex thread (`plan`, `code`) may continue up to twice. Use `max_auto_resumes: 0` to opt out. Reviews, worktrees, swarms and budgeted runs are excluded. If the final report shows `can_resume: true`, use `resume` once or choose **继续执行** in the panel. Follow the new call ID. Check existing results and side effects before retrying other failures.

## Worktree delivery

With `run -w`, use `--allowed-paths '["src"]'` to gate the exported changes. A path matches itself and its descendants. The default `enforce` rejects out-of-scope changes; `--scope-mode warn` reports them without rejecting. This checks delivery, not filesystem access. `--handoff ID` includes the private patch path and stat; add `--handoff-include-patch` to include the diff within the prompt budget.

`--verify-profile check` selects a local profile from `~/.gemini/config/plugins/external-model-subagents/verify-profiles.json` (override: `EXT_MODELS_VERIFY_PROFILES_FILE`). Example: `{"profiles":{"check":{"allowed_repo_roots":["/absolute/trusted/repo"],"argv":["cargo","test","--locked"]}}}`. Use only trusted repositories and commands: even a fixed test command may execute repository code. Execution and delivery are reported separately; a rejected patch is still available for inspection.

`ext-models-mcp preview <call_id> [--target <ref> | --against-working-tree] [--json]` checks the private patch against `HEAD` (or the named commit) **without applying it**. `working_tree_dirty` reports local changes even in commit mode. Use `--against-working-tree` to check a temporary tree of tracked files, including staged additions and unstaged edits but not untracked files. `target_oid` identifies the exact commit or snapshot tree checked. No changes are made to the repository index, HEAD, refs or working files.

Exit codes: `0` applies (including an empty patch), `1` conflict, `2` unknown or invalid arguments. JSON reports the actual patch SHA-256, delivery state, bounded conflict paths and a diagnostic; unavailable fields are `null`. Applicability is independent of delivery approval. Preview accepts a local call ID, never a patch path.

## Quick Examples

```bash
# 1. Inspect installed harnesses, models, heap stats, and cumulative metrics
ext-models-mcp status --metrics

# 2. Run a 3-agent Panel Swarm with weighted consensus
ext-models-mcp run --swarm '{"type":"panel","consensus_threshold":0.66,"agents":[{"harness":"codex","role":"security"},{"harness":"claude","role":"architecture"},{"harness":"deepseek","role":"reasoning"}]}' "Audit src/sandbox.rs for race conditions"

# 3. Inspect or replay a previous call
ext-models-mcp debug c12345_1
ext-models-mcp replay c12345_1
```

`examples/swarm/review.json` (parallel panel) and `examples/swarm/fan-in.json` (two analyses feeding one synthesis) are complete `dispatch` arguments. They can be parsed offline; execution needs the named harnesses. Set `budget.max_starts` to cap worker reservations or `budget.soft_total_tokens` to stop admitting workers once completed calls reach the threshold. The budget report gives total tokens and the estimated share. In-flight work finishes, so this is not a hard token or dollar cap.

## Harness configuration and trust

With `capabilities="full"`, the worker can invoke configured MCP servers and plugins with their own credentials and permissions. Those tools can read, change, or transmit data outside a Git worktree. Enable full access only for trusted user and project configurations. Codex, Claude, and Trae Next filter the hub's recursive and computer-use MCP names. Trae Next uses `project_doc_max_bytes=0` for `project_rules="off"`. Legacy Trae (`coco`) supplies prompt guidance for this setting.

| File | Supported fields |
| --- | --- |
| `harnesses.json` | Each CLI entry requires `id` and `binary`. Optional fields include `strengths`, `args`, `resume_args` (used instead of `args` with a session ID), `plan_flags`, `write_flags`, `full_flags`, `prompt_via_stdin` and `json_result_field`. Templates expand `{cwd}`, `{model}`, `{effort}`, `{session_id}` and `{prompt}` once. `{?effort:--effort}` emits two arguments; `{?model:--model={model}}` emits one. An absent or empty value omits the entire option. See `harnesses.example.json`. |
| `http-harnesses.json` | Each entry requires `id`, `endpoint`, `api_key_env` and `default_model`. Optional fields are `strengths`, `models`, `extra_headers` and `response_format` (alias `format`), which accepts `openai_sse` or `anthropic_sse`. Set `"include_usage": true` to request streamed usage from an `openai_sse` endpoint. |
| `models.json` | Maps each harness name to an object of provider names and their arrays of model ID strings. |

The two harness files accept an array of entries or an object containing a `harnesses` array. Both support `$schema` metadata. Set `EXT_MODELS_HARNESSES_FILE`, `EXT_MODELS_HTTP_HARNESSES_FILE` or `EXT_MODELS_CATALOG_FILE` to select the corresponding file.

## Environment Variables

| Variable | Default | Purpose |
| :--- | :--- | :--- |
| `EXT_MODELS_MAX_HEAP_MB` | `16` | Hard heap ceiling in MiB (`4..=256`) |
| `EXT_MODELS_COOLDOWN_SECS` | `300` | Skip a harness/provider in auto routing after a confirmed 429 or quota error. `0` disables cooldown. `status` lists active entries with seconds remaining; explicit routes bypass the table. |
| `EXT_MODELS_MAX_JOBS` | `16` | Execution slots per server (1–128). Load, memory pressure and quota errors can reduce the current target. |
| `EXT_MODELS_MAX_PROCESSES` | jobs + 8 | Supervised processes including waiting parents (1–160). See [delegation limits](monitor/README.md). |
| `EXT_MODELS_TREE_NODES` | `256` | Cross-process starts including the root. Each parent can request four batches of eight tasks by default. |
| `EXT_MODELS_ARTIFACT_TTL_DAYS` | `7` | Auto-clean expired `/tmp/ext-models` artifacts (`0` = disable) |
| `EXT_MODELS_DEFAULT_RULES` | `smart` | Default `project_rules` policy (`smart` \| `on` \| `off`) |
| `EXT_MODELS_DEFAULT_CAPS` | `code` | Default `capabilities` profile (`code` \| `full`) |
| `EXT_MODELS_USAGE_FILE` | `~/.gemini/config/plugins/external-model-subagents/usage.jsonl` | Usage ledger, auto-compacted at `1 MiB`. Set to `off` to disable. |
| `EXT_MODELS_LOG_FILE` | *(unset)* | Opt-in path for structured event logs |
| `EXT_MODELS_LOG_LEVEL` | `info` | Log verbosity (`error` \| `warn` \| `info` \| `debug`) |
| `EXT_MODELS_LOG_FORMAT` | `human` | Log encoding (`human` \| `json`) |

## Documentation
- [Architecture Guide](./ARCHITECTURE.md)
- [Engineering & Anti-Bloat Contract](./AGENTS.md)
- [Contributing](./CONTRIBUTING.md)
- [Changelog](./CHANGELOG.md)

## License

MIT

### Subagent Monitor

Run `ext-models-mcp ui --port 0` and open the loopback URL printed by the server. Split view opens on the most recent active task. New arrivals show a notification. The optional follow control pauses while you edit, send guidance or read earlier events. Overview compares the same runs across the full window.

Give each dispatch a short `task_name` or use `--task-name` with `run`. Each parallel target can override the name. Renames change the monitor only. Names are limited to 80 characters on one line. The hub saves a redacted copy of the target prompt, up to 512 KiB, alongside its event journal in a private `<call_id>.task-info` file. It excludes appended context, handoffs and system instructions. Redaction is best effort. Keep secrets out of task names and prompts. Remove the companion file with the journal when clearing local history. Older runs may have only a summary.

The language icon switches between Chinese and English. Language and theme initially follow the system. The monitor saves those choices, the sidebar width and collapsed state, and the body text size in `~/.config/ext-models-mcp/ui-preferences.json`. Drafts stay in memory for the open window.

Configuration compares requested settings with Codex thread reports. Only a reported tier confirms Fast. Context uses the latest reported window usage. Cumulative token counts are labeled separately. E2E includes setup, tool waits and finalization. Request TTFT is time to first output, TPOT is milliseconds per subsequent token and TPS is tokens per second. When request telemetry is absent, Local turn shows the time from turn start to first visible output and estimates throughput from subsequent streamed text. This interval can include tool waits. Task estimates combine public output times with reported counts and can include tool waits. Missing measurements remain unavailable. Highlights shows public summaries and groups routine steps. All events retains timestamps for empty summaries. Delivery receipts update the original guidance row.

Split view and Overview show task input, output and total tokens separately from context occupancy. Resumed threads use a known starting counter to exclude earlier usage. Missing counts use visible text estimates marked `≈`. A missing input or output leaves the sum blank (`—`). Window percentages require both reported usage and a known limit.

Subagent Monitor groups explicit resumes with the original session while both runs are in recent history. Expand the model history to inspect individual runs. The card sums execution times (excluding gaps) and task tokens. Older cancelled runs without a session identifier stay separate.
