use ext_models_mcp::alloc_cap::heap_stats_kb;
use ext_models_mcp::harness::catalog::{resolve_route, HarnessInventory};
use ext_models_mcp::harness::claude::ClaudeAdapter;
use ext_models_mcp::harness::codex::CodexAdapter;
use ext_models_mcp::harness::{
    execute_dispatch, CapabilityMode, HarnessAdapter, ProjectRulesMode, RunRequest, WorkMode,
};
use ext_models_mcp::sandbox::{run_supervised, CommandSpec, Stdin};
use ext_models_mcp::stream::read_bounded_line;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::BufReader;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[test]
fn heap_allocator_tracks_live_and_peak_bytes() {
    let (before_kb, _, limit_kb) = heap_stats_kb();
    assert!(limit_kb >= 4096);
    let big = vec![42u8; 512 * 1024];
    std::hint::black_box(&big);
    let (during_kb, peak_kb, _) = heap_stats_kb();
    assert!(during_kb >= before_kb + 400);
    assert!(peak_kb >= during_kb);
    drop(big);
    let (after_kb, _, _) = heap_stats_kb();
    assert!(after_kb < during_kb);
}

#[test]
fn utf8_multibyte_across_tiny_chunks_and_64kb_cap() {
    let repeated = "你好世界🚀Antigravity".repeat(400);
    let second_line = "第二行完整保留";
    let payload = format!("{repeated}\n{second_line}\n");

    // 17-byte BufReader splits 3-byte Chinese and 4-byte emoji sequences constantly.
    let mut reader = BufReader::with_capacity(17, payload.as_bytes());
    let mut scratch = Vec::new();

    let (line1, trunc1) = read_bounded_line(&mut reader, &mut scratch, 1024)
        .unwrap()
        .unwrap();
    assert!(trunc1);
    assert!(line1.len() <= 1024);
    assert!(
        !line1.contains('\u{FFFD}'),
        "must never corrupt split UTF-8"
    );

    let (line2, trunc2) = read_bounded_line(&mut reader, &mut scratch, 1024)
        .unwrap()
        .unwrap();
    assert!(!trunc2);
    assert_eq!(line2, second_line);
}

