//! Per-journal measurements. Only allowlisted settings, numbers and states leave
//! the recorder. An agent turn, item or tokenUsage update is NOT a request boundary.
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
    value.as_str().filter(|name| {
        !name.is_empty()
            && name.len() <= 200
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.@:/".contains(&c))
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

#[derive(Default)]
struct Request {
    id: String,
    start: Option<u64>,
    first: Option<u64>,
    last: u64,
}

#[derive(Default)]
pub(crate) struct Recorder {
    view: Value,
    request: Request,
    // Ignore late repeats across several requests without retaining an
    // unbounded list of provider identifiers.
    recent_ids: VecDeque<String>,
    first: Option<u64>,
    last: u64,
    // A cumulative thread counter includes earlier tasks on resume. Only
    // subtract a baseline observed BEFORE output, never the first output sample.
    baseline: Option<u64>,
    prior_output: Option<u64>,
    turn_output: Option<u64>,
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
        if !self.active() {
            self.view = empty();
            self.prior_output = Some(0);
        } else if self.turn_started {
            self.prior_output = self.turn_output;
        }
        self.turn_started = false;
        self.turn_output = None;
        self.pending_delta = false;
        self.baseline = (!resume).then_some(0);
        self.view["requested"] = requested(effort, tier);
        self.fallback();
        true
    }

    pub(crate) fn fallback(&mut self) -> bool {
        self.view["confirmed"] = json!({});
        self.view["context"] = json!({});
        self.end_request();
        true
    }

    fn end_request(&mut self) -> bool {
        if self.request.start.take().is_some() {
            self.view["current"]["state"] = "interrupted".into();
            return true;
        }
        false
    }

    pub(crate) fn start_turn(&mut self) -> bool {
        self.turn_started = true;
        false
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
            self.baseline = output(&usage["total"]);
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
        let count = output(&usage["total"]).and_then(|n| n.checked_sub(self.baseline?));
        self.count(count);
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

    fn count(&mut self, count: Option<u64>) {
        let total = self.prior_output.and_then(|n| n.checked_add(count?));
        if matches!((self.turn_output, total), (Some(old), Some(new)) if new < old) {
            // A counter reset invalidates the baseline for this task.
            self.prior_output = None;
            self.turn_output = None;
            return;
        }
        if total == self.turn_output {
            return;
        }
        self.turn_output = total;
        if let (true, Some(first), Some(n)) = (self.pending_delta, self.first, total) {
            self.pending_delta = false;
            let task = &mut self.view["task"];
            task["t"] = self.last.into();
            rates(task, first, self.last, n);
        }
    }

    fn delta(&mut self, params: &Value, t: u64) -> bool {
        if params["delta"].as_str().is_none_or(str::is_empty) {
            return false;
        }
        self.last = t;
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
        if let Some(start) = self
            .request
            .start
            .filter(|_| request_id(params) == Some(&self.request.id))
        {
            self.request.last = t;
            if self.request.first.is_none() {
                self.request.first = Some(t);
                self.view["current"]["ttft_ms"] = (t - start).into();
                self.view["current"]["estimated"] = true.into();
                self.view["current"]["t"] = t.into();
                changed = true;
            }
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
            if !start && (direct == json!({}) || self.request.start.is_some()) {
                return false;
            }
            if self.request.start.is_some() {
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
                start: Some(t),
                ..Default::default()
            };
            self.view["current"] = json!({"state":"running","t":t});
            if start {
                return true;
            }
        }
        if start || self.request.start.take().is_none() {
            return false;
        }
        let metrics = &mut self.view["current"];
        if direct["ttft_ms"].is_number() {
            *metrics = json!({});
        }
        // Do not mix a provider rate with a different estimated interval.
        if direct["tpot_ms"].is_null() && direct["tps"].is_null() {
            if let (Some(first), Some(n)) = (
                self.request.first,
                output(&p["usage"]).or_else(|| output(p)),
            ) {
                rates(metrics, first, self.request.last, n);
                if metrics["tps"].is_number() {
                    metrics["estimated"] = true.into();
                }
            }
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
            "turn/completed" => self.end_request(),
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
                    ("reasoning_effort", "reasoningEffort"),
                    ("service_tier", "serviceTier"),
                ] {
                    if let Some(value) = v.get(key) {
                        settings[alias] = value.clone();
                    }
                }
                if settings == json!({}) {
                    return false;
                }
                self.thread(&settings)
            }
            "turn.started" => self.start_turn(),
            "item.completed" if v["item"]["type"] == "agent_message" => {
                self.missed_first |= self.first.is_none()
                    && v["item"]["text"].as_str().is_some_and(|s| !s.is_empty());
                false
            }
            "item.agent_message.delta" | "response.output_text.delta" => self.delta(v, t),
            "model_request.started" => self.model_request(v, true, t),
            "model_request.completed" => self.model_request(v, false, t),
            "thread.token_usage.updated" => self.usage(v, t),
            "turn.failed" => self.end_request(),
            "turn.completed" => {
                let usage = &v["usage"];
                self.count(output(usage));
                // Turn-level input is cumulative over tool calls, not context.
                self.context(usage);
                self.end_request()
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
    for name in ["current", "previous", "task"] {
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
        match event["type"].as_str() {
            Some("monitor") if event["monitor"].is_object() => {
                self.view = project(&event["monitor"]);
                self.native = true;
            }
            Some("status") if event["metrics"]["timing"].is_object() => {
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
                    && event["metrics"]["usage"]["estimated"] == false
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
    if run["harness"] != "codex" {
        let task = data["task"].take();
        data = empty();
        data["task"] = task;
    }
    run["monitor"] = data;
    if let Some(model) = run.get("model").filter(|v| v.is_string()).cloned() {
        run["monitor"]["requested"]["model"] = model;
    }
}

#[cfg(test)]
#[path = "../tests/telemetry/recorder.rs"]
mod tests;
