//! Run the actual dispatch worker against a bidirectional, deterministic protocol peer.
use ext_models_mcp::events::read_events;
use ext_models_mcp::harness::execute_dispatch;
use ext_models_mcp::runs::{registry, SteerMsg};
use ext_models_mcp::stream::next_call_id;
use serde_json::{json, Value};
use std::{fs, sync::Arc, thread, time::Duration};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Scenario {
    Live,
    LateSteerAck,
    BetweenTurns,
    HandshakeFails,
    InvalidInitialize,
    StartUnsupported,
    ThreadDisconnect,
    ResumeRejected,
    SteerUnsupported,
    SteerRejected,
    DisconnectedAfterStart,
    DisconnectedAfterSteer,
}

pub fn exercise(scenario: Scenario) {
    // /bin/sh resolves "app-server" and "exec" scripts in the target cwd.
    // All tests in this binary use the same Codex executable, as discovery is cached.
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| std::env::set_var("CODEX_BIN", "/bin/sh"));
    let cwd = std::env::temp_dir().join(format!("codex-fixture-{}", next_call_id()));
    fs::create_dir(&cwd).unwrap();
    let mut peer = String::from("set -eu\nprintf '%s\\n' \"$@\" > app-args\n");
    if scenario == Scenario::BetweenTurns {
        peer.push_str("if test -f release; then turn=turn-b; else turn=turn-a; fi\n");
    }
    // Handshake/turn responses were captured from Codex 0.172.0 with local IDs
    // normalized. Approval and item notifications exercise the supported wire shapes.
    let mut rows: Vec<Value> = include_str!("../fixtures/codex-app-server.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    if scenario == Scenario::LateSteerAck {
        let ack = rows
            .iter()
            .position(|row| row["server"]["id"] == 4)
            .unwrap();
        let ack = rows.remove(ack);
        rows.push(ack);
    }
    for row in rows {
        if let Some(client) = row["client"].as_str() {
            if client == "turn/steer" {
                if scenario == Scenario::BetweenTurns {
                    continue;
                }
                peer.push_str("touch awaiting-steer\n");
            }
            peer.push_str("IFS= read -r line\nprintf '%s\\n' \"$line\" >> frames\n");
            continue;
        }
        let mut message = row["server"].clone();
        if scenario == Scenario::BetweenTurns && message["id"] == 4 {
            continue;
        }
        let early_exit = match (scenario, message["id"].as_u64()) {
            (Scenario::HandshakeFails, Some(1)) => {
                peer.push_str("exit 1\n");
                break;
            }
            (Scenario::InvalidInitialize, Some(1)) => {
                peer.push_str("printf '%s\\n' '{\"id\":1,\"result\":{}}'\n");
                break;
            }
            (Scenario::ThreadDisconnect, Some(2))
            | (Scenario::DisconnectedAfterStart, Some(3))
            | (Scenario::DisconnectedAfterSteer, Some(4)) => {
                peer.push_str("exit 0\n");
                break;
            }
            (Scenario::StartUnsupported, Some(3)) | (Scenario::ResumeRejected, Some(2)) => true,
            _ => false,
        };
        if early_exit || scenario == Scenario::SteerUnsupported && message["id"] == 4 {
            message =
                json!({"id":message["id"], "error":{"code":-32601,"message":"Method not found"}});
        }
        if scenario == Scenario::SteerRejected && message["id"] == 4 {
            message = json!({"id":4,"error":{"code":-32000,"message":"Rejected by policy"}});
        }
        if scenario == Scenario::ResumeRejected && early_exit {
            message = json!({"id":2,"error":{"code":-32602,"message":"Unknown thread"}});
        }
        assert!(!message.to_string().contains('\''));
        let mut wire = message.to_string();
        if scenario == Scenario::BetweenTurns {
            wire = wire.replace("turn-a", r#"'"$turn"'"#);
        }
        peer.push_str(&format!("printf '%s\\n' '{wire}'\n"));
        if message["id"] == 3 && !early_exit && scenario != Scenario::LateSteerAck {
            if scenario == Scenario::BetweenTurns {
                peer.push_str("if test ! -f release; then\n");
            }
            peer.push_str("IFS= read -r rename\nprintf '%s\\n' \"$rename\" >> names\n");
            // Old servers may reject naming without invalidating the active turn.
            peer.push_str("echo '{\"id\":\"session-name\",\"error\":{\"code\":-32601}}'\n");
            if scenario == Scenario::BetweenTurns {
                peer.push_str("fi\n");
            }
        }
        if early_exit {
            break;
        }
    }
    peer.push_str("cat > trailing-stdin\n");
    if scenario == Scenario::BetweenTurns {
        // stdin has closed after turn/completed. Keep this process alive until the
        // test queues its follow-up, so the worker cannot race into finalization.
        peer.push_str("if test ! -f release; then touch awaiting-steer; while test ! -f release; do sleep 0.01; done; fi\n");
    }
    fs::write(cwd.join("app-server"), peer).unwrap();
    fs::write(cwd.join("exec"), r#"set -eu
printf '%s\n' "$@" >> exec-args
cat > exec-input
printf '%s\n' '{"type":"turn.started"}' '{"type":"item.completed","item":{"type":"agent_message","text":"Exec reply."}}'
"#).unwrap();
    let mut args = json!({"harness":"codex","cwd":cwd,"prompt":"Initial task.",
        "capabilities":"code","service_tier":"fast","timeout_ms":10000});
    if scenario == Scenario::LateSteerAck {
        args["keep_session"] = false.into();
    }
    if scenario == Scenario::Live {
        args["mcps"] = json!(["docs"]);
        args["project_rules"] = "off".into();
    }
    if scenario == Scenario::ResumeRejected {
        args["session_id"] = "missing-thread".into();
    }
    let dispatch_args = args.clone();
    let worker = thread::spawn(move || execute_dispatch(&dispatch_args, Arc::default()));
    let steers = matches!(
        scenario,
        Scenario::Live
            | Scenario::LateSteerAck
            | Scenario::SteerUnsupported
            | Scenario::SteerRejected
            | Scenario::DisconnectedAfterSteer
    );
    if steers || scenario == Scenario::BetweenTurns {
        for _ in 0..400 {
            if cwd.join("awaiting-steer").exists() || worker.is_finished() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            cwd.join("awaiting-steer").exists(),
            "fixture did not reach the steering boundary"
        );
        let runs = registry().matching_group(&args).expect("registered target");
        runs[0].push_steer(SteerMsg {
            queued_seq: None,
            text: "Adjust the answer.".into(),
            interrupt: false,
        });
        if scenario == Scenario::BetweenTurns {
            fs::write(cwd.join("release"), "").unwrap();
        }
    }
    let (failed, report) = worker.join().unwrap();
    assert_eq!(
        failed,
        matches!(
            scenario,
            Scenario::DisconnectedAfterStart
                | Scenario::ResumeRejected
                | Scenario::DisconnectedAfterSteer
        ),
        "{report}"
    );
    let frames: Vec<Value> = fs::read_to_string(cwd.join("frames"))
        .unwrap()
        .lines()
        .map(|f| serde_json::from_str(f).unwrap())
        .collect();
    assert_eq!(frames[0]["method"], "initialize");
    assert_eq!(frames[0]["params"]["capabilities"]["experimentalApi"], true);
    let cli = fs::read_to_string(cwd.join("app-args")).unwrap();
    assert!(cli.contains("service_tier=\"priority\""));
    assert_eq!(cli.contains("--disable\napps"), scenario != Scenario::Live);
    assert!(cli.contains("notify=[]") && cli.contains("mcp_servers.computer-use.enabled=false"));
    assert_eq!(cli.contains("mcp_servers={}"), scenario != Scenario::Live);
    if !matches!(
        scenario,
        Scenario::HandshakeFails | Scenario::InvalidInitialize
    ) {
        assert_eq!(frames[1]["method"], "initialized");
        if scenario == Scenario::ResumeRejected {
            assert_eq!(frames[2]["method"], "thread/resume");
            assert_eq!(frames[2]["params"]["threadId"], "missing-thread");
        } else {
            assert_eq!(frames[2]["method"], "thread/start");
        }
        assert_eq!(
            frames[2]["params"]["cwd"],
            json!(cwd.canonicalize().unwrap())
        );
        assert_eq!(frames[2]["params"]["sandbox"], "read-only");
        let policy = &frames[2]["params"]["approvalPolicy"]["granular"];
        assert_eq!(policy["sandbox_approval"], false);
        assert_eq!(policy["rules"], false);
        assert_eq!(policy["request_permissions"], false);
        assert_eq!(policy["mcp_elicitations"], true);
        assert_eq!(frames[2]["params"]["serviceTier"], "priority");
    }
    if !matches!(
        scenario,
        Scenario::HandshakeFails
            | Scenario::InvalidInitialize
            | Scenario::ResumeRejected
            | Scenario::ThreadDisconnect
    ) {
        assert_eq!(frames[3]["method"], "turn/start");
        assert_eq!(frames[3]["params"]["serviceTier"], "priority");
        let task = frames[3]["params"]["input"][0]["text"].as_str().unwrap();
        assert!(task.contains("Initial task."));
        assert!(task.contains("Codex sandbox: read-only"));
        assert!(task.contains("do not request elevation"));
        assert!(task.contains("propagate errors"));
        assert!(task.contains("before retrying"));
    }
    if matches!(scenario, Scenario::Live | Scenario::BetweenTurns) {
        let rename: Value =
            serde_json::from_str(&fs::read_to_string(cwd.join("names")).unwrap()).unwrap();
        assert_eq!(rename["method"], "thread/name/set");
        assert_eq!(
            rename["params"],
            json!({"threadId":"thread-a","name":"[Antigravity] Initial task."})
        );
    }
    let call_id = report
        .split("id=")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    if steers {
        assert_eq!(frames[4]["method"], "turn/steer");
        assert_eq!(frames[4]["params"]["expectedTurnId"], "turn-a");
        assert_eq!(frames[4]["params"]["threadId"], "thread-a");
        assert_eq!(
            frames[4]["params"]["input"][0]["text"],
            "Adjust the answer."
        );
        let (events, _) = read_events(call_id, 0, 200, 65536).unwrap();
        let delivery = match scenario {
            Scenario::Live | Scenario::LateSteerAck => "live",
            Scenario::DisconnectedAfterSteer => "unconfirmed",
            Scenario::SteerRejected => "undelivered",
            _ => "next_turn",
        };
        assert_eq!(
            events
                .iter()
                .filter(|v| v["type"] == "steer" && v["delivery"] == delivery)
                .count(),
            1
        );
        if scenario == Scenario::SteerRejected {
            assert!(events.iter().any(|v| v["type"] == "log"
                && v["text"]
                    .as_str()
                    .is_some_and(|line| line.contains("Rejected by policy"))));
            assert!(!events.iter().any(|v| v["type"] == "transport"));
        }
        if scenario != Scenario::DisconnectedAfterSteer {
            let result = |id: &str| &frames.iter().find(|r| r["id"] == id).unwrap()["result"];
            if scenario == Scenario::Live {
                let usage = &events.last().unwrap()["metrics"]["usage"];
                assert_eq!(usage["input_tokens"], 11);
                assert_eq!(usage["output_tokens"], 7);
                assert_eq!(
                    result("approval-1"),
                    &json!({"action":"accept","content":{},"_meta":null})
                );
            } else {
                assert_eq!(result("approval-1")["action"], "decline");
            }
            for id in [
                "ordinary-form",
                "other-server",
                "other-thread",
                "other-turn",
            ] {
                assert_eq!(result(id)["action"], "decline", "{id}");
            }
            assert_eq!(result("command-approval")["decision"], "decline");
            assert!(events
                .iter()
                .any(|v| v["type"] == "tool_call" && v["kind"] == "mcp"));
        }
    }
    match scenario {
        Scenario::BetweenTurns => {
            let turns: Vec<_> = frames
                .iter()
                .filter(|frame| frame["method"] == "turn/start")
                .collect();
            assert_eq!(turns.len(), 2);
            assert_eq!(turns[1]["params"]["input"][0]["text"], "Adjust the answer.");
            assert_eq!(turns[1]["params"]["threadId"], "thread-a");
            assert!(frames
                .iter()
                .any(|v| v["method"] == "thread/resume" && v["params"]["threadId"] == "thread-a"));
            assert!(report.contains("App-server reply."));
            assert!(!cwd.join("exec-input").exists());
        }
        Scenario::Live | Scenario::LateSteerAck | Scenario::SteerRejected => {
            assert!(report.contains("App-server reply."));
            assert!(!cwd.join("exec-input").exists());
        }
        Scenario::ResumeRejected => {
            assert!(report.contains("Unknown thread"));
            assert!(!cwd.join("exec-input").exists());
        }
        Scenario::DisconnectedAfterStart | Scenario::DisconnectedAfterSteer => {
            assert!(report.contains("before turn completion"));
            assert!(!cwd.join("exec-input").exists());
        }
        _ => {
            assert!(report.contains("Exec reply."));
            if scenario == Scenario::StartUnsupported {
                assert!(!report.contains("session_id=thread-a"), "{report}");
            }
            let exec_input = fs::read_to_string(cwd.join("exec-input")).unwrap();
            if scenario == Scenario::SteerUnsupported {
                assert!(
                    !exec_input.contains("Initial task.")
                        && exec_input.contains("Adjust the answer.")
                );
                assert!(fs::read_to_string(cwd.join("exec-args"))
                    .unwrap()
                    .contains("resume\nthread-a"));
            } else {
                assert!(exec_input.contains("Initial task."));
                assert!(exec_input.contains("Codex sandbox: read-only"));
            }
        }
    }
    fs::remove_dir_all(&cwd).unwrap();
}
