//! OpenAI Codex CLI adapter (`codex exec`, `codex exec resume`, `codex exec review`).

use crate::events::{AgentEvent, ToolKind};
use crate::harness::catalog::HarnessInventory;
use crate::harness::discovery::bins;
use crate::harness::{
    CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::CommandSpec;
use crate::stream::artifact_dir;
use serde_json::Value;
use std::path::PathBuf;

pub struct CodexAdapter;

pub(super) fn sandbox_mode(mode: WorkMode) -> &'static str {
    match mode {
        WorkMode::Plan => "read-only",
        WorkMode::Write => "workspace-write",
        WorkMode::Full => "danger-full-access",
    }
}
/// Fast is a display name. Reasoning levels are distinct, even above xhigh.
pub(super) struct CodexSettings {
    pub effort: Option<String>,
    pub service_tier: Option<String>,
}

impl CodexSettings {
    pub fn from_request(req: &RunRequest) -> Self {
        Self {
            effort: req.effort.as_deref().map(|s| s.trim().to_ascii_lowercase()),
            service_tier: req.service_tier.as_deref().map(|s| {
                let tier = s.trim();
                match tier.to_ascii_lowercase().as_str() {
                    "fast" | "priority" => "priority".into(),
                    "default" => "default".into(),
                    _ => tier.to_owned(),
                }
            }),
        }
    }
}

pub(super) fn validate_effort(req: &RunRequest, inv: &HarnessInventory) -> Result<(), String> {
    let Some(level) = &req.effort else {
        return Ok(());
    };
    // A resumed session or another provider may select a different default.
    let model = req.model.as_ref().or_else(|| {
        if req.session_id.is_none() {
            inv.default_model.as_ref()
        } else {
            None
        }
    });
    let provider = inv.default_provider.as_deref().unwrap_or("openai");
    if let Some(model) = model.filter(|_| req.provider.as_deref().unwrap_or(provider) == provider) {
        if let Some(levels) = inv.model_efforts.get(model) {
            return if levels.iter().any(|s| s.eq_ignore_ascii_case(level)) {
                Ok(())
            } else {
                Err(format!("codex: unsupported effort '{level}' for model '{model}' (supported: {levels:?})"))
            };
        }
    }
    match level.to_ascii_lowercase().as_str() {
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
        | "persistent" => Ok(()),
        _ => Err(format!("codex: unsupported effort '{level}'")),
    }
}

impl HarnessAdapter for CodexAdapter {
    fn id(&self) -> &str {
        "codex"
    }

    fn strengths(&self) -> &str {
        "Deep debugging, adversarial code review (`review_base`), root-cause analysis, complex algorithms"
    }

    fn is_available(&self) -> bool {
        bins().codex.is_some()
    }

    fn binary_display(&self) -> String {
        bins()
            .codex
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(not found)".into())
    }

    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        let bin = bins()
            .codex
            .clone()
            .ok_or_else(|| "codex CLI not found".to_string())?;

        build_exec(bin, self.id(), req)
    }

    fn apply_headless_guard(&self, spec: &mut CommandSpec) {
        insert_before_subcmd(
            &mut spec.args,
            [
                "--disable",
                "hooks",
                "--disable",
                "memories",
                "-c",
                "notify=[]",
                "-c",
                "mcp_servers.computer-use.enabled=false",
                "-c",
                "mcp_servers.unified-computer-use.enabled=false",
                "-c",
                "mcp_servers.external-model-subagents.enabled=false",
                "-c",
                "mcp_servers.ext-models-mcp.enabled=false",
            ],
        );
    }

    fn apply_project_rules(
        &self,
        rules: ProjectRulesMode,
        _req: &RunRequest,
        spec: &mut CommandSpec,
    ) {
        if rules == ProjectRulesMode::Off {
            // Disable only `AGENTS.md` project docs (`project_doc_max_bytes=0`).
            // Do NOT pass `--ignore-rules`, which disables Codex execpolicy `.rules` security controls.
            insert_before_subcmd(&mut spec.args, ["-c", "project_doc_max_bytes=0"]);
        }
    }

    fn apply_capabilities(
        &self,
        caps: &CapabilityMode,
        inv: &HarnessInventory,
        _req: &RunRequest,
        spec: &mut CommandSpec,
    ) -> Result<(), String> {
        validate_effort(_req, inv)?;
        let mut flags = Vec::new();
        for name in &inv.blocked_mcps {
            flags.extend([
                "-c".into(),
                format!("mcp_servers.\"{}\".enabled=false", escape_toml_str(name)),
            ]);
        }
        match caps {
            CapabilityMode::Code => {
                flags.extend(
                    [
                        "--disable",
                        "apps",
                        "-c",
                        "mcp_servers={}",
                        "-c",
                        "plugins={}",
                    ]
                    .map(String::from),
                );
            }
            CapabilityMode::Selective(allowed) => {
                for name in &inv.mcps {
                    if !allowed.iter().any(|a| a.eq_ignore_ascii_case(name)) {
                        let key = if name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                        {
                            name.clone()
                        } else {
                            format!("\"{}\"", escape_toml_str(name))
                        };
                        flags.extend(["-c".into(), format!("mcp_servers.{key}.enabled=false")]);
                    }
                }
            }
            CapabilityMode::Full => {}
        }
        for plugin in &inv.plugins {
            let disable = match caps {
                CapabilityMode::Code => true,
                CapabilityMode::Selective(allowed) => {
                    !allowed.iter().any(|a| a.eq_ignore_ascii_case(plugin))
                }
                CapabilityMode::Full => false,
            };
            if disable {
                flags.extend([
                    "-c".into(),
                    format!("plugins.\"{}\".enabled=false", escape_toml_str(plugin)),
                ]);
            }
        }
        insert_before_subcmd(&mut spec.args, flags);
        Ok(())
    }

    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            state.raw_tail.push_line(trimmed);
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if let Some(sink) = &state.events {
            sink.observe(|r, t| r.cli(&v, t));
        }
        // TRAE also uses the exec wire format but emits nonfatal item notices.
        if v["type"] == "item.completed" && v["item"]["type"] == "error" {
            state.codex_diagnostic = true;
        }
        parse_exec_event(&v, state);
    }
}

