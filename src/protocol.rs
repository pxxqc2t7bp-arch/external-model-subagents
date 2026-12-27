//! Minimal MCP JSON-RPC 2.0 schemas, synchronized stdout writer, and active request cancellation map.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[inline(never)]
pub(crate) fn insert_field(fields: &mut serde_json::Map<String, Value>, key: &str, value: Value) {
    fields.insert(key.into(), value);
}

pub(crate) fn write_json(writer: &mut dyn Write, data: &Value) -> io::Result<()> {
    serde_json::to_writer(writer, data)?;
    Ok(())
}

pub(crate) fn read_json(bytes: &[u8]) -> io::Result<Value> {
    let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    Ok(serde_json::from_str(text)?)
}

/// Thread-safe JSON-RPC line emitter over `stdout`.
#[derive(Clone, Default)]
pub struct RpcWriter {
    lock: Arc<Mutex<()>>,
}

impl RpcWriter {
    pub fn send(&self, msg: &Value) {
        let Ok(mut line) = serde_json::to_string(msg) else {
            return;
        };
        line.push('\n');
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = io::stdout();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }

    pub fn send_result(&self, id: Value, result: Value) {
        self.send(&object!("jsonrpc": "2.0", "id": id, "result": result));
    }

    pub fn send_error(&self, id: Value, code: i32, message: &str) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }));
    }
}

/// Tracks in-flight JSON-RPC `tools/call` requests so `notifications/cancelled` or EOF aborts them.
#[derive(Clone, Default)]
pub struct ActiveRequests {
    inner: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

impl ActiveRequests {
    pub fn register(&self, req_key: String) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = self.inner.lock() {
            map.insert(req_key, Arc::clone(&flag));
        }
        flag
    }

    pub fn remove(&self, req_key: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(req_key);
        }
    }

    pub fn cancel_one(&self, req_key: &str) {
        if let Ok(map) = self.inner.lock() {
            if let Some(flag) = map.get(req_key) {
                flag.store(true, Ordering::Release);
            }
        }
    }

    pub fn cancel_all(&self) {
        if let Ok(map) = self.inner.lock() {
            for flag in map.values() {
                flag.store(true, Ordering::Release);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().map(|m| m.is_empty()).unwrap_or(true)
    }
}

pub fn id_to_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => format!("j:{other}"),
    }
}

pub const UI_URI: &str = "ui://ext-models/subagents.html";
pub const UI_MIME: &str = "text/html;profile=mcp-app";

/// Ultra-compact MCP tool definitions (`dispatch` + `status`) minimizing schema context tokens.
pub fn tools_schema() -> Value {
    serde_json::from_str(&crate::ui_assets::tools()).expect("static tools schema")
}
pub(crate) fn ade_status_view(args: &Value) -> bool {
    matches!(
        args["view"].as_str(),
        Some("ade_map" | "ade_room" | "ade_plan")
    )
}

pub(crate) const RUN_VIEW_URI: &str = "ui://ext-models/run.html";
pub(crate) const RUN_VIEW_MIME: &str = "text/html;profile=mcp-app";

/// Add the view and its controls only for clients that negotiated MCP Apps.
pub(crate) fn tools_for_client(ui: bool) -> Value {
    let mut tools = tools_schema();
    #[cfg(unix)]
    if crate::a2a::enabled() {
        let properties = &mut tools[0]["inputSchema"]["properties"];
        let extra = json!({"binding":{"type":"string"},"wake":{"type":"string"},"backup":{"type":"string"},"context_id":{"type":"string"},"failover_ms":{"type":"integer"},"message_id":{"type":"string"}});
        for (key, value) in extra.as_object().unwrap() {
            properties[key] = value.clone();
        }
        properties["targets"]["items"]["properties"]["binding"] = json!({"type":"string"});
        let manage = &mut properties["manage_run"]["properties"];
        manage["action"]["enum"]
            .as_array_mut()
            .unwrap()
            .push(json!("reply"));
        manage["scope"] = json!({"enum":["a2a"]});
        manage["message_id"] = json!({"type":"string"});
        manage["question_id"] = json!({"type":"string"});
    }
    if ui {
        let tools = tools.as_array_mut().expect("tools schema is an array");
        tools[1].as_object_mut().unwrap().remove("_meta");
        tools[0]["_meta"] = json!({ "ui": { "resourceUri": RUN_VIEW_URI } });
        let controls: Vec<Value> =
            serde_json::from_str(&crate::ui_assets::app_tools()).expect("static app tools schema");
        tools.extend(controls);
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_poll_preserves_a_dispatch_with_a_different_id_type() {
        let active = ActiveRequests::default();
        let dispatch = active.register(id_to_key(&json!(1)));
        let poll = active.register(id_to_key(&json!("1")));
        active.cancel_one(&id_to_key(&json!("1")));
        assert!(poll.load(Ordering::Acquire));
        assert!(!dispatch.load(Ordering::Acquire));
    }
}
