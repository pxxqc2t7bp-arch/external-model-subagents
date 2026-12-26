//! The orchestrator uses the same queues, cancellation flags and journals as
//! the app, including for CLI workers owned by a separate process.
use crate::{control, events, harness::recovery, mcp_server::app_tools, runs, stream};
use serde_json::{json, Value};
use std::{
    io::{Read, Seek, SeekFrom},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PAGE_BYTES: usize = 12 * 1024;

fn number(args: &Value, key: &str) -> Result<Option<u64>, String> {
    args.get(key)
        .map(|v| {
            v.as_u64()
                .ok_or_else(|| format!("{key} must be a nonnegative integer"))
        })
        .transpose()
}

fn list() -> Value {
    let mut active = control::list_active_runs();
    // A long temporary directory can prevent binding a Unix socket. Local
    // targets remain controllable through their in-memory handles.
    for handle in runs::registry().list() {
        if !active.iter().any(|r| r["call_id"] == handle.call_id) {
            active.push(control::summary(&handle));
        }
    }
    active.retain(|r| r["status"] == "running");
    active.sort_by_key(|r| std::cmp::Reverse(r["updated_ms"].as_u64()));
    let total = active.len();
    active.truncate(32);
    for r in &mut active {
        // Other conversations can share the hub. List identities and state only.
        if let Some(fields) = r.as_object_mut() {
            fields.remove("task");
        }
    }
    json!({"ok":true, "total":total, "runs":active})
}

fn snapshot(id: &str) -> Result<Value, String> {
    if let Some(run) = control::find_run(id) {
        return Ok(run);
    }
    let path = events::journal_path(id).map_err(|e| e.to_string())?;
    let run = events::read_disk_summary(&path).ok_or_else(|| format!("Unknown run: {id}"))?;
    Ok(
        json!({"call_id":id,"group_id":run.group_id,"label":run.label,"harness":run.harness,
        "model":run.model,"mode":run.mode,"transport":run.transport,"steering":run.steering,
        "status":crate::ui_server::disk_status(id,run.status.as_deref()), "seq":run.seq,
        "updated_ms":run.updated_ms,"duration_ms":run.duration_ms,"controllable":false}),
    )
}

// Keep the master's progress feed compact. The full reply is available via
// result. Never forward private reasoning, raw tool output or launch settings.
fn progress(mut e: Value) -> Option<Value> {
    if e["type"] == "thinking" {
        return None;
    }
    e.as_object_mut()?.retain(|k, _| {
        matches!(
            k.as_str(),
            "seq"
                | "type"
                | "t"
                | "turn"
                | "state"
                | "delivery"
                | "text"
                | "steering"
                | "transport"
                | "kind"
                | "title"
                | "ok"
                | "path"
                | "change"
                | "session_id"
                | "duration_ms"
        )
    });
    for key in ["title", "text", "path"] {
        if let Some(s) = e[key].as_str().filter(|s| s.len() > 512) {
            e[key] = format!("{}…", stream::truncate_chars(s, 512)).into();
        }
    }
    Some(e)
}

fn inspect(id: &str, args: &Value, cancelled: &AtomicBool) -> Result<Value, String> {
    let after = number(args, "after")?;
    let wait = number(args, "wait_ms")?.unwrap_or(0);
    if wait > 15_000 || (wait > 0 && after.is_none()) {
        return Err("Use after with wait_ms between 0 and 15000".into());
    }
    let deadline = Instant::now() + Duration::from_millis(wait);
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("Progress poll cancelled".into());
        }
        let mut run = snapshot(id)?;
        let latest = run["seq"].as_u64().unwrap_or_default();
        let cursor = after.unwrap_or_else(|| latest.saturating_sub(8));
        if cursor > latest {
            return Err("after exceeds the current run cursor".into());
        }
        let stopped = run["status"] != "running";
        let remaining = deadline.saturating_duration_since(Instant::now());
        if latest > cursor || stopped || remaining.is_zero() {
            let (page, seq) = if latest > cursor {
                events::read_events(id, cursor, 16, 136 * 1024).map_err(|e| e.to_string())?
            } else {
                (Vec::new(), cursor)
            };
            let events: Vec<_> = page.into_iter().filter_map(progress).collect();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            if let Some(updated) = run["updated_ms"].as_u64() {
                run["since_event_ms"] = now.saturating_sub(updated).into();
            }
            return Ok(
                json!({"ok":true, "run":run,"events":events,"seq":seq,"more":seq<latest,
                "done":stopped && seq>=latest}),
            );
        }
        thread::sleep(remaining.min(Duration::from_millis(250)));
    }
}

