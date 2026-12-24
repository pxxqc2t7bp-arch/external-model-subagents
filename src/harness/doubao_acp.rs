//! Doubao ACP v1 JSON-RPC over stdio transport (`doubao acp serve`).
//!
//! Provides strict `--permission-mode plan` read-only execution, headless permission
//! request handling, streaming `session/update` parsing, and in-session follow-up turns.

use crate::events::{AgentEvent, Steering, ToolKind};
use crate::harness::{ParseState, RunRequest, WorkMode};
use crate::runs::RunHandle;
use crate::sandbox::{run_supervised_live, CommandSpec, ExecOutcome, StdinHandle};
use serde_json::{json, Value};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initializing,
    OpeningSession,
    Prompting,
    Done,
}

pub fn enabled(harness: &str, req: &RunRequest) -> bool {
    harness == "doubao"
        && req.mode == WorkMode::Plan
        && std::env::var("EXT_MODELS_DOUBAO_TRANSPORT").as_deref() == Ok("acp")
}

// Keep the custom adapter's resolved binary, environment and working directory.
// Never forward exec-only flags or a positional prompt to the ACP server.
fn build_acp_command(req: &RunRequest, base: &CommandSpec) -> Result<CommandSpec, String> {
    if req.mode != WorkMode::Plan || req.review_base.is_some() {
        return Err("doubao ACP supports plan only, without review_base".into());
    }
    let mut args = vec![
        "acp".into(),
        "serve".into(),
        "-C".into(),
        base.cwd.to_string_lossy().into_owned(),
        "--permission-mode".into(),
        "plan".into(),
    ];
    for (flag, value) in [("--model", &req.model), ("--effort", &req.effort)] {
        if let Some(value) = value {
            if value.trim().is_empty() || value.starts_with('-') {
                return Err(format!("invalid doubao ACP {flag}"));
            }
            args.extend([flag.into(), value.clone()]);
        }
    }
    let mut envs = base.envs.clone();
    envs.push(("DOUBAO_NONINTERACTIVE".into(), "1".into()));
    let init_frame = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": "ext-models-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })
    );

    Ok(CommandSpec {
        program: base.program.clone(),
        args,
        envs,
        env_remove: base.env_remove.clone(),
        stdin_data: Some(init_frame),
        temp_files: vec![],
        cwd: base.cwd.clone(),
        output_file: None,
    })
}

