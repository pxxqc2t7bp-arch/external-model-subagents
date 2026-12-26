//! Anthropic Claude Code CLI adapter (`claude -p --output-format json`).
//!
//! Uses `CLAUDE_CODE_DISABLE_CLAUDE_MDS=1` for `project_rules: "off"` so disabling `CLAUDE.md`
//! remains 100% decoupled from `.mcp.json`, skills, and plugins.

use super::cli_config::{config_args, reported_effort};
use crate::events::{AgentEvent, ToolKind};
use crate::harness::catalog::{build_claude_mcp_config, HarnessInventory};
use crate::harness::discovery::bins;
use crate::harness::{
    CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::CommandSpec;
use serde_json::{json, Value};
use std::{fs::File, io::Read};

pub struct ClaudeAdapter;

pub(super) fn permission_mode(mode: WorkMode) -> &'static str {
    match mode {
        WorkMode::Plan => "plan",
        WorkMode::Write => "acceptEdits",
        WorkMode::Full => "bypassPermissions",
    }
}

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

        let perm = permission_mode(req.mode);

        let mut args = vec![
            "-p".to_string(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--include-partial-messages".into(),
            "--permission-mode".into(),
            perm.into(),
        ];

        if cfg!(unix) {
            args.extend([
                "--input-format".into(),
                "stream-json".into(),
                "--replay-user-messages".into(),
            ]);
        }
        args.extend(config_args("claude", &bin, &[], req)?);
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
            stdin_data: Some(if cfg!(unix) {
                user_frame(&prompt_body, req.session_id.as_deref())?.line
            } else {
                prompt_body
            }),
            cwd: req.cwd.clone(),
            output_file: None,
            temp_files: Vec::new(),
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
        req: &RunRequest,
        spec: &mut CommandSpec,
    ) -> Result<(), String> {
        match caps {
            CapabilityMode::Code => {
                spec.args.push("--strict-mcp-config".into());
                spec.envs
                    .push(("CLAUDE_CODE_SKIP_PLUGIN_MCP_SERVERS".into(), "1".into()));
            }
            CapabilityMode::Selective(_) | CapabilityMode::Full => {
                let filter = match caps {
                    CapabilityMode::Selective(names) => Some(names.as_slice()),
                    _ => None,
                };
                let config = build_claude_mcp_config(&req.cwd, filter);
                let path = crate::stream::write_artifact_bytes(
                    &format!("{}-claude-mcp.json", req.call_id),
                    config.as_bytes(),
                )?;
                spec.args.extend([
                    "--strict-mcp-config".into(),
                    "--mcp-config".into(),
                    path.to_string_lossy().into_owned(),
                ]);
                spec.temp_files.push(path);
            }
        }
        Ok(())
    }

    fn max_stdout_line_bytes(&self) -> usize {
        // Claude `-p --output-format json` emits the full response on a single JSON line.
        // Scale to 1/8 of the configured hard heap ceiling (2 MiB at default 16 MiB, 512 KiB at 4 MiB floor).
        (crate::alloc_cap::hard_limit_bytes() / 8).clamp(256 * 1024, 2 * 1024 * 1024)
    }

    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        self.on_stdout_line_bounded(line, false, state);
    }

    fn on_stdout_line_bounded(&self, line: &str, truncated: bool, state: &mut ParseState) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            state.raw_tail.push_line(trimmed);
            return;
        }
        if truncated {
            state.is_error = true;
            state.last_message = Some(format!(
                "[error: claude JSON output exceeded {}-byte line cap and was truncated]",
                self.max_stdout_line_bytes()
            ));
            return;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let root = v["parent_tool_use_id"].is_null();
            if root && v["type"] == "user" && v["isReplay"] == true {
                state.claude_replayed_user = v["uuid"].as_str().map(str::to_owned);
            }
            emit_stream_event(&v, state);
            if !root {
                return;
            }
            use crate::turn::UiEvent::*;
            match v["type"].as_str() {
                Some("stream_event") => {
                    if let Some(text) = v["event"]["delta"]["text"].as_str() {
                        state.observe(ReplyDelta(text));
                    }
                }
                Some("assistant") => {
                    if let Some(text) = super::message_content(&v) {
                        state.observe(ReplyReplace(&text));
                    }
                }
                _ => {}
            }
            if matches!(
                v["type"].as_str(),
                Some("assistant" | "stream_event" | "result")
            ) {
                state.note_output();
                crate::usage::set_anthropic_usage(&mut state.usage, v.get("event").unwrap_or(&v));
            }
            if state.session_id.is_none() {
                state.session_id = v["session_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }
            let report = match v["type"].as_str() {
                Some("system") if v["subtype"] == "init" => Some(&v),
                Some("assistant") => Some(&v["message"]),
                Some("result") => Some(&v),
                _ => None,
            };
            if let Some(report) = report {
                let model = report["model"].as_str().or_else(|| {
                    // A multi-model aggregate cannot identify the main assistant.
                    let usage = report["modelUsage"].as_object()?;
                    (v["type"] == "result" && state.used_model.is_none() && usage.len() == 1)
                        .then(|| usage.keys().next().unwrap().as_str())
                });
                state.report_config(
                    model,
                    reported_effort(report).or_else(|| reported_effort(&v)),
                );
            }
            if v.get("is_error").and_then(Value::as_bool) == Some(true) {
                state.is_error = true;
            }
            if let Some(res) = v["result"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| super::error_text(&v))
            {
                if state.last_message.as_deref() != Some(res) {
                    state.emit(AgentEvent::Message { text: res.into() });
                }
                state.observe(if state.is_error {
                    Error(res)
                } else {
                    ReplyReplace(res)
                });
                state.last_message = Some(res.to_string());
                return;
            }
            if v.get("type").is_some() {
                return;
            }
        }
        state.raw_tail.push_line(trimmed);
    }
}

