#![cfg(unix)]

use ext_models_mcp::harness::{
    catalog::resolve_route, freehand::FreehandAdapter, HarnessAdapter, ParseState,
};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

#[test]
fn explicit_route_preserves_gateway_model() {
    let route = resolve_route(
        Some("FreeHand"),
        None,
        Some("anthropic/claude-example"),
        false,
        &Default::default(),
        &["freehand".into()].into(),
    )
    .unwrap();
    assert_eq!(route.model.as_deref(), Some("anthropic/claude-example"));
    assert!(route.provider.is_none());
}

#[test]
fn terminal_status_and_safe_session() {
    let mut s = ParseState::new();
    for line in [
        r#"{"type":"session","id":"bad;id"}"#,
        r#"{"type":"text","delta":"partial"}"#,
        r#"{"type":"result","status":"stopped_usage_limit","summary":"stopped"}"#,
    ] {
        FreehandAdapter.on_stdout_line(line, &mut s);
    }
    assert!(s.is_error);
    assert_eq!(s.session_id, None);
    assert_eq!(s.last_message.as_deref(), Some("stopped"));
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Fixture {
    fn new(name: &str, script: &str) -> Self {
        let root = PathBuf::from("/tmp").join(format!("ext-freehand-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let f = Self(root.canonicalize().unwrap());
        fs::create_dir(f.0.join("project")).unwrap();
        let bin = f.0.join("freehand");
        fs::write(&bin, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
        f
    }
    fn monitor(&self, resumed: bool) -> Value {
        for file in fs::read_dir(self.0.join("ext-models")).unwrap().flatten() {
            if !file
                .file_name()
                .to_string_lossy()
                .ends_with(".events.jsonl")
            {
                continue;
            }
            let rows = fs::read_to_string(file.path()).unwrap();
            if let Some(snapshot) = rows
                .lines()
                .rev()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|row| row["type"] == "monitor")
            {
                let monitor = &snapshot["monitor"];
                if monitor["requested"]["model"].is_null() == resumed {
                    assert_eq!(monitor["config_version"], 1);
                    return monitor.clone();
                }
            }
        }
        panic!("missing FreeHand monitor snapshot")
    }
    fn run(&self, mode: &str, args: &[&str], success: bool) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_ext-models"))
            .env_clear()
            .env("HOME", &self.0)
            .env("TMPDIR", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .env("FREEHAND_BIN", self.0.join("freehand"))
            .current_dir(self.0.join("project"))
            .args([
                "run",
                "-H",
                "FreeHand",
                "--mode",
                mode,
                "--timeout-ms",
                "5000",
            ])
            .args(args)
            .arg("fixture task")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.success(), success, "{text}");
        text
    }
}

#[test]
fn native_dispatch_resume_and_usage() {
    let f = Fixture::new(
        "dispatch",
        r#"
test "$1 $2 $3" = "-p - --json"
grep -q 'fixture task'
dir="$HOME/.freehand/sessions/test-1"
if test "$4" = "--resume"; then
  test "$5" = test-1
  echo '{"type":"session","id":"test-1","resumed":true}'
else
  test "$4 $5 $6 $7 $8 $9" = "--provider anthropic --model vendor/name --effort max"
  mkdir -p "$dir"
  printf '{"workdir":"%s","provider":"anthropic","reasoning_effort":"high"}' "$PWD" > "$dir/config.json"
  echo '{"type":"session","id":"test-1","resumed":false}'
fi
echo '{"type":"tool_start","name":"bash","args":{"command":"pwd"}}'
printf '%s\n' '{"type":"tool_end","name":"bash","result":"[exit 0, 0.1s]"}'
echo '{"type":"text","delta":"finished"}'
echo '{"type":"result","status":"done","model":"actual-id","summary":"finished","usage":{"input_tokens":12,"cached_tokens":5,"output_tokens":4}}'
"#,
    );
    let text = f.run(
        "full",
        &["-P", "anthropic", "-m", "vendor/name", "--effort", "max"],
        true,
    );
    for item in [
        "harness=freehand",
        "model=actual-id",
        "requested_effort=max",
        "initial_session_effort=high",
        "input_tokens=12",
        "cached_tokens=5",
        "output_tokens=4",
        "freehand --resume test-1",
        "finished",
        "tool_call",
        "tool_result",
    ] {
        assert!(text.contains(item), "{text}");
    }
    let first = f.monitor(false);
    assert_eq!(
        first["requested"],
        json!({"model":"vendor/name","effort":"max"})
    );
    assert_eq!(
        first["confirmed"],
        json!({"model":"actual-id","effort":"high"})
    );
    let resumed = f.run("full", &["--session", "test-1", "--effort", "low"], true);
    let next = f.monitor(true);
    assert_eq!(next["requested"]["effort"], "low");
    assert_eq!(next["confirmed"], json!({"model":"actual-id"}));
    assert!(!resumed.contains("initial_session_effort="));
    assert!(f
        .run("full", &["--session", "test-1", "-P", "copilot"], false)
        .contains("Cannot change"));
    fs::write(
        f.0.join(".freehand/sessions/test-1/config.json"),
        r#"{"workdir":"/"}"#,
    )
    .unwrap();
    assert!(f
        .run("full", &["--session", "test-1"], false)
        .contains("another directory"));
}

#[test]
fn incomplete_stream_and_unsupported_options_fail() {
    let f = Fixture::new(
        "reject",
        r#"cat >/dev/null
touch "$HOME/launched"
echo '{"type":"text","delta":"partial"}'"#,
    );
    assert!(f
        .run("full", &[], false)
        .contains("without terminal result"));
    let marker = f.0.join("launched");
    fs::remove_file(&marker).unwrap();
    for (args, reason) in [
        (vec!["--effort", "ultra"], "Unsupported FreeHand effort"),
        (vec!["--ephemeral"], "temporary sessions"),
        (vec!["--service-tier", "fast"], "service_tier"),
    ] {
        assert!(f.run("full", &args, false).contains(reason));
        assert!(!marker.exists(), "unexpected launch for {args:?}");
    }
}

#[test]
#[ignore = "requires native sandbox-exec or bubblewrap permissions"]
fn restricted_filesystem() {
    let f = Fixture::new(
        "fs",
        r#"cat >/dev/null
if touch ../outside; then exit 3; fi
if touch inside; then msg=write; else msg=plan; fi
printf '{"type":"result","status":"done","summary":"mode-%s"}\n' "$msg"
"#,
    );
    for mode in ["plan", "write"] {
        assert!(f.run(mode, &[], true).contains(&format!("mode-{mode}")));
        assert_eq!(f.0.join("project/inside").exists(), mode == "write");
        assert!(!f.0.join("outside").exists());
    }
}

#[test]
fn incremental_model_readback_survives_sparse_result() {
    let mut state = ParseState::new();
    for (event, expected) in [
        (
            r#"{"type":"session","model":"initial","effort":"low"}"#,
            "initial",
        ),
        (
            r#"{"type":"model_call","model":"served","reasoning_effort":"high"}"#,
            "served",
        ),
        (
            r#"{"type":"text","model":"ignored","delta":"ok"}"#,
            "served",
        ),
        (
            r#"{"type":"result","status":"done","summary":"ok"}"#,
            "served",
        ),
    ] {
        FreehandAdapter.on_stdout_line(event, &mut state);
        assert_eq!(state.used_model.as_deref(), Some(expected));
    }
}

#[test]
fn runtime_effort_overrides_session_and_sparse_result_keeps_it() {
    let f = Fixture::new(
        "runtime",
        r#"cat >/dev/null
echo '{"type":"session","model":"initial","effort":"low"}'
echo '{"type":"model_call","model":"served","reasoning_effort":"high"}'
echo '{"type":"result","status":"done","summary":"ok"}'"#,
    );
    f.run("full", &["-m", "wanted", "--effort", "max"], true);
    let monitor = f.monitor(false);
    assert_eq!(
        monitor["requested"],
        json!({"model":"wanted","effort":"max"})
    );
    assert_eq!(
        monitor["confirmed"],
        json!({"model":"served","effort":"high"})
    );
}
