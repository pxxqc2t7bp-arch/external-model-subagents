#![cfg(unix)]
use ext_models_mcp::events::Steering;
use ext_models_mcp::harness::doubao_acp::{enabled, run, select_permission_outcome};
use ext_models_mcp::harness::{
    custom, CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use ext_models_mcp::runs::{RunHandle, RunStatus, SteerMsg};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn dummy_handle() -> Arc<RunHandle> {
    Arc::new(RunHandle {
        call_id: "c_acp_1".into(),
        slot: 0,
        turn_id: "g_acp_1".into(),
        fingerprint: Arc::new(json!({})),
        harness: "doubao".into(),
        model: None,
        label: "1".into(),
        task: "acp test".into(),
        mode: "plan".into(),
        transport: Mutex::new("doubao acp".into()),
        started_epoch_ms: 0,
        steering: Steering::NextTurn,
        live_interrupt: false,
        events: None,
        cancel: Arc::new(AtomicBool::new(false)),
        status: Mutex::new(RunStatus::Running),
        steer: Mutex::new(Default::default()),
        steer_cv: Condvar::new(),
        finished_at: Mutex::new(None),
    })
}

fn acp_req(cwd: PathBuf, mode: WorkMode) -> RunRequest {
    RunRequest {
        call_id: "c_acp_1".into(),
        cwd,
        prompt: "first".into(),
        effective_prompt: "first".into(),
        worker_system_patch: None,
        provider: None,
        model: None,
        effort: None,
        service_tier: None,
        mode,
        project_rules: ProjectRulesMode::Smart,
        capabilities: CapabilityMode::Full,
        worktree: false,
        review_base: None,
        session_id: None,
        keep_session: true,
        timeout_ms: 15_000,
        idle_timeout_ms: 15_000,
        max_chars: 8000,
    }
}

#[test]
fn plan_never_grants_permission() {
    let mut params = json!({"options":[{"optionId":"yes","kind":"allow_once"}]});
    assert_eq!(
        select_permission_outcome(Some(&params)),
        json!({"outcome":"cancelled"})
    );
    params["options"]
        .as_array_mut()
        .unwrap()
        .push(json!({"optionId":"no","kind":"reject_once"}));
    assert_eq!(
        select_permission_outcome(Some(&params)),
        json!({"outcome":"selected","optionId":"no"})
    );
}

#[test]
fn custom_doubao_plan_acp() {
    let dir = std::env::temp_dir().join(format!(
        "ext-acp-{}-{}",
        std::process::id(),
        ext_models_mcp::stream::next_call_id()
    ));
    fs::create_dir(&dir).unwrap();
    let script = dir.join("configured-cli");
    fs::write(&script,r#"#!/usr/bin/env python3
import json, os, sys
def read():
    return json.loads(sys.stdin.readline())
def send(**frame):
    print(json.dumps(dict(jsonrpc="2.0", **frame)), flush=True)
def reply(method, **result):
    request = read()
    assert request["method"] == method, request
    send(id=request["id"], result=result)
    return request["params"]
assert sys.argv[1:] == ["acp","serve","-C",sys.argv[4],"--permission-mode","plan","--model","wanted","--effort","xhigh"]
assert os.path.samefile(sys.argv[4], ".")
assert os.environ["DOUBAO_NONINTERACTIVE"] == "1"
assert reply("initialize", protocolVersion=1)["protocolVersion"] == 1
if os.getenv("MOCK_RESUME"):
    assert reply("session/load")["sessionId"] == "s1"
else:
    reply("session/new", sessionId="s1", models=dict(currentModelId="initial"))
for prompt, answer in [("patch\n\nfirst", "one"), ("second", "two")]:
    req = read()
    assert req["method"] == "session/prompt"
    assert req["params"] == dict(sessionId="s1", prompt=[dict(type="text",text=prompt)])
    send(id=99, method="session/request_permission", params=dict(options=[
         dict(kind="allow_once", optionId="yes"), dict(kind="reject_once", optionId="no")]))
    assert read()["result"]["outcome"] == dict(outcome="selected",optionId="no")
    def update(kind, **fields):
        send(method="session/update", params=dict(sessionId="s1",update=dict(sessionUpdate=kind,**fields)))
    update("config_option_update", configOptions=[dict(category="model", currentValue="reported"), dict(id="effort",currentValue="max")])
    for chunk in ["answer ", answer]:
        update("agent_message_chunk",content=dict(type="text",text=chunk))
    send(id=req["id"], result=dict(stopReason="end_turn"))
assert sys.stdin.readline() == ""
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let config = dir.join("harnesses.json");
    fs::write(
        &config,
        json!([{"id":"doubao","binary":script,"args":["exec","--json","{?model:--model}","{?effort:--effort}"]}]).to_string(),
    )
    .unwrap();
    let adapter = custom::load_from_path(&config).pop().unwrap();
    let mut req = acp_req(dir.clone(), WorkMode::Plan);
    req.worker_system_patch = Some("patch".into());
    req.model = Some("wanted".into());
    req.effort = Some("xhigh".into());
    std::env::set_var("EXT_MODELS_DOUBAO_TRANSPORT", "exec");
    assert!(!enabled(adapter.id(), &req));
    std::env::set_var("EXT_MODELS_DOUBAO_TRANSPORT", "acp");
    assert!(enabled(adapter.id(), &req));
    assert!(!enabled("other", &req));
    for resume in [false, true] {
        req.session_id = resume.then(|| "s1".into());
        let mut base = adapter.build_base(&req).unwrap();
        if resume {
            base.envs.push(("MOCK_RESUME".into(), "1".into()));
        }
        let handle = dummy_handle();
        handle.push_steer(SteerMsg {
            queued_seq: Some(1),
            text: "second".into(),
            interrupt: false,
        });
        let mut state = ParseState::new();
        let outcome = run(
            &req,
            &base,
            &mut state,
            &handle,
            Some(Instant::now() + Duration::from_secs(10)),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr_tail);
        assert!(!state.is_error);
        assert_eq!(state.session_id.as_deref(), Some("s1"));
        assert_eq!(state.last_message.as_deref(), Some("answer two"));
        assert_eq!(state.used_model.as_deref(), Some("reported"));
    }
    for mode in [WorkMode::Write, WorkMode::Full] {
        req.mode = mode;
        assert!(!enabled(adapter.id(), &req));
    }
    fs::remove_dir_all(dir).unwrap();
}
