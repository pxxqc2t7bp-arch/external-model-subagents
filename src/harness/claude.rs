//! Anthropic Claude Code CLI adapter (`claude -p --output-format stream-json`).
//!
//! Uses `CLAUDE_CODE_DISABLE_CLAUDE_MDS=1` for `project_rules: "off"` so disabling `CLAUDE.md`
//! remains 100% decoupled from `.mcp.json`, skills, and plugins.

use crate::events::{AgentEvent, Steering, ToolKind};
use crate::harness::catalog::{build_claude_mcp_config, HarnessInventory};
use crate::harness::discovery::bins;
use crate::harness::{
    CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::{CommandSpec, Stdin};
use crate::stream::truncate_chars;
use serde_json::{json, Value};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub struct ClaudeAdapter;

pub(super) struct UserFrame {
    pub uuid: String,
    pub line: String,
}

/// Claude echoes these UUIDs as it starts processing each user input, including
/// when multiple inputs are combined into one turn.
pub(super) fn user_frame(text: &str, session_id: Option<&str>) -> Result<UserFrame, String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|e| format!("generating Claude input UUID: {e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    let message = json!({
        "type": "user",
        "uuid": uuid,
        "session_id": session_id.filter(|s| !s.eq_ignore_ascii_case("last")).unwrap_or(""),
        "message": {"role": "user", "content": text},
        "parent_tool_use_id": null
    });
    Ok(UserFrame {
        uuid,
        line: format!("{message}\n"),
    })
}

impl HarnessAdapter for ClaudeAdapter {
    fn steering(&self) -> Steering {
        Steering::Live
    }

    fn id(&self) -> &str {
        "claude"
    }

    fn strengths(&self) -> &str {
        "Multi-file architectural refactoring, clean engineering implementation, frontend/UX polish"
    }

    fn is_available(&self) -> bool {
        bins().claude.is_some()
    }

    fn binary_display(&self) -> String {
        bins()
            .claude
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(not found)".into())
    }

    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        let bin = bins()
            .claude
            .clone()
            .ok_or_else(|| "claude CLI not found".to_string())?;

        let perm = match req.mode {
            WorkMode::Plan => "plan",
            WorkMode::Write => "acceptEdits",
            WorkMode::Full => "bypassPermissions",
        };

        let mut args = vec![
            "-p".to_string(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--replay-user-messages".into(),
            "--permission-mode".into(),
            perm.into(),
        ];

        if let Some(ref m) = req.model {
            args.extend(["--model".into(), m.clone()]);
        }
        if let Some(ref eff) = req.effort {
            args.extend(["--effort".into(), eff.clone()]);
        }
        if !req.keep_session && req.session_id.is_none() {
            args.push("--no-session-persistence".into());
        } else {
            args.push("--exclude-dynamic-system-prompt-sections".into());
            if let Some(name) = req.new_session_name() {
                args.extend(["--name".into(), name]);
            }
        }

        if let Some(ref sid) = req.session_id {
            if sid.eq_ignore_ascii_case("last") {
                args.push("-c".into());
            } else {
                args.extend(["--resume".into(), sid.clone()]);
            }
        }

        let prompt_body = if let Some(ref base) = req.review_base {
            format!(
                "Perform a thorough adversarial code review of git changes against '{base}'.\n\n{}",
                req.effective_prompt
            )
        } else {
            req.effective_prompt.clone()
        };

        Ok(CommandSpec {
            program: bin,
            args,
            envs: Vec::new(),
            // Strip `CLAUDECODE` so Claude never refuses nested invocations.
            env_remove: vec!["CLAUDECODE".into()],
            stdin: Stdin::Live(user_frame(&prompt_body, req.session_id.as_deref())?.line),
            cwd: req.cwd.clone(),
            output_file: None,
        })
    }