/// Explicit ACP requests must never retry through exec, even on handshake failure.
pub fn run(
    req: &RunRequest,
    base: &CommandSpec,
    state: &mut ParseState,
    handle: &RunHandle,
    deadline: Option<Instant>,
    dispatch_cancel: Arc<AtomicBool>,
) -> Result<ExecOutcome, String> {
    let spec = build_acp_command(req, base)?;
    let initial_prompt =
        base.stdin_data
            .clone()
            .unwrap_or_else(|| match &req.worker_system_patch {
                Some(patch) => format!("{patch}\n\n{}", req.effective_prompt),
                None => req.effective_prompt.clone(),
            });
    let cwd_str = spec.cwd.to_string_lossy();
    let resume = req.session_id.as_deref().filter(|s| !s.is_empty());
    if resume.is_some_and(|sid| sid.eq_ignore_ascii_case("last")) {
        return Err("doubao ACP requires an explicit session id to resume".into());
    }
    handle.set_steering(Steering::NextTurn, "doubao acp");
    let target_cancel = handle.cancel.clone();
    let mut started = None;
    let mut phase = Phase::Initializing;
    let mut expected = 1u64;
    let mut sid = String::new();
    let mut streamed_text = String::new();
    let outcome = run_supervised_live(
        &spec,
        deadline,
        Duration::from_millis(req.idle_timeout_ms),
        crate::stream::MAX_LINE_BYTES,
        true,
        {
            let dc = dispatch_cancel.clone();
            Box::new(move || target_cancel.load(Ordering::Acquire) || dc.load(Ordering::Acquire))
        },
        &mut |line, stdin| {
            if phase == Phase::Done {
                return Ok(());
            }
            if handle.cancel.load(Ordering::Acquire) || dispatch_cancel.load(Ordering::Acquire) {
                if phase == Phase::Prompting {
                    let _ = send_json(
                        stdin,
                        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
                    );
                }
                phase = Phase::Done;
                stdin.close();
                return Ok(());
            }
            if phase != Phase::Prompting
                && started.get_or_insert_with(Instant::now).elapsed() >= HANDSHAKE_TIMEOUT
            {
                return Err("doubao ACP handshake timed out".into());
            }
            let Some((line, truncated)) = line else {
                return Ok(());
            };
            if truncated {
                return Err("doubao ACP frame too large".into());
            }
            let Ok(msg) = serde_json::from_str::<Value>(line) else {
                return Ok(());
            };
            if let Some(method) = msg["method"].as_str() {
                if msg.get("id").is_some() {
                    return handle_server_request(&msg, stdin);
                }
                // Loading a session replays its history before the load response.
                if phase == Phase::Prompting
                    && method == "session/update"
                    && msg["params"]["sessionId"]
                        .as_str()
                        .is_none_or(|id| id == sid)
                {
                    state.note_output();
                    handle_session_update(&msg, state, &mut streamed_text);
                }
                return Ok(());
            }
            if msg["id"].as_u64() != Some(expected) {
                return Ok(());
            }
            if let Some(error) = msg.get("error") {
                state.adapter_error(error);
                phase = Phase::Done;
                stdin.close();
                return Ok(());
            }
            let result = msg.get("result").ok_or("doubao ACP missing result")?;
            expected += 1;
            match phase {
                Phase::Initializing => {
                    if result["protocolVersion"] != 1 {
                        return Err("doubao ACP requires protocol v1".into());
                    }
                    let mut params = json!({"cwd":cwd_str,"mcpServers":[]});
                    let method = if let Some(id) = resume {
                        params["sessionId"] = json!(id);
                        "session/load"
                    } else {
                        "session/new"
                    };
                    phase = Phase::OpeningSession;
                    send_json(
                        stdin,
                        &json!({"jsonrpc":"2.0","id":expected,"method":method,"params":params}),
                    )?;
                }
                Phase::OpeningSession => {
                    sid = result["sessionId"]
                        .as_str()
                        .or(resume)
                        .filter(|id| !id.trim().is_empty())
                        .ok_or("doubao ACP missing sessionId")?
                        .to_owned();
                    state.session_id = Some(sid.clone());
                    report_acp_config(result, state);
                    phase = Phase::Prompting;
                    send_prompt(stdin, expected, &sid, &initial_prompt)?;
                }
                Phase::Prompting => {
                    report_acp_config(result, state);
                    if result["stopReason"] != "end_turn" {
                        return Err(format!("doubao ACP stopped: {}", result["stopReason"]));
                    }
                    state.saw_final_envelope = true;
                    state.turn_no += 1;
                    state.record_result(streamed_text.trim());
                    streamed_text.clear();
                    let followup = handle.next_steers();
                    if followup.is_empty() {
                        phase = Phase::Done;
                        stdin.close();
                    } else {
                        let combined = followup
                            .iter()
                            .map(|m| m.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        if let Err(error) = send_prompt(stdin, expected, &sid, &combined) {
                            handle.restore_steers(followup);
                            return Err(error);
                        }
                        for m in followup {
                            state.emit(AgentEvent::Steer {
                                text: m.text,
                                queued_seq: m.queued_seq,
                                delivery: "next_turn".into(),
                            });
                        }
                    }
                }
                Phase::Done => unreachable!(),
            }
            Ok(())
        },
    )?;
    if phase != Phase::Done
        && outcome.exit_code == 0
        && !outcome.timed_out
        && !outcome.idle_timed_out
        && !outcome.cancelled
    {
        return Err("doubao ACP closed before completing the turn".into());
    }
    Ok(outcome)
}

fn send_json(stdin: &mut StdinHandle, v: &Value) -> Result<(), String> {
    stdin.send(&format!("{v}\n"))
}

fn send_prompt(
    stdin: &mut StdinHandle,
    req_id: u64,
    session_id: &str,
    text: &str,
) -> Result<(), String> {
    send_json(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": text }]
            }
        }),
    )
}

