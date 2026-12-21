#![cfg(unix)]
// Exercise the shipped CLI with a local Codex peer. Never contact a model.
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(script: &str) -> Self {
        let path = std::env::temp_dir().join(ext_models_mcp::stream::next_call_id());
        fs::create_dir(&path).unwrap();
        fs::write(path.join("app-server"), "exit 1\n").unwrap();
        fs::write(
            path.join("exec"),
            format!(
                r#"set -eu
echo "$@" >> launches
cat >> inputs
echo '{{"type":"thread.started","thread_id":"saved-thread"}}'
echo '{{"type":"turn.started"}}'
{script}
"#
            ),
        )
        .unwrap();
        Self(path)
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
            .env("CODEX_BIN", "/bin/sh")
            .env("HOME", &self.0)
            .env("TMPDIR", &self.0)
            .args(["run", "--cwd"])
            .arg(&self.0)
            .args(["-H", "codex", "--rules", "off", "--effort", "medium"])
            .args(args)
            .arg("original-task")
            .output()
            .unwrap()
    }
    fn launches(&self) -> String {
        fs::read_to_string(self.0.join("launches")).unwrap()
    }
    fn events(&self) -> Vec<Value> {
        let file = fs::read_dir(self.0.join("ext-models"))
            .unwrap()
            .flatten()
            .map(|f| f.path())
            .find(|p| p.extension().is_some_and(|s| s == "jsonl"))
            .unwrap();
        fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn idle_resumes_the_same_thread_without_replaying_the_task() {
    let f = Fixture::new(
        r#"
case "$*" in
    *"resume saved-thread -"*) echo '{"type":"item.completed","item":{"type":"agent_message","text":"finished"}}'
        echo '{"type":"turn.completed"}';;
    *) exec sleep 20;;
esac"#,
    );
    let output = f.run(&["--idle-timeout-ms", "5000"]);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success() && report.contains("auto_resumes=1") && report.contains("finished"),
        "{report}"
    );
    let calls = f.launches();
    assert_eq!(calls.lines().count(), 2);
    assert_eq!(
        calls.matches("model_reasoning_effort=\"medium\"").count(),
        2
    );
    assert_eq!(calls.matches("-s read-only").count(), 2);
    let inputs = fs::read_to_string(f.0.join("inputs")).unwrap();
    assert_eq!(inputs.matches("original-task").count(), 1);
    assert!(inputs.contains("Continue the interrupted task"));
    let events = f.events();
    assert_eq!(events.iter().filter(|e| e["type"] == "status").count(), 1);
    assert_eq!(events.last().unwrap()["state"], "completed");
}

#[test]
fn retry_limit_is_per_dispatch_and_timeout_keeps_session() {
    let f = Fixture::new("exec sleep 25");
    let output = f.run(&["--idle-timeout-ms", "5000"]);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        !output.status.success()
            && report.contains("auto_resumes=2")
            && report.contains("status=idle_timeout"),
        "{report}"
    );
    assert_eq!(f.launches().lines().count(), 3);
    assert_eq!(f.launches().matches("resume saved-thread").count(), 2);
    assert!(report.contains("--session saved-thread"));
    let events = f.events();
    assert_eq!(
        events
            .iter()
            .filter(|e| e["type"] == "session" && e["continuation"]["session_id"] == "saved-thread")
            .count(),
        1
    );
    assert_eq!(events.last().unwrap()["state"], "timeout");
}

#[test]
fn hard_deadline_is_final_and_write_runs_never_auto_resume() {
    for args in [
        vec!["--timeout-ms", "5000"],
        vec!["--idle-timeout-ms", "5000", "--mode", "write"],
    ] {
        let f = Fixture::new("exec sleep 20");
        let output = f.run(&args);
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(
            !output.status.success() && report.contains("--session saved-thread"),
            "{report}"
        );
        assert_eq!(f.launches().lines().count(), 1);
        let events = f.events();
        let session = events.iter().find(|e| e["type"] == "session").unwrap();
        assert_eq!(
            session["continuation"].is_object(),
            args[0] == "--timeout-ms"
        );
    }
}

