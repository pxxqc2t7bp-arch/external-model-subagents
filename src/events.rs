//! Disk-backed transcript events for a single harness invocation.
use crate::stream::{
    artifact_dir, open_artifact_writer, read_bounded_line, truncate_chars, valid_call_id,
};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, UNIX_EPOCH};

const LINE_LIMIT: usize = 16 * 1024;
static STDERR_MIRROR: AtomicBool = AtomicBool::new(false);

pub fn set_stderr_mirror(enabled: bool) {
    STDERR_MIRROR.store(enabled, Ordering::Relaxed);
}

/// Category of an adapter's tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Command,
    FileEdit,
    Mcp,
    Web,
    Todo,
    Other,
}

impl ToolKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::FileEdit => "file_edit",
            Self::Mcp => "mcp",
            Self::Web => "web",
            Self::Todo => "todo",
            Self::Other => "other",
        }
    }
}

/// When a harness can receive steering input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steering {
    Live,
    NextTurn,
    None,
}

impl Steering {
    /// Stable wire representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::NextTurn => "next_turn",
            Self::None => "none",
        }
    }
}

/// A lifecycle, adapter, or steering event in a run transcript.
#[derive(Debug)]
pub enum AgentEvent {
    Started {
        turn_id: String,
        slot: usize,
        label: String,
        task: String,
        harness: String,
        model: Option<String>,
        mode: String,
        steering: Steering,
        transport: String,
    },
    Transport {
        steering: Steering,
        transport: String,
    },
    Thinking {
        text: String,
    },
    Message {
        text: String,
    },
    ToolCall {
        id: String,
        kind: ToolKind,
        title: String,
        detail: String,
    },
    ToolResult {
        id: String,
        ok: bool,
        summary: String,
    },
    FileChange {
        path: String,
        change: String,
    },
    Steer {
        queued_seq: Option<u64>,
        text: String,
        delivery: String,
    },
    Turn {
        turn: u32,
        state: String,
    },
    Log {
        text: String,
    },
    Session {
        session_id: String,
        resume: String,
        continuation: Option<Value>,
    },
    Status {
        execution_state: String,
        delivery_state: crate::delivery::DeliveryState,
        has_patch: bool,
        state: String,
        duration_ms: u64,
    },
}

impl AgentEvent {
    /// Serialize one event with its line number and elapsed milliseconds.
    fn to_json(&self, seq: u64, t_ms: u64, secrets: &[String]) -> Value {
        let field =
            |s: &str| truncate_chars(&crate::debug_cli::redact_str(s, secrets), 4096).to_owned();
        let mut v = match self {
            Self::Started {
                turn_id,
                slot,
                label,
                task,
                harness,
                model,
                mode,
                steering,
                transport,
            } => {
                object!("type": "started", "group_id": turn_id.as_str(),"turn_id":turn_id.as_str(),"slot":*slot, "label": field(label), "task": field(task), "harness": field(harness), "model": model.as_deref().map(field), "mode": field(mode), "steering": steering.as_str(), "transport": field(transport))
            }
            Self::Thinking { text } => {
                let safe = crate::debug_cli::redact_str(text, secrets);
                let body = truncate_chars(&safe, 4096);
                let mut event = object!("type":"thinking","text":body);
                if body.len() < safe.len() {
                    event["truncated"] = true.into();
                }
                event
            }
            Self::Transport {
                steering,
                transport,
            } => {
                object!("type": "transport", "steering": steering.as_str(), "transport": field(transport))
            }
            Self::Message { text } => object!("type": "message", "text": field(text)),
            Self::ToolCall {
                id,
                kind,
                title,
                detail,
            } => {
                object!("type": "tool_call", "id": field(id), "kind": kind.as_str(), "title": field(title), "detail": field(detail))
            }
            Self::ToolResult { id, ok, summary } => {
                object!("type": "tool_result", "id": field(id), "ok": *ok, "summary": field(summary))
            }
            Self::FileChange { path, change } => {
                object!("type": "file_change", "path": field(path), "change": field(change))
            }
            Self::Steer {
                text,
                delivery,
                queued_seq,
            } => {
                let mut event =
                    object!("type": "steer", "text": field(text), "delivery": field(delivery));
                if let Some(id) = queued_seq {
                    event["queued_seq"] = (*id).into();
                }
                event
            }
            Self::Turn { turn, state } => {
                object!("type": "turn", "turn": *turn, "state": field(state))
            }
            Self::Log { text } => object!("type": "log", "text": field(text)),
            Self::Session {
                session_id,
                resume,
                continuation,
            } => {
                let mut v =
                    object!("type":"session","session_id":field(session_id),"resume":field(resume));
                if let Some(settings) = continuation {
                    // Redacted launch settings cannot safely reconstruct the original request.
                    if !settings.as_object().unwrap().values().any(|v| {
                        v.as_str()
                            .is_some_and(|s| crate::debug_cli::redact_str(s, secrets) != s)
                    }) {
                        v["continuation"] = settings.clone();
                    }
                }
                v
            }
            Self::Status {
                state,
                duration_ms,
                execution_state,
                delivery_state,
                has_patch,
            } => {
                object!("type": "status", "state": field(state), "execution_state": execution_state.as_str(),"delivery_state":delivery_state.label(),"has_patch":*has_patch, "duration_ms": *duration_ms)
            }
        };
        v["seq"] = seq.into();
        v["t"] = t_ms.into();
        v
    }
}

