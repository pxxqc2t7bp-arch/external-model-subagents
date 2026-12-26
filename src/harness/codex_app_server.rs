//! Stdio client for the Codex app-server v2 protocol (one JSON-RPC message per line).

use super::{CapabilityMode, ParseState, RunRequest};
use crate::events::{AgentEvent, Steering};
use crate::runs::{RunHandle, SteerMsg};
use crate::sandbox::{run_supervised_live, CommandSpec, ExecOutcome, StdinHandle};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const INIT: u64 = 1;
const THREAD: u64 = 2;
const TURN: u64 = 3;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

fn frame(message: Value) -> String {
    let mut wire = message.to_string();
    wire.push('\n');
    wire
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"id": id, "method": method, "params": params})
}

fn input(text: &str) -> Value {
    json!({"type": "text", "text": text, "text_elements": []})
}

fn server_spec(exec: &CommandSpec) -> CommandSpec {
    // Carry over the adapter's headless, project, provider and MCP policy overrides.
    // exec-only options are represented by thread/start and turn/start parameters.
    let mut args = vec![String::from("app-server")];
    let mut cli = exec.args.iter().map(String::as_str).skip(1);
    while let Some(flag) = cli.next() {
        match flag {
            "-c" | "--disable" | "--enable" => {
                if let Some(value) = cli.next() {
                    args.extend([flag.to_owned(), value.to_owned()]);
                }
            }
            "-m" | "-C" | "-s" | "-o" => {
                cli.next();
            }
            "resume" | "review" | "-" => break,
            _ => {}
        }
    }
    let initialize = request(
        INIT,
        "initialize",
        json!({
            "clientInfo": {"name": "ext-models", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"experimentalApi": true} // required for granular approvals
        }),
    );
    CommandSpec {
        args,
        stdin_data: Some(frame(initialize)),
        output_file: None,
        program: exec.program.clone(),
        cwd: exec.cwd.clone(),
        envs: exec.envs.clone(),
        env_remove: exec.env_remove.clone(),
        temp_files: vec![],
    }
}

#[derive(PartialEq)]
enum Phase {
    Initialize,
    Thread,
    Turn,
    Running,
    Done,
    Fallback,
    Rejected,
}

struct Client<'a> {
    req: &'a RunRequest,
    settings: super::codex::CodexSettings,
    state: &'a mut ParseState,
    handle: &'a RunHandle,
    phase: Phase,
    first_tick: Option<Instant>,
    turn_id: String,
    // Some peers stream public summary parts but omit them at item completion.
    summary: Option<(String, u64, String)>,
    next_id: u64,
    // Only one steer RPC in flight. Keep ownership until the server acknowledges it.
    pending: Vec<SteerMsg>,
    live: bool,
    completed: bool,
}

