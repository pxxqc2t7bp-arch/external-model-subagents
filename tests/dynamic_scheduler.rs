#![cfg(unix)]
use serde_json::json;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

// A real parent and child CLI process use the Unix bridge. With a single
// execution slot the parent must park, and the two leaves must serialize.
#[test]
fn one_slot_two_rounds_and_shared_budget() {
    run("nodes", "EXT_MODELS_TREE_NODES", "4", "tree node limit");
}
#[test]
fn completed_usage_stops_later_rounds() {
    run("tokens", "EXT_MODELS_TREE_TOKENS", "1", "tree token limit");
}
#[test]
fn unknown_cost_blocks_further_spending() {
    run("cost", "EXT_MODELS_TREE_USD", "1", "tree cost limit");
}
fn run(label: &str, key: &str, value: &str, reason: &str) {
    let dir = std::env::temp_dir().join(format!("dynamic-{label}-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let bin = dir.join("claude");
    fs::write(
        &bin,
        r#"#!/bin/sh
set -eu
IFS= read -r request
if [ -n "${EXT_MODELS_CHILD_CHANNEL:-}" ]; then
  "$EXT_MODELS_CHILD_BIN" delegate --batch first second >round1
  if [ -f allow_second ]; then "$EXT_MODELS_CHILD_BIN" delegate third >round2; fi
  if "$EXT_MODELS_CHILD_BIN" delegate fourth >round3; then exit 17; fi
  grep -q -f reason round3
  echo '{"type":"result","result":"all rounds checked"}'
else
  mkdir exclusive
  sleep 0.15
  echo leaf >> count
  rmdir exclusive
  echo '{"type":"result","result":"leaf done"}'
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("reason"), reason).unwrap();
    if label == "nodes" {
        fs::write(dir.join("allow_second"), "").unwrap();
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
        .current_dir(&dir)
        .arg("mcp")
        .env("HOME", &dir)
        .env("TMPDIR", &dir)
        .env("CLAUDE_BIN", &bin)
        .env("EXT_MODELS_MAX_JOBS", "1")
        .env("EXT_MODELS_MAX_PROCESSES", "2")
        .env_remove("EXT_MODELS_TREE_TOKENS")
        .env_remove("EXT_MODELS_TREE_USD")
        .env("EXT_MODELS_TREE_NODES", "4")
        .env(key, value)
        .env("EXT_MODELS_MAX_BATCHES", "4")
        .env("EXT_MODELS_MAX_DEPTH", "1")
        .env("EXT_MODELS_MONITOR", "off")
        .env("EXT_MODELS_MCP_UI", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let req = json!({"id":1,"jsonrpc":"2.0","method":"tools/call","params":{"name":"dispatch","arguments":{
        "mode":"plan","capabilities":"code","harness":"claude","delegate_to":["claude"],
        "prompt":"scheduler test","cwd":dir,"timeout_ms":10000,"background":false}}});
    writeln!(child.stdin.as_mut().unwrap(), "{req}").unwrap();
    let mut text = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut text)
        .unwrap();
    drop(child.stdin.take());
    child.wait().unwrap();
    assert!(text.contains("all rounds checked"), "{text}");
    assert_eq!(
        fs::read_to_string(dir.join("count"))
            .unwrap()
            .lines()
            .count(),
        if label == "nodes" { 3 } else { 2 }
    );
    fs::remove_dir_all(dir).unwrap();
}