pub(crate) fn journal_path(id: &str) -> io::Result<PathBuf> {
    if !valid_call_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid call ID",
        ));
    }
    Ok(artifact_dir()?.join(format!("{id}.events.jsonl")))
}

// Stable presentation key only. Never use it to resume or control a worker.
pub(crate) fn session_key(id: &str) -> String {
    let key = id.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    format!("{key:016x}")
}

pub struct DiskRunSummary {
    pub(crate) resume_key: Option<String>,
    pub(crate) session_key: Option<String>,
    pub call_id: String,
    pub group_id: String,
    pub label: String,
    pub task: String,
    pub harness: String,
    pub model: Option<String>,
    pub mode: String,
    pub steering: String,
    pub transport: String,
    pub status: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) continuation: Option<Value>,
    pub duration_ms: Option<u64>,
    pub seq: u64,
    pub updated_ms: u64,
}

pub fn read_disk_summary(path: &Path) -> Option<DiskRunSummary> {
    let call_id = path.file_name()?.to_str()?.strip_suffix(".events.jsonl")?;
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let updated = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    (&mut reader)
        .take((LINE_LIMIT + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .ok()?;
    let first: Value = crate::protocol::read_json(&bytes).ok()?;
    if first["type"] != "started" {
        return None;
    }
    let field = |key: &str| first[key].as_str().unwrap_or_default().to_owned();
    let mut summary = DiskRunSummary {
        resume_key: first["resume_key"].as_str().map(str::to_owned),
        session_key: None,
        call_id: call_id.into(),
        group_id: first["group_id"].as_str().unwrap_or(call_id).into(),
        label: field("label"),
        task: field("task"),
        harness: field("harness"),
        model: first["model"].as_str().map(str::to_owned),
        mode: field("mode"),
        steering: field("steering"),
        transport: field("transport"),
        status: None,
        session_id: None,
        continuation: None,
        duration_ms: None,
        seq: first["seq"].as_u64().unwrap_or_default(),
        updated_ms: updated.as_millis() as u64,
    };
    let tail = metadata.len().min(16384);
    reader.seek(SeekFrom::End(-(tail as i64))).ok()?;
    bytes.clear();
    reader.take(tail).read_to_end(&mut bytes).ok()?;
    for line in bytes.split(|&byte| byte == b'\n') {
        let Ok(event) = crate::protocol::read_json(line) else {
            continue;
        };
        let (Some(kind), Some(seq)) = (event["type"].as_str(), event["seq"].as_u64()) else {
            continue;
        };
        summary.seq = seq;
        match kind {
            "session" => {
                summary.session_id = event["session_id"].as_str().map(str::to_owned);
                summary.continuation = event.get("continuation").cloned();
            }
            "status" => {
                summary.session_key = event["session_key"].as_str().map(str::to_owned);
                summary.status = event["state"].as_str().map(str::to_owned);
                summary.duration_ms = event["duration_ms"].as_u64();
            }
            "transport" => {
                if let Some(value) = event["transport"].as_str() {
                    summary.transport = value.into();
                }
                if let Some(value) = event["steering"].as_str() {
                    summary.steering = value.into();
                }
            }
            _ => (),
        }
    }
    Some(summary)
}

/// Replay a transcript from the start, then tail complete records until its final status.
pub fn follow_events(
    call_id: &str,
    mut visit: impl FnMut(&Value) -> io::Result<()>,
) -> io::Result<()> {
    let mut reader = BufReader::new(File::open(journal_path(call_id)?)?);
    let mut line = Vec::new();
    loop {
        // A concurrent writer may pause anywhere, even in the middle of a UTF-8 character.
        // Keep the unfinished record and resume at this byte offset on the next poll.
        let limit = LINE_LIMIT + 1 - line.len();
        let n = (&mut reader)
            .take(limit as u64)
            .read_until(b'\n', &mut line)?;
        if line.last() == Some(&b'\n') {
            let event: Value = crate::protocol::read_json(&line)?;
            visit(&event)?;
            if event["type"] == "status" && event["state"] != "running" {
                return Ok(());
            }
            line.clear();
        } else if line.len() > LINE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized journal line",
            ));
        } else if n == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Single writer for a private append-only JSONL transcript.
pub struct Journal {
    monitor: crate::telemetry::Recorder,
    attempt: u32,
    since_snapshot: usize,
    secrets: Arc<[String]>,
    pub(crate) metrics: Option<Value>,
    pub(crate) session_key: Option<String>,
    call_id: String,
    file: File,
    path: PathBuf,
    seq: u64,
    start: Instant,
    pub(crate) last_event_ms: u64,
    pub(crate) duration_ms: Option<u64>,
    error: Option<io::Error>,
}

impl Journal {
    /// Create an owner-only transcript for a new call.
    pub fn create(call_id: &str) -> io::Result<Self> {
        if !valid_call_id(call_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid call ID",
            ));
        }
        Self::with_secrets(call_id, Arc::from([]))
    }
    pub(crate) fn with_secrets(call_id: &str, secrets: Arc<[String]>) -> io::Result<Self> {
        let (path, file) =
            open_artifact_writer(&format!("{call_id}.events.jsonl")).map_err(io::Error::other)?;
        Ok(Self {
            secrets,
            metrics: None,
            session_key: None,
            call_id: call_id.into(),
            file,
            path,
            seq: 0,
            start: Instant::now(),
            monitor: Default::default(),
            attempt: 1,
            since_snapshot: 0,
            last_event_ms: 0,
            duration_ms: None,
            error: None,
        })
    }

    /// Append a complete event and return the last successfully written sequence.
    pub fn append(&mut self, ev: &AgentEvent) -> u64 {
        if self.error.is_some() {
            return self.seq;
        }
        let elapsed = self.start.elapsed().as_millis() as u64;
        let mut value = ev.to_json(self.seq + 1, elapsed, &self.secrets);
        if matches!(ev, AgentEvent::Started { .. }) {
            value["call_id"] = self.call_id.as_str().into();
            if let Some(key) = &self.session_key {
                value["resume_key"] = key.as_str().into();
            }
        }
        if matches!(ev, AgentEvent::Status { .. }) {
            if let Some(key) = &self.session_key {
                value["session_key"] = key.as_str().into();
            }
            if let Some(metrics) = self.metrics.take() {
                value["metrics"] = metrics;
            }
        }
        self.write_event(value, elapsed, Some(ev));
        self.seq
    }
    fn write_event(&mut self, mut value: Value, elapsed: u64, ev: Option<&AgentEvent>) {
        if self.attempt > 1 {
            value["attempt"] = self.attempt.into();
        }
        let mut line = value.to_string();
        // JSON escaping can expand a text byte sixfold. Shorten the longest string
        // field until even a control-character-heavy event fits the reader's limit.
        while line.len() > LINE_LIMIT {
            let fields = value.as_object_mut().expect("event object");
            let field = fields
                .values_mut()
                .filter(|v| v.is_string())
                .max_by_key(|v| v.as_str().unwrap().len())
                .unwrap();
            let s = field.as_str().unwrap();
            *field = truncate_chars(s, s.len() / 2).into();
            if matches!(ev, Some(AgentEvent::Thinking { .. })) {
                value["truncated"] = true.into();
            }
            line = value.to_string();
        }
        line.push('\n');
        match self.file.write_all(line.as_bytes()) {
            Ok(()) => {
                self.monitor.record_content(&value);
                self.since_snapshot += line.len();
                self.seq += 1;
                crate::observation::record(&self.call_id, &value);
                self.last_event_ms = elapsed;
                if STDERR_MIRROR.load(Ordering::Relaxed) {
                    let mut err = io::stderr().lock();
                    if let Err(e) = write!(err, "[{}] ", self.call_id)
                        .and_then(|_| write_event(&mut err, &value))
                    {
                        self.error = Some(e);
                    }
                }
                if let Some(AgentEvent::Status { duration_ms, .. }) = ev {
                    self.duration_ms = Some(*duration_ms);
                }
            }
            Err(err) => self.error = Some(err),
        }
    }

    fn snapshot(&mut self, elapsed: u64) {
        if self.error.is_some() {
            return;
        }
        let value = serde_json::json!({"type":"monitor","seq":self.seq+1,"t":elapsed,"monitor":self.monitor.snapshot()});
        let line = format!("{value}\n");
        match self.file.write_all(line.as_bytes()) {
            Ok(()) => {
                self.seq += 1;
                crate::observation::record(&self.call_id, &value);
                self.last_event_ms = elapsed;
                self.since_snapshot = 0
            }
            Err(e) => self.error = Some(e),
        }
    }
    /// Last sequence successfully appended.
    pub fn seq(&self) -> u64 {
        self.seq
    }
    /// Filesystem location for the report header.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// First error writing the transcript, if any.
    pub fn error(&self) -> Option<&io::Error> {
        self.error.as_ref()
    }
}

