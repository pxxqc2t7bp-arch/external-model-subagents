//! Stdio JSON-RPC 2.0 loop (`0.0%` idle CPU, compact 256 KiB worker threads, progress heartbeats,
//! and automatic child process-group cleanup on cancellation or `stdin` EOF).

pub(crate) mod app_tools;
use crate::error::record_worker_panic;
use crate::harness::{
    build_status_report_with_options, execute_dispatch_with_progress, ProgressState,
};
use crate::protocol::{
    id_to_key, tools_for_client, ActiveRequests, RpcWriter, RUN_VIEW_MIME, RUN_VIEW_URI, UI_MIME,
    UI_URI,
};
use crate::stream::read_bounded_line;
use serde_json::{json, Value};
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const MAX_RPC_LINE_BYTES: usize = 512 * 1024;
const WORKER_STACK: usize = 256 * 1024;

const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// Forces the run view on (`1`/`on`/`true`) or off (`0`/`off`/`false`).
const UI_ENV: &str = "EXT_MODELS_MCP_UI";
/// Hosts that render MCP Apps without declaring the extension at initialize.
const UI_HOSTS: &[&str] = &["antigravity"];

fn negotiate_ui(params: &Value, forced: Option<&str>) -> bool {
    match forced.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "on" | "true") => return true,
        Some("0" | "off" | "false") => return false,
        _ => {}
    }
    let declared = ["capabilities", "clientCapabilities"]
        .iter()
        .any(|key| params[*key]["extensions"].get(UI_EXTENSION).is_some());
    let client = params["clientInfo"]["name"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    declared || UI_HOSTS.iter().any(|host| client.contains(host))
}

pub fn serve_stdio() -> i32 {
    let _control = match crate::control::start_server() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("control socket: {e}");
            return 1;
        }
    };
    let mut ui = false;
    let writer = RpcWriter::default();
    let active = ActiveRequests::default();

    let stdin = io::stdin();
    let mut reader = BufReader::with_capacity(8192, stdin.lock());
    let mut scratch = Vec::with_capacity(4096);

    while let Ok(Some((line, truncated))) =
        read_bounded_line(&mut reader, &mut scratch, MAX_RPC_LINE_BYTES)
    {
        if truncated {
            writer.send_error(Value::Null, -32600, "request exceeds maximum line length");
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        handle_message(msg, &writer, &active, &mut ui);
    }

    // Host closed stdin: abort all running child process groups so zero orphans remain.
    // Wait long enough (> 2s) for `terminate_process_group` SIGTERM -> SIGKILL escalation.
    active.cancel_all();
    for _ in 0..40 {
        if active.is_empty() && ACTIVE_DISPATCHES.load(Ordering::Acquire) == 0 {
            break;
        }
        for run in crate::runs::registry().list() {
            run.cancel.store(true, Ordering::Release);
        }
        thread::sleep(Duration::from_millis(80));
    }
    0
}

