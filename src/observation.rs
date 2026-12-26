//! Per-stdio-connection monitor. Never scans other journals or drives a broker.
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    env,
    io::{self, Read},
    sync::{Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use subagent_monitor::{
    policy::{Host, PanelGate, Presentation, WaitMode},
    Batch, Registration, Scope, Source,
};

static HOST: OnceLock<Host> = OnceLock::new();
static VIEW: OnceLock<Option<View>> = OnceLock::new();
static PANEL: Mutex<Panel> = Mutex::new(Panel {
    entries: VecDeque::new(),
    last_seen: None,
    focus: 0,
    preferred: String::new(),
});
const GRACE: u64 = 1800;

struct View {
    path: String,
    url: String,
}
struct Panel {
    entries: VecDeque<Entry>,
    last_seen: Option<Instant>,
    focus: u64,
    preferred: String,
}
struct Entry {
    scope: Scope,
    batch: Batch,
    gate: PanelGate,
    active: Vec<String>,
    broker: bool,
    budget: usize,
    incomplete: bool,
}

pub fn initialize(params: &Value, inline: bool) {
    if !params["clientInfo"]["name"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        return;
    }
    crate::delegation::initialize(params);
    let caps = &params["capabilities"]["experimental"]["subagentMonitor"];
    let desktop = cfg!(any(target_os = "macos", target_os = "linux"))
        && (cfg!(target_os = "macos")
            || env::var_os("DISPLAY").is_some()
            || env::var_os("WAYLAND_DISPLAY").is_some())
        && ["CI", "SSH_CONNECTION", "SSH_TTY"]
            .iter()
            .all(|k| env::var_os(k).is_none())
        && env::var("EXT_MODELS_MONITOR")
            .ok()
            .is_none_or(|v| v == "auto");
    let _ = HOST.set(Host {
        inline,
        desktop,
        tracks_to_completion: caps["tracksToCompletion"] == true,
        collects_results: caps["collectsResults"] == true,
    });
}

pub fn background(args: &Value) -> bool {
    HOST.get()
        .copied()
        .unwrap_or_default()
        .wait_mode(args["background"].as_bool())
        == WaitMode::Background
}

// Some harnesses put the entire shell command in title.
pub fn tool_title(event: &Value) -> String {
    let title = event["title"].as_str().unwrap_or_default();
    if !title.is_empty()
        && title.len() <= 80
        && title
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return crate::task_info::redact(title);
    }
    match event["kind"].as_str() {
        Some("command") => "执行命令",
        Some("file_edit") => "编辑文件",
        Some("web") => "网页查询",
        Some("mcp") => "MCP",
        Some("todo") => "任务列表",
        _ => "工具",
    }
    .into()
}

fn start_view() -> io::Result<View> {
    let listener = crate::ui_server::bind(0)?;
    let mut key = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
    let path = format!("/monitor/{:032x}", u128::from_le_bytes(key));
    let url = format!("http://{}{}", listener.local_addr()?, path);
    thread::Builder::new()
        .name("monitor-view".into())
        .spawn(move || {
            let _ = listener.serve_mode(true);
        })?;
    Ok(View { path, url })
}