pub(super) fn parse_exec_event(v: &Value, state: &mut ParseState) {
    use crate::turn::UiEvent::*;
    let ty = v["type"].as_str();
    let item = &v["item"];
    if matches!(ty, Some("item.started" | "item.completed")) {
        emit_item(item, ty == Some("item.completed"), state);
    }
    if matches!(ty, Some("item.started" | "item.updated" | "item.completed")) {
        match item["type"].as_str() {
            Some("command_execution") => {
                if let (Some(id), Some(cmd)) = (item["id"].as_str(), item["command"].as_str()) {
                    state.observe(if ty == Some("item.completed") {
                        CommandEnd {
                            id,
                            cmd,
                            exit_code: item["exit_code"].as_i64(),
                        }
                    } else {
                        CommandStart { id, cmd }
                    });
                }
            }
            Some("file_change") if ty == Some("item.completed") => {
                if let Some(files) = item["changes"].as_array() {
                    for path in files.iter().filter_map(|change| change["path"].as_str()) {
                        state.observe(Edit(path));
                    }
                }
            }
            Some("web_search") if ty == Some("item.completed") => {
                state.observe(Search(item["query"].as_str().unwrap_or("Web search")))
            }
            Some("agent_message") => {
                if let Some(text) = item["text"].as_str() {
                    state.observe(ReplyReplace(text));
                }
            }
            Some("error") => {
                if let Some(message) = item["message"].as_str() {
                    state.observe(Error(message));
                }
            }
            _ => {}
        }
    }
    match ty {
        Some("thread.started") => {
            state.used_model = v["model"]
                .as_str()
                .and_then(crate::telemetry::model_id)
                .map(str::to_owned);
            if let Some(id) = v["thread_id"].as_str() {
                state.session_id = Some(id.into());
            }
        }
        Some("turn.started") => {
            state.turn_no += 1;
            state.saw_final_envelope = false;
            state.emit(AgentEvent::Turn {
                turn: state.turn_no,
                state: "started".into(),
            });
        }
        Some("turn.completed") => {
            crate::usage::absorb_codex_turn_usage(&mut state.usage, v);
            state.saw_final_envelope = true;
            state.codex_diagnostic = false;
            state.emit(AgentEvent::Turn {
                turn: state.turn_no.max(1),
                state: "completed".into(),
            });
        }
        Some("item.started" | "item.updated") if v["item"]["type"] != "error" => {
            state.note_output()
        }
        Some("item.completed") => {
            if v["item"]["type"] != "error" {
                state.note_output();
            }
            let item = &v["item"];
            match item["type"].as_str() {
                Some("agent_message") => {
                    if let Some(text) = item["text"].as_str() {
                        state.last_message = Some(text.into());
                    }
                }
                Some("error") => {
                    if let Some(text) = item["message"].as_str() {
                        state.raw_tail.push_line(text);
                    }
                }
                _ => {}
            }
        }
        Some("turn.failed" | "error") => {
            if ty == Some("turn.failed") {
                state.is_error = true;
            } else {
                state.codex_diagnostic = true;
            }
            if let Some(text) = v["message"].as_str().or_else(|| super::error_text(v)) {
                state.observe(Error(text));
                state.raw_tail.push_line(text);
                state.last_message.get_or_insert_with(|| text.into());
            }
        }
        _ => {}
    }
}

