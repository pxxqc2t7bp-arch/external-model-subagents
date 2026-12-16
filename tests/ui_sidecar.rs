#![cfg(unix)]

use ext_models_mcp::events::{AgentEvent, EventSink, Journal, Steering};
use ext_models_mcp::runs::{registry, RunHandle, RunStatus};
use ext_models_mcp::{control, ui_server};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn http_req(addr: SocketAddr, req: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).expect("connect ui server");
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (head, body) = raw.split_once("\r\n\r\n").expect("http separator");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_ascii_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("http status");
    (status, head.to_owned(), body.to_owned())
}

fn spawn_ui() -> SocketAddr {
    let server = ui_server::bind(0).expect("bind ui server");
    let addr = server.local_addr().expect("local addr");
    thread::spawn(move || {
        let _ = server.serve();
    });
    addr
}

#[test]
fn sidecar_ui_routes_events_and_cross_process_controls() {
    let _ctl = control::start_server().expect("start control UDS");
    let addr = spawn_ui();

    // 1. GET / serves sidecar HTML
    let (status, head, body) = http_req(
        addr,
        &format!("GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(status, 200);
    assert!(head.contains("text/html"));
    assert!(body.contains("Subagent Monitor"));

    // 2. Invalid call_id returns 400
    let (status, _, _) = http_req(
        addr,
        &format!("GET /api/runs/../events HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(status, 400);

    // 3. Disk-only finished run + live UDS run both appear in /api/runs
    let disk_id = format!("c999999_{}", std::process::id());
    let mut disk_journal = Journal::create(&disk_id).expect("disk journal");
    disk_journal.append(&AgentEvent::Started {
        turn_id: disk_id.clone(),
        slot: 0,
        label: "Target #1".into(),
        task: "historical task".into(),
        harness: "codex".into(),
        model: Some("gpt-test".into()),
        mode: "plan".into(),
        steering: Steering::None,
        transport: "cli".into(),
    });
    disk_journal.append(&AgentEvent::Status {
        execution_state: "completed".into(),
        delivery_state: Default::default(),
        has_patch: false,
        state: "completed".into(),
        duration_ms: 420,
    });
    let disk_path = disk_journal.path().to_owned();
    drop(disk_journal);

    let live_id = format!("c{}_9001", std::process::id());
    let live_journal = Journal::create(&live_id).expect("live journal");
    let live_path = live_journal.path().to_owned();
    let sink = EventSink::new(live_journal);
    sink.emit(AgentEvent::Started {
        slot: 0,
        turn_id: live_id.clone(),
        label: "Target #1".into(),
        task: "live sidecar test".into(),
        harness: "codex".into(),
        model: Some("gpt-6.2-astra".into()),
        mode: "write".into(),
        steering: Steering::Live,
        transport: "codex app-server".into(),
    });
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let handle = Arc::new(RunHandle {
        call_id: live_id.clone(),
        turn_id: live_id.clone(),
        slot: 0,
        fingerprint: json!({"prompt": "live sidecar test"}).into(),
        harness: "codex".into(),
        model: Some("gpt-6.2-astra".into()),
        label: "Target #1".into(),
        task: "live sidecar test".into(),
        mode: "write".into(),
        transport: Mutex::new("codex app-server".into()),
        started_epoch_ms: now_ms,
        steering: Steering::Live,
        live_interrupt: false,
        events: Some(sink.clone()),
        cancel: Default::default(),
        status: Mutex::new(RunStatus::Running),
        steer: Default::default(),
        steer_cv: Default::default(),
        finished_at: Default::default(),
    });
    registry().register(handle.clone());

    let (status, _, body) = http_req(
        addr,
        &format!("GET /api/runs HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(status, 200);
    let runs_json: Value = serde_json::from_str(&body).expect("runs json");
    let runs = runs_json["runs"].as_array().expect("runs array");
    let live_entry = runs
        .iter()
        .find(|r| r["call_id"] == live_id)
        .expect("live run listed");
    assert_eq!(live_entry["status"], "running");
    assert_eq!(live_entry["controllable"], true);
    assert_eq!(live_entry["task"], "live sidecar test");
    let disk_entry = runs
        .iter()
        .find(|r| r["call_id"] == disk_id)
        .expect("disk run listed");
    assert_eq!(disk_entry["status"], "completed");
    assert_eq!(disk_entry["controllable"], false);
    assert_eq!(disk_entry["monitor"]["requested"]["model"], "gpt-test");
    assert!(disk_entry["monitor"]["confirmed"].get("model").is_none());
    let key = disk_entry["run_key"].as_str().unwrap();
    assert!(!key.is_empty());
    let description = || {
        let (status, _, body) = http_req(
            addr,
            &format!("GET /api/runs/{disk_id}/description HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
        );
        assert_eq!(status, 200);
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let original = description();
    assert_eq!(original["complete"], false);
    assert_eq!(original["text"], "historical task");
    let rename = |key: &str, header: &str| {
        let body = serde_json::json!({"name":"历史任务", "run_key":key}).to_string();
        http_req(addr, &format!(
            "POST /api/runs/{disk_id}/rename HTTP/1.1\r\nHost: {addr}\r\n{header}Content-Length: {}\r\n\r\n{body}", body.len()
        ))
    };
    let header = "X-Ext-Models-Action: monitor\r\n";
    assert_eq!(rename(key, "").0, 403);
    assert_eq!(rename("stale", header).0, 409);
    let (code, _, body) = rename(key, header);
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["task_name"],
        "历史任务"
    );
    assert_eq!(description(), original);
    std::fs::remove_file(disk_path.with_file_name(format!("{disk_id}.task-info"))).unwrap();

    // 4. Long-poll wakes up promptly when a new event arrives
    let emitter = sink.clone();
    let emit_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        emitter.emit(AgentEvent::Message {
            text: "hello from worker".into(),
        });
    });
    let (status, _, body) = http_req(
        addr,
        &format!(
            "GET /api/runs/{live_id}/events?after=1&wait_ms=3000 HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    );
    emit_thread.join().unwrap();
    assert_eq!(status, 200);
    let page: Value = serde_json::from_str(&body).expect("events json");
    assert_eq!(page["seq"], 2);
    assert_eq!(page["events"][0]["type"], "message");
    assert_eq!(page["events"][0]["text"], "hello from worker");

    // 5. External POST Origin is rejected (403), plugin:// Origin is accepted
    let steer_body = r#"{"text":"focus on tests","interrupt":false}"#;
    for origin in ["https://evil.example", "null"] {
        let (status, _, _) = http_req(
            addr,
            &format!(
                "POST /api/runs/{live_id}/steer HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{steer_body}",
                steer_body.len()
            ),
        );
        assert_eq!(status, 403);
    }

    let (status, _, body) = http_req(
        addr,
        &format!(
            "POST /api/runs/{live_id}/steer HTTP/1.1\r\nHost: {addr}\r\nOrigin: plugin://external-model-subagents\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{steer_body}",
            steer_body.len()
        ),
    );
    assert_eq!(status, 200, "steer failed: {body}");
    let queued = handle.take_steers();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "focus on tests");

    // 6. Cancel via HTTP -> UDS sets handle.cancel
    let (status, _, body) = http_req(
        addr,
        &format!(
            "POST /api/runs/{live_id}/cancel HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(status, 200, "cancel failed: {body}");
    assert!(handle.cancel.load(Ordering::Acquire));

    handle.set_status(RunStatus::Cancelled);
    let _ = std::fs::remove_file(disk_path);
    let _ = std::fs::remove_file(live_path);
}
