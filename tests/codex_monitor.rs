//! Offline wire-level tests with a private HOME, fake transport and no model.
#![cfg(unix)]
use serde_json::{json, Value};
use std::{fs, process::Command};

fn run(peer: &str) -> Vec<Value> {
    let dir = std::env::temp_dir().join(format!(
        "monitor-fixture-{}",
        ext_models_mcp::stream::next_call_id()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("app-server"),format!(r#"set -eu
read -r init
echo '{{"id":1,"result":{{"userAgent":"mock"}}}}'
read -r initialized
read -r thread
echo '{{"id":2,"result":{{"thread":{{"id":"a"}},"reasoningEffort":"xhigh","serviceTier":"priority"}}}}'
read -r turn
{peer}
cat >/dev/null
"#)).unwrap();
    fs::write(dir.join("exec"),r#"cat >/dev/null
echo '{"type":"thread.started","thread_id":"b"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"type":"reasoning","summary":[],"text":"PRIVATE","content":["PRIVATE"]}}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
echo '{"type":"turn.completed","usage":{"output_tokens":10,"input_tokens":9000}}'
"#).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
        .env_clear()
        .env("HOME", &dir)
        .env("TMPDIR", &dir)
        .env("PATH", "/bin:/usr/bin")
        .env("CODEX_BIN", "/bin/sh")
        .env("DOUBAO_BIN", "/usr/bin/true")
        .args(["run", "--cwd"])
        .arg(&dir)
        .args([
            "-H",
            "codex",
            "--task-name",
            "监控验收",
            "--rules",
            "off",
            "--effort",
            "xhigh",
            "--service-tier",
            "fast",
            "--ephemeral",
            "fixture",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let path = fs::read_dir(dir.join("ext-models"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with(".events.jsonl"))
        .unwrap();
    let info = fs::read_to_string(path.with_extension("").with_extension("task-info")).unwrap();
    assert!(info.contains("监控验收"));
    assert!(info.ends_with("\nfixture"));
    let body = fs::read_to_string(path).unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(!body.contains("PRIVATE"));
    body.lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

#[test]
fn app_server_only_records_matched_turn_and_public_summary() {
    let rows = run(r#"echo '{"id":3,"result":{"turn":{"id":"one"}}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"one","item":{"type":"reasoning","content":["PRIVATE"],"text":"PRIVATE"}}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"one","item":{"type":"reasoning","summary":["Public"],"content":["PRIVATE"]}}}'
echo '{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"a","turnId":"one","itemId":"r","summaryIndex":0,"delta":"Visible"}}'
echo '{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"a","turnId":"one","itemId":"r","summaryIndex":1,"delta":"summary"}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"one","item":{"type":"reasoning","id":"r","summary":[],"content":["PRIVATE"]}}}'
echo '{"method":"item/agentMessage/delta","params":{"threadId":"a","turnId":"one","delta":"yes"}}'
sleep 0.03
echo '{"method":"item/agentMessage/delta","params":{"threadId":"a","turnId":"one","delta":"!"}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"a","turnId":"one","tokenUsage":{"last":{"totalTokens":55},"total":{"outputTokens":5},"modelContextWindow":2000}}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"a","turnId":"other","tokenUsage":{"last":{"totalTokens":999}}}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"other","turnId":"one","tokenUsage":{"last":{"totalTokens":888}}}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"one","item":{"type":"agentMessage","text":"yes!"}}}'
echo '{"method":"turn/completed","params":{"threadId":"a","turn":{"id":"one","status":"completed"}}}'"#);
    let thinking: Vec<_> = rows.iter().filter(|e| e["type"] == "thinking").collect();
    assert_eq!(thinking.len(), 3);
    assert_eq!(thinking[0]["text"], "");
    assert_eq!(thinking[1]["text"], "Public");
    assert_eq!(thinking[2]["text"], "Visible\nsummary");
    let m = &rows.iter().rev().find(|e| e["type"] == "monitor").unwrap()["monitor"];
    assert_eq!(
        m["requested"],
        json!({"effort":"xhigh","service_tier":"priority"})
    );
    assert_eq!(m["confirmed"], m["requested"]);
    assert_eq!(m["context"], json!({"used":55,"limit":2000}));
    assert_eq!(m["task"]["estimated"], true);
    assert!(m["task"]["tps"].as_f64().unwrap() > 0.);
    assert_eq!(m["current"], json!({}));
    assert!(m["local_current"]["tps"].as_f64().unwrap() > 0.);
    assert_eq!(m["local_current"]["estimated"], true);
    assert_eq!(m["local_current"]["state"], "ended");
}

#[test]
fn unsupported_turn_fallback_does_not_keep_thread_settings() {
    let rows = run(r#"echo '{"id":3,"error":{"code":-32601,"message":"unsupported"}}'"#);
    let snapshots: Vec<_> = rows.iter().filter_map(|e| e.get("monitor")).collect();
    assert!(snapshots
        .iter()
        .any(|m| m["confirmed"]["service_tier"] == "priority"));
    let m = snapshots.last().unwrap();
    assert_eq!(m["confirmed"], json!({}));
    assert_eq!(m["requested"]["effort"], "xhigh");
    assert_eq!(m["context"], json!({}));
    assert_eq!(m["task"], json!({}));
}