/// Event destination attached to an adapter's parse state.
#[derive(Clone)]
pub struct EventSink {
    journal: Arc<Mutex<Journal>>,
}
impl EventSink {
    /// Share one ordered journal between the run worker and its app controls.
    pub fn new(journal: Journal) -> Self {
        Self {
            journal: Arc::new(Mutex::new(journal)),
        }
    }

    pub(crate) fn journal(&self) -> MutexGuard<'_, Journal> {
        self.journal.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record an event and return the journal cursor.
    pub fn emit(&self, ev: AgentEvent) -> u64 {
        self.emit_at(ev, None)
    }

    pub(crate) fn next_attempt(&self) {
        let mut journal = self.journal();
        journal.attempt = journal.attempt.saturating_add(1);
    }

    pub(crate) fn metadata(&self, mut fields: Value) {
        let mut journal = self.journal();
        if journal.error.is_some() {
            return;
        }
        let elapsed = journal.start.elapsed().as_millis() as u64;
        fields["seq"] = (journal.seq + 1).into();
        fields["t"] = elapsed.into();
        journal.write_event(fields, elapsed, None);
    }

    pub(crate) fn emit_at(&self, ev: AgentEvent, node: Option<&str>) -> u64 {
        let mut journal = self.journal();
        // Keep a recent complete snapshot even through long runs of tool output.
        // Write it before the event so status remains the last line.
        if journal.since_snapshot >= 32 * 1024 && journal.monitor.active() {
            let elapsed = journal.start.elapsed().as_millis() as u64;
            journal.snapshot(elapsed);
        }
        if let Some(id) = node {
            if journal.error.is_none() {
                let elapsed = journal.start.elapsed().as_millis() as u64;
                let mut value = ev.to_json(journal.seq + 1, elapsed, &journal.secrets);
                value["node_id"] = id.into();
                journal.write_event(value, elapsed, Some(&ev));
            }
            journal.seq
        } else {
            journal.append(&ev)
        }
    }

