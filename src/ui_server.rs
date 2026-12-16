use crate::{control, events, stream, task_info, telemetry, ui_preferences};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const HEADER_BYTES: u64 = 8192;
const BODY_BYTES: usize = 64 * 1024;
const JSON: &str = "application/json; charset=utf-8";
const HTML: &str = "text/html; charset=utf-8";

pub struct UiServer(TcpListener);

pub fn bind(port: u16) -> io::Result<UiServer> {
    TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).map(UiServer)
}

impl UiServer {
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    pub fn serve(self) -> io::Result<()> {
        let connections = Arc::new(AtomicUsize::new(0));
        for stream in self.0.incoming() {
            let stream = stream?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            if connections.load(Ordering::Relaxed) >= 32 {
                let _ = respond(stream, false, Err((503, "too many connections".into())));
                continue;
            }
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            connections.fetch_add(1, Ordering::Relaxed);
            let active = connections.clone();
            if let Err(err) = thread::Builder::new()
                .stack_size(control::THREAD_STACK)
                .spawn(move || {
                    let (head_only, result) = request(&stream);
                    let _ = respond(stream, head_only, result);
                    active.fetch_sub(1, Ordering::Relaxed);
                })
            {
                connections.fetch_sub(1, Ordering::Relaxed);
                eprintln!("ui connection: {err}");
            }
        }
        Ok(())
    }
}

pub fn serve(port: u16) -> i32 {
    let result = bind(port).and_then(|server| {
        eprintln!(
            "ext-models-mcp ui listening on http://{}",
            server.local_addr()?
        );
        server.serve()
    });
    if let Err(err) = result {
        eprintln!("ext-models-mcp ui: {err}");
        return 1;
    }
    0
}

enum Body {
    Json(Value),
    Html(&'static str),
    File(File),
}
type Failure = (u16, String);
type Response = Result<Body, Failure>;

fn respond(stream: TcpStream, head_only: bool, result: Response) -> io::Result<()> {
    let (status, body) = match result {
        Ok(body) => (200, body),
        Err((status, reason)) => (status, Body::Json(json!({"ok":false,"reason":reason}))),
    };
    let phrase = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let content_type = if matches!(body, Body::Json(_)) {
        JSON
    } else {
        HTML
    };
    let mut out = BufWriter::new(stream);
    match body {
        Body::Json(value) => {
            let bytes = serde_json::to_vec(&value)?;
            write!(out, "HTTP/1.1 {status} {phrase}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", bytes.len())?;
            if !head_only {
                out.write_all(&bytes)?;
            }
        }
        Body::Html(html) => {
            write!(out, "HTTP/1.1 {status} {phrase}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", html.len())?;
            if !head_only {
                out.write_all(html.as_bytes())?;
            }
        }
        Body::File(mut file) => {
            let len = file.metadata().map(|m| m.len()).ok();
            write!(out, "HTTP/1.1 {status} {phrase}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nConnection: close\r\n")?;
            if let Some(len) = len {
                write!(out, "Content-Length: {len}\r\n")?;
            }
            out.write_all(b"\r\n")?;
            if !head_only {
                io::copy(&mut file, &mut out)?;
            }
        }
    }
    out.flush()
}

fn bad(err: impl std::fmt::Display) -> Failure {
    (400, err.to_string())
}

fn request(stream: &TcpStream) -> (bool, Response) {
    let mut head_only = false;
    let res = parse_and_route(stream, &mut head_only);
    (head_only, res)
}

fn parse_and_route(stream: &TcpStream, head_only: &mut bool) -> Response {
    let mut reader = BufReader::new(stream);
    let mut header = Vec::new();
    let mut limited = (&mut reader).take(HEADER_BYTES);
    loop {
        let size = limited.read_until(b'\n', &mut header).map_err(bad)?;
        if size == 2 && header.ends_with(b"\r\n\r\n") {
            break;
        }
        if limited.limit() == 0 {
            return Err((431, "headers exceed 8 KiB".into()));
        }
        if size == 0 {
            return Err(bad("incomplete headers"));
        }
    }
    let mut lines = std::str::from_utf8(&header).map_err(bad)?.split("\r\n");
    let mut words = lines.next().unwrap_or_default().split_ascii_whitespace();
    let (Some(method), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(bad("invalid request line"));
    };
    *head_only = method == "HEAD";
    let mut length = None;
    let mut host = None;
    let mut origin = None;
    let mut action_header = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').ok_or_else(|| bad("invalid header"))?;
        let value = value.trim();
        if key.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err(bad("duplicate Content-Length"));
            }
            length = Some(value.parse::<usize>().map_err(bad)?);
        } else if key.eq_ignore_ascii_case("Transfer-Encoding") {
            return Err(bad("Transfer-Encoding not supported"));
        } else if key.eq_ignore_ascii_case("Host") {
            host = Some(value);
        } else if key.eq_ignore_ascii_case("Origin") {
            origin = Some(value);
        } else if key.eq_ignore_ascii_case("X-Ext-Models-Action") {
            action_header = Some(value);
        }
    }
    let local_host =
        host.is_none_or(|h| matches!(h.split(':').next(), Some("127.0.0.1" | "localhost")));
    let allowed_origin = |orig: &str| {
        orig == "null"
            || orig.starts_with("plugin://")
            || orig.starts_with("vscode-webview://")
            || (host.is_some() && orig.strip_prefix("http://") == host)
    };
    if !local_host || (method == "POST" && origin.is_some_and(|orig| !allowed_origin(orig))) {
        return Err((403, "local requests only".into()));
    }
    // A browser form cannot set this header. Never allow a cross-origin
    // simple POST to start a new worker.
    if method == "POST" {
        let path = target.split('?').next().unwrap_or_default();
        let required = match path.rsplit('/').next() {
            Some("resume") => Some("resume"),
            Some("rename" | "ui-preferences") => Some("monitor"),
            _ => None,
        };
        if required.is_some() && (action_header != required || host.is_none()) {
            return Err((403, "missing action header".into()));
        }
    }
    let length = length.unwrap_or(0);
    if length > BODY_BYTES {
        return Err((413, "body exceeds 64 KiB".into()));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).map_err(bad)?;
    route(method, target, &body)
}

