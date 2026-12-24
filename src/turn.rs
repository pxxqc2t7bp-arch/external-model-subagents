//! Private, atomically published conversation snapshots shared by CLI and MCP processes.
use crate::debug_cli::redact_str;
use crate::error::{ErrorKind, RichError};
use crate::stream::{artifact_dir, open_artifact_writer};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);
const REPLY_CAP: usize = 16 * 1024;

fn failure(error: impl std::fmt::Display) -> RichError {
    RichError::new(
        ErrorKind::ExecutionFailed,
        format!("turn snapshot: {error}"),
    )
}

fn publish(name: &str, data: &Value) -> Result<(), RichError> {
    let (tmp, file) =
        open_artifact_writer(&format!("{name}.tmp.{}", std::process::id())).map_err(failure)?;
    let mut writer = BufWriter::new(file);
    crate::protocol::write_json(&mut writer, data).map_err(failure)?;
    writer.flush().map_err(failure)?;
    drop(writer);
    fs::rename(&tmp, tmp.with_file_name(name)).map_err(failure)
}

struct Snapshot {
    data: Value,
    rev: u64,
}

fn read(path: &Path, id: &str, slot: Option<usize>) -> Result<Snapshot, RichError> {
    let invalid = |reason: &str| failure(format!("{}: {reason}", path.display()));
    let file = fs::File::open(path).map_err(|err| invalid(&err.to_string()))?;
    const CAP: u64 = 64 * 1024;
    if file
        .metadata()
        .map_err(|err| invalid(&err.to_string()))?
        .len()
        > CAP
    {
        return Err(invalid("snapshot exceeds 64 KiB"));
    }
    let mut bytes = Vec::new();
    file.take(CAP)
        .read_to_end(&mut bytes)
        .map_err(|err| invalid(&err.to_string()))?;
    let mut data = crate::protocol::read_json(&bytes).map_err(|err| invalid(&err.to_string()))?;
    let fields = data
        .as_object_mut()
        .ok_or_else(|| invalid("invalid snapshot"))?;
    let rev = fields
        .remove("rev")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| invalid("invalid rev"))?;
    let pid = fields
        .remove("pid")
        .and_then(|v| v.as_u64())
        .filter(|pid| (1..=i32::MAX as u64).contains(pid))
        .ok_or_else(|| invalid("invalid pid"))? as u32;
    if !data["state"].is_string() || !data["started_ms"].is_u64() {
        return Err(invalid("invalid state or started_ms"));
    }
    match slot {
        Some(index) if data["slot"] != index => return Err(invalid("invalid slot index")),
        None if data["turn_id"] != id
            || !["cwd", "kind", "prompt"]
                .iter()
                .all(|key| data[*key].is_string())
            || !data["duration_ms"].is_u64()
            || !data["recent_turns"].is_null()
                && !data["recent_turns"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().all(Value::is_object)) =>
        {
            return Err(invalid("invalid turn fields"))
        }
        _ => {}
    }
    let interrupted = data["state"] == "running" && !pid_alive(pid);
    if interrupted {
        data["state"] = "interrupted".into();
    } else if data["state"] == "running" {
        data["duration_ms"] = elapsed(&data).into();
    }
    Ok(Snapshot {
        data,
        rev: rev.wrapping_mul(32) + u64::from(interrupted),
    })
}

fn clipped(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    unsafe {
        libc::kill(pid as i32, 0) == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
}

#[cfg(not(unix))]
pub fn pid_alive(_: u32) -> bool {
    // Without a process probe, retain the published state.
    true
}

fn summary(root: &Value) -> Value {
    json!({"turn_id": root["turn_id"], "title": root["prompt"].as_str().unwrap_or("").chars().take(60).collect::<String>(),
        "kind": root["kind"], "state": root["state"], "started_ms": root["started_ms"]})
}

fn recent(dir: &Path, cwd: &Path) -> io::Result<Vec<Value>> {
    let mut list = Vec::with_capacity(9);
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".turn.json"))
        else {
            continue;
        };
        let Ok(Snapshot { data: root, .. }) = read(&path, id, None) else {
            continue;
        };
        if root["cwd"].as_str().map(Path::new) != Some(cwd) {
            continue;
        }
        let index = list
            .partition_point(|v: &Value| v["started_ms"].as_u64() >= root["started_ms"].as_u64());
        if index < 8 {
            list.insert(index, summary(&root));
            list.truncate(8);
        }
    }
    Ok(list)
}

