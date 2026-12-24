//! Per-journal measurements. Only allowlisted settings, numbers and states leave
//! the recorder. An agent turn, item or tokenUsage update is NOT a request boundary.
use crate::usage::{estimate_tokens, TokenEstimate};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Mutex;

fn empty() -> Value {
    json!({"requested":{}, "confirmed":{}, "context":{}, "current":{}, "previous":{}, "task":{}})
}

fn setting(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)))
    .then_some(s)
}

fn reported_model(value: &Value) -> Option<&str> {
    model_id(value.as_str()?)
}

pub(crate) fn model_id(name: &str) -> Option<&str> {
    Some(name).filter(|name| {
        !name.trim().is_empty()
            && name.len() <= 200
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || "_-.@:/+[] ".contains(c))
    })
}

fn requested(effort: Option<&str>, tier: Option<&str>) -> Value {
    let mut result = json!({});
    if let Some(s) = effort.and_then(setting) {
        result["effort"] = s.to_ascii_lowercase().into();
    }
    if let Some(s) = tier.and_then(setting) {
        result["service_tier"] = match s.to_ascii_lowercase().as_str() {
            "fast" | "priority" => "priority".into(),
            "default" => "default".into(),
            _ => s.into(),
        };
    }
    result
}

fn field<'a>(v: &'a Value, camel: &str, snake: &str) -> &'a Value {
    v.get(camel).unwrap_or(&v[snake])
}

fn input(v: &Value) -> Option<u64> {
    field(v, "inputTokens", "input_tokens").as_u64()
}

fn output(v: &Value) -> Option<u64> {
    field(v, "outputTokens", "output_tokens").as_u64()
}

// The first token has no inter-token interval. Never divide by zero or
// manufacture a rate from a single timestamp (e.g. a completed message).
fn rates(metrics: &mut Value, first: u64, last: u64, count: u64) {
    if last > first && count > 1 {
        let ms = (last - first) as f64 / (count - 1) as f64;
        metrics["tpot_ms"] = ms.into();
        metrics["tps"] = (1000.0 / ms).into();
    }
}

// Visible output within one turn can span many requests and tool waits.
// Ignore the first chunk's tokens: they arrived before the measured interval.
#[derive(Default)]
struct Stream {
    start: Option<u64>,
    first: Option<u64>,
    following: TokenEstimate,
    last: u64,
}

impl Stream {
    fn delta(&mut self, text: &str, t: u64, sample: &mut Value) -> bool {
        let Some(start) = self.start else {
            return false;
        };
        self.last = t;
        if let Some(first) = self.first {
            self.following.add(text);
            if t <= first {
                return false;
            }
            rates(sample, first, t, self.following.tokens() + 1);
        } else {
            self.first = Some(t);
            sample["ttft_ms"] = t.saturating_sub(start).into();
            sample["estimated"] = true.into();
        }
        sample["t"] = t.into();
        true
    }
}

#[derive(Default)]
struct Request {
    id: String,
    stream: Stream,
}

// Thread totals can repeat, and on resume include earlier tasks. Only subtract
// a baseline read before output. Input and output may be reported independently.
#[derive(Default)]
struct Counter {
    baseline: Option<u64>,
    prior: Option<u64>,
    total: Option<u64>,
}

impl Counter {
    fn begin(&mut self, first: bool, started: bool, resume: bool) {
        if first {
            self.prior = Some(0);
        } else if started {
            self.prior = self.total;
        }
        self.total = None;
        self.baseline = (!resume).then_some(0);
    }

