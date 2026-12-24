#![cfg(unix)]

mod claude_config_support;
use claude_config_support::{fake_cli, sample_req};
use ext_models_mcp::harness::{zcode::ZCodeAdapter, HarnessAdapter, ParseState};
use std::fs;

#[test]
fn zcode_distinguishes_slash_commands_from_headless_options() {
    let root = fake_cli("ZCODE_BIN");
    let mut req = sample_req();
    let spec = ZCodeAdapter.build_base(&req).unwrap();
    assert!(!spec
        .args
        .iter()
        .any(|a| matches!(a.as_str(), "--model" | "--effort")));
    assert!(!root.join("cli.calls").exists());
    let help = root.join("cli.help");
    fs::write(
        &help,
        "zcode 0.18.4\n--model-cache <path>\n/model [id]\n/effort\n",
    )
    .unwrap();
    req.model = Some("glm-5".into());
    assert!(ZCodeAdapter
        .build_base(&req)
        .err()
        .unwrap()
        .contains("--model"));
    req.model = None;
    req.effort = Some("high".into());
    assert!(ZCodeAdapter
        .build_base(&req)
        .err()
        .unwrap()
        .contains("--effort"));
    fs::write(&help, "-m, --model <glm-5|glm-4>\n--effort <low|high>\n").unwrap();
    req.model = Some("glm-5".into());
    let spec = ZCodeAdapter.build_base(&req).unwrap();
    assert!(spec.args.windows(2).any(|p| p == ["--model", "glm-5"]));
    assert!(spec.args.windows(2).any(|p| p == ["--effort", "high"]));
    req.effort = Some("max".into());
    assert!(ZCodeAdapter.build_base(&req).is_err());
    req.effort = None;
    req.model = Some("gateway/uncached.v2".into());
    assert!(ZCodeAdapter.build_base(&req).is_err());
    fs::write(&help, "--model <model>\n").unwrap();
    assert!(ZCodeAdapter
        .build_base(&req)
        .unwrap()
        .args
        .windows(2)
        .any(|p| p == ["--model", "gateway/uncached.v2"]));
    req.model = Some("--other-flag".into());
    assert!(ZCodeAdapter.build_base(&req).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn zcode_leaves_unreported_fields_unknown() {
    let mut state = ParseState::default();
    for line in [
        r#"{"type":"request","model":"requested"}"#,
        r#"{"sessionId":"s","response":"ok","request":{"model":"requested"}}"#,
        r#"{"type":"assistant","parentToolUseId":"tool","message":{"model":"child"}}"#,
    ] {
        ZCodeAdapter.on_stdout_line(line, &mut state);
        assert!(state.used_model.is_none());
    }
    assert_eq!(state.session_id.as_deref(), Some("s"));
    assert_eq!(state.last_message.as_deref(), Some("ok"));
    ZCodeAdapter.on_stdout_line(
        r#"{"sessionId":"s","response":"done","model":"provider/glm-5","thoughtLevel":"high"}"#,
        &mut state,
    );
    assert_eq!(state.used_model.as_deref(), Some("provider/glm-5"));
}

#[test]
fn stream_extracts_model_without_exposing_payloads() {
    let mut state = ParseState::default();
    for event in [
        r#"{"type":"session.updated","sessionId":"s","payload":{"messageCount":2,"modelId":"glm-5","iteration":1}}"#,
        r#"{"type":"tool.updated","payload":{"modelId":"other","messageCount":1,"input":"private"}}"#,
        r#"{"type":"message.upserted","payload":{"content":"private"}}"#,
    ] {
        ZCodeAdapter.on_stdout_line(event, &mut state);
    }
    assert_eq!(state.used_model.as_deref(), Some("glm-5"));
    assert!(state.raw_tail.as_str().is_empty());
    ZCodeAdapter.on_stdout_line(
        r#"{"type":"result","sessionId":"s","response":"done"}"#,
        &mut state,
    );
    assert_eq!(state.last_message.as_deref(), Some("done"));
}