#[test]
fn provider_isolated_and_version_preserving_routing() {
    let mut invs = BTreeMap::new();

    // Codex has both official subscription ("openai") and a custom gateway ("hub_a").
    let mut codex_inv = HarnessInventory {
        default_provider: Some("hub_a".into()),
        default_model: Some("gpt-5.4-pro".into()),
        auth_mode: "oauth".into(),
        ..Default::default()
    };
    codex_inv
        .providers
        .insert("openai".into(), vec!["gpt-5.4-mini".into()]);
    codex_inv.providers.insert(
        "hub_a".into(),
        vec![
            "hub_a-gpt-5-4-codex".into(),
            "gpt-5.4-codex".into(),
            "gpt-5.4-pro".into(),
            "gpt-5.2-pro".into(),
        ],
    );
    invs.insert("codex".into(), codex_inv);

    // Claude is in custom gateway mode (NO official subscription, so NO bare `opus`), only has v5.2 pro!
    let mut claude_inv = HarnessInventory {
        default_provider: Some("gateway".into()),
        default_model: Some("claude-gpt-5-3-codex".into()),
        auth_mode: "gateway".into(),
        ..Default::default()
    };
    claude_inv.providers.insert(
        "gateway".into(),
        vec!["claude-gpt-5-4-codex".into(), "claude-gpt-5-2-pro".into()],
    );
    invs.insert("claude".into(), claude_inv);

    // ZCode actually serves `claude-opus-4-6`.
    let mut zcode_inv = HarnessInventory {
        default_provider: Some("zcode".into()),
        auth_mode: "provider_config".into(),
        ..Default::default()
    };
    zcode_inv
        .providers
        .insert("zcode".into(), vec!["claude-opus-4-6".into()]);
    invs.insert("zcode".into(), zcode_inv);

    let avail: BTreeSet<String> = ["codex", "claude", "zcode"]
        .into_iter()
        .map(String::from)
        .collect();

    // 1. Asking for "opus-4-6" without harness must route to zcode, NEVER gateway-only claude!
    let r_opus = resolve_route(None, None, Some("opus-4-6"), false, &invs, &avail).unwrap();
    assert_eq!(r_opus.harness, "zcode");
    assert_eq!(r_opus.model.as_deref(), Some("claude-opus-4-6"));

    // 2. Shorthand "5.4codex" normalizes accurately per chosen harness!
    let r_c_codex =
        resolve_route(Some("claude"), None, Some("5.4codex"), false, &invs, &avail).unwrap();
    assert_eq!(r_c_codex.model.as_deref(), Some("claude-gpt-5-4-codex"));
    let r_x_codex =
        resolve_route(Some("codex"), None, Some("5.4codex"), false, &invs, &avail).unwrap();
    assert!(matches!(
        r_x_codex.model.as_deref(),
        Some("gpt-5.4-codex") | Some("hub_a-gpt-5-4-codex")
    ));

    // 3. Refuses silent version downgrade (`5.4-pro` on Claude which only has `5.2-pro` MUST error!).
    let err = resolve_route(Some("claude"), None, Some("5.4-pro"), false, &invs, &avail)
        .expect_err("must reject 5.4 -> 5.2 downgrade");
    assert!(err.contains("refusing silent version downgrade"));
    assert!(err.contains("codex"));

    // 4. `<provider>/<model>` shorthand switches Codex to official subscription ("openai").
    let r_sub = resolve_route(
        Some("codex"),
        None,
        Some("openai/gpt-5.4-mini"),
        false,
        &invs,
        &avail,
    )
    .unwrap();
    assert_eq!(r_sub.provider.as_deref(), Some("openai"));
    assert_eq!(r_sub.model.as_deref(), Some("gpt-5.4-mini"));

    // 5. Uncached enterprise gateway model passes through cleanly when harness is specified.
    let r_pt = resolve_route(
        Some("codex"),
        Some("litellm"),
        Some("corp-qwen3-coder"),
        false,
        &invs,
        &avail,
    )
    .unwrap();
    assert_eq!(r_pt.provider.as_deref(), Some("litellm"));
    assert_eq!(r_pt.model.as_deref(), Some("corp-qwen3-coder"));
}

fn dummy_request() -> RunRequest {
    RunRequest {
        call_id: "t1".into(),
        prompt: "hi".into(),
        effective_prompt: "hi".into(),
        worker_system_patch: Some("PATCH".into()),
        cwd: PathBuf::from("/tmp"),
        mode: WorkMode::Plan,
        project_rules: ProjectRulesMode::Off,
        capabilities: CapabilityMode::Full,
        provider: None,
        model: None,
        effort: None,
        service_tier: None,
        session_id: None,
        keep_session: false,
        review_base: None,
        worktree: false,
        timeout_ms: 30_000,
        idle_timeout_ms: 15_000,
        max_chars: 4000,
    }
}

#[test]
fn codex_exec_keeps_effort_independent_of_speed() {
    for (effort, tier, expected) in [
        ("ultra", "fast", "priority"),
        ("Max", "priority", "priority"),
        ("XHigh", "Fast", "priority"),
        ("persistent", "default", "default"),
        ("high", "custom", "custom"),
    ] {
        let req = RunRequest {
            effort: Some(effort.into()),
            service_tier: Some(tier.into()),
            provider: Some("openai".into()),
            ..dummy_request()
        };
        let spec = CodexAdapter::build_command(&req, "codex".into());
        let flags: Vec<_> = spec
            .args
            .windows(2)
            .filter(|p| p[0] == "-c")
            .map(|p| p[1].as_str())
            .collect();
        assert!(flags.contains(&"model_provider=\"openai\""));
        assert!(!flags.contains(&"model_catalog_json=\"\""));
        assert_eq!(
            flags.contains(&"features.fast_mode=true"),
            expected == "priority"
        );
        let effort_flag = format!("model_reasoning_effort=\"{}\"", effort.to_ascii_lowercase());
        assert!(flags.contains(&effort_flag.as_str()));
        assert!(flags.contains(&format!("service_tier=\"{expected}\"").as_str()));
    }
    let spec = CodexAdapter::build_command(&dummy_request(), "codex".into());
    assert!(!spec
        .args
        .iter()
        .any(|arg| arg.starts_with("service_tier=") || arg.starts_with("model_reasoning_effort=")));
}

