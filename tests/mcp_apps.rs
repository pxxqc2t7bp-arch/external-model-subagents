use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const URI: &str = "ui://ext-models/run.html";
const MIME: &str = "text/html;profile=mcp-app";

// Keep stdin open during requests, just as an MCP host does. Bound read waits so
// a blocked stdio loop fails the test even while a long poll is outstanding.
struct Server {
    child: Child,
    lines: Receiver<String>,
    pending: BTreeMap<u32, Value>,
}

impl Server {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || loop {
            let mut line = String::new();
            if stdout.read_line(&mut line).unwrap() == 0 || tx.send(line).is_err() {
                break;
            }
        });
        Self {
            child,
            lines,
            pending: BTreeMap::new(),
        }
    }

    fn send(&mut self, id: u32, method: &str, params: Value) {
        let request = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    fn tool(&mut self, id: u32, name: &str, arguments: Value) {
        self.send(
            id,
            "tools/call",
            json!({"name":name, "arguments":arguments}),
        );
    }

    fn next_line(&self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(5))
            .expect("missing RPC response")
    }

    fn result(&mut self, id: u32) -> Value {
        loop {
            if let Some(value) = self.pending.remove(&id) {
                return value;
            }
            let mut msg: Value = serde_json::from_str(&self.next_line()).unwrap();
            let incoming = u32::try_from(msg["id"].as_u64().unwrap()).unwrap();
            assert!(msg["result"].is_object(), "unexpected RPC response: {msg}");
            self.pending.insert(incoming, msg["result"].take());
        }
    }

    fn app_result(&mut self, id: u32) -> Value {
        let result = self.result(id);
        let structured = &result["structuredContent"];
        assert!(structured.is_object(), "{result}");
        assert_eq!(
            result["content"],
            json!([{"type":"text", "text":structured.to_string()}])
        );
        structured.clone()
    }

    fn dispatch_and_attach(&mut self, dispatch: Value) -> Value {
        self.tool(2, "dispatch", dispatch.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.tool(3, "run_attach", json!({"arguments":dispatch}));
            let result = self.app_result(3);
            if result["group_id"].is_string() {
                return result;
            }
            assert_eq!(result, json!({"runs":[]}));
            assert!(
                Instant::now() < deadline,
                "dispatch did not register: {:?}",
                self.pending
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

fn server_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"));
    command.env_remove("EXT_MODELS_MCP_UI");
    command
}

fn advertises_run_view(command: &mut Command, params: Value) -> bool {
    let mut server = Server::start(command);
    server.send(1, "initialize", params);
    server.result(1);
    server.send(2, "tools/list", json!({}));
    let list = server.result(2);
    list["tools"][0]["_meta"] == json!({"ui":{"resourceUri":URI}})
}

#[test]
fn known_mcp_app_hosts_get_the_run_view_without_declaring_it() {
    for name in ["antigravity", "Antigravity-LS"] {
        let params = json!({"capabilities":{}, "clientInfo":{"name":name,"version":"2.37.0"}});
        assert!(advertises_run_view(&mut server_command(), params), "{name}");
    }
    let other = json!({"capabilities":{}, "clientInfo":{"name":"claude-code"}});
    assert!(!advertises_run_view(&mut server_command(), other));
}

#[test]
fn env_override_forces_the_run_view_on_or_off() {
    let plain = json!({"capabilities":{}, "clientInfo":{"name":"claude-code"}});
    let mut on = server_command();
    on.env("EXT_MODELS_MCP_UI", "1");
    assert!(advertises_run_view(&mut on, plain));
    let mut off = server_command();
    off.env("EXT_MODELS_MCP_UI", "off");
    assert!(!advertises_run_view(
        &mut off,
        json!({"capabilities":ui_caps()})
    ));
}

fn ui_caps() -> Value {
    json!({"extensions":{"io.modelcontextprotocol/ui":{}}})
}

#[test]
fn tools_list_without_ui_includes_model_controls() {
    let mut server = Server::start(&mut server_command());
    server.send(
        1,
        "initialize",
        json!({"capabilities":{"extensions":{"other":{}}}}),
    );
    assert_eq!(
        server.result(1)["capabilities"],
        json!({"tools":{}, "resources":{}})
    );
    server.send(2, "tools/list", json!({}));
    assert_eq!(
        server.next_line(),
        include_str!("fixtures/tools-list-no-ui.json")
    );
}

#[test]
fn both_client_capability_fields_negotiate_the_app_tools() {
    for params in [
        json!({"capabilities":ui_caps()}),
        json!({"capabilities":{}, "clientCapabilities":ui_caps()}),
    ] {
        let mut server = Server::start(&mut server_command());
        server.send(1, "initialize", params);
        assert_eq!(
            server.result(1)["capabilities"],
            json!({"tools":{}, "resources":{}})
        );
        server.send(2, "tools/list", json!({}));
        let list = server.result(2);
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 8);
        assert_eq!(tools[0]["name"], "dispatch");
        assert_eq!(tools[0]["_meta"], json!({"ui":{"resourceUri":URI}}));
        assert_eq!(tools[1]["name"], "status");
        assert!(tools[1].get("_meta").is_none());
        assert_eq!(tools[2]["name"], "manage_run");
        assert!(tools[2].get("_meta").is_none());
        for name in [
            "run_attach",
            "run_events",
            "run_steer",
            "run_cancel",
            "run_resume",
        ] {
            let tool = tools[2..].iter().find(|t| t["name"] == name).unwrap();
            assert_eq!(tool["_meta"], json!({"ui":{"visibility":["app"]}}));
        }
    }
}

#[test]
fn run_view_is_an_embedded_mcp_app_resource() {
    let mut server = Server::start(&mut server_command());
    server.send(1, "initialize", json!({"capabilities":ui_caps()}));
    server.result(1);
    server.send(2, "resources/list", json!({}));
    assert_eq!(
        server.result(2),
        json!({"resources":[{"uri":URI, "mimeType":MIME, "name":"Subagent run view"}]})
    );
    server.send(3, "resources/read", json!({"uri":URI}));
    let result = server.result(3);
    let content = &result["contents"][0];
    assert_eq!(content["uri"], URI);
    assert_eq!(content["mimeType"], MIME);
    assert_eq!(content["text"], include_str!("../ui/run.html"));
    assert_eq!(
        content["_meta"],
        json!({"ui":{"csp":{"connectDomains":[], "resourceDomains":[]}}})
    );
}

#[test]
fn live_poll_allows_ping_steer_and_cancel_on_the_same_connection() {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("mcp-apps-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let config_path = dir.join("test-harness.json");
    let sibling_script = "while [ ! -f release ]; do sleep 0.1; done\n\
        i=0; while [ $i -lt 1100 ]; do echo entry; i=$((i+1)); done";
    let config = json!({"harnesses":[
        {"id":"sleeper", "binary":"/bin/sh", "args":["-c", "exec sleep 20"]},
        {"id":"sibling", "binary":"/bin/sh", "args":["-c", sibling_script]}
    ]});
    fs::write(&config_path, config.to_string()).unwrap();
    let mut server = Server::start(
        server_command()
            .current_dir(&dir)
            .env("EXT_MODELS_HARNESSES_FILE", config_path)
            .env("TMPDIR", &dir),
    );
    server.send(1, "initialize", json!({"capabilities":ui_caps()}));
    server.result(1);
    let dispatch =
        json!({"targets":[{"harness":"sleeper"},{"harness":"sibling"}], "prompt":"wait"});
    let fingerprint = json!({"arguments": dispatch});
    let attached = server.dispatch_and_attach(dispatch);
    let call_id = attached["runs"][0]["call_id"].as_str().unwrap();
    let sibling = attached["runs"][1]["call_id"].as_str().unwrap();
    let runs = json!([
        {"call_id":call_id, "status":"running", "label":"Target #1"},
        {"call_id":sibling, "status":"running", "label":"Target #2"}
    ]);
    assert_eq!(attached["runs"], runs);
    server.tool(4, "run_attach", fingerprint);
    assert_eq!(server.app_result(4), json!({"runs":[]}));
    server.tool(
        5,
        "run_events",
        json!({"call_id":call_id,"after":0,"wait_ms":0}),
    );
    let initial = server.app_result(5);
    assert_eq!(initial["events"][0]["type"], "started");
    assert_eq!(initial["done"], false);
    assert_eq!(initial["runs"], runs);

    server.tool(
        6,
        "run_events",
        json!({"call_id":call_id,"after":initial["seq"],"wait_ms":25000}),
    );
    server.send(7, "ping", json!({}));
    assert_eq!(server.result(7), json!({}));
    server.tool(
        8,
        "run_steer",
        json!({"call_id":call_id, "text":"check tests", "interrupt":false}),
    );
    assert_eq!(
        server.app_result(8),
        json!({"ok":true, "delivery":"queued"})
    );
    let page = server.app_result(6);
    let steer = &page["events"][0];
    assert_eq!(steer["type"], "steer");
    assert_eq!(steer["text"], "check tests");
    assert_eq!(steer["delivery"], "queued");
    assert_eq!(
        steer["seq"].as_u64().unwrap(),
        initial["seq"].as_u64().unwrap() + 1
    );
    assert_eq!(page["seq"], steer["seq"]);

    server.tool(9, "run_cancel", json!({"call_id":call_id}));
    assert_eq!(server.app_result(9), json!({"ok":true}));
    server.tool(
        10,
        "run_events",
        json!({"call_id":call_id,"after":page["seq"]}),
    );
    let terminal = server.app_result(10);
    assert_eq!(terminal["done"], true);
    assert_eq!(terminal["runs"][0]["status"], "cancelled");
    let last = terminal["events"].as_array().unwrap().last().unwrap();
    assert_eq!(last["type"], "status");
    assert_eq!(last["state"], "cancelled");
    assert_eq!(terminal["runs"][1]["status"], "running");

    // The sibling can finish independently. A completed target can have unread pages.
    fs::write(dir.join("release"), "").unwrap();
    assert_eq!(server.result(2)["isError"], false);
    let mut cursor = 0u64;
    loop {
        server.tool(11, "run_events", json!({"call_id":sibling, "after":cursor}));
        let page = server.app_result(11);
        assert_eq!(page["runs"][1]["status"], "completed");
        let events = page["events"].as_array().unwrap();
        assert!(!events.is_empty());
        if cursor == 0 {
            assert_eq!(page["done"], false);
        }
        for event in events {
            cursor += 1;
            assert_eq!(event["seq"], cursor);
        }
        assert_eq!(page["seq"], cursor);
        if page["done"] == true {
            assert_eq!(events.last().unwrap()["state"], "completed");
            break;
        }
    }
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

fn fixture_cli(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn host_eof_waits_for_dispatch_to_clean_up_its_process_group() {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("host-eof-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let cli = fixture_cli(
        &dir,
        "trae",
        "(trap '' TERM; exec 1>&-; touch ready; sleep 5; touch survived) & wait",
    );
    let mut server = Server::start(
        server_command()
            .current_dir(&dir)
            .env("TRAE_BIN", cli)
            .env("TMPDIR", &dir),
    );
    server.tool(
        2,
        "dispatch",
        json!({"harness":"trae","prompt":"wait","timeout_ms":10000}),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    while !dir.join("ready").exists() {
        assert!(Instant::now() < deadline, "fixture did not start");
        thread::sleep(Duration::from_millis(10));
    }
    drop(server.child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(6);
    while server.child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            server.child.kill().unwrap();
            panic!("MCP server did not exit after host EOF");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let result = server.result(2);
    assert_eq!(result["isError"], true);
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("status=cancelled"));
    assert!(!dir.join("survived").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_children_explain_the_failure_in_each_targets_transcript() {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("diagnostics-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let unlaunchable = dir.join("unlaunchable");
    fs::write(&unlaunchable, "#!/nonexistent/ext-models-interpreter\n").unwrap();
    fs::set_permissions(&unlaunchable, fs::Permissions::from_mode(0o700)).unwrap();
    let config = dir.join("harnesses.json");
    fs::write(&config, json!({"harnesses":[
        {"id":"stderr-cli","binary":"/bin/sh","args":["-c","echo 'sign-in required' >&2; exit 1"]},
        {"id":"spawn-failure","binary":unlaunchable}
    ]}).to_string()).unwrap();
    let mut server = Server::start(
        server_command()
            .current_dir(&dir)
            .env("EXT_MODELS_HARNESSES_FILE", config)
            .env("TMPDIR", &dir),
    );
    server.send(1, "initialize", json!({"capabilities":ui_caps()}));
    server.result(1);
    let attached = server.dispatch_and_attach(json!({
        "targets":[{"harness":"stderr-cli"},{"harness":"spawn-failure"}], "prompt":"check"
    }));
    assert_eq!(server.result(2)["isError"], true);
    let runs = attached["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    for (run, reason) in runs.iter().zip(["sign-in required", "failed to spawn"]) {
        server.tool(4, "run_events", json!({"call_id":run["call_id"]}));
        let page = server.app_result(4);
        let events = page["events"].as_array().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "log" && e["text"].as_str().unwrap().contains(reason)),
            "{page}"
        );
        assert_eq!(events.last().unwrap()["state"], "failed");
        assert_eq!(page["done"], true);
    }
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn three_harness_dispatch_steers_quiet_claude_cancels_trae_and_finishes_zcode() {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("live-claude-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let claude = fixture_cli(
        &dir,
        "claude",
        r#"echo $$ >> processes
printf '%s\n' "$@" > args
IFS= read -r first
for flag in "$@"; do
    if [ "$flag" = "--no-session-persistence" ]; then
        echo '{"type":"result","result":"temporary run","session_id":"session-b"}'
        exit
    fi
done
if [ -f release ]; then
    printf '%s\n' "$first" > resumed-frame
    IFS= read -r resumed
    printf '%s\n' "$resumed" > resumed-steer
    echo '{"type":"result","result":"resumed","session_id":"session-a"}'
    exit
fi
printf '%s\n' "$first" > frames
IFS= read -r second
echo '{"type":"system","subtype":"init","session_id":"session-a"}'
IFS= read -r third
printf '%s\n' "$second" "$third" >> frames
echo '{"type":"result","result":"steering applied","session_id":"session-a"}'
if IFS= read -r unexpected; then exit 5; fi
touch eof
while [ ! -f release ]; do sleep .03; done
"#,
    );
    let trae = fixture_cli(&dir, "trae", "touch trae-ready\nexec sleep 10");
    let zcode = fixture_cli(
        &dir,
        "zcode",
        r#"
for arg in "$@"; do
    case "$arg" in --ephemeral|--browser-use|--no-browser-state) exit 2;; esac
done
while [ ! -f release ]; do sleep .03; done
echo '{"result":"ZCode finished","sessionId":"sess_zcode"}'"#,
    );
    let mut server = Server::start(
        server_command()
            .current_dir(&dir)
            .env("CLAUDE_BIN", claude)
            .env("TRAE_BIN", trae)
            .env("ZCODE_BIN", zcode)
            .env("EXT_MODELS_MAX_JOBS", "3")
            .env("TMPDIR", &dir),
    );
    server.send(1, "initialize", json!({"capabilities":ui_caps()}));
    server.result(1);
    let attached = server.dispatch_and_attach(json!({
        "targets":[{"harness":"claude"},{"harness":"trae"},{"harness":"zcode"}],
        "prompt":"begin", "timeout_ms":5000
    }));
    assert_eq!(attached["runs"].as_array().unwrap().len(), 3);
    let id = &attached["runs"][0]["call_id"];
    let steers = ["apply this\nsecond line", "then verify"];
    server.tool(4, "run_steer", json!({"call_id":id, "text":steers[0]}));
    assert_eq!(server.app_result(4)["ok"], true);
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut cursor = 0;
    loop {
        server.tool(
            9,
            "run_events",
            json!({"call_id":id, "after":cursor,"wait_ms":200}),
        );
        let page = server.app_result(9);
        if page["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "log" && e["text"] == "0 tools")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Claude never received pre-init steer"
        );
        cursor = page["seq"].as_u64().unwrap();
    }
    server.tool(4, "run_steer", json!({"call_id":id, "text":steers[1]}));
    assert_eq!(server.app_result(4)["ok"], true);
    while !dir.join("eof").exists() || !dir.join("trae-ready").exists() {
        assert!(
            Instant::now() < deadline,
            "steer frames or EOF did not reach the running process"
        );
        thread::sleep(Duration::from_millis(10));
    }
    server.tool(5, "run_steer", json!({"call_id":id,"text":"late input"}));
    assert_eq!(server.app_result(5)["ok"], false);
    server.tool(
        8,
        "run_cancel",
        json!({"call_id":attached["runs"][1]["call_id"]}),
    );
    assert_eq!(server.app_result(8)["ok"], true);
    fs::write(dir.join("release"), "").unwrap();
    let result = server.result(2);
    assert_eq!(result["isError"], false, "{result}");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("steering applied"));
    assert_eq!(
        fs::read_to_string(dir.join("processes"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let args = fs::read_to_string(dir.join("args")).unwrap();
    assert!(args.contains("--input-format\nstream-json\n"));
    let frames: Vec<Value> = fs::read_to_string(dir.join("frames"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(args.contains("--name\n[Antigravity] begin\n"));
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[1]["session_id"], "");
    assert_eq!(frames[2]["session_id"], "session-a");
    for (frame, text) in frames[1..].iter().zip(steers) {
        assert_eq!(frame["message"]["content"], text);
    }
    server.tool(6, "run_events", json!({"call_id":id}));
    let page = server.app_result(6);
    let events = page["events"].as_array().unwrap();
    assert_eq!(page["runs"][1]["status"], "cancelled");
    assert_eq!(page["runs"][2]["status"], "completed");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("ZCode finished"));
    assert_eq!(events[0]["steering"], "live");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["delivery"] == "live")
            .map(|e| e["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        steers
    );
    assert_eq!(events.last().unwrap()["state"], "completed");
    assert!(events
        .iter()
        .any(|e| e["type"] == "session" && e["resume"] == "claude --resume session-a"));
    server.tool(
        11,
        "run_events",
        json!({"call_id":attached["runs"][2]["call_id"]}),
    );
    let z_events = server.app_result(11);
    assert!(z_events["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["resume"] == "zcode --resume sess_zcode"));
    // A temporary run reports its own ID without replacing the last resumable session.
    server.tool(
        10,
        "dispatch",
        json!({"harness":"claude", "prompt":"temporary", "keep_session":false, "timeout_ms":5000}),
    );
    let temporary = server.result(10);
    assert_eq!(temporary["isError"], false);
    assert!(temporary["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("session_id=session-b"));
    assert!(temporary["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("session=temporary"));
    server.tool(
        12,
        "dispatch",
        json!({"harness":"trae","prompt":"private","keep_session":false}),
    );
    assert_eq!(server.result(12)["isError"], true);
    let resumed_run = server.dispatch_and_attach(json!({
        "harness":"claude", "prompt":"continue", "resume":"last", "timeout_ms":5000
    }));
    server.tool(
        7,
        "run_steer",
        json!({"call_id":resumed_run["runs"][0]["call_id"], "text":"before init"}),
    );
    assert_eq!(server.app_result(7)["ok"], true);
    assert_eq!(server.result(2)["isError"], false);
    assert!(fs::read_to_string(dir.join("args"))
        .unwrap()
        .contains("--resume\nsession-a\n"));
    let resumed: Value =
        serde_json::from_slice(&fs::read(dir.join("resumed-frame")).unwrap()).unwrap();
    assert!(!fs::read_to_string(dir.join("args"))
        .unwrap()
        .contains("--name"));
    assert_eq!(resumed["session_id"], "session-a");
    let resumed_steer: Value =
        serde_json::from_slice(&fs::read(dir.join("resumed-steer")).unwrap()).unwrap();
    assert_eq!(resumed_steer["session_id"], "session-a");
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn claude_accepts_more_steering_during_a_followup_and_closes_after_merged_inputs() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("claude-replay-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let peer = fixture_cli(
        &dir,
        "claude",
        r#"replay() {
    uuid=$(printf '%s\n' "$1" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
    test -n "$uuid"
    printf '{"type":"user","isReplay":true,"uuid":"%s","session_id":"peer-id"}\n' "$uuid"
}
printf '%s\n' "$@" > args
IFS= read -r a
replay "$a"
IFS= read -r b
echo '{"type":"result","result":"initial reply","session_id":"peer-id"}'
IFS= read -r c
printf '%s\n' "$a" "$b" "$c" > inputs
replay "$b"
replay "$c"
echo '{"type":"result","result":"combined reply","session_id":"peer-id"}'
if IFS= read -r extra; then exit 9; fi"#,
    );
    let mut server = Server::start(
        server_command()
            .current_dir(&dir)
            .env("CLAUDE_BIN", peer)
            .env("TMPDIR", &dir),
    );
    server.send(1, "initialize", json!({"capabilities":ui_caps()}));
    server.result(1);
    let attached = server.dispatch_and_attach(json!({
        "harness":"claude", "prompt":"initial", "session_id":"requested-id", "timeout_ms":5000
    }));
    let id = &attached["runs"][0]["call_id"];
    server.tool(
        4,
        "run_steer",
        json!({"call_id":id,"text":"first followup"}),
    );
    assert_eq!(server.app_result(4)["ok"], true);
    let mut cursor = 0;
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        server.tool(
            5,
            "run_events",
            json!({"call_id":id,"after":cursor,"wait_ms":100}),
        );
        let page = server.app_result(5);
        if page["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "turn" && e["turn"] == 1)
        {
            break;
        }
        assert!(Instant::now() < deadline);
        cursor = page["seq"].as_u64().unwrap();
    }
    server.tool(
        6,
        "run_steer",
        json!({"call_id":id,"text":"second followup"}),
    );
    assert_eq!(server.app_result(6)["ok"], true);
    let result = server.result(2);
    assert_eq!(result["isError"], false, "{result}");
    let report = result["content"][0]["text"].as_str().unwrap();
    assert!(report.contains("combined reply") && report.contains("session_id=requested-id"));
    assert!(fs::read_to_string(dir.join("args"))
        .unwrap()
        .contains("--replay-user-messages"));
    let inputs: Vec<Value> = fs::read_to_string(dir.join("inputs"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(inputs.len(), 3);
    for input in &inputs {
        assert_eq!(input["session_id"], "requested-id");
        assert_eq!(input["uuid"].as_str().unwrap().len(), 36);
    }
    assert_ne!(inputs[0]["uuid"], inputs[1]["uuid"]);
    assert_ne!(inputs[1]["uuid"], inputs[2]["uuid"]);
    assert_eq!(inputs[1]["message"]["content"], "first followup");
    assert_eq!(inputs[2]["message"]["content"], "second followup");
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn queued_cli_steers_are_delivered_after_the_active_process_completes() {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("next-turn-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let config = dir.join("harnesses.json");
    let script = r#"set -eu
if [ -f first ]; then
    cat > followup
    echo '{"reply":"updated answer"}'
else
    cat > first
    while [ ! -f release ]; do sleep .03; done
    echo '{"reply":"first answer"}'
fi"#;
    fs::write(
        &config,
        json!({"harnesses":[{
            "id":"queued", "binary":"/bin/sh", "args":["-c",script], "json_result_field":"reply"
        }]})
        .to_string(),
    )
    .unwrap();
    let mut server = Server::start(
        server_command()
            .current_dir(&dir)
            .env("EXT_MODELS_HARNESSES_FILE", config)
            .env("TMPDIR", &dir),
    );
    server.send(1, "initialize", json!({"capabilities":ui_caps()}));
    server.result(1);
    let attached = server.dispatch_and_attach(json!({
        "harness":"queued", "prompt":"initial request", "timeout_ms":5000
    }));
    let id = &attached["runs"][0]["call_id"];
    for text in ["update tests", "then summarize"] {
        server.tool(4, "run_steer", json!({"call_id":id,"text":text}));
        assert_eq!(server.app_result(4)["ok"], true);
    }
    assert!(!dir.join("followup").exists());
    fs::write(dir.join("release"), "").unwrap();
    let result = server.result(2);
    assert_eq!(result["isError"], false, "{result}");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("updated answer"));
    let prompt = fs::read_to_string(dir.join("followup")).unwrap();
    assert!(prompt.contains("first answer"));
    assert!(prompt.ends_with("update tests\n\nthen summarize"));
    server.tool(5, "run_events", json!({"call_id":id}));
    let page = server.app_result(5);
    assert_eq!(
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["delivery"] == "next_turn")
            .count(),
        2
    );
    drop(server);
    // The same target remains watchable from a separate process after the MCP server exits.
    let watch = Command::new(env!("CARGO_BIN_EXE_ext-models"))
        .args(["watch", id.as_str().unwrap()])
        .env("TMPDIR", &dir)
        .output()
        .unwrap();
    assert!(watch.status.success());
    let transcript = String::from_utf8(watch.stdout).unwrap();
    let replies: Vec<_> = transcript
        .lines()
        .filter_map(|line| line.split_once("] message ").map(|(_, text)| text))
        .collect();
    assert_eq!(replies, ["first answer", "updated answer"]);
    assert!(transcript
        .lines()
        .last()
        .unwrap()
        .contains("] status completed "));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn app_continuation_is_single_use_and_ignores_caller_supplied_settings() {
    let dir = std::env::temp_dir().join(format!("resume-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let peer = fixture_cli(
        &dir,
        "codex",
        r#"
if test "$1" = app-server; then exit 1; fi
echo "$@" >> calls
cat >> prompts
echo '{"type":"thread.started","thread_id":"known-session"}'
echo '{"type":"turn.started"}'
case "$*" in
    *"resume known-session -"*) echo '{"type":"item.completed","item":{"type":"agent_message","text":"recovered"}}'
        echo '{"type":"turn.completed"}';;
    *) echo '{"type":"turn.failed","error":{"message":"interrupted"}}';;
esac"#,
    );
    let mut command = server_command();
    command
        .env("TMPDIR", &dir)
        .env("HOME", &dir)
        .env("CODEX_BIN", peer);
    let mut server = Server::start(&mut command);
    server.send(1, "initialize", json!({"capabilities":ui_caps()}));
    server.result(1);
    let attached = server.dispatch_and_attach(json!({"cwd":dir,"harness":"codex","prompt":"original-user-input","mode":"plan","effort":"high","service_tier":"default"}));
    let id = &attached["group_id"];
    let first = server.result(2);
    assert_eq!(first["isError"], true);
    assert!(first["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("--session known-session"));
    server.tool(
        4,
        "run_resume",
        json!({"call_id":id,"mode":"full","prompt":"untrusted","session_id":"wrong-session"}),
    );
    let resumed = server.app_result(4);
    assert_eq!(resumed["ok"], true);
    let next = &resumed["call_id"];
    assert_ne!(next, id);
    server.tool(5, "run_resume", json!({"call_id":id}));
    assert_eq!(server.result(5)["isError"], true);
    let mut after = 0;
    let mut events = vec![];
    for i in 6..24 {
        server.tool(i, "run_events", json!({"call_id":next,"after":after}));
        let data = server.app_result(i);
        after = data["seq"].as_u64().unwrap();
        events.extend_from_slice(data["events"].as_array().unwrap());
        if data["done"] == true {
            break;
        }
    }
    assert_eq!(events.last().unwrap()["state"], "completed");
    assert!(events.iter().any(|e| e["text"] == "recovered"));
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 2);
    for flag in [
        "-s read-only",
        "model_reasoning_effort=\"high\"",
        "service_tier=\"default\"",
    ] {
        assert_eq!(calls.matches(flag).count(), 2, "{calls}");
    }
    let inputs = fs::read_to_string(dir.join("prompts")).unwrap();
    assert_eq!(inputs.matches("original-user-input").count(), 1);
    assert!(!inputs.contains("untrusted"));
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

impl Server {
    fn manage(&mut self, args: Value) -> Value {
        self.tool(500, "manage_run", args);
        let result = self.result(500);
        assert_ne!(result["isError"], true, "{result}");
        result["structuredContent"].clone()
    }

    fn drain_managed(&mut self, id: &Value, mut after: u64) -> Vec<Value> {
        let mut events = vec![];
        let deadline = Instant::now() + Duration::from_secs(7);
        loop {
            let page =
                self.manage(json!({"action":"inspect","call_id":id,"after":after,"wait_ms":1000}));
            events.extend_from_slice(page["events"].as_array().unwrap());
            after = page["seq"].as_u64().unwrap();
            if page["done"] == true {
                return events;
            }
            assert!(Instant::now() < deadline, "{page}");
        }
    }
}

#[test]
fn master_controls_background_targets_without_an_app() {
    let dir = std::env::temp_dir().join(format!("manage-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let peer = fixture_cli(
        &dir,
        "codex",
        r#"
test "$1" = app-server
IFS= read -r init
echo '{"id":1,"result":{"userAgent":"fixture"}}'
IFS= read -r initialized
IFS= read -r start
echo '{"id":2,"result":{"thread":{"id":"codex-a"}}}'
IFS= read -r turn
echo '{"id":3,"result":{"turn":{"id":"turn-a"}}}'
IFS= read -r rename
echo '{"method":"item/completed","params":{"threadId":"codex-a","turnId":"turn-a","item":{"type":"reasoning","summary":["hidden-thought"]}}}'
echo '{"method":"item/completed","params":{"threadId":"codex-a","turnId":"turn-a","item":{"type":"agentMessage","text":"first finding"}}}'
IFS= read -r steer
printf '%s\n' "$steer" > steer
echo '{"id":4,"result":{"turnId":"turn-a"}}'
echo '{"method":"item/completed","params":{"threadId":"codex-a","turnId":"turn-a","item":{"type":"agentMessage","text":"corrected answer"}}}'
echo '{"method":"turn/completed","params":{"threadId":"codex-a","turn":{"id":"turn-a","status":"completed"}}}'
cat >/dev/null
"#,
    );
    let config = dir.join("harnesses.json");
    fs::write(
        &config,
        json!({"harnesses":[{"id":"waiting","binary":"/bin/sh","args":["-c","exec sleep 15"]}]})
            .to_string(),
    )
    .unwrap();
    let mut server = Server::start(
        server_command()
            .env("EXT_MODELS_MCP_UI", "off")
            .env("CODEX_BIN", peer)
            .env("EXT_MODELS_HARNESSES_FILE", config)
            .env("HOME", &dir)
            .env("TMPDIR", &dir),
    );
    server.send(1, "initialize", json!({"capabilities":{}}));
    server.result(1);
    server.tool(
        2,
        "dispatch",
        json!({"cwd":dir,"prompt":"read the task","background":true,"timeout_ms":15000,
        "targets":[{"harness":"unknown-bogus"},{"harness":"codex"},{"harness":"waiting"}]}),
    );
    let receipt = server.app_result(2);
    assert_eq!(receipt["rejected"][0]["index"], 1, "{receipt}");
    assert_eq!(receipt["runs"].as_array().unwrap().len(), 2);
    let first = &receipt["runs"][0]["call_id"];
    let second = &receipt["runs"][1]["call_id"];
    let listed = server.manage(json!({"action":"list"}));
    assert_eq!(listed["total"], 2);
    let mut cursor = 0;
    for _ in 0..6 {
        let page = server
            .manage(json!({"action":"inspect","call_id":first,"after":cursor,"wait_ms":1000}));
        assert!(!page.to_string().contains("hidden-thought"));
        cursor = page["seq"].as_u64().unwrap();
        if page.to_string().contains("first finding") {
            break;
        }
    }
    let ack =
        server.manage(json!({"action":"steer","call_id":first,"text":"Use the verified finding."}));
    assert_eq!(ack["delivery"], "queued");
    assert_eq!(ack["steering"], "live");
    assert!(ack["seq"].as_u64().unwrap() > cursor);
    let cancelled = server.manage(json!({"action":"cancel","call_id":second}));
    assert_eq!(cancelled["cancellation_requested"], true);
    let live = server.drain_managed(first, ack["seq"].as_u64().unwrap());
    assert!(live.iter().any(|e| e["delivery"] == "live"));
    assert_eq!(live.last().unwrap()["state"], "completed");
    let wire: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("steer")).unwrap()).unwrap();
    assert_eq!(wire["method"], "turn/steer");
    assert_eq!(
        wire["params"]["input"][0]["text"],
        "Use the verified finding."
    );
    assert_eq!(
        server.drain_managed(second, 0).last().unwrap()["state"],
        "cancelled"
    );
    let result = server.manage(json!({"action":"result","call_id":first}));
    assert_eq!(result["session_id"], "codex-a");
    assert!(result["text"]
        .as_str()
        .unwrap()
        .contains("corrected answer"));
    assert_eq!(server.manage(json!({"action":"list"}))["total"], 0);
    for args in [
        json!({"action":"steer","call_id":first,"text":"late"}),
        json!({"action":"cancel","call_id":"../unexpected"}),
        json!({"action":"resume","call_id":second}),
        json!({"action":"inspect","call_id":first,"after":-1}),
        json!({"action":"cancel","call_id":first,"op":"steer"}),
    ] {
        server.tool(6, "manage_run", args);
        assert_eq!(server.result(6)["isError"], true);
    }
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn master_can_steer_a_cli_worker_and_read_its_result_after_exit() {
    let dir = std::env::temp_dir().join(format!("manage-cli-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let peer = fixture_cli(
        &dir,
        "codex",
        r#"
if test "$1" = app-server; then exit 1; fi
cat >> prompts
echo '{"type":"thread.started","thread_id":"cli-session"}'
echo '{"type":"turn.started"}'
case "$*" in
    *"resume cli-session -"*) echo '{"type":"item.completed","item":{"type":"agent_message","text":"followed"}}';;
    *) touch ready; while ! test -e release; do sleep 0.05; done;;
esac
echo '{"type":"turn.completed"}'
"#,
    );
    let mut command = server_command();
    command
        .env("TMPDIR", &dir)
        .env("HOME", &dir)
        .env("CODEX_BIN", peer);
    let mut server = Server::start(&mut command);
    let mut worker = server_command()
        .env("TMPDIR", &dir)
        .env("HOME", &dir)
        .env("CODEX_BIN", dir.join("codex"))
        .args([
            "run",
            "--quiet",
            "-H",
            "codex",
            "--timeout-ms",
            "12000",
            "--cwd",
        ])
        .arg(&dir)
        .arg("original task")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let id = json!(format!("c{}_1", worker.id()));
    let deadline = Instant::now() + Duration::from_secs(4);
    while !dir.join("ready").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let info = server.manage(json!({"action":"inspect","call_id":id}));
    assert_eq!(info["run"]["steering"], "next_turn");
    assert_eq!(info["run"]["controllable"], true);
    let ack = server.manage(json!({"action":"steer","call_id":id,"text":"Cross-process guidance"}));
    assert_eq!(ack["delivery"], "queued");
    fs::write(dir.join("release"), "").unwrap();
    assert!(worker.wait().unwrap().success());
    let events = server.drain_managed(&id, 0);
    assert!(events.iter().any(|e| e["delivery"] == "next_turn"));
    let result = server.manage(json!({"action":"result","call_id":id}));
    assert_eq!(result["text"], "followed");
    assert_eq!(result["session_id"], "cli-session");
    let prompts = fs::read_to_string(dir.join("prompts")).unwrap();
    assert_eq!(prompts.matches("original task").count(), 1);
    assert_eq!(prompts.matches("Cross-process guidance").count(), 1);
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn master_resumes_once_and_pages_a_full_utf8_result() {
    let dir = std::env::temp_dir().join(format!("manage-resume-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let answer = "好".repeat(5000) + "。";
    let body = format!("A{answer}");
    fs::write(
        dir.join("reply"),
        json!({"type":"item.completed","item":{"type":"agent_message","text":body}}).to_string()
            + "\n",
    )
    .unwrap();
    let peer = fixture_cli(
        &dir,
        "codex",
        r#"
if test "$1" = app-server; then exit 1; fi
cat >> prompts
echo '{"type":"thread.started","thread_id":"recovered-one"}'
echo '{"type":"turn.started"}'
case "$*" in
    *"resume recovered-one -"*) cat reply; echo '{"type":"turn.completed"}';;
    *) echo '{"type":"turn.failed","error":{"message":"offline"}}';;
esac"#,
    );
    let mut server = Server::start(
        server_command()
            .env("EXT_MODELS_MCP_UI", "off")
            .env("CODEX_BIN", peer)
            .env("HOME", &dir)
            .env("TMPDIR", &dir),
    );
    server.tool(
        1,
        "dispatch",
        json!({"cwd":dir,"prompt":"initial-evidence","background":true,"harness":"codex"}),
    );
    let run = server.app_result(1);
    let first = &run["call_id"];
    assert!(first.is_string());
    let events = server.drain_managed(first, 0);
    assert_eq!(events.last().unwrap()["state"], "failed");
    assert!(!events.iter().any(|e| e.get("continuation").is_some()));
    let report = server.manage(json!({"action":"result","call_id":first}));
    assert_eq!(report["can_resume"], true);
    let resumed = server.manage(json!({"action":"resume","call_id":first}));
    let second = &resumed["call_id"];
    assert_ne!(first, second);
    assert_eq!(
        server.manage(json!({"action":"result","call_id":first}))["can_resume"],
        false
    );
    server.tool(3, "manage_run", json!({"action":"resume","call_id":first}));
    assert_eq!(server.result(3)["isError"], true);
    assert_eq!(
        server.drain_managed(second, 0).last().unwrap()["state"],
        "completed"
    );
    let report = server.manage(json!({"action":"result","call_id":second}));
    assert_eq!(report["source"], "report");
    assert_eq!(report["session_id"], "recovered-one");
    let a = server.manage(json!({"action":"result","call_id":second,"full":true}));
    assert!(a["next_offset"].is_number());
    let b = server
        .manage(json!({"action":"result","call_id":second,"full":true,"offset":a["next_offset"]}));
    assert_eq!(b["next_offset"], Value::Null);
    assert_eq!(
        a["text"].as_str().unwrap().to_owned() + b["text"].as_str().unwrap(),
        body
    );
    assert_eq!(
        fs::read_to_string(dir.join("prompts"))
            .unwrap()
            .matches("initial-evidence")
            .count(),
        1
    );
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}
