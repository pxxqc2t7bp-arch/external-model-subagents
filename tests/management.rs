#![cfg(unix)]
#[path = "common/live.rs"]
pub mod live;
use live::{fixture_cli, server_command, Server};
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    process::Stdio,
    thread,
    time::{Duration, Instant},
};
impl Server {
    fn manage(&mut self, args: Value) -> Value {
        self.tool(500, "dispatch", json!({"manage_run":args}));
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
    let dir = Path::new("/tmp").join(format!("manage-{}", std::process::id()));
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
        server.tool(6, "dispatch", json!({"manage_run":args}));
        assert_eq!(server.result(6)["isError"], true);
    }
    drop(server);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn master_can_steer_a_cli_worker_and_read_its_result_after_exit() {
    let dir = Path::new("/tmp").join(format!("manage-cli-{}", std::process::id()));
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
    let dir = Path::new("/tmp").join(format!("manage-resume-{}", std::process::id()));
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
    server.tool(
        3,
        "dispatch",
        json!({"manage_run":{"action":"resume","call_id":first}}),
    );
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