impl Client<'_> {
    fn tick(
        &mut self,
        stdout: Option<(&str, bool)>,
        stdin: &mut StdinHandle,
    ) -> Result<(), String> {
        if let Some((line, truncated)) = stdout {
            match serde_json::from_str::<Value>(line) {
                Ok(msg) => self.receive(msg, stdin)?,
                Err(_) if matches!(self.phase, Phase::Initialize | Phase::Thread) => {
                    return self.fallback("invalid handshake response");
                }
                Err(_) if truncated => {
                    self.state.emit(AgentEvent::Log {
                        text: "Oversized app-server event skipped".into(),
                    });
                }
                Err(_) => return Err("Invalid JSON from Codex app-server".into()),
            }
        }
        if matches!(self.phase, Phase::Initialize | Phase::Thread)
            && self.first_tick.get_or_insert_with(Instant::now).elapsed() >= HANDSHAKE_TIMEOUT
        {
            return self.fallback("handshake timed out");
        }
        if self.phase == Phase::Running {
            if self.completed && self.pending.is_empty() {
                self.phase = Phase::Done;
                stdin.close();
            } else if !self.completed && self.live && self.pending.is_empty() {
                let batch = self.handle.take_steers();
                if !batch.is_empty() {
                    let inputs: Vec<_> = batch.iter().map(|msg| input(&msg.text)).collect();
                    let rpc = request(
                        self.next_id,
                        "turn/steer",
                        json!({
                            "threadId": self.state.session_id, "expectedTurnId": self.turn_id, "input": inputs,
                        }),
                    );
                    if let Err(error) = stdin.send(&frame(rpc)) {
                        self.handle.restore_steers(batch);
                        return Err(error);
                    }
                    self.pending = batch;
                }
            }
        }
        Ok(())
    }

    fn fallback(&mut self, reason: &str) -> Result<(), String> {
        self.phase = Phase::Fallback;
        self.state.session_id.clone_from(&self.req.session_id);
        self.state.used_model = None;
        self.state.codex_thread_settings = None;
        if let Some(sink) = &self.state.events {
            sink.observe(|rec, _| rec.fallback());
        }
        self.state.emit(AgentEvent::Log {
            text: format!("Codex app-server unavailable ({reason}), using codex exec"),
        });
        // Have the supervisor terminate and reap the incompatible server before starting exec.
        Err(reason.into())
    }

    fn check_thread_settings(&mut self, result: &Value) -> Result<(), String> {
        if let Some(sink) = &self.state.events {
            sink.observe(|rec, _| rec.thread(result));
        }
        let mut fields = Vec::new();
        for (key, label, requested) in [
            ("reasoningEffort", "effort", self.settings.effort.as_deref()),
            (
                "serviceTier",
                "service_tier",
                self.settings.service_tier.as_deref(),
            ),
        ] {
            // Older servers omit these fields. Explicit null means unset.
            let Some(value) = result.get(key) else {
                if let Some(want) = requested {
                    fields.push(format!("{label}=unreported (requested {want})"));
                }
                continue;
            };
            let actual = value.as_str().unwrap_or("unset");
            if let Some(want) = requested {
                if actual != want && !(key == "serviceTier" && want == "default" && value.is_null())
                {
                    // This is a configuration failure, not a handshake failure.
                    // Never retry the task through exec with a different setting.
                    self.phase = Phase::Rejected;
                    return Err(format!(
                        "Codex {label} mismatch: requested {want}, thread returned {actual}. Check the model catalog and provider. No turn started."
                    ));
                }
            }
            fields.push(format!("{label}={actual}"));
        }
        if !fields.is_empty() {
            let settings = fields.join(" ");
            self.state.emit(AgentEvent::Log {
                text: format!("Codex thread {settings}"),
            });
            self.state.codex_thread_settings = Some(settings);
        }
        Ok(())
    }

    fn receive(&mut self, msg: Value, stdin: &mut StdinHandle) -> Result<(), String> {
        if self.phase == Phase::Done {
            return Ok(());
        }
        if let Some(method) = msg["method"].as_str() {
            if let Some(id) = msg.get("id") {
                let params = &msg["params"];
                let active = matches!(self.phase, Phase::Turn | Phase::Running)
                    && !self.completed
                    && self.state.session_id.as_deref() == params["threadId"].as_str()
                    && (params["turnId"].is_null() || params["turnId"] == self.turn_id);
                return stdin.send(&frame(server_response(
                    id,
                    method,
                    params,
                    active,
                    &self.req.capabilities,
                )));
            }
            self.notification(method, &msg["params"]);
            return Ok(());
        }
        // Naming is optional. Its reply must never trigger a fallback or replay a turn.
        if msg["id"] == "session-name" {
            if msg.get("error").is_some() {
                self.state.emit(AgentEvent::Log {
                    text: "Codex could not set the session name".into(),
                });
            }
            return Ok(());
        }
        let Some(id) = msg["id"].as_u64() else {
            return Ok(());
        };
        let expected = match self.phase {
            Phase::Initialize => INIT,
            Phase::Thread => THREAD,
            Phase::Turn => TURN,
            Phase::Running if !self.pending.is_empty() => self.next_id,
            _ => return Ok(()),
        };
        if id != expected {
            return Ok(());
        }
        let result = &msg["result"];
        if let Some(error) = msg.get("error") {
            let reason = error["message"].as_str().unwrap_or("RPC error");
            if self.phase == Phase::Running {
                self.next_id += 1;
                if error["code"] == -32601 {
                    // An older server can finish this turn before exec receives the queued input.
                    self.handle
                        .restore_steers(std::mem::take(&mut self.pending));
                    self.handle.set_steering(Steering::NextTurn, "codex exec");
                    self.live = false;
                    self.state.emit(AgentEvent::Log {
                        text: format!("Codex turn/steer is unavailable ({reason}), input queued for next turn"),
                    });
                } else {
                    self.state.emit(AgentEvent::Log {
                        text: format!("Codex turn/steer rejected: {reason}"),
                    });
                    for msg in self.pending.drain(..) {
                        self.state.emit(AgentEvent::Steer {
                            text: msg.text,
                            queued_seq: msg.queued_seq,
                            delivery: "undelivered".into(),
                        });
                    }
                }
                return Ok(());
            }
            if self.phase == Phase::Initialize || error["code"] == -32601 {
                return self.fallback(reason);
            }
            // An explicit policy, authentication, or session error is meaningful.
            // Report it directly instead of masking it with a second attempt.
            self.phase = Phase::Rejected;
            return Err(format!("Codex app-server: {reason}"));
        }
        match self.phase {
            Phase::Initialize => {
                if result["userAgent"].as_str().is_none() {
                    return self.fallback("invalid initialize result");
                }
                stdin.send(&frame(json!({"method":"initialized"})))?;
                let req = self.req;
                // Headless command and permission requests are always declined. Keep MCP
                // elicitations on the existing per-server approval path.
                let mut params = json!({"cwd": req.cwd, "sandbox": super::codex::sandbox_mode(req.mode),
                    "approvalPolicy": {"granular": {
                        "sandbox_approval": false, "rules": false, "request_permissions": false,
                        "mcp_elicitations": true
                    }},
                    "model": req.model, "modelProvider": req.provider,
                    "developerInstructions": req.worker_system_patch});
                if let Some(effort) = &self.settings.effort {
                    params["config"] = json!({"model_reasoning_effort": effort});
                }
                if let Some(tier) = &self.settings.service_tier {
                    params["serviceTier"] = tier.as_str().into();
                }
                let method = if let Some(id) = &req.session_id {
                    params["threadId"] = id.as_str().into();
                    params["excludeTurns"] = true.into();
                    "thread/resume"
                } else {
                    params["ephemeral"] = (!req.keep_session).into();
                    "thread/start"
                };
                stdin.send(&frame(request(THREAD, method, params)))?;
                self.phase = Phase::Thread;
            }
            Phase::Thread => {
                let Some(thread_id) = result["thread"]["id"].as_str() else {
                    return self.fallback("missing thread ID");
                };
                if self
                    .req
                    .session_id
                    .as_deref()
                    .is_some_and(|sid| sid != thread_id)
                {
                    self.phase = Phase::Rejected;
                    return Err(
                        "Codex returned a different thread on resume. No turn started.".into(),
                    );
                }
                self.state.session_id = Some(thread_id.into());
                self.state.announce_session("codex", self.req.keep_session);
                self.state.used_model = result["model"].as_str().map(str::to_owned);
                self.check_thread_settings(result)?;
                let mut params =
                    json!({"threadId": thread_id, "input": [input(&self.req.effective_prompt)]});
                if let Some(effort) = &self.settings.effort {
                    params["effort"] = effort.as_str().into();
                }
                if let Some(tier) = &self.settings.service_tier {
                    params["serviceTier"] = tier.as_str().into();
                }
                // Even a failed write may have put bytes on the wire. Only an
                // explicit method rejection makes it safe to replay the prompt.
                self.phase = Phase::Turn;
                stdin.send(&frame(request(TURN, "turn/start", params)))?;
            }
            Phase::Turn => {
                let id = result["turn"]["id"]
                    .as_str()
                    .ok_or("Codex turn/start missing turn ID")?;
                if !self.turn_id.is_empty() && self.turn_id != id {
                    return Err("Codex turn/start returned an unexpected turn ID".into());
                }
                self.start_turn(id);
                self.phase = Phase::Running;
                if let Some(name) = self.req.new_session_name() {
                    let rename = json!({
                        "id": "session-name", "method": "thread/name/set",
                        "params": {"threadId": self.state.session_id, "name": name}
                    });
                    if stdin.send(&frame(rename)).is_err() {
                        self.state.emit(AgentEvent::Log {
                            text: "Codex session name request was not sent".into(),
                        });
                    }
                }
            }
            Phase::Running => {
                if result["turnId"].as_str() != Some(self.turn_id.as_str()) {
                    return Err("Codex turn/steer acknowledged a different turn".into());
                }
                for msg in self.pending.drain(..) {
                    self.state.emit(AgentEvent::Steer {
                        text: msg.text,
                        queued_seq: msg.queued_seq,
                        delivery: "live".into(),
                    });
                }
                self.next_id += 1;
            }
            Phase::Done | Phase::Fallback | Phase::Rejected => {}
        }
        Ok(())
    }

    fn start_turn(&mut self, id: &str) {
        if self.turn_id.is_empty() {
            self.turn_id = id.into();
            if let Some(sink) = &self.state.events {
                sink.observe(|rec, t| rec.start_turn(t));
            }
            self.state.turn_no += 1;
            self.state.emit(AgentEvent::Turn {
                turn: self.state.turn_no,
                state: "started".into(),
            });
        }
    }

    fn notification(&mut self, method: &str, params: &Value) {
        if self.phase != Phase::Running && self.phase != Phase::Turn
            || self.state.session_id.as_deref() != params["threadId"].as_str()
        {
            return;
        }
        let turn = &params["turn"];
        let turn_id = params["turnId"].as_str().or(turn["id"].as_str());
        if !self.turn_id.is_empty()
            && turn_id != Some(self.turn_id.as_str())
            && !(method == "thread/tokenUsage/updated" && turn_id.is_none())
        {
            return;
        }
        if !self.completed && !self.turn_id.is_empty() {
            if let Some(sink) = &self.state.events {
                sink.observe(|rec, t| rec.notification(method, params, t));
            }
        }
        match method {
            "item/reasoning/summaryTextDelta" if !self.completed => {
                if let (Some(id), Some(delta)) =
                    (params["itemId"].as_str(), params["delta"].as_str())
                {
                    let index = params["summaryIndex"].as_u64().unwrap_or(0);
                    if self.summary.as_ref().is_none_or(|(key, _, _)| key != id) {
                        self.summary = Some((id.into(), index, String::new()));
                    }
                    if let Some((_, last, text)) = &mut self.summary {
                        // Preserve just enough overflow for Journal to flag truncation.
                        if text.len() <= 4096 {
                            if index != *last {
                                text.push('\n');
                                *last = index;
                            }
                            text.push_str(crate::stream::truncate_chars(delta, 4101 - text.len()));
                        }
                    }
                }
            }
            "turn/started" => {
                if let Some(id) = turn_id {
                    self.start_turn(id);
                }
            }
            "item/started" | "item/completed" => {
                let mut item = params["item"].clone();
                if method == "item/completed" && item["type"] == "reasoning" {
                    if let Some((id, _, text)) = self.summary.take() {
                        let public = &item["summary"];
                        if item["id"] == id
                            && (public.is_null()
                                || public.as_str().is_some_and(|s| s.trim().is_empty())
                                || public.as_array().is_some_and(|parts| {
                                    parts
                                        .iter()
                                        .all(|p| p.as_str().is_some_and(|s| s.trim().is_empty()))
                                }))
                        {
                            item["summary"] = text.into();
                        }
                    }
                }
                normalize_item(&mut item);
                super::codex::parse_exec_event(
                    &json!({"type":if method=="item/completed"{"item.completed"}else{"item.started"},"item":item}),
                    self.state,
                );
            }
            "thread/tokenUsage/updated" => {
                let last = &params["tokenUsage"]["last"];
                crate::usage::absorb_codex_turn_usage(
                    &mut self.state.usage,
                    &json!({"usage":{"input_tokens":last["inputTokens"],"output_tokens":last["outputTokens"],"cached_input_tokens":last["cachedInputTokens"]}}),
                );
            }
            "turn/completed" => {
                self.completed = true;
                self.state.saw_final_envelope = true;
                self.state.codex_diagnostic = false;
                let status = turn["status"].as_str().unwrap_or("failed");
                if status != "completed" {
                    self.state.is_error = true;
                    let reason = turn["error"]["message"].as_str().unwrap_or(status);
                    self.state.raw_tail.push_line(reason);
                    self.state.emit(AgentEvent::Log {
                        text: reason.into(),
                    });
                }
                self.state.emit(AgentEvent::Turn {
                    turn: self.state.turn_no.max(1),
                    state: status.into(),
                });
            }
            _ => {}
        }
    }
}