impl Entry {
    fn new(group: &str, broker: bool) -> Option<Self> {
        let host = *HOST.get()?;
        if env::var("EXT_MODELS_MONITOR").as_deref() == Ok("off") {
            return None;
        }
        let scope = Scope {
            owner: "stdio".into(),
            dispatch_ref: group.into(),
            group_id: group.into(),
        };
        Some(Self {
            batch: Batch::new(scope.clone()).ok()?,
            scope,
            gate: PanelGate::new(host, group, 0, GRACE),
            active: Vec::new(),
            broker,
            budget: 192 * 1024,
            incomplete: false,
        })
    }
    fn add(&mut self, call: &str, harness: &str, label: &str, keep: bool, parent: Option<&str>) {
        let source = if self.broker {
            Source::Broker
        } else {
            Source::Local
        };
        if self
            .batch
            .register(
                &self.scope,
                Registration {
                    call_id: call,
                    harness,
                    label,
                    parent,
                    resumed_from: None,
                    persistent: keep,
                    source,
                },
            )
            .is_ok()
        {
            self.active.push(call.into());
        } else {
            self.incomplete = true;
        }
    }
    fn event(&mut self, call: &str, raw: &Value) {
        let kind = raw["type"].as_str().unwrap_or("");
        if self.broker
            && raw["controller"].as_str().is_some_and(|c| {
                c != env::var("EXT_MODELS_CONTROLLER").unwrap_or_else(|_| "local".into())
            })
        {
            self.incomplete = true;
            return;
        }
        let mut ev = json!({"seq":raw["seq"],"type":kind});
        for k in [
            "node_id",
            "parent_node_id",
            "attempt",
            "state",
            "t",
            "duration_ms",
            "id",
            "kind",
            "ok",
            "session_id",
            "public_label",
            "delivery",
            "status",
            "call_id",
            "group_id",
        ] {
            if let Some(v) = raw.get(k) {
                ev[k] = v.clone()
            }
        }
        let mut cost = if raw.get("node_id").is_some() { 256 } else { 0 };
        match kind {
            "session_available" => ev["type"] = "session".into(),
            "node_end" => ev["type"] = "status".into(),
            "monitor" => {
                let m = &raw["monitor"];
                if let Some(used) = m["context"]["used"].as_u64() {
                    ev["context_used"] = used.into();
                }
                if let Some(ttft) = m["task"]["ttft_ms"].as_u64() {
                    ev["ttft_ms"] = ttft.into();
                }
            }
            "node" => cost = 1500,
            "tool_call" | "tool_result" | "message" => {
                let field = match kind {
                    "tool_call" => "title",
                    "message" => "text",
                    _ => "summary",
                };
                if let Some(s) = raw[field].as_str() {
                    let safe = if field == "title" {
                        tool_title(raw)
                    } else {
                        crate::task_info::redact(s)
                    };
                    cost += safe.len().min(8192);
                    ev[if field == "title" {
                        "public_title"
                    } else {
                        "public_text"
                    }] = safe.into();
                }
                if kind != "message" {
                    cost += 500
                }
            }
            _ => {}
        }
        if self.broker && raw["status"] == "completed" {
            ev["type"] = "report_received".into();
            if let Some(text) = raw["text"].as_str().filter(|s| !s.trim().is_empty()) {
                let safe = crate::task_info::redact(text);
                cost = safe.len().min(8192);
                ev["public_text"] = safe.into();
            } else {
                ev["type"] = "status".into();
            }
        }
        if self.broker && raw["type"] == "progress" {
            if let Some(text) = raw["text"].as_str().filter(|s| s.len() <= 80) {
                ev["public_title"] = tool_title(&json!({"title":text})).into();
            }
        }
        if cost > self.budget || (cost > 0 && crate::alloc_cap::is_near_soft_limit()) {
            self.incomplete = true;
            ev = json!({"seq":raw["seq"],"type":"skipped"});
            if self.broker {
                ev["status"] = raw["status"].clone();
            }
        } else {
            self.budget -= cost
        }
        if self.batch.ingest(&self.scope, call, &ev).is_err() {
            self.incomplete = true;
            return;
        }
        if (!self.broker && kind == "status" && raw["state"] != "running")
            || matches!(
                raw["status"].as_str(),
                Some("completed" | "failed" | "canceled" | "cancelled" | "timeout" | "rejected")
            )
        {
            self.active.retain(|s| s != call);
        }
    }
}

