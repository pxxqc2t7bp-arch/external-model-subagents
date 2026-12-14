//! Stdio JSON-RPC 2.0 loop with cancellable dispatch and transcript workers.

pub(crate) mod app_tools;

use crate::harness::{build_status_report, execute_dispatch};
use crate::protocol::{
    id_to_key, tools_for_client, ActiveRequests, RpcWriter, RUN_VIEW_MIME, RUN_VIEW_URI,
};
use crate::sandbox::PROCESS_GROUP_GRACE;
use crate::stream::read_bounded_line;
use serde_json::{json, Value};
use std::io::{self, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_RPC_LINE_BYTES: usize = 512 * 1024;
const WORKER_STACK: usize = 256 * 1024;
const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// Forces the run view on (`1`/`on`/`true`) or off (`0`/`off`/`false`).
const UI_ENV: &str = "EXT_MODELS_MCP_UI";
/// Hosts that render MCP Apps without declaring the extension at initialize.
const UI_HOSTS: &[&str] = &["antigravity"];

#[derive(Default)]
struct ClientCaps {
    ui: AtomicBool,
}

impl ClientCaps {
    fn initialize(&self, params: &Value) {
        let ui = negotiate_ui(params, std::env::var(UI_ENV).ok().as_deref());
        let client = &params["clientInfo"];
        eprintln!(
            "ext-models-mcp: client {} {} -> run view {}",
            client["name"].as_str().unwrap_or("?"),
            client["version"].as_str().unwrap_or("?"),
            if ui { "on" } else { "off" }
        );
        self.ui.store(ui, Ordering::Relaxed);
    }

    fn ui(&self) -> bool {
        self.ui.load(Ordering::Relaxed)
    }
}

/// Decide whether this client gets the run view and its app-only tools.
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

struct ToolCtx {
    writer: RpcWriter,
    active: ActiveRequests,
    caps: &'static ClientCaps,
}

/// Serve one MCP session until the host closes stdin.
pub fn serve_stdio() -> i32 {
    let _ctl = crate::control::start_server();
    static CAPS: OnceLock<ClientCaps> = OnceLock::new();
    let ctx = ToolCtx {
        writer: RpcWriter::default(),
        active: ActiveRequests::default(),
        caps: CAPS.get_or_init(ClientCaps::default),
    };

    let stdin = io::stdin();
    let mut reader = BufReader::with_capacity(8192, stdin.lock());
    let mut scratch = Vec::with_capacity(4096);

    while let Ok(Some((line, _))) = read_bounded_line(&mut reader, &mut scratch, MAX_RPC_LINE_BYTES)
    {
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        handle_message(msg, &ctx);
    }

    // Host closed stdin. Cancel live workers while their supervisors can still run.
    ctx.active.cancel_all();
    // Allow a watchdog tick before TERM and time to drain output after KILL.
    let deadline = Instant::now() + PROCESS_GROUP_GRACE + Duration::from_secs(1);
    while (!ctx.active.is_empty() || ACTIVE_DISPATCHES.load(Ordering::Acquire) != 0)
        && Instant::now() < deadline
    {
        // A UI continuation keeps running after its launch RPC has returned.
        for run in crate::runs::registry().list() {
            run.cancel.store(true, Ordering::Release);
        }
        thread::sleep(Duration::from_millis(40));
    }
    0
}

fn handle_message(msg: Value, ctx: &ToolCtx) {
    let method = msg["method"].as_str().unwrap_or("");
    let params = &msg["params"];
    if method == "notifications/cancelled" {
        if let Some(req_id) = params.get("requestId") {
            ctx.active.cancel_one(&id_to_key(req_id));
        }
        return;
    }
    let Some(id) = msg.get("id").cloned() else {
        return;
    };
    let writer = &ctx.writer;
    match method {
        "initialize" => {
            ctx.caps.initialize(params);
            writer.send_result(
                id,
                json!({
                    "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                    "capabilities": { "tools": {}, "resources": {} },
                    "serverInfo": { "name": "ext-models-mcp", "version": env!("CARGO_PKG_VERSION") }
                }),
            );
        }
        "notifications/initialized" => {}
        "ping" => writer.send_result(id, json!({})),
        "tools/list" => {
            writer.send_result(id, json!({ "tools": tools_for_client(ctx.caps.ui()) }));
        }
        "resources/list" => writer.send_result(
            id,
            json!({ "resources": [{
                "uri": RUN_VIEW_URI, "name": "Subagent run view", "mimeType": RUN_VIEW_MIME
            }] }),
        ),
        "resources/read" => match params["uri"].as_str() {
            Some(RUN_VIEW_URI) => writer.send_result(
                id,
                json!({ "contents": [{
                "uri": RUN_VIEW_URI, "mimeType": RUN_VIEW_MIME,
                "text": include_str!("../ui/run.html"),
                "_meta": { "ui": { "csp": { "connectDomains": [], "resourceDomains": [] } } }
            }] }),
            ),
            Some(_) => writer.send_error(id, -32002, "Resource not found"),
            None => writer.send_error(id, -32602, "Expected a resource URI"),
        },
        "tools/call" => spawn_tool_call(id, params, ctx),
        _ => writer.send_error(id, -32601, &format!("Method not found: {method}")),
    }
}

const MAX_DISPATCH_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

static ACTIVE_DISPATCHES: AtomicUsize = AtomicUsize::new(0);

fn max_queued_dispatches() -> usize {
    std::env::var("EXT_MODELS_MAX_QUEUED_DISPATCHES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(16)
        .clamp(1, 64)
}

pub(crate) struct DispatchAdmissionGuard;

impl Drop for DispatchAdmissionGuard {
    fn drop(&mut self) {
        ACTIVE_DISPATCHES.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn try_admit_dispatch(args: &Value) -> Result<DispatchAdmissionGuard, String> {
    let payload_bytes = args.to_string().len();
    if payload_bytes > MAX_DISPATCH_PAYLOAD_BYTES {
        return Err(format!(
            "busy: dispatch arguments exceed {} bytes limit ({payload_bytes} bytes)",
            MAX_DISPATCH_PAYLOAD_BYTES
        ));
    }
    let limit = max_queued_dispatches();
    let prev = ACTIVE_DISPATCHES.fetch_add(1, Ordering::AcqRel);
    if prev >= limit {
        ACTIVE_DISPATCHES.fetch_sub(1, Ordering::AcqRel);
        return Err(format!(
            "busy: {limit} dispatches already active/queued; retry after one completes"
        ));
    }
    Ok(DispatchAdmissionGuard)
}

fn spawn_tool_call(id: Value, params: &Value, ctx: &ToolCtx) {
    let name = params["name"].as_str().unwrap_or("");
    let args = &params["arguments"];
    let token = || params["_meta"].get("progressToken").cloned();
    let ui = ctx.caps.ui();
    let result = match name {
        "dispatch" => {
            if args.get("background").is_some_and(|v| !v.is_boolean()) {
                ctx.writer
                    .send_result(id, text_result("background must be a boolean".into(), true));
                return;
            }
            let guard = match try_admit_dispatch(args) {
                Ok(g) => g,
                Err(msg) => {
                    ctx.writer.send_result(id, text_result(msg, true));
                    return;
                }
            };
            let args = args.clone();
            spawn_worker(id, ctx, token(), move |cancel| {
                if args["background"] == true {
                    return app_result(crate::harness::launch_background(args, cancel, guard));
                }
                let _guard = guard;
                let (is_error, text) = execute_dispatch(&args, cancel);
                text_result(text, is_error)
            });
            return;
        }
        "manage_run" => {
            let args = args.clone();
            spawn_worker(id, ctx, None, move |cancel| {
                app_result(crate::management::manage(&args, &cancel))
            });
            return;
        }
        "status" => {
            let cwd = args["cwd"]
                .as_str()
                .map(PathBuf::from)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            if args["probe_models"].as_bool() == Some(true) {
                spawn_worker(id, ctx, token(), move |_| {
                    text_result(build_status_report(&cwd, true), false)
                });
                return;
            }
            text_result(build_status_report(&cwd, false), false)
        }
        "run_events" if ui => {
            let args = args.clone();
            spawn_worker(id, ctx, None, move |cancel| {
                app_result(app_tools::events(&args, &cancel))
            });
            return;
        }
        "run_attach" if ui => app_result(app_tools::attach(args)),
        "run_resume" if ui => {
            let call_id = args["call_id"].as_str().unwrap_or_default().to_owned();
            spawn_worker(id, ctx, None, move |_| {
                if crate::runs::registry().get(&call_id).is_none() {
                    return app_result(Err("Unknown run".into()));
                }
                app_result(crate::harness::recovery::launch(&call_id))
            });
            return;
        }
        "run_steer" if ui => app_result(app_tools::steer(args)),
        "run_cancel" if ui => app_result(app_tools::cancel(args)),
        _ => text_result(format!("Unknown tool: {name}"), true),
    };
    ctx.writer.send_result(id, result);
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn app_result(outcome: Result<Value, String>) -> Value {
    let failed = outcome.is_err();
    let data = outcome.unwrap_or_else(|reason| json!({ "ok": false, "reason": reason }));
    let mut result = json!({ "content": [{ "type": "text", "text": data.to_string() }] });
    result["structuredContent"] = data;
    if failed {
        result["isError"] = true.into();
    }
    result
}

fn spawn_worker(
    id: Value,
    ctx: &ToolCtx,
    progress_token: Option<Value>,
    work: impl FnOnce(Arc<AtomicBool>) -> Value + Send + 'static,
) {
    let key = id_to_key(&id);
    let cancel = ctx.active.register(key.clone());
    let writer = ctx.writer.clone();
    let active = ctx.active.clone();
    let worker_id = id.clone();
    let worker_key = key.clone();
    let res = thread::Builder::new()
        .name("ext-rpc-worker".into())
        .stack_size(WORKER_STACK)
        .spawn(move || {
            let done = Arc::new(AtomicBool::new(false));
            if let Some(token) = progress_token {
                spawn_heartbeat(writer.clone(), done.clone(), token);
            }
            let result = work(cancel);
            done.store(true, Ordering::Release);
            writer.send_result(worker_id, result);
            active.remove(&worker_key);
        });
    if let Err(e) = res {
        ctx.active.remove(&key);
        ctx.writer
            .send_error(id, -32603, &format!("failed to spawn worker thread: {e}"));
    }
}

fn spawn_heartbeat(writer: RpcWriter, done: Arc<AtomicBool>, token: Value) {
    let _ = thread::Builder::new()
        .name("ext-progress".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut step = 1u64;
            loop {
                thread::sleep(Duration::from_secs(15));
                if done.load(Ordering::Acquire) {
                    return;
                }
                writer.send(&json!({
                    "jsonrpc": "2.0", "method": "notifications/progress",
                    "params": { "progressToken": token, "progress": step }
                }));
                step += 1;
            }
        });
}