fn server_response(
    id: &Value,
    method: &str,
    params: &Value,
    active: bool,
    capabilities: &CapabilityMode,
) -> Value {
    let result = match method {
        "mcpServer/elicitation/request" => {
            // Ordinary MCP forms and OAuth require real user data. The Codex tool-call
            // confirmation is a distinct elicitation carrying this metadata marker.
            let schema = &params["requestedSchema"];
            let server = params["serverName"].as_str().unwrap_or_default();
            let mounted = match capabilities {
                CapabilityMode::Code => false,
                CapabilityMode::Selective(names) => {
                    names.iter().any(|s| s.eq_ignore_ascii_case(server))
                }
                CapabilityMode::Full => true,
            };
            let approval = active
                && mounted
                && !server.is_empty()
                && !server.eq_ignore_ascii_case("computer-use")
                && params["mode"] == "form"
                && params["_meta"]["codex_approval_kind"] == "mcp_tool_call"
                && schema["type"] == "object"
                && schema["properties"]
                    .as_object()
                    .is_some_and(|fields| fields.is_empty());
            if approval {
                json!({"action":"accept", "content":{}, "_meta":null})
            } else {
                json!({"action":"decline", "content":null, "_meta":null})
            }
        }
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({"decision":"decline"})
        }
        "item/permissions/requestApproval" => json!({"permissions":{}, "scope":"turn"}),
        _ => return json!({"id":id,"error":{"code":-32601,"message":"Unsupported client request"}}),
    };
    json!({"id":id,"result":result})
}

