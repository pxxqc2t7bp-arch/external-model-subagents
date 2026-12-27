use crate::{control, events, stream, task_info, telemetry, ui_preferences};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const HEADER_BYTES: u64 = 8192;
const BODY_BYTES: usize = 64 * 1024;
const JSON: &str = "application/json; charset=utf-8";
const HTML: &str = "text/html; charset=utf-8";

struct AdeGateway {
    cwd: PathBuf,
    token: String,
}

fn random_hex() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let random = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    #[cfg(not(unix))]
    let random: io::Result<()> = Err(io::Error::other("using the standard library random seed"));
    if random.is_err() {
        use std::hash::{BuildHasher, RandomState};
        let seed = RandomState::new();
        let mix = (
            ade_core::now_ms(),
            std::process::id(),
            bytes.as_ptr() as usize,
        );
        for (index, chunk) in bytes.chunks_exact_mut(8).enumerate() {
            chunk.copy_from_slice(&seed.hash_one((mix, index)).to_ne_bytes());
        }
    }
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(hex, "{byte:02x}").expect("writing to a string");
    }
    hex
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

fn local_ade_host(host: &str) -> bool {
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|name| {
        host == *name
            || host
                .strip_prefix(name)
                .and_then(|suffix| suffix.strip_prefix(':'))
                .is_some_and(is_valid_port)
    })
}

fn local_ade_origin(origin: &str) -> bool {
    origin.strip_prefix("http://").is_some_and(|authority| {
        authority
            .rsplit_once(':')
            .is_some_and(|(host, port)| {
                matches!(host, "127.0.0.1" | "localhost" | "[::1]") && is_valid_port(port)
            })
    }) || origin.starts_with("vscode-webview://")
}

fn token_matches(expected: &str, supplied: &str) -> bool {
    let supplied = supplied.as_bytes();
    let mut mismatch = expected.len() ^ supplied.len();
    for (index, byte) in expected.bytes().enumerate() {
        mismatch |= usize::from(byte ^ supplied.get(index).copied().unwrap_or(0));
    }
    std::hint::black_box(mismatch) == 0
}

impl AdeGateway {
    fn page(&self) -> Body {
        let nonce = random_hex();
        let mut html = crate::ui_assets::ade().replace("__ADE_NONCE__", &nonce);
        if html.contains("__ADE_BOOTSTRAP_TOKEN__") {
            html = html.replace("__ADE_BOOTSTRAP_TOKEN__", &self.token);
        } else {
            let script = format!(
                "<script nonce=\"{nonce}\">window.__ADE_BOOTSTRAP_TOKEN__=\"{}\";</script>",
                self.token
            );
            let offset = html.find("</head>").unwrap_or(0);
            html.insert_str(offset, &script);
        }
        let csp = format!("default-src 'none'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'nonce-{nonce}'; connect-src 'self' http://127.0.0.1:* http://localhost:*; frame-ancestors 'self' vscode-webview:;");
        Body::AdeHtml(html, csp)
    }
}

pub struct UiServer(TcpListener);

pub fn bind(port: u16) -> io::Result<UiServer> {
    TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).map(UiServer)
}

impl UiServer {
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    pub fn serve(self) -> io::Result<()> {
        let gateway = AdeGateway {
            cwd: std::env::current_dir()?,
            token: random_hex(),
        };
        self.serve_with(Some(Arc::new(gateway)), false)
    }
    pub(crate) fn serve_mode(self, scoped: bool) -> io::Result<()> {
        if scoped {
            self.serve_with(None, true)
        } else {
            self.serve()
        }
    }