pub(super) fn build_exec(
    bin: PathBuf,
    harness: &str,
    req: &RunRequest,
) -> Result<CommandSpec, String> {
    let out_file = artifact_dir()
        .map_err(|e| format!("artifact_dir error: {e}"))?
        .join(format!("{}-{harness}-last.txt", req.call_id));

    let mut args = vec!["exec".to_string()];

    // Map unified mode to Codex sandbox flag (`review` subcommand runs read-only natively).
    if req.review_base.is_none() {
        let sb = sandbox_mode(req.mode);
        args.extend(["-s".into(), sb.into()]);
    }

    if let Some(ref prov) = req.provider {
        let escaped = escape_toml_str(prov);
        args.extend(["-c".into(), format!("model_provider=\"{escaped}\"")]);
    }
    if let Some(ref m) = req.model {
        args.extend(["-m".into(), m.clone()]);
    }
    let settings = CodexSettings::from_request(req);
    if let Some(ref eff) = settings.effort {
        let escaped = escape_toml_str(eff);
        args.extend(["-c".into(), format!("model_reasoning_effort=\"{escaped}\"")]);
    }

    if let Some(tier) = &settings.service_tier {
        args.extend([
            "-c".into(),
            format!("service_tier=\"{}\"", escape_toml_str(tier)),
        ]);
    }
    args.push("--skip-git-repo-check".into());
    if !req.keep_session && req.session_id.is_none() {
        args.push("--ephemeral".into());
    }
    args.push("--json".into());
    args.extend(["-o".into(), out_file.to_string_lossy().into_owned()]);

    // Compose stdin payload (including optional worker patch when `project_rules == Smart`).
    let mut stdin_text = String::new();
    if let Some(patch) = req.smart_patch() {
        stdin_text.push_str(patch);
        stdin_text.push_str("\n\n");
    }
    stdin_text.push_str(&req.effective_prompt);

    if let Some(ref base) = req.review_base {
        let is_uncommitted =
            base.eq_ignore_ascii_case("uncommitted") || base.eq_ignore_ascii_case("working");
        if req.worktree && is_uncommitted {
            return Err(
                "worktree=true cannot be combined with review_base='uncommitted' \
                 (worktree snapshots dirty state into a baseline commit; run read-only uncommitted review without worktree)"
                    .into(),
            );
        }
        args.push("review".into());
        let has_custom_input = !req.prompt.trim().is_empty()
            || req.effective_prompt.starts_with("<previous_agent_handoff ")
            || req.effective_prompt.starts_with("<context_file ");
        if has_custom_input {
            // `codex exec review` forbids combining `--base`/`--uncommitted` with `[PROMPT]` (`-`).
            // Embed the target diff scope into the stdin prompt and pass `-` only.
            let scope = if is_uncommitted {
                "Review Scope: Perform an adversarial code review of all uncommitted changes (staged, unstaged, and untracked files — inspect with `git status` and `git diff HEAD`).\n\n".to_string()
            } else {
                format!(
                    "Review Scope: Perform an adversarial code review of git changes against base '{base}' (inspect with `git diff {base}...HEAD` and `git log --oneline {base}..HEAD`).\n\n"
                )
            };
            stdin_text.insert_str(0, &scope);
            args.push("-".into());
        } else {
            if is_uncommitted {
                args.push("--uncommitted".into());
            } else {
                args.extend(["--base".into(), base.clone()]);
            }
            stdin_text.clear();
        }
    } else if let Some(ref sid) = req.session_id {
        if sid.starts_with('-') {
            return Err(format!(
                "invalid session_id '{sid}': must not start with '-'"
            ));
        }
        args.extend(["-C".into(), req.cwd.to_string_lossy().into_owned()]);
        args.push("resume".into());
        if sid.eq_ignore_ascii_case("last") {
            args.push("--last".into());
        } else {
            args.push(sid.clone());
        }
        args.push("-".into());
    } else {
        args.extend(["-C".into(), req.cwd.to_string_lossy().into_owned()]);
        args.push("-".into());
    }

    Ok(CommandSpec {
        program: bin,
        args,
        envs: Vec::new(),
        env_remove: Vec::new(),
        stdin_data: (!stdin_text.is_empty()).then_some(stdin_text),
        cwd: req.cwd.clone(),
        output_file: Some(out_file),
        temp_files: Vec::new(),
    })
}

