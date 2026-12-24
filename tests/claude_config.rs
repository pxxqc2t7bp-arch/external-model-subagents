#![cfg(unix)]

mod claude_config_support;
use claude_config_support::{fake_cli, sample_req};
use ext_models_mcp::harness::{claude::ClaudeAdapter, HarnessAdapter, ParseState};
use std::fs;

#[test]
fn claude_checks_installed_options_before_building() {
    let root = fake_cli("CLAUDE_BIN");
    let mut req = sample_req();
    let spec = ClaudeAdapter.build_base(&req).unwrap();
    assert!(!spec
        .args
        .iter()
        .any(|a| matches!(a.as_str(), "--model" | "--effort")));
    assert!(!root.join("cli.calls").exists());
    let help = root.join("cli.help");
    fs::write(
        &help,
        "--model <model> Model alias (e.g. 'opus', 'sonnet') or full name.\n--effort <level> Effort level\n    (low, medium, high, xhigh, max)\n",
    )
    .unwrap();
    req.model = Some("opus".into());
    for level in ["xhigh", "max"] {
        req.effort = Some(level.into());
        let spec = ClaudeAdapter.build_base(&req).unwrap();
        assert!(spec.args.windows(2).any(|p| p == ["--model", "opus"]));
        assert!(spec.args.windows(2).any(|p| p == ["--effort", level]));
    }
    req.effort = Some("ultra".into());
    assert!(ClaudeAdapter
        .build_base(&req)
        .err()
        .unwrap()
        .contains("effort"));
    req.effort = None;
    req.model = Some("gateway/team.alpha-v9:2026".into());
    let spec = ClaudeAdapter.build_base(&req).unwrap();
    assert!(spec
        .args
        .windows(2)
        .any(|p| p == ["--model", "gateway/team.alpha-v9:2026"]));
    fs::write(&help, "--model <model> (choices: 'opus', 'sonnet')\n").unwrap();
    assert!(ClaudeAdapter
        .build_base(&req)
        .err()
        .unwrap()
        .contains("model"));
    fs::write(&help, "--model <model>\n--effort <low|medium|high>\n").unwrap();
    req.model = None;
    req.effort = Some("max".into());
    assert!(ClaudeAdapter.build_base(&req).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn claude_only_reports_root_runtime_metadata() {
    let mut state = ParseState::default();
    let mut feed = |line| {
        ClaudeAdapter.on_stdout_line(line, &mut state);
        state.used_model.clone()
    };
    assert_eq!(
        feed(r#"{"type":"user","model":"request","effort":"high"}"#),
        None
    );
    assert_eq!(
        feed(r#"{"type":"result","modelUsage":{"a":{},"b":{}}}"#),
        None
    );
    assert_eq!(
        feed(r#"{"type":"system","subtype":"init","model":"opus","effortLevel":"max"}"#).as_deref(),
        Some("opus")
    );
    assert_eq!(
        feed(r#"{"type":"assistant","message":{"model":"claude-opus-4-6"}}"#).as_deref(),
        Some("claude-opus-4-6")
    );
    assert_eq!(
        feed(r#"{"type":"assistant","parent_tool_use_id":"tool","message":{"model":"child"}}"#)
            .as_deref(),
        Some("claude-opus-4-6")
    );
    let mut fallback = ParseState::default();
    ClaudeAdapter.on_stdout_line(
        r#"{"type":"result","modelUsage":{"only":{}}}"#,
        &mut fallback,
    );
    assert_eq!(fallback.used_model.as_deref(), Some("only"));
}
