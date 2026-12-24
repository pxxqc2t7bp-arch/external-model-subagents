# External Model Subagents (v2.0 — Rust Heap-Bounded Master–Harness Hub)

Ultra-lightweight native **Rust MCP Server & CLI Hub** for orchestrating external AI coding harnesses (**OpenAI Codex**, **Claude Code**, **FreeHand**, **Trae**, **ZCode**, plus declarative custom CLIs like **OpenCode** or **Aider**) from a Master Orchestrator such as Antigravity.

## Key Design Highlights

- **Tiny Runtime Footprint**: Replaces multiple idle Node.js MCP servers (`~58 MB` RSS) with **1 native pure-`std` Rust binary** (`~500 KB` binary, `~2 MB` idle RSS, `0.0%` idle CPU) guarded by a `#[global_allocator]` hard heap ceiling (`EXT_MODELS_MAX_HEAP_MB=16`) and structurally bounded `64 KiB` streaming line buffers.
- **Three model-visible MCP tools**. Use `status` for inventory, `dispatch` to start work, and `manage_run` to supervise targets. The inline app keeps its own UI controls.
- **Provider-Aware & Subscription/Gateway Safe Routing**:
  - Cleanly separates **Official Subscriptions (OAuth)** from **Custom Model Gateways** (LiteLLM, OneAPI, OpenRouter, Bedrock, Vertex, corporate hubs) per `(harness, provider)`.
  - Supports per-call `provider` switching (e.g., `provider: "openai"` vs `provider: "litellm"`) without editing global `~/.codex/config.toml`.
  - Enforces **version-preserving normalization** (e.g., `5.4codex` resolves to `gpt-5.4-codex` or gateway-prefixed equivalents, while refusing silent version downgrades like `5.4 -> 5.2`).
- **Three 100% Orthogonal Control Axes**:
  1. **Headless Guard (always active)**: Strips GUI popups, TTY-blocking hooks, and self-recursive MCP loops (`A -> B -> A`).
  2. **`project_rules` (`smart` | `on` | `off`)**: Controls `AGENTS.md` / `CLAUDE.md` loading (`CLAUDE_CODE_DISABLE_CLAUDE_MDS=1` / `project_doc_max_bytes=0`) with **zero coupling** to MCPs, plugins, or skills.
  3. **`capabilities` (`code` | `full`) & `mcps: [...]`**: Keep default runs instant (`0` child MCPs while preserving zero-cost local Skills), mount only named MCP servers via dynamic config slicing, or unlock full plugin ecosystems on demand.
- **Zero-Copy Inter-Agent Handoff & Dirty-Aware Git Worktrees**:
  - `handoff_from: "<call_id>"` pipes Agent A's full output directly into Agent B's stdin inside Rust—zero Master token copy tax.
  - `worktree: true` snapshots uncommitted tracked & untracked changes into an isolated temporary Git worktree and exports a clean `.patch` (`git apply <patch>`).

## Quick Install

```bash
./scripts/install.sh
```

Requires Rust (`cargo`, edition 2021) on macOS or Linux. No hardcoded paths—works out of the box across `$HOME`, Mise, NVM, FNM, Volta, and Homebrew installations.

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

## Codex reasoning and Fast mode

Choose reasoning effort and speed independently. For a model that supports Ultra and Fast, run

```sh
ext-models run -H codex -m gpt-6.3-astra --effort ultra --service-tier fast "Review the current diff."
```

| Setting | CLI | MCP `dispatch` | Codex value |
| --- | --- | --- | --- |
| Reasoning | `--effort ultra` | `"effort": "ultra"` | The requested level, including distinct `xhigh`, `max`, `ultra` and `persistent` when supported |
| Fast | `--service-tier fast` | `"service_tier": "fast"` | `priority` (also accepted directly) |
| Standard speed | `--service-tier default` | `"service_tier": "default"` | `default` |

Omit either option to inherit the Codex setting. Each entry in `targets` inherits the top-level effort and tier unless it supplies its own value. For mixed harnesses, set effort on each target according to model support.

The app-server transcript records the thread settings before the prompt is sent. A conflicting response, including an unset tier for an explicit Fast request, stops the run. Older servers can omit a field, which the transcript marks as `unreported` when requested. The exec transport passes the same options without a thread readback. Thread settings describe the Codex session. Individual model requests and server-side scheduling can differ.

## Supervise subagents from the Antigravity conversation

To keep the main agent free to check work and provide additional instructions, set `background: true` on MCP `dispatch`. The normal synchronous behavior remains the default. A background receipt returns `runs[].call_id` and any rejected targets before execution finishes. Always check each target's final status. Keep the MCP connection open. For independent CLI jobs, `manage_run` also talks to existing workers on the same machine and temporary directory.

```json
{"background":true,"cwd":"/path/to/project","mode":"plan","prompt":"Review the current diff and identify missing tests.","targets":[{"harness":"codex"},{"harness":"claude"}]}
```