fn handle_server_request(msg: &Value, stdin: &mut StdinHandle) -> Result<(), String> {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    if method == "session/request_permission" {
        let outcome = select_permission_outcome(msg.get("params"));
        return send_json(
            stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "outcome": outcome }
            }),
        );
    }
    // Reject unknown server requests cleanly instead of hanging.
    send_json(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unsupported client method: {method}") }
        }),
    )
}

pub fn select_permission_outcome(params: Option<&Value>) -> Value {
    let options = params
        .and_then(|p| p.get("options"))
        .and_then(Value::as_array);
    let find_kind = |wanted: &[&str]| -> Option<String> {
        options?.iter().find_map(|opt| {
            let kind = opt.get("kind").and_then(Value::as_str).unwrap_or("");
            let oid = opt.get("optionId").and_then(Value::as_str)?;
            wanted
                .iter()
                .any(|w| w.eq_ignore_ascii_case(kind))
                .then(|| oid.to_string())
        })
    };

    if let Some(reject_id) = find_kind(&["reject_once", "reject_always", "reject"]) {
        json!({ "outcome": "selected", "optionId": reject_id })
    } else {
        json!({ "outcome": "cancelled" })
    }
}

fn report_acp_config(value: &Value, state: &mut ParseState) {
    let mut model = value["models"]["currentModelId"]
        .as_str()
        .or_else(|| value["currentModelId"].as_str())
        .or_else(|| value["modelId"].as_str())
        .or_else(|| value["model"].as_str());
    let mut effort = value["effort"]
        .as_str()
        .or_else(|| value["reasoningEffort"].as_str());
    if let Some(options) = value["configOptions"].as_array() {
        for option in options {
            let Some(current) = option["currentValue"].as_str() else {
                continue;
            };
            match option["category"]
                .as_str()
                .or_else(|| option["id"].as_str())
            {
                Some("model") => model = Some(current),
                Some("effort" | "thought_level" | "reasoning_effort" | "reasoningEffort") => {
                    effort = Some(current);
                }
                _ => {}
            }
        }
    }
    if model.is_some() || effort.is_some() {
        state.report_config(model, effort);
    }
}

fn handle_session_update(msg: &Value, state: &mut ParseState, streamed_text: &mut String) {
    let Some(update) = msg.pointer("/params/update") else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "config_option_update" | "current_model_update" => report_acp_config(update, state),
        "agent_message_chunk" => {
            if let Some(text) = update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                streamed_text.push_str(text);
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                state.emit(AgentEvent::Thinking { text: text.into() });
            }
        }
        "tool_call" => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let detail = update
                .get("rawInput")
                .map(|v| v.to_string())
                .unwrap_or_default();
            state.emit(AgentEvent::ToolCall {
                id,
                kind: classify_acp_tool(
                    update.get("kind").and_then(Value::as_str).unwrap_or(&title),
                ),
                title,
                detail,
            });
        }
        "tool_call_update" => {
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "completed" | "failed") {
                let id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let summary = update
                    .get("rawOutput")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| status.to_string());
                state.emit(AgentEvent::ToolResult {
                    id,
                    ok: status == "completed",
                    summary,
                });
            }
        }
        // Skip bulky `available_commands_update` (40+ KiB) to stay heap-bounded.
        _ => {}
    }
}

fn classify_acp_tool(raw: &str) -> ToolKind {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("execute") || lower.contains("bash") || lower.contains("shell") {
        ToolKind::Command
    } else if lower.contains("edit") || lower.contains("write") || lower.contains("delete") {
        ToolKind::FileEdit
    } else if lower.contains("fetch") || lower.contains("search") || lower.contains("web") {
        ToolKind::Web
    } else {
        ToolKind::Other
    }
}