fn result(id: &str, args: &Value) -> Result<Value, String> {
    let offset = number(args, "offset")?.unwrap_or_default();
    let full = match args.get("full") {
        None => false,
        Some(Value::Bool(full)) => *full,
        Some(_) => return Err("full must be a boolean".into()),
    };
    let path = events::journal_path(id).map_err(|e| e.to_string())?;
    let run = events::read_disk_summary(&path).ok_or_else(|| format!("Unknown run: {id}"))?;
    let status = run
        .status
        .as_deref()
        .filter(|s| *s != "running")
        .ok_or("No terminal result yet. Inspect progress first.")?;
    let report = path.with_file_name(format!("{id}.report"));
    let (mut file, source) = if !full && report.is_file() {
        (
            stream::patch_file(&report).map_err(|e| e.to_string())?,
            "report",
        )
    } else {
        let artifact = stream::handoff_path(path.parent().unwrap(), id)?
            .ok_or("No saved result. Inspect the last events for the failure reason.")?;
        (
            stream::patch_file(&artifact).map_err(|e| e.to_string())?,
            "artifact",
        )
    };
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if offset > size {
        return Err("offset exceeds result length".into());
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let mut bytes = vec![];
    file.take(PAGE_BYTES as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(e) if e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()
        }
        Err(_) => return Err("Use next_offset at a UTF-8 boundary".into()),
    };
    let end = offset + text.len() as u64;
    let can_resume = matches!(status, "timeout" | "failed")
        && run.continuation.is_some()
        && run
            .session_id
            .as_ref()
            .is_some_and(|sid| !path.with_file_name(format!("{id}-{sid}.resumed")).exists());
    Ok(
        json!({"ok":true,"call_id":id,"status":status,"session_id":run.session_id,"can_resume":can_resume,
        "source":source,"text":text,"next_offset":(end<size).then_some(end)}),
    )
}

fn send(id: &str, action: &str, args: &Value) -> Result<Value, String> {
    let mut request = json!({"op":action,"call_id":id});
    if action == "steer" {
        let text = args["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("steer requires nonempty text")?;
        if text.len() > 8192 {
            return Err("steer text exceeds 8192 bytes".into());
        }
        request["text"] = text.into();
        request["receipt"] = true.into();
    }
    // Never replay after a socket error. The owner may already have accepted it.
    let mut ack = if runs::registry().get(id).is_some() {
        if action == "steer" {
            app_tools::steer(&request)?
        } else {
            app_tools::cancel(&request)?
        }
    } else {
        control::forward_control(id, &request).map_err(|e| {
            format!("Cannot confirm {action} for {id}: {e}. Inspect before retrying.")
        })?
    };
    if ack["ok"] != true {
        return Err(ack["reason"].as_str().unwrap_or("Control rejected").into());
    }
    ack["call_id"] = id.into();
    if action == "cancel" {
        ack["cancellation_requested"] = true.into();
    }
    Ok(ack)
}

pub fn manage(args: &Value, cancelled: &AtomicBool) -> Result<Value, String> {
    crate::sandbox::check_depth().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    if args["scope"] == "a2a"
        || args["call_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("a2a-"))
    {
        return crate::a2a::request("manage", args);
    }
    let action = args["action"].as_str().ok_or("action is required")?;
    for key in args.as_object().unwrap().keys() {
        let valid = match key.as_str() {
            "action" => true,
            "call_id" => action != "list",
            "text" => action == "steer",
            "after" | "wait_ms" => action == "inspect",
            "offset" | "full" => action == "result",
            _ => false,
        };
        if !valid {
            return Err(format!("Unexpected {key} for {action}"));
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Err("Request cancelled".into());
    }
    if action == "list" {
        return Ok(list());
    }
    let id = args["call_id"]
        .as_str()
        .filter(|id| id.len() <= 48 && control::parse_call_pid(id).is_some())
        .ok_or("A target call_id such as c1234_1 is required")?;
    match action {
        "inspect" => inspect(id, args, cancelled),
        "result" => result(id, args),
        "steer" | "cancel" => send(id, action, args),
        "resume" => recovery::launch(id),
        _ => Err("Unknown manage_run action".into()),
    }
}