Use the returned target ID in these `manage_run` calls. A group ID can also identify its first target, so address each sibling explicitly.

| Goal | Arguments |
| --- | --- |
| List active targets | `{"action":"list"}` |
| Check recent progress and delivery mode | `{"action":"inspect","call_id":"c1234_1"}` |
| Share a verified finding | `{"action":"steer","call_id":"c1234_1","text":"The other reviewer covered parsing. Focus on cancellation during a retry."}` |
| Watch for delivery after the returned sequence number | `{"action":"inspect","call_id":"c1234_1","after":12,"wait_ms":15000}` |
| Request cancellation for exactly one target | `{"action":"cancel","call_id":"c1234_1"}` |
| Read its terminal report | `{"action":"result","call_id":"c1234_1"}` |
| Continue an eligible failed or timed-out Codex thread | `{"action":"resume","call_id":"c1234_1"}` |

A steer is initially `queued`. Follow the returned `seq` with `inspect`. Delivery can be `live`, `next_turn`, `undelivered` or `unconfirmed`. A live steer does not force an interruption. Next-turn instructions wait for the current turn to succeed. Inspect uncertain delivery before sending anything again. Cancellation also needs a terminal status check.

Progress pages omit reasoning and raw tool output. Without `after`, inspection reads the latest eight journal records. Use `after: 0` for the beginning and then the page's `seq` until `done`. `result` returns the saved report or the worker's artifact. Use `full: true` for the original artifact, and pass each `next_offset` as `offset` with the same options to read the next page. A resumed task returns a fresh call ID for the same native session.

The CLI accepts the same JSON through an argument or stdin. CLI `resume` stays attached until the resumed worker stops.

```sh
ext-models manage '{"action":"list"}'
ext-models manage '{"action":"inspect","call_id":"c1234_1"}'
```

## Follow a dispatch in Antigravity

After installing, restart the plugin's MCP server in Antigravity. Use `status` to check which harnesses are available. In an Antigravity client with MCP Apps support, a `dispatch` tool call opens an inline run view. For a three-harness review, replace the example `cwd` below with your workspace's absolute path.

```json
{
  "cwd": "/path/to/project",
  "mode": "plan",
  "prompt": "Review the current diff and identify one missing test. Cite the relevant files.",
  "targets": [{"harness": "codex"}, {"harness": "claude"}, {"harness": "zcode"}]
}
```

New dispatches and CLI runs save native history by default. Each harness sees its own task and attached context. The Antigravity main conversation stays separate. Codex app-server and Claude Code use `[Antigravity]` plus up to 60 characters from the first nonempty task line for new titles. Keep sensitive details out of that line. Resuming preserves the existing name. Codex exec, ZCode and Trae use their own titles.

After a completed or interrupted persistent run with a confirmed session ID, use **复制恢复命令** in the inline view or sidecar and run the command in the original project directory. Codex and Claude Code also offer **在 Codex 打开** and **在 Claude Code 打开** for UUIDs. These links require a local desktop app and a host that allows its URL scheme. Claude Desktop can prompt to import a CLI session into Code. A saved session may be absent from the sidebar, especially with a different profile or a temporary worktree. The report includes `session_id=` and `ext-models watch` shows the resume command.

For a fresh temporary Codex or Claude task, set `"keep_session": false` at the top level or use `ext-models run -H codex --ephemeral "Review the current diff."`. The hub still writes its event journal and output artifacts. A resume request cannot be temporary. Other targets reject temporary mode before launching their CLI.

### Subagent Monitor

Run `ext-models-mcp ui --port 0` and open the loopback URL printed by the server. Split view opens on the most recent active task. New arrivals show a notification. The optional follow control pauses while you edit, send guidance or read earlier events. Overview compares the same runs across the full window.

Give each dispatch a short `task_name` or use `--task-name` with `run`. Each parallel target can override the name. Renames change the monitor only. Names are limited to 80 characters on one line. The hub saves a redacted copy of the target prompt, up to 512 KiB, alongside its event journal in a private `<call_id>.task-info` file. It excludes appended context, handoffs and system instructions. Redaction is best effort. Keep secrets out of task names and prompts. Remove the companion file with the journal when clearing local history. Older runs may have only a summary.

The language icon switches between Chinese and English. Language and theme initially follow the system. The monitor saves those choices, the sidebar width and collapsed state, and the body text size in `~/.config/ext-models-mcp/ui-preferences.json`. Drafts stay in memory for the open window.

Configuration compares requested settings with Codex thread reports. Only a reported tier confirms Fast. Context uses the latest reported window usage. Cumulative token counts are labeled separately. E2E includes setup, tool waits and finalization. Request TTFT is time to first output, TPOT is milliseconds per subsequent token and TPS is tokens per second. The two request rows require explicit request telemetry. Task estimates combine public output times with reported counts and can include tool waits. Missing measurements remain unavailable. Highlights shows public summaries and groups routine steps. All events retains timestamps for empty summaries.