    fn serve_with(self, gateway: Option<Arc<AdeGateway>>, scoped: bool) -> io::Result<()> {
        let connections = Arc::new(AtomicUsize::new(0));
        for stream in self.0.incoming() {
            let stream = stream?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            if connections.load(Ordering::Relaxed) >= if scoped { 3 } else { 32 } {
                if let Err(err) = respond(stream, false, Err((503, "too many connections".into())))
                {
                    eprintln!("ui response: {err}");
                }
                continue;
            }
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            connections.fetch_add(1, Ordering::Relaxed);
            let active = connections.clone();
            let gateway = gateway.clone();
            if let Err(err) = thread::Builder::new()
                .stack_size(control::THREAD_STACK)
                .spawn(move || {
                    let (head_only, result) = request(&stream, scoped, gateway.as_deref());
                    if let Err(err) = respond(stream, head_only, result) {
                        eprintln!("ui response: {err}");
                    }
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
    serve_workspace(port, Path::new("."), false)
}

pub fn serve_workspace(port: u16, cwd: &Path, handshake: bool) -> i32 {
    let result = bind(port).and_then(|server| {
        let addr = server.local_addr()?;
        let gateway = Arc::new(AdeGateway {
            cwd: cwd.canonicalize()?,
            token: random_hex(),
        });
        if handshake {
            let mut stdout = io::stdout().lock();
            writeln!(
                stdout,
                "{}",
                json!({"port":addr.port(),"token":gateway.token,
                "url":format!("http://127.0.0.1:{}/ade",addr.port())})
            )?;
            stdout.flush()?;
            if let Err(err) = crate::ade::reconcile_workspace(&gateway.cwd) {
                eprintln!("ADE startup reconciliation: {err}");
            }
        }
        eprintln!("ext-models-mcp ui listening on http://{addr}");
        server.serve_with(Some(gateway), false)
    });
    if let Err(err) = result {
        eprintln!("ext-models-mcp ui: {err}");
        return 1;
    }
    0
}

enum Body {
    Json(Value),
    Html(String),
    AdeHtml(String, String),
    File(File),
}
type Failure = (u16, String);
type Response = Result<Body, Failure>;

fn respond(stream: TcpStream, head_only: bool, result: Response) -> io::Result<()> {
    let (status, body) = match result {
        Ok(body) => (200, body),
        Err((403, reason)) if reason == "forbidden" => {
            (403, Body::Json(json!({"error":"forbidden"})))
        }
        Err((status, reason)) => (status, Body::Json(object!("ok":false,"reason":reason))),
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
    let mut out = BufWriter::new(stream);
    let (data, content_type, csp) = match body {
        Body::Json(value) => (serde_json::to_vec(&value)?, JSON, None),
        Body::Html(html) => (html.into_bytes(), HTML, None),
        Body::AdeHtml(html, csp) => (html.into_bytes(), HTML, Some(csp)),
        Body::File(mut file) => {
            headers(&mut out, status, phrase, HTML, file.metadata()?.len())?;
            out.write_all(b"\r\n")?;
            if !head_only {
                io::copy(&mut file, &mut out)?;
            }
            return out.flush();
        }
    };
    headers(&mut out, status, phrase, content_type, data.len() as u64)?;
    if let Some(csp) = csp {
        write!(out, "Content-Security-Policy: {csp}\r\n")?;
    }
    out.write_all(b"\r\n")?;
    if !head_only {
        out.write_all(&data)?;
    }
    out.flush()
}

fn headers(
    out: &mut impl Write,
    status: u16,
    phrase: &str,
    content_type: &str,
    len: u64,
) -> io::Result<()> {
    write!(out, "HTTP/1.1 {status} {phrase}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\nCache-Control: no-store\r\nConnection: close\r\n")
}

fn bad(err: impl std::fmt::Display) -> Failure {
    (400, err.to_string())
}

fn request(stream: &TcpStream, scoped: bool, gateway: Option<&AdeGateway>) -> (bool, Response) {
    let mut head_only = false;
    let res = parse_and_route(stream, &mut head_only, scoped, gateway);
    (head_only, res)
}

fn parse_and_route(
    stream: &TcpStream,
    head_only: &mut bool,
    scoped: bool,
    gateway: Option<&AdeGateway>,
) -> Response {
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
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let ade_route = path.strip_prefix("/api/ade/");
    let ade_request = gateway.is_some() && (ade_route.is_some() || path == "/ade");
    let forbidden = || (403, "forbidden".into());
    let mut length = None;
    let mut host = None;
    let mut origin = None;
    let mut action = None;
    let mut token = None;
    let mut monitor_header = false;
    let mut resume_header = false;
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
            if host.replace(value).is_some() {
                return Err(if ade_request {
                    forbidden()
                } else {
                    (403, "duplicate Host".into())
                });
            }
        } else if key.eq_ignore_ascii_case("Origin") {
            if origin.replace(value).is_some() {
                return Err(if ade_request {
                    forbidden()
                } else {
                    (403, "duplicate Origin".into())
                });
            }
        } else if key.eq_ignore_ascii_case("X-Ext-Models-Action") {
            if action.replace(value).is_some() && ade_request {
                return Err(forbidden());
            }
            monitor_header = value == "monitor";
            resume_header = value == "resume";
        } else if key.eq_ignore_ascii_case("X-Ext-Models-Token")
            && token.replace(value).is_some()
            && ade_request
        {
            return Err(forbidden());
        }
    }
    if let Some(gateway) = gateway.filter(|_| ade_request) {
        if !host.is_some_and(local_ade_host)
            || origin.is_some_and(|origin| !local_ade_origin(origin))
        {
            return Err(forbidden());
        }
        let reading = matches!(method, "GET" | "HEAD");
        if let Some(route) = ade_route {
            if !reading
                && (action != Some("ade")
                    || !token.is_some_and(|token| token_matches(&gateway.token, token)))
            {
                return Err(forbidden());
            }
            let body = read_body(&mut reader, length)?;
            return crate::ade::http(&gateway.cwd, method, route, query, &body)
                .map(Body::Json)
                .map_err(ade_error);
        }
        return if reading {
            Ok(gateway.page())
        } else {
            Err((404, "route not found".into()))
        };
    }
    let local_host = host.is_none_or(|h| {
        let (name, port) = h
            .split_once(':')
            .map_or((h, None), |(name, port)| (name, Some(port)));
        matches!(name, "127.0.0.1" | "localhost") && port.is_none_or(is_valid_port)
    });
    let allowed_origin = |orig: &str| {
        orig.starts_with("plugin://")
            || orig.starts_with("vscode-webview://")
            || (host.is_some() && orig.strip_prefix("http://") == host)
    };
    if !local_host || origin.is_some_and(|orig| !allowed_origin(orig)) {
        return Err((403, "local requests only".into()));
    }
    if scoped {
        let addr = stream.local_addr().map_err(bad)?.to_string();
        if method != "GET"
            || host != Some(addr.as_str())
            || origin.is_some_and(|v| v.strip_prefix("http://") != host)
        {
            return Err((403, "read-only local view".into()));
        }
        return match crate::observation::route(target) {
            Some(None) => Ok(Body::Html(
                include_str!("../monitor/web/index.html").to_owned(),
            )),
            Some(Some(data)) => Ok(Body::Json(data)),
            None => Err((404, "unknown view".into())),
        };
    }
    // A browser form cannot set this header. Never allow a cross-origin
    // simple POST to start a new worker.
    if method == "POST"
        && target
            .split('?')
            .next()
            .is_some_and(|p| p.ends_with("/resume"))
        && (!resume_header || host.is_none())
    {
        return Err((403, "missing resume action header".into()));
    }
    if method == "POST"
        && matches!(
            target
                .split('?')
                .next()
                .unwrap_or_default()
                .rsplit('/')
                .next(),
            Some("rename" | "ui-preferences" | "reply")
        )
        && (!monitor_header || host.is_none())
    {
        return Err((403, "missing monitor action header".into()));
    }
    let body = read_body(&mut reader, length)?;
    route(method, target, &body)
}

fn read_body(reader: &mut impl Read, length: Option<usize>) -> Result<Vec<u8>, Failure> {
    let length = length.unwrap_or(0);
    if length > BODY_BYTES {
        return Err((413, "body exceeds 64 KiB".into()));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).map_err(bad)?;
    Ok(body)
}

fn ade_error(err: ade_core::AdeError) -> Failure {
    use ade_core::AdeErrorKind;
    let status = match err.kind {
        AdeErrorKind::InvalidInput => 400,
        AdeErrorKind::Forbidden | AdeErrorKind::ScopeViolation => 403,
        AdeErrorKind::NotFound => 404,
        AdeErrorKind::Conflict => 409,
        AdeErrorKind::BudgetExceeded => 413,
        AdeErrorKind::Io | AdeErrorKind::Internal => 500,
    };
    (status, err.to_string())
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
                None => Ok(Body::Html(crate::ui_assets::sidecar())),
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
    if !stream::valid_call_id(id) {
        return Err(bad("invalid call_id"));
    }
    let value = match (method, action) {
        ("GET", "description") => task_info::description(id).map_err(monitor_error)?,
        #[cfg(unix)]
        ("POST", "reply") if id.starts_with("a2a-") => {
            let input: Value = serde_json::from_slice(body).map_err(bad)?;
            let args = json!({"call_id":id, "action":"reply",
                "question_id": input["question_id"], "text":input["text"]});
            crate::a2a::request("manage", &args).map_err(|e| (409, e))?
        }
        ("POST", "rename") => {
            let patch: Value = serde_json::from_slice(body).map_err(bad)?;
            let key = patch["run_key"]
                .as_str()
                .ok_or_else(|| bad("missing run_key"))?;
            let name = patch["name"].as_str().ok_or_else(|| bad("missing name"))?;
            task_info::rename(id, key, name).map_err(monitor_error)?
        }
        ("GET", "diff") => {
            let file_error = |err: io::Error| {
                (
                    if err.kind() == io::ErrorKind::NotFound {
                        404
                    } else {
                        500
                    },
                    err.to_string(),
                )
            };
            let dir = stream::artifact_dir().map_err(file_error)?;
            let manifest = stream::patch_summary(&dir.join(format!("{id}.patch.json")))
                .map_err(file_error)?
                .ok_or_else(missing)?;
            let path = dir.join(format!("{id}.patch"));
            let (text, truncated) =
                stream::patch_preview(&path, stream::DIFF_LIMIT).map_err(file_error)?;
            object!("ok":true,"manifest":manifest,"patch_path":path.to_string_lossy().as_ref(),"diff":text,"truncated":truncated)
        }
        ("GET", "events") => poll(id, query)?,
        ("POST", "resume") => crate::harness::recovery::launch(id).map_err(|e| (409, e))?,
        ("GET", "artifact") => {
            object!("ok":true, "text":stream::read_handoff(id, 256 * 1024,false).map_err(|reason| (404, reason))?)
        }
        ("POST", "steer" | "cancel") => {
            let mut req = object!("call_id":id,"op":action);
            if action == "steer" {
                let mut input: Value = crate::protocol::read_json(body).map_err(bad)?;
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
    let mut recent = Vec::with_capacity(41);
    for entry in fs::read_dir(stream::artifact_dir()?)?.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".events.jsonl"))
        else {
            continue;
        };
        if let Ok(mtime) = entry.metadata().and_then(|metadata| metadata.modified()) {
            let item = (mtime, id.to_owned(), entry.path());
            let pos = recent.partition_point(|other| other > &item);
            if pos < 40 {
                recent.insert(pos, item);
                recent.truncate(40);
            }
        }
    }
    for (_, id, path) in recent {
        if let Some(run) = events::read_disk_summary(&path) {
            let row = runs.entry(id.clone()).or_insert_with(|| {
                let status = disk_status(&id, run.status.as_deref());
                object!("call_id":run.call_id,"group_id":run.group_id,"label":run.label,"task":run.task,"harness":run.harness,"model":run.model,"mode":run.mode,"transport":run.transport,"steering":run.steering,"live_interrupt":false,"status":status,"controllable":false,"seq":run.seq,"updated_ms":run.updated_ms,"duration_ms":run.duration_ms)
            });
            if let Some(key) = run.resume_key {
                row["resume_key"] = key.into();
            }
            if let Some(key) = run
                .session_key
                .or_else(|| run.session_id.as_deref().map(events::session_key))
            {
                row["session_key"] = key.into();
            }
        }
    }
    for (id, run) in &mut runs {
        task_info::enrich(id, run);
        telemetry::enrich(id, run);
    }
    let mut runs: Vec<_> = runs.into_values().collect();
    runs.sort_unstable_by_key(|run| {
        (
            run["status"] != "running",
            Reverse(run["updated_ms"].as_u64()),
        )
    });
    #[cfg(unix)]
    if let Ok(mut tasks) = crate::a2a::request("list", &json!({})) {
        return Ok(object!("runs": runs, "broker": tasks["runs"].take()));
    }
    Ok(object!("runs": runs))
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
                object!("events":events, "seq":seq, "done":done, "status":status, "controllable":controllable),
            );
        }
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}