fn monitor_error(err: io::Error) -> Failure {
    let code = match err.kind() {
        io::ErrorKind::InvalidInput => 400,
        io::ErrorKind::NotFound => 404,
        io::ErrorKind::InvalidData | io::ErrorKind::AlreadyExists => 409,
        _ => 500,
    };
    (code, "monitor data unavailable".into())
}

fn route(method: &str, target: &str, body: &[u8]) -> Response {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match (method, path) {
        ("GET" | "HEAD", "/") => {
            return match std::env::var_os("EXT_MODELS_UI_HTML").filter(|path| !path.is_empty()) {
                Some(path) => File::open(path)
                    .map(Body::File)
                    .map_err(|err| (500, err.to_string())),
                None => Ok(Body::Html(include_str!("../ui/sidecar.html"))),
            }
        }
        ("GET", "/api/ui-preferences") => {
            return ui_preferences::read()
                .map(Body::Json)
                .map_err(monitor_error)
        }
        ("POST", "/api/ui-preferences") => {
            let patch = serde_json::from_slice(body).map_err(bad)?;
            return ui_preferences::save(patch)
                .map(Body::Json)
                .map_err(monitor_error);
        }
        ("GET", "/api/runs") => {
            return list_runs()
                .map(Body::Json)
                .map_err(|err| (500, err.to_string()))
        }
        _ => (),
    }
    let missing = || (404, "route not found".into());
    let (id, action) = path
        .strip_prefix("/api/runs/")
        .and_then(|rest| rest.rsplit_once('/'))
        .ok_or_else(missing)?;
    if id.is_empty() || stream::safe_call_id(id) != id {
        return Err(bad("invalid call_id"));
    }
    let value = match (method, action) {
        ("GET", "description") => task_info::description(id).map_err(monitor_error)?,
        ("POST", "rename") => {
            let patch: Value = serde_json::from_slice(body).map_err(bad)?;
            let key = patch["run_key"]
                .as_str()
                .ok_or_else(|| bad("missing run_key"))?;
            let name = patch["name"].as_str().ok_or_else(|| bad("missing name"))?;
            task_info::rename(id, key, name).map_err(monitor_error)?
        }
        ("GET", "events") => poll(id, query)?,
        ("POST", "resume") => crate::harness::recovery::launch(id).map_err(|e| (409, e))?,
        ("GET", "artifact") => {
            json!({"ok":true, "text":stream::read_handoff(id, 256 * 1024).map_err(|reason| (404, reason))?})
        }
        ("POST", "steer" | "cancel") => {
            let mut req = json!({"call_id":id,"op":action});
            if action == "steer" {
                let mut input: Value = serde_json::from_slice(body).map_err(bad)?;
                req["text"] = input
                    .get_mut("text")
                    .ok_or_else(|| bad("missing text"))?
                    .take();
                if let Some(interrupt) = input.get_mut("interrupt") {
                    req["interrupt"] = interrupt.take();
                }
            }
            let reply = control::forward_control(id, &req).map_err(|reason| (409, reason))?;
            if reply["ok"] == false {
                return Err((
                    409,
                    reply["reason"]
                        .as_str()
                        .unwrap_or("control rejected")
                        .into(),
                ));
            }
            reply
        }
        _ => return Err(missing()),
    };
    Ok(Body::Json(value))
}