fn emit_stream_event(v: &Value, state: &mut ParseState) {
    if v["type"] == "system" && v["subtype"] == "task_notification" {
        let status = match v["status"].as_str() {
            Some("completed") => "completed",
            Some("failed") => "failed",
            Some("stopped" | "cancelled") => "cancelled",
            _ => return,
        };
        if let Some(id) = v["tool_use_id"]
            .as_str()
            .filter(|id| state.child_tools.remove(*id))
        {
            if let Some(sink) = &state.events {
                sink.metadata(serde_json::json!({"type":"node_end","node_id":id,"state":status}));
            }
        }
        return;
    }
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
                    if let Some(mut event) = block_event(role, block) {
                        // Async Agent returns a launch receipt before any child output.
                        let mut launched = false;
                        if let AgentEvent::ToolResult {
                            id,
                            ok: true,
                            summary,
                        } = &mut event
                        {
                            if state.child_tools.contains(id)
                                && (summary.starts_with("Async agent launched")
                                    || v["tool_use_result"]["status"] == "async_launched")
                            {
                                *summary = "子代理已启动，等待执行结果".into();
                                launched = true;
                            }
                        }
                        if let AgentEvent::Message { text } = &event {
                            if v["parent_tool_use_id"].is_null() {
                                state.last_message = Some(text.clone());
                            }
                        }
                        let parent = v["parent_tool_use_id"].as_str();
                        state.emit_at(event, parent);
                        if let Some(sink) = &state.events {
                            if role == "assistant"
                                && block["type"] == "tool_use"
                                && matches!(block["name"].as_str(), Some("Task" | "Agent"))
                            {
                                if let Some(id) = block["id"]
                                    .as_str()
                                    .filter(|id| id.len() <= 128 && state.child_tools.len() < 512)
                                {
                                    state.child_tools.insert(id.into());
                                    sink.metadata(serde_json::json!({"type":"node","node_id":id,
                                        "parent_node_id":parent.unwrap_or("root"),"public_label":block["name"]}));
                                }
                            } else if !launched && role == "user" && block["type"] == "tool_result"
                            {
                                if let Some(id) = block["tool_use_id"]
                                    .as_str()
                                    .filter(|id| state.child_tools.remove(*id))
                                {
                                    sink.metadata(serde_json::json!({"type":"node_end","node_id":id,
                                        "state":if block["is_error"]==true {"failed"} else {"completed"}}));
                                }
                            }
                        }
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
        return text.into();
    }
    let mut summary = String::new();
    if let Some(blocks) = content.as_array() {
        for text in blocks.iter().filter_map(|b| b["text"].as_str()) {
            if !summary.is_empty() {
                summary.push('\n');
            }
            summary.push_str(text);
        }
    }
    summary
}