    pub(crate) fn observe(
        &self,
        update: impl FnOnce(&mut crate::telemetry::Recorder, u64) -> bool,
    ) {
        let mut journal = self.journal();
        let elapsed = journal.start.elapsed().as_millis() as u64;
        if update(&mut journal.monitor, elapsed) {
            journal.snapshot(elapsed);
        }
    }
}

/// Read a bounded page, skipping prior lines without decoding their JSON.
pub fn read_events(
    call_id: &str,
    after: u64,
    max_events: usize,
    max_bytes: usize,
) -> io::Result<(Vec<Value>, u64)> {
    let mut reader = BufReader::new(File::open(journal_path(call_id)?)?);
    let mut scratch = Vec::new();
    let mut events = Vec::new();
    let mut cursor = after;
    let mut remaining = max_bytes.min(256 * 1024);
    let mut index = 0;
    while events.len() < max_events.min(1024) && remaining > 0 {
        let Some((line, truncated)) = read_bounded_line(&mut reader, &mut scratch, LINE_LIMIT)?
        else {
            break;
        };
        index += 1;
        if index <= after {
            continue;
        }
        if truncated {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized journal line",
            ));
        }
        if line.len() + 1 > remaining {
            break;
        }
        let value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(err) if err.is_eof() => break, // Writer may still be completing this line.
            Err(err) => return Err(err.into()),
        };
        remaining -= line.len() + 1;
        events.push(value);
        cursor = index;
    }
    Ok((events, cursor))
}

pub fn write_event(out: &mut impl Write, event: &Value) -> io::Result<()> {
    if event["type"] == "monitor" {
        return Ok(());
    }
    let field = |key: &str| event[key].as_str().unwrap_or("");
    let kind = field("type");
    let mut detail = match kind {
        "started" | "transport" => ["harness", "model", "mode", "transport", "steering"]
            .into_iter()
            .filter_map(|key| event[key].as_str().map(|value| format!("{key}={value}")))
            .collect::<Vec<_>>()
            .join(" "),
        "thinking" | "message" | "log" => field("text").into(),
        "tool_call" => format!(
            "{} [{}] {} {}",
            field("id"),
            field("kind"),
            field("title"),
            field("detail")
        ),
        "tool_result" => format!(
            "{} {} {}",
            field("id"),
            if event["ok"] == true { "ok" } else { "failed" },
            field("summary")
        ),
        "file_change" => format!("{} {}", field("change"), field("path")),
        "steer" => format!("{} {}", field("delivery"), field("text")),
        "session" => field("resume").into(),
        "turn" => format!("{} {}", event["turn"], field("state")),
        "status" => format!("{} ({}ms)", field("state"), event["duration_ms"]),
        _ => event.to_string(),
    };
    detail.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    let ms = event["t"].as_u64().unwrap_or_default();
    writeln!(out, "[{ms}ms] {kind} {}", detail.trim_end())?;
    out.flush()
}