#[test]
fn progress_lines_are_compact_and_utf8_safe() {
    use ext_models_mcp::events::{format_progress_line, AgentEvent::*, Steering, ToolKind};
    let line = |event| format_progress_line("c1", &event, 65_999);
    assert_eq!(
        line(Started {
            group_id: String::new(),
            label: String::new(),
            task: String::new(),
            harness: "codex".into(),
            model: Some("model".into()),
            mode: "plan".into(),
            steering: Steering::Live,
            transport: "exec".into()
        }),
        "[c1 01:05] started codex/model (plan, exec)"
    );
    assert_eq!(
        line(ToolCall {
            id: String::new(),
            kind: ToolKind::Command,
            title: "cargo test".into(),
            detail: String::new()
        }),
        "[c1 01:05] tool_call [command] cargo test"
    );
    assert_eq!(
        line(Message {
            text: format!("好\n\t{}", "中".repeat(100))
        }),
        format!("[c1 01:05] message 好 {}", "中".repeat(52))
    );
    assert_eq!(
        line(Status {
            state: "completed".into(),
            duration_ms: 1234
        }),
        "[c1 01:05] status completed (1234ms)"
    );
}

#[test]
fn three_axes_are_strictly_orthogonal() {
    let dummy_req = dummy_request();

    // Verify Claude `project_rules = Off` + `capabilities = Full` uses surgical env var, NOT `--setting-sources user`.
    let claude = ClaudeAdapter;
    if claude.is_available() {
        let mut spec = claude.build_base(&dummy_req).unwrap();
        claude.apply_headless_guard(&mut spec);
        claude.apply_project_rules(ProjectRulesMode::Off, &dummy_req, &mut spec);
        claude.apply_capabilities(
            &CapabilityMode::Full,
            &HarnessInventory::default(),
            PathBuf::from("/tmp").as_path(),
            &mut spec,
        );
        assert!(spec
            .envs
            .iter()
            .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_CLAUDE_MDS" && v == "1"));
        assert!(!spec.args.iter().any(|a| a == "--setting-sources"));
        assert!(spec.args.iter().any(|a| a == "--mcp-config"));
    }

    // Verify Codex `project_rules = Off` + `capabilities = Selective(["mcp_keep"])` stay independent.
    let codex = CodexAdapter;
    if codex.is_available() {
        let inv = HarnessInventory {
            mcps: vec!["mcp_keep".into(), "mcp_drop".into()],
            ..Default::default()
        };
        let mut spec = codex.build_base(&dummy_req).unwrap();
        codex.apply_headless_guard(&mut spec);
        codex.apply_project_rules(ProjectRulesMode::Off, &dummy_req, &mut spec);
        codex.apply_capabilities(
            &CapabilityMode::Selective(vec!["mcp_keep".into()]),
            &inv,
            PathBuf::from("/tmp").as_path(),
            &mut spec,
        );
        assert!(spec.args.iter().any(|a| a == "project_doc_max_bytes=0"));
        assert!(spec
            .args
            .iter()
            .any(|a| a == "mcp_servers.mcp_drop.enabled=false"));
        assert!(!spec
            .args
            .iter()
            .any(|a| a == "mcp_servers.mcp_keep.enabled=false"));
    }
}

#[test]
fn cancellation_reaps_entire_process_group_and_drains_stderr() {
    let tmp = std::env::temp_dir().join(format!("ext-pgid-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let pid_file = tmp.join("grandchild.pid");

    let script = format!(
        "sleep 60 &\necho $! > \"{}\"\nhead -c 65536 /dev/zero | tr '\\0' 'E' >&2\nsleep 60\n",
        pid_file.display()
    );
    let spec = CommandSpec {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), script],
        envs: Vec::new(),
        env_remove: Vec::new(),
        stdin: Stdin::Closed,
        cwd: tmp.clone(),
        output_file: None,
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        cancel_trigger.store(true, Ordering::Release);
    });

    let outcome = run_supervised(
        &spec,
        Duration::from_secs(30),
        Duration::from_secs(30),
        cancel,
        |_, _| {},
    )
    .unwrap();

    assert!(outcome.cancelled);
    assert!(!outcome.stderr_tail.is_empty());

    if let Ok(raw_pid) = fs::read_to_string(&pid_file) {
        if let Ok(gpid) = raw_pid.trim().parse::<i32>() {
            thread::sleep(Duration::from_millis(120));
            let alive = unsafe { libc::kill(gpid, 0) == 0 };
            assert!(
                !alive,
                "grandchild process {gpid} must be reaped with process group"
            );
        }
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn custom_harness_dirty_worktree_patch_and_zero_copy_handoff() {
    let base = std::env::temp_dir().join(format!("ext-wt-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    let bin_dir = base.join("bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    // Initialize git repo with committed + uncommitted modified + untracked files.
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    Command::new("git")
        .args(["config", "user.email", "t@local"])
        .current_dir(&repo)
        .status()
        .unwrap();
    Command::new("git")
        .args(["config", "user.name", "t"])
        .current_dir(&repo)
        .status()
        .unwrap();
    fs::write(repo.join("lib.rs"), "pub fn add() -> i32 { 1 }\n").unwrap();
    Command::new("git")
        .args(["add", "."])
        .current_dir(&repo)
        .status()
        .unwrap();
    Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(&repo)
        .status()
        .unwrap();

    // Dirty tracked edit + pre-existing untracked file in main workspace:
    fs::write(repo.join("lib.rs"), "pub fn add() -> i32 { 2 }\n").unwrap();
    fs::write(repo.join("notes.txt"), "untracked local note\n").unwrap();

    // Fake custom CLI harness that reads stdin and edits `lib.rs` when in write mode.
    let fake_cli = bin_dir.join("fake-agent");
    fs::write(
        &fake_cli,
        "#!/bin/sh\ninput=$(cat)\nif [ \"$1\" = \"--write\" ]; then\n  echo 'pub fn add() -> i32 { 42 }' > lib.rs\n  echo '{\"reply\":\"Refactored lib.rs to return 42\"}'\nelse\n  printf '{\"reply\":\"Received handoff len=%s\"}\\n' \"${#input}\"\nfi\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_cli).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_cli, perms).unwrap();

    let harnesses_cfg = base.join("harnesses.json");
    fs::write(
        &harnesses_cfg,
        serde_json::to_string(&json!({
            "harnesses": [{
                "id": "fake",
                "binary": "fake-agent",
                "strengths": "Test harness",
                "args": [],
                "plan_flags": ["--plan"],
                "write_flags": ["--write"],
                "full_flags": ["--write"],
                "prompt_via_stdin": true,
                "json_result_field": "reply"
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let prev_path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{prev_path}", bin_dir.display()));
    std::env::set_var("EXT_MODELS_HARNESSES_FILE", &harnesses_cfg);

    // Run 1: isolated worktree write -> main repo must stay `2`, patch must turn `2 -> 42` cleanly!
    let (err1, out1) = execute_dispatch(
        &json!({
            "harness": "fake",
            "cwd": repo,
            "mode": "write",
            "worktree": true,
            "prompt": "Update add() to 42"
        }),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(!err1, "dispatch 1 failed: {out1}");
    assert!(out1.contains("Refactored lib.rs to return 42"));
    assert!(out1.contains("patch ready:"));
    assert_eq!(
        fs::read_to_string(repo.join("lib.rs")).unwrap(),
        "pub fn add() -> i32 { 2 }\n",
        "main working tree must remain untouched during worktree run"
    );

    // Extract call_id (`id=c...`) and test zero-copy handoff into Run 2!
    let call_id = out1
        .split("id=")
        .nth(1)
        .unwrap()
        .split([' ', '|', ']'])
        .next()
        .unwrap()
        .to_string();

    let (err2, out2) = execute_dispatch(
        &json!({
            "harness": "fake",
            "cwd": repo,
            "mode": "plan",
            "handoff_from": call_id,
            "prompt": "Review previous change"
        }),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(!err2, "dispatch 2 failed: {out2}");
    assert!(out2.contains("Received handoff len="));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn journal_pages_resume_at_the_last_returned_sequence() {
    use ext_models_mcp::events::{read_events, AgentEvent, Journal};
    let id = ext_models_mcp::stream::next_call_id();
    let mut journal = Journal::create(&id).unwrap();
    assert_eq!(
        fs::metadata(journal.path()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for n in 1..=4 {
        assert_eq!(
            journal.append(&AgentEvent::Message {
                text: n.to_string()
            }),
            n
        );
    }
    assert_eq!(journal.seq(), 4);
    let (page, cursor) = read_events(&id, 1, 2, 1024).unwrap();
    assert_eq!(cursor, 3);
    assert_eq!(page.len(), 2);
    assert_eq!(page[0]["seq"], 2);
    assert_eq!(page[1]["text"], "3");
    assert_eq!(read_events(&id, cursor, 10, 1).unwrap(), (vec![], cursor));
    let (last, cursor) = read_events(&id, cursor, 10, 1024).unwrap();
    assert_eq!(last[0]["seq"], 4);
    assert_eq!(read_events(&id, cursor, 10, 1024).unwrap(), (vec![], 4));
    fs::remove_file(journal.path()).unwrap();
}

#[test]
fn event_text_stops_at_a_utf8_boundary() {
    use ext_models_mcp::events::AgentEvent;
    let text = "界".repeat(2000);
    let event = AgentEvent::Thinking { text }.to_json(1, 0);
    assert_eq!(event["text"], "界".repeat(1365));
}

fn registry_target(id: &str) -> Arc<ext_models_mcp::runs::RunHandle> {
    use ext_models_mcp::events::Steering;
    use ext_models_mcp::runs::{RunHandle, RunStatus};
    use std::sync::Mutex;
    Arc::new(RunHandle {
        call_id: id.into(),
        group_id: "group".into(),
        fingerprint: json!({"prompt":"hello"}),
        harness: "fake".into(),
        model: None,
        label: id.into(),
        task: "hello".into(),
        mode: "plan".into(),
        transport: Mutex::new("cli".into()),
        started_epoch_ms: 0,
        events: None,
        steering: Steering::NextTurn,
        live_interrupt: false,
        cancel: Default::default(),
        status: Mutex::new(RunStatus::Running),
        steer: Default::default(),
        steer_cv: Default::default(),
        finished_at: Default::default(),
        claimed: Default::default(),
    })
}

#[test]
fn registry_claims_all_targets_once() {
    let registry = ext_models_mcp::runs::RunRegistry::default();
    let first = registry_target("first");
    let second = registry_target("second");
    registry.register(first.clone());
    registry.register(second.clone());
    let (group, members) = registry.claim_group(&first.fingerprint).unwrap();
    assert_eq!(group, first.group_id);
    assert_eq!(members.len(), 2);
    assert!(Arc::ptr_eq(&first, &members[0]));
    assert!(Arc::ptr_eq(&second, &members[1]));
    assert!(registry.claim_group(&first.fingerprint).is_none());
}

#[test]
fn registry_sweep_expires_only_finished_targets() {
    use ext_models_mcp::runs::{RunRegistry, RunStatus};
    let registry = RunRegistry::default();
    let first = registry_target("first");
    registry.register(first.clone());
    registry.register(registry_target("second"));
    first.set_status(RunStatus::Completed);
    registry.sweep_at(std::time::Instant::now() + Duration::from_secs(660));
    assert!(registry.get("first").is_none());
    let members = registry.group("group");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].call_id, "second");
}

#[test]
fn journal_replaces_a_stale_transcript() {
    use ext_models_mcp::events::{read_events, AgentEvent, Journal};
    let id = ext_models_mcp::stream::next_call_id();
    let mut stale = Journal::create(&id).unwrap();
    stale.append(&AgentEvent::Log { text: "old".into() });
    drop(stale);

    let mut fresh = Journal::create(&id).unwrap();
    assert_eq!(read_events(&id, 0, 10, 1024).unwrap(), (vec![], 0));
    assert_eq!(fresh.append(&AgentEvent::Log { text: "new".into() }), 1);
    fs::remove_file(fresh.path()).unwrap();
}

#[test]
fn registry_keeps_live_runs_over_capacity() {
    use ext_models_mcp::runs::{RunRegistry, RunStatus};
    let registry = RunRegistry::default();
    for n in 0..33 {
        registry.register(registry_target(&n.to_string()));
    }
    assert_eq!(registry.group("group").len(), 33);
    registry.get("1").unwrap().set_status(RunStatus::Completed);
    registry.get("2").unwrap().set_status(RunStatus::Failed);
    registry.register(registry_target("33"));
    assert_eq!(registry.group("group").len(), 32);
    assert!(registry.get("0").is_some());
    assert!(registry.get("1").is_none());
    assert!(registry.get("2").is_none());
}

fn replay(
    adapter: &dyn HarnessAdapter,
    fixture: &str,
) -> (ext_models_mcp::harness::ParseState, Vec<serde_json::Value>) {
    use ext_models_mcp::events::{read_events, EventSink, Journal};
    use ext_models_mcp::harness::ParseState;
    let id = ext_models_mcp::stream::next_call_id();
    let journal = Journal::create(&id).unwrap();
    let path = journal.path().to_owned();
    let mut state = ParseState {
        events: Some(EventSink::new(journal)),
        ..Default::default()
    };
    for line in fixture.lines() {
        adapter.on_stdout_line(line, &mut state);
    }
    let (mut events, _) = read_events(&id, 0, 100, 65536).unwrap();
    fs::remove_file(path).unwrap();
    for (index, event) in events.iter_mut().enumerate() {
        let fields = event.as_object_mut().unwrap();
        assert_eq!(fields.remove("seq"), Some(json!(index + 1)));
        fields.remove("t");
    }
    (state, events)
}

const FIXTURE_SESSION: &str = "c3b1cfbc-9c5d-46ba-8854-04f876349fe1";

#[test]
fn claude_stream_events() {
    let (state, events) = replay(&ClaudeAdapter, include_str!("fixtures/claude.jsonl"));
    assert_eq!(state.last_message.as_deref(), Some("Checks complete."));
    assert_eq!(state.session_id.as_deref(), Some(FIXTURE_SESSION));
    assert!(!state.is_error);

    let mut expected = vec![
        json!({"type":"log","text":"6 tools"}),
        json!({"type":"thinking","text":"Check the build first."}),
        json!({"type":"message","text":"Checking the project."}),
    ];
    for (index, (name, kind, input, ok, summary)) in [
        (
            "Bash",
            "command",
            json!({"command":"cargo check"}),
            true,
            "Build passed",
        ),
        (
            "Edit",
            "file_edit",
            json!({"file_path":"src/lib.rs","old_string":"old","new_string":"new"}),
            true,
            "Updated",
        ),
        (
            "WebFetch",
            "web",
            json!({"url":"https://example.org","prompt":"Read overview"}),
            false,
            "Unavailable",
        ),
        ("TodoWrite", "todo", json!({"todos":[]}), true, "Cleared"),
        (
            "mcp__docs__lookup",
            "mcp",
            json!({"query":"parse"}),
            true,
            "Found docs",
        ),
        (
            "Read",
            "other",
            json!({"file_path":"README.md"}),
            true,
            "Usage",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("toolu_{}", index + 1);
        expected.push(
            json!({"type":"tool_call","id":id,"kind":kind,"title":name,"detail":input.to_string()}),
        );
        expected.push(json!({"type":"tool_result","id":id,"ok":ok,"summary":summary}));
    }
    expected.extend([
        json!({"type":"message","text":"Checks complete."}),
        json!({"type":"turn","turn":1,"state":"completed"}),
    ]);
    assert_eq!(events, expected);
}

#[test]
fn claude_numbers_consecutive_results() {
    let (_, events) = replay(
        &ClaudeAdapter,
        r#"{"type":"result","result":"First answer"}
{"type":"result","result":"Second answer"}"#,
    );
    assert_eq!(
        events,
        [
            json!({"type":"message","text":"First answer"}),
            json!({"type":"turn","turn":1,"state":"completed"}),
            json!({"type":"message","text":"Second answer"}),
            json!({"type":"turn","turn":2,"state":"completed"}),
        ]
    );
}

#[test]
fn claude_nested_events_do_not_finish_or_redirect_the_active_session() {
    let (state, events) = replay(
        &ClaudeAdapter,
        r#"{"type":"assistant","parent_tool_use_id":"task-1","session_id":"child"}
{"type":"system","subtype":"init","session_id":"parent"}
{"type":"result","session_id":"child","parent_tool_use_id":"task-1","is_error":true,"result":"nested failure"}
{"type":"system","subtype":"hook_progress","session_id":""}"#,
    );
    assert_eq!(state.session_id.as_deref(), Some("parent"));
    assert_eq!(state.turn_no, 0);
    assert!(!state.is_error);
    assert!(state.last_message.is_none());
    assert_eq!(events, [json!({"type":"log","text":"0 tools"})]);
}

#[test]
fn codex_exec_events() {
    let (state, events) = replay(&CodexAdapter, include_str!("fixtures/codex-exec.jsonl"));
    assert_eq!(state.session_id.as_deref(), Some(FIXTURE_SESSION));
    assert_eq!(state.last_message.as_deref(), Some("One test failed."));
    assert!(!state.is_error);
    assert_eq!(
        json!(events),
        json!([
            {"type":"turn","turn":1,"state":"started"},
            {"type":"thinking","text":"Inspect the checkout."},
            {"type":"tool_call","id":"i2","kind":"todo","title":"plan","detail":"[{\"completed\":false,\"text\":\"Check build\"}]"},
            {"type":"tool_call","id":"i3","kind":"command","title":"cargo check","detail":""},
            {"type":"tool_result","id":"i3","ok":true,"summary":"Finished"},
            {"type":"tool_call","id":"i4","kind":"mcp","title":"docs.lookup","detail":"{\"query\":\"parse\"}"},
            {"type":"tool_result","id":"i4","ok":false,"summary":"Offline"},
            {"type":"tool_call","id":"i5","kind":"web","title":"web search","detail":"Rust parser"},
            {"type":"tool_call","id":"i6","kind":"command","title":"cargo test","detail":""},
            {"type":"tool_result","id":"i6","ok":false,"summary":"Test failed"},
            {"type":"file_change","path":"src/lib.rs","change":"update"},
            {"type":"file_change","path":"tests/parser.rs","change":"add"},
            {"type":"message","text":"One test failed."},
            {"type":"turn","turn":1,"state":"completed"}
        ])
    );
}

#[test]
fn simple_cli_events_preserve_adapter_specific_report_fields() {
    use ext_models_mcp::harness::{custom, trae::TraeAdapter, zcode::ZCodeAdapter};
    let custom = custom::load_from_path(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("harnesses.example.json"),
    )
    .remove(0);
    let mut expected = vec![
        json!({"type":"log","text":"Connecting to workspace"}),
        json!({"type":"log","text":"trae-default"}),
    ];
    for text in [
        "Inspecting files.",
        "Checking dependencies.",
        "Reading parser.",
        "Reviewing callers.",
        "Checking inputs.",
        "Tracing output.",
        "Checking tests.",
        "Reviewing errors.",
        "Comparing results.",
        "Checking formatting.",
        "Preparing summary.",
        "Review complete.",
    ] {
        expected.push(json!({"type":"message","text":text}));
    }
    for (adapter, session, last_message) in [
        (
            &TraeAdapter as &dyn HarnessAdapter,
            Some(FIXTURE_SESSION),
            Some("Completed review."),
        ),
        (
            &ZCodeAdapter,
            Some(FIXTURE_SESSION),
            Some("Completed review."),
        ),
        (&custom, None, None),
    ] {
        let (state, events) = replay(adapter, include_str!("fixtures/trae.jsonl"));
        let mut expected = expected.clone();
        if let Some(reply) = last_message {
            expected.push(json!({"type":"message","text":reply}));
        }
        assert_eq!(events, expected, "{}", adapter.id());
        assert_eq!(state.session_id.as_deref(), session);
        assert_eq!(state.last_message.as_deref(), last_message);
        assert!(!state.is_error);
    }
}