### Continuing interrupted Codex work

The hub has no default total time limit. The inactivity limit is 10 minutes. Set `timeout_ms` / `--timeout-ms` for a hard deadline covering every turn and retry. Set `idle_timeout_ms` / `--idle-timeout-ms` to change the inactivity limit. Zero disables the corresponding limit. An MCP host can impose a separate deadline. Use a background CLI run for long jobs.

An idle timeout can start up to two continuation turns in the **same** confirmed Codex session. The hub keeps the call ID, workspace, model, provider, reasoning effort and speed. It sends a short continuation instruction and records each attempt in the timeline. Set `max_auto_resumes` / `--max-auto-resumes` to 0, 1 or 2. Automatic continuation requires a persistent `plan` run with `code` capabilities. Reviews, temporary worktrees, external tool calls, edits, uncertain steering delivery, cancellations, explicit failures and exhausted total deadlines do not automatically restart.

On an eligible failure or timeout, **继续执行** in either view starts a fresh call in the original thread. The button is single-use per interrupted call. It preserves the timeout settings and disables further automatic attempts for that manual call. The UI follows the new call. Use **复制恢复命令** to inspect a saved session in its native CLI. For write-capable tasks check the workspace, patch and external effects before continuing. If the thread never started, correct the reported setup problem first.

To resume a single interrupted target from Antigravity, pass its exact `session_id` to `dispatch`, or run this with the original directory and settings.

```sh
ext-models run -H codex --cwd "/path/to/project" --mode plan --session "<session_id>" "Continue from the saved evidence and finish the report."
```

Select a target tab to see its call ID, elapsed time and event timeline. Expand a tool call to inspect its arguments and result. The **在侧边栏打开** button requests a side panel on hosts that offer one.

| Harness or transport | When a follow-up reaches the target |
| --- | --- |
| Claude Code | **实时引导** sends input over streaming stdin. Resumed sessions reuse their session ID. |
| Codex app-server | **实时引导** sends a `turn/steer` request for the turn opened by `turn/start`. The client automatically accepts MCP tool-call confirmations for mounted servers. |
| FreeHand, Codex exec, Trae, ZCode and custom CLIs | **本轮结束后发送** queues input while the current process runs. After a successful turn the worker starts a follow-up. |

Codex uses `exec` for reviews and falls back to it if the app-server handshake fails or a required method is unavailable. If an active server rejects `turn/steer` with `-32601`, the current turn finishes first. The timeline records the transport change and delivery of the queued instruction. A `last` resume uses app-server when the hub has the thread ID and falls back to `codex exec resume --last` otherwise.

- **Steer a target.** Enter a follow-up in the composer and press Enter. Shift+Enter inserts a newline. Check the delivery event beside the instruction. **已排队** marks acceptance into the queue, **已注入** marks live delivery and **已交给下一轮** marks next-turn delivery. **未确认送达** means the connection closed before the harness acknowledged the instruction.
- **Cancel a target.** Select its tab, click ✕ and confirm with **确认取消**. Sibling targets continue running. After a target finishes, use **发送到主对话** to send its reply to the main conversation or **更新主代理上下文** to add it to the main agent's context.
- **Follow from a terminal.** Copy the call ID from the target header or the final dispatch report. Run the command on the machine running the hub, with the same temporary directory. It replays existing events, follows new entries as they arrive and exits at the final status. Ctrl+C detaches the viewer.

```sh
export PATH="${EXT_MODELS_PLUGIN_DIR:-$HOME/.gemini/config/plugins/external-model-subagents}/bin:$PATH"
ext-models watch c1234_1   # replace with the target's call ID
```

From a source checkout, use `cargo run --bin ext-models -- watch c1234_1`. The final report's `transcript=` field gives the JSONL journal path. Clients that expose only the standard MCP tools can use the report and terminal viewer.

## Extending Without Recompiling

- **Add Custom CLI Harnesses**: Copy `harnesses.example.json` to `~/.gemini/config/plugins/external-model-subagents/harnesses.json`.
- **Declare Uncached Gateway Models**: Copy `models.example.json` to `~/.gemini/config/plugins/external-model-subagents/models.json`.

## Environment Variables

| Variable | Default | Purpose |
| :--- | :--- | :--- |
| `EXT_MODELS_MAX_HEAP_MB` | `16` | Hard heap ceiling in MiB (`4..=256`) |
| `EXT_MODELS_MAX_JOBS` | `3` | Max concurrent external CLI processes (`1..=8`) |
| `EXT_MODELS_DEFAULT_RULES` | `smart` | Default `project_rules` policy (`smart` \| `on` \| `off`) |
| `EXT_MODELS_DEFAULT_CAPS` | `code` | Default `capabilities` profile (`code` \| `full`) |

## License

MIT
