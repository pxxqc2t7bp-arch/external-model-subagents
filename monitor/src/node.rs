use super::{identifier, Error, Registration, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const TOOL_LIMIT: usize = 256;
const OUTPUT_LIMIT: usize = 8192;

pub(super) fn state(v: &Value) -> Result<&'static str> {
    Ok(match v.as_str().ok_or(Error::Invalid)? {
        "submitted" | "queued" => "queued",
        "working" | "running" => "running",
        "input-required" => "input-required",
        "auth-required" => "auth-required",
        "canceled" | "cancelled" => "cancelled",
        "failed" => "failed",
        "timeout" | "idle_timeout" => "timeout",
        "completed" => "completed",
        "rejected" => "rejected",
        "unknown" => "unknown",
        _ => return Err(Error::Invalid),
    })
}

pub(super) fn delivery(v: &Value) -> Option<&'static str> {
    match v["delivery"].as_str()? {
        "sent" => Some("sent"),
        "received" => Some("received"),
        "processing" => Some("processing"),
        "unconfirmed" => Some("unconfirmed"),
        "awaiting_pickup" => Some("awaiting_pickup"),
        _ => None,
    }
}

// Only caller-approved presentation fields cross this boundary. Never fall
// back to arbitrary command, payload, raw answer or private reasoning fields.
fn display(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(max)
        .collect()
}

#[derive(Default)]
struct Tool {
    title: Option<String>,
    returned: bool,
    result: Option<bool>,
    summary: String,
    time: Option<u64>,
}

pub(super) struct Node {
    pub call_id: String,
    pub parent: Option<String>,
    pub generation: u32,
    pub session: Option<String>,
    pub delivery: Option<&'static str>,
    label: String,
    harness: String,
    persistent: bool,
    resumed_from: Option<String>,
    status: &'static str,
    duration: Option<u64>,
    tools: BTreeMap<(u32, u32, String), Tool>,
    tool_order: Vec<(u32, u32, String)>,
    text: String,
    truncated: bool,
    last_action: String,
    // A completed process does not imply a report was received.
    report: bool,
    last_ms: u64,
    context_used: Option<u64>,
    ttft_ms: Option<u64>,
}

impl Node {
    pub fn new(r: &Registration<'_>) -> Self {
        Self {
            call_id: r.call_id.into(),
            harness: r.harness.into(),
            label: display(r.label, 80),
            parent: r.parent.map(str::to_owned),
            resumed_from: r.resumed_from.map(str::to_owned),
            persistent: r.persistent,
            generation: 0,
            session: None,
            delivery: None,
            status: "queued",
            duration: None,
            tools: BTreeMap::new(),
            tool_order: Vec::new(),
            text: String::new(),
            truncated: false,
            last_action: String::new(),
            report: false,
            last_ms: 0,
            context_used: None,
            ttft_ms: None,
        }
    }

    pub fn matches(&self, r: &Registration<'_>) -> bool {
        self.harness == r.harness
            && self.label == display(r.label, 80)
            && self.parent.as_deref() == r.parent
            && self.resumed_from.as_deref() == r.resumed_from
            && self.persistent == r.persistent
    }

    pub fn child(&self, call_id: &str) -> Self {
        Self::new(&Registration {
            call_id,
            harness: &self.harness,
            label: "子代理",
            parent: None,
            resumed_from: None,
            persistent: self.persistent,
            source: super::Source::Local,
        })
    }

    pub fn finished(&self) -> bool {
        matches!(
            self.status,
            "completed" | "failed" | "cancelled" | "rejected" | "timeout"
        )
    }

    pub fn set_status(&mut self, value: &'static str, duration: Option<u64>) {
        if !self.finished() {
            self.status = value;
            self.duration = duration;
        }
    }

    pub fn update_delivery(&mut self, value: &'static str) -> bool {
        let rank = |s: &str| match s {
            "processing" => 4,
            "received" => 3,
            "sent" => 2,
            "unconfirmed" => 1,
            _ => 0,
        };
        if self.delivery.is_some_and(|old| rank(old) >= rank(value)) {
            return false;
        }
        self.delivery = Some(value);
        true
    }