fn handle_message(mut msg: Value, writer: &RpcWriter, active: &ActiveRequests, ui: &mut bool) {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id_opt = msg.get("id").cloned();

    match method {
        "initialize" => {
            if let Some(id) = id_opt {
                *ui = negotiate_ui(&msg["params"], std::env::var(UI_ENV).ok().as_deref());
                crate::observation::initialize(&msg["params"], *ui);
                let proto = msg
                    .get("params")
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                writer.send_result(
                    id,
                    json!({
                        "protocolVersion": proto,
                        "capabilities": { "tools": {}, "resources": {} },
                        "serverInfo": {
                            "name": "ext-models-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }),
                );
            }
        }
        "notifications/initialized" => {}
        "notifications/cancelled" => {
            if let Some(req_id) = msg.get("params").and_then(|p| p.get("requestId")) {
                active.cancel_one(&id_to_key(req_id));
            }
        }
        "ping" => {
            if let Some(id) = id_opt {
                writer.send_result(id, json!({}));
            }
        }
        "resources/list" if *ui => {
            if let Some(id) = id_opt {
                writer.send_result(id,json!({"resources":[{"uri":RUN_VIEW_URI,"name":"Subagent run view","mimeType":RUN_VIEW_MIME}]}));
            }
        }
        "resources/read" if *ui && msg["params"]["uri"] == RUN_VIEW_URI => {
            if let Some(id) = id_opt {
                writer.send_result(id,json!({"contents":[{"uri":RUN_VIEW_URI,"mimeType":RUN_VIEW_MIME,"text":crate::ui_assets::run(),"_meta":{"ui":{"csp":{"connectDomains":[],"resourceDomains":[]}}}}]}));
            }
        }
        "resources/list" => {
            if let Some(id) = id_opt {
                writer.send_result(id,json!({"resources":[{"uri":UI_URI,"name":"Subagents","description":"Native conversation-style view for external model subagents and swarms","mimeType":UI_MIME,"_meta":{"ui":{"prefersBorder":false}}}]}));
            }
        }
        "resources/read" => {
            if let Some(id) = id_opt {
                if msg["params"]["uri"] == UI_URI {
                    writer.send_result(id,json!({"contents":[{"uri":UI_URI,"mimeType":UI_MIME,"text":crate::ui_assets::subagents()}]}));
                } else {
                    writer.send_error(id, -32602, "Unknown resource URI");
                }
            }
        }
        "tools/list" => {
            if let Some(id) = id_opt {
                writer.send_result(id, json!({ "tools": tools_for_client(*ui) }));
            }
        }
        "tools/call" => {
            let Some(id) = id_opt else {
                return;
            };
            spawn_tool_call(
                id,
                msg.get_mut("params")
                    .map(Value::take)
                    .unwrap_or(Value::Null),
                writer,
                active,
                *ui,
            );
        }
        _ => {
            if let Some(id) = id_opt {
                writer.send_error(id, -32601, &format!("Method not found: {method}"));
            }
        }
    }
}

const MAX_DISPATCH_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

static ACTIVE_DISPATCHES: AtomicUsize = AtomicUsize::new(0);

fn max_queued_dispatches(child: bool) -> usize {
    std::env::var("EXT_MODELS_MAX_QUEUED_DISPATCHES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(if child { 256 } else { 16 })
        .clamp(1, 512)
}

pub(crate) struct DispatchAdmissionGuard;

impl Drop for DispatchAdmissionGuard {
    fn drop(&mut self) {
        ACTIVE_DISPATCHES.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn try_admit_dispatch(args: &Value) -> Result<DispatchAdmissionGuard, String> {
    admit(args, false)
}
#[cfg(unix)]
pub(crate) fn admit_child(args: &Value) -> Result<DispatchAdmissionGuard, String> {
    admit(args, true)
}
fn admit(args: &Value, child: bool) -> Result<DispatchAdmissionGuard, String> {
    let payload_bytes = args.to_string().len();
    if payload_bytes > MAX_DISPATCH_PAYLOAD_BYTES {
        return Err(format!(
            "busy: dispatch arguments exceed {} bytes limit ({payload_bytes} bytes)",
            MAX_DISPATCH_PAYLOAD_BYTES
        ));
    }
    let limit = max_queued_dispatches(child);
    let prev = ACTIVE_DISPATCHES.fetch_add(1, Ordering::AcqRel);
    if prev >= limit {
        ACTIVE_DISPATCHES.fetch_sub(1, Ordering::AcqRel);
        return Err(format!(
            "busy: {limit} dispatches already active/queued; retry after one completes"
        ));
    }
    Ok(DispatchAdmissionGuard)
}

fn spawn_tool_call(
    id: Value,
    mut params: Value,
    writer: &RpcWriter,
    active: &ActiveRequests,
    ui: bool,
) {
    let tool_name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut args = params
        .get_mut("arguments")
        .map(Value::take)
        .unwrap_or_else(|| json!({}));
    #[cfg(unix)]
    let broker = crate::a2a::requested(&args);
    #[cfg(not(unix))]
    let broker = false;
    if !broker
        && tool_name == "dispatch"
        && args.is_object()
        && args.get("manage_run").is_none()
        && args.get("ade").is_none()
        && args.get("background").is_none()
        && crate::observation::background(&args)
    {
        args["background"] = true.into();
    }
    if tool_name == "dispatch"
        && args.is_object()
        && args.get("manage_run").is_none()
        && args.get("ade").is_none()
    {
        args.as_object_mut().unwrap().remove("parent_call_id");
        if !broker {
            crate::delegation::configure(&mut args);
        }
        if let Some(parent) = params["_meta"]["parentCallId"]
            .as_str()
            .filter(|v| v.len() <= 128)
        {
            args["parent_call_id"] = parent.into();
        }
    }
    let progress_token = params
        .get("_meta")
        .and_then(|m| m.get("progressToken"))
        .cloned();

    let req_key = id_to_key(&id);
    let req_key_err = req_key.clone();
    let id_worker = id.clone();
    let cancel_flag = active.register(req_key.clone());
    let writer_c = writer.clone();
    let active_c = active.clone();

    let res = thread::Builder::new()
        .name("ext-rpc-worker".into())
        .stack_size(WORKER_STACK)
        .spawn(move || {
            let progress_state = Arc::new(ProgressState::default());
            let hb_done = Arc::new((Mutex::new(false), Condvar::new()));
            let heartbeat = progress_token.map(|tok| {
                let w_hb = writer_c.clone();
                let done_hb = Arc::clone(&hb_done);
                let prog_hb = Arc::clone(&progress_state);
                thread::Builder::new()
                    .name("ext-progress".into())
                    .stack_size(WORKER_STACK)
                    .spawn(move || loop {
                        let (lock, wake) = &*done_hb;
                        let done = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let (done, _) = wake
                            .wait_timeout_while(done, Duration::from_secs(5), |d| !*d)
                            .unwrap_or_else(|e| e.into_inner());
                        if *done {
                            break;
                        }
                        drop(done);
                        w_hb.send(&json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": prog_hb.notification(&tok)
                        }));
                    })
            });

            let mut structured = None;
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match tool_name.as_str() {
                        tool if (tool == "dispatch" && args.get("ade").is_some())
                            || (tool == "status" && crate::protocol::ade_status_view(&args)) =>
                        {
                            let result = if tool == "dispatch" {
                                crate::ade::mcp_dispatch(&args)
                            } else {
                                crate::ade::mcp_status(&args)
                            };
                            let error = result.is_err();
                            let data = result.unwrap_or_else(|err| json!({"error":err.to_json()}));
                            let text = data.to_string();
                            structured = Some(data);
                            (error, text)
                        }
                        #[cfg(unix)]
                        "dispatch" if args.get("manage_run").is_none() && broker => {
                            let _guard = match try_admit_dispatch(&args) {
                                Ok(g) => g,
                                Err(e) => return (true, e),
                            };
                            match crate::a2a::request("dispatch", &args) {
                                Ok(data) => {
                                    let text = data.to_string();
                                    structured = Some(data);
                                    (false, text)
                                }
                                Err(e) => (true, e),
                            }
                        }
                        "dispatch"
                            if args.get("manage_run").is_none() && args["background"] != true =>
                        {
                            if args.get("background").is_some_and(|v| !v.is_boolean()) {
                                return (true, "background must be a boolean".into());
                            }
                            let _guard = match try_admit_dispatch(&args) {
                                Ok(g) => g,
                                Err(e) => return (true, e),
                            };
                            execute_dispatch_with_progress(&args, cancel_flag, Some(progress_state))
                        }
                        tool @ ("dispatch" | "manage_run" | "run_attach" | "run_events"
                        | "run_steer" | "run_cancel" | "run_resume")
                            if ui || matches!(tool, "dispatch" | "manage_run") =>
                        {
                            let data = match tool {
                                "dispatch" if args.get("manage_run").is_some() => {
                                    if args.as_object().is_none_or(|o| o.len() != 1) {
                                        Err("Use manage_run without dispatch arguments".into())
                                    } else {
                                        crate::management::manage(&args["manage_run"], &cancel_flag)
                                    }
                                }
                                "dispatch" => try_admit_dispatch(&args).and_then(|g| {
                                    crate::harness::launch_background(args, cancel_flag, g)
                                }),
                                "manage_run" => crate::management::manage(&args, &cancel_flag),
                                "run_resume" => {
                                    let id = args["call_id"].as_str().unwrap_or("");
                                    if crate::runs::registry().get(id).is_none() {
                                        Err("Unknown run".into())
                                    } else {
                                        crate::harness::recovery::launch(id)
                                    }
                                }
                                "run_attach" => app_tools::attach(&args),
                                "run_events" => app_tools::events(&args, &cancel_flag),
                                "run_steer" => app_tools::steer(&args),
                                _ => app_tools::cancel(&args),
                            };
                            let error = data.is_err();
                            let data =
                                data.unwrap_or_else(|reason| json!({"ok":false,"reason":reason}));
                            let text = data.to_string();
                            structured = Some(data);
                            (error, text)
                        }
                        "status" => {
                            let cwd = match Path::new(args["cwd"].as_str().unwrap_or("."))
                                .canonicalize()
                            {
                                Ok(path) => path,
                                Err(err) => return (true, format!("invalid status cwd: {err}")),
                            };
                            let explicit =
                                args.get("view").is_some() || args.get("turn_id").is_some();
                            match crate::turn::status(&args, &cwd) {
                                Ok((mut data, text)) => {
                                    crate::harness::catalog::add_cooldowns(&mut data);
                                    structured = Some(data);
                                    if explicit {
                                        return (false, text);
                                    }
                                }
                                Err(err) if explicit || args.get("since_rev").is_some() => {
                                    return (true, err.to_string())
                                }
                                Err(err) => eprintln!("{err}"),
                            }
                            let include_metrics = args
                                .get("include_metrics")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            (
                                false,
                                build_status_report_with_options(
                                    &cwd,
                                    args["probe_models"] == true,
                                    include_metrics,
                                ),
                            )
                        }
                        other => (true, format!("Unknown tool: {other}")),
                    }
                }));

            if let Some(handle) = heartbeat {
                let (lock, wake) = &*hb_done;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                wake.notify_one();
                match handle {
                    Ok(h) => {
                        if let Err(panic) = h.join() {
                            eprintln!("{}", record_worker_panic(&req_key, panic.as_ref()));
                        }
                    }
                    Err(e) => eprintln!("failed to start progress thread: {e}"),
                }
            }
            match outcome {
                Ok((is_err, text)) => {
                    let mut result =
                        json!({"content":[{"type":"text","text":text}],"isError":is_err});
                    if let Some(data) = structured {
                        result["structuredContent"] = data;
                    }
                    writer_c.send_result(id_worker, result);
                }
                Err(payload) => {
                    let err = record_worker_panic(&req_key, payload.as_ref());
                    writer_c.send_error(id_worker, -32603, &err.to_string());
                }
            }
            active_c.remove(&req_key);
        });

    if let Err(e) = res {
        writer.send_error(id, -32603, &format!("failed to spawn worker thread: {e}"));
        active.remove(&req_key_err);
    }
}
