//! Codex continuation is a new turn in a confirmed native thread. Never replay
//! a submitted prompt, tool request, handoff, or an unacknowledged steer.
use super::{
    native_session, CapabilityMode, ParseState, Prepared, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::{
    events::{self, AgentEvent},
    sandbox::ExecOutcome,
    stream,
};
use serde_json::{json, Value};
use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, sync::mpsc, thread, time::Instant};

pub(super) const CONTINUE: &str = "Continue the interrupted task in this session. Preserve the original constraints, use the evidence already collected and finish the remaining work. Do not repeat completed actions. If the result is already complete, return it.";

fn eligible(req: &RunRequest, state: &ParseState) -> bool {
    req.mode == WorkMode::Plan
        && req.capabilities == CapabilityMode::Code
        && req.keep_session
        && !req.worktree
        && req.review_base.is_none()
        && !state.unsafe_to_continue
        && state.turn_no > 0
        && state.session_id.as_deref().is_some_and(|sid| {
            native_session("codex", sid).is_some()
                && req
                    .session_id
                    .as_deref()
                    .is_none_or(|original| original == sid || original == "last")
        })
}

pub(super) fn can_retry(
    prep: &Prepared<'_>,
    exec: &ExecOutcome,
    turns_before: u32,
    limit: u8,
    deadline: Option<Instant>,
) -> bool {
    let state = &prep.recording.state;
    exec.idle_timed_out
        && !exec.timed_out
        && !exec.cancelled
        && exec.stdin_error.is_none()
        && !state.is_error
        && !state.saw_final_envelope
        && state.auto_resumes < limit
        && state.turn_no > turns_before
        && deadline.is_none_or(|d| Instant::now() < d)
        && prep
            .recording
            .handle
            .steer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .is_empty()
        && prep.route.harness == "codex"
        && eligible(&prep.req, state)
}

// The private journal outlives a CLI worker. Save only the settings needed for a
// user-initiated continuation, never a command line, original prompt or secret.
fn settings(req: &RunRequest, state: &ParseState) -> Option<Value> {
    if !eligible(req, state) || (state.saw_final_envelope && !state.is_error) {
        return None;
    }
    let cwd = req.cwd.canonicalize().ok()?;
    let rules = match req.project_rules {
        ProjectRulesMode::Smart => "smart",
        ProjectRulesMode::On => "on",
        ProjectRulesMode::Off => "off",
    };
    let value = json!({
        "cwd":cwd.to_str()?, "session_id":state.session_id, "model":req.model,
        "provider":req.provider, "service_tier":req.service_tier, "effort":req.effort,
        "project_rules":rules, "timeout_ms":req.timeout_ms, "idle_timeout_ms":req.idle_timeout_ms
    });
    (value.to_string().len() <= 8192).then_some(value)
}

pub(super) fn publish(
    harness: &str,
    req: &RunRequest,
    state: &mut ParseState,
    failed: bool,
) -> Option<String> {
    if !req.keep_session || (failed && harness == "codex" && state.turn_no == 0) {
        return None;
    }
    let sid = state.session_id.as_deref()?;
    let mut event = native_session(harness, sid)?;
    let mut hint = None;
    if failed {
        if let AgentEvent::Session { continuation, .. } = &mut event {
            if harness == "codex" {
                *continuation = settings(req, state);
            }
            hint = Some(if continuation.is_some() {
                format!("Resume this target only with --session {sid} (MCP session_id={sid}) in the same cwd with the same settings. Continue from saved progress. Do not resend the original task.")
            } else {
                format!("Check completed actions and any patch before continuing. If safe, use --session {sid} in the original workspace. Do not replay the original task.")
            });
        }
    }
    state.emit(event);
    hint
}

// Both UIs pass only the call ID. Rebuild an allowlisted read-only request
// from the terminal journal rather than accepting execution options over HTTP.
pub(crate) fn launch(id: &str) -> Result<Value, String> {
    if id.len() > 48 || crate::control::parse_call_pid(id).is_none() {
        return Err("Invalid call ID".into());
    }
    let path = events::journal_path(id).map_err(|e| e.to_string())?;
    let run = events::read_disk_summary(&path).ok_or("Run unavailable")?;
    if run.harness != "codex"
        || run.mode != "plan"
        || !matches!(run.status.as_deref(), Some("timeout" | "failed"))
    {
        return Err("Only stopped read-only Codex tasks can continue here".into());
    }
    let saved = run.continuation.ok_or("No confirmed session to continue")?;
    let sid = saved["session_id"]
        .as_str()
        .filter(|s| native_session("codex", s).is_some())
        .ok_or("Invalid session ID")?;
    let cwd = saved["cwd"]
        .as_str()
        .map(std::path::Path::new)
        .filter(|p| p.is_absolute() && p.is_dir())
        .ok_or("Original workspace unavailable")?;
    let mut args = json!({"harness":"codex","mode":"plan","capabilities":"code",
        "session_id":sid,"cwd":cwd,"prompt":CONTINUE,"max_auto_resumes":0});
    for key in [
        "model",
        "provider",
        "effort",
        "service_tier",
        "project_rules",
        "timeout_ms",
        "idle_timeout_ms",
    ] {
        if !saved[key].is_null() {
            args[key] = saved[key].clone();
        }
    }
    let guard = crate::mcp_server::try_admit_dispatch(&args)?;
    // Atomic across the MCP process, the sidecar and multiple browser tabs.
    let claim = stream::artifact_dir()
        .map_err(|e| e.to_string())?
        .join(format!("{id}-{sid}.resumed"));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&claim)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "This run has already been resumed".to_string()
            } else {
                e.to_string()
            }
        })?;
    let (tx, rx) = mpsc::channel();
    let launched = thread::Builder::new()
        .name("ext-resume".into())
        .stack_size(crate::control::THREAD_STACK)
        .spawn(move || {
            let _guard = guard;
            let (_, report) = super::dispatch(&args, Default::default(), Some(tx.clone()));
            let _ = tx.send(Err(report));
        });
    if let Err(e) = launched {
        let _ = std::fs::remove_file(claim);
        return Err(e.to_string());
    }
    match rx.recv().map_err(|_| "Continuation worker stopped")? {
        Ok(call_id) => Ok(json!({"ok":true,"call_id":call_id})),
        Err(reason) => {
            let _ = std::fs::remove_file(claim);
            Err(reason)
        }
    }
}
