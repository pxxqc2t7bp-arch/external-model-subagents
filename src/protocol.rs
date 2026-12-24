//! Minimal MCP JSON-RPC 2.0 schemas, synchronized stdout writer, and active request cancellation map.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Thread-safe JSON-RPC line emitter over `stdout`.
#[derive(Clone, Default)]
pub struct RpcWriter {
    lock: Arc<Mutex<()>>,
}

impl RpcWriter {
    pub fn send(&self, msg: &Value) {
        let Ok(mut line) = serde_json::to_string(msg) else {
            return;
        };
        line.push('\n');
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = io::stdout();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }

    pub fn send_result(&self, id: Value, result: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
    }

    pub fn send_error(&self, id: Value, code: i32, message: &str) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }));
    }
}

/// Tracks in-flight JSON-RPC `tools/call` requests so `notifications/cancelled` or EOF aborts them.
#[derive(Clone, Default)]
pub struct ActiveRequests {
    inner: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

impl ActiveRequests {
    pub fn register(&self, req_key: String) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = self.inner.lock() {
            map.insert(req_key, Arc::clone(&flag));
        }
        flag
    }

    pub fn remove(&self, req_key: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(req_key);
        }
    }

    pub fn cancel_one(&self, req_key: &str) {
        if let Ok(map) = self.inner.lock() {
            if let Some(flag) = map.get(req_key) {
                flag.store(true, Ordering::Release);
            }
        }
    }

    pub fn cancel_all(&self) {
        if let Ok(map) = self.inner.lock() {
            for flag in map.values() {
                flag.store(true, Ordering::Release);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().map(|m| m.is_empty()).unwrap_or(true)
    }
}

/// Keep numeric and string request IDs distinct in the cancellation map.
pub fn id_to_key(id: &Value) -> String {
    id.to_string()
}

/// Model-visible tools work with or without MCP Apps support.
pub fn tools_schema() -> Value {
    json!([
        {
            "name": "dispatch",
            "description": "Dispatch coding, review, or analysis work to external CLI harnesses (codex, claude, freehand, trae, zcode, or custom). Supports single run, parallel `targets`, isolated git `worktree`, zero-copy `handoff_from`, selective `mcps`, and decoupled `project_rules`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Goal, file paths, constraints, and verification commands." },
                    "task_name": { "type": "string", "minLength": 1, "maxLength": 80, "description": "Optional single-line display name in Subagent Monitor. Do not include secrets." },
                    "background": { "type": "boolean", "default": false, "description": "Return target call IDs immediately for supervision via manage_run. Keep this MCP server connected." },
                    "cwd": { "type": "string", "description": "Workspace directory path." },
                    "harness": { "type": "string", "description": "Target CLI ('codex'|'claude'|'freehand'|'trae'|'zcode'|'doubao'|'auto')." },
                    "provider": { "type": "string", "description": "Optional provider override (e.g. 'openai' subscription vs 'litellm' gateway)." },
                    "model": { "type": "string", "description": "Model ID or shorthand (e.g. '5.4codex', 'sonnet-4.6', 'opus')." },
                    "effort": { "type": "string", "enum": ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent"], "description": "Model-specific reasoning level. Omit to inherit the harness setting." },
                    "service_tier": { "type": "string", "description": "Codex speed tier. 'fast' maps to 'priority', 'default' selects standard speed. Omit to inherit." },
                    "mode": { "type": "string", "enum": ["plan", "write", "full"], "description": "Default 'plan' (read-only)." },
                    "project_rules": { "type": "string", "enum": ["smart", "on", "off"], "description": "AGENTS.md/CLAUDE.md handling (default 'smart')." },
                    "capabilities": { "type": "string", "enum": ["code", "full"], "description": "'code' (default: built-in+skills, 0 MCP) or 'full' (all plugins/MCPs)." },
                    "mcps": { "type": "array", "items": { "type": "string" }, "description": "Selective MCP server names to mount." },
                    "worktree": { "type": "boolean", "description": "Run in isolated dirty-aware git worktree and emit a `.patch`." },
                    "review_base": { "type": "string", "description": "Git branch/commit or 'uncommitted' for adversarial diff review." },
                    "handoff_from": { "type": "string", "description": "Previous `id` (`c...`) to pipe locally without re-copying text." },
                    "context_files": { "type": "array", "items": { "type": "string" }, "description": "File paths to attach locally." },
                    "session_id": { "type": "string", "description": "Session ID or 'last' to resume." },
                    "keep_session": { "type": "boolean", "default": true, "description": "Save native history by default. Set false only for new Codex or Claude tasks. Hub transcripts are separate." },
                    "targets": {
                        "type": "array",
                        "description": "Up to 4 parallel targets: [{harness, provider, model, effort, service_tier, prompt, task_name}]. Target effort, service_tier and task_name override top-level values.",
                        "items": { "type": "object", "properties": {
                            "task_name": { "type": "string", "minLength": 1, "maxLength": 80, "description": "Display name for this target only." }
                        } }
                    },
                    "timeout_ms": { "type": "integer", "description": "Optional hard total timeout ms (0 or omitted = unlimited; guarded by idle_timeout_ms)." },
                    "idle_timeout_ms": { "type": "integer", "description": "Inactivity timeout ms (default 600000; 0 = disabled)." },
                    "max_auto_resumes": { "type": "integer", "minimum": 0, "maximum": 2, "default": 2, "description": "Resume eligible read-only Codex sessions after idle timeouts within the total deadline. 0 disables." },
                    "max_chars": { "type": "integer", "description": "Inline output char budget (default 8000)." }
                }
            }
        },
        {
            "name": "status",
            "description": "Inspect installed harnesses, providers (subscription vs gateway), available models, MCPs/plugins, and Rust hub heap usage.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Optional workspace path to include project-scoped MCPs." },
                    "probe_models": { "type": "boolean", "description": "Refresh uncached dynamic CLI model lists (e.g. Trae)." }
                }
            }
        },
        {
            "name": "manage_run",
            "description": "Supervise one of your external subagents, including background CLI runs. List active IDs, inspect progress, steer with text, cancel, resume eligible stopped Codex sessions or read a terminal result. Use a target call_id, never a session ID. Queued is not delivered: check inspect for live or next_turn.",
            "inputSchema": {
                "type": "object", "required": ["action"], "additionalProperties": false,
                "properties": {
                    "action": {"type":"string","enum":["list","inspect","steer","cancel","resume","result"]},
                    "call_id": {"type":"string","description":"Required except for list."},
                    "text": {"type":"string","description":"Steer only. Send a concise correction or verified evidence within the original scope."},
                    "after": {"type":"integer","minimum":0,"description":"Inspect events after seq. Omit for recent progress."},
                    "wait_ms": {"type":"integer","minimum":0,"maximum":15000,"description":"Wait for new events with inspect and after."},
                    "offset": {"type":"integer","minimum":0,"description":"Continue a result page at next_offset."},
                    "full": {"type":"boolean","description":"Read the original reply artifact instead of the compact report."}
                }
            }
        }
    ])
}

