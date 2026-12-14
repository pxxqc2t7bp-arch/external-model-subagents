//! Run the actual dispatch worker against a bidirectional, deterministic protocol peer.
use ext_models_mcp::events::read_events;
use ext_models_mcp::harness::execute_dispatch;
use ext_models_mcp::runs::{registry, SteerMsg};
use ext_models_mcp::stream::next_call_id;
use serde_json::{json, Value};
use std::{fs, sync::Arc, thread, time::Duration};

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Live,
    LateSteerAck,
    BetweenTurns,
    HandshakeFails,
    InvalidInitialize,
    StartUnsupported,
    ThreadDisconnect,
    ResumeRejected,
    FastUnset,
    EffortDowngraded,
    SteerUnsupported,
    SteerRejected,
    DisconnectedAfterStart,
    DisconnectedAfterSteer,
}

fn exercise(scenario: Scenario) {
    // Each dispatch scans the local model catalogs under the shared 16 MiB hub heap.
    static DISPATCH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _dispatch = DISPATCH.lock().unwrap_or_else(|e| e.into_inner());
    // /bin/sh resolves "app-server" and "exec" scripts in the target cwd.
    // All tests in this binary use the same Codex executable, as discovery is cached.
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| std::env::set_var("CODEX_BIN", "/bin/sh"));
    let cwd = std::env::temp_dir().join(format!("codex-fixture-{}", next_call_id()));
    fs::create_dir(&cwd).unwrap();
    let mut peer = String::from("set -eu\nprintf '%s\\n' \"$@\" >> app-args\n");
    if scenario == Scenario::BetweenTurns {
        peer.push_str("if test -f release; then turn=turn-b; else turn=turn-a; fi\n");
    }
    // Handshake/turn responses were captured from Codex 0.172.0 with local IDs
    // normalized. Approval and item notifications exercise the supported wire shapes.
    let mut rows: Vec<Value> = include_str!("fixtures/codex-app-server.jsonl")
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
    let mismatch = match scenario {
        Scenario::FastUnset => Some("service_tier"),
        Scenario::EffortDowngraded => Some("effort"),
        _ => None,
    };
    for row in rows {
        if let Some(client) = row["client"].as_str() {
            if client == "turn/steer" {
                if scenario == Scenario::BetweenTurns {
                    continue;
                }
                peer.push_str("touch awaiting-steer\n");
            }
            peer.push_str("IFS= read -r line\nprintf '%s\\n' \"$line\" >> frames\n");
            if mismatch.is_some() && client == "turn/start" {
                break;
            }
            continue;
        }
        let mut message = row["server"].clone();
        if message["id"] == 2 {
            match scenario {
                Scenario::BetweenTurns => {
                    message["result"]["reasoningEffort"] = "ultra".into();
                    message["result"]["serviceTier"] = "priority".into();
                }
                Scenario::SteerUnsupported => {
                    message["result"]["reasoningEffort"] = "xhigh".into();
                    message["result"]["serviceTier"] = "default".into();
                }
                Scenario::FastUnset => message["result"]["serviceTier"] = Value::Null,
                Scenario::EffortDowngraded => message["result"]["reasoningEffort"] = "max".into(),
                _ => {}
            }
        }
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
        "capabilities":"code","timeout_ms":10000});
    if scenario == Scenario::LateSteerAck {
        args["keep_session"] = false.into();
    }
    if scenario == Scenario::Live {
        args["mcps"] = json!(["docs"]);
    }
    if scenario == Scenario::ResumeRejected {
        args["session_id"] = "missing-thread".into();
    }
    match scenario {
        Scenario::BetweenTurns | Scenario::SteerUnsupported => {
            args["effort"] = "ultra".into();
            args["service_tier"] = "fast".into();
            args["targets"] = if scenario == Scenario::BetweenTurns {
                json!([{"harness":"codex"}])
            } else {
                json!([{"harness":"codex","effort":"xhigh","service_tier":"default"}])
            };
        }
        Scenario::FastUnset => args["service_tier"] = "fast".into(),
        Scenario::EffortDowngraded => args["effort"] = "ultra".into(),
        Scenario::LateSteerAck => args["effort"] = "max".into(),
        _ => {}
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
        let (_, runs) = registry().claim_group(&args).expect("registered target");
        runs[0].push_steer(SteerMsg {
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
        mismatch.is_some()
            || matches!(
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
    assert!(frames[0]["params"]["clientInfo"]["name"]
        .as_str()
        .unwrap()
        .contains("codex"));
    let cli = fs::read_to_string(cwd.join("app-args")).unwrap();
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
            assert_eq!(
                frames[2]["params"]["ephemeral"],
                scenario == Scenario::LateSteerAck
            );
        }
        assert_eq!(frames[2]["params"]["cwd"], json!(cwd));
        assert_eq!(frames[2]["params"]["sandbox"], "read-only");
    }
    if let Some(field) = mismatch {
        assert!(report.contains(field), "{report}");
        assert_eq!(frames.len(), 3, "unexpected turn after a settings mismatch");
        assert!(!cwd.join("exec-args").exists());
        fs::remove_dir_all(&cwd).unwrap();
        return;
    }
    let expected = match scenario {
        Scenario::BetweenTurns => Some(("ultra", "priority", 2)),
        Scenario::SteerUnsupported => Some(("xhigh", "default", 1)),
        _ => None,
    };
    for frame in &frames {
        let params = &frame["params"];
        let effort = match frame["method"].as_str() {
            Some("thread/start" | "thread/resume") => &params["config"]["model_reasoning_effort"],
            Some("turn/start") => &params["effort"],
            _ => continue,
        };
        if let Some((level, tier, _)) = expected {
            assert_eq!(effort, level);
            assert_eq!(params["serviceTier"], tier);
        } else {
            assert!(params.get("serviceTier").is_none());
            if scenario == Scenario::LateSteerAck {
                assert_eq!(effort, "max");
            } else {
                assert!(effort.is_null());
            }
        }
    }
    if let Some((level, tier, launches)) = expected {
        let exec = (scenario == Scenario::SteerUnsupported)
            .then(|| fs::read_to_string(cwd.join("exec-args")).unwrap());
        for setting in [
            format!("model_reasoning_effort=\"{level}\""),
            format!("service_tier=\"{tier}\""),
        ] {
            let flag = format!("-c\n{setting}\n");
            assert_eq!(cli.matches(&flag).count(), launches, "{cli}");
            if let Some(args) = &exec {
                assert!(args.contains(&flag), "{args}");
            }
        }
    }
    if !matches!(
        scenario,
        Scenario::HandshakeFails
            | Scenario::InvalidInitialize
            | Scenario::ResumeRejected
            | Scenario::ThreadDisconnect
    ) {
        assert_eq!(frames[3]["method"], "turn/start");
        assert!(frames[3]["params"]["input"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Initial task."));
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
        if scenario == Scenario::Live {
            assert!(events
                .iter()
                .any(|e| e["resume"] == "codex resume thread-a"));
        }
        if scenario == Scenario::LateSteerAck {
            assert!(!events.iter().any(|e| e["type"] == "session"));
        }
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
            assert!(
                report.contains("Codex thread effort=ultra service_tier=priority"),
                "{report}"
            );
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
            if scenario == Scenario::LateSteerAck {
                assert!(
                    report.contains("effort=unreported (requested max)"),
                    "{report}"
                );
            }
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
                assert!(report.contains("Codex settings unverified"), "{report}");
                assert!(!report.contains("Codex thread effort="));
                assert!(
                    !exec_input.contains("Initial task.")
                        && exec_input.contains("Adjust the answer.")
                );
                assert!(fs::read_to_string(cwd.join("exec-args"))
                    .unwrap()
                    .contains("resume\nthread-a"));
            } else {
                assert!(exec_input.contains("Initial task."));
            }
        }
    }
    fs::remove_dir_all(&cwd).unwrap();
}

#[test]
fn live_codex_steer_and_mcp_approval_use_active_turn() {
    exercise(Scenario::Live);
}
#[test]
fn handshake_disconnect_falls_back_to_exec() {
    exercise(Scenario::HandshakeFails);
}
#[test]
fn malformed_initialize_result_falls_back_to_exec() {
    exercise(Scenario::InvalidInitialize);
}
#[test]
fn completed_notification_before_steer_response_waits_for_acknowledgement() {
    exercise(Scenario::LateSteerAck);
}
#[test]
fn unsupported_turn_start_falls_back_to_exec() {
    exercise(Scenario::StartUnsupported);
}
#[test]
fn unsupported_steer_resumes_in_exec_without_replaying_work() {
    exercise(Scenario::SteerUnsupported);
}
#[test]
fn ambiguous_turn_start_disconnect_never_replays() {
    exercise(Scenario::DisconnectedAfterStart);
}

#[test]
fn disconnect_during_thread_handshake_falls_back() {
    exercise(Scenario::ThreadDisconnect);
}
#[test]
fn invalid_resume_is_reported_without_creating_a_thread() {
    exercise(Scenario::ResumeRejected);
}

#[test]
fn explicit_fast_unset_stops_before_turn_without_exec() {
    exercise(Scenario::FastUnset);
}

#[test]
fn ultra_downgraded_to_max_stops_before_turn_without_exec() {
    exercise(Scenario::EffortDowngraded);
}

#[test]
fn disconnect_after_steer_records_uncertain_delivery_without_replay() {
    exercise(Scenario::DisconnectedAfterSteer);
}

#[test]
fn rejected_steer_records_reason_and_finishes_original_turn_without_exec() {
    exercise(Scenario::SteerRejected);
}

#[test]
fn steer_received_after_eof_resumes_app_server_for_next_turn() {
    exercise(Scenario::BetweenTurns);
}