pub struct Turn {
    pub id: String,
    root: Value,
}

impl Turn {
    pub fn start(
        cwd: &Path,
        kind: &str,
        mode: &str,
        prompt: &str,
        files: &[String],
        secrets: &[String],
    ) -> Result<Self, RichError> {
        let start = crate::usage::now_ms();
        let pid = std::process::id();
        let id = format!("t{start}_{pid}_{}", SEQ.fetch_add(1, Ordering::Relaxed));
        let files: Vec<_> = files
            .iter()
            .take(8)
            .map(|file| {
                let path = Path::new(file);
                let label = if path.is_absolute() {
                    path.strip_prefix(cwd)
                        .ok()
                        .or_else(|| path.file_name().map(Path::new))
                        .unwrap_or(path)
                } else {
                    path
                };
                redact_str(&label.to_string_lossy(), secrets).into_owned()
            })
            .collect();
        let mut root = json!({"turn_id":id,"pid":pid,"cwd":redact_str(&cwd.to_string_lossy(),secrets),"kind":kind,"mode":mode,"state":"running",
            "started_ms":start,"duration_ms":0,"prompt":clipped(&redact_str(prompt,secrets),2048),"files":files,"verdict":null,"rev":1});
        let mut history = recent(&artifact_dir().map_err(failure)?, cwd).map_err(failure)?;
        history.insert(0, summary(&root));
        history.truncate(8);
        root["recent_turns"] = history.into();
        publish(&format!("{id}.turn.json"), &root)?;
        Ok(Self { id, root })
    }

    pub fn finish(
        mut self,
        failed: bool,
        cancelled: bool,
        verdict: Option<&str>,
    ) -> Result<(), RichError> {
        let mut states = Vec::new();
        visit_slots(&artifact_dir().map_err(failure)?, &self.id, |mut slot| {
            states.push(slot.data["state"].take());
        })?;
        let first = states.first().and_then(Value::as_str).unwrap_or("failed");
        let state = if cancelled {
            "cancelled"
        } else if failed
            && states.iter().any(|state| state == "pruned")
            && !states.iter().any(|state| state == "completed")
        {
            "failed"
        } else if states.iter().any(|state| state != first) {
            "partial"
        } else if first == "running" || (failed && first == "completed") {
            "failed"
        } else {
            first
        };
        self.root["state"] = json!(state);
        self.root["recent_turns"][0]["state"] = json!(state);
        self.root["duration_ms"] = json!(elapsed(&self.root));
        self.root["verdict"] = json!(verdict.map(|text| clipped(text, 2048)));
        self.root["rev"] = json!(2);
        publish(&format!("{}.turn.json", self.id), &self.root)
    }
}

fn elapsed(data: &Value) -> u64 {
    crate::usage::now_ms().saturating_sub(data["started_ms"].as_u64().unwrap_or(0))
}