    fn update(&mut self, value: Option<u64>, cumulative: bool) -> bool {
        let Some(n) = value else { return false };
        let base = if cumulative { self.baseline } else { Some(0) };
        let total = self
            .prior
            .and_then(|p| p.checked_add(n.checked_sub(base?)?));
        if self.total == total {
            return false;
        }
        if self.total > total {
            self.prior = None;
            self.total = None;
        } else {
            self.total = total;
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct Recorder {
    view: Value,
    request: Request,
    local: Stream,
    last_publish: Option<u64>,
    // Ignore late repeats across several requests without retaining an
    // unbounded list of provider identifiers.
    recent_ids: VecDeque<String>,
    first: Option<u64>,
    last: u64,
    input: Counter,
    output: Counter,
    streamed: TokenEstimate,
    turn_started: bool,
    missed_first: bool,
    pending_delta: bool,
}

impl Recorder {
    pub(crate) fn active(&self) -> bool {
        self.view.is_object()
    }
    pub(crate) fn snapshot(&self) -> &Value {
        &self.view
    }

    pub(crate) fn begin(&mut self, effort: Option<&str>, tier: Option<&str>, resume: bool) -> bool {
        let first = !self.active();
        self.input.begin(first, self.turn_started, resume);
        self.output.begin(first, self.turn_started, resume);
        if first {
            self.view = empty();
        }
        self.turn_started = false;
        self.pending_delta = false;
        self.view["requested"] = requested(effort, tier);
        self.fallback();
        true
    }

    // Version only tasks launched with the cross-harness configuration contract.
    pub(crate) fn begin_config(
        &mut self,
        model: Option<&str>,
        effort: Option<&str>,
        tier: Option<&str>,
        resume: bool,
    ) -> bool {
        self.begin(effort, tier, resume);
        self.view["config_version"] = 1.into();
        if let Some(model) = model.and_then(model_id) {
            self.view["requested"]["model"] = model.into();
        }
        true
    }

    // Some transports report the two settings in separate envelopes.
    pub(crate) fn report_config(&mut self, model: Option<&str>, effort: Option<&str>) -> bool {
        if !self.active() {
            return false;
        }
        let mut changed = false;
        for (key, value) in [
            ("model", model.and_then(model_id)),
            ("effort", effort.and_then(setting)),
        ] {
            if let Some(value) = value {
                if self.view["confirmed"][key] != value {
                    self.view["confirmed"][key] = value.into();
                    changed = true;
                }
            }
        }
        changed
    }

    pub(crate) fn seed_prompt(&mut self, prompt: &str) {
        if self.view["visible_input"].is_null() {
            self.view["visible_input"] = estimate_tokens(prompt).into();
        }
    }

    pub(crate) fn record_content(&mut self, event: &Value) {
        if self.active() {
            count_visible(&mut self.view, event);
        }
    }

    pub(crate) fn fallback(&mut self) -> bool {
        self.finish_turn();
        self.view["confirmed"] = json!({});
        self.view["context"] = json!({});
        true
    }

    fn end_request(&mut self) -> bool {
        if self.request.stream.start.take().is_some() {
            self.view["current"]["state"] = "interrupted".into();
            return true;
        }
        false
    }

    pub(crate) fn start_turn(&mut self, t: u64) -> bool {
        self.turn_started = true;
        self.local = Stream {
            start: Some(t),
            ..Default::default()
        };
        self.last_publish = None;
        if self.view["local_current"].is_object() {
            self.view["local_previous"] = self.view["local_current"].take();
        }
        self.view["local_current"] = json!({"state":"running","estimated":true});
        true
    }

    fn finish_turn(&mut self) -> bool {
        let changed = self.end_request();
        if self.local.start.take().is_some() {
            self.view["local_current"]["state"] = "ended".into();
            return true;
        }
        changed
    }

    pub(crate) fn thread(&mut self, result: &Value) -> bool {
        let mut confirmed = json!({});
        if let Some(model) = reported_model(&result["model"]) {
            confirmed["model"] = model.into();
        }
        for (key, name) in [
            ("reasoningEffort", "effort"),
            ("serviceTier", "service_tier"),
        ] {
            if let Some(v) = result.get(key) {
                if v.is_null() || v.as_str().and_then(setting).is_some() {
                    confirmed[name] = v.clone();
                }
            }
        }
        self.view["confirmed"] = confirmed;
        if let Some(usage) = result.get("tokenUsage") {
            self.input.baseline = input(&usage["total"]);
            self.output.baseline = output(&usage["total"]);
            self.context(usage);
        }
        true
    }

    fn context(&mut self, usage: &Value) {
        let last = &usage["last"];
        let used = field(last, "totalTokens", "total_tokens")
            .as_u64()
            .or_else(|| {
                field(last, "inputTokens", "input_tokens")
                    .as_u64()?
                    .checked_add(output(last)?)
            });
        if let Some(n) = used {
            self.view["context"]["used"] = n.into();
            self.view["context"]
                .as_object_mut()
                .unwrap()
                .remove("cumulative");
        } else if let Some(n) = field(&usage["total"], "totalTokens", "total_tokens").as_u64() {
            self.view["context"] = json!({"cumulative":n});
        }
        if let Some(n) = field(usage, "modelContextWindow", "model_context_window")
            .as_u64()
            .filter(|n| *n > 0)
        {
            self.view["context"]["limit"] = n.into();
        }
    }

    fn usage(&mut self, params: &Value, t: u64) -> bool {
        let usage = field(params, "tokenUsage", "token_usage");
        if !usage.is_object() {
            return false;
        }
        self.context(usage);
        self.count(&usage["total"], true);
        // Only explicit per-request timings qualify. A normal "last" usage
        // sample can be repeated and does not identify a model request.
        let source = if params["metrics"].is_object() {
            params
        } else {
            usage
        };
        if request_id(source).is_some() && source["metrics"].is_object() {
            self.model_request(source, false, t);
        }
        true
    }

    fn count(&mut self, usage: &Value, cumulative: bool) {
        if self.input.update(input(usage), cumulative) {
            self.view["usage"]["input_tokens"] = self.input.total.into();
        }
        if !self.output.update(output(usage), cumulative) {
            return;
        }
        let total = self.output.total;
        self.view["usage"]["output_tokens"] = total.into();
        if let (true, Some(first), Some(n)) = (self.pending_delta, self.first, total) {
            self.pending_delta = false;
            let task = &mut self.view["task"];
            task["t"] = self.last.into();
            rates(task, first, self.last, n);
        }
    }

    fn delta(&mut self, params: &Value, t: u64) -> bool {
        let Some(text) = params["delta"].as_str().filter(|s| !s.is_empty()) else {
            return false;
        };
        self.last = t;
        self.streamed.add(text);
        self.view["streamed"] = self.streamed.tokens().into();
        let mut changed = false;
        // Once more output arrives the previous count no longer covers the
        // measured interval. Wait for a fresh count, including after resume.
        if !self.pending_delta && self.view["task"]["tps"].is_number() {
            self.view["task"] = json!({"ttft_ms":self.first, "estimated":true, "t":t});
            changed = true;
        }
        self.pending_delta = true;
        if self.first.is_none() && !self.missed_first {
            self.first = Some(t);
            self.view["task"] = json!({"ttft_ms":t, "estimated":true, "t":t});
            changed = true;
        }
        let first_rate = self.view["local_current"]["tps"].is_null();
        let mut updated = self.local.delta(text, t, &mut self.view["local_current"]);
        changed |= first_rate && self.view["local_current"]["tps"].is_number();
        if request_id(params) == Some(&self.request.id) {
            changed |= self.request.stream.first.is_none() && self.request.stream.start.is_some();
            updated |= self
                .request
                .stream
                .delta(text, t, &mut self.view["current"]);
        }
        // Keep the in-memory estimate fresh, but avoid one journal line per token.
        if updated
            && self
                .last_publish
                .is_none_or(|last| t.saturating_sub(last) >= 500)
        {
            self.last_publish = Some(t);
            changed = true;
        }
        changed
    }

    // Optional provider telemetry requires an explicit model request ID. A
    // completion without its start is useful only with provider timings.
    fn model_request(&mut self, p: &Value, start: bool, t: u64) -> bool {
        let Some(id) = request_id(p) else {
            return false;
        };
        let timings = p.get("metrics").unwrap_or(p);
        let mut direct = json!({});
        for (camel, key) in [("ttftMs", "ttft_ms"), ("tpotMs", "tpot_ms"), ("tps", "tps")] {
            let n = field(timings, camel, key);
            if n.as_f64()
                .is_some_and(|v| v > 0. || (key == "ttft_ms" && v == 0.))
            {
                direct[key] = n.clone();
            }
        }
        if self.recent_ids.iter().any(|seen| seen == id) {
            return false;
        }
        if id != self.request.id {
            if !start && (direct == json!({}) || self.request.stream.start.is_some()) {
                return false;
            }
            if self.request.stream.start.is_some() {
                self.view["current"]["state"] = "interrupted".into();
            }
            self.view["previous"] = self.view["current"].take();
            if !self.request.id.is_empty() {
                if self.recent_ids.len() == 64 {
                    self.recent_ids.pop_front();
                }
                self.recent_ids
                    .push_back(std::mem::take(&mut self.request.id));
            }
            self.request = Request {
                id: id.into(),
                stream: Stream {
                    start: Some(t),
                    ..Default::default()
                },
            };
            self.view["current"] = json!({"state":"running","t":t});
            if start {
                return true;
            }
        }
        if start || self.request.stream.start.take().is_none() {
            return false;
        }
        let metrics = &mut self.view["current"];
        // Replace local rates as a pair so two different intervals cannot mix.
        let count = output(&p["usage"]).or_else(|| output(p));
        let reported_rate = direct["tpot_ms"].is_number() || direct["tps"].is_number();
        if reported_rate || count.is_some() {
            let fields = metrics.as_object_mut().unwrap();
            fields.remove("tps");
            fields.remove("tpot_ms");
        }
        if !reported_rate {
            if let (Some(first), Some(n)) = (self.request.stream.first, count) {
                rates(metrics, first, self.request.stream.last, n);
            }
        }
        if direct["ttft_ms"].is_number() && metrics["tps"].is_null() {
            metrics.as_object_mut().unwrap().remove("estimated");
        }
        metrics
            .as_object_mut()
            .unwrap()
            .append(direct.as_object_mut().unwrap());
        metrics["state"] = "completed".into();
        metrics["t"] = t.into();
        true
    }

    pub(crate) fn notification(&mut self, method: &str, p: &Value, t: u64) -> bool {
        match method {
            "thread/tokenUsage/updated" => self.usage(p, t),
            "item/agentMessage/delta" | "item/reasoning/summaryTextDelta" => self.delta(p, t),
            "item/completed" if p["item"]["type"] == "agentMessage" => {
                self.missed_first |= self.first.is_none()
                    && p["item"]["text"].as_str().is_some_and(|s| !s.is_empty());
                false
            }
            "modelRequest/started" => self.model_request(p, true, t),
            "modelRequest/completed" => self.model_request(p, false, t),
            "turn/completed" => self.finish_turn(),
            _ => false,
        }
    }

    pub(crate) fn cli(&mut self, v: &Value, t: u64) -> bool {
        let Some(kind) = v["type"].as_str() else {
            return false;
        };
        match kind {
            "thread.started" => {
                let mut settings = json!({});
                for (key, alias) in [
                    ("model", "model"),
                    ("reasoning_effort", "reasoningEffort"),
                    ("service_tier", "serviceTier"),
                ] {
                    if let Some(value) = v.get(key).or_else(|| v.get(alias)) {
                        settings[alias] = value.clone();
                    }
                }
                if settings == json!({}) {
                    return false;
                }
                self.thread(&settings)
            }
            "turn.started" => {
                // A single CLI process may complete several turns. Its usage is
                // per turn, unlike app-server thread totals.
                if self.turn_started && self.local.start.is_none() {
                    self.input.begin(false, true, false);
                    self.output.begin(false, true, false);
                }
                self.start_turn(t)
            }
            "item.completed" if v["item"]["type"] == "agent_message" => {
                self.missed_first |= self.first.is_none()
                    && v["item"]["text"].as_str().is_some_and(|s| !s.is_empty());
                false
            }
            "item.agent_message.delta" | "response.output_text.delta" => self.delta(v, t),
            "model_request.started" => self.model_request(v, true, t),
            "model_request.completed" => self.model_request(v, false, t),
            "thread.token_usage.updated" => self.usage(v, t),
            "turn.failed" => self.finish_turn(),
            "turn.completed" => {
                let usage = &v["usage"];
                self.count(usage, false);
                // Turn-level input is cumulative over tool calls, not context.
                self.context(usage);
                self.finish_turn()
                    || self.view["usage"].is_object()
                    || self.first.is_some()
                    || self.view["context"].is_object() && self.view["context"] != json!({})
            }
            _ => false,
        }
    }
}

fn request_id(p: &Value) -> Option<&str> {
    field(p, "requestId", "request_id")
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 256)
}

// Keep only the fixed wire schema, including explicit nulls for thread readback.
// Do not copy arbitrary JSON from old journals into the run list or the cache.
fn project(v: &Value) -> Value {
    let mut view = empty();
    if v["config_version"] == 1 {
        view["config_version"] = 1.into();
        if let Some(model) = reported_model(&v["requested"]["model"]) {
            view["requested"]["model"] = model.into();
        }
    }
    if let Some(model) = reported_model(&v["confirmed"]["model"]) {
        view["confirmed"]["model"] = model.into();
    }
    for group in ["requested", "confirmed"] {
        for key in ["effort", "service_tier"] {
            if let Some(value) = v[group].get(key) {
                if value.is_null() || value.as_str().and_then(setting).is_some() {
                    view[group][key] = value.clone();
                }
            }
        }
    }
    for key in ["used", "limit", "cumulative"] {
        if let Some(n) = v["context"][key].as_u64() {
            view["context"][key] = n.into();
        }
    }
    for key in ["visible_input", "visible_output", "streamed"] {
        if let Some(n) = v[key].as_u64() {
            view[key] = n.into();
        }
    }
    for key in ["input_tokens", "output_tokens"] {
        if let Some(n) = v["usage"][key].as_u64() {
            view["usage"][key] = n.into();
        }
    }
    for name in [
        "current",
        "previous",
        "task",
        "local_current",
        "local_previous",
    ] {
        for key in ["ttft_ms", "tpot_ms", "tps", "t"] {
            let n = &v[name][key];
            if n.as_f64().is_some_and(|n| n >= 0.) {
                view[name][key] = n.clone();
            }
        }
        if let Some(b) = v[name]["estimated"].as_bool() {
            view[name]["estimated"] = b.into();
        }
        if let Some(state) = v[name]["state"].as_str().and_then(setting) {
            view[name]["state"] = state.into();
        }
    }
    view
}

// Exact grammar of the pre-monitor thread log. A requested value was printed
// only for unreported fields; a match alone cannot prove what was requested.
fn legacy_thread(line: &str, view: &mut Value) {
    let Some(rest) = line.strip_prefix("Codex thread ") else {
        return;
    };
    let mut tokens = rest.split_ascii_whitespace();
    let mut confirmed = json!({});
    let mut wants = json!({});
    while let Some(pair) = tokens.next() {
        let Some((key, value)) = pair.split_once('=') else {
            return;
        };
        if !matches!(key, "effort" | "service_tier") {
            return;
        }
        match value {
            "unset" => confirmed[key] = Value::Null,
            "unreported" => {
                if tokens.next() != Some("(requested") {
                    return;
                }
                let Some(want) = tokens
                    .next()
                    .and_then(|s| s.strip_suffix(')'))
                    .and_then(setting)
                else {
                    return;
                };
                wants[key] = want.into();
            }
            _ if setting(value).is_some() => confirmed[key] = value.into(),
            _ => return,
        }
    }
    view["confirmed"] = confirmed;
    for key in ["effort", "service_tier"] {
        if let Some(want) = wants.get(key) {
            view["requested"][key] = want.clone();
        }
    }
}

fn open_local(path: &Path) -> Option<File> {
    #[cfg(not(unix))]
    let file = crate::stream::patch_file(path).ok()?;
    #[cfg(unix)]
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

// A pre-monitor background report contains the final verified thread settings
// even when a long tool transcript has pushed the handshake outside the window.
fn report_header(path: &Path, id: &str, view: &mut Value) -> Option<()> {
    let mut bytes = Vec::new();
    open_local(&path.with_file_name(format!("{id}.report")))?
        .take(4096)
        .read_to_end(&mut bytes)
        .ok()?;
    let end = bytes.iter().position(|&b| b == b'\n')?;
    let header = std::str::from_utf8(&bytes[..end])
        .ok()?
        .strip_prefix(&format!("[id={id} | harness=codex | "))?
        .strip_suffix(&format!(" | transcript={}]", path.display()))?;
    if let Some(thread) = header.split(" | ").find(|s| s.starts_with("Codex thread ")) {
        legacy_thread(thread, view);
    }
    Some(())
}

const WINDOW: u64 = 64 * 1024;
const CACHE_SIZE: usize = 64;
static CACHE: Mutex<VecDeque<History>> = Mutex::new(VecDeque::new());

// Only count public transcript content. Queued and failed instructions never
// enter this estimate. Journal checkpoints carry the running count across gaps.
fn count_visible(view: &mut Value, event: &Value) {
    let tokens = |key: &str| event[key].as_str().map_or(0, estimate_tokens);
    let (key, added) = match event["type"].as_str() {
        Some("started") => ("visible_input", tokens("task")),
        Some("message" | "thinking") => ("visible_output", tokens("text")),
        Some("tool_call") => ("visible_output", tokens("title") + tokens("detail")),
        Some("tool_result") => ("visible_input", tokens("summary")),
        Some("steer")
            if matches!(
                event["delivery"].as_str(),
                Some("live" | "delivered" | "next_turn" | "interrupt")
            ) =>
        {
            ("visible_input", tokens("text"))
        }
        _ => return,
    };
    if added > 0 {
        view[key] = view[key].as_u64().unwrap_or(0).saturating_add(added).into();
    }
}

struct History {
    id: String,
    file_id: (u64, u64),
    stamp: (u64, i64, i64),
    offset: u64,
    view: Value,
    native: bool,
}

impl History {
    fn apply(&mut self, event: &Value) {
        count_visible(&mut self.view, event);
        match event["type"].as_str() {
            Some("monitor") if event["monitor"].is_object() => {
                let mut next = project(&event["monitor"]);
                for key in ["visible_input", "visible_output"] {
                    if next[key].is_null() && self.view[key].is_number() {
                        next[key] = self.view[key].take();
                    }
                }
                self.view = next;
                self.native = true;
            }
            Some("status") if event["metrics"].is_object() => {
                let usage = &event["metrics"]["usage"];
                // Prefer task-scoped counter differences. The final ledger also
                // covers older journals and adapters without streaming usage.
                for (key, visible) in [
                    ("input_tokens", "visible_input"),
                    ("output_tokens", "visible_output"),
                ] {
                    if let Some(n) = usage[key].as_u64().filter(|n| *n > 0) {
                        if usage["estimated"] == false && self.view["usage"][key].is_null() {
                            self.view["usage"][key] = n.into();
                        } else if usage["estimated"] == true && self.view[visible].is_null() {
                            self.view[visible] = n.into();
                        }
                    }
                }
                let timing = &event["metrics"]["timing"];
                let task = &mut self.view["task"];
                // The main branch also reports total-duration throughput for single
                // output events. Only use rates with a real decode interval here.
                if task["ttft_ms"].is_null() && timing["ttft_ms"].is_number() {
                    task["ttft_ms"] = timing["ttft_ms"].clone();
                    task["estimated"] = true.into();
                }
                if task["tps"].is_null()
                    && timing["tpot_ms"].is_number()
                    && timing["tps"].is_number()
                {
                    task["tpot_ms"] = timing["tpot_ms"].clone();
                    task["tps"] = timing["tps"].clone();
                    task["estimated"] = true.into();
                }
            }
            _ if self.native => (),
            Some("log") => {
                let s = event["text"].as_str().unwrap_or_default();
                if s.starts_with("Codex ") && s.ends_with("using codex exec") {
                    self.view["confirmed"] = json!({});
                } else {
                    legacy_thread(s, &mut self.view);
                }
            }
            Some("transport") if event["transport"] == "codex exec" => {
                self.view["confirmed"] = json!({})
            }
            Some("session") => {
                let settings = &event["continuation"];
                let req = requested(
                    settings["effort"].as_str(),
                    settings["service_tier"].as_str(),
                );
                for key in ["effort", "service_tier"] {
                    if let Some(v) = req.get(key) {
                        self.view["requested"][key] = v.clone();
                    }
                }
            }
            _ => (),
        }
    }

    fn read(&mut self, mut file: File, len: u64) -> std::io::Result<()> {
        // Checkpoints are at most 32 KiB + one 16 KiB journal line apart.
        // After a gap discard earlier state, including potentially stale settings.
        let gap = len.saturating_sub(self.offset) > WINDOW;
        if gap {
            self.offset = len - WINDOW;
            self.view = empty();
            self.native = false;
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = Vec::with_capacity((len - self.offset) as usize);
        file.take(len - self.offset).read_to_end(&mut bytes)?;
        for (index, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
            if line.last() != Some(&b'\n') {
                break;
            }
            self.offset += line.len() as u64;
            if (gap && index == 0) || line.len() > 16 * 1024 + 1 {
                continue;
            }
            if let Ok(event) = serde_json::from_slice::<Value>(line) {
                self.apply(&event);
            }
        }
        Ok(())
    }
}

fn load(id: &str) -> Option<Value> {
    if !crate::stream::valid_call_id(id) {
        return None;
    }
    let path = crate::events::journal_path(id).ok()?;
    let file = open_local(&path)?;
    let meta = file.metadata().ok()?;
    #[cfg(unix)]
    let file_id = (meta.dev(), meta.ino());
    #[cfg(not(unix))]
    let file_id = (
        0,
        meta.created()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos() as u64,
    );
    #[cfg(not(unix))]
    let stamp = (
        meta.len(),
        meta.modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos() as i64,
        0,
    );
    #[cfg(unix)]
    let stamp = (meta.len(), meta.mtime(), meta.mtime_nsec());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let old = cache
        .iter()
        .position(|h| h.id == id)
        .and_then(|i| cache.remove(i));
    let mut history = old
        .filter(|h| h.file_id == file_id && (h.stamp == stamp || h.stamp.0 < stamp.0))
        .unwrap_or_else(|| History {
            id: id.into(),
            file_id,
            stamp: (0, 0, 0),
            offset: 0,
            view: empty(),
            native: false,
        });
    if history.stamp != stamp {
        history.read(file, meta.len()).ok()?;
        if !history.native && meta.len() > WINDOW && history.view["confirmed"] == json!({}) {
            report_header(&path, id, &mut history.view);
        }
        history.stamp = stamp;
    }
    let view = history.view.clone();
    if cache.len() >= CACHE_SIZE {
        cache.pop_front();
    }
    cache.push_back(history);
    Some(view)
}

pub(crate) fn enrich(id: &str, run: &mut Value) {
    let mut data = load(id).unwrap_or_else(empty);
    let input = data["visible_input"]
        .as_u64()
        .unwrap_or_else(|| run["task"].as_str().map_or(0, estimate_tokens));
    // Completed text repeats the deltas. Never add both representations.
    let output = data["visible_output"]
        .as_u64()
        .unwrap_or(0)
        .max(data["streamed"].as_u64().unwrap_or(0));
    let mut usage = data["usage"].take();
    if run["harness"] != "codex" && data["config_version"] != 1 {
        let task = data["task"].take();
        data = empty();
        data["task"] = task;
    }
    for key in ["visible_input", "visible_output", "streamed", "usage"] {
        data.as_object_mut().unwrap().remove(key);
    }
    let estimate = input.saturating_add(output);
    if data["context"]["used"].is_null() && estimate > 0 {
        data["context"]["estimated_tokens"] = estimate.into();
    }
    for (key, flag, n) in [
        ("input_tokens", "input_estimated", input),
        ("output_tokens", "output_estimated", output),
    ] {
        if usage[key].is_null() && n > 0 {
            usage[key] = n.into();
            usage[flag] = true.into();
        }
    }
    if usage.is_object() {
        data["usage"] = usage;
    }
    run["monitor"] = data;
    if let Some(model) = run.get("model").filter(|v| v.is_string()).cloned() {
        run["monitor"]["requested"]["model"] = model;
    }
}

#[cfg(test)]
#[path = "../tests/telemetry/recorder.rs"]
mod tests;