pub(crate) const RUN_VIEW_URI: &str = "ui://ext-models/run.html";
pub(crate) const RUN_VIEW_MIME: &str = "text/html;profile=mcp-app";

/// Add the view and its controls only for clients that negotiated MCP Apps.
pub(crate) fn tools_for_client(ui: bool) -> Value {
    let mut tools = tools_schema();
    if ui {
        let tools = tools.as_array_mut().expect("tools schema is an array");
        tools[0]["_meta"] = json!({ "ui": { "resourceUri": RUN_VIEW_URI } });
        let call_id = json!({ "type": "string" });
        tools.extend([
            app_tool(
                "run_attach",
                "Attach to the dispatch with these arguments.",
                json!({ "arguments": { "type": "object" } }),
                &["arguments"],
            ),
            app_tool(
                "run_events",
                "Read events after a transcript cursor.",
                json!({ "call_id": call_id, "after": { "type": "integer", "minimum": 0 },
                    "wait_ms": { "type": "integer", "default": 2000 } }),
                &["call_id"],
            ),
            app_tool(
                "run_steer",
                "Queue an instruction for this run.",
                json!({ "call_id": call_id, "text": { "type": "string" },
                    "interrupt": { "type": "boolean" } }),
                &["call_id", "text"],
            ),
            app_tool(
                "run_resume",
                "Continue an interrupted read-only Codex session.",
                json!({ "call_id": call_id }),
                &["call_id"],
            ),
            app_tool(
                "run_cancel",
                "Request cancellation of this run.",
                json!({ "call_id": call_id }),
                &["call_id"],
            ),
        ]);
    }
    tools
}

fn app_tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
        "_meta": { "ui": { "visibility": ["app"] } }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_poll_preserves_a_dispatch_with_a_different_id_type() {
        let active = ActiveRequests::default();
        let dispatch = active.register(id_to_key(&json!(1)));
        let poll = active.register(id_to_key(&json!("1")));
        active.cancel_one(&id_to_key(&json!("1")));
        assert!(poll.load(Ordering::Acquire));
        assert!(!dispatch.load(Ordering::Acquire));
    }
}