    pub fn apply(&mut self, v: &Value, generation: u32, attempt: u32, active: bool) {
        let kind = v["type"].as_str().unwrap_or("");
        let t = v["t"].as_u64();
        if active {
            self.last_ms = self.last_ms.max(t.unwrap_or_default());
        }
        let text = v["public_text"].as_str().unwrap_or("");
        match kind {
            "started" | "node" => {
                if self.status == "queued" && generation == 0 {
                    self.status = "running";
                }
                if kind == "node" && !v["node_id"].is_null() && v["node_id"] != "root" {
                    if let Some(label) = v["public_label"].as_str() {
                        self.label = display(label, 80);
                    }
                }
            }
            "session" if active && self.persistent => {
                if let Some(sid) = v["session_id"]
                    .as_str()
                    .filter(|s| identifier(s) && !s.eq_ignore_ascii_case("last"))
                {
                    if self.session.is_none() {
                        self.session = Some(sid.into());
                    }
                }
            }
            "message" if active => {
                let room = OUTPUT_LIMIT - self.text.len();
                let mut part = display(text, room);
                part.truncate(part.floor_char_boundary(room.min(part.len())));
                self.truncated |= part.len() < text.len();
                self.text.push_str(&part);
            }
            "progress" if active => {
                if let Some(title) = v["public_title"].as_str() {
                    self.last_action = display(title, 80);
                }
            }
            "monitor" if active => {
                self.context_used = v["context_used"].as_u64().or(self.context_used);
                self.ttft_ms = v["ttft_ms"].as_u64().or(self.ttft_ms);
            }
            "report_received" if active => {
                if self.text.is_empty() && !text.is_empty() {
                    self.text = display(text, OUTPUT_LIMIT);
                    self.truncated |= self.text.len() < text.len();
                }
                self.report = true;
            }
            "tool_call" | "tool_result" => {
                let key = (generation, attempt, v["id"].as_str().unwrap().to_owned());
                if self.tools.len() >= TOOL_LIMIT && !self.tools.contains_key(&key) {
                    self.truncated = true;
                    return;
                }
                let tool = self.tools.entry(key.clone()).or_default();
                if kind == "tool_call" && tool.title.is_none() {
                    let title = v["public_title"]
                        .as_str()
                        .or_else(|| {
                            v["kind"].as_str().filter(|s| {
                                matches!(
                                    *s,
                                    "command" | "file_edit" | "web" | "mcp" | "todo" | "other"
                                )
                            })
                        })
                        .unwrap_or("工具");
                    tool.title = Some(display(title, 100));
                    tool.time = t;
                    self.tool_order.push(key);
                } else if kind == "tool_result" && !tool.returned {
                    tool.returned = true;
                    tool.result = v["ok"].as_bool();
                    tool.summary = display(text, 300);
                }
                if active {
                    if let Some(title) = &tool.title {
                        self.last_action.clone_from(title);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn tool_count(&self) -> usize {
        self.tool_order.len()
    }

    pub fn view(&self, id: &str, depth: usize) -> Value {
        let tools: Vec<Value> = self
            .tool_order
            .iter()
            .map(|k| {
                let tool = &self.tools[k];
                json!({"attempt":k.1, "generation":k.0, "t":tool.time,
                   "title":tool.title,"returned":tool.returned,"ok":tool.result,"summary":tool.summary})
            })
            .collect();
        json!({
            "id":id, "parent":self.parent,"depth":depth, "call_id":self.call_id,
            "label":self.label,"harness":self.harness, "status":self.status,
            "session_id":self.session, "resumed_from":self.resumed_from,
            "delivery":self.delivery, "report_received":self.report,
            "duration_ms":self.duration, "last_ms":self.last_ms,
            "tools":tools,"last_action":self.last_action,"text":self.text,
            "truncated":self.truncated,"context_used":self.context_used,"ttft_ms":self.ttft_ms
        })
    }
}
