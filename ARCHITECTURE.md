# External Model Subagents v3.2 — Architecture Guide

## Design Philosophy
`ext-models-mcp` is a single pure-`std` Rust binary (`<= 1 MiB` compact target warning threshold / `<= 5 MiB` hard cap enforced by `scripts/release.py`, `~2 MB` idle RSS, `0.0%` idle CPU, `EXT_MODELS_MAX_HEAP_MB=4` tested) acting as a Master–Worker MCP Hub and Embedded ADE core (`ade-core`) for external AI coding CLIs and declarative HTTP model endpoints.

```mermaid
flowchart TD
    Master["Master Orchestrator (Antigravity)"] -->|"stdio JSON-RPC: dispatch / status"| MCP["mcp_server.rs + protocol.rs"]
    CLI["CLI: run / status / debug / replay"] --> Env["harness/mod.rs (DispatchEnv)"]
    MCP --> Env
    Env -->|"Single / Parallel targets"| Route["harness/catalog.rs (Version-Preserving Router)"]
    Env -->|"Swarm: panel / pipeline / debate / dag / orchestrator"| Swarm["swarm/* (In-Process Coordinator & Distillation)"]
    Swarm --> Route
    Route --> Adapters["Adapters: codex, claude, freehand, trae, zcode, deepseek, kimi, pi, custom, http_client"]
    Adapters -->|"Unix read-only leaf socket (delegate_to / leaf_mcps)"| Delegation["delegation.rs (Bounded Tree Budget & Leaf Distillation)"]
    Adapters --> Sandbox["sandbox.rs (Process-Group Supervisor + Git Worktree)"]
    Sandbox --> Stream["stream.rs (64 KiB Bounded Reader + Zero-Copy Artifacts)"]
```

## Conversation snapshots

Short jobs use `dispatch`. Long jobs start `ext-models-mcp run` via `run_command(WaitMsBeforeAsync=500)`; stderr announces `turn=<id>` before workers start. One `status({view:"turn", turn_id:"<id>"})` opens the right-hand **Subagents** pane without any orchestrator polling timer. The embedded MCP App is a resource on `status`, not a third tool.

`src/turn.rs` publishes a root and one file per slot by same-directory rename under the private, TTL-managed artifact directory. Adapters project structured events into 32 retained steps and a 16 KiB reply. Revision cursors let the panel skip unchanged responses. CLI and MCP must share an OS user and temporary directory. Turn views bypass model discovery, the usage ledger and worker permits; default `status` retains its inventory text. On Unix a stopped CLI cancels its process group; readers reconcile abandoned snapshots without modifying them.

## Module Map

| Module | Responsibility |
| :--- | :--- |
| `src/alloc_cap.rs` | `#[global_allocator]` wrapper enforcing hard `EXT_MODELS_MAX_HEAP_MB` (`4..=256 MiB`) and 70% soft-limit shedding. |
| `src/error.rs` | Flat `RichError` (`6` `ErrorKind` variants) with actionable suggestions and `<call_id>-panic.log` persistence. |
| `src/mcp_server.rs` & `src/protocol.rs` | Bounded JSON-RPC 2.0 loop, `5s` semantic `ProgressState` notifications, and 2-tool schema (`dispatch` + `status`). |
| `src/sandbox.rs` | Cross-platform (`#[cfg(unix)]` / `#[cfg(not(unix))]`) process-group supervision, `JobPermit` concurrency semaphore, and RAII `Drop`-guarded dirty-aware `WorktreeSession`. |
| `src/stream.rs` | `O(1)` UTF-8 safe `read_bounded_line`, owner-only `0o600` + `O_NOFOLLOW` artifacts, zero-copy `read_handoff`, and once-per-process TTL cleanup (`EXT_MODELS_ARTIFACT_TTL_DAYS`). |
| `src/swarm/*` | In-process `Panel` (`thread::scope` + weighted `ConsensusEngine`), `Pipeline` (`SwarmContext` single-pass templates + output validators), `Debate` (`Proposer` vs `Challenger` + `Judge`), `Dag` (1–8 node dependency scheduler with branch pruning), `Orchestrator` (read-only Planner ↔ isolated Worktree Executor ↔ bounded `DistilledReceipt` friction re-plan loop), and `distill.rs` (cross-tier distillation contracts + monotonic `allowed_paths` narrowing). |
| `src/delegation.rs` | Unix supervised socket broker allowing `codex`, `claude`, and `freehand` parents (`mode="plan" \| "write"`, including `worktree: true` delivery gates) to spawn forced read-only ephemeral (`mode="plan"`) child batches with leaf-only `leaf_mcps` isolation and head/tail output distillation. |
| `src/harness/*` | Orthogonal 4-stage `HarnessAdapter` pipeline (`build_base` -> `headless_guard` -> `project_rules` -> `capabilities`), strict version-preserving router, and zero-exposure `curl -K -` streaming `HttpHarnessAdapter`. |
| `src/usage.rs` | `CallMetrics`, native token usage extraction with a UTF-8-based `~est` fallback, a `1 MiB` auto-compacting `usage.jsonl` ledger, and streaming aggregation for `stats`. |
| `src/observability.rs`, `src/metrics.rs`, `src/debug_cli.rs` | Opt-in structured event logging, zero-allocation `AtomicU64` counters + 5-bucket latency histogram, and secret-safe `debug` / `trace` / `replay` commands. |

## Core Invariants
1. **Zero Heavy Dependencies**: Only `serde_json` + `#[cfg(unix)] libc`. No async runtime, no Rust TLS stack, no lock-free hash-table bloat.
2. **Parse Once at Ingress**: JSON schemas, CLI flags, and config files are validated and clamped once at the boundary; internal modules operate on trusted types without redundant defensive checks.
3. **Zero Credential Leakage**: Catalog scanners never read secret values; HTTP adapters pass headers via `curl -K -` stdin and strip `api_key_env` from child environments.