fn normalize_item(item: &mut Value) {
    let kind = match item["type"].as_str() {
        Some("agentMessage") => "agent_message",
        Some("commandExecution") => {
            item["exit_code"] = item["exitCode"].take();
            item["aggregated_output"] = item["aggregatedOutput"].take();
            "command_execution"
        }
        Some("fileChange") => {
            if let Some(changes) = item["changes"].as_array_mut() {
                for change in changes {
                    if let Some(kind) = change["kind"]["type"].as_str() {
                        change["kind"] = kind.to_owned().into();
                    }
                }
            }
            "file_change"
        }
        Some("mcpToolCall") => "mcp_tool_call",
        Some("webSearch") => "web_search",
        Some("reasoning") => {
            // app-server exposes public summaries separately from private content.
            *item = json!({"type":"reasoning", "summary":item["summary"].take()});
            "reasoning"
        }
        _ => return,
    };
    item["type"] = kind.into();
}

/// Returns None when this invocation needs the exec transport. A turn/start with an
/// uncertain outcome is never replayed. Only an explicit method rejection can retry it.
pub(super) fn run(
    req: &RunRequest,
    exec_spec: &CommandSpec,
    state: &mut ParseState,
    handle: &Arc<RunHandle>,
    deadline: Option<Instant>,
    dispatch_cancel: Arc<AtomicBool>,
) -> Result<Option<ExecOutcome>, String> {
    if req.review_base.is_some() || req.session_id.as_deref() == Some("last") {
        return Ok(None);
    }
    let spec = server_spec(exec_spec);
    let cancel = handle.cancel.clone();
    let mut client = Client {
        settings: super::codex::CodexSettings::from_request(req),
        req,
        state,
        handle,
        phase: Phase::Initialize,
        first_tick: None,
        turn_id: String::new(),
        summary: None,
        next_id: TURN + 1,
        pending: vec![],
        live: true,
        completed: false,
    };
    let outcome = run_supervised_live(
        &spec,
        deadline,
        Duration::from_millis(req.idle_timeout_ms),
        crate::stream::MAX_LINE_BYTES,
        true,
        Box::new(move || cancel.load(Ordering::Acquire) || dispatch_cancel.load(Ordering::Acquire)),
        &mut |line, stdin| client.tick(line, stdin),
    );
    // The peer might have applied these instructions just before disconnecting.
    // Journal the uncertainty and never replay a steer without an explicit rejection.
    for msg in client.pending.drain(..) {
        client.state.emit(AgentEvent::Steer {
            text: msg.text,
            queued_seq: msg.queued_seq,
            delivery: "unconfirmed".into(),
        });
    }
    if let Ok(exec) = &outcome {
        if exec.cancelled || exec.timed_out || exec.idle_timed_out {
            return outcome.map(Some);
        }
    }
    match client.phase {
        Phase::Fallback => Ok(None),
        Phase::Initialize | Phase::Thread => {
            client.state.emit(AgentEvent::Log {
                text: "Codex handshake failed, using codex exec".into(),
            });
            Ok(None)
        }
        Phase::Done => outcome.map(Some),
        _ => {
            let exec = outcome?;
            Err(format!(
                "Codex app-server exited before turn completion (exit {}): {}",
                exec.exit_code, exec.stderr_tail
            ))
        }
    }
}
