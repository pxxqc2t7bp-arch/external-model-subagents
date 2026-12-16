//! OpenAI Codex CLI adapter (`codex exec`, `codex exec resume`, `codex exec review`).

use crate::events::{AgentEvent, Steering, ToolKind};
use crate::harness::catalog::HarnessInventory;
use crate::harness::discovery::bins;
use crate::harness::{
    CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::{CommandSpec, Stdin};
use crate::stream::artifact_dir;
use serde_json::Value;
use std::path::Path;

pub struct CodexAdapter;

/// Shared by exec (including review and fallback) and the app-server RPCs.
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

impl CodexAdapter {
    pub fn build_command(req: &RunRequest, bin: std::path::PathBuf) -> CommandSpec {
        let out_file = artifact_dir()
            .ok()
            .map(|d| d.join(format!("{}-codex-last.txt", req.call_id)));

        let mut args = vec!["exec".to_string()];

        // Map unified mode to Codex sandbox flag (`review` subcommand runs read-only natively).
        if req.review_base.is_none() {
            let sb = match req.mode {
                WorkMode::Plan => "read-only",
                WorkMode::Write => "workspace-write",
                WorkMode::Full => "danger-full-access",
            };
            args.extend(["-s".into(), sb.into()]);
        }

        if let Some(ref prov) = req.provider {
            // Leave catalog selection to Codex. An empty model_catalog_json
            // resolves to a directory and prevents even a valid provider starting.
            args.extend(["-c".into(), format!("model_provider=\"{prov}\"")]);
        }
        if let Some(ref m) = req.model {
            args.extend(["-m".into(), m.clone()]);
        }
        let settings = CodexSettings::from_request(req);
        if let Some(eff) = settings.effort {
            args.extend(["-c".into(), format!("model_reasoning_effort=\"{eff}\"")]);
        }
        if let Some(tier) = settings.service_tier {
            if tier == "priority" {
                // Codex drops priority when the Fast feature is disabled.
                args.extend(["-c".into(), "features.fast_mode=true".into()]);
            }
            args.extend(["-c".into(), format!("service_tier=\"{tier}\"")]);
        }

        args.push("--skip-git-repo-check".into());
        if !req.keep_session && req.session_id.is_none() {
            args.push("--ephemeral".into());
        }
        args.push("--json".into());
        if let Some(ref of) = out_file {
            args.extend(["-o".into(), of.to_string_lossy().into_owned()]);
        }

        // Compose stdin payload (including optional worker patch when `project_rules == Smart`).
        let mut stdin_text = String::new();
        if let Some(ref patch) = req.worker_system_patch {
            stdin_text.push_str(patch);
            stdin_text.push_str("\n\n");
        }
        stdin_text.push_str(&req.effective_prompt);

        if let Some(ref base) = req.review_base {
            args.push("review".into());
            if base.eq_ignore_ascii_case("uncommitted") || base.eq_ignore_ascii_case("working") {
                args.push("--uncommitted".into());
            } else {
                args.extend(["--base".into(), base.clone()]);
            }
            if !req.prompt.trim().is_empty() {
                args.push("-".into());
            } else {
                stdin_text.clear();
            }
        } else if let Some(ref sid) = req.session_id {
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

        CommandSpec {
            program: bin,
            args,
            envs: Vec::new(),
            env_remove: Vec::new(),
            stdin: if stdin_text.is_empty() {
                Stdin::Closed
            } else {
                Stdin::Once(stdin_text)
            },
            cwd: req.cwd.clone(),
            output_file: out_file,
        }
    }
}

impl HarnessAdapter for CodexAdapter {
    fn steering(&self) -> Steering {
        Steering::Live
    }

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
        Ok(Self::build_command(req, bin))
    }

    fn apply_headless_guard(&self, spec: &mut CommandSpec) {
        insert_before_subcmd(
            &mut spec.args,
            &[
                "--disable",
                "hooks",
                "--disable",
                "memories",
                "-c",
                "notify=[]",
                "-c",
                "mcp_servers.computer-use.enabled=false",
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
            insert_before_subcmd(
                &mut spec.args,
                &["-c", "project_doc_max_bytes=0", "--ignore-rules"],
            );
        }
    }

    fn apply_capabilities(
        &self,
        caps: &CapabilityMode,
        inv: &HarnessInventory,
        _cwd: &Path,
        spec: &mut CommandSpec,
    ) {
        match caps {
            CapabilityMode::Code => {
                insert_before_subcmd(&mut spec.args, &["-c", "mcp_servers={}"]);
            }
            CapabilityMode::Selective(allowed) => {
                let mut flags = Vec::new();
                for name in &inv.mcps {
                    if !allowed.iter().any(|a| a.eq_ignore_ascii_case(name)) {
                        flags.push("-c".to_string());
                        flags.push(format!("mcp_servers.{name}.enabled=false"));
                    }
                }
                let refs: Vec<&str> = flags.iter().map(String::as_str).collect();
                insert_before_subcmd(&mut spec.args, &refs);
            }
            CapabilityMode::Full => {
                // Keep all non-poison MCPs and plugins enabled.
            }
        }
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
            sink.observe(|rec, t| rec.cli(&v, t));
        }
        match v["type"].as_str() {
            Some("thread.started") => {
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
            Some("item.started") => emit_item(&v["item"], false, state),
            Some("item.completed") => emit_item(&v["item"], true, state),
            Some("turn.completed") => {
                state.saw_final_envelope = true;
                state.codex_diagnostic = false;
                state.emit(AgentEvent::Turn {
                    turn: state.turn_no.max(1),
                    state: "completed".into(),
                });
            }
            Some(kind @ ("turn.failed" | "error")) => {
                if kind == "turn.failed" {
                    state.is_error = true;
                } else {
                    state.codex_diagnostic = true;
                }
                let message = v
                    .get("message")
                    .or_else(|| v["error"].get("message"))
                    .and_then(Value::as_str);
                if let Some(text) = message {
                    state.raw_tail.push_line(text);
                }
                state.emit(AgentEvent::Log {
                    text: message.unwrap_or("error").into(),
                });
            }
            _ => {}
        }
    }
}

pub(super) fn emit_item(item: &Value, completed: bool, state: &mut ParseState) {
    let id = || item["id"].as_str().unwrap_or_default().to_owned();
    let call = |kind, title, detail| AgentEvent::ToolCall {
        id: id(),
        kind,
        title,
        detail,
    };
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
            let mut start = output.len().saturating_sub(2048);
            while !output.is_char_boundary(start) {
                start += 1;
            }
            AgentEvent::ToolResult {
                id: id(),
                ok: item["exit_code"].as_i64() == Some(0),
                summary: output[start..].into(),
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
        (Some("error"), true) => {
            state.codex_diagnostic = true;
            AgentEvent::Log {
                text: item["message"].as_str().unwrap_or("error").into(),
            }
        }
        _ => return,
    };
    state.emit(event);
}

/// Insert global `codex exec [OPTIONS]` before any `review` / `resume` / `-` positional token.
fn insert_before_subcmd(args: &mut Vec<String>, extra: &[&str]) {
    let pos = args
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, a)| matches!(a.as_str(), "review" | "resume" | "-"))
        .map(|(i, _)| i)
        .unwrap_or(args.len());
    for (offset, item) in extra.iter().enumerate() {
        args.insert(pos + offset, (*item).to_string());
    }
}