    fn apply_headless_guard(&self, spec: &mut CommandSpec) {
        spec.args.extend([
            "--no-chrome".into(),
            "--settings".into(),
            "{\"disableAllHooks\":true}".into(),
        ]);
        spec.envs
            .push(("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()));
        spec.envs.push((
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
            "1".into(),
        ));
    }

    fn apply_project_rules(
        &self,
        rules: ProjectRulesMode,
        req: &RunRequest,
        spec: &mut CommandSpec,
    ) {
        match rules {
            ProjectRulesMode::On => {}
            ProjectRulesMode::Smart => {
                if let Some(ref patch) = req.worker_system_patch {
                    spec.args
                        .extend(["--append-system-prompt".into(), patch.clone()]);
                }
            }
            ProjectRulesMode::Off => {
                // Surgical env flag: disables ONLY CLAUDE.md discovery without blocking MCPs or skills!
                spec.envs
                    .push(("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into()));
            }
        }
    }

    fn apply_capabilities(
        &self,
        caps: &CapabilityMode,
        _inv: &HarnessInventory,
        cwd: &Path,
        spec: &mut CommandSpec,
    ) {
        match caps {
            CapabilityMode::Code => {
                spec.args.push("--strict-mcp-config".into());
                spec.envs
                    .push(("CLAUDE_CODE_SKIP_PLUGIN_MCP_SERVERS".into(), "1".into()));
            }
            CapabilityMode::Selective(allowed) => {
                let inline = build_claude_mcp_config(cwd, Some(allowed));
                spec.args
                    .extend(["--strict-mcp-config".into(), "--mcp-config".into(), inline]);
            }
            CapabilityMode::Full => {
                let inline = build_claude_mcp_config(cwd, None);
                spec.args
                    .extend(["--strict-mcp-config".into(), "--mcp-config".into(), inline]);
            }
        }
    }

    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            state.raw_tail.push_line(trimmed);
            return;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let root = v["parent_tool_use_id"].is_null();
            if root && v["type"] == "user" && v["isReplay"] == true {
                if let Some(id) = v["uuid"].as_str() {
                    state.claude_replayed_user = Some(id.into());
                }
            }
            if root && state.session_id.is_none() {
                state.session_id = v["session_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }
            let result = v["result"].as_str().filter(|_| root);
            if root {
                state.is_error |= v["is_error"] == true;
            }
            if let Some(text) = result {
                state.record_result(text);
            }
            emit_stream_event(&v, state);
            if result.is_some() {
                return;
            }
        }
        state.raw_tail.push_line(trimmed);
    }
}

fn emit_stream_event(v: &Value, state: &mut ParseState) {
    match v["type"].as_str() {
        Some("system") if v["subtype"] == "init" => {
            let count = v["tools"].as_array().map_or(0, Vec::len);
            state.emit(AgentEvent::Log {
                text: format!("{count} tools"),
            });
        }
        Some(role @ ("assistant" | "user")) => {
            if let Some(blocks) = v["message"]["content"].as_array() {
                for block in blocks {
                    if let Some(event) = block_event(role, block) {
                        if let AgentEvent::Message { text } = &event {
                            if v["parent_tool_use_id"].is_null() {
                                state.last_message = Some(text.clone());
                            }
                        }
                        state.emit(event);
                    }
                }
            }
        }
        Some("result") if v["parent_tool_use_id"].is_null() => {
            state.turn_no += 1;
            state.emit(AgentEvent::Turn {
                turn: state.turn_no,
                state: "completed".into(),
            });
        }
        _ => {}
    }
}

fn block_event(role: &str, block: &Value) -> Option<AgentEvent> {
    Some(match (role, block["type"].as_str()?) {
        ("assistant", "thinking") => AgentEvent::Thinking {
            text: block["thinking"].as_str()?.into(),
        },
        ("assistant", "text") => AgentEvent::Message {
            text: block["text"].as_str()?.into(),
        },
        ("assistant", "tool_use") => {
            let name = block["name"].as_str()?;
            let kind = match name {
                "Bash" => ToolKind::Command,
                "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ToolKind::FileEdit,
                "WebFetch" | "WebSearch" => ToolKind::Web,
                "TodoWrite" => ToolKind::Todo,
                name if name.starts_with("mcp__") => ToolKind::Mcp,
                _ => ToolKind::Other,
            };
            AgentEvent::ToolCall {
                id: block["id"].as_str()?.into(),
                kind,
                title: name.into(),
                detail: block["input"].to_string(),
            }
        }
        ("user", "tool_result") => AgentEvent::ToolResult {
            id: block["tool_use_id"].as_str()?.into(),
            ok: block["is_error"] != true,
            summary: result_summary(&block["content"]),
        },
        _ => return None,
    })
}

fn result_summary(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return truncate_chars(text, 2048).into();
    }
    let mut summary = String::new();
    if let Some(blocks) = content.as_array() {
        for text in blocks.iter().filter_map(|b| b["text"].as_str()) {
            if !summary.is_empty() {
                summary.push('\n');
            }
            let prefix = truncate_chars(text, 2048 - summary.len());
            summary.push_str(prefix);
            if prefix.len() < text.len() || summary.len() == 2048 {
                break;
            }
        }
    }
    summary
}