pub enum UiEvent<'a> {
    Phase(&'a str),
    Progress(&'a str),
    CommandStart {
        id: &'a str,
        cmd: &'a str,
    },
    CommandEnd {
        id: &'a str,
        cmd: &'a str,
        exit_code: Option<i64>,
    },
    Edit(&'a str),
    Search(&'a str),
    Error(&'a str),
    ReplyDelta(&'a str),
    ReplyReplace(&'a str),
}

pub struct SlotTracker {
    name: String,
    pub(crate) data: Value,
    draft: String,
    secrets: std::sync::Arc<[String]>,
    last: Instant,
    total: u32,
    rev: u64,
}

impl SlotTracker {
    pub(crate) fn pruned(
        turn: &str,
        slot: usize,
        role: &str,
        reason: &str,
    ) -> Result<(), RichError> {
        publish(
            &format!("{turn}-s{slot}.json"),
            &object!("slot":slot,"role":role,"label":role,
            "state":"pruned","execution_state":"not_started","delivery_state":"not_requested","current":reason,
            "started_ms":crate::usage::now_ms(),"duration_ms":0,"pid":std::process::id(),"rev":1),
        )
    }
    pub(crate) fn set_model(&mut self, model: Option<&str>) {
        let model = model.map(|text| redact_str(text, &self.secrets));
        let harness = self.data["harness"].as_str().unwrap_or("");
        self.data["label"] = model
            .as_deref()
            .map_or_else(|| harness.to_owned(), |name| format!("{harness} · {name}"))
            .into();
        self.data["model"] = json!(model);
    }

    pub(crate) fn start(
        turn: &str,
        slot: usize,
        role: &str,
        call: &str,
        secrets: std::sync::Arc<[String]>,
    ) -> Result<Self, RichError> {
        let mut tracker = Self {
            name: format!("{turn}-s{slot}.json"),
            draft: String::new(),
            secrets,
            last: Instant::now(),
            total: 0,
            rev: 0,
            data: object!("slot":slot,"call_id":call,"role":role,"label":"Routing","harness":Value::Null,"provider":Value::Null,"model":Value::Null,
            "state":"running","execution_state":"running","delivery_state":"not_requested","started_ms":crate::usage::now_ms(),"pid":std::process::id(),"ttft_ms":Value::Null,"steps_total":0,
            "current":"Routing","steps":Vec::<Value>::new(),"reply_truncated":false,"artifact_path":Value::Null,"patch_path":Value::Null,
            "tokens_in":0,"tokens_out":0,"tokens_estimated":false),
        };
        tracker.flush()?;
        Ok(tracker)
    }

    pub(crate) fn mark_first_output(&mut self) {
        self.data["ttft_ms"] = elapsed(&self.data).into();
    }

    pub(crate) fn flush(&mut self) -> Result<(), RichError> {
        self.rev += 1;
        self.data["rev"] = self.rev.into();
        self.data["duration_ms"] = elapsed(&self.data).into();
        let redacted = redact_str(&self.draft, &self.secrets);
        if redacted.len() > REPLY_CAP {
            self.data["reply_truncated"] = true.into();
        }
        self.data["reply_md"] = clipped(&redacted, REPLY_CAP).into();
        crate::debug_cli::redact_secret(&mut self.data, &self.secrets);
        publish(&self.name, &self.data)?;
        self.last = Instant::now();
        Ok(())
    }

    pub fn observe(&mut self, event: UiEvent<'_>) -> Result<(), RichError> {
        use UiEvent::*;
        let (kind, label, id, exit) = match event {
            ReplyDelta(text) | ReplyReplace(text) => {
                if matches!(event, ReplyReplace(_)) {
                    self.draft.clear();
                    self.data["reply_truncated"] = false.into();
                }
                let part = clipped(text, REPLY_CAP - self.draft.len());
                if self.data["reply_truncated"] != true {
                    self.draft.push_str(part);
                }
                if part.len() < text.len() {
                    self.data["reply_truncated"] = true.into();
                }
                if matches!(event, ReplyDelta(_))
                    && self.last.elapsed() < Duration::from_millis(400)
                {
                    return Ok(());
                }
                return self.flush();
            }
            CommandStart { id, cmd } => ("command", cmd, Some(id), None),
            CommandEnd { id, cmd, exit_code } => ("command", cmd, Some(id), exit_code),
            Phase(label) => ("phase", label, None, None),
            Progress(label) => ("progress", label, None, None),
            Edit(label) => ("edit", label, None, None),
            Search(label) => ("search", label, None, None),
            Error(label) => ("error", label, None, None),
        };
        let raw = label.trim();
        let label = raw
            .strip_prefix("/bin/zsh -lc ")
            .or_else(|| raw.strip_prefix("/bin/sh -c "))
            .map_or(raw, |cmd| cmd.trim_matches(['\'', '"']));
        let redacted = redact_str(label, &self.secrets);
        let mut clean = String::new();
        for word in redacted.split_whitespace() {
            if !clean.is_empty() {
                clean.push(' ');
            }
            let part = clipped(word, 160 - clean.len());
            clean.push_str(part);
            if part.len() != word.len() || clean.len() == 160 {
                break;
            }
        }
        let label = clean.as_str();
        let redacted_id = id.map(|id| redact_str(id, &self.secrets));
        let id = redacted_id.as_deref().map(|id| clipped(id, 64));
        self.data["current"] = label.into();
        let steps = self.data["steps"].as_array_mut().expect("slot steps");
        if let Some(step) = id.and_then(|id| steps.iter_mut().find(|s| s["id"] == id)) {
            step["exit_code"] = json!(exit);
            if !label.is_empty() {
                step["label"] = label.into();
            }
        } else {
            self.total += 1;
            if steps.len() == 32 {
                steps.remove(0);
            }
            let id = id.map_or_else(|| format!("s{}", self.total), String::from);
            steps.push(json!({"id":id,"kind":kind,"label":label,"exit_code":exit}));
            self.data["steps_total"] = self.total.into();
        }
        self.flush()
    }
}

fn visit_slots(dir: &Path, id: &str, mut visit: impl FnMut(Snapshot)) -> Result<(), RichError> {
    let prefix = format!("{id}-s");
    for entry in fs::read_dir(dir).map_err(failure)? {
        let entry = entry.map_err(failure)?;
        let name = entry.file_name();
        let Some(suffix) = name
            .to_str()
            .and_then(|s| s.strip_prefix(&prefix))
            .and_then(|s| s.strip_suffix(".json"))
        else {
            continue;
        };
        if let Some(index) = suffix
            .parse::<usize>()
            .ok()
            .filter(|i| *i < 16 && suffix == i.to_string())
        {
            visit(read(&entry.path(), id, Some(index))?);
        }
    }
    Ok(())
}

fn detail(dir: &Path, id: &str) -> Result<(Value, u64), RichError> {
    let Snapshot {
        data: mut root,
        mut rev,
    } = read(&dir.join(format!("{id}.turn.json")), id, None)?;
    let mut slots = Vec::new();
    visit_slots(dir, id, |slot| {
        rev = rev.wrapping_add(slot.rev);
        let pos = slots
            .partition_point(|other: &Value| other["slot"].as_u64() < slot.data["slot"].as_u64());
        let mut data = slot.data;
        if let Some(call) = data["call_id"].as_str().map(str::to_owned) {
            crate::telemetry::enrich(&call, &mut data);
        }
        slots.insert(pos, data);
    })?;
    if root["state"] == "running"
        && slots.iter().any(|s| s["state"] == "interrupted")
        && !slots.iter().any(|s| s["state"] == "running")
    {
        root["state"] = "interrupted".into();
    }
    if root["state"] == "interrupted" {
        if let Some(row) = root["recent_turns"].get_mut(0) {
            row["state"] = "interrupted".into();
        }
    }
    root["slots"] = slots.into();
    Ok((root, rev))
}

pub(crate) fn status(args: &Value, cwd: &Path) -> Result<(Value, String), RichError> {
    let invalid = |msg| RichError::new(ErrorKind::InvalidInput, msg);
    let since = args
        .get("since_rev")
        .map(|value| {
            value
                .as_u64()
                .ok_or_else(|| invalid("since_rev must be an unsigned integer"))
        })
        .transpose()?;
    let dir = artifact_dir().map_err(failure)?;
    if args["view"] == "turn" || args.get("turn_id").is_some() {
        let id = args["turn_id"]
            .as_str()
            .filter(|id| {
                id.starts_with('t')
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            .ok_or_else(|| invalid("invalid turn_id"))?;
        let (turn, rev) = detail(&dir, id)?;
        if since == Some(rev) {
            return Ok((
                json!({"kind":"turn","changed":false,"turn_id":id,"rev":rev}),
                format!("turn={id} unchanged (rev={rev})"),
            ));
        }
        let text = format!(
            "turn={id} state={} slots={} elapsed={}ms",
            turn["state"].as_str().unwrap_or(""),
            turn["slots"].as_array().map_or(0, Vec::len),
            turn["duration_ms"]
        );
        return Ok((
            json!({"kind":"turn","changed":true,"rev":rev,"turn":turn}),
            text,
        ));
    }
    if !args["view"].is_null() && args["view"] != "turns" {
        return Err(invalid("unknown turn view"));
    }
    let mut turns = recent(&dir, cwd).map_err(failure)?;
    let (mut latest, rev) = loop {
        let Some(id) = turns.first().and_then(|row| row["turn_id"].as_str()) else {
            break (Value::Null, 0);
        };
        if let Ok(turn) = detail(&dir, id) {
            break turn;
        }
        turns.remove(0);
    };
    if !latest.is_null() {
        latest["recent_turns"] = json!(turns);
    }
    let text = format!("{} recent turns", turns.len());
    Ok((
        json!({"kind":"turns","cwd":cwd,"rev":rev,"turns":turns,"latest_turn":latest}),
        text,
    ))
}
