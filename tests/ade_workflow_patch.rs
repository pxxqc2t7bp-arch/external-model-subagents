//! Layer 3: single-harness bootstrap, 0-token deterministic acceptance, scope/protection
//! governance, approval invalidation, session resume/clear, and patch transaction safety.

use ade_core::{
    room::RoomState,
    store::AdeStore,
    workflow::{
        compute_plan_sha256, is_plan_approved, paths_overlap, validate_child_convergence,
        validate_delivery_paths, AdePlan, QuickTask, TodoItem, TodoStatus, WorkflowState,
        WORKFLOW_FILE,
    },
    AdeErrorKind, EvidenceCard, ExecutionTier, FileStat, ScopePolicy,
};
use ext_models_mcp::ade::{
    apply_patch_transaction, rollback_patch_transaction, run_deterministic_verify,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ade-lane-t-wf-{label}-{}-{}-{}",
            std::process::id(),
            ade_core::now_ms(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=ADE Test", "-c", "user.email=ade@test.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn temp_git_repo(label: &str, files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new(label);
    git(dir.path(), &["init", "--quiet"]);
    for (rel, content) in files {
        let path = dir.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    fs::write(dir.path().join(".gitignore"), ".build/\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "seed"]);
    dir
}

fn policy(allowed: &[&str], protected: &[&str]) -> ScopePolicy {
    ScopePolicy {
        allowed_paths: allowed.iter().map(|s| (*s).to_owned()).collect(),
        protected_paths: protected.iter().map(|s| (*s).to_owned()).collect(),
        enforce: true,
    }
}

fn todo(id: &str, depends_on: &[&str], scope: ScopePolicy) -> TodoItem {
    TodoItem {
        id: id.into(),
        title: format!("Todo {id}"),
        description: format!("Do {id}"),
        depends_on: depends_on.iter().map(|s| (*s).to_owned()).collect(),
        scope,
        verify_command: Some("true".into()),
        status: TodoStatus::Pending,
        claimed_by: None,
        worker_pid: None,
        session_id: None,
        fix_attempts: 0,
        patch_path: None,
        evidence: None,
        open_risks: Vec::new(),
    }
}

fn plan_with(id: &str, root_scope: ScopePolicy, todos: Vec<TodoItem>) -> AdePlan {
    AdePlan {
        id: id.into(),
        title: "Test plan".into(),
        goal: "Goal".into(),
        rev: 0,
        plan_sha256: String::new(),
        approval: None,
        root_scope,
        todos,
        max_fix_attempts: 2,
    }
}

fn card(todo_id: &str, plan_rev: u64, exit_code: i32) -> EvidenceCard {
    EvidenceCard {
        todo_id: todo_id.into(),
        plan_rev,
        base_tree_oid: "base-tree".into(),
        changed_files_stat: Vec::new(),
        executed_command: "true".into(),
        exit_code,
        output_tail: "tail".into(),
        patch_sha256: "sha".into(),
        open_risks_and_untested: Vec::new(),
        verified_at_ms: 1,
    }
}

fn ade_cli(args: &[&str]) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
        .arg("ade")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn single_harness_bootstraps_zero_config_and_quick_verify_is_deterministic_zero_token() {
    let single =
        RoomState::bootstrap_from_harnesses("solo", &["codex".to_string()]).unwrap();
    assert_eq!(single.room_id, "solo");
    assert_eq!(single.default_role, "agent");
    assert_eq!(single.participants.len(), 1);
    assert_eq!(single.participants[0].role, "agent");
    assert_eq!(single.participants[0].harness, "codex");
    assert!(single.participants[0].session.bound_session_id.is_none());
    assert_eq!(
        RoomState::bootstrap_from_harnesses("empty", &[]).unwrap_err().kind,
        AdeErrorKind::InvalidInput
    );

    // Deterministic 0-token command acceptance through the real Quick verify CLI path.
    let repo = temp_git_repo(
        "quick-verify",
        &[("src/lib.rs", "pub fn seed() {}\n")],
    );
    fs::write(repo.path().join("src/lib.rs"), "pub fn seed() {}\npub fn added() {}\n").unwrap();
    let patch_bytes = git(repo.path(), &["diff", "--", "src/lib.rs"]);
    git(repo.path(), &["checkout", "--", "src/lib.rs"]);
    assert!(!patch_bytes.is_empty());
    let patch_dir = TempDir::new("quick-patch");
    let patch_path = patch_dir.path().join("quick.patch");
    fs::write(&patch_path, &patch_bytes).unwrap();
    let patch_sha = ade_core::sha256_hex(&patch_bytes);

    let store = AdeStore::open(repo.path()).unwrap();
    let verify_command = "echo verify-ok && test -f src/lib.rs";
    let task = QuickTask {
        id: "quick-1".into(),
        title: "Quick verify".into(),
        prompt: "Add a function".into(),
        scope: policy(&["src"], &[]),
        verify_command: Some(verify_command.into()),
        status: TodoStatus::Ready,
        patch_path: Some(patch_path.to_string_lossy().into_owned()),
        created_at_ms: 1,
        updated_at_ms: 1,
        ..QuickTask::default()
    };
    WorkflowState::update(&store, None, None, |state| {
        state.active_tier = ExecutionTier::Quick;
        state.quick_tasks.push(task);
        Ok(())
    })
    .unwrap();

    let (code, stdout, stderr) = ade_cli(&[
        "todo",
        "verify",
        "--cwd",
        repo.path().to_str().unwrap(),
        "--task-id",
        "quick-1",
        "--is-quick",
        "--patch-path",
        patch_path.to_str().unwrap(),
        "--open-risks-and-untested",
        "linux not tested,windows not tested",
    ]);
    assert_eq!(code, 0, "quick verify failed: {stderr}");
    let result: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["status"], "done");
    let evidence = &result["evidence"];
    assert_eq!(evidence["todo_id"], "quick-1");
    assert_eq!(evidence["plan_rev"], 0);
    assert_eq!(evidence["executed_command"], verify_command);
    assert_eq!(evidence["exit_code"], 0);
    assert!(evidence["output_tail"]
        .as_str()
        .unwrap()
        .contains("verify-ok"));
    assert_eq!(evidence["patch_sha256"], patch_sha);
    assert_eq!(
        evidence["open_risks_and_untested"],
        json!(["linux not tested", "windows not tested"])
    );
    let stats = evidence["changed_files_stat"].as_array().unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0]["path"], "src/lib.rs");
    assert_eq!(stats[0]["additions"], 1);
    assert_eq!(stats[0]["deletions"], 0);
    assert!(!evidence["base_tree_oid"].as_str().unwrap().is_empty());
    assert!(evidence["verified_at_ms"].as_u64().unwrap() > 0);

    // Card round-trips and persists with Done status and a durable patch copy.
    let parsed = EvidenceCard::from_json(evidence).unwrap();
    assert!(parsed.passed());
    assert_eq!(parsed, EvidenceCard::from_json(&parsed.to_json()).unwrap());
    let stored = store.read_versioned(WORKFLOW_FILE).unwrap().unwrap();
    let state = WorkflowState::from_json(&stored.payload).unwrap();
    let quick = &state.quick_tasks[0];
    assert_eq!(quick.status, TodoStatus::Done);
    assert_eq!(quick.evidence.as_ref().unwrap().patch_sha256, patch_sha);
    let durable = repo.path().join(quick.patch_path.as_ref().unwrap());
    assert_eq!(fs::read(&durable).unwrap(), patch_bytes);

    // A tampered frozen command is rejected before execution.
    let (code, _, stderr) = ade_cli(&[
        "todo",
        "verify",
        "--cwd",
        repo.path().to_str().unwrap(),
        "--task-id",
        "quick-1",
        "--is-quick",
        "--patch-path",
        patch_path.to_str().unwrap(),
        "--verify-command",
        "echo hijacked",
    ]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("conflict") || stderr.contains("frozen"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn protected_paths_child_scope_convergence_approval_invalidation_and_case_folding() {
    let repo = temp_git_repo(
        "scope",
        &[
            ("src/alloc_cap.rs", "pub const CAP: u8 = 1;\n"),
            ("src/lib.rs", "pub fn seed() {}\n"),
        ],
    );
    let scoped = policy(&["src"], &["src/alloc_cap.rs"]);
    // Allowed root but protected file is rejected for delivery.
    let err = validate_delivery_paths(
        repo.path(),
        &scoped,
        &["src/alloc_cap.rs".into()],
        false,
    )
    .unwrap_err();
    assert_eq!(err.kind, AdeErrorKind::ScopeViolation);
    assert!(validate_delivery_paths(repo.path(), &scoped, &["src/lib.rs".into()], false).is_ok());

    // Deterministic verify rejects a patch touching the protected file before running any command.
    fs::write(
        repo.path().join("src/alloc_cap.rs"),
        "pub const CAP: u8 = 2;\n",
    )
    .unwrap();
    let protected_patch = git(repo.path(), &["diff", "--", "src/alloc_cap.rs"]);
    git(repo.path(), &["checkout", "--", "src/alloc_cap.rs"]);
    let patch_dir = TempDir::new("protected-patch");
    let protected_patch_path = patch_dir.path().join("protected.patch");
    fs::write(&protected_patch_path, &protected_patch).unwrap();
    let marker = repo.path().join("COMMAND_MUST_NOT_RUN");
    let err = run_deterministic_verify(
        repo.path(),
        "todo-1",
        1,
        "base",
        &scoped,
        &format!("touch {}", marker.display()),
        &protected_patch_path,
        Vec::new(),
    )
    .unwrap_err();
    assert_eq!(err.kind, AdeErrorKind::ScopeViolation);
    assert!(!marker.exists(), "scope check must reject before running verify command");

    // Child scope cannot extend beyond parent root_scope or drop parent protection.
    let parent = policy(&["src"], &["src/alloc_cap.rs"]);
    assert_eq!(
        validate_child_convergence(&parent, &policy(&["src", "tests"], &["src/alloc_cap.rs"]), false)
            .unwrap_err()
            .kind,
        AdeErrorKind::ScopeViolation
    );
    assert_eq!(
        validate_child_convergence(&parent, &policy(&["src"], &[]), false)
            .unwrap_err()
            .kind,
        AdeErrorKind::ScopeViolation
    );
    assert!(validate_child_convergence(
        &parent,
        &policy(&["src"], &["src/alloc_cap.rs"]),
        false
    )
    .is_ok());

    let mut state = WorkflowState::default();
    let mut bad_plan = plan_with(
        "bad-scope",
        policy(&["src"], &[]),
        vec![todo("t1", &[], policy(&["src", "tests"], &[]))],
    );
    assert_eq!(
        state.upsert_plan(bad_plan.clone(), repo.path()).unwrap_err().kind,
        AdeErrorKind::ScopeViolation
    );
    bad_plan.todos[0].scope = policy(&["src"], &[]);
    bad_plan.root_scope = policy(&["src"], &["src/alloc_cap.rs"]);
    assert_eq!(
        state.upsert_plan(bad_plan, repo.path()).unwrap_err().kind,
        AdeErrorKind::ScopeViolation
    );

    // Approve a valid plan, then mutate it: old approval must be invalidated.
    let valid_plan = plan_with(
        "plan-a",
        policy(&["src"], &[]),
        vec![todo("t1", &[], policy(&["src"], &[]))],
    );
    state.upsert_plan(valid_plan.clone(), repo.path()).unwrap();
    state.approve_plan("human", 10, "base-tree").unwrap();
    assert!(is_plan_approved(state.plan.as_ref().unwrap()));
    assert_eq!(state.plan.as_ref().unwrap().rev, 1);

    let mut edited = valid_plan;
    edited.goal = "Mutated goal after approval".into();
    state.upsert_plan(edited, repo.path()).unwrap();
    let plan = state.plan.as_ref().unwrap();
    assert_eq!(plan.rev, 2);
    assert!(plan.approval.is_none());
    assert!(!is_plan_approved(plan));
    assert_eq!(
        state
            .claim_todo("t1", "worker", None, repo.path())
            .unwrap_err()
            .kind,
        AdeErrorKind::Forbidden
    );

    // Case folding: src/Foo.rs and src/foo.rs overlap only when case_insensitive=true.
    assert!(paths_overlap(&["src/Foo.rs".into()], &["src/foo.rs".into()], true));
    assert!(!paths_overlap(&["src/Foo.rs".into()], &["src/foo.rs".into()], false));
    let folded_protected = policy(&["src"], &["src/Foo.rs"]);
    assert_eq!(
        validate_delivery_paths(
            repo.path(),
            &folded_protected,
            &["src/foo.rs".into()],
            true
        )
        .unwrap_err()
        .kind,
        AdeErrorKind::ScopeViolation
    );
    assert!(validate_delivery_paths(
        repo.path(),
        &folded_protected,
        &["src/foo.rs".into()],
        false
    )
    .is_ok());
    // A child policy must converge on folded parent protection too.
    assert!(validate_child_convergence(
        &folded_protected,
        &policy(&["src"], &["src/foo.rs"]),
        true
    )
    .is_ok());
}

#[cfg(unix)]
#[test]
fn symlink_escape_and_protected_targets_are_rejected() {
    use std::os::unix::fs::symlink;

    let repo = TempDir::new("symlink");
    let outside = TempDir::new("symlink-outside");
    fs::write(outside.path().join("payload.txt"), "outside").unwrap();
    fs::create_dir_all(repo.path().join("src")).unwrap();
    fs::create_dir_all(repo.path().join("secret")).unwrap();
    fs::write(repo.path().join("src/real.rs"), "ok").unwrap();
    fs::write(repo.path().join("secret/keys.rs"), "protected").unwrap();
    symlink(outside.path(), repo.path().join("src/out_link")).unwrap();
    symlink("../secret/keys.rs", repo.path().join("src/protected_link")).unwrap();
    symlink("missing-target", repo.path().join("src/broken_link")).unwrap();

    let scoped = policy(&["src"], &["secret"]);
    assert!(validate_delivery_paths(repo.path(), &scoped, &["src/real.rs".into()], false).is_ok());
    for escape in [
        "src/out_link/payload.txt",
        "src/out_link/new-file.txt",
        "src/protected_link",
        "src/broken_link",
    ] {
        let err = validate_delivery_paths(repo.path(), &scoped, &[escape.into()], false)
            .unwrap_err();
        assert_eq!(
            err.kind,
            AdeErrorKind::ScopeViolation,
            "symlink path {escape} must be rejected"
        );
    }
}

#[test]
fn retry_limit_marks_todo_failed_and_recursively_blocks_downstream() {
    let repo = temp_git_repo("retry", &[("src/lib.rs", "pub fn seed() {}\n")]);
    let mut state = WorkflowState::default();
    let plan = plan_with(
        "retry-plan",
        policy(&["src"], &[]),
        vec![
            todo("t1", &[], policy(&["src"], &[])),
            todo("t2", &["t1"], policy(&["src"], &[])),
            todo("t3", &["t2"], policy(&["src"], &[])),
            todo("t4", &["t3"], policy(&["src"], &[])),
        ],
    );
    state.upsert_plan(plan, repo.path()).unwrap();
    state.approve_plan("human", 1, "base-tree").unwrap();
    let plan_rev = state.plan.as_ref().unwrap().rev;
    assert_eq!(state.plan.as_ref().unwrap().todos[0].status, TodoStatus::Ready);

    // First verify attempt fails -> retry Ready with fix_attempts = 1.
    state.claim_todo("t1", "worker", None, repo.path()).unwrap();
    assert_eq!(state.plan.as_ref().unwrap().todos[0].status, TodoStatus::Claimed);
    let status = state
        .record_evidence("t1", card("t1", plan_rev, 1), repo.path(), false, 1)
        .unwrap();
    assert_eq!(status, TodoStatus::Ready);
    assert_eq!(state.plan.as_ref().unwrap().todos[0].fix_attempts, 1);
    assert_eq!(state.plan.as_ref().unwrap().todos[1].status, TodoStatus::Pending);

    // Second verify attempt reaches max_fix_attempts=2 -> Failed, downstream recursively Blocked.
    state.claim_todo("t1", "worker", None, repo.path()).unwrap();
    let status = state
        .record_evidence("t1", card("t1", plan_rev, 2), repo.path(), false, 2)
        .unwrap();
    assert_eq!(status, TodoStatus::Failed);
    let todos = &state.plan.as_ref().unwrap().todos;
    assert_eq!(todos[0].status, TodoStatus::Failed);
    assert_eq!(todos[0].fix_attempts, 2);
    for blocked in &todos[1..] {
        assert_eq!(blocked.status, TodoStatus::Blocked, "{} must be blocked", blocked.id);
    }
    // Failed tasks cannot be claimed again.
    assert_eq!(
        state
            .claim_todo("t1", "worker", None, repo.path())
            .unwrap_err()
            .kind,
        AdeErrorKind::Conflict
    );
}

#[test]
fn explicit_session_resume_is_incremental_and_clear_invalidates_epoch_and_binding() {
    let dir = TempDir::new("sessions");
    let store = AdeStore::from_dir(dir.path().join("store")).unwrap();
    let harnesses = vec![
        "local-a".to_string(),
        "local-b".to_string(),
        "local-c".to_string(),
    ];
    let mut room = RoomState::open(&store, "sessions", &harnesses).unwrap();

    for invalid in ["last", "LAST", "", "   "] {
        assert_eq!(
            room.attach_external_session("lead", "local-a".into(), None, invalid.into())
                .unwrap_err()
                .kind,
            AdeErrorKind::InvalidInput,
            "attach must reject {invalid:?}"
        );
        assert_eq!(
            room.bind_role_session("lead", invalid.into())
                .unwrap_err()
                .kind,
            AdeErrorKind::InvalidInput,
            "bind must reject {invalid:?}"
        );
    }

    room.attach_external_session("lead", "local-a".into(), None, "sess-explicit-1".into())
        .unwrap();
    let (first, wakeups) = room
        .post_human_message(&store, "first", None, false)
        .unwrap();
    assert_eq!(wakeups[0].role, "lead");
    assert_eq!(wakeups[0].session_id.as_deref(), Some("sess-explicit-1"));
    assert_eq!(wakeups[0].incremental_from_seq, 0);

    room.mark_role_seen("lead", first.seq);
    let (second, wakeups) = room
        .post_human_message(&store, "second", None, false)
        .unwrap();
    assert_eq!(wakeups[0].session_id.as_deref(), Some("sess-explicit-1"));
    assert_eq!(wakeups[0].incremental_from_seq, first.seq);

    // Incremental event read returns only seq > since.
    let incremental = room.read_events(&store, first.seq).unwrap();
    assert_eq!(incremental, vec![second.clone()]);
    let history = vec![first.clone(), second.clone()];
    assert_eq!(
        room.select_messages_for_role(&history, "lead", 0),
        vec![second.clone()]
    );

    // /clear invalidates the binding, increments session_epoch, and resets cursor.
    let epoch = room.clear_role_session("lead", 999).unwrap();
    assert_eq!(epoch, 2);
    let lead = room.participants.iter().find(|p| p.role == "lead").unwrap();
    assert!(lead.session.bound_session_id.is_none());
    assert!(!lead.session.attached_external);
    assert_eq!(lead.session.session_epoch, 2);
    assert_eq!(lead.session.last_cleared_at_ms, Some(999));
    let (third, wakeups) = room
        .post_human_message(&store, "third", None, false)
        .unwrap();
    assert_eq!(wakeups[0].session_id, None);
    assert_eq!(wakeups[0].incremental_from_seq, 0);
    assert_eq!(wakeups[0].session_epoch, 2);
    // Unbound roles fall back to bounded recent history rather than incremental cursor.
    let full_history = vec![first, second, third];
    assert_eq!(
        room.select_messages_for_role(&full_history, "lead", 1),
        full_history[2..].to_vec()
    );

    // Binding and clearing persist through the shared store for other handles.
    RoomState::update_sessions(&store, "persisted", &harnesses, None, None, |room| {
        room.bind_role_session("lead", "sess-persisted".into())?;
        room.mark_role_seen("lead", 7);
        Ok(())
    })
    .unwrap();
    let mut reopened = RoomState::open(&store, "persisted", &[]).unwrap();
    let (_, wakeups) = reopened
        .post_human_message(&store, "before clear", None, false)
        .unwrap();
    assert_eq!(wakeups[0].session_id.as_deref(), Some("sess-persisted"));
    assert_eq!(wakeups[0].incremental_from_seq, 7);
    RoomState::update_sessions(&store, "persisted", &[], None, None, |room| {
        room.clear_role_session("lead", 50)?;
        Ok(())
    })
    .unwrap();
    let mut reopened_again = RoomState::open(&store, "persisted", &[]).unwrap();
    let (_, wakeups) = reopened_again
        .post_human_message(&store, "after clear", None, false)
        .unwrap();
    assert_eq!(wakeups[0].session_id, None);
    assert_eq!(wakeups[0].incremental_from_seq, 0);
    assert_eq!(wakeups[0].session_epoch, 2);
}

#[test]
fn patch_apply_rejects_tampering_and_rolls_back_modify_create_delete_byte_exact() {
    let repo = temp_git_repo(
        "patch-tx",
        &[
            ("src/modify.rs", "line-one\nline-two\n"),
            ("src/delete.rs", "to be deleted\nsecond line\n"),
            ("src/keep.rs", "untouched\n"),
        ],
    );

    // Generate a unified patch with modify + create + delete.
    fs::write(repo.path().join("src/modify.rs"), "line-one\nline-two-changed\nline-three\n").unwrap();
    fs::remove_file(repo.path().join("src/delete.rs")).unwrap();
    fs::write(repo.path().join("src/new_file.rs"), "brand new\n").unwrap();
    git(repo.path(), &["add", "-A", "--", "src"]);
    let patch_bytes = git(repo.path(), &["diff", "--cached", "HEAD", "--", "src"]);
    git(repo.path(), &["reset", "--hard", "HEAD"]);
    let original_modify = fs::read(repo.path().join("src/modify.rs")).unwrap();
    let original_delete = fs::read(repo.path().join("src/delete.rs")).unwrap();
    let original_keep = fs::read(repo.path().join("src/keep.rs")).unwrap();
    assert!(!repo.path().join("src/new_file.rs").exists());

    let patch_dir = TempDir::new("tx-patch");
    let patch_path = patch_dir.path().join("tx.patch");
    fs::write(&patch_path, &patch_bytes).unwrap();
    let patch_sha = ade_core::sha256_hex(&patch_bytes);

    // Tampered copy: flip exactly one byte.
    let mut tampered = patch_bytes.clone();
    let index = tampered.len() / 2;
    tampered[index] ^= 0x01;
    let tampered_path = patch_dir.path().join("tampered.patch");
    fs::write(&tampered_path, &tampered).unwrap();
    assert_ne!(ade_core::sha256_hex(&tampered), patch_sha);

    let store = AdeStore::open(repo.path()).unwrap();
    let base_tree = String::from_utf8(git(repo.path(), &["rev-parse", "HEAD^{tree}"])).unwrap();
    let make_task = |id: &str, path: &Path| QuickTask {
        id: id.into(),
        title: "Patch task".into(),
        prompt: "Apply patch".into(),
        scope: policy(&["src"], &[]),
        verify_command: Some("true".into()),
        status: TodoStatus::Done,
        patch_path: Some(path.to_string_lossy().into_owned()),
        evidence: Some(EvidenceCard {
            todo_id: id.into(),
            plan_rev: 0,
            base_tree_oid: base_tree.trim().into(),
            changed_files_stat: vec![
                FileStat { path: "src/modify.rs".into(), additions: 2, deletions: 1 },
                FileStat { path: "src/delete.rs".into(), additions: 0, deletions: 2 },
                FileStat { path: "src/new_file.rs".into(), additions: 1, deletions: 0 },
            ],
            executed_command: "true".into(),
            exit_code: 0,
            output_tail: "ok".into(),
            patch_sha256: patch_sha.clone(),
            open_risks_and_untested: Vec::new(),
            verified_at_ms: 1,
        }),
        created_at_ms: 1,
        updated_at_ms: 1,
        ..QuickTask::default()
    };
    WorkflowState::update(&store, None, None, |state| {
        state.active_tier = ExecutionTier::Quick;
        state.quick_tasks.push(make_task("quick-apply", &patch_path));
        state
            .quick_tasks
            .push(make_task("quick-tamper", &tampered_path));
        Ok(())
    })
    .unwrap();

    // Tampered patch bytes must fail patch_sha256 validation and never touch the worktree.
    let err = apply_patch_transaction(repo.path(), "quick-tamper", &patch_sha, true).unwrap_err();
    assert_eq!(err.kind, AdeErrorKind::Conflict);
    assert_eq!(fs::read(repo.path().join("src/modify.rs")).unwrap(), original_modify);
    assert_eq!(fs::read(repo.path().join("src/delete.rs")).unwrap(), original_delete);
    assert!(!repo.path().join("src/new_file.rs").exists());

    // Wrong expected digest on an untampered patch is also rejected.
    let wrong = "f".repeat(64);
    let err = apply_patch_transaction(repo.path(), "quick-apply", &wrong, true).unwrap_err();
    assert_eq!(err.kind, AdeErrorKind::Conflict);
    assert!(!repo.path().join("src/new_file.rs").exists());

    // A clean checkout with a different tree cannot reuse the verified evidence.
    fs::write(repo.path().join("unrelated.txt"), "drift").unwrap();
    git(repo.path(), &["add", "unrelated.txt"]);
    git(repo.path(), &["commit", "--quiet", "-m", "change baseline"]);
    assert_eq!(
        apply_patch_transaction(repo.path(), "quick-apply", &patch_sha, true).unwrap_err().kind,
        AdeErrorKind::Conflict
    );
    git(repo.path(), &["reset", "--hard", "HEAD^"]);

    // Valid apply mutates all three files atomically.
    let applied = apply_patch_transaction(repo.path(), "quick-apply", &patch_sha, true).unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["task_id"], "quick-apply");
    assert_eq!(applied["patch_sha256"], patch_sha);
    let backup_id = applied["backup_id"].as_str().unwrap().to_owned();
    assert!(backup_id.starts_with("quick-apply-"));
    assert_eq!(
        fs::read(repo.path().join("src/modify.rs")).unwrap(),
        b"line-one\nline-two-changed\nline-three\n"
    );
    assert!(!repo.path().join("src/delete.rs").exists());
    assert_eq!(
        fs::read(repo.path().join("src/new_file.rs")).unwrap(),
        b"brand new\n"
    );
    assert_eq!(fs::read(repo.path().join("src/keep.rs")).unwrap(), original_keep);

    // A late failure in rollback preflight must leave the earlier files applied.
    let backup_dir = store.ade_dir.join("backups").join(&backup_id);
    let manifest: Value = serde_json::from_slice(&fs::read(backup_dir.join("manifest.json")).unwrap()).unwrap();
    let entries = manifest["files"].as_array().unwrap();
    for entry in entries {
        let path = repo.path().join(entry["path"].as_str().unwrap());
        if path.exists() {
            assert_eq!(entry["post_sha256"], ade_core::sha256_hex(&fs::read(path).unwrap()));
        } else {
            assert!(entry.get("post_sha256").unwrap().is_null());
        }
    }
    let modified = repo.path().join("src/modify.rs");
    let deleted = repo.path().join("src/delete.rs");
    let created = repo.path().join("src/new_file.rs");
    fs::write(&created, "manual edit").unwrap();
    assert_eq!(
        rollback_patch_transaction(repo.path(), "quick-apply", &backup_id).unwrap_err().kind,
        AdeErrorKind::Conflict
    );
    assert!(!deleted.exists());
    assert!(fs::read(&modified).unwrap() != original_modify);
    assert_eq!(fs::read(&created).unwrap(), b"manual edit");

    fs::remove_file(&created).unwrap();
    fs::create_dir(&created).unwrap();
    assert!(rollback_patch_transaction(repo.path(), "quick-apply", &backup_id).is_err());
    assert!(!deleted.exists());
    assert!(fs::read(&modified).unwrap() != original_modify);
    fs::remove_dir(&created).unwrap();
    fs::write(&created, "brand new\n").unwrap();

    let index = entries.iter().position(|entry| entry["path"] == "src/modify.rs").unwrap();
    let backup = backup_dir.join("files").join(format!("{index}.bak"));
    let held = backup.with_extension("held");
    fs::rename(&backup, &held).unwrap();
    assert!(rollback_patch_transaction(repo.path(), "quick-apply", &backup_id).is_err());
    assert!(!deleted.exists());
    assert!(fs::read(&modified).unwrap() != original_modify);
    fs::rename(held, backup).unwrap();

    // Rollback restores every byte exactly: modified revived, deleted resurrected, new removed.
    let rolled_back =
        rollback_patch_transaction(repo.path(), "quick-apply", &backup_id).unwrap();
    assert_eq!(rolled_back["rolled_back"], true);
    assert_eq!(rolled_back["backup_id"], backup_id);
    assert_eq!(fs::read(repo.path().join("src/modify.rs")).unwrap(), original_modify);
    assert_eq!(fs::read(repo.path().join("src/delete.rs")).unwrap(), original_delete);
    assert!(!repo.path().join("src/new_file.rs").exists());
    assert_eq!(fs::read(repo.path().join("src/keep.rs")).unwrap(), original_keep);
    // Working tree is byte-identical to HEAD again.
    let status = git(repo.path(), &["status", "--porcelain"]);
    assert!(status.is_empty(), "worktree not clean after rollback: {status:?}");

    let reapplied = apply_patch_transaction(repo.path(), "quick-apply", &patch_sha, true).unwrap();
    assert_ne!(reapplied["backup_id"], backup_id);
    let (code, stdout, stderr) = ade_cli(&[
        "patch", "rollback", "--cwd", repo.path().to_str().unwrap(), "--task-id", "quick-apply",
        "--patch-sha256", &patch_sha,
    ]);
    assert_eq!(code, 0, "{stderr}");
    let newest: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(newest["backup_id"], reapplied["backup_id"]);
    assert!(git(repo.path(), &["status", "--porcelain"]).is_empty());

    // Rollback with a backup ID belonging to another task is rejected.
    let err = rollback_patch_transaction(repo.path(), "other-task", &backup_id).unwrap_err();
    assert_eq!(err.kind, AdeErrorKind::InvalidInput);

    // Sanity: plan hash helper is deterministic.
    let plan = plan_with("p", policy(&["src"], &[]), vec![todo("t1", &[], policy(&["src"], &[]))]);
    assert_eq!(compute_plan_sha256(&plan), compute_plan_sha256(&plan));
}

#[test]
fn verification_pairs_rename_and_edit_stats_and_rejects_a_blank_command() {
    let repo = temp_git_repo(
        "rename-stats",
        &[("src/old.rs", "rename me\n"), ("src/edit.rs", "old\n")],
    );
    git(repo.path(), &["mv", "src/old.rs", "src/new.rs"]);
    fs::write(repo.path().join("src/edit.rs"), "new\n").unwrap();
    git(repo.path(), &["add", "src/edit.rs"]);
    let patch = TempDir::new("rename-stats-patch");
    let path = patch.path().join("input.patch");
    fs::write(&path, git(repo.path(), &["diff", "--cached", "-M", "HEAD"])).unwrap();
    let scope = policy(&["src"], &[]);
    let invalid = run_deterministic_verify(repo.path(), "todo", 1, "base", &scope, " \t", &path, vec![])
        .unwrap_err();
    assert_eq!(invalid.kind, AdeErrorKind::InvalidInput);
    let evidence = run_deterministic_verify(repo.path(), "todo", 1, "base", &scope, "true", &path, vec![])
        .unwrap();
    let stats: Vec<_> = evidence.changed_files_stat.iter()
        .map(|file| (file.path.as_str(), file.additions, file.deletions)).collect();
    assert_eq!(stats, [("src/edit.rs", 1, 1), ("src/new.rs", 0, 0), ("src/old.rs", 0, 0)]);
}

#[test]
fn todo_resume_preserves_session_and_rejects_evidence_from_the_previous_claim() {
    let repo = temp_git_repo("claim-generation", &[("src/lib.rs", "seed\n")]);
    let mut state = WorkflowState::default();
    let scope = policy(&["src"], &[]);
    let plan = plan_with("p", scope.clone(), vec![todo("t1", &[], scope)]);
    state.upsert_plan(plan.clone(), repo.path()).unwrap();
    state.approve_plan("human", 1, "base-tree").unwrap();
    state.claim_todo("t1", "old", Some(42), repo.path()).unwrap();
    let old = state.todo_claim_generation("t1");
    state.plan.as_mut().unwrap().todos[0].session_id = Some("session-1".into());
    assert_eq!(state.reconcile_orphans(|_| false), ["t1"]);
    state.claim_todo("t1", "new", Some(43), repo.path()).unwrap();
    let fresh = state.todo_claim_generation("t1");
    assert_eq!(fresh, old + 1);
    let mut state = WorkflowState::from_json(&state.to_json()).unwrap();
    let rev = state.plan.as_ref().unwrap().rev;
    assert_eq!(
        state.record_evidence("t1", card("t1", rev, 0), repo.path(), false, old).unwrap_err().kind,
        AdeErrorKind::Conflict
    );
    let task = &state.plan.as_ref().unwrap().todos[0];
    assert_eq!(task.worker_pid, Some(43));
    assert_eq!(task.session_id.as_deref(), Some("session-1"));
    state.record_evidence("t1", card("t1", rev, 0), repo.path(), false, fresh).unwrap();
    state.upsert_plan(plan.clone(), repo.path()).unwrap();
    let current = state.plan.as_ref().unwrap();
    assert_eq!(current.rev, rev);
    assert_eq!(current.todos[0].status, TodoStatus::Done);
    assert!(current.todos[0].evidence.is_some());

    let mut edited = plan.clone();
    edited.max_fix_attempts += 1;
    assert_ne!(compute_plan_sha256(&edited), compute_plan_sha256(&plan));
    state.upsert_plan(edited.clone(), repo.path()).unwrap();
    assert!(state.plan.as_ref().unwrap().approval.is_none());
    edited.id = "renamed".into();
    assert_ne!(compute_plan_sha256(&edited), state.plan.as_ref().unwrap().plan_sha256);
}