pub fn registered(run: &crate::runs::RunHandle, keep: bool) {
    let Some(entry) = Entry::new(&run.turn_id, false) else {
        return;
    };
    let first = run.call_id.clone();
    let events = crate::events::read_events(&first, 0, 8, 32768).ok();
    let Ok(mut p) = PANEL.lock() else { return };
    // Explicit host receipts only. Never infer a relationship from a session or prompt.
    let parent = run.fingerprint["parent_call_id"].as_str().filter(|id| {
        p.entries
            .iter()
            .any(|e| e.batch.cursor(&e.scope, id).is_ok())
    });
    let linked = p.entries.iter().position(|e| {
        parent.is_some_and(|id| e.batch.cursor(&e.scope, id).is_ok())
            || e.scope.group_id == run.turn_id
    });
    let index = if let Some(i) = linked {
        i
    } else {
        if p.entries.len() >= 8 {
            let Some(index) = p.entries.iter().position(|e| e.active.is_empty()) else {
                eprintln!("monitor full, follow call {first}");
                return;
            };
            p.entries.remove(index);
        }

        p.entries.push_back(entry);
        p.entries.len() - 1
    };
    let e = &mut p.entries[index];
    e.add(&first, &run.harness, &run.label, keep, parent);
    if let Some((events, _)) = events {
        for mut ev in events {
            if ev["type"] == "started" && ev["group_id"] == run.turn_id {
                ev["group_id"] = e.scope.group_id.clone().into();
            }
            e.event(&first, &ev)
        }
    }
    if linked.is_some() {
        return;
    }
    let id = e.scope.group_id.clone();
    drop(p);
    let _ = thread::Builder::new()
        .name("monitor-gate".into())
        .spawn(move || {
            if HOST.get().is_some_and(|h| h.inline) {
                thread::sleep(Duration::from_millis(GRACE));
            }
            fallback(&id, &first)
        });
}

pub fn record(call: &str, ev: &Value) {
    if HOST.get().is_none() {
        return;
    }
    if let Ok(mut p) = PANEL.lock() {
        if let Some(e) = p
            .entries
            .iter_mut()
            .find(|e| !e.broker && e.active.iter().any(|c| c == call))
        {
            e.event(call, ev);
        }
    }
}

/// Only the root of a dedicated single-target dispatch requests this projection.
/// Keep child output and session identifiers out of the card summary.
pub(crate) fn descendants(group: &str, root: &str) -> Option<Vec<Value>> {
    let panel = PANEL.lock().ok()?;
    let entry = panel.entries.iter().find(|e| e.scope.group_id == group)?;
    let mut snapshot = entry.batch.snapshot(&entry.scope).ok()?;
    crate::sandbox::scheduler::annotate(&mut snapshot);
    let nodes = snapshot["nodes"].as_array()?;
    if nodes.first()?["id"] != root {
        return None;
    }
    Some(
        nodes
            .iter()
            .skip(1)
            .take(4096)
            .map(|n| {
                json!({
                    "depth":n["depth"],"harness":n["harness"],"status":n["status"],
                    "action":n["last_action"],"tools":n["tools"].as_array().map_or(0,Vec::len)
                })
            })
            .collect(),
    )
}

pub fn presented(id: &str, call: &str, seq: u64) {
    if let Ok(mut p) = PANEL.lock() {
        if let Some(e) = p.entries.iter_mut().find(|e| e.scope.group_id == id) {
            if e.batch.cursor(&e.scope, call).is_ok_and(|v| v >= seq) {
                e.gate.presented(id, seq);
            }
        }
    }
}

