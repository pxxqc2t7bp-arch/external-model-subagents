#![cfg(unix)]
#[path = "common/codex_peer.rs"]
pub mod codex_peer;
#[path = "common/live.rs"]
pub mod live;

use live::{server_command, Server};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};

const SENTINEL: &str = "phase0-synthetic-credential-3b072d";

struct Fixture(PathBuf);
impl Fixture {
    fn new(tag: &str, script: &str) -> Self {
        let dir = PathBuf::from(format!("/tmp/ext-contract-{}-{tag}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("workers.json"),json!({"harnesses":[{"id":"worker","binary":"/bin/sh","args":["-c",script],"json_result_field":"reply"}]}).to_string()).unwrap();
        Self(dir)
    }
    fn command(&self) -> Command {
        let mut cmd = server_command();
        cmd.current_dir(&self.0)
            .env("TMPDIR", &self.0)
            .env("HOME", &self.0)
            .env("EXT_MODELS_MAX_JOBS", "4")
            .env("EXT_MODELS_HARNESSES_FILE", self.0.join("workers.json"))
            .env("PHASE0_TEST_API_KEY", SENTINEL)
            .env_remove("EXT_MODELS_MAX_DEPTH")
            .env_remove("EXT_MODELS_NESTED_DEPTH");
        cmd
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn initialize(server: &mut Server, ui: bool) {
    server.send(1,"initialize",json!({"capabilities":if ui {json!({"extensions":{"io.modelcontextprotocol/ui":{}}})} else {json!({})},"clientInfo":{"name":"contract"}}));
    server.result(1);
}
fn call(server: &mut Server, name: &str, args: Value) -> Value {
    server.tool(50, name, args);
    server.result(50)
}
fn attach(server: &mut Server, args: Value) -> Value {
    call(server, "run_attach", args)["structuredContent"].take()
}
fn events(server: &mut Server, call_id: &Value) -> Value {
    call(server, "run_events", json!({"call_id":call_id,"wait_ms":0}))["structuredContent"].take()
}
fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(result) = poll() {
            return result;
        }
        assert!(Instant::now() < deadline, "fixture timed out");
        thread::sleep(Duration::from_millis(10));
    }
}
fn terminal(server: &mut Server, id: &Value, state: &str) -> Value {
    let page = wait_for(|| {
        let page = events(server, id);
        (page["done"] == true).then_some(page)
    });
    let stream = page["events"].as_array().unwrap();
    let terminal: Vec<_> = stream
        .iter()
        .filter(|ev| ev["type"] == "status" && ev["state"] != "running")
        .collect();
    assert_eq!(terminal.len(), 1, "{page}");
    assert_eq!(terminal[0], stream.last().unwrap());
    assert_eq!(terminal[0]["state"], state);
    terminal[0].clone()
}

#[test]
fn identical_dispatches_are_isolated_across_attach_cancel_and_finish() {
    let fixture = Fixture::new(
        "groups",
        r#"while [ ! -f release ]; do sleep .03; done; echo '{"reply":"finished"}'"#,
    );
    let mut server = Server::start(&mut fixture.command());
    initialize(&mut server, true);
    let args = json!({"prompt":"same","targets":[{"harness":"worker"},{"harness":"worker"}],"timeout_ms":15000});
    let first = server.dispatch_and_attach(args.clone());
    let a = &first["turn_id"];
    server.tool(20, "dispatch", args.clone());
    let b = wait_for(|| {
        fs::read_dir(fixture.0.join("ext-models"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .find_map(|name| {
                let id = name.to_str()?.strip_suffix(".turn.json")?;
                (id != a.as_str().unwrap()).then(|| id.to_owned())
            })
    });
    let second = wait_for(|| {
        let group = attach(&mut server, json!({"turn_id":b}));
        (group["runs"].as_array()?.len() == 2).then_some(group)
    });
    for group in [&first, &second] {
        for (slot, run) in group["runs"].as_array().unwrap().iter().enumerate() {
            assert_eq!(run["turn_id"], group["turn_id"]);
            assert_eq!(run["slot"], slot);
            assert_eq!(
                attach(
                    &mut server,
                    json!({"call_id":run["call_id"],"arguments":args})
                ),
                *group
            );
        }
    }
    for ambiguous in [
        json!({"arguments":args}),
        json!({"turn_id":a,"call_id":second["runs"][0]["call_id"]}),
    ] {
        let error = call(&mut server, "run_attach", ambiguous);
        assert_eq!(error["isError"], true);
        assert!(error.to_string().contains("conflicting"));
    }
    let cancelled = &first["runs"][0]["call_id"];
    let sibling = &first["runs"][1]["call_id"];
    assert_eq!(
        call(&mut server, "run_cancel", json!({"call_id":cancelled}))["structuredContent"]["ok"],
        true
    );
    terminal(&mut server, cancelled, "cancelled");
    assert_eq!(events(&mut server, sibling)["done"], false);
    for run in second["runs"].as_array().unwrap() {
        assert_eq!(events(&mut server, &run["call_id"])["done"], false);
    }
    server.send(99, "notifications/cancelled", json!({"requestId":20}));
    server.result(20);
    for run in second["runs"].as_array().unwrap() {
        terminal(&mut server, &run["call_id"], "cancelled");
    }
    fs::write(fixture.0.join("release"), "").unwrap();
    server.tool(
        21,
        "run_steer",
        json!({"call_id":sibling,"text":"finish now"}),
    );
    server.result(21);
    server.result(2);
    let metrics = terminal(&mut server, sibling, "completed")["metrics"].take();
    assert!(
        metrics["usage"]["total_tokens"].is_number() && metrics["timing"].get("ttft_ms").is_some(),
        "{metrics}"
    );
    assert_eq!(
        call(
            &mut server,
            "run_steer",
            json!({"call_id":sibling,"text":"too late"})
        )["structuredContent"]["ok"],
        false
    );
}

#[test]
fn model_sees_only_dispatch_and_status() {
    for ui in [false, true] {
        let mut server = Server::start(&mut server_command());
        initialize(&mut server, ui);
        server.send(2, "tools/list", json!({}));
        let response = server.result(2);
        let tools = response["tools"].as_array().unwrap();
        assert_eq!(tools.len(), if ui { 7 } else { 2 });
        let names: Vec<_> = tools
            .iter()
            .filter(|tool| tool["_meta"]["ui"]["visibility"] != json!(["app"]))
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["dispatch", "status"]);
    }
}

#[test]
fn host_environment_depth_and_secrets_stop_at_the_process_boundary() {
    let fixture = Fixture::new(
        "boundary",
        r#"set -eu
cat >/dev/null
test -z "${ANTIGRAVITY_TOP+x}${aNtiGRaviTy_Mixed+x}${AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP+x}"
printf '%s\n' "$PHASE0_TEST_API_KEY" >&2
printf '{"reply":"depth=%s %s"}\n' "$EXT_MODELS_NESTED_DEPTH" "$PHASE0_TEST_API_KEY""#,
    );
    let command = || {
        let mut cmd = fixture.command();
        cmd.env("ANTIGRAVITY_TOP", "hidden")
            .env("aNtiGRaviTy_Mixed", "hidden")
            .env("AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP", "hidden");
        cmd
    };
    let run = |cmd: &mut Command| {
        cmd.args(["run", "--harness", "worker", SENTINEL])
            .output()
            .unwrap()
    };
    for (depth, max, expected) in [
        (0, 0, "depth=1"),
        (1, 0, "nested dispatch blocked"),
        (1, 1, "depth=2"),
    ] {
        let mut cmd = command();
        cmd.env("EXT_MODELS_NESTED_DEPTH", depth.to_string());
        if max != 0 {
            cmd.env("EXT_MODELS_MAX_DEPTH", max.to_string());
        }
        let output = run(&mut cmd);
        assert_eq!(output.status.success(), depth <= max, "{output:?}");
        let out = String::from_utf8(output.stdout).unwrap();
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(format!("{out}{err}").contains(expected), "{out}{err}");
        assert!(!out.contains(SENTINEL) && !err.contains(SENTINEL));
        if depth <= max {
            assert!(err.contains("[redacted]"), "{err}");
        }
    }
    let args = json!({"harness":"worker","prompt":SENTINEL});
    let mut nested = Server::start(command().env("EXT_MODELS_NESTED_DEPTH", "1"));
    initialize(&mut nested, false);
    let denied = call(&mut nested, "dispatch", args.clone());
    assert_eq!(denied["isError"], true);
    assert!(denied.to_string().contains("nested dispatch blocked"));
    let mut server = Server::start(&mut command());
    initialize(&mut server, true);
    let reply = call(&mut server, "dispatch", args.clone());
    assert!(reply.to_string().contains("depth=1 [redacted]"));
    let group = attach(&mut server, json!({"arguments":args}));
    let page = events(&mut server, &group["runs"][0]["call_id"]);
    let status = call(
        &mut server,
        "status",
        json!({"view":"turn","turn_id":group["turn_id"]}),
    );
    for data in [reply, group, page, status] {
        assert!(!data.to_string().contains(SENTINEL));
    }
    let mut kinds = [false; 3];
    for entry in fs::read_dir(fixture.0.join("ext-models")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        let kind = if name.ends_with(".turn.json") {
            0
        } else if name.ends_with(".events.jsonl") {
            1
        } else if name.contains("-s") && name.ends_with(".json") {
            2
        } else {
            continue;
        };
        kinds[kind] = true;
        let data = fs::read_to_string(&path).unwrap();
        assert!(!data.contains(SENTINEL), "{path:?}");
        assert!(data.contains("[redacted]"), "{path:?}: {data}");
    }
    assert_eq!(kinds, [true; 3]);
}

#[test]
fn handshake_fallback_but_no_replay_after_start() {
    codex_peer::exercise(codex_peer::Scenario::HandshakeFails);
    codex_peer::exercise(codex_peer::Scenario::DisconnectedAfterStart);
}
