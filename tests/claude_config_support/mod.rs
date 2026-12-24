use ext_models_mcp::harness::{CapabilityMode, ProjectRulesMode, RunRequest, WorkMode};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

pub fn sample_req() -> RunRequest {
    RunRequest {
        call_id: "c_test_1".into(),
        cwd: PathBuf::from("/tmp"),
        prompt: "hi".into(),
        effective_prompt: "hi".into(),
        worker_system_patch: None,
        provider: None,
        model: None,
        effort: None,
        service_tier: None,
        mode: WorkMode::Write,
        project_rules: ProjectRulesMode::Smart,
        capabilities: CapabilityMode::Code,
        worktree: false,
        review_base: None,
        session_id: None,
        keep_session: false,
        timeout_ms: 30_000,
        idle_timeout_ms: 30_000,
        max_chars: 8000,
    }
}

// One launch test per integration binary: discovery caches paths process-wide.
pub fn fake_cli(key: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("config-{key}-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let bin = root.join("cli");
    fs::write(
        &bin,
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = "--help" ] || exit 8
echo probe >> "$0.calls"
cat "$0.help"
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var(key, bin);
    std::env::set_var("HOME", &root);
    std::env::set_var("PATH", "/bin:/usr/bin");
    root
}