fn fallback(id: &str, call: &str) {
    let Ok(mut p) = PANEL.lock() else { return };
    let Some(e) = p.entries.iter_mut().find(|e| e.scope.group_id == id) else {
        return;
    };
    let Some(action) = e.gate.tick(GRACE, !e.active.is_empty()) else {
        return;
    };
    let watch = if e.broker {
        format!("manage_run inspect {call}")
    } else {
        format!("ext-models watch {call}")
    };
    eprintln!("monitor {id} · {watch}");
    let open = action == Presentation::OpenOrReuse;
    if !open && env::var("EXT_MODELS_MONITOR").as_deref() != Ok("link") {
        return;
    }
    let Some(view) = VIEW.get_or_init(|| start_view().ok()) else {
        return;
    };
    p.focus += 1;
    p.preferred = id.to_owned();
    let reuse = p
        .last_seen
        .is_some_and(|v| v.elapsed() < Duration::from_secs(5));
    p.last_seen = Some(Instant::now());
    drop(p);
    if !open && !reuse {
        eprintln!("monitor link {}", view.url);
    } else if !reuse {
        let cmd = if cfg!(target_os = "macos") {
            "/usr/bin/open"
        } else {
            "xdg-open"
        };
        let opened = std::process::Command::new(cmd)
            .arg(&view.url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status();
        if !opened.is_ok_and(|s| s.success()) {
            eprintln!("monitor unavailable · {watch}");
        }
    }
}

// Scoped server has no access to the global sidecar's list, control or file routes.
pub fn route(target: &str) -> Option<Option<Value>> {
    let view = VIEW.get()?.as_ref()?;
    if target == view.path {
        return Some(None);
    }
    let selection = target.strip_prefix(&view.path)?.strip_prefix("/data/")?;
    if crate::alloc_cap::is_near_soft_limit() {
        return Some(Some(json!({"busy":true})));
    }
    let mut p = PANEL.lock().ok()?;
    p.last_seen = Some(Instant::now());
    let groups: Vec<_> = p
        .entries
        .iter()
        .rev()
        .map(|e| e.scope.group_id.as_str())
        .collect();
    let e = if selection.is_empty() {
        p.entries
            .iter()
            .find(|e| e.scope.group_id == p.preferred)
            .or_else(|| p.entries.back())?
    } else {
        p.entries.iter().find(|v| v.scope.group_id == selection)?
    };
    let mut snapshot = e.batch.snapshot(&e.scope).ok()?;
    if !e.broker {
        crate::sandbox::scheduler::annotate(&mut snapshot);
    }
    if e.incomplete {
        snapshot["incomplete"] = true.into()
    }
    Some(Some(
        json!({"groups":groups,"batch":snapshot,"broker":e.broker,"focus":p.focus,"preferred":p.preferred}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_pages_do_not_finish_on_working_and_duplicate_delivery_is_idempotent() {
        let scope = Scope {
            owner: "test".into(),
            dispatch_ref: "one".into(),
            group_id: "a2a-1".into(),
        };
        let mut entry = Entry {
            batch: Batch::new(scope.clone()).unwrap(),
            scope: scope.clone(),
            gate: PanelGate::new(Host::default(), "a2a-1", 0, 0),
            active: vec![],
            broker: true,
            budget: 4096,
            incomplete: false,
        };
        let call = "a2a-1";
        entry.add(call, "claude", "worker", false, None);
        entry.event(
            call,
            &json!({"type":"status","seq":1,"status":"working","delivery":"sent"}),
        );
        entry.event(
            call,
            &json!({"type":"status","seq":1,"status":"working","delivery":"received"}),
        );
        assert_eq!(entry.active, [call]);
        let snapshot = entry.batch.snapshot(&scope).unwrap();
        assert_eq!(snapshot["nodes"][0]["delivery"], "received");
        entry.event(
            call,
            &json!({"type":"status","seq":2,"status":"completed","text":"result"}),
        );
        assert!(entry.active.is_empty());
        assert_eq!(
            entry.batch.snapshot(&scope).unwrap()["nodes"][0]["text"],
            "result"
        );
    }

    #[test]
    fn shell_input_never_becomes_a_display_title() {
        assert_eq!(
            tool_title(&json!({"kind":"command","title":"cat /private/file"})),
            "执行命令"
        );
        assert_eq!(
            tool_title(&json!({"kind":"command","title":"Bash"})),
            "Bash"
        );
    }
}