pub(crate) fn disk_status(id: &str, status: Option<&str>) -> String {
    match status {
        Some(state) if state != "running" => state,
        _ if control::parse_call_pid(id).is_some_and(control::pid_alive) => "running",
        _ => "interrupted",
    }
    .into()
}

fn list_runs() -> io::Result<Value> {
    let mut runs: HashMap<String, Value> = control::list_active_runs()
        .into_iter()
        .filter_map(|run| Some((run["call_id"].as_str()?.to_owned(), run)))
        .collect();
    let mut recent = BinaryHeap::new();
    for entry in fs::read_dir(stream::artifact_dir()?)?.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".events.jsonl"))
        else {
            continue;
        };
        if let Ok(mtime) = entry.metadata().and_then(|metadata| metadata.modified()) {
            recent.push(Reverse((mtime, id.to_owned(), entry.path())));
            if recent.len() > 40 {
                recent.pop();
            }
        }
    }
    for Reverse((_, id, path)) in recent.into_sorted_vec() {
        if runs.contains_key(&id) {
            continue;
        }
        if let Some(run) = events::read_disk_summary(&path) {
            let status = disk_status(&id, run.status.as_deref());
            runs.insert(id,json!({"call_id":run.call_id,"group_id":run.group_id,"label":run.label,"task":run.task,"harness":run.harness,"model":run.model,"mode":run.mode,"transport":run.transport,"steering":run.steering,"live_interrupt":false,"status":status,"controllable":false,"seq":run.seq,"updated_ms":run.updated_ms,"duration_ms":run.duration_ms}));
        }
    }
    for (id, run) in &mut runs {
        if !id.is_empty() && stream::safe_call_id(id) == *id {
            task_info::enrich(id, run);
            telemetry::enrich(id, run);
        }
    }
    let mut runs: Vec<_> = runs.into_values().collect();
    runs.sort_by_key(|run| {
        (
            run["status"] != "running",
            Reverse(run["updated_ms"].as_u64()),
        )
    });
    Ok(json!({"runs": runs}))
}

fn poll(id: &str, query: &str) -> Result<Value, Failure> {
    let (mut after, mut wait_ms) = (0u64, 10_000u64);
    for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match key {
            "after" => after = value.parse().map_err(bad)?,
            "wait_ms" => wait_ms = value.parse::<u64>().map_err(bad)?.min(15_000),
            _ => (),
        }
    }
    let path = events::journal_path(id).map_err(|err| (500, err.to_string()))?;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let live = control::find_run(id);
        let (status, latest, controllable) = if let Some(run) = live.as_ref() {
            (
                run["status"].as_str().unwrap_or("running").to_owned(),
                run["seq"].as_u64().unwrap_or(0),
                run["controllable"] == true,
            )
        } else {
            let disk = events::read_disk_summary(&path);
            (
                disk_status(id, disk.as_ref().and_then(|run| run.status.as_deref())),
                disk.map_or(0, |run| run.seq),
                false,
            )
        };
        let (events, seq) = match events::read_events(id, after, 64, BODY_BYTES) {
            Ok(page) => page,
            Err(err) if err.kind() == io::ErrorKind::NotFound && live.is_some() => {
                (Vec::new(), after)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err((404, "run not found".into()))
            }
            Err(err) => return Err((500, err.to_string())),
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let done = status != "running" && seq >= latest;
        if !events.is_empty() || status != "running" || remaining.is_zero() {
            return Ok(
                json!({"events":events, "seq":seq, "done":done, "status":status, "controllable":controllable}),
            );
        }
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}