#[test]
fn terminal_success_supersedes_diagnostics_but_not_explicit_turn_failure() {
    for (event, ok) in [
        ("turn.completed", true),
        ("turn.failed", false),
        ("unknown", false),
    ] {
        let f = Fixture::new(&format!(
            r#"
echo '{{"type":"item.completed","item":{{"type":"error","message":"Model metadata not found"}}}}'
echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"answer"}}}}'
echo '{{"type":"{event}"}}'"#
        ));
        let output = f.run(&[]);
        assert_eq!(output.status.success(), ok, "{:?}", output);
        assert_eq!(f.launches().lines().count(), 1);
        assert_eq!(
            f.events().last().unwrap()["state"],
            if ok { "completed" } else { "failed" }
        );
    }
}

#[test]
fn temporary_failure_and_invalid_limits_cannot_create_recovery() {
    let f = Fixture::new("echo '{\"type\":\"turn.failed\"}'");
    for args in [
        vec!["--max-auto-resumes", "3"],
        vec!["--timeout-ms", "bad"],
        vec!["--idle-timeout-ms", "-1"],
    ] {
        assert!(!f.run(&args).status.success());
        assert!(!f.0.join("launches").exists());
    }
    let output = f.run(&["--ephemeral"]);
    assert!(!output.status.success());
    assert!(!String::from_utf8(output.stdout)
        .unwrap()
        .contains("[recovery]"));
    assert!(!f.events().iter().any(|e| e["type"] == "session"));
}

#[test]
fn rpc_idle_resumes_original_thread_and_preserves_settings() {
    let f = Fixture::new("exit 90");
    fs::write(f.0.join("app-server"),r#"set -eu
read_rpc() { IFS= read -r line; printf '%s\n' "$line" >> frames; }
read_rpc
echo '{"id":1,"result":{"userAgent":"fixture"}}'
read_rpc
read_rpc
echo '{"id":2,"result":{"thread":{"id":"rpc-saved"},"reasoningEffort":"medium","serviceTier":"priority"}}'
read_rpc
echo '{"id":3,"result":{"turn":{"id":"turn-a"}}}'
if ! test -f once; then
    touch once
    read_rpc
    exec sleep 20
fi
echo '{"method":"item/completed","params":{"threadId":"rpc-saved","turnId":"turn-a","item":{"type":"agentMessage","text":"rpc-recovered"}}}'
echo '{"method":"turn/completed","params":{"threadId":"rpc-saved","turn":{"id":"turn-a","status":"completed"}}}'
cat > /dev/null
"#).unwrap();
    let output = f.run(&["--idle-timeout-ms", "5000", "--service-tier", "fast"]);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success()
            && report.contains("rpc-recovered")
            && report.contains("auto_resumes=1"),
        "{report}"
    );
    assert!(!f.0.join("launches").exists());
    let frames: Vec<Value> = fs::read_to_string(f.0.join("frames"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        frames
            .iter()
            .filter(|v| v["method"] == "thread/start")
            .count(),
        1
    );
    let resume = frames
        .iter()
        .find(|v| v["method"] == "thread/resume")
        .unwrap();
    assert_eq!(resume["params"]["threadId"], "rpc-saved");
    assert_eq!(resume["params"]["serviceTier"], "priority");
    assert_eq!(
        resume["params"]["config"]["model_reasoning_effort"],
        "medium"
    );
    let turn = frames.last().unwrap();
    assert_eq!(turn["method"], "turn/start");
    assert_eq!(turn["params"]["threadId"], "rpc-saved");
    assert!(!turn.to_string().contains("original-task"));
}

#[test]
fn explicit_opt_out_never_resumes_on_idle() {
    let f = Fixture::new("exec sleep 20");
    let output = f.run(&["--idle-timeout-ms", "5000", "--max-auto-resumes", "0"]);
    assert!(!output.status.success());
    assert_eq!(f.launches().lines().count(), 1);
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("status=idle_timeout"));
}

#[test]
fn monitor_links_explicit_resumes_without_exposing_temporary_sessions() {
    let fixture = || {
        Fixture::new(
            r#"
echo '{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}'
echo '{"type":"turn.completed"}'"#,
        )
    };
    let first = fixture();
    assert!(first.run(&[]).status.success());
    let events = first.events();
    assert!(events[0]["resume_key"].is_null());
    let key = &events.last().unwrap()["session_key"];
    assert_eq!(key.as_str().unwrap().len(), 16);
    let next = fixture();
    assert!(next.run(&["--session", "saved-thread"]).status.success());
    assert_eq!(&next.events()[0]["resume_key"], key);
    let temporary = fixture();
    assert!(temporary.run(&["--ephemeral"]).status.success());
    assert!(temporary.events().last().unwrap()["session_key"].is_null());
}
