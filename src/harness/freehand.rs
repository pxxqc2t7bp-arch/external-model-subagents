//! FreeHand headless JSON schema 1. One process per turn.
use super::{
    catalog::HarnessInventory,
    discovery::{bins, home_dir},
    native_session, CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest,
    WorkMode,
};
use crate::{
    events::{AgentEvent, ToolKind},
    sandbox::CommandSpec,
    stream::truncate_chars,
    turn::UiEvent,
};
use serde_json::Value;
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

pub struct FreehandAdapter;
const PROVIDERS: [&str; 4] = ["openai-responses", "openai-chat", "anthropic", "copilot"];
const EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];

#[derive(Default)]
pub struct TurnState {
    pub(super) initial_effort: Option<String>,
    pub(super) usage: Option<String>,
    pub(super) protocol_error: Option<String>,
    tool: u32,
    streamed: String,
}

fn home() -> PathBuf {
    env::var_os("FREEHAND_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".freehand"))
}
fn config(dir: &Path) -> Result<Value, String> {
    let file =
        fs::File::open(dir.join("config.json")).map_err(|e| format!("FreeHand config: {e}"))?;
    serde_json::from_reader(file.take(1024 * 1024))
        .map_err(|_| "Invalid or oversized FreeHand config.json".into())
}
pub(super) fn inventory() -> HarnessInventory {
    let cfg = config(&home()).unwrap_or_default();
    let provider = cfg["provider"].as_str().unwrap_or(PROVIDERS[0]);
    let mut inv = HarnessInventory {
        auth_mode: "FreeHand CLI (unverified)".into(),
        default_provider: PROVIDERS.contains(&provider).then(|| provider.to_owned()),
        default_model: cfg["model"].as_str().map(str::to_owned),
        providers: PROVIDERS
            .into_iter()
            .map(|p| (p.to_owned(), vec![]))
            .collect(),
        ..Default::default()
    };
    if let Some(mcps) = cfg["mcp_servers"].as_object() {
        inv.mcps.extend(mcps.keys().cloned());
    }
    if let (Some(p), Some(m)) = (&inv.default_provider, &inv.default_model) {
        inv.providers.get_mut(p).unwrap().push(m.clone());
    }
    inv
}

// FreeHand reuses the saved workdir even when launched from another directory.
fn resume_id(req: &RunRequest, sid: &str) -> Result<String, String> {
    let root = home().join("sessions");
    let id = if sid.eq_ignore_ascii_case("last") {
        let cwd = req.cwd.canonicalize().map_err(|e| e.to_string())?;
        fs::read_dir(&root)
            .map_err(|e| e.to_string())?
            .flatten()
            .filter_map(|d| {
                let id = d.file_name().into_string().ok()?;
                native_session("freehand", &id)?;
                let cfg = config(&d.path()).ok()?;
                if Path::new(cfg["workdir"].as_str()?).canonicalize().ok()? != cwd {
                    return None;
                }
                let updated = ["messages.json", ".state/meta.json"]
                    .iter()
                    .find_map(|file| d.path().join(file).metadata().ok()?.modified().ok())?;
                Some((updated, id))
            })
            .max()
            .map(|(_, id)| id)
            .ok_or("No FreeHand session in this directory")?
    } else {
        sid.to_owned()
    };
    if native_session("freehand", &id).is_none() {
        return Err("Invalid FreeHand session ID".into());
    }
    let cfg = config(&root.join(&id)).map_err(|_| "Use the full saved FreeHand session ID")?;
    let dir = cfg["workdir"]
        .as_str()
        .ok_or("Missing FreeHand session workdir")?;
    if Path::new(dir).canonicalize().map_err(|e| e.to_string())?
        != req.cwd.canonicalize().map_err(|e| e.to_string())?
    {
        return Err("FreeHand session belongs to another directory".into());
    }
    if let Some(p) = &req.provider {
        if cfg["provider"].as_str() != Some(p) {
            return Err("Cannot change FreeHand provider on resume".into());
        }
    }
    Ok(id)
}

// FreeHand has no permission-mode flag. Keep its own persistent state writable.
fn restrict(spec: &mut CommandSpec, mode: WorkMode) -> Result<(), String> {
    if mode == WorkMode::Full {
        return Ok(());
    }
    let root = home();
    if !root.is_absolute() {
        return Err("FREEHAND_HOME must be absolute".into());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&root).map_err(|e| e.to_string())?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let cwd = spec.cwd.canonicalize().map_err(|e| e.to_string())?;
    if cwd.starts_with(&root) || root.starts_with(&cwd) {
        return Err("FreeHand state and workspace must be separate for restricted runs".into());
    }
    let tmp = root.join("tmp");
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    spec.envs.push(("TMPDIR".into(), tmp.display().to_string()));
    let mut args = if cfg!(target_os = "macos") {
        let write = if mode == WorkMode::Write {
            r#"(allow file-write* (subpath (param "WORK")))"#
        } else {
            ""
        };
        let profile = format!(
            r#"(version 1)(allow default)(deny file-write*)(allow file-write* (subpath (param "STATE")) (literal "/dev/null")){write}"#
        );
        vec![
            "-D".into(),
            format!("STATE={}", root.display()),
            "-D".into(),
            format!("WORK={}", cwd.display()),
            "-p".into(),
            profile,
        ]
    } else if cfg!(target_os = "linux") {
        let mut args: Vec<String> = [
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
        ]
        .map(String::from)
        .into();
        for path in [Some(root), (mode == WorkMode::Write).then_some(cwd)]
            .into_iter()
            .flatten()
        {
            let p = path.display().to_string();
            args.extend(["--bind".into(), p.clone(), p]);
        }
        args.push("--".into());
        args
    } else {
        return Err(
            "FreeHand restricted mode requires macOS sandbox-exec or Linux bubblewrap".into(),
        );
    };
    args.push(spec.program.display().to_string());
    args.append(&mut spec.args);
    spec.args = args;
    spec.program = if cfg!(target_os = "macos") {
        "/usr/bin/sandbox-exec"
    } else {
        "/usr/bin/bwrap"
    }
    .into();
    Ok(())
}

impl HarnessAdapter for FreehandAdapter {
    fn id(&self) -> &str {
        "freehand"
    }
    fn strengths(&self) -> &str {
        "FreeHand coding and review, persistent sessions, JSON progress and session usage"
    }
    fn is_available(&self) -> bool {
        bins().freehand.is_some()
    }
    fn binary_display(&self) -> String {
        bins()
            .freehand
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(not found)".into())
    }
    fn model_inventory(&self) -> Option<HarnessInventory> {
        Some(inventory())
    }
    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        let program = bins().freehand.clone().ok_or("FreeHand CLI not found")?;
        if !req.keep_session
            || req.service_tier.is_some()
            || req.project_rules == ProjectRulesMode::Off
            || matches!(req.capabilities, CapabilityMode::Selective(_))
        {
            return Err("FreeHand CLI cannot enforce temporary sessions, service_tier, project_rules=off or selective MCPs".into());
        }
        if req.capabilities == CapabilityMode::Code
            && home().join("config.json").exists()
            && config(&home())?["mcp_servers"]
                .as_object()
                .is_some_and(|m| !m.is_empty())
        {
            return Err("FreeHand cannot disable configured MCP servers in code mode".into());
        }
        let mut args = vec!["-p".into(), "-".into(), "--json".into()];
        if let Some(id) = &req.session_id {
            args.extend(["--resume".into(), resume_id(req, id)?]);
        } else if let Some(p) = &req.provider {
            if !PROVIDERS.contains(&p.as_str()) {
                return Err(format!("Unsupported FreeHand provider: {p}"));
            }
            // Explicit --provider openai-chat also requires --api-base, which must
            // stay in FreeHand's private configuration and out of argv.
            if p == "openai-chat" {
                let cfg = config(&home())?;
                if cfg["provider"] != "openai-chat"
                    || cfg["gateway"]["api_base"].is_string()
                    || !cfg["api_base"].is_string()
                {
                    return Err("Select an openai-chat connection in FreeHand first".into());
                }
            } else {
                args.extend(["--provider".into(), p.clone()]);
            }
        }
        if let Some(m) = &req.model {
            args.extend(["--model".into(), m.clone()]);
        }
        if let Some(e) = &req.effort {
            if !EFFORTS.contains(&e.as_str()) {
                return Err(format!("Unsupported FreeHand effort: {e}"));
            }
            args.extend(["--effort".into(), e.clone()]);
        }
        let mut prompt = String::new();
        if req.mode == WorkMode::Plan {
            prompt.push_str("Read-only analysis. Do not modify files.\n");
        }
        prompt.push_str(&req.cli_prompt());
        let mut spec = CommandSpec {
            program,
            args,
            envs: vec![],
            env_remove: vec!["FREEHAND_SESSION".into()],
            stdin_data: Some(prompt),
            temp_files: Vec::new(),
            cwd: req.cwd.clone(),
            output_file: None,
        };
        restrict(&mut spec, req.mode)?;
        Ok(spec)
    }
    fn expects_final_envelope(&self) -> bool {
        true
    }
    fn on_stdout_line(&self, line: &str, s: &mut ParseState) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if matches!(
            v["type"].as_str(),
            Some("session" | "model_call" | "result")
        ) {
            s.report_config(
                v["model"].as_str(),
                v["effort"]
                    .as_str()
                    .or_else(|| v["reasoning_effort"].as_str()),
            );
        }
        let name = v["name"].as_str().unwrap_or("tool");
        let delta = v["delta"].as_str().unwrap_or("");
        let tool_id = |s: &ParseState| {
            v["tool_call_id"]
                .as_str()
                .or_else(|| v["id"].as_str())
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("fh-{}-{}", s.turn_no, s.freehand.tool))
        };
        match v["type"].as_str().unwrap_or("") {
            "session" => {
                if let Some(id) = v["id"]
                    .as_str()
                    .filter(|id| native_session("freehand", id).is_some())
                {
                    s.session_id = Some(id.into());
                    // CLI overrides on resumed turns are in memory only. Never
                    // attribute the original saved effort to a resumed turn.
                    if v["resumed"] == false {
                        if let Ok(cfg) = config(&home().join("sessions").join(id)) {
                            if let Some(e) = cfg["reasoning_effort"]
                                .as_str()
                                .filter(|e| EFFORTS.contains(e))
                            {
                                if v["effort"].is_null() && v["reasoning_effort"].is_null() {
                                    s.report_config(None, Some(e));
                                }
                                s.freehand.initial_effort = Some(e.to_owned());
                                s.emit(AgentEvent::Log {
                                    text: format!("FreeHand initial session effort={e}"),
                                });
                            }
                        }
                    }
                }
            }
            "text" => {
                s.note_output();
                s.observe(UiEvent::ReplyDelta(delta));
                s.freehand.streamed.push_str(truncate_chars(
                    delta,
                    65536usize.saturating_sub(s.freehand.streamed.len()),
                ));
                s.emit(AgentEvent::Message { text: delta.into() });
            }
            "reasoning" => s.emit(AgentEvent::Thinking { text: delta.into() }),
            "model_call" | "retry" | "compaction" | "context_edit" | "transport_fallback" => {
                s.freehand.streamed.clear();
                s.emit(AgentEvent::Log {
                    text: format!("FreeHand {}", v["type"].as_str().unwrap()),
                });
            }
            "tool_start" => {
                s.freehand.tool += 1;
                let kind = match name {
                    "bash" => ToolKind::Command,
                    "apply_patch" | "write" | "edit" => ToolKind::FileEdit,
                    "web_search" | "web_fetch" => ToolKind::Web,
                    n if n.starts_with("mcp") => ToolKind::Mcp,
                    _ => ToolKind::Other,
                };
                s.emit(AgentEvent::ToolCall {
                    id: tool_id(s),
                    kind,
                    title: name.into(),
                    detail: truncate_chars(&v["args"].to_string(), 4096).into(),
                });
            }
            "tool_end" => {
                let result = v["result"].as_str().unwrap_or("");
                let ok = if name == "bash" {
                    result
                        .lines()
                        .last()
                        .is_some_and(|t| t.starts_with("[exit 0"))
                } else {
                    !result.starts_with("Error")
                };
                s.emit(AgentEvent::ToolResult {
                    id: tool_id(s),
                    ok,
                    summary: truncate_chars(result, 4096).into(),
                });
            }
            "result" => {
                s.note_output();
                s.saw_final_envelope = true;
                s.turn_no += 1;
                let status = v["status"].as_str().unwrap_or("missing status");
                let summary = v["summary"].as_str().unwrap_or("");
                if !matches!(status, "done" | "replied") || summary.trim().is_empty() {
                    s.is_error = true;
                    s.freehand.protocol_error = Some(format!(
                        "FreeHand result: {status} (expected a completed reply)"
                    ));
                }
                s.observe(if s.is_error {
                    UiEvent::Error(summary)
                } else {
                    UiEvent::ReplyReplace(summary)
                });
                if summary == s.freehand.streamed {
                    s.last_message = Some(summary.into());
                } else {
                    s.record_result(summary);
                }
                let fields: Vec<_> = [
                    "input_tokens",
                    "cached_tokens",
                    "cache_write_tokens",
                    "output_tokens",
                    "model_calls",
                    "tool_calls",
                    "cost_usd",
                ]
                .iter()
                .filter_map(|k| v["usage"][*k].as_number().map(|n| format!("{k}={n}")))
                .collect();
                if !fields.is_empty() {
                    let text = format!("FreeHand session totals {}", fields.join(" "));
                    s.emit(AgentEvent::Log { text: text.clone() });
                    s.freehand.usage = Some(text);
                }
            }
            _ => {}
        }
    }
}
