---
name: external-model-subagents
description: Orchestrate external CLI harnesses (Codex, Claude Code, Trae, ZCode, custom CLIs) for debugging, adversarial code review, isolated worktree refactors, and multi-model verification.
---

# External Model Harnesses — Master Orchestrator Playbook

Use the `external-model-subagents_hub` MCP server (`dispatch` and `status`) to command external coding harnesses as specialized workers while keeping your own context clean.

## 1. When to Delegate vs. Execute Directly
- **Do directly yourself**: 1–2 file edits, quick searches, UI/browser checks, or routine workspace commands.
- **Delegate via `dispatch`**:
  - **Deep root-cause debugging / adversarial diff review**: `codex` (use `review_base: "uncommitted"` or `"main"`).
  - **Multi-file module refactoring / isolated implementation**: `claude` or `codex` with `mode: "write"`, `worktree: true` (emits a clean `.patch` you can inspect and `git apply`).
  - **Multi-model council / cross-verification**: pass `targets: [{harness: "codex", model: "..."}, {harness: "claude", model: "..."}]` (up to 4 concurrent runs).
  - **Harness-exclusive plugins/IM workflows**: pass `capabilities: "full"` or `mcps: ["<server_name>"]`.

## 2. Prevent Misrouting: Inspect Inventory First (`status`)
Users often run official subscriptions alongside custom Model Gateways (LiteLLM, OneAPI, OpenRouter, Bedrock, etc.), and a model alias (e.g. `opus`, `5.4codex`, `sonnet-4.6`) may exist only on specific providers or under gateway-prefixed IDs.
- Call `status` once per session before routing unfamiliar models or MCPs.
- Switch providers per call without mutating global configs via `provider` (e.g. `harness: "codex", provider: "openai", model: "gpt-5.4"` vs gateway models).
- Never guess downgraded versions: the hub enforces version-preserving matching and passes uncached corporate gateway IDs through when `harness` is explicit.
- For Codex, preserve the requested effort (`xhigh`, `max`, `ultra`, or `persistent` on supported models) and speed independently. Omit unspecified options to inherit Codex settings. For Ultra + Fast use `--effort ultra --service-tier fast` or `{"effort":"ultra","service_tier":"priority"}`. Use `default` for standard speed. Each target can override either option.
- Check the `Codex thread` log for the returned effort and service tier. Only report Fast as configured when the thread reports `priority`. If the model or gateway rejects a requested setting, surface the error and preserve the user's selection.

## 3. Three Orthogonal Axes (100% Decoupled — Combine Freely)
1. **`project_rules` (`"smart"` | `"on"` | `"off"`)** — *controls only `AGENTS.md` / `CLAUDE.md`*:
   - `"on"`: project rules are clean engineering conventions; load 100% natively.
   - `"smart"` *(default)*: keep repo coding/test conventions, suppress interactive human-prompt / `/plan` / git-push stalls.
   - `"off"`: repo rules belong to a conflicting framework or hurt the task; skip project rule files completely (`CLAUDE_CODE_DISABLE_CLAUDE_MDS=1` / `project_doc_max_bytes=0`) **without** disabling MCPs or skills.
   - Always honor explicit user instructions to enable or disable project rules.
2. **`capabilities` (`"code"` | `"full"`) & `mcps: [...]`** — *controls only external tools/plugins*:
   - `"code"` *(default)*: built-in tools + zero-cost local Skills, `0` external MCP processes.
   - `mcps: ["name"]`: dynamically slice config to launch **only** the named MCP server(s).
   - `"full"`: enable all installed plugins and non-GUI business MCPs.
3. **`mode` (`"plan"` | `"write"` | `"full"`) & `worktree: true`**:
   - Default `"plan"` is read-only. Use `worktree: true` for parallel edits or dirty-workspace safety.

## 4. Zero-Copy Inter-Agent Relay & Async Background Runs
- **Briefing rule**: Send **goal + relative file paths + constraints + verification command**—never paste hundreds of lines of source code that the worker can read itself.
- **Zero-copy handoff**: Every `dispatch` header returns `id=c...`. When chaining Agent A -> Agent B (e.g., implementer -> reviewer), pass `handoff_from: "c..."` plus a 1-sentence instruction so the Rust hub pipes the full artifact locally at **0 Master token copy cost**.
- **Long async tasks (> 5 min)**: Run `"$HOME/.gemini/config/plugins/external-model-subagents/bin/ext-models-mcp" run --cwd "<dir>" -H <harness> -m <model> - <<'EOF'` via `run_command` in the background (`WaitMsBeforeAsync: 1000`) and wait for native task completion notification.

- Do not add a `schedule` timer to a background `run_command`: `run` streams stderr to Background Task Output, and the host wakes the main conversation when the process exits.
- If the subagent only launched a remote job (e.g. an ECS worker), wait with a background command that checks its status and prints periodic heartbeats. On terminal status, print the outcome and immediately `exit 0` to wake the conversation; do not use a silent `schedule` timer.

## 5. Observe, steer and cancel a running target

After an automatic wake-up, start the first line with the completed subagent's `call_id` and its key conclusion.

In Antigravity, call `dispatch` once with the desired `targets`. For a three-way review, use `[{"harness":"codex"},{"harness":"claude"},{"harness":"zcode"}]` after checking availability with `status`. ZCode 0.18 requires the dispatch-wide `keep_session: true` for fresh runs. An installed Trae CLI can also serve as a target. A host that negotiates MCP Apps displays the run view in the conversation. Select a target tab to inspect its call ID, replies, tool calls, file changes and status.

- Enter an instruction in the selected target's composer. **发送** or Enter submits it, and Shift+Enter adds a line. **实时引导** targets the current Claude Code session or Codex app-server turn. **本轮结束后发送** queues the instruction for the next turn. Read the delivery event in the timeline before treating a queued instruction as applied.
- Codex app-server starts work with `turn/start`, sends active-turn input with `turn/steer` and automatically confirms mounted MCP tool calls. A failed handshake or missing protocol method can switch the target to `codex exec`. Check its delivery mode after a transport change.
- To end one target, select its tab, click ✕ and confirm **确认取消**. Continue watching the other targets independently. Once a target finishes, its footer can send the reply into the conversation or update the main agent's context.
- To open the persistent live monitor in Antigravity's auxiliary side pane (works even when MCP Apps inline views are disabled), surface the sidecar pill `[Subagent Monitor](sidecar://external-model-subagents/run-view/)`. From any terminal or other host, run `ext-models-mcp ui [--port <N>]` to open the same dashboard in a local browser.
- To watch the same transcript in a terminal, run `ext-models watch <call_id>` with the plugin's `bin` directory on PATH. The ID appears in the target header and as `id=` in the final report. Watch shows events from the beginning, follows live appends and exits on the terminal status. Ctrl+C detaches. For the underlying JSONL file, read the report's `transcript=` path.