/// Insert global `codex exec [OPTIONS]` before any `review` / `resume` / `-` positional token.
fn insert_before_subcmd(
    args: &mut Vec<String>,
    extra: impl IntoIterator<Item = impl Into<String>>,
) {
    let mut pos = 1;
    while pos < args.len() {
        match args[pos].as_str() {
            "review" | "resume" | "-" => break,
            "-s" | "-c" | "-m" | "-C" | "-o" | "--disable" => pos += 2,
            _ => pos += 1,
        }
    }
    args.splice(pos..pos, extra.into_iter().map(Into::into));
}

fn escape_toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{007F}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

pub(super) fn emit_item(item: &Value, completed: bool, state: &mut ParseState) {
    let id = || item["id"].as_str().unwrap_or_default().to_owned();
    let call = |kind, title, detail| AgentEvent::ToolCall {
        id: id(),
        kind,
        title,
        detail,
    };
    // Only materialize explicitly reported thread IDs. A spawn tool finishing
    // does not mean the child has finished, and grants no control handle.
    if matches!(
        item["type"].as_str(),
        Some("collabAgentToolCall" | "collab_agent_tool_call")
    ) {
        if let Some(sink) = &state.events {
            let ids = item["receiverThreadIds"]
                .as_array()
                .or_else(|| item["receiver_thread_ids"].as_array());
            for id in ids
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .take(128)
            {
                if matches!(item["tool"].as_str(), Some("spawnAgent" | "spawn_agent")) {
                    sink.metadata(serde_json::json!({"type":"node","node_id":id,"parent_node_id":"root","public_label":"Codex"}));
                }
                let status = item["agentsStates"][id]["status"]
                    .as_str()
                    .or_else(|| item["agents_states"][id]["status"].as_str());
                if matches!(status, Some("completed" | "failed" | "cancelled")) {
                    sink.metadata(
                        serde_json::json!({"type":"node_end","node_id":id,"state":status}),
                    );
                }
            }
        }
        return;
    }
    let event = match (item["type"].as_str(), completed) {
        (Some("agent_message"), true) => {
            let Some(text) = item["text"].as_str() else {
                return;
            };
            state.last_message = Some(text.into());
            AgentEvent::Message { text: text.into() }
        }
        (Some("reasoning"), true) => {
            // Only Codex exec's public reasoning summary uses the text field.
            // Never substitute raw reasoning content for a missing summary.
            let text = if let Some(summary) = item.get("summary") {
                match summary {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|part| {
                            part.as_str().or_else(|| {
                                (part["type"] == "summary_text")
                                    .then(|| part["text"].as_str())
                                    .flatten()
                            })
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                }
            } else if item.get("content").is_none() {
                item["text"].as_str().unwrap_or_default().to_owned()
            } else {
                String::new()
            };
            // An empty public summary still has a timestamp in "All events".
            AgentEvent::Thinking { text }
        }
        (Some("command_execution"), false) => call(
            ToolKind::Command,
            item["command"].as_str().unwrap_or_default().into(),
            String::new(),
        ),
        (Some("command_execution"), true) => {
            let output = item["aggregated_output"].as_str().unwrap_or_default();
            AgentEvent::ToolResult {
                id: id(),
                ok: item["exit_code"].as_i64() == Some(0),
                summary: output.into(),
            }
        }
        (Some("file_change"), true) => {
            if let Some(changes) = item["changes"].as_array() {
                for entry in changes {
                    if let (Some(path), Some(change)) =
                        (entry["path"].as_str(), entry["kind"].as_str())
                    {
                        state.emit(AgentEvent::FileChange {
                            path: path.into(),
                            change: change.into(),
                        });
                    }
                }
            }
            return;
        }
        (Some("mcp_tool_call"), false) => {
            let server = item["server"].as_str().unwrap_or_default();
            let tool = item["tool"].as_str().unwrap_or_default();
            call(
                ToolKind::Mcp,
                format!("{server}.{tool}"),
                item["arguments"].to_string(),
            )
        }
        (Some("mcp_tool_call"), true) => AgentEvent::ToolResult {
            id: id(),
            ok: item["status"] == "completed" && item["error"].is_null(),
            summary: item["error"]["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| item["result"].to_string()),
        },
        (Some("web_search"), false) => call(
            ToolKind::Web,
            "web search".into(),
            item["query"].as_str().unwrap_or_default().into(),
        ),
        (Some("todo_list"), false) => {
            call(ToolKind::Todo, "plan".into(), item["items"].to_string())
        }
        (Some("error"), true) => AgentEvent::Log {
            text: item["message"].as_str().unwrap_or("error").into(),
        },
        _ => return,
    };
    state.emit(event);
}
